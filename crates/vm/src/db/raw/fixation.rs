//! `DbFixation` intrusive table tree and process list.
// Port of erts/emulator/beam/erl_db.c (fix_table_locked, unfix_table_locked), OTP-29.1.1.

use std::mem::MaybeUninit;
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};

use arinsal_alloc::ethread::{ErtsMtx, EthrMutexGuard};
use arinsal_alloc::typed::{ErtsAlcType, erts_free};
use arinsal_term::{MagicBin, Term, cmp};

use crate::db::db_alloc::{erts_db_alloc, ets_misc_mem_add};
use crate::db::flxctr::FlxCtr;
use crate::db::{DbTableCommon, FixationState, TableWriteGuard, Tid, db_lock_free};

pub(in crate::db) struct FixationGuard<'a> {
    state: &'a mut FixationState,
    _lock: Option<EthrMutexGuard<'a>>,
}

// Port of erts/emulator/beam/erl_db.c (db_init_lock), OTP-29.1.1.
pub(in crate::db) fn db_init_fixlock() -> MaybeUninit<ErtsMtx> {
    if db_lock_free() {
        MaybeUninit::uninit()
    } else {
        MaybeUninit::new(ErtsMtx::new())
    }
}

impl DbTableCommon {
    // Port of erts/emulator/beam/erl_db.c (fix_table_locked), OTP-29.1.1.
    pub(in crate::db) fn lock_fixation(&self) -> FixationGuard<'_> {
        let lock = if db_lock_free() {
            None
        } else {
            // SAFETY: a table's fixation mutex remains in its published allocation until
            // reclamation, and was initialized by db_init_lock for this scheduler count.
            Some(unsafe { Pin::new_unchecked(self.fixlock.assume_init_ref()) }.lock())
        };
        // SAFETY: the mutex or the single normal scheduler serializes accesses until guard drop.
        let state = unsafe { &mut *self.fixation.get() };
        FixationGuard { state, _lock: lock }
    }

    // Port of erts/emulator/beam/erl_db.c (free_dbtable), OTP-29.1.1.
    pub(in crate::db) fn destroy_fixlock(&mut self) {
        if !db_lock_free() {
            // SAFETY: db_init_lock initialized this mutex for the fixed scheduler count.
            unsafe { self.fixlock.assume_init_drop() };
        }
    }
}

impl TableWriteGuard<'_> {
    // Port of erts/emulator/beam/erl_db.c (free_fixations_locked), OTP-29.1.1.
    pub(in crate::db) fn fixation_mut(&mut self) -> &mut FixationState {
        // SAFETY: this exclusive table lock excludes fixation operations by other threads.
        unsafe { &mut *self.common().fixation.get() }
    }
}

impl std::ops::Deref for FixationGuard<'_> {
    type Target = FixationState;

    fn deref(&self) -> &FixationState {
        self.state
    }
}

impl std::ops::DerefMut for FixationGuard<'_> {
    fn deref_mut(&mut self) -> &mut FixationState {
        self.state
    }
}

/// One `DbFixation`, linked in a table's `fixing_procs` tree and a process's PSD list.
#[repr(C)]
pub(in crate::db) struct DbFixation {
    pid: Term,
    table: MagicBin,
    count: usize,
    parent: *mut DbFixation,
    left: *mut DbFixation,
    right: *mut DbFixation,
    red: bool,
    tabs_prev: *mut DbFixation,
    tabs_next: *mut DbFixation,
}

/// `sizeof(DbFixation)`, the bytes charged to the table counter and to the misc ETS memory.
pub(in crate::db) const SIZEOF_DB_FIXATION: usize = size_of::<DbFixation>();

