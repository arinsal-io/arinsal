//! Port of erts/emulator/beam/erl_db_catree.c and erts/emulator/beam/erl_db_catree.h, OTP-29.1.1.

use super::{
    DB_CATREE_DEBUG_RANDOM_SPLIT_JOIN, DB_CATREE_FORCE_SPLIT, DbTable, DbTableCommon, EtsError,
    HeapAlloc, StoredTerm, Term, TreeDbTerm, cmp,
};
use crate::db::TREE_DBTERM_OFFSET;
use crate::db::dbterm::db_free_term;
use crate::db::dbterm::{
    DbTreeStack, DbTreeStackGuard, Link as AvlLink, StackStorage, TreeDbHandle, join_trees,
    put_dbterm_tree, split_tree, tree_linkout,
};
use crate::db::match_spec::cmp_partly_bound;
use crate::db::tree::{
    InsertResult, Node, db_copy_key_and_object_tree, db_foreach_offheap_tree_common, put_tree_term,
};
use crate::db::{
    DbUpdateHandle, DbUpdateU, LockedHeap, NITEMS_COUNTER_ID, SavedKey, SelectModify, TableGuard,
    TableReadGuard, TreeModifyEnd, key_of,
};
use arinsal_erts_process::sched_random::erts_sched_local_random;
use arinsal_term::{MagicBin, ProcessHeapHandle, TermBuilder};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

mod raw;
pub(in crate::db) use raw::erts_db_foreach_thr_prgr_offheap_catree;
use raw::{
    BaseNodeRoot, CATreeRoot, ERL_DB_CATREE_HIGH_CONTENTION_LIMIT,
    ERL_DB_CATREE_LOCK_GRAVITY_CONTRIBUTION, ERL_DB_CATREE_LOCK_GRAVITY_PATTERN,
    ERL_DB_CATREE_LOW_CONTENTION_LIMIT, ERL_DB_CATREE_MAX_ROUTE_NODE_LAYER_HEIGHT, NodePtr,
    SearchKeyPtr, base_is_valid, base_node_stat_add, base_node_stat_read, base_node_stat_set,
    base_node_stat_sub, base_root, base_root_mut, create_base_node, create_route_node,
    db_free_table_continue_catree_raw, get_left, get_left_acqb, get_right, get_right_acqb,
    get_route_node_key, is_base_node, lock_route_node, rlock_base_node, route_is_valid,
    runlock_base_node_no_rand, schedule_free_base_node, schedule_free_route_node, set_base_valid,
    set_left_relb, set_right_relb, set_route_valid, try_wlock_base_node, unlock_route_node,
    wlock_base_node, wunlock_base_node,
};

/// One mutation requested by the ordered match traversal.
pub(in crate::db) enum SelectModifyAction {
    Keep,
    Delete,
    Replace(TreeDbTerm),
}

/// Ordered ETS storage whose AVL bases split and join as lock contention changes.
// Port of erts/emulator/beam/erl_db_catree.h (DbTableCATree), OTP-29.1.1.
pub(in crate::db) struct DbTableCATree {
    root: CATreeRoot,
    deletion: bool,
    nr_of_deleted_items: usize,
    nr_of_deleted_items_wb: Option<MagicBin>,
}

/// Alias kept for the table-suffix union and db dispatch layer.
pub(in crate::db) type CATree = DbTableCATree;

// Port of erts/emulator/beam/erl_db_catree.c (DbCATreeNrOfItemsDeletedWb), OTP-29.1.1.
struct NrOfItemsDeletedWb(AtomicUsize);

arinsal_term::magic_payload!(NrOfItemsDeletedWb => db_catree_nr_of_items_deleted_wb_dtor,);

/// Parent route node and depth returned by `find_base_node`.
// Port of erts/emulator/beam/erl_db_catree.c (FindBaseNode), OTP-29.1.1.
pub(super) struct FindBaseNode {
    parent: NodePtr,
    current_level: usize,
}

/// The CA-tree fields of `DbUpdateHandle.u.catree` (`base_node`, `parent`, `current_level`).
// Port of erts/emulator/beam/erl_db_util.h (DbUpdateHandle.u.catree), OTP-29.1.1.
pub(super) type CATreeDbLock<'a> = (FindBaseNode, BaseNodeRoot<'a>);

/// A held AVL slot and the base-node fields needed to adapt and unlock it.
pub(super) type CATreeDbHandle<'a> = TreeDbHandle<'a, CATreeDbLock<'a>>;

/// Summary statistics of the CA-tree routing/base layer.
// Port of erts/emulator/beam/erl_db_catree.h (DbCATreeStats), OTP-29.1.1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::db) struct DbCATreeStats {
    pub(in crate::db) route_nodes: usize,
    pub(in crate::db) base_nodes: usize,
    pub(in crate::db) max_depth: usize,
}

/// Compares a key against the key stored in a route node.
// Port of erts/emulator/beam/erl_db_catree.c (cmp_key_route), OTP-29.1.1.
#[inline(always)]
fn cmp_key_route(key: Term, obj: NodePtr) -> isize {
    cmp(key, get_route_node_key(obj))
}

/// Whether an AVL subtree contains fewer than two elements.
// Port of erts/emulator/beam/erl_db_catree.c (less_than_two_elements), OTP-29.1.1.
#[inline(always)]
fn less_than_two_elements(root: &AvlLink) -> bool {
    root.as_deref()
        .is_none_or(|node| node.prefix.left.is_none() && node.prefix.right.is_none())
}

/// Provoke random splits/joins in debug builds when `DB_CATREE_DEBUG_RANDOM_SPLIT_JOIN` is set.
// Port of erts/emulator/beam/erl_db_catree.c (dbg_provoke_random_splitjoin), OTP-29.1.1.
#[inline]
fn dbg_provoke_random_splitjoin(common: &DbTableCommon, base_node: NodePtr) {
    if cfg!(debug_assertions)
        && common.status.get() & (DB_CATREE_FORCE_SPLIT | DB_CATREE_DEBUG_RANDOM_SPLIT_JOIN)
            == DB_CATREE_DEBUG_RANDOM_SPLIT_JOIN
    {
        match erts_sched_local_random(0) % 8 {
            1 => base_node_stat_add(base_node, 1 + ERL_DB_CATREE_HIGH_CONTENTION_LIMIT),
            2 => base_node_stat_sub(base_node, -1 + ERL_DB_CATREE_LOW_CONTENTION_LIMIT),
            _ => {}
        }
    }
}

/// Root iterator holding one locked base node at a time, matching `CATreeRootIterator`.
// Port of erts/emulator/beam/erl_db_catree.h (CATreeRootIterator), OTP-29.1.1.
struct CATreeRootIterator<'a> {
    tb: &'a DbTableCATree,
    common: &'a DbTableCommon,
    next_route_key: Term,
    locked_bnode: NodePtr,
    bnode_parent: NodePtr,
    bnode_level: usize,
    read_only: bool,
    search_key: SearchKeyPtr,
}

impl<'a> CATreeRootIterator<'a> {
    // Port of erts/emulator/beam/erl_db_catree.c (init_root_iterator), OTP-29.1.1.
    #[inline]
    fn init(tb: &'a DbTableCATree, common: &'a DbTableCommon, read_only: bool) -> Self {
        Self {
            tb,
            common,
            next_route_key: Term::NON_VALUE,
            locked_bnode: NodePtr::NULL,
            bnode_parent: NodePtr::NULL,
            bnode_level: 0,
            read_only,
            search_key: SearchKeyPtr::NULL,
        }
    }

    // Port of erts/emulator/beam/erl_db_catree.h (DbTableCATreeBaseNode.root), OTP-29.1.1.
    #[inline(always)]
    fn locked_root(&self) -> &AvlLink {
        debug_assert!(!self.locked_bnode.is_null());
        base_root(self.locked_bnode)
    }

    // Port of erts/emulator/beam/erl_db_catree.h (DbTableCATreeBaseNode.root), OTP-29.1.1.
    #[inline(always)]
    fn locked_root_mut(&mut self) -> &mut AvlLink {
        debug_assert!(!self.locked_bnode.is_null() && !self.read_only);
        base_root_mut(self.locked_bnode)
    }

    // Port of erts/emulator/beam/erl_db_catree.c (lock_iter_base_node), OTP-29.1.1.
    #[inline]
    fn lock_iter_base_node(&mut self, base_node: NodePtr, parent: NodePtr, current_level: usize) {
        debug_assert!(self.locked_bnode.is_null());
        if self.read_only {
            rlock_base_node(base_node);
        } else {
            wlock_base_node(base_node);
            self.bnode_parent = parent;
            self.bnode_level = current_level;
        }
        self.locked_bnode = base_node;
    }

