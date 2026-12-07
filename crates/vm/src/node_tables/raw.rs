//! Raw `DistEntry *` operations from erl_node_tables.c.

use super::{DistEntry, DistEntryRef, find_or_insert_dist_entry};
use arinsal_alloc::ethread::{
    ErtsMtx, ErtsRwMtx, EthrMutexGuard, EthrRwMutexLived, EthrRwMutexOptions, EthrRwMutexReadGuard,
    EthrRwMutexType, EthrRwMutexWriteGuard,
};
use arinsal_alloc::typed::ErtsAlcType;
use arinsal_term::{MagicBin, MagicDestructor, MagicPayload, Term, ZeroCountMagicBin};
use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::num::NonZeroUsize;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::OnceLock;

/// Build the debug view of the global `monitor_nodes` subscription list.
// Port of erts/emulator/beam/dist.c (erts_processes_monitoring_nodes, nodes_monitor_info), OTP-29.1.1.
pub(crate) fn erts_processes_monitoring_nodes(p: &mut crate::CP<'_>) -> Term {
    use super::{NODES_MON_DOWN_REASON, NODES_MON_HIDDEN, NODES_MON_VISIBLE};
    let Some(scheduler) = crate::erl_process::erts_scheduler_if_started() else {
        return crate::natives::bif::erts_bif_prep_error(p, arinsal_term::exc::EXC_UNDEF);
    };
    let mut result = Term::NIL;
    scheduler.with_thread_progress_blocked(|| {
        let monitors = lock_nodes_monitors();
        let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
        let mut builder = arinsal_term::TermBuilder::new(&mut heap);
        for monitor in monitors.iter() {
            // SAFETY: thread progress is blocked and the subscription list mutex is held.
            let count = unsafe { crate::monitor_link::raw::blocked_nodes_monitor_count(monitor) };
            let opts = monitor
                .nodes_monitor_key()
                .as_small()
                .expect("node monitor options");
            let types = opts & (NODES_MON_VISIBLE | NODES_MON_HIDDEN);
            for _ in 0..count {
                let mut options = Term::NIL;
                if types != 0 {
                    let node_type = match types {
                        NODES_MON_VISIBLE => "visible",
                        NODES_MON_HIDDEN => "hidden",
                        _ => "all",
                    };
                    let entry = builder.tuple2(
                        crate::atom_cache::put("node_type"),
                        crate::atom_cache::put(node_type),
                    );
                    options = builder.cons(entry, options);
                }
                if opts & NODES_MON_DOWN_REASON != 0 {
                    options = builder.cons(crate::atom_cache::put("nodedown_reason"), options);
                }
                let entry = builder.tuple2(monitor.other(), options);
                result = builder.cons(entry, result);
            }
        }
    });
    result
}

/// Borrow the entry for no longer than its counted reference.
pub(super) fn dist_entry_ref(dep: &DistEntryRef) -> &DistEntry {
    // SAFETY: a `DistEntryRef` owns one erts reference, so the table cannot remove this entry.
    unsafe { &*(dep.0 as *const DistEntry) }
}

/// Take the reference owned by a copied `ErtsDistExternal`.
// Port of erts/emulator/beam/external.c (erts_make_dist_ext_copy), OTP-29.1.1.
pub(crate) fn retain_dist_ext_entry(dep: &DistEntry) -> arinsal_term::dist_ext::DistEntryRef {
    let addr = NonZeroUsize::new(std::ptr::from_ref(dep) as usize).expect("live DistEntry pointer");
    // SAFETY: `dep` is live through the borrow while the descriptor takes its own reference.
    unsafe { arinsal_term::dist_ext::DistEntryRef::retain(addr) }
}

impl AsRef<DistEntry> for arinsal_term::dist_ext::DistEntryRef {
    fn as_ref(&self) -> &DistEntry {
        // SAFETY: the descriptor owns one erts reference, so the entry stays live.
        unsafe { &*(self.addr().get() as *const DistEntry) }
    }
}