/// `erts_free(ERTS_ALC_T_DB_FIXATION, fix)` and `ERTS_ETS_MISC_MEM_ADD(-sizeof(DbFixation))`,
/// after the node's table reference is released as `erts_bin_release(fix->tabs.btid)`. `node`
/// is an unlinked `DbFixation` from [`FixingProcs::fix`] that no other path frees.
// Port of erts/emulator/beam/erl_db.c (erts_db_execute_free_fixation), OTP-29.1.1.
fn free_fixation(node: *mut DbFixation) {
    // SAFETY: the callers own the unlinked allocation and its initialized fields.
    unsafe {
        std::ptr::drop_in_place(node);
        erts_free(
            ErtsAlcType::DB_FIXATION,
            NonNull::new_unchecked(node.cast()),
        );
    }
    ets_misc_mem_add(-(SIZEOF_DB_FIXATION as isize));
}

/// The first fixation node in `ERTS_PSD_ETS_FIXED_TABLES`.
pub struct ProcessFixations(*mut DbFixation);

impl ProcessFixations {
    /// An empty PSD slot.
    pub const fn new() -> Self {
        Self(std::ptr::null_mut())
    }

    /// Reconstitute the PSD's intrusive-list head.
    ///
    /// # Safety
    /// A nonzero word must be a live `DbFixation` node protected by the process main lock.
    pub unsafe fn from_word(word: usize) -> Self {
        Self(word as *mut DbFixation)
    }

    /// The pointer word written back to `ERTS_PSD_ETS_FIXED_TABLES`.
    pub fn word(&self) -> usize {
        self.0 as usize
    }

    /// Insert a new node into the process's circular fixation list.
    pub(in crate::db) fn insert(&mut self, node: NonNull<DbFixation>) {
        let node = node.as_ptr();
        // SAFETY: `node` is a live fixation allocation and the PSD head is protected by its main lock.
        unsafe {
            if self.0.is_null() {
                (*node).tabs_prev = node;
                (*node).tabs_next = node;
                self.0 = node;
            } else {
                let first = self.0;
                let last = (*first).tabs_prev;
                (*node).tabs_prev = last;
                (*node).tabs_next = first;
                (*last).tabs_next = node;
                (*first).tabs_prev = node;
            }
        }
    }

    // Port of erts/emulator/beam/erl_db.c (unfix_table_locked), OTP-29.1.1.
    pub(in crate::db) fn unfix(&mut self, node: NonNull<DbFixation>) {
        // SAFETY: the table tree unlinked this live node. The current process main lock
        // protects its process list, where it stays linked until this call.
        unsafe { self.remove_node(node.as_ptr()) };
    }

    /// Remove and free one node by its table identity; a concurrent exit may already have done it.
    pub fn remove_table(&mut self, tid: &Tid) -> bool {
        // SAFETY: the process main lock protects every link; each linked node remains allocated
        // until it is removed from this list.
        unsafe {
            let mut node = self.0;
            if node.is_null() {
                return false;
            }
            loop {
                let next = (*node).tabs_next;
                let same_table = MagicBin::ptr_eq(&(*node).table, &tid.0.0);
                if same_table {
                    self.remove_node(node);
                    return true;
                }
                if next == self.0 {
                    return false;
                }
                node = next;
            }
        }
    }

    /// Remove one node from the process list and release its allocation.
    pub fn remove_first(&mut self) {
        assert!(!self.0.is_null());
        // SAFETY: the process main lock protects the head and its links.
        unsafe { self.remove_node(self.0) };
    }

    /// Unlink the first process node while leaving its allocation for table cleanup.
    pub(in crate::db) fn take_first(&mut self) -> Option<FixationInfo> {
        if self.0.is_null() {
            return None;
        }
        // SAFETY: the process main lock protects the list and its linked allocations.
        unsafe {
            let node = self.0;
            let info = FixationInfo {
                table: (*node).table.clone(),
                address: node as usize,
            };
            self.unlink_node(node);
            Some(info)
        }
    }

    unsafe fn remove_node(&mut self, node: *mut DbFixation) {
        // SAFETY: the caller holds the process main lock and `node` is linked in this list.
        unsafe {
            self.unlink_node(node);
            free_fixation(node);
        }
    }