    // Port of erts/emulator/beam/erl_db_catree.c (unlock_iter_base_node), OTP-29.1.1.
    #[inline]
    fn unlock_iter_base_node(&mut self) {
        debug_assert!(!self.locked_bnode.is_null());
        let bnode = self.locked_bnode;
        self.locked_bnode = NodePtr::NULL;
        if self.read_only {
            self.tb.runlock_base_node(self.common, bnode);
        } else if base_is_valid(bnode) {
            self.tb.wunlock_adapt_base_node(
                self.common,
                bnode,
                self.bnode_parent,
                self.bnode_level,
            );
        } else {
            wunlock_base_node(bnode);
        }
    }

    // Port of erts/emulator/beam/erl_db_catree.c (destroy_root_iterator), OTP-29.1.1.
    #[inline]
    fn destroy(&mut self) {
        if !self.locked_bnode.is_null() {
            self.unlock_iter_base_node();
        }
        self.search_key.free();
    }

    // Port of erts/emulator/beam/erl_db_catree.c (catree_find_root), OTP-29.1.1.
    fn find_root(&mut self, key: Term) {
        let mut fbn = FindBaseNode {
            parent: NodePtr::NULL,
            current_level: 0,
        };
        loop {
            let base_node = self.tb.find_base_node(key, Some(&mut fbn));
            self.lock_iter_base_node(base_node, fbn.parent, fbn.current_level);
            if base_is_valid(base_node) {
                return;
            }
            self.unlock_iter_base_node();
        }
    }

    // Port of erts/emulator/beam/erl_db_catree.c (catree_find_nextprev_root), OTP-29.1.1.
    fn find_nextprev_root(&mut self, forward: bool, search_keyp: Option<&mut Term>) -> bool {
        let mut route_key = self.next_route_key;

        if !self.locked_bnode.is_null() {
            if let Some(keyp) = search_keyp {
                *keyp = self.search_key.save(*keyp);
            }
            self.unlock_iter_base_node();
        }

        if route_key.is_non_value() {
            return false;
        }

        #[cfg(debug_assertions)]
        let mut rejected_invalid = NodePtr::NULL;
        #[cfg(debug_assertions)]
        let mut rejected_empty = NodePtr::NULL;

        loop {
            let mut node = self.tb.root.get_acqb();
            let mut current_level = 0usize;
            let mut parent = NodePtr::NULL;
            let mut next_route_node = NodePtr::NULL;
            while !is_base_node(node) {
                current_level += 1;
                parent = node;
                if forward {
                    if cmp_key_route(route_key, node) < 0 {
                        next_route_node = node;
                        node = get_left_acqb(node);
                    } else {
                        node = get_right_acqb(node);
                    }
                } else if cmp_key_route(route_key, node) > 0 {
                    next_route_node = node;
                    node = get_right_acqb(node);
                } else {
                    node = get_left_acqb(node);
                }
            }
            #[cfg(debug_assertions)]
            debug_assert_ne!(node, rejected_invalid);
            self.lock_iter_base_node(node, parent, current_level);
            if base_is_valid(node) {
                #[cfg(debug_assertions)]
                debug_assert_ne!(node, rejected_empty);
                if base_root(node).is_some() {
                    self.next_route_key = if !next_route_node.is_null() {
                        get_route_node_key(next_route_node)
                    } else {
                        Term::NON_VALUE
                    };
                    return true;
                }
                if next_route_node.is_null() {
                    self.next_route_key = Term::NON_VALUE;
                    self.unlock_iter_base_node();
                    return false;
                }
                route_key = get_route_node_key(next_route_node);
                #[cfg(debug_assertions)]
                {
                    rejected_empty = node;
                }
            } else {
                #[cfg(debug_assertions)]
                {
                    rejected_invalid = node;
                }
            }
            self.unlock_iter_base_node();
        }
    }

    // Port of erts/emulator/beam/erl_db_catree.c (catree_find_next_root), OTP-29.1.1.
    #[inline]
    fn find_next_root(&mut self, keyp: Option<&mut Term>) -> bool {
        self.find_nextprev_root(true, keyp)
    }

    // Port of erts/emulator/beam/erl_db_catree.c (catree_find_prev_root), OTP-29.1.1.
    #[inline]
    fn find_prev_root(&mut self, keyp: Option<&mut Term>) -> bool {
        self.find_nextprev_root(false, keyp)
    }

    // Port of erts/emulator/beam/erl_db_catree.c (catree_find_next_from_pb_key_root), OTP-29.1.1.
    fn find_next_from_pb_key_root(&mut self, pb_key: Term) {
        debug_assert!(self.locked_bnode.is_null());
        #[cfg(debug_assertions)]
        let mut rejected_base = NodePtr::NULL;

        loop {
            let mut node = self.tb.root.get_acqb();
            let mut current_level = 0usize;
            let mut parent = NodePtr::NULL;
            let mut next_route_node = NodePtr::NULL;
            while !is_base_node(node) {
                current_level += 1;
                parent = node;
                if cmp_partly_bound(pb_key, get_route_node_key(node)) >= 0 {
                    next_route_node = node;
                    node = get_right_acqb(node);
                } else {
                    node = get_left_acqb(node);
                }
            }
            #[cfg(debug_assertions)]
            debug_assert_ne!(node, rejected_base);
            self.lock_iter_base_node(node, parent, current_level);
            if base_is_valid(node) {
                self.next_route_key = if !next_route_node.is_null() {
                    get_route_node_key(next_route_node)
                } else {
                    Term::NON_VALUE
                };
                return;
            }
            self.unlock_iter_base_node();
            #[cfg(debug_assertions)]
            {
                rejected_base = node;
            }
        }
    }

    // Port of erts/emulator/beam/erl_db_catree.c (catree_find_prev_from_pb_key_root), OTP-29.1.1.
    fn find_prev_from_pb_key_root(&mut self, key: Term) {
        debug_assert!(self.locked_bnode.is_null());
        #[cfg(debug_assertions)]
        let mut rejected_base = NodePtr::NULL;

        loop {
            let mut node = self.tb.root.get_acqb();
            let mut current_level = 0usize;
            let mut parent = NodePtr::NULL;
            let mut next_route_node = NodePtr::NULL;
            while !is_base_node(node) {
                current_level += 1;
                parent = node;
                if cmp_partly_bound(key, get_route_node_key(node)) <= 0 {
                    next_route_node = node;
                    node = get_left_acqb(node);
                } else {
                    node = get_right_acqb(node);
                }
            }
            #[cfg(debug_assertions)]
            debug_assert_ne!(node, rejected_base);
            self.lock_iter_base_node(node, parent, current_level);
            if base_is_valid(node) {
                self.next_route_key = if !next_route_node.is_null() {
                    get_route_node_key(next_route_node)
                } else {
                    Term::NON_VALUE
                };
                return;
            }
            self.unlock_iter_base_node();
            #[cfg(debug_assertions)]
            {
                rejected_base = node;
            }
        }
    }

    // Port of erts/emulator/beam/erl_db_catree.c (catree_find_firstlast_root), OTP-29.1.1.
    fn find_firstlast_root(&mut self, first: bool) {
        #[cfg(debug_assertions)]
        let mut rejected_base = NodePtr::NULL;

        loop {
            let mut node = self.tb.root.get_acqb();
            let mut current_level = 0usize;
            let mut next_route_node = NodePtr::NULL;
            while !is_base_node(node) {
                current_level += 1;
                next_route_node = node;
                node = if first {
                    get_left_acqb(node)
                } else {
                    get_right_acqb(node)
                };
            }
            #[cfg(debug_assertions)]
            debug_assert_ne!(node, rejected_base);
            self.lock_iter_base_node(node, next_route_node, current_level);
            if base_is_valid(node) {
                self.next_route_key = if !next_route_node.is_null() {
                    get_route_node_key(next_route_node)
                } else {
                    Term::NON_VALUE
                };
                return;
            }
            self.unlock_iter_base_node();
            #[cfg(debug_assertions)]
            {
                rejected_base = node;
            }
        }
    }

    // Port of erts/emulator/beam/erl_db_catree.c (catree_find_first_root), OTP-29.1.1.
    #[inline]
    fn find_first_root(&mut self) {
        self.find_firstlast_root(true);
    }

    // Port of erts/emulator/beam/erl_db_catree.c (catree_find_last_root), OTP-29.1.1.
    #[inline]
    fn find_last_root(&mut self) {
        self.find_firstlast_root(false);
    }
}

impl Drop for CATreeRootIterator<'_> {
    // Port of erts/emulator/beam/erl_db_catree.c (destroy_root_iterator), OTP-29.1.1.
    fn drop(&mut self) {
        self.destroy();
    }
}

impl DbTableCATree {
    // Port of erts/emulator/beam/erl_db_catree.c (db_create_catree), OTP-29.1.1.
    pub(in crate::db) fn new(common: &DbTableCommon) -> Self {
        let root = create_base_node(common, None);
        let root_atomic = CATreeRoot::new();
        root_atomic.set_relb(root);
        Self {
            root: root_atomic,
            deletion: false,
            nr_of_deleted_items: 0,
            nr_of_deleted_items_wb: None,
        }
    }

