//! Raw `DistEntry *` operations from erl_node_tables.c.

use super::{DeList, DistEntry, DistEntryPtr, DistEntryRef, find_or_insert_dist_entry};
use arinsal_alloc::ethread::{
    ErtsMtx, ErtsRwMtx, ErtsRwMtxStatic, EthrMutexGuard, EthrRwMutexLived, EthrRwMutexOptions,
    EthrRwMutexReadGuard, EthrRwMutexType, EthrRwMutexWriteGuard,
};
use arinsal_alloc::typed::ErtsAlcType;
use arinsal_term::DistEntryHead;
use arinsal_term::raw::node_table::{DeOwned, Exclusive};
use arinsal_term::{MagicBin, MagicDestructor, MagicPayload, Term, ZeroCountMagicBin};
use arinsal_thr_progress::InitOnceStatic;
use arinsal_thr_progress::erts_cache_aligned;
use std::cell::UnsafeCell;
use std::mem::ManuallyDrop;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::atomic::Ordering;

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
pub(super) fn dist_entry_ref(dep: &NonNull<DistEntry>) -> &DistEntry {
    // SAFETY: a counted owner, the source term, or thread progress keeps the entry live.
    unsafe { dep.as_ref() }
}

// SAFETY: entries have atomic or lock-guarded fields. Sending a pointer does not extend its
// lifetime. The count in DistEntryRef or the live source term in an exported send context does.
unsafe impl Send for DistEntryPtr {}
// SAFETY: with that lifetime protection, shared access reaches only atomic or lock-guarded fields.
unsafe impl Sync for DistEntryPtr {}

const _: () = assert!(std::mem::offset_of!(DistEntry, head) == 0);

// SAFETY: `DistEntry` is `#[repr(C)]` with `head` first (asserted above), it is the only
// `DistEntryOuter`, and `DistTableFunctions::alloc` stores the head it gets in `head`.
unsafe impl arinsal_term::raw::node_table::DistEntryOuter for DistEntry {}

/// `DistEntry *` of the `edep->dep` external.c holds: the entry whose first field is `head`.
pub(crate) fn dist_entry_of_head(head: &arinsal_term::DistEntryHead) -> &DistEntry {
    head.outer::<DistEntry>()
}