/// Access an entry while the caller's table lock or timer callback keeps its allocation live.
pub(super) fn with_dist_entry<R>(
    dep: *mut DistEntry,
    f: impl for<'a> FnOnce(&'a DistEntry) -> R,
) -> R {
    // SAFETY: table lookups call this while holding `DIST_TABLE`; the delete callback calls it
    // before it can remove the entry, while the hash table still owns the allocation.
    f(unsafe { &*dep })
}

/// `erts_dist_entry_destructor`: identifies the magic binaries that own a `DistEntry` and
/// defers deallocation until `try_delete_dist_entry` unlinks the entry at `refc == -1`.
// Port of erts/emulator/beam/erl_node_tables.c:567 (erts_dist_entry_destructor), OTP-29.1.1.
#[inline(never)]
fn erts_dist_entry_destructor(bin: ZeroCountMagicBin) -> bool {
    static MARKER: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
    std::hint::black_box(&MARKER);
    let header = bin.header();
    if header.signed_refc() == -1 {
        return bin.finalize_payload::<DistEntry>(|_, _| true);
    }
    if let Some(dep) = header.downcast_ref::<DistEntry>() {
        super::erts_schedule_delete_dist_entry(std::ptr::from_ref(dep).cast_mut());
    }
    false
}

// SAFETY: only `DistEntry` uses `erts_dist_entry_destructor`; it drops the payload exactly once,
// when `dist_table_free` calls `erts_bin_free` at `refc == -1`.
unsafe impl MagicPayload for DistEntry {
    const DESTRUCTOR: MagicDestructor = erts_dist_entry_destructor;
}

/// `ErtsDistEntry2Bin(dep)`, without taking a count of its own.
// Port of erts/emulator/beam/erl_node_tables.c:73 (ErtsDistEntry2Bin), OTP-29.1.1.
fn counted_bin(dep: NonNull<DistEntry>) -> ManuallyDrop<MagicBin> {
    // SAFETY: every live `DistEntry` is the inline payload of its magic binary block.
    ManuallyDrop::new(unsafe { MagicBin::from_payload_ptr_held(dep) })
}

// Port of erts/emulator/beam/erl_node_tables.c:76-107 (de_refc_*), OTP-29.1.1.
pub(super) fn de_refc_read(dep: &DistEntry) -> isize {
    counted_bin(NonNull::from(dep)).signed_refc()
}

pub(super) fn de_refc_inc_read(dep: &DistEntry) -> isize {
    counted_bin(NonNull::from(dep)).inc_refc_read()
}

pub(super) fn de_refc_inc(dep: &DistEntry) {
    counted_bin(NonNull::from(dep)).inc_refc();
}

pub(super) fn de_refc_dec_read(dep: &DistEntry) -> isize {
    counted_bin(NonNull::from(dep)).dec_refc_read()
}

pub(super) fn de_refc_dec(dep: &DistEntry) {
    // Releases the caller's count (`erts_bin_release(ErtsDistEntry2Bin(dep))`).
    drop(ManuallyDrop::into_inner(counted_bin(NonNull::from(dep))));
}

/// Retain a `MagicBin` count on `ErtsDistEntry2Bin(dep)` for `erts_build_dhandle`.
// Port of erts/emulator/beam/erl_node_tables.c:404-412 (erts_build_dhandle), OTP-29.1.1.
pub(super) fn retain_dist_entry_magic_bin(dep: &DistEntry) -> MagicBin {
    let bin = counted_bin(NonNull::from(dep));
    if bin.inc_refc_read() < 2 {
        bin.inc_refc();
    }
    ManuallyDrop::into_inner(bin)
}

/// Allocate one `ERTS_ALC_T_DIST_ENTRY` magic binary owning `entry` with `refc = -1`.
// Port of erts/emulator/beam/erl_node_tables.c:151 (dist_table_alloc), OTP-29.1.1.
pub(super) fn alloc_dist_entry(entry: DistEntry) -> *mut DistEntry {
    let mut refn = [0u32; 3];
    crate::unique::erts_make_magic_ref_in_array(&mut refn);
    MagicBin::create_table_owned(ErtsAlcType::DIST_ENTRY, entry, refn, -1).as_ptr()
}