    // Port of erts/emulator/beam/erl_db_tree.c (db_slot_tree_common item count), OTP-29.1.1.
    pub(in crate::db) fn count(&self, common: &DbTableCommon) -> usize {
        common.counters.read_approx(NITEMS_COUNTER_ID).max(0) as usize
    }

    // Port of erts/emulator/beam/erl_db_catree.c (find_base_node), OTP-29.1.1.
    #[inline]
    fn find_base_node(&self, key: Term, mut fbn: Option<&mut FindBaseNode>) -> NodePtr {
        let mut node = self.root.get_acqb();
        if let Some(fbn) = fbn.as_deref_mut() {
            fbn.parent = NodePtr::NULL;
            fbn.current_level = 0;
        }
        while !is_base_node(node) {
            if let Some(fbn) = fbn.as_deref_mut() {
                fbn.current_level += 1;
                fbn.parent = node;
            }
            if cmp_key_route(key, node) < 0 {
                node = get_left_acqb(node);
            } else {
                node = get_right_acqb(node);
            }
        }
        node
    }

    // Port of erts/emulator/beam/erl_db_catree.c (find_rlock_valid_base_node), OTP-29.1.1.
    #[inline]
    fn find_rlock_valid_base_node(&self, key: Term) -> NodePtr {
        loop {
            let base_node = self.find_base_node(key, None);
            rlock_base_node(base_node);
            if base_is_valid(base_node) {
                return base_node;
            }
            runlock_base_node_no_rand(base_node);
        }
    }

    // Port of erts/emulator/beam/erl_db_catree.c (find_wlock_valid_base_node), OTP-29.1.1.
    #[inline]
    fn find_wlock_valid_base_node(&self, key: Term, fbn: &mut FindBaseNode) -> NodePtr {
        loop {
            let base_node = self.find_base_node(key, Some(fbn));
            wlock_base_node(base_node);
            if base_is_valid(base_node) {
                return base_node;
            }
            wunlock_base_node(base_node);
        }
    }

    // Port of erts/emulator/beam/erl_db_catree.c (runlock_base_node), OTP-29.1.1.
    #[inline]
    fn runlock_base_node(&self, common: &DbTableCommon, base_node: NodePtr) {
        runlock_base_node_no_rand(base_node);
        self.do_random_join_with_low_probability(common, base_node.addr() as u64);
    }

    // Port of erts/emulator/beam/erl_db_catree.c (wunlock_adapt_base_node), OTP-29.1.1.
    #[inline]
    fn wunlock_adapt_base_node(
        &self,
        common: &DbTableCommon,
        node: NodePtr,
        parent: NodePtr,
        current_level: usize,
    ) {
        let base_node_lock_stat = base_node_stat_read(node);
        dbg_provoke_random_splitjoin(common, node);
        if (base_root(node).is_none()
            && !parent.is_null()
            && common.status.get() & DB_CATREE_FORCE_SPLIT == 0)
            || base_node_lock_stat < ERL_DB_CATREE_LOW_CONTENTION_LIMIT
        {
            self.join_catree(common, node, parent);
        } else if base_node_lock_stat > ERL_DB_CATREE_HIGH_CONTENTION_LIMIT
            && current_level < ERL_DB_CATREE_MAX_ROUTE_NODE_LAYER_HEIGHT
        {
            self.split_catree(common, node, parent);
        } else {
            wunlock_base_node(node);
        }
    }

    // Port of erts/emulator/beam/erl_db_catree.c (do_random_join_with_low_probability), OTP-29.1.1.
    #[inline]
    fn do_random_join_with_low_probability(&self, common: &DbTableCommon, seed: u64) {
        let rand = erts_sched_local_random(seed);
        if (rand & ERL_DB_CATREE_LOCK_GRAVITY_PATTERN) == 0 {
            self.do_random_join(common, rand);
        }
    }

    // Port of erts/emulator/beam/erl_db_catree.c (do_random_join), OTP-29.1.1.
    #[cold]
    #[inline(never)]
    fn do_random_join(&self, common: &DbTableCommon, rand: u32) {
        let mut node = self.root.get_acqb();
        let mut parent = NodePtr::NULL;
        let mut level = 0usize;
        while !is_base_node(node) {
            parent = node;
            if (rand & (1u32 << level)) == 0 {
                node = get_left_acqb(node);
            } else {
                node = get_right_acqb(node);
            }
            level += 1;
        }
        base_node_stat_sub(node, ERL_DB_CATREE_LOCK_GRAVITY_CONTRIBUTION);
        let stat = base_node_stat_read(node);
        if (ERL_DB_CATREE_LOW_CONTENTION_LIMIT..=ERL_DB_CATREE_HIGH_CONTENTION_LIMIT)
            .contains(&stat)
        {
            return;
        }
        if !parent.is_null() && !try_wlock_base_node(node) {
            if !base_is_valid(node) {
                wunlock_base_node(node);
                return;
            }
            self.wunlock_adapt_base_node(common, node, parent, level);
        }
    }

    // Port of erts/emulator/beam/erl_db_catree.c (parent_of), OTP-29.1.1.
    #[inline]
    fn parent_of(&self, child: NodePtr) -> NodePtr {
        let key = get_route_node_key(child);
        let mut current = self.root.get_acqb();
        let mut prev = NodePtr::NULL;
        while current != child {
            prev = current;
            if cmp_key_route(key, current) < 0 {
                current = get_left_acqb(current);
            } else {
                current = get_right_acqb(current);
            }
        }
        prev
    }

    // Port of erts/emulator/beam/erl_db_catree.c (leftmost_base_node), OTP-29.1.1.
    #[inline]
    fn leftmost_base_node(mut node: NodePtr) -> NodePtr {
        while !is_base_node(node) {
            node = get_left_acqb(node);
        }
        node
    }

    // Port of erts/emulator/beam/erl_db_catree.c (rightmost_base_node), OTP-29.1.1.
    #[inline]
    fn rightmost_base_node(mut node: NodePtr) -> NodePtr {
        while !is_base_node(node) {
            node = get_right_acqb(node);
        }
        node
    }

    // Port of erts/emulator/beam/erl_db_catree.c (leftmost_route_node), OTP-29.1.1.
    #[inline]
    fn leftmost_route_node(mut node: NodePtr) -> NodePtr {
        let mut prev_node = NodePtr::NULL;
        while !is_base_node(node) {
            prev_node = node;
            node = get_left_acqb(node);
        }
        prev_node
    }

    // Port of erts/emulator/beam/erl_db_catree.c (rightmost_route_node), OTP-29.1.1.
    #[inline]
    fn rightmost_route_node(mut node: NodePtr) -> NodePtr {
        let mut prev_node = NodePtr::NULL;
        while !is_base_node(node) {
            prev_node = node;
            node = get_right_acqb(node);
        }
        prev_node
    }

    // Port of erts/emulator/beam/erl_db_catree.c (join_catree), OTP-29.1.1.
    fn join_catree(&self, common: &DbTableCommon, thiz: NodePtr, parent: NodePtr) {
        debug_assert!(is_base_node(thiz));
        if parent.is_null() || crate::erl_crash_dump::erts_is_crash_dumping() {
            base_node_stat_set(thiz, 0);
            wunlock_base_node(thiz);
            return;
        }
        debug_assert!(!is_base_node(parent));

        let (neighbor, new_neighbor, neighbor_parent);
        if get_left(parent) == thiz {
            neighbor = Self::leftmost_base_node(get_right_acqb(parent));
            if try_wlock_base_node(neighbor) {
                base_node_stat_set(thiz, 0);
                wunlock_base_node(thiz);
                return;
            } else if !base_is_valid(neighbor) {
                base_node_stat_set(thiz, 0);
                wunlock_base_node(thiz);
                wunlock_base_node(neighbor);
                return;
            } else {
                lock_route_node(parent);
                set_route_valid(parent, false);
                set_base_valid(neighbor, false);
                set_base_valid(thiz, false);
                let mut gparent = NodePtr::NULL;
                loop {
                    if !gparent.is_null() {
                        unlock_route_node(gparent);
                    }
                    gparent = self.parent_of(parent);
                    if !gparent.is_null() {
                        lock_route_node(gparent);
                    }
                    if gparent.is_null() || route_is_valid(gparent) {
                        break;
                    }
                }

                let right_child = get_right(parent);
                if gparent.is_null() {
                    self.root.set_relb(right_child);
                } else if get_left(gparent) == parent {
                    set_left_relb(gparent, right_child);
                } else {
                    set_right_relb(gparent, right_child);
                }
                unlock_route_node(parent);
                if !gparent.is_null() {
                    unlock_route_node(gparent);
                }

                let left_tree = base_root_mut(thiz).take();
                let right_tree = base_root_mut(neighbor).take();
                let new_root = join_trees(left_tree, right_tree);
                new_neighbor = create_base_node(common, new_root);

                neighbor_parent = if right_child == neighbor {
                    gparent
                } else {
                    Self::leftmost_route_node(right_child)
                };
            }
        } else {
            debug_assert_eq!(get_right(parent), thiz);
            neighbor = Self::rightmost_base_node(get_left_acqb(parent));
            if try_wlock_base_node(neighbor) {
                base_node_stat_set(thiz, 0);
                wunlock_base_node(thiz);
                return;
            } else if !base_is_valid(neighbor) {
                base_node_stat_set(thiz, 0);
                wunlock_base_node(thiz);
                wunlock_base_node(neighbor);
                return;
            } else {
                lock_route_node(parent);
                set_route_valid(parent, false);
                set_base_valid(neighbor, false);
                set_base_valid(thiz, false);
                let mut gparent = NodePtr::NULL;
                loop {
                    if !gparent.is_null() {
                        unlock_route_node(gparent);
                    }
                    gparent = self.parent_of(parent);
                    if !gparent.is_null() {
                        lock_route_node(gparent);
                    }
                    if gparent.is_null() || route_is_valid(gparent) {
                        break;
                    }
                }

                let left_child = get_left(parent);
                if gparent.is_null() {
                    self.root.set_relb(left_child);
                } else if get_right(gparent) == parent {
                    set_right_relb(gparent, left_child);
                } else {
                    set_left_relb(gparent, left_child);
                }
                unlock_route_node(parent);
                if !gparent.is_null() {
                    unlock_route_node(gparent);
                }

                let left_tree = base_root_mut(neighbor).take();
                let right_tree = base_root_mut(thiz).take();
                let new_root = join_trees(left_tree, right_tree);
                new_neighbor = create_base_node(common, new_root);

                neighbor_parent = if left_child == neighbor {
                    gparent
                } else {
                    Self::rightmost_route_node(left_child)
                };
            }
        }

        if neighbor_parent.is_null() {
            self.root.set_relb(new_neighbor);
        } else if get_left(neighbor_parent) == neighbor {
            set_left_relb(neighbor_parent, new_neighbor);
        } else {
            set_right_relb(neighbor_parent, new_neighbor);
        }
        wunlock_base_node(thiz);
        wunlock_base_node(neighbor);

        schedule_free_route_node(&common.counters, parent);
        schedule_free_base_node(&common.counters, thiz);
        schedule_free_base_node(&common.counters, neighbor);
    }

