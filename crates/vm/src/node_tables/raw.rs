//! Raw `DistEntry *` operations from erl_node_tables.c.

use super::{DeList, DistEntry, DistEntryRef, find_or_insert_dist_entry};
use arinsal_alloc::ethread::{
    ErtsMtx, ErtsRwMtx, EthrMutexGuard, EthrRwMutexLived, EthrRwMutexOptions, EthrRwMutexReadGuard,
    EthrRwMutexType, EthrRwMutexWriteGuard,
};
use arinsal_alloc::typed::ErtsAlcType;
use arinsal_term::{MagicBin, MagicDestructor, MagicPayload, Term, ZeroCountMagicBin};
use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::OnceLock;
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
pub(super) fn dist_entry_ref(dep: &DistEntryRef) -> &DistEntry {
    // SAFETY: a `DistEntryRef` owns one erts reference, so the table cannot remove this entry.
    unsafe { &*(dep.0 as *const DistEntry) }
}

/// `struct dist_entry_`'s leading fields for a new entry.
pub(super) fn dist_entry_head(sysname: arinsal_term::Atom) -> arinsal_term::DistEntryHead {
    // SAFETY: the head becomes `DistEntry.head`, the first field of the `#[repr(C)]` entry,
    // and is never moved out of it.
    unsafe { arinsal_term::DistEntryHead::new(sysname) }
}

const _: () = assert!(std::mem::offset_of!(DistEntry, head) == 0);

/// `DistEntry *` of the `edep->dep` external.c holds: the entry whose first field is `head`.
pub(crate) fn dist_entry_of_head(head: &arinsal_term::DistEntryHead) -> &DistEntry {
    // SAFETY: every `DistEntryHead` is the first field of a `#[repr(C)] DistEntry`
    // (`dist_entry_head`), so the head's address is the entry's, live for the borrow.
    unsafe { &*std::ptr::from_ref(head).cast::<DistEntry>() }
}

/// Access an entry while the caller's table lock or timer callback keeps its allocation live.
pub(super) fn with_dist_entry<R>(
    dep: *mut DistEntry,
    f: impl for<'a> FnOnce(&'a DistEntry) -> R,
) -> R {
    // SAFETY: table lookups and the `erts_*_dist_entries` list walks call this while holding
    // `erts_dist_table_rwmtx`; the delete callback calls it before it can remove the entry,
    // while the hash table still owns the allocation.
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
    Some(with_dist_entry(
        addr as *mut DistEntry,
        DistEntryRef::from_live,
    ))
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
const _: arinsal_term::raw::ErtsFindOrInsertDistEntryFn = erts_find_or_insert_dist_entry;

/// `erts_deref_dist_entry`: release a reference owned by an `ErlNode` or external descriptor.
///
/// # Safety
/// `dep` is a live `DistEntry` and the caller owns one reference to it, which this releases.
#[unsafe(no_mangle)]
pub unsafe extern "Rust" fn erts_deref_dist_entry(dep: *mut c_void) {
    drop(dist_entry_from_raw(dep.cast()));
}
const _: arinsal_term::raw::ErtsDerefDistEntryFn = erts_deref_dist_entry;

/// `erts_ref_dist_entry`: retain a distribution entry.
///
/// # Safety
/// `dep` is a live `DistEntry` the caller holds a reference to.
// Port of erts/emulator/beam/erl_node_tables.c:110 (erts_ref_dist_entry), OTP-29.1.1.
#[unsafe(no_mangle)]
pub unsafe extern "Rust" fn erts_ref_dist_entry(dep: *mut c_void) {
    // The caller keeps the reference it took as a raw `DistEntry *`.
    std::mem::forget(with_dist_entry(dep.cast(), DistEntryRef::from_live));
}
const _: arinsal_term::raw::ErtsRefDistEntryFn = erts_ref_dist_entry;

/// `erts_dist_table` and the `erts_*_dist_entries` lists with their counts, all protected by
/// `erts_dist_table_rwmtx`.
// Port of erts/emulator/beam/erl_node_tables.c (erts_dist_table, erts_dist_table_rwmtx,
// erts_{hidden,visible,pending,not_connected}_dist_entries, erts_no_of_*_dist_entries),
// OTP-29.1.1.
pub(crate) struct DistTables {
    pub(super) hash: arinsal_term::Hash,
    /// List heads, indexed by `DeList`; relaxed atomics written under the write lock.
    heads: [std::sync::atomic::AtomicPtr<DistEntry>; 4],
    /// `erts_no_of_*_dist_entries`, indexed by `DeList`.
    counts: [isize; 4],
}

struct DistTable(UnsafeCell<DistTables>);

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
    let table = DistTables {
        hash: arinsal_term::Hash::init(ErtsAlcType::DIST_TABLE, 11),
        heads: std::array::from_fn(|_| std::sync::atomic::AtomicPtr::new(std::ptr::null_mut())),
        counts: [0; 4],
    };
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

fn erts_dist_table() -> *mut DistTables {
    ERTS_DIST_TABLE
        .get()
        .expect("erts_init_node_tables has run")
        .0
        .get()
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

/// `erts_dist_table` under the read lock of `erts_dist_table_rwmtx`.
pub(crate) struct DistTableRead {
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
    type Target = DistTables;

    fn deref(&self) -> &Self::Target {
        // SAFETY: the read lock excludes writers for the guard's lifetime.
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

/// A `DistEntry` field behind one of its locks. The fields `rwmtx` protects live in one cell
/// (`entry`), as does what `qlock` protects (`out_queue`). Inside `entry`, a field erts writes
/// while holding only `erts_de_rlock(dep)` has its own cell: the connection has one
/// controller (`dep->cid`: `opts`, `tmp_out_queue`, `finalized_out_queue`, the cache's
/// `out_arr`) and one input handler (`sequences`, the cache's `in_arr`), and each touches
/// only its own fields ([`DeOwned::with`]). Every other writer holds `erts_de_rwlock(dep)`.
// Port of erts/emulator/beam/erl_node_tables.h (struct dist_entry_: rwmtx, qlock) and the
// fields dist.c (dist_ctrl_set_opt_3, dist_ctrl_get_data_1, erts_dist_command,
// erts_net_message) and external.c (erts_prepare_dist_ext) write under `erts_de_rlock`,
// OTP-29.1.1.
pub(crate) struct DeOwned<T>(UnsafeCell<T>);

// SAFETY: a shared `DeOwned` is reached only through its lock's guards (`locked_*`) or, for
// a field with a single owner, through `with` by that owner (type doc).
unsafe impl<T: Send> Sync for DeOwned<T> {}

impl<T> DeOwned<T> {
    pub(crate) const fn new(value: T) -> Self {
        Self(UnsafeCell::new(value))
    }

    /// The field under `erts_de_rwlock(dep)`.
    pub(crate) fn get_mut(&mut self) -> &mut T {
        self.0.get_mut()
    }

    /// The field under `erts_de_rlock(dep)`, used by its owner: the connection's controller or
    /// its input handler.
    pub(crate) fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        // SAFETY: erts' ownership rule for this field (type doc) makes the caller the only
        // thread touching it while it holds the read lock; writers hold the write lock, which
        // excludes the caller. The closure scope keeps the borrow from escaping.
        f(unsafe { &mut *self.0.get() })
    }

    /// The cell's value for as long as `held`, a read guard of the lock protecting it, lives.
    fn locked_shared<'a, G>(&'a self, held: G) -> Shared<'a, G, T> {
        // SAFETY: `held` is the read guard of the cell's lock (callers below), which excludes
        // every writer for `'a`.
        let data = unsafe { &*self.0.get() };
        Shared { _held: held, data }
    }

    /// The cell's value for as long as `held`, the exclusive guard of its lock, lives.
    fn locked_exclusive<'a, G>(&'a self, held: G) -> Exclusive<'a, G, T> {
        // SAFETY: `held` is the write or mutex guard of the cell's lock (callers below), which
        // excludes every other access for `'a`.
        let data = unsafe { &mut *self.0.get() };
        Exclusive { _held: held, data }
    }
}

