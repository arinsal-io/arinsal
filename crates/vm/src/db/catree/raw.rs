//! CA-tree node layout, raw locks, route keys, and thread-progress reclamation.
//! Port of erts/emulator/beam/erl_db_catree.h and erts/emulator/beam/erl_db_catree.c, OTP-29.1.1.

use super::{AvlLink, DbTableCATree};
use crate::db::db_alloc::{
    erts_db_alc_mem_update, erts_db_alloc, erts_db_alloc_nt, erts_db_realloc_nt,
    erts_schedule_db_free,
};
use crate::db::dbterm::STACK_NEED;
use crate::db::flxctr::FlxCtr;
use crate::db::{DB_CATREE_FORCE_SPLIT, DB_FREQ_READ, DbTableCommon, NITEMS_COUNTER_ID};
use arinsal_alloc::ethread::raw::{
    erts_mtx_unlock, erts_rwmtx_rlock, erts_rwmtx_runlock, erts_rwmtx_rwlock, erts_rwmtx_rwunlock,
    erts_rwmtx_tryrlock, erts_rwmtx_tryrwlock,
};
use arinsal_alloc::ethread::{ErtsMtx, ErtsRwMtx, EthrRwMutexOptions, EthrRwMutexType};
use arinsal_alloc::typed::{ErtsAlcType, erts_free};
use arinsal_term::Term;
use arinsal_term::raw::BlockHeap;
use arinsal_thr_progress::ErtsThrPrgrLaterOp;
use std::cell::UnsafeCell;
use std::marker::PhantomData;
use std::mem::{ManuallyDrop, MaybeUninit, offset_of};
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicIsize, AtomicPtr, Ordering};

// Port of erts/emulator/beam/erl_alloc.types (DB_TMP), OTP-29.1.1.
const ERTS_ALC_T_DB_TMP: ErtsAlcType = {
    let mut i = 0;
    let mut found = None;
    while i < arinsal_alloc::types::ALLOCATION_TYPES.len() {
        let entry = &arinsal_alloc::types::ALLOCATION_TYPES[i];
        let b = entry.name.as_bytes();
        if b.len() == 6
            && b[0] == b'D'
            && b[1] == b'B'
            && b[2] == b'_'
            && b[3] == b'T'
            && b[4] == b'M'
            && b[5] == b'P'
        {
            found = ErtsAlcType::from_number(entry.value);
            break;
        }
        i += 1;
    }
    found.expect("ERTS_ALC_T_DB_TMP")
};

// Port of erts/emulator/beam/erl_db_catree.c:253-262, OTP-29.1.1.
pub(super) const ERL_DB_CATREE_LOCK_FAILURE_CONTRIBUTION: isize = 250;
pub(super) const ERL_DB_CATREE_LOCK_SUCCESS_CONTRIBUTION: isize = -1;
pub(super) const ERL_DB_CATREE_LOCK_GRAVITY_CONTRIBUTION: isize = -500;
pub(super) const ERL_DB_CATREE_LOCK_GRAVITY_PATTERN: u32 = 0xFF80_0000;
pub(super) const ERL_DB_CATREE_HIGH_CONTENTION_LIMIT: isize = 1000;
pub(super) const ERL_DB_CATREE_LOW_CONTENTION_LIMIT: isize = -1000;
pub(super) const ERL_DB_CATREE_MAX_ROUTE_NODE_LAYER_HEIGHT: usize = 16;
pub(super) const ERL_DB_CATREE_LOCK_LOW_NO_CONTRIBUTION_LIMIT: isize = -20_000;
pub(super) const ERL_DB_CATREE_LOCK_HIGH_NO_CONTRIBUTION_LIMIT: isize = 20_000;

/// Route-node or iterator search key copy with inline heap words.
// Port of erts/emulator/beam/erl_db_catree.h (DbRouteKey), OTP-29.1.1.
#[repr(C)]
struct DbRouteKey {
    term: Term,
    oh: usize,
    size: usize,
    heap: [Term; 0],
}

/// Base node payload holding an AVL tree root and its per-base read/write lock.
// Port of erts/emulator/beam/erl_db_catree.h (DbTableCATreeBaseNode), OTP-29.1.1.
#[repr(C)]
struct DbTableCATreeBaseNode {
    lock: ErtsRwMtx,
    lock_statistics: AtomicIsize,
    is_valid: UnsafeCell<bool>,
    root: UnsafeCell<AvlLink>,
    free_item: UnsafeCell<ErtsThrPrgrLaterOp>,
    end_of_struct__: [u8; 0],
}

/// Route node payload holding the split key, child links, and join mutex.
// Port of erts/emulator/beam/erl_db_catree.h (DbTableCATreeRouteNode), OTP-29.1.1.
#[repr(C)]
struct DbTableCATreeRouteNode {
    free_item: UnsafeCell<ErtsThrPrgrLaterOp>,
    lock: ErtsMtx,
    is_valid: UnsafeCell<bool>,
    left: AtomicPtr<DbTableCATreeNode>,
    right: AtomicPtr<DbTableCATreeNode>,
    key: DbRouteKey,
}