    // Port of erts/emulator/beam/erl_db_catree.c (split_catree), OTP-29.1.1.
    fn split_catree(&self, common: &DbTableCommon, base: NodePtr, parent: NodePtr) {
        if less_than_two_elements(base_root(base)) || crate::erl_crash_dump::erts_is_crash_dumping()
        {
            if common.status.get() & DB_CATREE_FORCE_SPLIT == 0 {
                base_node_stat_set(base, 0);
            }
            wunlock_base_node(base);
            return;
        }

        let (left_tree, right_tree, split_key) = split_tree(
            base_root_mut(base).take().expect("at least two objects"),
            common.keypos as usize,
        );
        let new_left = create_base_node(common, left_tree);
        let new_right = create_base_node(common, right_tree);
        let new_route = create_route_node(common, new_left, new_right, split_key);
        if parent.is_null() {
            self.root.set_relb(new_route);
        } else if get_left(parent) == base {
            set_left_relb(parent, new_route);
        } else {
            set_right_relb(parent, new_route);
        }
        set_base_valid(base, false);
        wunlock_base_node(base);
        schedule_free_base_node(&common.counters, base);
    }

    // Port of erts/emulator/beam/erl_db_catree.c (db_put_dbterm_catree), OTP-29.1.1.
    pub(in crate::db) fn insert(&self, common: &DbTableCommon, object: TreeDbTerm) {
        self.db_put_dbterm(common, object, false);
    }

    // Port of erts/emulator/beam/erl_db_catree.c (db_put_dbterm_catree), OTP-29.1.1.
    fn db_put_dbterm(&self, common: &DbTableCommon, object: TreeDbTerm, new_only: bool) -> bool {
        let key = object.key(common.keypos as usize);
        let mut fbn = FindBaseNode {
            parent: NodePtr::NULL,
            current_level: 0,
        };
        let node = self.find_wlock_valid_base_node(key, &mut fbn);
        let result = put_dbterm_tree(
            &common.counters,
            base_root_mut(node),
            object,
            key,
            common.keypos as usize,
            new_only,
        );
        let inserted = Self::account_insert(common, result);
        self.wunlock_adapt_base_node(common, node, fbn.parent, fbn.current_level);
        inserted
    }

    // Port of erts/emulator/beam/erl_db_catree.c (db_put_catree), OTP-29.1.1.
    pub(in crate::db) fn insert_term(
        &self,
        common: &DbTableCommon,
        term: Term,
        key: Term,
        compressed: bool,
        new_only: bool,
    ) -> bool {
        let mut fbn = FindBaseNode {
            parent: NodePtr::NULL,
            current_level: 0,
        };
        let node = self.find_wlock_valid_base_node(key, &mut fbn);
        let result = put_tree_term(
            &common.counters,
            base_root_mut(node),
            term,
            key,
            common.keypos as usize,
            compressed,
            new_only,
        );
        let inserted = result != InsertResult::Exists;
        self.wunlock_adapt_base_node(common, node, fbn.parent, fbn.current_level);
        inserted
    }

    // Port of erts/emulator/beam/erl_db_tree.c (db_put_tree_common item counter update), OTP-29.1.1.
    #[inline(always)]
    fn account_insert(common: &DbTableCommon, result: InsertResult) -> bool {
        match result {
            InsertResult::Inserted => {
                common.counters.add(NITEMS_COUNTER_ID, 1);
                true
            }
            InsertResult::Replaced => true,
            InsertResult::Exists => false,
        }
    }