impl<T: Default> Default for DeOwned<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> std::fmt::Debug for DeOwned<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DeOwned(..)")
    }
}

/// A locked cell's value under a read guard.
pub(crate) struct Shared<'a, G, T> {
    _held: G,
    data: &'a T,
}

/// A locked cell's value under an exclusive guard.
pub(crate) struct Exclusive<'a, G, T> {
    _held: G,
    data: &'a mut T,
}

impl<G, T> Deref for Shared<'_, G, T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.data
    }
}

impl<G, T> Deref for Exclusive<'_, G, T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.data
    }
}

impl<G, T> DerefMut for Exclusive<'_, G, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.data
    }
}

/// `dep` with `erts_de_rlock` held.
pub(crate) type DeReadLock<'a> = Shared<'a, EthrRwMutexReadGuard<'a>, super::NodeEntry>;
/// `dep` with `erts_de_rwlock` held.
pub(crate) type DeWriteLock<'a> = Exclusive<'a, EthrRwMutexWriteGuard<'a>, super::NodeEntry>;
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
        self.entry.locked_shared(pinned(&self.rwmtx).read())
    }

    /// `erts_de_rwlock(dep)`.
    // Port of erts/emulator/beam/dist.h (erts_de_rwlock), OTP-29.1.1.
    pub(crate) fn rwlock(&self) -> DeWriteLock<'_> {
        self.entry.locked_exclusive(pinned(&self.rwmtx).write())
    }

    /// `erts_mtx_lock(&dep->qlock)`.
    pub(crate) fn qlock(&self) -> DeQLock<'_> {
        self.out_queue.locked_exclusive(pinned(&self.qlock).lock())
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
            &DeOwned<std::collections::VecDeque<arinsal_external::dist::ErtsDistOutputBuf>>,
        ) -> R,
    ) -> R {
        let entry = self.entry.0.get();
        // SAFETY: only the two fields are read, through raw place projections, and the port
        // lock the caller holds excludes their writers (see above). `finalized_out_queue` is
        // a `DeOwned` cell owned by the port controller.
        let (cache, finalized_out_queue) = unsafe {
            (
                (*std::ptr::addr_of!((*entry).cache)).as_deref(),
                &*std::ptr::addr_of!((*entry).finalized_out_queue),
            )
        };
        f(cache, finalized_out_queue)
    }
}
