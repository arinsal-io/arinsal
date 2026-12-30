//! Raw access to the `struct dist_entry_` fields below the runtime: the `rwmtx`-protected
//! cells, the entry allocation that keeps `DistEntryHead` first in its entry, and the cast
//! from `edep->dep` back to that entry. Also holds `erts_node_table` and its separate lock.
//!
//! Port of erts/emulator/beam/erl_node_tables.h (`struct dist_entry_`: `rwmtx` and the fields
//! it protects), erl_node_tables.c (`dist_table_alloc`) and dist.h (`erts_de_rlock`,
//! `erts_de_rwlock`), OTP-29.1.1. All `unsafe` for those fields lives here.

use crate::node_table::{DistEntryHead, DistEntryRw, ErtsDistCache, NodeTableFunctions};
use crate::{Atom, Hash, MagicBin, MagicPayload};
use arinsal_alloc::ethread::{
    ErtsRwMtxStatic, EthrRwMutexLived, EthrRwMutexOptions, EthrRwMutexReadGuard, EthrRwMutexType,
    EthrRwMutexWriteGuard,
};
use arinsal_alloc::typed::ErtsAlcType;
use arinsal_thr_progress::InitOnceStatic;
use arinsal_thr_progress::erts_cache_aligned;
use std::cell::UnsafeCell;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::ptr::NonNull;

/// A `struct dist_entry_` field behind one of its locks. The fields `rwmtx` protects live in
/// cells guarded by it, as does what `qlock` protects. Inside them, a field erts writes while
/// holding only `erts_de_rlock(dep)` has its own cell: the connection has one controller
/// (`dep->cid`: `opts`, `tmp_out_queue`, `finalized_out_queue`, the cache's `out_arr`) and one
/// input handler (`sequences`, the cache's `in_arr`), and each touches only its own fields
/// ([`DeOwned::with`]). Every other writer holds `erts_de_rwlock(dep)`.
// Port of erts/emulator/beam/erl_node_tables.h (struct dist_entry_: rwmtx, qlock) and the
// fields dist.c (dist_ctrl_set_opt_3, dist_ctrl_get_data_1, erts_dist_command,
// erts_net_message) and external.c (erts_prepare_dist_ext) write under `erts_de_rlock`,
// OTP-29.1.1.
pub struct DeOwned<T>(UnsafeCell<T>);

// SAFETY: a shared `DeOwned` is reached only through its lock's guards or, for a field with a
// single owner, through `with` by that owner (type doc).
unsafe impl<T: Send> Sync for DeOwned<T> {}

// SAFETY: a `Node` is one counted reference on an `ErlNode`, which `erts_node_table` frees only
// once no reference remains (`try_delete_node` under the write lock). The fields read through
// it are immutable after `node_table_alloc` (`sysname`, `creation`, `dist_entry`) or atomic
// (`refc`), so the reference may move to and be shared by any thread, as erts shares `ErlNode *`.
unsafe impl Send for crate::node_table::Node {}
// SAFETY: as for `Send` above.
unsafe impl Sync for crate::node_table::Node {}

impl<T> DeOwned<T> {
    /// A cell holding `value`.
    pub const fn new(value: T) -> Self {
        Self(UnsafeCell::new(value))
    }

    /// The field under `erts_de_rwlock(dep)`.
    pub fn get_mut(&mut self) -> &mut T {
        self.0.get_mut()
    }

    /// The field under `erts_de_rlock(dep)`, used by its owner: the connection's controller or
    /// its input handler.
    pub fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        // SAFETY: erts' ownership rule for this field (type doc) makes the caller the only
        // thread touching it while it holds the read lock; writers hold the write lock, which
        // excludes the caller. The closure scope keeps the borrow from escaping.
        f(unsafe { &mut *self.0.get() })
    }

    /// The cell's address, for a raw place projection of one of its fields.
    pub const fn as_ptr(&self) -> *mut T {
        self.0.get()
    }

    /// The cell's value for as long as `held`, the exclusive guard of its lock, lives.
    ///
    /// # Safety
    /// `held` is the write or mutex guard of the lock that protects this cell.
    pub unsafe fn locked_exclusive<'a, G>(&'a self, held: G) -> Exclusive<'a, G, T> {
        // SAFETY: the caller's contract: `held` excludes every other access for `'a`.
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