/// Union body of `DbTableCATreeNode`, discriminated by `is_base_node`.
// Port of erts/emulator/beam/erl_db_catree.h (DbTableCATreeNode.u), OTP-29.1.1.
#[repr(C)]
union DbTableCATreeNodeU {
    route: ManuallyDrop<DbTableCATreeRouteNode>,
    base: ManuallyDrop<DbTableCATreeBaseNode>,
}

/// One node in the CA-tree routing/base layer.
///
/// Base nodes are allocated with `sizeof_base_node()` bytes and route nodes with
/// `sizeof_route_node(key_size)` bytes; accessors therefore project `u.base` or `u.route`
/// through raw pointers without constructing a reference to the full union.
// Port of erts/emulator/beam/erl_db_catree.h (DbTableCATreeNode), OTP-29.1.1.
#[repr(C)]
struct DbTableCATreeNode {
    is_base_node: bool,
    u: DbTableCATreeNodeU,
}

/// Opaque handle to a `DbTableCATreeNode*` (or `NULL`), live until thread progress passes.
// Port of erts/emulator/beam/erl_db_catree.h (DbTableCATreeNode*), OTP-29.1.1.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct NodePtr(*mut DbTableCATreeNode);

impl NodePtr {
    pub(super) const NULL: Self = Self(std::ptr::null_mut());

    #[inline(always)]
    pub(super) fn is_null(self) -> bool {
        self.0.is_null()
    }

    #[inline(always)]
    pub(super) fn addr(self) -> usize {
        self.0.addr()
    }

    // Project `u.base` without creating a reference to the enclosing union.
    // Port of erts/emulator/beam/erl_db_catree.h (DbTableCATreeNode.u.base), OTP-29.1.1.
    #[inline(always)]
    fn as_base<'a>(self) -> &'a DbTableCATreeBaseNode {
        // SAFETY: `self` was returned by this module as a live base node; every mutable field
        // of `DbTableCATreeBaseNode` uses interior mutability, and thread progress keeps the
        // allocation live until reclamation.
        unsafe {
            debug_assert!(!self.0.is_null() && (*self.0).is_base_node);
            &*(&raw mut (*self.0).u.base).cast::<DbTableCATreeBaseNode>()
        }
    }

    // Project `u.route` without creating a reference to the enclosing union.
    // Port of erts/emulator/beam/erl_db_catree.h (DbTableCATreeNode.u.route), OTP-29.1.1.
    #[inline(always)]
    fn as_route<'a>(self) -> &'a DbTableCATreeRouteNode {
        // SAFETY: `self` was returned by this module as a live route node; `key` is immutable
        // until reclamation, every other field uses interior mutability, and thread progress
        // keeps the allocation live.
        unsafe {
            debug_assert!(!self.0.is_null() && !(*self.0).is_base_node);
            &*(&raw mut (*self.0).u.route).cast::<DbTableCATreeRouteNode>()
        }
    }
}

/// Atomic root pointer `DbTableCATree.root` (`erts_atomic_t`).
// Port of erts/emulator/beam/erl_db_catree.h (DbTableCATree.root), OTP-29.1.1.
#[repr(transparent)]
pub(super) struct CATreeRoot(AtomicPtr<DbTableCATreeNode>);

impl CATreeRoot {
    // Port of erts/emulator/beam/erl_db_catree.c (db_create_catree), OTP-29.1.1.
    #[inline(always)]
    pub(super) const fn new() -> Self {
        Self(AtomicPtr::new(std::ptr::null_mut()))
    }

    // Port of erts/emulator/beam/erl_db_catree.c (GET_ROOT), OTP-29.1.1.
    #[inline(always)]
    pub(super) fn get(&self) -> NodePtr {
        NodePtr(self.0.load(Ordering::Relaxed))
    }

    // Port of erts/emulator/beam/erl_db_catree.c (GET_ROOT_ACQB), OTP-29.1.1.
    #[inline(always)]
    pub(super) fn get_acqb(&self) -> NodePtr {
        NodePtr(self.0.load(Ordering::Acquire))
    }

    // Port of erts/emulator/beam/erl_db_catree.c (SET_ROOT), OTP-29.1.1.
    #[inline(always)]
    pub(super) fn set(&self, value: NodePtr) {
        self.0.store(value.0, Ordering::Relaxed);
    }

    // Port of erts/emulator/beam/erl_db_catree.c (SET_ROOT_RELB), OTP-29.1.1.
    #[inline(always)]
    pub(super) fn set_relb(&self, value: NodePtr) {
        self.0.store(value.0, Ordering::Release);
    }
}

/// Reusable `DB_TMP` `DbRouteKey*` buffer owned by `CATreeRootIterator.search_key`.
// Port of erts/emulator/beam/erl_db_catree.h (CATreeRootIterator.search_key), OTP-29.1.1.
#[repr(transparent)]
pub(super) struct SearchKeyPtr(*mut DbRouteKey);

impl SearchKeyPtr {
    pub(super) const NULL: Self = Self(std::ptr::null_mut());