    // Port of erts/emulator/beam/erl_db_catree.c (db_lookup_dbterm_catree), OTP-29.1.1.
    pub(super) fn db_lookup_dbterm<'a, H: HeapAlloc>(
        &'a self,
        common: &'a DbTableCommon,
        key: Term,
        default: Option<Term>,
        tb: &DbTable,
        heap: &mut H,
    ) -> Result<Option<CATreeDbHandle<'a>>, EtsError> {
        let mut fbn = FindBaseNode {
            parent: NodePtr::NULL,
            current_level: 0,
        };
        let node = self.find_wlock_valid_base_node(key, &mut fbn);
        let lock = (fbn, BaseNodeRoot::new(node));
        match TreeDbHandle::lookup_base(lock, key, default, tb, &common.counters, heap) {
            Ok(handle) => Ok(Some(handle)),
            Err(((fbn, root), error)) => {
                self.wunlock_adapt_base_node(common, root.node(), fbn.parent, fbn.current_level);
                error.map_or(Ok(None), Err)
            }
        }
    }

    // Port of erts/emulator/beam/erl_db_catree.c (db_finalize_dbterm_catree), OTP-29.1.1.
    pub(super) fn db_finalize_dbterm(
        &self,
        common: &DbTableCommon,
        handle: &mut CATreeDbHandle<'_>,
        update: &mut crate::db::DbUpdateTerm,
        ok: bool,
        tb: &DbTable,
    ) {
        let (fbn, root) = handle.finalize_common(update, ok, tb);
        self.wunlock_adapt_base_node(common, root.node(), fbn.parent, fbn.current_level);
    }

    // Port of erts/emulator/beam/erl_db_catree.c (db_get_binary_info_catree), OTP-29.1.1.
    pub(in crate::db) fn binary_info<H: HeapAlloc>(
        &self,
        common: &DbTableCommon,
        key: Term,
        dst: &mut H,
    ) -> Vec<Term> {
        let mut fbn = FindBaseNode {
            parent: NodePtr::NULL,
            current_level: 0,
        };
        let node = self.find_wlock_valid_base_node(key, &mut fbn);
        let result = Node::get(base_root(node), key, common.keypos as usize)
            .map(|object| object.refc_binaries(dst))
            .unwrap_or_default();
        wunlock_base_node(node);
        result
    }

    // Port of erts/emulator/beam/erl_db_catree.c (db_get_catree), OTP-29.1.1.
    pub(in crate::db) fn lookup_list(
        &self,
        common: &DbTableCommon,
        key: Term,
        dst: LockedHeap<'_>,
    ) -> Term {
        let node = self.find_rlock_valid_base_node(key);
        let result = Node::get(base_root(node), key, common.keypos as usize)
            .map_or(Term::NIL, |object| {
                object.look_up(common.keypos as usize, TREE_DBTERM_OFFSET, dst)
            });
        self.runlock_base_node(common, node);
        result
    }

    // Port of erts/emulator/beam/erl_db_catree.c (db_member_catree), OTP-29.1.1.
    pub(in crate::db) fn member(&self, common: &DbTableCommon, key: Term) -> bool {
        let node = self.find_rlock_valid_base_node(key);
        let found = Node::get(base_root(node), key, common.keypos as usize).is_some();
        self.runlock_base_node(common, node);
        found
    }

    // Port of erts/emulator/beam/erl_db_catree.c (db_get_element_catree), OTP-29.1.1.
    pub(in crate::db) fn lookup_element(
        &self,
        common: &DbTableCommon,
        key: Term,
        index: usize,
        dst: &mut arinsal_term::ProcessHeapHandle<'_>,
    ) -> Result<Term, EtsError> {
        let node = self.find_rlock_valid_base_node(key);
        let result = Node::get(base_root(node), key, common.keypos as usize)
            .ok_or(EtsError::BadArgCause(arinsal_term::atoms::BADKEY))
            .and_then(|object| object.copy_element_out(index, TREE_DBTERM_OFFSET, dst));
        self.runlock_base_node(common, node);
        result
    }

    // Port of erts/emulator/beam/erl_db_catree.c (catree_find_root), OTP-29.1.1.
    pub(in crate::db) fn with_matching<R>(
        &self,
        common: &DbTableCommon,
        key: Term,
        visit: impl FnOnce(Option<&StoredTerm>) -> R,
    ) -> R {
        let mut iter = CATreeRootIterator::init(self, common, true);
        iter.find_root(key);
        visit(Node::get(iter.locked_root(), key, common.keypos as usize))
    }

    // Port of erts/emulator/beam/erl_db_catree.c (db_erase_catree), OTP-29.1.1.
    pub(in crate::db) fn delete(&self, common: &DbTableCommon, key: Term) {
        self.erase(common, key, |_| true);
    }

    // Port of erts/emulator/beam/erl_db_catree.c (db_erase_object_catree), OTP-29.1.1.
    pub(in crate::db) fn delete_object(&self, common: &DbTableCommon, key: Term, object: Term) {
        self.erase(common, key, |found| {
            found.exact_eq_input(object, common.keypos as usize, TREE_DBTERM_OFFSET)
        });
    }

    // Port of erts/emulator/beam/erl_db_catree.c (db_take_catree), OTP-29.1.1.
    pub(in crate::db) fn take<H: arinsal_term::HeapWithOffHeap>(
        &self,
        common: &DbTableCommon,
        key: Term,
        ret: &mut H,
    ) -> Result<Term, EtsError> {
        let mut fbn = FindBaseNode {
            parent: NodePtr::NULL,
            current_level: 0,
        };
        let node = self.find_wlock_valid_base_node(key, &mut fbn);
        let this = tree_linkout(
            base_root_mut(node),
            key,
            common.keypos as usize,
            &mut |_| true,
        );
        let copied = this.as_ref().map_or(Term::NIL, |this| {
            this.copy_cons(common.keypos as usize, TREE_DBTERM_OFFSET, ret)
        });
        Self::account_delete(common, this);
        self.wunlock_adapt_base_node(common, node, fbn.parent, fbn.current_level);
        if copied.is_non_value() {
            return Err(EtsError::BadArg);
        }
        Ok(copied)
    }

    // Port of erts/emulator/beam/erl_db_catree.c (db_erase_catree / db_erase_object_catree), OTP-29.1.1.
    fn erase(
        &self,
        common: &DbTableCommon,
        key: Term,
        mut matches: impl FnMut(&StoredTerm) -> bool,
    ) {
        let mut fbn = FindBaseNode {
            parent: NodePtr::NULL,
            current_level: 0,
        };
        let node = self.find_wlock_valid_base_node(key, &mut fbn);
        let removed = tree_linkout(
            base_root_mut(node),
            key,
            common.keypos as usize,
            &mut matches,
        );
        Self::account_delete(common, removed);
        self.wunlock_adapt_base_node(common, node, fbn.parent, fbn.current_level);
    }

    // Port of erts/emulator/beam/erl_db_tree.c (db_erase_tree_common item counter update), OTP-29.1.1.
    #[inline(always)]
    fn account_delete(common: &DbTableCommon, removed: Option<TreeDbTerm>) {
        if let Some(removed) = removed {
            common.counters.add(NITEMS_COUNTER_ID, -1);
            db_free_term(&common.counters, removed);
        }
    }

    // Port of erts/emulator/beam/erl_db_catree.c (db_select_delete_catree and
    // db_select_replace_catree), OTP-29.1.1.
    pub(in crate::db) fn traverse_modify(
        &self,
        common: &DbTableCommon,
        operation: SelectModify,
        bounds: (Option<Term>, Option<Term>, Option<Term>),
        evaluate: impl FnMut(&StoredTerm) -> Result<Option<SelectModifyAction>, EtsError>,
    ) -> Result<TreeModifyEnd, EtsError> {
        if operation == SelectModify::Replace {
            // db_select_replace_tree_common takes get_any_stack(tb, NULL); CA-trees have no static stack.
            let mut stack = DbTreeStackGuard::dynamic(&common.counters);
            self.traverse_modify_using(&mut *stack, common, operation, bounds, evaluate)
        } else {
            let mut slots = DbTreeStack::inline_storage();
            let mut stack = DbTreeStack::with_inline(&mut slots);
            self.traverse_modify_using(&mut stack, common, operation, bounds, evaluate)
        }
    }

    // Port of erts/emulator/beam/erl_db_catree.c (db_select_delete_catree,
    // db_select_delete_continue_catree, db_select_replace_catree,
    // db_select_replace_continue_catree), OTP-29.1.1.
    fn traverse_modify_using<S: StackStorage>(
        &self,
        stack: &mut DbTreeStack<S>,
        common: &DbTableCommon,
        operation: SelectModify,
        (bound, after, partial): (Option<Term>, Option<Term>, Option<Term>),
        mut evaluate: impl FnMut(&StoredTerm) -> Result<Option<SelectModifyAction>, EtsError>,
    ) -> Result<TreeModifyEnd, EtsError> {
        let mut end = TreeModifyEnd::new(bound.is_some());
        let mut iter = CATreeRootIterator::init(self, common, false);
        if let Some(key) = bound {
            iter.find_root(key);
        } else if let Some(after_key) = after {
            iter.next_route_key = after_key;
            if !iter.find_prev_root(None) {
                return Ok(end);
            }
        } else if let Some(pb_key) = partial {
            iter.find_next_from_pb_key_root(pb_key);
        } else {
            iter.find_last_root();
        }
        let mut saved: Option<SavedKey> = None;
        let mut upper = partial;
        let result = loop {
            let resume = saved.as_ref().map(SavedKey::term).or(after);
            stack.reset();
            let done = crate::db::dbterm::raw_select::traverse_modify(
                (iter.locked_root_mut(), &mut *stack),
                &common.counters,
                (common.keypos as usize, operation),
                (bound, resume, upper),
                Some(&mut saved),
                &mut evaluate,
                &mut end,
            );
            match done {
                Ok(false) => {
                    if !iter.find_prev_root(None) {
                        break Ok(false);
                    }
                    upper = None;
                }
                result => break result,
            }
        };
        end.free_last_erased(&common.counters);
        result?;
        Ok(end)
    }

    // Port of erts/emulator/beam/erl_db_catree.c (db_catree_force_split), OTP-29.1.1.
    pub(in crate::db) fn force_split(&self, common: &DbTableCommon, on: bool) {
        let mut iter = CATreeRootIterator::init(self, common, true);
        let stat = if on { i32::MAX as isize } else { 0 };
        iter.find_first_root();
        loop {
            base_node_stat_set(iter.locked_bnode, stat);
            if !iter.find_next_root(None) {
                break;
            }
        }
        drop(iter);
        common.set_status_bit(DB_CATREE_FORCE_SPLIT, on);
    }

    #[cfg(test)]
    fn adjust_contention(&self, common: &DbTableCommon, key: Term, amount: isize) {
        let mut fbn = FindBaseNode {
            parent: NodePtr::NULL,
            current_level: 0,
        };
        let node = self.find_wlock_valid_base_node(key, &mut fbn);
        if amount > 0 {
            base_node_stat_add(node, amount);
        } else if amount < 0 {
            base_node_stat_sub(node, amount);
        }
        self.wunlock_adapt_base_node(common, node, fbn.parent, fbn.current_level);
    }

    // Port of erts/emulator/beam/erl_db_catree.c (db_first_catree_common and
    // db_last_catree_common), OTP-29.1.1.
    fn first_or_last_common<R>(
        &self,
        common: &DbTableCommon,
        last: bool,
        visit: impl FnOnce(&StoredTerm) -> R,
    ) -> Option<R> {
        let mut iter = CATreeRootIterator::init(self, common, true);
        if last {
            iter.find_last_root();
        } else {
            iter.find_first_root();
        }
        if iter.locked_root().is_none() {
            let found = if last {
                iter.find_prev_root(None)
            } else {
                iter.find_next_root(None)
            };
            if !found {
                return None;
            }
        }
        Node::edge(iter.locked_root(), last).map(visit)
    }

    // Port of erts/emulator/beam/erl_db_catree.c (db_next_catree_common and
    // db_prev_catree_common), OTP-29.1.1.
    fn next_or_prev_common(
        &self,
        common: &DbTableCommon,
        key: Term,
        reverse: bool,
        mut func: impl FnMut(&StoredTerm) -> Result<Term, EtsError>,
    ) -> Result<Term, EtsError> {
        const EOT: Term = Term::atom(arinsal_term::atoms::EOT);
        // The first call of db_next_tree_common.
        if key == EOT {
            return Err(EtsError::BadArg);
        }
        let mut slots = DbTreeStack::inline_storage();
        let mut stack = DbTreeStack::with_inline(&mut slots);
        let mut iter = CATreeRootIterator::init(self, common, true);
        iter.next_route_key = key;
        while iter.find_nextprev_root(!reverse, None) {
            stack.reset();
            let root = iter.locked_root();
            let found = if reverse {
                stack.find_prev(root, key, common.keypos as usize)
            } else {
                stack.find_next(root, key, common.keypos as usize)
            };
            if let Some(node) = found {
                // `*ret != am_EOT`: a key '$end_of_table' ends this base node, as in erts.
                let ret = func(&node.data)?;
                if ret != EOT {
                    return Ok(ret);
                }
            }
        }
        Ok(EOT)
    }

    // Port of erts/emulator/beam/erl_db_catree.c (db_slot_catree) and
    // erts/emulator/beam/erl_db_tree.c (slot_search), OTP-29.1.1.
    pub(in crate::db) fn nth<H: arinsal_term::HeapWithOffHeap>(
        &self,
        common: &DbTableCommon,
        index: usize,
        dst: &mut H,
    ) -> Result<Option<Term>, EtsError> {
        let mut iter = CATreeRootIterator::init(self, common, true);
        iter.find_first_root();
        // db_slot_tree_common: only a centralized item count can resolve a boundary slot.
        if !common.counters.is_decentralized() {
            let count = self.count(common);
            if index >= count {
                return if index == count {
                    Ok(None)
                } else {
                    Err(EtsError::BadArg)
                };
            }
        }
        // slot_search takes get_any_stack(tb, NULL) on reaching the first nonempty root.
        let mut stack: Option<DbTreeStackGuard<'_>> = None;
        let mut search_key: Option<Term> = None;
        let mut has_root = true;
        while has_root {
            let root = iter.locked_root();
            if root.is_none() && stack.is_none() {
                has_root = iter.find_next_root(None);
                continue;
            }
            let stack_ref =
                stack.get_or_insert_with(|| DbTreeStackGuard::dynamic(&common.counters));
            let visited = stack_ref.slot();
            let found = if let Some(last) = search_key {
                stack_ref
                    .find_next(root, last, common.keypos as usize)
                    .is_some()
            } else {
                stack_ref.push_left_spine(root)
            };
            if !found {
                stack_ref.set_slot(visited);
                has_root = iter.find_next_root(search_key.as_mut());
                continue;
            }
            stack_ref.set_slot(visited + 1);
            match stack_ref.walk_to(index + 1, root) {
                Ok(object) => {
                    return object
                        .copy_out(common.keypos as usize, TREE_DBTERM_OFFSET, dst)
                        .map(Some);
                }
                Err(Some(last)) => {
                    search_key = Some(last.key(common.keypos as usize));
                }
                Err(None) => {}
            }
            has_root = iter.find_next_root(search_key.as_mut());
        }
        // slot_search can report EOT only after visiting a nonempty root.
        if search_key.is_some() && stack.as_ref().is_some_and(|s| s.slot() == index) {
            Ok(None)
        } else {
            Err(EtsError::BadArg)
        }
    }

    // Port of erts/emulator/beam/erl_db_catree.c (db_select_catree, db_select_continue_catree,
    // db_select_count_catree, db_select_chunk_catree), OTP-29.1.1.
    pub(in crate::db) fn scan<F>(
        &self,
        common: &DbTableCommon,
        reverse: bool,
        (after, partial): (Option<Term>, Option<Term>),
        mut visit: F,
    ) -> Result<bool, EtsError>
    where
        F: FnMut(&StoredTerm) -> Result<bool, EtsError>,
    {
        // db_select*_tree_common: get_any_stack(tb, NULL), a CA tree having no static stack.
        let mut stack = DbTreeStackGuard::dynamic(&common.counters);
        let mut iter = CATreeRootIterator::init(self, common, true);
        if let Some(after_key) = after {
            iter.next_route_key = after_key;
            if !iter.find_nextprev_root(!reverse, None) {
                return Ok(false);
            }
        } else if let Some(pb_key) = partial {
            if reverse {
                iter.find_next_from_pb_key_root(pb_key);
            } else {
                iter.find_prev_from_pb_key_root(pb_key);
            }
        } else if reverse {
            iter.find_last_root();
        } else {
            iter.find_first_root();
        }
        let mut last_key = after;
        let mut partial = partial;
        loop {
            stack.reset();
            if Node::scan_with_stack_using(
                iter.locked_root(),
                &mut *stack,
                reverse,
                (&mut last_key, partial.take()),
                common.keypos as usize,
                &mut visit,
            )? {
                return Ok(true);
            }
            if !iter.find_nextprev_root(!reverse, last_key.as_mut()) {
                return Ok(false);
            }
        }
    }

    /// The number of nodes and the height. `ets:info(T, stats)` walks without locks beside splits
    /// and joins, and then counts nodes of more than one moment.
    ///
    /// The path of such a walk can be longer than any path in the tree, whose height is limited to
    /// `ERL_DB_CATREE_MAX_ROUTE_NODE_LAYER_HEIGHT`: a join takes a parent on it out of the tree, and
    /// the nodes below, one level higher now, split again. C writes behind its array in that case.
    // Port of erts/emulator/beam/erl_db_catree.c (db_calc_stats_catree), OTP-29.1.1.
    pub(in crate::db) fn calc_stats(&self) -> DbCATreeStats {
        let mut path = Vec::with_capacity(ERL_DB_CATREE_MAX_ROUTE_NODE_LAYER_HEIGHT);
        let mut stats = DbCATreeStats {
            route_nodes: 0,
            base_nodes: 0,
            max_depth: 0,
        };
        let mut node = self.root.get();
        if node.is_null() {
            return stats;
        }

        loop {
            while !is_base_node(node) {
                stats.route_nodes += 1;
                path.push(node);
                stats.max_depth = stats.max_depth.max(path.len());
                node = get_left(node);
            }
            stats.base_nodes += 1;

            // Up to the first parent whose left side was the last one. A child that was replaced
            // meanwhile is neither side of its parent and counts as the right one, as in C.
            while let Some(&parent) = path.last() {
                if node == get_left(parent) {
                    node = get_right(parent);
                    break;
                }
                node = parent;
                path.pop();
            }
            if path.is_empty() {
                break;
            }
        }
        stats
    }

    #[cfg(test)]
    fn validate(&self, common: &DbTableCommon) -> bool {
        let mut iter = CATreeRootIterator::init(self, common, true);
        iter.find_first_root();
        loop {
            if !Node::validate(iter.locked_root()) {
                return false;
            }
            if !iter.find_next_root(None) {
                break;
            }
        }
        true
    }

    // Port of erts/emulator/beam/erl_db_catree.c (db_free_table_continue_catree), OTP-29.1.1.
    pub(in crate::db) fn free_table_continue(&mut self, common: &DbTableCommon, reds: &mut isize) {
        if !self.deletion {
            self.deletion = true;
            self.nr_of_deleted_items = 0;
        }
        db_free_table_continue_catree_raw(
            &self.root,
            reds,
            &common.counters,
            &mut self.nr_of_deleted_items,
        );
    }

    // Port of erts/emulator/beam/erl_db_catree.c
    // (create_and_install_num_of_deleted_items_wb_bin), OTP-29.1.1.
    pub(in crate::db) fn delete_all_objects_holder(&mut self, heap: &mut impl HeapAlloc) -> Term {
        let binary = MagicBin::with_erts_payload_size_and_refn(
            NrOfItemsDeletedWb(AtomicUsize::new(0)),
            size_of::<NrOfItemsDeletedWb>(),
            arinsal_erts_process::unique::next_ref_words(),
        );
        self.nr_of_deleted_items_wb = Some(binary.clone());
        TermBuilder::new(heap).magic_ref(binary)
    }

    // Port of erts/emulator/beam/erl_db_catree.c
    // (db_delete_all_objects_get_nitems_from_holder_catree), OTP-29.1.1.
    pub(in crate::db) fn delete_all_objects_count(
        holder: Term,
        heap: &mut impl HeapAlloc,
    ) -> Option<Term> {
        let count =
            holder.with_magic_payload::<NrOfItemsDeletedWb, _>(|data| data.0.load(Relaxed))?;
        Some(TermBuilder::new(heap).int_from_i128(count as i128))
    }

    // Port of erts/emulator/beam/erl_db_catree.c (db_delete_all_objects_catree), OTP-29.1.1.
    pub(in crate::db) fn delete_all_objects_continue(
        &mut self,
        common: &DbTableCommon,
        reds: &mut isize,
    ) {
        self.free_table_continue(common, reds);
        if *reds >= 0 {
            if let Some(binary) = self.nr_of_deleted_items_wb.take() {
                binary
                    .downcast_ref::<NrOfItemsDeletedWb>()
                    .expect("the CA-tree holds its deleted-items writeback")
                    .0
                    .store(self.nr_of_deleted_items, Relaxed);
            }
            let root = create_base_node(common, None);
            self.root.set_relb(root);
            self.deletion = false;
            self.nr_of_deleted_items = 0;
        }
    }
}