/// Free the entry's magic binary after `hash_erase` unlinks it from `erts_dist_table`.
// Port of erts/emulator/beam/erl_node_tables.c:233 (dist_table_free), OTP-29.1.1.
pub(super) fn free_dist_entry(ptr: *mut DistEntry) {
    let dep = NonNull::new(ptr).expect("live DistEntry pointer");
    debug_assert_eq!(counted_bin(dep).signed_refc(), -1);
    // SAFETY: `hash_erase` holds `erts_dist_table_rwmtx` and verified `refc == -1`, so no counted
    // reader can reach this entry after it is unlinked; `erts_bin_free` runs
    // `erts_dist_entry_destructor` to drop `DistEntry` and `erts_magic_binary_free` to free it.
    unsafe { MagicBin::free_table_owned(dep) };
}

pub(crate) fn dist_entry_into_raw(dep: DistEntryRef) -> *mut DistEntry {
    let dep = ManuallyDrop::new(dep);
    dep.0 as *mut DistEntry
}

pub(crate) fn dist_entry_from_raw(dep: *mut DistEntry) -> DistEntryRef {
    DistEntryRef(dep as usize)
}

/// Clone the entry reference held by `erts_this_node`, an external term, or a port.
// Port of erts/emulator/beam/erl_node_tables.c:110 (erts_ref_dist_entry), OTP-29.1.1.
pub(crate) fn dist_entry_ref_from_addr(addr: usize) -> Option<DistEntryRef> {
    if addr == 0 {
        return None;
    }
    let dep = addr as *mut DistEntry;
    with_dist_entry(dep, |entry| {
        if de_refc_inc_read(entry) == 1 {
            de_refc_inc(entry);
        }
    });
    Some(DistEntryRef(addr))
}

/// `erts_find_or_insert_dist_entry(sysname)`: one owned `DistEntry` reference.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_find_or_insert_dist_entry(sysname: u64) -> *mut c_void {
    // SAFETY: the term crate supplies the tagged atom word from `ErlNode.sysname`.
    let sysname = unsafe { Term::from_raw_bits(sysname) }
        .as_atom()
        .expect("ErlNode sysname is an atom");
    let dep = find_or_insert_dist_entry(sysname);
    dist_entry_into_raw(dep).cast()
}

/// `erts_deref_dist_entry`: release a reference owned by an `ErlNode` or external descriptor.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_deref_dist_entry(dep: *mut c_void) {
    drop(dist_entry_from_raw(dep.cast()));
}

/// `erts_ref_dist_entry`: retain a distribution entry.
// Port of erts/emulator/beam/erl_node_tables.c:110 (erts_ref_dist_entry), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_ref_dist_entry(dep: *mut c_void) {
    with_dist_entry(dep.cast(), |entry| {
        if de_refc_inc_read(entry) == 1 {
            de_refc_inc(entry);
        }
    });
}

// Port of erts/emulator/beam/erl_node_tables.c (erts_dist_table, erts_dist_table_rwmtx),
// OTP-29.1.1.
struct DistTable(UnsafeCell<arinsal_term::Hash>);

// SAFETY: every access to the table holds ERTS_DIST_TABLE_RWMTX.
unsafe impl Sync for DistTable {}

static ERTS_DIST_TABLE_RWMTX: OnceLock<ErtsRwMtx> = OnceLock::new();
static ERTS_DIST_TABLE: OnceLock<DistTable> = OnceLock::new();

/// Initializes `erts_dist_table` and its frequent-read lock.
// Port of erts/emulator/beam/erl_node_tables.c (erts_init_node_tables), OTP-29.1.1.
pub(super) fn init_dist_table() {
    let lock = ErtsRwMtx::with_options(EthrRwMutexOptions {
        kind: EthrRwMutexType::FrequentRead,
        lived: EthrRwMutexLived::Long,
        ..Default::default()
    });
    assert!(ERTS_DIST_TABLE_RWMTX.set(lock).is_ok());
    let table = arinsal_term::Hash::init(ErtsAlcType::DIST_TABLE, 11);
    assert!(
        ERTS_DIST_TABLE
            .set(DistTable(UnsafeCell::new(table)))
            .is_ok()
    );
}