/// Access an entry while the caller's table lock, timer callback or reference keeps its
/// allocation live.
pub(super) fn with_dist_entry<R>(
    dep: *mut DistEntry,
    f: impl for<'a> FnOnce(&'a DistEntry) -> R,
) -> R {
    // SAFETY: table lookups and the `erts_*_dist_entries` list walks call this while holding
    // `erts_dist_table_rwmtx`; the delete callback calls it before it can remove the entry,
    // while the hash table still owns the allocation. `erts_this_dist_entry` holds a reference
    // of its own, which `erts_set_this_node` releases only under a thread-progress block,
    // and the entry is freed through a thread-progress later op after that.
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

pub(super) fn de_refc_inc_if_zero(dep: &DistEntry) {
    counted_bin(NonNull::from(dep)).inc_refc_if_zero();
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

/// Allocate one `ERTS_ALC_T_DIST_ENTRY` magic binary owning the entry `build` makes, with
/// `refc = -1`.
// Port of erts/emulator/beam/erl_node_tables.c:151 (dist_table_alloc), OTP-29.1.1.
pub(super) fn alloc_dist_entry(
    sysname: arinsal_term::Atom,
    connection_id: u32,
    build: impl FnOnce(arinsal_term::DistEntryHead) -> DistEntry,
) -> *mut DistEntry {
    let mut refn = [0u32; 3];
    crate::unique::erts_make_magic_ref_in_array(&mut refn);
    arinsal_term::raw::node_table::alloc_dist_entry(sysname, connection_id, refn, build).as_ptr()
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
    ManuallyDrop::new(dep).0.as_ptr()
}

pub(crate) fn dist_entry_from_raw(dep: *mut DistEntry) -> DistEntryRef {
    DistEntryRef(DistEntryPtr::from_ptr(dep).expect("a counted DistEntry *"))
}

/// `(DistEntry *) erts_prtsd_get(prt, ERTS_PRTSD_DIST_ENTRY)`: the entry a distribution port
/// controls, NULL for other ports. Read without a count, as erts does: the slot owns one,
/// released by `erts_deliver_port_exit` under `prt->lock`, and a dropped last count frees the
/// entry only after thread progress.
// Port of erts/emulator/beam/erl_port.h (erts_prtsd_get), dist.c (erts_dist_command), and
// io.c (erts_deliver_port_exit), OTP-29.1.1.
pub(crate) fn port_dist_entry(port: &crate::drv::Port) -> Option<&DistEntry> {
    let dep = port
        .erts_prtsd_get(crate::drv::ERTS_PRTSD_DIST_ENTRY)
        .cast::<DistEntry>();
    // SAFETY: a non-NULL slot holds a counted `DistEntry *` (`setnode_3`); its count is
    // released only by the port's exit under `prt->lock`, and the entry's memory outlives the
    // caller's port task or lock through the thread-progress delayed delete.
    unsafe { dep.as_ref() }
}

/// Clone the entry reference held by `erts_this_node`, an external term, or a port; `None`
/// for a NULL `DistEntry *`.
// Port of erts/emulator/beam/erl_node_tables.c:110 (erts_ref_dist_entry), OTP-29.1.1.
pub(crate) fn dist_entry_ref_from_ptr(dep: *mut DistEntry) -> Option<DistEntryRef> {
    (!dep.is_null()).then(|| with_dist_entry(dep, DistEntryRef::from_live))
}

/// `erts_find_or_insert_dist_entry(sysname)`: one owned `DistEntry` reference.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_find_or_insert_dist_entry(sysname: u64) -> NonNull<DistEntryHead> {
    // SAFETY: the term crate supplies the tagged atom word from `ErlNode.sysname`.
    let sysname = unsafe { Term::from_raw_bits(sysname) }
        .as_atom()
        .expect("ErlNode sysname is an atom");
    // `DistEntry` starts with its head.
    ManuallyDrop::new(find_or_insert_dist_entry(sysname))
        .0
        .0
        .cast()
}
const _: arinsal_term::raw::ErtsFindOrInsertDistEntryFn = erts_find_or_insert_dist_entry;

/// `erts_deref_dist_entry`: release a reference owned by an `ErlNode` or external descriptor.
///
/// # Safety
/// `dep` is a live `DistEntry` and the caller owns one reference to it, which this releases.
#[unsafe(no_mangle)]
pub unsafe extern "Rust" fn erts_deref_dist_entry(dep: NonNull<DistEntryHead>) {
    drop(DistEntryRef(DistEntryPtr(dep.cast())));
}
const _: arinsal_term::raw::ErtsDerefDistEntryFn = erts_deref_dist_entry;

/// `erts_ref_dist_entry`: retain a distribution entry.
///
/// # Safety
/// `dep` is a live `DistEntry` the caller holds a reference to.
// Port of erts/emulator/beam/erl_node_tables.c:110 (erts_ref_dist_entry), OTP-29.1.1.
#[unsafe(no_mangle)]
pub unsafe extern "Rust" fn erts_ref_dist_entry(dep: NonNull<DistEntryHead>) {
    // The caller keeps the reference it took as a raw `DistEntry *`.
    std::mem::forget(with_dist_entry(
        dep.cast::<DistEntry>().as_ptr(),
        DistEntryRef::from_live,
    ));
}
const _: arinsal_term::raw::ErtsRefDistEntryFn = erts_ref_dist_entry;

/// `erts_dist_table` and the `erts_*_dist_entries` lists with their counts, all protected by
/// `erts_dist_table_rwmtx`.
// Port of erts/emulator/beam/erl_node_tables.c (erts_dist_table, erts_dist_table_rwmtx,
// erts_{hidden,visible,pending,not_connected}_dist_entries, erts_no_of_*_dist_entries),
// OTP-29.1.1.
pub(crate) struct DistTables {
    pub(super) hash: arinsal_term::Hash<super::DistTableFunctions>,
    /// List heads, indexed by `DeList`; relaxed atomics written under the write lock.
    heads: [std::sync::atomic::AtomicPtr<DistEntry>; 4],
    /// `erts_no_of_*_dist_entries`, indexed by `DeList`.
    counts: [isize; 4],
}

struct DistTable(UnsafeCell<DistTables>);

// SAFETY: every access to the table holds ERTS_DIST_TABLE_RWMTX.
unsafe impl Sync for DistTable {}

erts_cache_aligned! {
    static ERTS_DIST_TABLE_RWMTX: ErtsRwMtxStatic = ErtsRwMtxStatic::new();
}
erts_cache_aligned! {
    static ERTS_DIST_TABLE: InitOnceStatic<DistTable> = InitOnceStatic::new();
}

/// Initializes `erts_dist_table` and its frequent-read lock.
// Port of erts/emulator/beam/erl_node_tables.c (erts_init_node_tables), OTP-29.1.1.
pub(super) fn init_dist_table() {
    ERTS_DIST_TABLE_RWMTX.init(EthrRwMutexOptions {
        kind: EthrRwMutexType::FrequentRead,
        lived: EthrRwMutexLived::Long,
        ..Default::default()
    });
    let table = DistTables {
        hash: arinsal_term::Hash::init(
            ErtsAlcType::DIST_TABLE,
            "dist_table",
            11,
            super::DistTableFunctions,
        ),
        heads: std::array::from_fn(|_| std::sync::atomic::AtomicPtr::new(std::ptr::null_mut())),
        counts: [0; 4],
    };
    ERTS_DIST_TABLE.init(DistTable(UnsafeCell::new(table)));
}

fn erts_dist_table_rwmtx() -> Pin<&'static ErtsRwMtx> {
    ERTS_DIST_TABLE_RWMTX.get()
}