    unsafe fn unlink_node(&mut self, node: *mut DbFixation) {
        // SAFETY: caller holds the process main lock and `node` is in this list.
        unsafe {
            let next = (*node).tabs_next;
            let prev = (*node).tabs_prev;
            if next == node {
                debug_assert_eq!(prev, node);
                self.0 = std::ptr::null_mut();
            } else {
                (*prev).tabs_next = next;
                (*next).tabs_prev = prev;
                if self.0 == node {
                    self.0 = next;
                }
            }
            (*node).tabs_prev = std::ptr::null_mut();
            (*node).tabs_next = std::ptr::null_mut();
        }
    }

    /// Remove a detached table node by the pointer carried in its ETS free-fixation task.
    pub fn remove_address(&mut self, address: usize) -> bool {
        // SAFETY: the task carries an address formerly linked in this process list. We compare
        // the address before dereferencing, so process-exit cleanup may already have freed it.
        unsafe {
            let mut node = self.0;
            if node.is_null() {
                return false;
            }
            loop {
                let next = (*node).tabs_next;
                if node as usize == address {
                    self.remove_node(node);
                    return true;
                }
                if next == self.0 {
                    return false;
                }
                node = next;
            }
        }
    }
}

impl Default for ProcessFixations {
    fn default() -> Self {
        Self::new()
    }
}

/// The process-side view of the first `DbFixation` node.
pub(in crate::db) struct FixationInfo {
    pub(in crate::db) table: MagicBin,
    pub(in crate::db) address: usize,
}

/// A table deletion work item equivalent to the pointer in `ERTS_PSTT_ETS_FREE_FIXATION`.
#[derive(Clone, Copy)]
pub struct DetachedFixation {
    pub pid: Term,
    pub address: usize,
}

/// The root of a table's `fixing_procs` red-black tree.
pub(in crate::db) struct FixingProcs {
    root: *mut DbFixation,
}

// SAFETY: the tree and all of its nodes are owned by one table.
unsafe impl Send for FixingProcs {}

impl FixingProcs {
    /// Whether no process owns a fixation node.
    pub(in crate::db) fn is_empty(&self) -> bool {
        self.root.is_null()
    }

    pub(in crate::db) const fn new() -> Self {
        Self {
            root: std::ptr::null_mut(),
        }
    }

    /// Increment the process's fixation, returning a fresh node for the process list.
    pub(in crate::db) fn fix(
        &mut self,
        pid: Term,
        table: super::TableBtid,
        counters: &FlxCtr,
    ) -> Option<NonNull<DbFixation>> {
        if let Some(node) = self.lookup(pid) {
            // SAFETY: the tree root and node links are protected by the table lock.
            unsafe { (*node).count += 1 };
            return None;
        }
        let node = erts_db_alloc(ErtsAlcType::DB_FIXATION, counters, SIZEOF_DB_FIXATION)
            .cast::<DbFixation>();
        ets_misc_mem_add(SIZEOF_DB_FIXATION as isize);
        // SAFETY: the allocation has the size and word alignment of `DbFixation` and is unpublished.
        unsafe {
            node.as_ptr().write(DbFixation {
                pid,
                table: table.retain(),
                count: 1,
                parent: std::ptr::null_mut(),
                left: std::ptr::null_mut(),
                right: std::ptr::null_mut(),
                red: true,
                tabs_prev: std::ptr::null_mut(),
                tabs_next: std::ptr::null_mut(),
            });
        }
        self.insert_node(node.as_ptr());
        Some(node)
    }

    /// Decrement one fixation and unlink the process node when its count reaches zero.
    pub(in crate::db) fn unfix(
        &mut self,
        pid: Term,
        fixed: &AtomicUsize,
    ) -> Option<NonNull<DbFixation>> {
        let node = self.lookup(pid)?;
        fixed.fetch_sub(1, Ordering::AcqRel);
        // SAFETY: the fixation lock (or the sole normal scheduler) protects the tree and count.
        unsafe {
            (*node).count -= 1;
            if (*node).count == 0 {
                self.delete_node(node);
                return NonNull::new(node);
            }
        }
        None
    }