/// A locked cell's value under an exclusive guard.
pub struct Exclusive<'a, G, T> {
    _held: G,
    data: &'a mut T,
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

/// `dep` with `erts_de_rlock(dep)` held: the fields external.c reads, and `rest`, the
/// runtime's other fields under `dep->rwmtx`.
pub struct DeReadLock<'a, T = ()> {
    _held: EthrRwMutexReadGuard<'a>,
    rw: &'a DistEntryRw,
    /// The runtime's fields of `struct dist_entry_` under `dep->rwmtx`.
    pub rest: &'a T,
}

/// `dep` with `erts_de_rwlock(dep)` held.
pub struct DeWriteLock<'a, T = ()> {
    _held: EthrRwMutexWriteGuard<'a>,
    rw: &'a mut DistEntryRw,
    /// The runtime's fields of `struct dist_entry_` under `dep->rwmtx`.
    pub rest: &'a mut T,
}

impl<T> Deref for DeReadLock<'_, T> {
    type Target = DistEntryRw;

    fn deref(&self) -> &DistEntryRw {
        self.rw
    }
}

impl<T> Deref for DeWriteLock<'_, T> {
    type Target = DistEntryRw;

    fn deref(&self) -> &DistEntryRw {
        self.rw
    }
}

impl<T> DerefMut for DeWriteLock<'_, T> {
    fn deref_mut(&mut self) -> &mut DistEntryRw {
        self.rw
    }
}

/// A lock field of an entry, pinned where the entry lives.
fn pinned<T>(lock: &T) -> Pin<&T> {
    // SAFETY: every `DistEntryHead` is built by [`alloc_dist_entry`] inside its entry, the
    // inline payload of a magic binary that never moves, so neither do its lock fields.
    unsafe { Pin::new_unchecked(lock) }
}

/// The runtime's `struct dist_entry_`: a `#[repr(C)]` type whose first field is the
/// [`DistEntryHead`] [`alloc_dist_entry`] hands its constructor.
///
/// # Safety
/// The implementor is `#[repr(C)]` with the head at offset 0, it is the only implementor, and
/// its constructor stores the head it receives in that field.
pub unsafe trait DistEntryOuter: MagicPayload {}

/// `dist_table_alloc`: a new `ERTS_ALC_T_DIST_ENTRY` magic binary with `refc = -1` holding
/// the entry `build` makes around the head for `sysname`, an idle entry whose connection id
/// is `connection_id`.
// Port of erts/emulator/beam/erl_node_tables.c (dist_table_alloc), OTP-29.1.1.
pub fn alloc_dist_entry<R: DistEntryOuter>(
    sysname: Atom,
    connection_id: u32,
    refn: [u32; 3],
    build: impl FnOnce(DistEntryHead) -> R,
) -> NonNull<R> {
    let entry = build(DistEntryHead::new(sysname, connection_id));
    MagicBin::create_table_owned(ErtsAlcType::DIST_ENTRY, entry, refn, -1)
}

impl DistEntryHead {
    /// The entry around this head: `edep->dep` as the runtime's `DistEntry *`.
    pub fn outer<R: DistEntryOuter>(&self) -> &R {
        // SAFETY: a head exists only inside the entry `alloc_dist_entry` built around it, at
        // offset 0 of the single `DistEntryOuter` type; the borrow of the head borrows it.
        unsafe { &*std::ptr::from_ref(self).cast::<R>() }
    }