fn erts_dist_table() -> *mut DistTables {
    ERTS_DIST_TABLE.get().0.get()
}

/// `erts_dist_table_info(to, to_arg)`: `hash_info` of `erts_dist_table`, under the read lock
/// unless crash dumping.
// Port of erts/emulator/beam/erl_node_tables.c (erts_dist_table_info), OTP-29.1.1.
pub(crate) fn erts_dist_table_info(to: &mut impl std::io::Write) {
    let lock = !crate::erl_crash_dump::erts_is_crash_dumping();
    let _guard = lock.then(|| erts_dist_table_rwmtx().read());
    // SAFETY: the read lock excludes writers; without it this is the crash-dumping thread and
    // every other thread is suspended, so the hash is not changed while it is printed.
    unsafe { &(*erts_dist_table()).hash }.hash_info(to);
}

impl DistTables {
    /// `erts_no_of_*_dist_entries`.
    pub(crate) fn count(&self, list: DeList) -> isize {
        self.counts[list as usize]
    }

    /// `for (dep = erts_*_dist_entries; dep; dep = dep->next)`.
    pub(crate) fn walk(&self, list: DeList, mut visit: impl FnMut(&DistEntry)) {
        let mut dep = self.heads[list as usize].load(Ordering::Relaxed);
        // An entry on a list stays allocated until `dist_table_free` unlinks it under the
        // write lock, which this `&self` borrow of a held guard excludes.
        while !dep.is_null() {
            dep = with_dist_entry(dep, |entry| {
                visit(entry);
                entry.next.load(Ordering::Relaxed)
            });
        }
    }

    /// Link `dep` in at the head of `list` (`dep->next = head; head->prev = dep; head = dep`).
    pub(super) fn link(&mut self, list: DeList, dep: &DistEntry) {
        let head = self.heads[list as usize].load(Ordering::Relaxed);
        let ptr = std::ptr::from_ref(dep).cast_mut();
        dep.prev.store(std::ptr::null_mut(), Ordering::Relaxed);
        dep.next.store(head, Ordering::Relaxed);
        if !head.is_null() {
            with_dist_entry(head, |head| {
                debug_assert!(head.prev.load(Ordering::Relaxed).is_null());
                head.prev.store(ptr, Ordering::Relaxed);
            });
        }
        self.heads[list as usize].store(ptr, Ordering::Relaxed);
        self.counts[list as usize] += 1;
    }

    /// Unlink `dep` from `list`.
    pub(super) fn unlink(&mut self, list: DeList, dep: &DistEntry) {
        let next = dep.next.load(Ordering::Relaxed);
        let prev = dep.prev.load(Ordering::Relaxed);
        if prev.is_null() {
            debug_assert_eq!(
                self.heads[list as usize].load(Ordering::Relaxed),
                std::ptr::from_ref(dep).cast_mut()
            );
            self.heads[list as usize].store(next, Ordering::Relaxed);
        } else {
            with_dist_entry(prev, |prev| prev.next.store(next, Ordering::Relaxed));
        }
        if !next.is_null() {
            with_dist_entry(next, |next| next.prev.store(prev, Ordering::Relaxed));
        }
        debug_assert!(self.counts[list as usize] > 0);
        self.counts[list as usize] -= 1;
    }
}

/// `erts_dist_table` under the read lock of `erts_dist_table_rwmtx`, or without it where erts
/// reads it unlocked: while crash dumping, or with thread progress blocked.
pub(crate) struct DistTableRead {
    _held: Option<EthrRwMutexReadGuard<'static>>,
}

/// `erts_dist_table` under the write lock of `erts_dist_table_rwmtx`.
pub(super) struct DistTableWrite {
    _held: EthrRwMutexWriteGuard<'static>,
}

pub(super) fn dist_table_rlock() -> DistTableRead {
    dist_table_read(true)
}