    // Port of erts/emulator/beam/erl_rbtree.h (foreach_destroy, foreach_unordered__) and
    // erl_db.c (free_fixations_op), OTP-29.1.1.
    pub(in crate::db) fn foreach_destroy(
        &mut self,
        fixed: &AtomicUsize,
        mut visit: impl FnMut(DetachedFixation),
    ) {
        let mut node = self.root;
        self.root = std::ptr::null_mut();
        // SAFETY: the write-locked table owns the tree links. Read the parent and unlink the
        // leaf before the callback can free it or give another process ownership of it.
        unsafe {
            while !node.is_null() {
                while !(*node).left.is_null() || !(*node).right.is_null() {
                    node = if !(*node).left.is_null() {
                        (*node).left
                    } else {
                        (*node).right
                    };
                }
                let parent = (*node).parent;
                if !parent.is_null() {
                    if (*parent).left == node {
                        (*parent).left = std::ptr::null_mut();
                    } else {
                        debug_assert_eq!((*parent).right, node);
                        (*parent).right = std::ptr::null_mut();
                    }
                }
                fixed.fetch_sub((*node).count, Ordering::AcqRel);
                (*node).count = 0;
                visit(DetachedFixation {
                    pid: (*node).pid,
                    address: node as usize,
                });
                node = parent;
            }
        }
    }

    /// Find a process node in the table's tree.
    fn lookup(&self, pid: Term) -> Option<*mut DbFixation> {
        // SAFETY: the table lock protects every node reached from the root.
        unsafe {
            let mut node = self.root;
            while !node.is_null() {
                match cmp(pid, (*node).pid) {
                    std::cmp::Ordering::Less => node = (*node).left,
                    std::cmp::Ordering::Greater => node = (*node).right,
                    std::cmp::Ordering::Equal => return Some(node),
                }
            }
        }
        None
    }

    /// Remove a process-exit node from the tree after its PSD link was cleared.
    pub(in crate::db) fn cleanup_exit(&mut self, address: usize, fixed: &AtomicUsize) {
        // SAFETY: the caller holds the table lock; a live tree node remains allocated until this
        // operation removes it.
        unsafe {
            let node = address as *mut DbFixation;
            fixed.fetch_sub((*node).count, Ordering::AcqRel);
            (*node).count = 0;
            self.delete_node(node);
        }
    }

    /// Free a node removed from the table tree by `foreach_destroy`.
    pub(in crate::db) fn free_detached(address: usize) {
        // `foreach_destroy` removed this allocation from the table tree and exactly one process
        // cleanup or free-fixation task owns its deallocation.
        free_fixation(address as *mut DbFixation);
    }

    /// Visit each process fixation while the caller holds the fixation lock.
    // Port of erts/emulator/beam/erl_rbtree.h (foreach_unordered__), OTP-29.1.1.
    pub(in crate::db) fn foreach(&self, mut visit: impl FnMut(Term, usize)) {
        let mut node = self.root;
        if node.is_null() {
            return;
        }
        // SAFETY: the fixation lock keeps every node and all its links live throughout the walk.
        unsafe {
            loop {
                loop {
                    while !(*node).left.is_null() {
                        node = (*node).left;
                    }
                    if (*node).right.is_null() {
                        break;
                    }
                    node = (*node).right;
                }
                loop {
                    let parent = (*node).parent;
                    visit((*node).pid, (*node).count);
                    if parent.is_null() {
                        return;
                    }
                    let right = (*parent).right;
                    if !right.is_null() && right != node {
                        node = right;
                        break;
                    }
                    node = parent;
                }
            }
        }
    }

    fn insert_node(&mut self, node: *mut DbFixation) {
        // SAFETY: the table lock protects the root, and `node` is a fresh Box allocation.
        unsafe {
            let mut parent = std::ptr::null_mut();
            let mut cursor = self.root;
            while !cursor.is_null() {
                parent = cursor;
                cursor = if cmp((*node).pid, (*cursor).pid) == std::cmp::Ordering::Less {
                    (*cursor).left
                } else {
                    (*cursor).right
                };
            }
            (*node).parent = parent;
            if parent.is_null() {
                self.root = node;
            } else if cmp((*node).pid, (*parent).pid) == std::cmp::Ordering::Less {
                (*parent).left = node;
            } else {
                (*parent).right = node;
            }
            self.insert_fixup(node);
        }
    }