    /// Save a search key into the iterator's reusable `DB_TMP` `DbRouteKey` buffer before
    /// unlocking the current base node. Immediate keys are returned without allocation.
    // Port of erts/emulator/beam/erl_db_catree.c (save_iter_search_key), OTP-29.1.1.
    pub(super) fn save(&mut self, key: Term) -> Term {
        if key.is_immed() {
            return key;
        }
        // SAFETY: `self.0` is either null or a `DB_TMP` allocation owned solely by this iterator,
        // whose `.size` records its allocated word capacity.
        unsafe {
            if !self.0.is_null() {
                if key == (*self.0).term {
                    return key;
                }
                destroy_route_key(self.0);
            }
            let key_size = arinsal_term::size_object(key);
            let capacity = if self.0.is_null() {
                self.0 = erts_db_alloc_nt(ERTS_ALC_T_DB_TMP, sizeof_route_key(key_size))
                    .cast::<DbRouteKey>()
                    .as_ptr();
                key_size
            } else if key_size > (*self.0).size {
                let old_ptr = NonNull::new_unchecked(self.0.cast::<u8>());
                self.0 = erts_db_realloc_nt(ERTS_ALC_T_DB_TMP, old_ptr, sizeof_route_key(key_size))
                    .cast::<DbRouteKey>()
                    .as_ptr();
                key_size
            } else {
                (*self.0).size
            };
            let term = copy_route_key(self.0, key, key_size);
            // Preserve allocated word capacity so any later `erts_db_realloc_nt` passes exact `old_bytes`.
            (*self.0).size = capacity;
            term
        }
    }

    /// Free the iterator's `DB_TMP` search key buffer if allocated.
    // Port of erts/emulator/beam/erl_db_catree.c (destroy_root_iterator), OTP-29.1.1.
    #[inline]
    pub(super) fn free(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is a `DB_TMP` allocation owned exclusively by this iterator.
            unsafe {
                destroy_route_key(self.0);
                erts_free(ERTS_ALC_T_DB_TMP, NonNull::new_unchecked(self.0.cast()));
                self.0 = std::ptr::null_mut();
            }
        }
    }
}

/// Route-node stack used while tearing down a CA-tree.
// Port of erts/emulator/beam/erl_db_catree.h (CATreeNodeStack), OTP-29.1.1.
struct CATreeNodeStack<'a> {
    pos: usize,
    array: &'a mut [NodePtr],
}

impl<'a> CATreeNodeStack<'a> {
    // Port of erts/emulator/beam/erl_db_tree_util.h (PUSH_NODE), OTP-29.1.1.
    #[inline(always)]
    fn push(&mut self, node: NodePtr) {
        self.array[self.pos] = node;
        self.pos += 1;
    }

    // Port of erts/emulator/beam/erl_db_tree_util.h (POP_NODE), OTP-29.1.1.
    #[inline(always)]
    fn pop(&mut self) -> NodePtr {
        if self.pos == 0 {
            NodePtr::NULL
        } else {
            self.pos -= 1;
            self.array[self.pos]
        }
    }
}

/// Base-node handle carried inside `DbUpdateHandle.u.catree` (`handle->u.catree.base_node`).
/// Holds no lock guard: `db_finalize_dbterm_catree` unlocks via `wunlock_adapt_base_node`.
// Port of erts/emulator/beam/erl_db_util.h (DbUpdateHandle.u.catree.base_node), OTP-29.1.1.
#[repr(transparent)]
pub(in crate::db) struct BaseNodeRoot<'a> {
    node: NodePtr,
    _table: PhantomData<&'a DbTableCATree>,
}

impl<'a> BaseNodeRoot<'a> {
    // Port of erts/emulator/beam/erl_db_catree.c (db_lookup_dbterm_catree), OTP-29.1.1.
    #[inline(always)]
    pub(super) fn new(node: NodePtr) -> Self {
        Self {
            node,
            _table: PhantomData,
        }
    }

    // Port of erts/emulator/beam/erl_db_catree.c (db_finalize_dbterm_catree), OTP-29.1.1.
    #[inline(always)]
    pub(super) fn node(self) -> NodePtr {
        self.node
    }
}

impl std::ops::Deref for BaseNodeRoot<'_> {
    type Target = AvlLink;

    // Port of erts/emulator/beam/erl_db_catree.h (DbTableCATreeBaseNode.root), OTP-29.1.1.
    #[inline(always)]
    fn deref(&self) -> &AvlLink {
        base_root(self.node)
    }
}

impl std::ops::DerefMut for BaseNodeRoot<'_> {
    // Port of erts/emulator/beam/erl_db_catree.h (DbTableCATreeBaseNode.root), OTP-29.1.1.
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut AvlLink {
        base_root_mut(self.node)
    }
}

/// Exact allocation size of a base node (`offsetof(DbTableCATreeNode, u.base.end_of_struct__)`).
// Port of erts/emulator/beam/erl_db_catree.c (sizeof_base_node), OTP-29.1.1.
#[inline(always)]
const fn sizeof_base_node() -> usize {
    offset_of!(DbTableCATreeNode, u) + offset_of!(DbTableCATreeBaseNode, end_of_struct__)
}

/// Exact allocation size of a route node with `key_size` trailing key heap words.
// Port of erts/emulator/beam/erl_db_catree.c (sizeof_route_node), OTP-29.1.1.
#[inline(always)]
const fn sizeof_route_node(key_size: usize) -> usize {
    offset_of!(DbTableCATreeNode, u)
        + offset_of!(DbTableCATreeRouteNode, key)
        + offset_of!(DbRouteKey, heap)
        + key_size * size_of::<Term>()
}