/// `if (lock) erts_rwmtx_rlock(&erts_dist_table_rwmtx)`: the read lock only when `lock`. erts
/// passes `!ERTS_IS_CRASH_DUMPING` (erl_node_tables.c erts_dist_table_size), or reads the
/// lists with no lock while thread progress is blocked (dist.c print_suspended_on_de and
/// distribution_info, which `system_info(dist)` runs blocked and the crash dump runs too).
pub(super) fn dist_table_read(lock: bool) -> DistTableRead {
    debug_assert!(
        lock || crate::erl_crash_dump::erts_is_crash_dumping()
            || arinsal_thr_progress::erts_thr_progress_is_blocking()
    );
    DistTableRead {
        _held: lock.then(|| erts_dist_table_rwmtx().read()),
    }
}

pub(super) fn dist_table_rwlock() -> DistTableWrite {
    DistTableWrite {
        _held: erts_dist_table_rwmtx().write(),
    }
}

impl Deref for DistTableRead {
    type Target = DistTables;

    fn deref(&self) -> &Self::Target {
        // SAFETY: the read lock excludes writers for the guard's lifetime; without it the
        // caller crash dumps or blocks thread progress (`dist_table_read`), so every other
        // managed thread, every writer of the table among them, is blocked.
        unsafe { &*erts_dist_table() }
    }
}

impl Deref for DistTableWrite {
    type Target = DistTables;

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

erts_cache_aligned! {
    static NODES_MONITORS_MTX: ErtsMtx = ErtsMtx::new();
}
erts_cache_aligned! {
    static NODES_MONITORS: InitOnceStatic<NodesMonitors> = InitOnceStatic::new();
}

/// Initializes the empty `nodes_monitors` list.
// Port of erts/emulator/beam/dist.c (init_nodes_monitors), OTP-29.1.1.
pub(super) fn init_nodes_monitors() {
    let list = crate::proc_create::TargetMonitorList::default();
    NODES_MONITORS.init(NodesMonitors(UnsafeCell::new(list)));
}

/// `nodes_monitors` under `nodes_monitors_mtx`.
pub(super) struct NodesMonitorsLocked {
    _held: EthrMutexGuard<'static>,
}

pub(super) fn lock_nodes_monitors() -> NodesMonitorsLocked {
    NodesMonitorsLocked {
        _held: Pin::static_ref(&*NODES_MONITORS_MTX).lock(),
    }
}

fn nodes_monitors() -> *mut crate::proc_create::TargetMonitorList {
    NODES_MONITORS.get().0.get()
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

/// `dep` with `erts_de_rlock` held.
pub(crate) type DeReadLock<'a> = arinsal_term::raw::node_table::DeReadLock<'a, super::NodeEntry>;
/// `dep` with `erts_de_rwlock` held.
pub(crate) type DeWriteLock<'a> = arinsal_term::raw::node_table::DeWriteLock<'a, super::NodeEntry>;
/// `dep` with `dep->qlock` held.
pub(crate) type DeQLock<'a> = Exclusive<'a, EthrMutexGuard<'a>, super::DistOutQueue>;

/// A lock field of a `DistEntry`, pinned where the entry lives.
fn pinned<T>(lock: &T) -> Pin<&T> {
    // SAFETY: a `DistEntry` is the inline payload of its magic binary and never moves, so
    // neither do its lock fields.
    unsafe { Pin::new_unchecked(lock) }
}

impl DistEntry {
    /// `erts_de_rlock(dep)`.
    // Port of erts/emulator/beam/dist.h (erts_de_rlock), OTP-29.1.1.
    pub(crate) fn rlock(&self) -> DeReadLock<'_> {
        // SAFETY: `entry` holds this entry's other fields under `dep->rwmtx`.
        unsafe { self.head.rlock_with(&self.entry) }
    }

    /// `erts_de_rwlock(dep)`.
    // Port of erts/emulator/beam/dist.h (erts_de_rwlock), OTP-29.1.1.
    pub(crate) fn rwlock(&self) -> DeWriteLock<'_> {
        // SAFETY: `entry` holds this entry's other fields under `dep->rwmtx`.
        unsafe { self.head.rwlock_with(&self.entry) }
    }