    unsafe fn insert_fixup(&mut self, mut node: *mut DbFixation) {
        // SAFETY: all pointers belong to this table's locked red-black tree.
        unsafe {
            while !(*node).parent.is_null() && (*(*node).parent).red {
                let parent = (*node).parent;
                let grand = (*parent).parent;
                if parent == (*grand).left {
                    let uncle = (*grand).right;
                    if !uncle.is_null() && (*uncle).red {
                        (*parent).red = false;
                        (*uncle).red = false;
                        (*grand).red = true;
                        node = grand;
                    } else {
                        if node == (*parent).right {
                            node = parent;
                            self.rotate_left(node);
                        }
                        let parent = (*node).parent;
                        let grand = (*parent).parent;
                        (*parent).red = false;
                        (*grand).red = true;
                        self.rotate_right(grand);
                    }
                } else {
                    let uncle = (*grand).left;
                    if !uncle.is_null() && (*uncle).red {
                        (*parent).red = false;
                        (*uncle).red = false;
                        (*grand).red = true;
                        node = grand;
                    } else {
                        if node == (*parent).left {
                            node = parent;
                            self.rotate_right(node);
                        }
                        let parent = (*node).parent;
                        let grand = (*parent).parent;
                        (*parent).red = false;
                        (*grand).red = true;
                        self.rotate_left(grand);
                    }
                }
            }
            if !self.root.is_null() {
                (*self.root).red = false;
            }
        }
    }

    unsafe fn delete_node(&mut self, node: *mut DbFixation) {
        // SAFETY: `node` is in this table's locked red-black tree.
        unsafe {
            let mut moved = node;
            let mut moved_was_red = (*moved).red;
            let child;
            let child_parent;
            if (*node).left.is_null() {
                child = (*node).right;
                child_parent = (*node).parent;
                self.transplant(node, (*node).right);
            } else if (*node).right.is_null() {
                child = (*node).left;
                child_parent = (*node).parent;
                self.transplant(node, (*node).left);
            } else {
                moved = self.minimum((*node).right);
                moved_was_red = (*moved).red;
                child = (*moved).right;
                if (*moved).parent == node {
                    child_parent = moved;
                    if !child.is_null() {
                        (*child).parent = moved;
                    }
                } else {
                    child_parent = (*moved).parent;
                    self.transplant(moved, (*moved).right);
                    (*moved).right = (*node).right;
                    (*(*moved).right).parent = moved;
                }
                self.transplant(node, moved);
                (*moved).left = (*node).left;
                (*(*moved).left).parent = moved;
                (*moved).red = (*node).red;
            }
            if !moved_was_red {
                self.delete_fixup(child, child_parent);
            }
            (*node).parent = std::ptr::null_mut();
            (*node).left = std::ptr::null_mut();
            (*node).right = std::ptr::null_mut();
        }
    }