fn erts_dist_table_rwmtx() -> Pin<&'static ErtsRwMtx> {
    Pin::static_ref(
        ERTS_DIST_TABLE_RWMTX
            .get()
            .expect("erts_init_node_tables has run"),
    )
}

fn erts_dist_table() -> *mut arinsal_term::Hash {
    ERTS_DIST_TABLE
        .get()
        .expect("erts_init_node_tables has run")
        .0
        .get()
}

/// `erts_dist_table` under the read lock of `erts_dist_table_rwmtx`.
pub(super) struct DistTableRead {
    _held: EthrRwMutexReadGuard<'static>,
}

/// `erts_dist_table` under the write lock of `erts_dist_table_rwmtx`.
pub(super) struct DistTableWrite {
    _held: EthrRwMutexWriteGuard<'static>,
}

pub(super) fn dist_table_rlock() -> DistTableRead {
    DistTableRead {
        _held: erts_dist_table_rwmtx().read(),
    }
}

pub(super) fn dist_table_rwlock() -> DistTableWrite {
    DistTableWrite {
        _held: erts_dist_table_rwmtx().write(),
    }
}

impl Deref for DistTableRead {
    type Target = arinsal_term::Hash;

    fn deref(&self) -> &Self::Target {
        // SAFETY: the read lock excludes writers for the guard's lifetime.
        unsafe { &*erts_dist_table() }
    }
}

impl Deref for DistTableWrite {
    type Target = arinsal_term::Hash;

    fn deref(&self) -> &Self::Target {
        // SAFETY: the write lock excludes every other reader and writer.
        unsafe { &*erts_dist_table() }
    }
}

impl DerefMut for DistTableWrite {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: the write lock and the exclusive guard borrow make this the only reference.
        unsafe { &mut *erts_dist_table() }
    }
}

// Port of erts/emulator/beam/dist.c (nodes_monitors, nodes_monitors_mtx), OTP-29.1.1.
struct NodesMonitors(UnsafeCell<crate::proc_create::TargetMonitorList>);

// SAFETY: every access to the list holds NODES_MONITORS_MTX.
unsafe impl Sync for NodesMonitors {}

static NODES_MONITORS_MTX: ErtsMtx = ErtsMtx::new();
static NODES_MONITORS: OnceLock<NodesMonitors> = OnceLock::new();

/// Initializes the empty `nodes_monitors` list.
// Port of erts/emulator/beam/dist.c (init_nodes_monitors), OTP-29.1.1.
pub(super) fn init_nodes_monitors() {
    let list = crate::proc_create::TargetMonitorList::default();
    assert!(
        NODES_MONITORS
            .set(NodesMonitors(UnsafeCell::new(list)))
            .is_ok()
    );
}

/// `nodes_monitors` under `nodes_monitors_mtx`.
pub(super) struct NodesMonitorsLocked {
    _held: EthrMutexGuard<'static>,
}

pub(super) fn lock_nodes_monitors() -> NodesMonitorsLocked {
    NodesMonitorsLocked {
        _held: Pin::static_ref(&NODES_MONITORS_MTX).lock(),
    }
}

fn nodes_monitors() -> *mut crate::proc_create::TargetMonitorList {
    NODES_MONITORS.get().expect("init_dist has run").0.get()
}

impl Deref for NodesMonitorsLocked {
    type Target = crate::proc_create::TargetMonitorList;

    fn deref(&self) -> &Self::Target {
        // SAFETY: `_held` excludes every other access to the list.
        unsafe { &*nodes_monitors() }
    }
}

impl DerefMut for NodesMonitorsLocked {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: `_held` and the exclusive guard borrow make this the only reference.
        unsafe { &mut *nodes_monitors() }
    }
}