    /// The fields under `dep->rwmtx` read without the lock, as dist.c info_dist_entry reads
    /// `dep->mld`: while crash dumping, or under `system_info(dist)`'s thread progress block.
    // Port of erts/emulator/beam/dist.c (info_dist_entry), OTP-29.1.1.
    pub fn rw_unlocked(&self) -> &DistEntryRw {
        debug_assert!(
            arinsal_thr_progress::erl_init::erts_is_crash_dumping()
                || arinsal_thr_progress::erts_thr_progress_is_blocking()
        );
        // SAFETY: every writer of the cell is a managed thread holding `dep->rwmtx`; the
        // crash dump (erts_thr_progress_fatal_error_block) or `system_info(dist)`
        // (erts_thr_progress_block) has blocked every other managed thread.
        unsafe { &*self.rw.0.get() }
    }

    /// `erts_de_rlock(dep)` for external.c, which reads only [`DistEntryRw`].
    // Port of erts/emulator/beam/dist.h (erts_de_rlock), OTP-29.1.1.
    pub fn rlock(&self) -> DeReadLock<'_> {
        static NO_REST: DeOwned<()> = DeOwned::new(());
        // SAFETY: `()` has no state to protect.
        unsafe { self.rlock_with(&NO_REST) }
    }

    /// `erts_de_rlock(dep)` with the runtime's fields `rest`.
    ///
    /// # Safety
    /// `rest` is the cell of this entry's fields that `dep->rwmtx` protects.
    // Port of erts/emulator/beam/dist.h (erts_de_rlock), OTP-29.1.1.
    pub unsafe fn rlock_with<'a, T>(&'a self, rest: &'a DeOwned<T>) -> DeReadLock<'a, T> {
        let held = pinned(&self.rwmtx).read();
        // SAFETY: the read lock excludes writes to the entry fields.
        let rw = unsafe { &*self.rw.0.get() };
        // SAFETY: the caller identified the other cell protected by the same lock.
        let rest = unsafe { &*rest.0.get() };
        DeReadLock {
            _held: held,
            rw,
            rest,
        }
    }

    /// `erts_de_rwlock(dep)` with the runtime's fields `rest`.
    ///
    /// # Safety
    /// `rest` is the cell of this entry's fields that `dep->rwmtx` protects.
    // Port of erts/emulator/beam/dist.h (erts_de_rwlock), OTP-29.1.1.
    pub unsafe fn rwlock_with<'a, T>(&'a self, rest: &'a DeOwned<T>) -> DeWriteLock<'a, T> {
        let held = pinned(&self.rwmtx).write();
        // SAFETY: the write lock gives exclusive access to the entry fields.
        let rw = unsafe { &mut *self.rw.0.get() };
        // SAFETY: the same lock gives exclusive access to the caller's separate cell.
        let rest = unsafe { &mut *rest.0.get() };
        DeWriteLock {
            _held: held,
            rw,
            rest,
        }
    }

    /// `dep->cache` as `erts_dist_command` reads it: without `dep->rwmtx`, under the lock of
    /// the controlling port.
    ///
    /// # Safety
    /// The caller holds the lock of the port controlling this entry. `dep->cache` changes only
    /// under the write lock at connection setup and teardown, which for a port controller run
    /// with the port locked (`setnode_3`, `erts_do_net_exits`), so the port lock excludes
    /// those writers.
    // Port of erts/emulator/beam/dist.c (erts_dist_command:
    // erts_encode_ext_dist_header_finalize(ob, dep, ...)), OTP-29.1.1.
    pub unsafe fn port_controller_cache(&self) -> Option<&ErtsDistCache> {
        let rw = self.rw.0.get();
        // SAFETY: only `cache` is read, through a raw place projection; the caller's port lock
        // excludes its writers.
        let cache = unsafe { std::ptr::addr_of!((*rw).cache) };
        // SAFETY: the port lock keeps the cache alive and excludes writes to this field.
        unsafe { (*cache).as_deref() }
    }
}