    unsafe fn delete_fixup(&mut self, mut node: *mut DbFixation, mut parent: *mut DbFixation) {
        // SAFETY: the table lock protects this red-black tree; null children are black sentinels.
        unsafe {
            while node != self.root && (node.is_null() || !(*node).red) {
                if parent.is_null() {
                    break;
                }
                if node == (*parent).left {
                    let mut sibling = (*parent).right;
                    if !sibling.is_null() && (*sibling).red {
                        (*sibling).red = false;
                        (*parent).red = true;
                        self.rotate_left(parent);
                        sibling = (*parent).right;
                    }
                    if sibling.is_null()
                        || ((*sibling).left.is_null() || !(*(*sibling).left).red)
                            && ((*sibling).right.is_null() || !(*(*sibling).right).red)
                    {
                        if !sibling.is_null() {
                            (*sibling).red = true;
                        }
                        node = parent;
                        parent = (*node).parent;
                    } else {
                        if (*sibling).right.is_null() || !(*(*sibling).right).red {
                            if !(*sibling).left.is_null() {
                                (*(*sibling).left).red = false;
                            }
                            (*sibling).red = true;
                            self.rotate_right(sibling);
                            sibling = (*parent).right;
                        }
                        (*sibling).red = (*parent).red;
                        (*parent).red = false;
                        if !(*sibling).right.is_null() {
                            (*(*sibling).right).red = false;
                        }
                        self.rotate_left(parent);
                        node = self.root;
                        parent = std::ptr::null_mut();
                    }
                } else {
                    let mut sibling = (*parent).left;
                    if !sibling.is_null() && (*sibling).red {
                        (*sibling).red = false;
                        (*parent).red = true;
                        self.rotate_right(parent);
                        sibling = (*parent).left;
                    }
                    if sibling.is_null()
                        || ((*sibling).right.is_null() || !(*(*sibling).right).red)
                            && ((*sibling).left.is_null() || !(*(*sibling).left).red)
                    {
                        if !sibling.is_null() {
                            (*sibling).red = true;
                        }
                        node = parent;
                        parent = (*node).parent;
                    } else {
                        if (*sibling).left.is_null() || !(*(*sibling).left).red {
                            if !(*sibling).right.is_null() {
                                (*(*sibling).right).red = false;
                            }
                            (*sibling).red = true;
                            self.rotate_left(sibling);
                            sibling = (*parent).left;
                        }
                        (*sibling).red = (*parent).red;
                        (*parent).red = false;
                        if !(*sibling).left.is_null() {
                            (*(*sibling).left).red = false;
                        }
                        self.rotate_right(parent);
                        node = self.root;
                        parent = std::ptr::null_mut();
                    }
                }
            }
            if !node.is_null() {
                (*node).red = false;
            }
        }
    }

    unsafe fn transplant(&mut self, from: *mut DbFixation, to: *mut DbFixation) {
        // SAFETY: both nodes are in this table's locked tree and `to` may be null.
        unsafe {
            if (*from).parent.is_null() {
                self.root = to;
            } else if from == (*(*from).parent).left {
                (*(*from).parent).left = to;
            } else {
                (*(*from).parent).right = to;
            }
            if !to.is_null() {
                (*to).parent = (*from).parent;
            }
        }
    }

    unsafe fn minimum(&self, mut node: *mut DbFixation) -> *mut DbFixation {
        // SAFETY: `node` is non-null and belongs to the locked tree.
        unsafe {
            while !(*node).left.is_null() {
                node = (*node).left;
            }
            node
        }
    }

    unsafe fn rotate_left(&mut self, node: *mut DbFixation) {
        // SAFETY: `node` and its right child belong to the locked tree.
        unsafe {
            let pivot = (*node).right;
            (*node).right = (*pivot).left;
            if !(*pivot).left.is_null() {
                (*(*pivot).left).parent = node;
            }
            (*pivot).parent = (*node).parent;
            if (*node).parent.is_null() {
                self.root = pivot;
            } else if node == (*(*node).parent).left {
                (*(*node).parent).left = pivot;
            } else {
                (*(*node).parent).right = pivot;
            }
            (*pivot).left = node;
            (*node).parent = pivot;
        }
    }

    unsafe fn rotate_right(&mut self, node: *mut DbFixation) {
        // SAFETY: `node` and its left child belong to the locked tree.
        unsafe {
            let pivot = (*node).left;
            (*node).left = (*pivot).right;
            if !(*pivot).right.is_null() {
                (*(*pivot).right).parent = node;
            }
            (*pivot).parent = (*node).parent;
            if (*node).parent.is_null() {
                self.root = pivot;
            } else if node == (*(*node).parent).right {
                (*(*node).parent).right = pivot;
            } else {
                (*(*node).parent).left = pivot;
            }
            (*pivot).right = node;
            (*node).parent = pivot;
        }
    }
}

impl Default for FixingProcs {
    fn default() -> Self {
        Self::new()
    }
}