    /// `erts_mtx_lock(&dep->qlock)`.
    pub(crate) fn qlock(&self) -> DeQLock<'_> {
        // SAFETY: `dep->qlock` protects `out_queue`.
        unsafe { self.out_queue.locked_exclusive(pinned(&self.qlock).lock()) }
    }

    /// `dep->suspended` and the rest of what `dep->qlock` protects, read without the lock as
    /// dist.c print_suspended_on_de does: the caller blocks thread progress, so no managed
    /// thread holds or takes `qlock`.
    // Port of erts/emulator/beam/dist.c (print_suspended_on_de), OTP-29.1.1.
    pub(crate) fn out_queue_blocked(&self) -> &super::DistOutQueue {
        debug_assert!(
            arinsal_thr_progress::erts_thr_progress_is_blocking()
                || crate::erl_crash_dump::erts_is_crash_dumping()
        );
        // SAFETY: every writer of the queue is a managed thread holding `qlock`; with thread
        // progress blocked none of them runs while the borrow of `self` lives.
        unsafe { &*self.out_queue.as_ptr() }
    }
}

impl DistEntry {
    /// `dep->cache` and `dep->finalized_out_queue` as `erts_dist_command` reads them: without
    /// `dep->rwmtx`, under the lock of the controlling port. Both change only under the write
    /// lock at connection setup and teardown, which for a port controller run with the port
    /// locked (`setnode_3`, `erts_do_net_exits`), so the port lock excludes those writers.
    // Port of erts/emulator/beam/dist.c (erts_dist_command: dep->finalized_out_queue,
    // erts_encode_ext_dist_header_finalize(ob, dep, ...)), OTP-29.1.1.
    pub(crate) fn with_port_controller<R>(
        &self,
        f: impl FnOnce(
            Option<&super::ErtsDistCache>,
            &DeOwned<arinsal_external::dist::ErtsDistOutputQueue>,
        ) -> R,
    ) -> R {
        let entry = self.entry.as_ptr();
        // SAFETY: the port lock the caller holds excludes the writers of both fields (see
        // above); `finalized_out_queue` is read through a raw place projection and is a
        // `DeOwned` cell owned by the port controller.
        let (cache, finalized_out_queue) = unsafe {
            (
                self.head.port_controller_cache(),
                &*std::ptr::addr_of!((*entry).finalized_out_queue),
            )
        };
        f(cache, finalized_out_queue)
    }
}

/// `erts_schedule_misc_aux_work(1, (void (*)(void *))schedule_delete_dist_entry, (void *) dep)`.
// Port of erts/emulator/beam/erl_node_tables.c (schedule_delete_dist_entry), OTP-29.1.1.
pub(super) fn schedule_delete_dist_entry_on_scheduler_1(dep: *mut DistEntry) {
    // SAFETY: the entry's refc reached zero and its deletion is pending, so it stays allocated
    // until `schedule_delete_dist_entry` runs on scheduler 1, which takes the same `dep`.
    unsafe { crate::erts_schedule_misc_aux_work(1, schedule_delete_dist_entry, dep.cast()) };
}

// Port of erts/emulator/beam/erl_node_tables.c (schedule_delete_dist_entry), OTP-29.1.1.
unsafe fn schedule_delete_dist_entry(vdep: *mut std::ffi::c_void) {
    super::erts_schedule_delete_dist_entry(vdep.cast());
}

/// Schedule the local node shutdown on the scheduler that dropped the last node reference.
// Port of erts/emulator/beam/dist.c:881 (dec_no_nodes), OTP-29.1.1.
pub(super) fn schedule_set_node_not_alive(tid: usize) {
    // SAFETY: set_node_not_alive ignores the NULL argument.
    unsafe { crate::erts_schedule_misc_aux_work(tid, set_node_not_alive, std::ptr::null_mut()) };
}

/// Port of erts/emulator/beam/dist.c:854 (set_node_not_alive), OTP-29.1.1: the node goes back
/// to `nonode@nohost` under the thread-progress block and its nodes monitors get nodedown.
fn set_node_not_alive(_arg: *mut std::ffi::c_void) {
    // SAFETY: this normal scheduler passes no progress point before reading the current
    // entry's sysname. The local node keeps the entry referenced until thread progress blocks.
    let dep = unsafe { &*super::erts_this_dist_entry() };
    let nodename = Term::atom(dep.sysname);
    debug_assert_eq!(super::NO_NODES.load(Ordering::Relaxed), 0);
    crate::thr_progress::erts_thr_progress_block();
    super::set_this_node(arinsal_term::atoms::NONAME, 0);
    super::set_alive(false);
    super::send_nodes_mon_msgs(
        Term::atom(arinsal_term::atoms::NODEDOWN),
        nodename,
        u32::MAX,
        Term::atom(arinsal_term::atoms::VISIBLE),
        super::NODEDOWN.term(),
    );
    let (_, fragment) = super::NODEDOWN.take();
    crate::thr_progress::erts_thr_progress_unblock();
    drop(fragment);
}