/// Exact allocation size of a standalone `DbRouteKey` with `key_size` trailing heap words.
// Port of erts/emulator/beam/erl_db_catree.c (save_iter_search_key), OTP-29.1.1.
#[inline(always)]
const fn sizeof_route_key(key_size: usize) -> usize {
    offset_of!(DbRouteKey, heap) + key_size * size_of::<Term>()
}

const _: () = assert!(align_of::<DbTableCATreeNode>() <= align_of::<u64>());
const _: () = assert!(align_of::<DbRouteKey>() <= align_of::<u64>());
const _: () = assert!(
    offset_of!(DbTableCATreeNode, u) + size_of::<DbTableCATreeBaseNode>() == sizeof_base_node()
);
const _: () = assert!(
    offset_of!(DbTableCATreeNode, u) + size_of::<DbTableCATreeRouteNode>() == sizeof_route_node(0)
);

// Port of erts/emulator/beam/erl_db_catree.h (DbTableCATreeNode.is_base_node), OTP-29.1.1.
#[inline(always)]
pub(super) fn is_base_node(node: NodePtr) -> bool {
    // SAFETY: `node` is a non-null node live until thread progress passes; `is_base_node` is
    // immutable from creation until reclamation.
    unsafe {
        debug_assert!(!node.0.is_null());
        (*node.0).is_base_node
    }
}

// Port of erts/emulator/beam/erl_db_catree.c (GET_ROUTE_NODE_KEY), OTP-29.1.1.
#[inline(always)]
pub(super) fn get_route_node_key(node: NodePtr) -> Term {
    node.as_route().key.term
}

// Port of erts/emulator/beam/erl_db_catree.c (GET_LEFT), OTP-29.1.1.
#[inline(always)]
pub(super) fn get_left(node: NodePtr) -> NodePtr {
    NodePtr(node.as_route().left.load(Ordering::Relaxed))
}

// Port of erts/emulator/beam/erl_db_catree.c (GET_RIGHT), OTP-29.1.1.
#[inline(always)]
pub(super) fn get_right(node: NodePtr) -> NodePtr {
    NodePtr(node.as_route().right.load(Ordering::Relaxed))
}

// Port of erts/emulator/beam/erl_db_catree.c (GET_LEFT_ACQB), OTP-29.1.1.
#[inline(always)]
pub(super) fn get_left_acqb(node: NodePtr) -> NodePtr {
    NodePtr(node.as_route().left.load(Ordering::Acquire))
}

// Port of erts/emulator/beam/erl_db_catree.c (GET_RIGHT_ACQB), OTP-29.1.1.
#[inline(always)]
pub(super) fn get_right_acqb(node: NodePtr) -> NodePtr {
    NodePtr(node.as_route().right.load(Ordering::Acquire))
}

// Port of erts/emulator/beam/erl_db_catree.c (SET_LEFT), OTP-29.1.1.
#[inline(always)]
fn set_left(node: NodePtr, value: NodePtr) {
    node.as_route().left.store(value.0, Ordering::Relaxed);
}

// Port of erts/emulator/beam/erl_db_catree.c (SET_RIGHT), OTP-29.1.1.
#[inline(always)]
fn set_right(node: NodePtr, value: NodePtr) {
    node.as_route().right.store(value.0, Ordering::Relaxed);
}

// Port of erts/emulator/beam/erl_db_catree.c (SET_LEFT_RELB), OTP-29.1.1.
#[inline(always)]
pub(super) fn set_left_relb(node: NodePtr, value: NodePtr) {
    node.as_route().left.store(value.0, Ordering::Release);
}

// Port of erts/emulator/beam/erl_db_catree.c (SET_RIGHT_RELB), OTP-29.1.1.
#[inline(always)]
pub(super) fn set_right_relb(node: NodePtr, value: NodePtr) {
    node.as_route().right.store(value.0, Ordering::Release);
}

// Port of erts/emulator/beam/erl_db_catree.h (DbTableCATreeBaseNode.is_valid), OTP-29.1.1.
#[inline(always)]
pub(super) fn base_is_valid(node: NodePtr) -> bool {
    // SAFETY: caller in `catree` holds `node`'s read or write lock.
    unsafe { *node.as_base().is_valid.get() }
}

// Port of erts/emulator/beam/erl_db_catree.h (DbTableCATreeBaseNode.is_valid), OTP-29.1.1.
#[inline(always)]
pub(super) fn set_base_valid(node: NodePtr, valid: bool) {
    // SAFETY: caller in `catree` holds `node`'s write lock.
    unsafe {
        *node.as_base().is_valid.get() = valid;
    }
}

// Port of erts/emulator/beam/erl_db_catree.h (DbTableCATreeRouteNode.is_valid), OTP-29.1.1.
#[inline(always)]
pub(super) fn route_is_valid(node: NodePtr) -> bool {
    // SAFETY: caller in `catree` holds `node`'s route mutex.
    unsafe { *node.as_route().is_valid.get() }
}

// Port of erts/emulator/beam/erl_db_catree.h (DbTableCATreeRouteNode.is_valid), OTP-29.1.1.
#[inline(always)]
pub(super) fn set_route_valid(node: NodePtr, valid: bool) {
    // SAFETY: caller in `catree` holds `node`'s route mutex.
    unsafe {
        *node.as_route().is_valid.get() = valid;
    }
}