// The `db_catree` entries of `tb->common.meth`; the CA tree locks its route and base nodes
// itself, so a shared table lock is enough for every record operation.

// Port of erts/emulator/beam/erl_db_catree.c (db_first_catree), OTP-29.1.1.
pub(super) fn db_first_catree(
    tb: &TableReadGuard<'_>,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Option<Term>, EtsError> {
    let keypos = tb.keypos();
    Ok(tb.catree().first_or_last_common(tb.common(), false, |obj| {
        arinsal_term::copy_term(obj.key(keypos), ret)
    }))
}

// Port of erts/emulator/beam/erl_db_catree.c (db_last_catree), OTP-29.1.1.
pub(super) fn db_last_catree(
    tb: &TableReadGuard<'_>,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Option<Term>, EtsError> {
    let keypos = tb.keypos();
    Ok(tb.catree().first_or_last_common(tb.common(), true, |obj| {
        arinsal_term::copy_term(obj.key(keypos), ret)
    }))
}

// Port of erts/emulator/beam/erl_db_catree.c (db_next_catree), OTP-29.1.1.
pub(super) fn db_next_catree(
    tb: &TableReadGuard<'_>,
    key: Term,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Option<Term>, EtsError> {
    let keypos = tb.keypos();
    tb.catree()
        .next_or_prev_common(tb.common(), key, false, |obj| {
            Ok(arinsal_term::copy_term(obj.key(keypos), ret))
        })
        .map(Some)
}

// Port of erts/emulator/beam/erl_db_catree.c (db_prev_catree), OTP-29.1.1.
pub(super) fn db_prev_catree(
    tb: &TableReadGuard<'_>,
    key: Term,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Option<Term>, EtsError> {
    let keypos = tb.keypos();
    tb.catree()
        .next_or_prev_common(tb.common(), key, true, |obj| {
            Ok(arinsal_term::copy_term(obj.key(keypos), ret))
        })
        .map(Some)
}

// Port of erts/emulator/beam/erl_db_catree.c (db_put_catree), OTP-29.1.1.
pub(super) fn db_put_catree(
    tb: &mut TableGuard<'_>,
    obj: Term,
    key_clash_fail: bool,
    _consumed_reds_p: &mut isize,
) -> Result<bool, EtsError> {
    let key = crate::db::dbterm::getkey(obj, tb.keypos());
    Ok(tb.catree().insert_term(
        tb.common(),
        obj,
        key,
        tb.db_table().is_compressed(),
        key_clash_fail,
    ))
}

/// `db_print` of `db_catree`: `db_print_tree_common` for the root of every base node.
// Port of erts/emulator/beam/erl_db_catree.c (db_print_catree), OTP-29.1.1.
pub(super) fn db_print_catree(to: &mut dyn std::io::Write, show: bool, tb: &TableReadGuard<'_>) {
    let mut iter = CATreeRootIterator::init(tb.catree(), tb.common(), true);
    iter.find_first_root();
    loop {
        crate::db::tree::db_print_tree_common(to, show, tb);
        if !iter.find_next_root(None) {
            break;
        }
    }
}

/// `db_lookup_dbterm` of `db_catree`: the update slot under the write-locked valid base node.
// Port of erts/emulator/beam/erl_db_catree.c (db_lookup_dbterm_catree), OTP-29.1.1.
pub(super) fn db_lookup_dbterm_catree<'h, 'o>(
    tb: &'h mut TableGuard<'_>,
    key: Term,
    obj: Option<Term>,
    heap: &mut crate::ProcessHeap,
    handle: &'o mut std::mem::MaybeUninit<DbUpdateHandle<'h>>,
) -> Result<Option<&'o mut DbUpdateHandle<'h>>, EtsError> {
    let tb: &'h TableGuard<'_> = tb;
    let common = tb.common();
    let table = tb.db_table();
    let tree = tb.catree();
    Ok(tree
        .db_lookup_dbterm(common, key, obj, table, heap)?
        .map(|mut found| {
            handle.write(DbUpdateHandle {
                tb: table,
                update: crate::db::DbUpdateTerm::new(found.dbterm()),
                u: DbUpdateU::CATree(found, tree),
            })
        }))
}

/// `db_finalize_dbterm` of `db_catree`.
// Port of erts/emulator/beam/erl_db_catree.c (db_finalize_dbterm_catree), OTP-29.1.1.
pub(super) fn db_finalize_dbterm_catree(ok: bool, handle: &mut DbUpdateHandle<'_>) {
    let DbUpdateHandle { tb, update, u } = handle;
    let DbUpdateU::CATree(held, tree) = u else {
        unreachable!("db_catree method on a CA tree table handle")
    };
    tree.db_finalize_dbterm(tb.common(), held, update, ok, tb)
}

// Port of erts/emulator/beam/erl_db_catree.c (db_get_catree), OTP-29.1.1.
pub(super) fn db_get_catree(tb: &TableReadGuard<'_>, key: Term, ret: LockedHeap<'_>) -> Term {
    tb.catree().lookup_list(tb.common(), key, ret)
}

// Port of erts/emulator/beam/erl_db_catree.c (db_get_element_catree), OTP-29.1.1.
pub(super) fn db_get_element_catree(
    tb: &TableReadGuard<'_>,
    key: Term,
    ndex: usize,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    debug_assert!(ndex >= 1);
    tb.catree().lookup_element(tb.common(), key, ndex - 1, ret)
}

// Port of erts/emulator/beam/erl_db_catree.c (db_member_catree), OTP-29.1.1.
pub(super) fn db_member_catree(tb: &TableReadGuard<'_>, key: Term) -> bool {
    tb.catree().member(tb.common(), key)
}

// Port of erts/emulator/beam/erl_db_catree.c (db_erase_catree), OTP-29.1.1.
pub(super) fn db_erase_catree(tb: &mut TableGuard<'_>, key: Term) {
    tb.catree().delete(tb.common(), key);
}

// Port of erts/emulator/beam/erl_db_catree.c (db_erase_object_catree), OTP-29.1.1.
pub(super) fn db_erase_object_catree(
    tb: &mut TableGuard<'_>,
    object: Term,
) -> Result<(), EtsError> {
    let key = key_of(object, tb.keypos())?;
    tb.catree().delete_object(tb.common(), key, object);
    Ok(())
}

// Port of erts/emulator/beam/erl_db_catree.c (db_slot_catree), OTP-29.1.1.
pub(super) fn db_slot_catree(
    tb: &TableReadGuard<'_>,
    slot: usize,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Option<Term>, EtsError> {
    let Some(object) = tb.catree().nth(tb.common(), slot, ret)? else {
        return Ok(None);
    };
    Ok(Some(TermBuilder::new(ret).list_from_iter([object])))
}

// Port of erts/emulator/beam/erl_db_catree.c (db_take_catree), OTP-29.1.1.
pub(super) fn db_take_catree(
    tb: &mut TableGuard<'_>,
    key: Term,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    tb.catree().take(tb.common(), key, ret)
}

// Port of erts/emulator/beam/erl_db_catree.c
// (db_delete_all_objects_get_nitems_from_holder_catree), OTP-29.1.1.
pub(super) fn db_delete_all_objects_get_nitems_from_holder_catree(
    nitems_holder: Term,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    CATree::delete_all_objects_count(nitems_holder, ret).ok_or(EtsError::BadArg)
}

// Port of erts/emulator/beam/erl_db_catree.c (db_get_binary_info_catree), OTP-29.1.1.
pub(super) fn db_get_binary_info_catree(
    tb: &TableReadGuard<'_>,
    key: Term,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    let binaries = tb.catree().binary_info(tb.common(), key, ret);
    Ok(TermBuilder::new(ret).list_from_iter(binaries))
}

// Port of erts/emulator/beam/erl_db_catree.c (db_first_lookup_catree), OTP-29.1.1.
pub(super) fn db_first_lookup_catree(
    tb: &TableReadGuard<'_>,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    let keypos = tb.keypos();
    match tb.catree().first_or_last_common(tb.common(), false, |obj| {
        db_copy_key_and_object_tree(keypos, obj, ret)
    }) {
        Some(res) => res,
        None => Ok(Term::atom(arinsal_term::atoms::EOT)),
    }
}

// Port of erts/emulator/beam/erl_db_catree.c (db_last_lookup_catree), OTP-29.1.1.
pub(super) fn db_last_lookup_catree(
    tb: &TableReadGuard<'_>,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    let keypos = tb.keypos();
    match tb.catree().first_or_last_common(tb.common(), true, |obj| {
        db_copy_key_and_object_tree(keypos, obj, ret)
    }) {
        Some(res) => res,
        None => Ok(Term::atom(arinsal_term::atoms::EOT)),
    }
}

// Port of erts/emulator/beam/erl_db_catree.c (db_next_lookup_catree), OTP-29.1.1.
pub(super) fn db_next_lookup_catree(
    tb: &TableReadGuard<'_>,
    key: Term,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    let keypos = tb.keypos();
    tb.catree()
        .next_or_prev_common(tb.common(), key, false, |obj| {
            db_copy_key_and_object_tree(keypos, obj, ret)
        })
}

// Port of erts/emulator/beam/erl_db_catree.c (db_prev_lookup_catree), OTP-29.1.1.
pub(super) fn db_prev_lookup_catree(
    tb: &TableReadGuard<'_>,
    key: Term,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    let keypos = tb.keypos();
    tb.catree()
        .next_or_prev_common(tb.common(), key, true, |obj| {
            db_copy_key_and_object_tree(keypos, obj, ret)
        })
}

// Port of erts/emulator/beam/erl_db_catree.c (db_put_dbterm_catree), OTP-29.1.1.
pub(super) fn db_put_dbterm_catree(
    tb: &mut crate::db::TableWriteGuard<'_>,
    obj: crate::db::PreparedObject,
) -> usize {
    tb.catree().insert(tb.common(), obj.stored.tree_object());
    0
}

// Port of erts/emulator/beam/erl_db_catree.c (db_foreach_offheap_catree), OTP-29.1.1.
pub(super) fn db_foreach_offheap_catree(tb: &TableReadGuard<'_>, func: &mut dyn FnMut(usize)) {
    let catree = tb.catree();
    let root = catree.root.get();
    if root.is_null() {
        debug_assert_ne!(tb.common().status.get() & crate::db::DB_DELETE, 0);
        return;
    }
    let mut iter = CATreeRootIterator::init(catree, tb.common(), true);
    iter.find_first_root();
    loop {
        db_foreach_offheap_tree_common(iter.locked_root(), func);
        if !iter.find_next_root(None) {
            break;
        }
    }
    drop(iter);
    raw::do_for_route_nodes(root, func);
}

// Port of erts/emulator/beam/erl_db_catree.c (db_free_table_catree), OTP-29.1.1.
pub(super) fn db_free_table_catree(tb: &mut crate::db::TableWriteGuard<'_>) {
    loop {
        let mut reds = isize::MAX;
        db_free_table_continue_catree(tb, &mut reds);
        if reds >= 0 {
            break;
        }
    }
}

// Port of erts/emulator/beam/erl_db_catree.c (db_free_table_continue_catree), OTP-29.1.1.
pub(super) fn db_free_table_continue_catree(
    tb: &mut crate::db::TableWriteGuard<'_>,
    reds: &mut isize,
) {
    let common = tb.common();
    let catree = tb.catree_mut();
    catree.free_table_continue(common, reds);
    if *reds >= 0 {
        // An exiting owner can leave an interrupted delete_all_objects behind.
        drop(catree.nr_of_deleted_items_wb.take());
    }
}

// Port of erts/emulator/beam/erl_db_catree.c (db_delete_all_objects_catree), OTP-29.1.1.
pub(super) fn db_delete_all_objects_catree(
    tb: &mut crate::db::TableWriteGuard<'_>,
    reds: &mut isize,
    nitems_holder_wb: Option<(&mut ProcessHeapHandle<'_>, &mut Term)>,
) {
    let common = tb.common();
    if let Some((p, holder)) = nitems_holder_wb {
        *holder = tb.catree_mut().delete_all_objects_holder(p);
    }
    tb.catree_mut().delete_all_objects_continue(common, reds);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Protection, TableOptions, TableType, WriteConcurrency};
    use similar_asserts::assert_eq;
    use std::mem::ManuallyDrop;

    /// The `tb->common` of a public `{write_concurrency, true}` ordered set whose CA tree the
    /// test builds beside it; the table itself is never published.
    fn catree_common() -> ManuallyDrop<DbTableCommon> {
        let options = TableOptions {
            name: arinsal_term::atoms::TRUE,
            named_table: false,
            table_type: TableType::OrderedSet,
            keypos: 1,
            protection: Protection::Public,
            owner: Term::NIL,
            read_concurrency: false,
            write_concurrency: WriteConcurrency::Enabled,
            decentralized_counters: false,
            compressed: false,
        };
        let btid = arinsal_term::MagicBin::create_magic_indirection(
            crate::db::TableReference {
                table: crate::db::raw::TablePointer::new(),
            },
            None,
        );
        let (common, _) = DbTable::ets_new_common(options, btid);
        assert!(common.r#type & crate::db::DB_CA_ORDERED_SET != 0);
        ManuallyDrop::new(common)
    }

    #[test]
    fn split_empty_base_uses_tree_shape_not_item_count() {
        crate::nif_test_support::run_on_normal_scheduler(|| {
            let common = catree_common();
            let mut tree = CATree::new(&common);
            let key = Term::small(0).unwrap();
            tree.adjust_contention(&common, key, 30_000);
            assert_eq!(tree.calc_stats().base_nodes, 1);
            assert!(tree.validate(&common));
            let mut reds = isize::MAX;
            tree.free_table_continue(&common, &mut reds);
            assert!(reds >= 0);
        });
    }

    #[test]
    fn contention_splits_and_quiet_writes_join_base_trees() {
        // erts runs ETS operations on a normal scheduler only: a join or free schedules a
        // later cleanup op on that scheduler (erl_db_catree.c, erts_schedule_db_free).
        crate::nif_test_support::run_on_normal_scheduler(|| {
            let common = catree_common();
            let mut tree = CATree::new(&common);
            let mut heap = arinsal_term::VecHeap::new();
            for value in 0..3000 {
                let key = Term::small(value).unwrap();
                let row = arinsal_term::TermBuilder::new(&mut heap).tuple2(key, key);
                assert!(tree.insert_term(&common, row, key, false, false));
            }
            assert_eq!(tree.calc_stats().base_nodes, 1);
            let key = Term::small(0).unwrap();
            tree.adjust_contention(&common, key, 30_000);
            assert_eq!(tree.calc_stats().base_nodes, 2);
            assert!(tree.validate(&common));
            tree.adjust_contention(&common, key, -1500);
            assert_eq!(tree.calc_stats().base_nodes, 1);
            assert!(tree.validate(&common));
            assert_eq!(tree.count(&common), 3000);
            let mut reds = isize::MAX;
            tree.free_table_continue(&common, &mut reds);
            assert!(reds >= 0);
        });
    }

    #[test]
    fn boxed_route_keys_force_split_scan_slot_and_incremental_free() {
        // erts runs ETS operations on a normal scheduler only: a join or free schedules a
        // later cleanup op on that scheduler (erl_db_catree.c, erts_schedule_db_free).
        crate::nif_test_support::run_on_normal_scheduler(|| {
            let common = catree_common();
            let mut tree = CATree::new(&common);
            tree.force_split(&common, true);
            let mut heap = arinsal_term::VecHeap::new();
            for i in 0..200 {
                let k1 = Term::small(i / 10).unwrap();
                let k2 = Term::small(i % 10).unwrap();
                let key = arinsal_term::TermBuilder::new(&mut heap).tuple2(k1, k2);
                let row =
                    arinsal_term::TermBuilder::new(&mut heap).tuple2(key, Term::small(i).unwrap());
                assert!(tree.insert_term(&common, row, key, false, false));
            }
            let stats = tree.calc_stats();
            assert!(stats.base_nodes > 4, "expected multiple bases: {stats:?}");
            assert_eq!(stats.route_nodes + 1, stats.base_nodes);
            assert!(stats.max_depth >= 2);
            assert!(tree.validate(&common));

            // Forward and reverse scan across multiple split bases with boxed keys exercises
            // `save_iter_search_key` (DB_TMP allocation + reuse + destroy).
            let mut forward_count = 0usize;
            tree.scan(&common, false, (None, None), |_| {
                forward_count += 1;
                Ok(false)
            })
            .unwrap();
            assert_eq!(forward_count, 200);

            let mut reverse_count = 0usize;
            tree.scan(&common, true, (None, None), |_| {
                reverse_count += 1;
                Ok(false)
            })
            .unwrap();
            assert_eq!(reverse_count, 200);

            // `nth` (db_slot_catree) across split bases with boxed keys.
            let mut out_heap = arinsal_term::VecHeap::new();
            assert!(tree.nth(&common, 0, &mut out_heap).unwrap().is_some());
            assert!(tree.nth(&common, 199, &mut out_heap).unwrap().is_some());
            assert!(tree.nth(&common, 200, &mut out_heap).unwrap().is_none());

            // Yielding incremental table deletion with small reduction budget.
            let mut steps = 0usize;
            loop {
                let mut reds = 3isize;
                tree.free_table_continue(&common, &mut reds);
                steps += 1;
                if reds >= 0 {
                    break;
                }
            }
            assert!(steps > 10);
            assert_eq!(tree.nr_of_deleted_items, 200);
            assert_eq!(tree.count(&common), 0);
            assert_eq!(tree.calc_stats().base_nodes, 0);
        });
    }
}
