//! `DbFixation` intrusive table tree and process list.
// Port of erts/emulator/beam/erl_db.c (fix_table_locked, unfix_table_locked), OTP-29.1.1.

use std::mem::MaybeUninit;
use std::pin::Pin;
use std::ptr::NonNull;

use arinsal_alloc::ethread::{ErtsMtx, EthrMutexGuard};
use arinsal_alloc::typed::{ErtsAlcType, erts_free};
use arinsal_term::{MagicBin, Term, cmp};

use crate::db::db_alloc::{erts_db_alc_mem_update, erts_db_alloc, ets_misc_mem_add};
use crate::db::{DbTableCommon, FixationState, TableWriteGuard, db_lock_free};

pub(crate) struct FixationGuard<'a> {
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
    pub(crate) fn lock_fixation(&self) -> FixationGuard<'_> {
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
    pub(crate) fn fixation_mut(&mut self) -> &mut FixationState {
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
pub(crate) struct DbFixation {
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
pub(crate) const SIZEOF_DB_FIXATION: usize = size_of::<DbFixation>();

impl DbFixation {
    /// `erts_db_alloc(ERTS_ALC_T_DB_FIXATION, tb, sizeof(DbFixation))`, `ERTS_ETS_MISC_MEM_ADD`
    /// and the field setup of `fix_table_locked`: `fix->tabs.btid = tb->common.btid` with its
    /// `erts_refc_inc(&btid->intern.refc, 2)`, `fix->procs.p`, `fix->counter = 1`.
    // Port of erts/emulator/beam/erl_db.c (fix_table_locked), OTP-29.1.1.
    pub(crate) fn alloc(common: &DbTableCommon, pid: Term) -> NonNull<DbFixation> {
        let node = erts_db_alloc(
            ErtsAlcType::DB_FIXATION,
            &common.counters,
            SIZEOF_DB_FIXATION,
        )
        .cast::<DbFixation>();
        ets_misc_mem_add(SIZEOF_DB_FIXATION as isize);
        // SAFETY: the allocation has the size and word alignment of `DbFixation` and is unpublished.
        unsafe {
            node.as_ptr().write(DbFixation {
                pid,
                table: super::TableBtid::new(&common.btid).retain(),
                count: 1,
                parent: std::ptr::null_mut(),
                left: std::ptr::null_mut(),
                right: std::ptr::null_mut(),
                red: true,
                tabs_prev: std::ptr::null_mut(),
                tabs_next: std::ptr::null_mut(),
            });
        }
        node
    }

    /// `erts_bin_release(fix->tabs.btid)`, `erts_db_free(ERTS_ALC_T_DB_FIXATION, tb, fix,
    /// sizeof(DbFixation))` and `ERTS_ETS_MISC_MEM_ADD(-sizeof(DbFixation))`.
    // Port of erts/emulator/beam/erl_db.c (unfix_table_locked, free_fixations_op), OTP-29.1.1.
    pub(crate) fn db_free(common: &DbTableCommon, node: NonNull<DbFixation>) {
        erts_db_alc_mem_update(&common.counters, SIZEOF_DB_FIXATION, 0);
        free_fixation(node.as_ptr());
    }

    /// `ERTS_DB_ALC_MEM_UPDATE_(tb, sizeof(DbFixation), 0)`: the table gives up the node's bytes
    /// while another process still owns the allocation.
    // Port of erts/emulator/beam/erl_db.c (free_fixations_op, proc_cleanup_fixed_table),
    // OTP-29.1.1.
    pub(crate) fn mem_update_free(common: &DbTableCommon) {
        erts_db_alc_mem_update(&common.counters, SIZEOF_DB_FIXATION, 0);
    }

    /// `erts_bin_release(fix->tabs.btid)`, `erts_free(ERTS_ALC_T_DB_FIXATION, fix)` and
    /// `ERTS_ETS_MISC_MEM_ADD(-sizeof(DbFixation))` of a node the table no longer accounts for.
    // Port of erts/emulator/beam/erl_db.c (erts_db_execute_free_fixation,
    // proc_cleanup_fixed_table), OTP-29.1.1.
    pub(crate) fn free_detached(node: NonNull<DbFixation>) {
        free_fixation(node.as_ptr());
    }

    /// `fix->procs.p->common.id`.
    pub(crate) fn pid(node: NonNull<DbFixation>) -> Term {
        // SAFETY: a fixation node stays allocated while it is linked in a table tree or
        // process list, and its pid never changes.
        unsafe { (*node.as_ptr()).pid }
    }

    /// `fix->tabs.btid`: the table the node fixates, as the owner of a new reference.
    pub(crate) fn btid(node: NonNull<DbFixation>) -> MagicBin {
        // SAFETY: the node is allocated; the table reference it holds is released only by free.
        unsafe { (*node.as_ptr()).table.clone() }
    }

    /// `++(fix->counter)`; the caller holds the table's fixation lock.
    pub(crate) fn counter_inc(node: NonNull<DbFixation>) {
        // SAFETY: the fixation lock (or the sole normal scheduler) protects the counter.
        unsafe { (*node.as_ptr()).count += 1 };
    }

    /// `--(fix->counter)`, returning the new value; the caller holds the fixation lock.
    pub(crate) fn counter_dec(node: NonNull<DbFixation>) -> usize {
        // SAFETY: the fixation lock (or the sole normal scheduler) protects the counter.
        unsafe {
            (*node.as_ptr()).count -= 1;
            (*node.as_ptr()).count
        }
    }

    /// `diff = -fix->counter; fix->counter = 0`, returning the old counter.
    pub(crate) fn counter_clear(node: NonNull<DbFixation>) -> usize {
        // SAFETY: the table lock protects the counter of a node still in its tree.
        unsafe { std::mem::replace(&mut (*node.as_ptr()).count, 0) }
    }
}

/// `erts_bin_release(fix->tabs.btid)`, `erts_free(ERTS_ALC_T_DB_FIXATION, fix)` and
/// `ERTS_ETS_MISC_MEM_ADD(-sizeof(DbFixation))`. `node` is an unlinked `DbFixation` that no
/// other path frees.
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

    /// `erts_psd_get(p, ERTS_PSD_ETS_FIXED_TABLES)`: the first node of the process list.
    pub(crate) fn first(&self) -> Option<NonNull<DbFixation>> {
        NonNull::new(self.0)
    }

    /// Insert a new node into the process's circular fixation list.
    // Port of erts/emulator/beam/erl_db.c (fixed_tabs_insert), OTP-29.1.1.
    pub(crate) fn fixed_tabs_insert(&mut self, node: NonNull<DbFixation>) {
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

    /// Unlink one node from the process list, leaving its allocation to the caller.
    // Port of erts/emulator/beam/erl_db.c (fixed_tabs_delete), OTP-29.1.1.
    pub(crate) fn fixed_tabs_delete(&mut self, node: NonNull<DbFixation>) {
        let node = node.as_ptr();
        // SAFETY: the caller holds the process main lock and `node` is linked in this list.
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
}

impl Default for ProcessFixations {
    fn default() -> Self {
        Self::new()
    }
}

/// The root of a table's `fixing_procs` red-black tree.
pub(crate) struct FixingProcs {
    root: *mut DbFixation,
}

// SAFETY: the tree and all of its nodes are owned by one table.
unsafe impl Send for FixingProcs {}

impl FixingProcs {
    /// Whether no process owns a fixation node.
    pub(crate) fn is_empty(&self) -> bool {
        self.root.is_null()
    }

    pub(crate) const fn new() -> Self {
        Self {
            root: std::ptr::null_mut(),
        }
    }

    /// `fixing_procs_rbt_insert(&tb->common.fixing_procs, fix)`.
    pub(crate) fn fixing_procs_rbt_insert(&mut self, node: NonNull<DbFixation>) {
        self.insert_node(node.as_ptr());
    }

    /// `fixing_procs_rbt_delete(&tb->common.fixing_procs, fix)`.
    pub(crate) fn fixing_procs_rbt_delete(&mut self, node: NonNull<DbFixation>) {
        // SAFETY: the caller holds the table's fixation lock and `node` is in this tree.
        unsafe { self.delete_node(node.as_ptr()) };
    }

    /// `fixing_procs_rbt_foreach_destroy` of `free_fixations_locked`: visit every node, leaves
    /// first, after it was unlinked from the tree. `visit` takes over each node.
    // Port of erts/emulator/beam/erl_rbtree.h (foreach_destroy, foreach_unordered__),
    // OTP-29.1.1.
    pub(crate) fn fixing_procs_rbt_foreach_destroy(
        &mut self,
        mut visit: impl FnMut(NonNull<DbFixation>),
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
                visit(NonNull::new_unchecked(node));
                node = parent;
            }
        }
    }

    /// `fixing_procs_rbt_lookup(tb->common.fixing_procs, p)`: find a process node in the tree.
    pub(crate) fn fixing_procs_rbt_lookup(&self, pid: Term) -> Option<NonNull<DbFixation>> {
        // SAFETY: the table lock protects every node reached from the root.
        unsafe {
            let mut node = self.root;
            while !node.is_null() {
                match cmp(pid, (*node).pid) {
                    res if res < 0 => node = (*node).left,
                    res if res > 0 => node = (*node).right,
                    _ => return NonNull::new(node),
                }
            }
        }
        None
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
        // SAFETY: the table lock protects the root, and `node` is a fresh `erts_db_alloc` allocation.
        unsafe {
            let mut parent = std::ptr::null_mut();
            let mut cursor = self.root;
            while !cursor.is_null() {
                parent = cursor;
                cursor = if cmp((*node).pid, (*cursor).pid) < 0 {
                    (*cursor).left
                } else {
                    (*cursor).right
                };
            }
            (*node).parent = parent;
            if parent.is_null() {
                self.root = node;
            } else if cmp((*node).pid, (*parent).pid) < 0 {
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