// Port of erts/emulator/beam/erl_db_catree.h (DbTableCATreeBaseNode.root), OTP-29.1.1.
#[inline(always)]
pub(super) fn base_root<'a>(node: NodePtr) -> &'a AvlLink {
    // SAFETY: caller in `catree` holds `node`'s read or write lock for the borrow's duration.
    unsafe { &*node.as_base().root.get() }
}

// Port of erts/emulator/beam/erl_db_catree.h (DbTableCATreeBaseNode.root), OTP-29.1.1.
#[inline(always)]
pub(super) fn base_root_mut<'a>(node: NodePtr) -> &'a mut AvlLink {
    // SAFETY: caller in `catree` holds `node`'s write lock exclusively for the borrow's duration.
    unsafe { &mut *node.as_base().root.get() }
}

// Port of erts/emulator/beam/erl_db_catree.c (BASE_NODE_STAT_SET), OTP-29.1.1.
#[inline(always)]
pub(super) fn base_node_stat_set(node: NodePtr, value: isize) {
    node.as_base()
        .lock_statistics
        .store(value, Ordering::Relaxed);
}

// Port of erts/emulator/beam/erl_db_catree.c (BASE_NODE_STAT_READ), OTP-29.1.1.
#[inline(always)]
pub(super) fn base_node_stat_read(node: NodePtr) -> isize {
    node.as_base().lock_statistics.load(Ordering::Relaxed)
}

// Port of erts/emulator/beam/erl_db_catree.c (BASE_NODE_STAT_ADD), OTP-29.1.1.
#[inline(always)]
pub(super) fn base_node_stat_add(node: NodePtr, value: isize) {
    debug_assert!(value > 0);
    // erts uses non-RMW relaxed load+store for lock contention statistics.
    let stat = &node.as_base().lock_statistics;
    let v = stat.load(Ordering::Relaxed);
    if v < ERL_DB_CATREE_LOCK_HIGH_NO_CONTRIBUTION_LIMIT {
        stat.store(v.wrapping_add(value), Ordering::Relaxed);
    }
}

// Port of erts/emulator/beam/erl_db_catree.c (BASE_NODE_STAT_SUB), OTP-29.1.1.
#[inline(always)]
pub(super) fn base_node_stat_sub(node: NodePtr, value: isize) {
    debug_assert!(value < 0);
    // erts uses non-RMW relaxed load+store for lock contention statistics.
    let stat = &node.as_base().lock_statistics;
    let v = stat.load(Ordering::Relaxed);
    if v > ERL_DB_CATREE_LOCK_LOW_NO_CONTRIBUTION_LIMIT {
        stat.store(v.wrapping_add(value), Ordering::Relaxed);
    }
}

// Port of erts/emulator/beam/erl_db_catree.c (GET_BASE_NODE_LOCK), OTP-29.1.1.
#[inline(always)]
fn base_lock<'a>(node: NodePtr) -> Pin<&'a ErtsRwMtx> {
    // SAFETY: a published base node stays pinned at its DB_TABLE allocation until reclamation.
    unsafe { Pin::new_unchecked(&node.as_base().lock) }
}

// Port of erts/emulator/beam/erl_db_catree.c (GET_ROUTE_NODE_LOCK), OTP-29.1.1.
#[inline(always)]
fn route_lock<'a>(node: NodePtr) -> Pin<&'a ErtsMtx> {
    // SAFETY: a published route node stays pinned at its DB_TABLE allocation until reclamation.
    unsafe { Pin::new_unchecked(&node.as_route().lock) }
}

/// Try to acquire a base node's write lock. Returns `true` if BUSY (not acquired), matching C.
// Port of erts/emulator/beam/erl_db_catree.c (try_wlock_base_node), OTP-29.1.1.
#[inline(always)]
pub(super) fn try_wlock_base_node(base_node: NodePtr) -> bool {
    // SAFETY: caller in `catree` releases the write lock on this thread when this returns `false`.
    unsafe { !erts_rwmtx_tryrwlock(base_lock(base_node)) }
}

/// Acquire a base node's write lock without adjusting lock statistics.
// Port of erts/emulator/beam/erl_db_catree.c (wlock_base_node_no_stats), OTP-29.1.1.
#[inline(always)]
fn wlock_base_node_no_stats(base_node: NodePtr) {
    // SAFETY: caller pairs this with `wunlock_base_node` on the same thread.
    unsafe {
        erts_rwmtx_rwlock(base_lock(base_node));
    }
}

/// Acquire a base node's write lock and update contention statistics.
// Port of erts/emulator/beam/erl_db_catree.c (wlock_base_node), OTP-29.1.1.
#[inline(always)]
pub(super) fn wlock_base_node(base_node: NodePtr) {
    if try_wlock_base_node(base_node) {
        wlock_base_node_no_stats(base_node);
        base_node_stat_add(base_node, ERL_DB_CATREE_LOCK_FAILURE_CONTRIBUTION);
    } else {
        base_node_stat_sub(base_node, ERL_DB_CATREE_LOCK_SUCCESS_CONTRIBUTION);
    }
}