// Port of erts/emulator/beam/erl_node_tables.c (erts_node_table, erts_node_table_rwmtx,
// erts_init_node_tables), OTP-29.1.1.
struct NodeTable(UnsafeCell<Hash<NodeTableFunctions>>);

// SAFETY: the hash is initialized before sharing and is subsequently reached only under
// ERTS_NODE_TABLE_RWMTX or by the crash-dumping thread with the writers suspended.
unsafe impl Sync for NodeTable {}

erts_cache_aligned! {
    static ERTS_NODE_TABLE_RWMTX: ErtsRwMtxStatic = ErtsRwMtxStatic::new();
}
erts_cache_aligned! {
    static ERTS_NODE_TABLE: InitOnceStatic<NodeTable> = InitOnceStatic::new();
}

/// `erts_rwmtx_init_opt(&erts_node_table_rwmtx, ...)`.
// Port of erts/emulator/beam/erl_node_tables.c (erts_init_node_tables), OTP-29.1.1.
pub(crate) fn init_node_table_rwmtx() {
    ERTS_NODE_TABLE_RWMTX.init(EthrRwMutexOptions {
        kind: EthrRwMutexType::FrequentRead,
        lived: EthrRwMutexLived::Long,
        ..Default::default()
    });
}

/// Publish the hash initialized by `erts_init_node_tables`.
pub(crate) fn init_node_table(table: Hash<NodeTableFunctions>) {
    ERTS_NODE_TABLE.init(NodeTable(UnsafeCell::new(table)));
}

/// `erts_node_table` under the read lock, or unlocked on the crash-dumping thread.
#[must_use]
pub(crate) struct NodeTableRead {
    _held: Option<EthrRwMutexReadGuard<'static>>,
}

/// `erts_node_table` under the write lock.
#[must_use]
pub(crate) struct NodeTableWrite {
    _held: EthrRwMutexWriteGuard<'static>,
}

/// `erts_rwmtx_rlock(&erts_node_table_rwmtx)` for a lookup.
// Port of erts/emulator/beam/erl_node_tables.c (erts_find_node, erts_find_or_insert_node),
// OTP-29.1.1.
pub(crate) fn node_table_rlock() -> NodeTableRead {
    node_table_read(true)
}

/// Take the read lock unless the crash-dumping thread has suspended the writers.
// Port of erts/emulator/beam/erl_node_tables.c (erts_node_table_size, erts_node_table_info,
// erts_print_node_info), OTP-29.1.1.
pub(crate) fn node_table_read(lock: bool) -> NodeTableRead {
    debug_assert!(lock || arinsal_thr_progress::erl_init::erts_is_crash_dumping());
    NodeTableRead {
        _held: lock.then(|| ERTS_NODE_TABLE_RWMTX.get().read()),
    }
}

/// `erts_rwmtx_rwlock(&erts_node_table_rwmtx)` for insertion or deletion.
// Port of erts/emulator/beam/erl_node_tables.c (erts_find_or_insert_node, try_delete_node),
// OTP-29.1.1.
pub(crate) fn node_table_rwlock() -> NodeTableWrite {
    NodeTableWrite {
        _held: ERTS_NODE_TABLE_RWMTX.get().write(),
    }
}

impl Deref for NodeTableRead {
    type Target = Hash<NodeTableFunctions>;

    fn deref(&self) -> &Self::Target {
        // SAFETY: the read lock excludes writers. With no lock, the crash-dumping thread
        // has suspended the writers through erts_thr_progress_fatal_error_block.
        unsafe { &*ERTS_NODE_TABLE.get().0.get() }
    }
}

impl NodeTableWrite {
    /// The hash stays exclusively borrowed until this borrow of the write guard ends.
    pub(crate) fn hash(&mut self) -> &mut Hash<NodeTableFunctions> {
        // SAFETY: the write lock and exclusive guard borrow make this the only reference.
        unsafe { &mut *ERTS_NODE_TABLE.get().0.get() }
    }
}