/// Release a base node's write lock.
// Port of erts/emulator/beam/erl_db_catree.c (wunlock_base_node), OTP-29.1.1.
#[inline(always)]
pub(super) fn wunlock_base_node(base_node: NodePtr) {
    // SAFETY: the calling thread holds the write lock on `base_node`.
    unsafe {
        erts_rwmtx_rwunlock(base_lock(base_node));
    }
}

/// Acquire a base node's read lock and record contention if `tryrlock` was busy.
// Port of erts/emulator/beam/erl_db_catree.c (rlock_base_node), OTP-29.1.1.
#[inline(always)]
pub(super) fn rlock_base_node(base_node: NodePtr) {
    let lock = base_lock(base_node);
    // SAFETY: caller in `catree` pairs this with `runlock_base_node*` on the same thread.
    unsafe {
        if !erts_rwmtx_tryrlock(lock) {
            base_node_stat_add(base_node, ERL_DB_CATREE_LOCK_FAILURE_CONTRIBUTION);
            erts_rwmtx_rlock(lock);
        }
    }
}

/// Release a base node's read lock without triggering random join gravity.
// Port of erts/emulator/beam/erl_db_catree.c (runlock_base_node_no_rand), OTP-29.1.1.
#[inline(always)]
pub(super) fn runlock_base_node_no_rand(base_node: NodePtr) {
    // SAFETY: the calling thread holds a read lock on `base_node`.
    unsafe {
        erts_rwmtx_runlock(base_lock(base_node));
    }
}

/// Acquire a route node's mutex.
// Port of erts/emulator/beam/erl_db_catree.c (lock_route_node), OTP-29.1.1.
#[inline(always)]
pub(super) fn lock_route_node(route_node: NodePtr) {
    std::mem::forget(route_lock(route_node).lock());
}

/// Release a route node's mutex.
// Port of erts/emulator/beam/erl_db_catree.c (unlock_route_node), OTP-29.1.1.
#[inline(always)]
pub(super) fn unlock_route_node(route_node: NodePtr) {
    // SAFETY: the calling thread owns `route_node`'s mutex via `lock_route_node`.
    unsafe {
        erts_mtx_unlock(route_lock(route_node));
    }
}

// Port of erts/emulator/beam/erl_db_catree.c (copy_route_key), OTP-29.1.1.
#[inline]
fn copy_route_key(dst: *mut DbRouteKey, key: Term, key_size: usize) -> Term {
    // SAFETY: `dst` points to a writable `sizeof_route_key(key_size)`-byte region owned by
    // the caller (`create_route_node` or `SearchKeyPtr::save`).
    unsafe {
        (*dst).size = key_size;
        if key_size != 0 {
            let heap_ptr = dst
                .cast::<u8>()
                .add(offset_of!(DbRouteKey, heap))
                .cast::<MaybeUninit<u64>>();
            let words = std::slice::from_raw_parts_mut(heap_ptr, key_size);
            let mut heap = BlockHeap::over_uninit(words);
            let term = arinsal_term::copy_struct(key, &mut heap, key_size);
            (*dst).term = term;
            (*dst).oh = heap.into_off_heap();
            term
        } else {
            debug_assert!(key.is_immed() || key == arinsal_term::global_empty_tuple());
            (*dst).term = key;
            (*dst).oh = 0;
            key
        }
    }
}

// Port of erts/emulator/beam/erl_db_catree.c (destroy_route_key), OTP-29.1.1.
#[inline]
fn destroy_route_key(key: *mut DbRouteKey) {
    // SAFETY: `key` is a valid initialized `DbRouteKey` whose off-heap chain is owned exclusively
    // by the caller (`do_free_route_node` or `SearchKeyPtr`).
    unsafe {
        let oh = (*key).oh;
        if oh != 0 {
            arinsal_term::raw::cleanup_off_heap(oh);
            (*key).oh = 0;
        }
    }
}

// Port of erts/emulator/beam/erl_db_catree.c (create_base_node), OTP-29.1.1.
pub(super) fn create_base_node(common: &DbTableCommon, root: AvlLink) -> NodePtr {
    let ptr = erts_db_alloc(ErtsAlcType::DB_TABLE, &common.counters, sizeof_base_node())
        .cast::<DbTableCATreeNode>()
        .as_ptr();
    let mut rwmtx_opt = EthrRwMutexOptions::default();
    if common.r#type & DB_FREQ_READ != 0 {
        rwmtx_opt.kind = EthrRwMutexType::FrequentRead;
    }
    rwmtx_opt.main_spincount = crate::db::ets_rwmtx_spin_count();
    let lock = ErtsRwMtx::with_options(rwmtx_opt);
    let rwmtx_size = lock.reader_array_size();
    let force_split = common.status.get() & DB_CATREE_FORCE_SPLIT != 0;
    let base = DbTableCATreeBaseNode {
        lock,
        lock_statistics: AtomicIsize::new(if force_split { i32::MAX as isize } else { 0 }),
        is_valid: UnsafeCell::new(true),
        root: UnsafeCell::new(root),
        free_item: UnsafeCell::new(ErtsThrPrgrLaterOp::new()),
        end_of_struct__: [],
    };
    erts_db_alc_mem_update(&common.counters, 0, rwmtx_size);
    // SAFETY: `ptr` is a fresh unpublished `sizeof_base_node()`-byte allocation whose prefix
    // holds `is_base_node` and `u.base`.
    unsafe {
        (&raw mut (*ptr).is_base_node).write(true);
        (&raw mut (*ptr).u.base).write(ManuallyDrop::new(base));
    }
    NodePtr(ptr)
}

// Port of erts/emulator/beam/erl_db_catree.c (create_route_node), OTP-29.1.1.
pub(super) fn create_route_node(
    common: &DbTableCommon,
    left: NodePtr,
    right: NodePtr,
    key: Term,
) -> NodePtr {
    let key_size = arinsal_term::size_object(key);
    let ptr = erts_db_alloc(
        ErtsAlcType::DB_TABLE,
        &common.counters,
        sizeof_route_node(key_size),
    )
    .cast::<DbTableCATreeNode>()
    .as_ptr();
    // SAFETY: `ptr` is a fresh unpublished `sizeof_route_node(key_size)`-byte allocation whose
    // prefix holds `is_base_node`, `u.route`, and `key_size` trailing key heap words.
    unsafe {
        (&raw mut (*ptr).is_base_node).write(false);
        let route = (&raw mut (*ptr).u.route).cast::<DbTableCATreeRouteNode>();
        (&raw mut (*route).free_item).write(UnsafeCell::new(ErtsThrPrgrLaterOp::new()));
        (&raw mut (*route).lock).write(ErtsMtx::new());
        (&raw mut (*route).is_valid).write(UnsafeCell::new(true));
        (&raw mut (*route).left).write(AtomicPtr::new(left.0));
        (&raw mut (*route).right).write(AtomicPtr::new(right.0));
        copy_route_key(&raw mut (*route).key, key, key_size);
    }
    NodePtr(ptr)
}

// Port of erts/emulator/beam/erl_db_catree.c (do_free_base_node), OTP-29.1.1.
fn do_free_base_node(vptr: *mut ()) {
    let p = vptr.cast::<DbTableCATreeNode>();
    // SAFETY: the unlinked base node's sole later-op or table-deletion owner owns it after all
    // concurrent readers have passed thread progress.
    unsafe {
        debug_assert!((*p).is_base_node);
        let base = (&raw mut (*p).u.base).cast::<DbTableCATreeBaseNode>();
        std::ptr::drop_in_place(base);
        erts_free(ErtsAlcType::DB_TABLE, NonNull::new_unchecked(p.cast()));
    }
}

// Port of erts/emulator/beam/erl_db_catree.c (free_catree_base_node), OTP-29.1.1.
fn free_catree_base_node(counters: &FlxCtr, p: NodePtr) {
    let rwmtx_size = p.as_base().lock.reader_array_size();
    erts_db_alc_mem_update(counters, sizeof_base_node() + rwmtx_size, 0);
    do_free_base_node(p.0.cast());
}

// Port of erts/emulator/beam/erl_db_catree.c (do_free_route_node), OTP-29.1.1.
fn do_free_route_node(vptr: *mut ()) {
    let p = vptr.cast::<DbTableCATreeNode>();
    // SAFETY: the unlinked route node's sole later-op or table-deletion owner owns it after all
    // concurrent readers have passed thread progress.
    unsafe {
        debug_assert!(!(*p).is_base_node);
        let route = (&raw mut (*p).u.route).cast::<DbTableCATreeRouteNode>();
        destroy_route_key(&raw mut (*route).key);
        std::ptr::drop_in_place(&raw mut (*route).lock);
        erts_free(ErtsAlcType::DB_TABLE, NonNull::new_unchecked(p.cast()));
    }
}

// Port of erts/emulator/beam/erl_db_catree.c (do_for_route_nodes), OTP-29.1.1.
pub(super) fn do_for_route_nodes(node: NodePtr, func: &mut dyn FnMut(usize)) {
    if !is_base_node(node) {
        do_for_route_nodes(get_left(node), func);
        func(node.as_route().key.oh);
        do_for_route_nodes(get_right(node), func);
    }
}

/// `func(key.oh)` for the key off-heap list of every route node waiting in a later op to be
/// freed, which a later-op `do_free_route_node` still holds on to. The caller blocks thread
/// progress.
// Port of erts/emulator/beam/erl_db_catree.c (erts_db_foreach_thr_prgr_offheap_catree,
// debug_free_route_node), OTP-29.1.1.
pub(in crate::db) fn erts_db_foreach_thr_prgr_offheap_catree(mut func: impl FnMut(usize)) {
    crate::erl_process::erts_debug_later_op_foreach(do_free_route_node, |_later, vnp| {
        let oh = NodePtr(vnp.cast()).as_route().key.oh;
        if oh != 0 {
            func(oh);
        }
    });
}

// Port of erts/emulator/beam/erl_db_catree.c (free_catree_route_node), OTP-29.1.1.
fn free_catree_route_node(counters: &FlxCtr, p: NodePtr) {
    let key_size = p.as_route().key.size;
    erts_db_alc_mem_update(counters, sizeof_route_node(key_size), 0);
    do_free_route_node(p.0.cast());
}

/// Schedule a retired base node for deferred reclamation via thread progress.
// Port of erts/emulator/beam/erl_db_catree.c (split_catree / join_catree: erts_schedule_db_free
// for a base node + ERTS_DB_ALC_MEM_UPDATE_ of its rwmtx size), OTP-29.1.1.
pub(super) fn schedule_free_base_node(counters: &FlxCtr, p: NodePtr) {
    let base = p.as_base();
    let rwmtx_size = base.lock.reader_array_size();
    let lop = base.free_item.get();
    // SAFETY: `p` has been unlinked and invalidated and its write lock has been released;
    // `lop` points to the node's embedded `ErtsThrPrgrLaterOp`.
    unsafe {
        erts_schedule_db_free(
            counters,
            do_free_base_node,
            NonNull::new_unchecked(p.0.cast()),
            lop,
            sizeof_base_node(),
        );
    }
    erts_db_alc_mem_update(counters, rwmtx_size, 0);
}

/// Schedule a retired route node for deferred reclamation via thread progress.
// Port of erts/emulator/beam/erl_db_catree.c (join_catree: erts_schedule_db_free for a route
// node), OTP-29.1.1.
pub(super) fn schedule_free_route_node(counters: &FlxCtr, p: NodePtr) {
    let route = p.as_route();
    let size = sizeof_route_node(route.key.size);
    let lop = route.free_item.get();
    // SAFETY: `p` has been unlinked and invalidated and its route lock has been released;
    // `lop` points to the node's embedded `ErtsThrPrgrLaterOp`.
    unsafe {
        erts_schedule_db_free(
            counters,
            do_free_route_node,
            NonNull::new_unchecked(p.0.cast()),
            lop,
            size,
        );
    }
}

/// Free the route and base nodes of a CA-tree incrementally, keeping the tree consistent on yield.
// Port of erts/emulator/beam/erl_db_catree.c (db_free_table_continue_catree), OTP-29.1.1.
pub(super) fn db_free_table_continue_catree_raw(
    root: &CATreeRoot,
    reds: &mut isize,
    counters: &FlxCtr,
    nr_of_deleted_items: &mut usize,
) {
    let mut node = root.get();
    if node.is_null() {
        return;
    }

    let mut rnode_stack_array = [NodePtr::NULL; STACK_NEED];
    let mut rnode_stack = CATreeNodeStack {
        pos: 0,
        array: &mut rnode_stack_array,
    };

    if is_base_node(node) {
        if base_root(node).is_some() {
            do_delete_base_node_cont(node, reds, counters, nr_of_deleted_items);
            if *reds < 0 {
                return;
            }
        }
        free_catree_base_node(counters, node);
    } else {
        loop {
            let left = get_left(node);
            let right = get_right(node);

            if !is_base_node(left) {
                rnode_stack.push(node);
                node = left;
            } else if !is_base_node(right) {
                rnode_stack.push(node);
                node = right;
            } else {
                if base_root(left).is_some() {
                    do_delete_base_node_cont(left, reds, counters, nr_of_deleted_items);
                    if *reds < 0 {
                        return;
                    }
                }
                if base_root(right).is_some() {
                    do_delete_base_node_cont(right, reds, counters, nr_of_deleted_items);
                    if *reds < 0 {
                        return;
                    }
                }

                free_catree_base_node(counters, right);
                free_catree_route_node(counters, node);

                let parent = rnode_stack.pop();
                if !parent.is_null() {
                    if node == get_left(parent) {
                        set_left(parent, left);
                    } else {
                        debug_assert_eq!(node, get_right(parent));
                        set_right(parent, left);
                    }

                    *reds -= 2;
                    if *reds < 0 {
                        return;
                    }

                    node = parent;
                } else {
                    free_catree_base_node(counters, left);
                    break;
                }
            }
        }
    }

    debug_assert!(*reds >= 0);
    root.set(NodePtr::NULL);
}

/// Iteratively free all AVL objects of a base node while keeping the base node itself.
// Port of erts/emulator/beam/erl_db_catree.c (do_delete_base_node_cont), OTP-29.1.1.
fn do_delete_base_node_cont(
    base_node: NodePtr,
    reds: &mut isize,
    counters: &FlxCtr,
    nr_of_deleted_items: &mut usize,
) {
    let mut slot = base_node.as_base().root.get();
    // SAFETY: caller holds exclusive ownership of the table; every `*mut AvlLink` on the
    // stack points to a distinct ancestor link in the AVL tree being torn down.
    unsafe {
        if (*slot).is_none() {
            return;
        }
        let mut stack_array = [std::ptr::null_mut::<AvlLink>(); STACK_NEED];
        let mut pos = 0usize;
        loop {
            let p = (*slot).as_mut().expect("linked AVL node");
            if p.prefix.left.is_some() {
                let left = &raw mut p.prefix.left;
                stack_array[pos] = slot;
                pos += 1;
                slot = left;
            } else if p.prefix.right.is_some() {
                let right = &raw mut p.prefix.right;
                stack_array[pos] = slot;
                pos += 1;
                slot = right;
            } else {
                let leaf = (*slot).take().expect("leaf AVL node");
                counters.add(NITEMS_COUNTER_ID, -1);
                *nr_of_deleted_items += 1;
                crate::db::dbterm::db_free_term(counters, leaf);

                if pos == 0 {
                    break;
                }
                pos -= 1;
                slot = stack_array[pos];
                *reds -= 1;
                if *reds < 0 {
                    return;
                }
            }
        }
    }
}
