//! Port of erts/emulator/beam/erl_db_catree.c, OTP-29.1.1.

use super::{
    DB_CATREE_DEBUG_RANDOM_SPLIT_JOIN, DB_CATREE_FORCE_SPLIT, DB_FREQ_READ, DbTable, DbTableCommon,
    EtsError, HeapAlloc, StoredTerm, Term, TreeDbTerm, cmp,
};
use crate::db::dbterm::db_free_term;
use crate::db::dbterm::{
    DbTreeStack, DbTreeStackGuard, Link as AvlLink, StackStorage, TreeDbHandle, join_trees,
    put_dbterm_tree, split_tree, tree_linkout,
};
use crate::db::match_spec::cmp_partly_bound;
use crate::db::tree::{InsertResult, Node, put_tree_term};
use crate::db::{NITEMS_COUNTER_ID, SavedKey, SelectModify, TreeModifyEnd};
use arinsal_alloc::ethread::{ErtsMtx, ErtsRwMtx, EthrRwMutexOptions, EthrRwMutexType};
use arinsal_erts_process::sched_random::erts_sched_local_random;
use arinsal_term::{MagicBin, TermBuilder};
use arinsal_thr_progress::ErtsThrPrgrLaterOp;
use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering::Relaxed};

mod raw;
use crate::db::TREE_DBTERM_OFFSET;
use raw::{BaseReadGuard, BaseWriteGuard, Link, NodeRef};

const LOCK_FAILURE_CONTRIBUTION: i64 = 250;
const LOCK_SUCCESS_CONTRIBUTION: i64 = -1;
const LOCK_GRAVITY_CONTRIBUTION: i64 = -500;
const LOCK_GRAVITY_PATTERN: u32 = 0xFF80_0000;
const HIGH_CONTENTION_LIMIT: i64 = 1000;
const LOW_CONTENTION_LIMIT: i64 = -1000;
const MAX_ROUTE_NODE_LAYER_HEIGHT: usize = 16;
const LOW_NO_CONTRIBUTION_LIMIT: i64 = -20_000;
const HIGH_NO_CONTRIBUTION_LIMIT: i64 = 20_000;

#[repr(C)]
struct BaseNode {
    is_base_node: bool,
    lock: ErtsRwMtx,
    lock_statistics: AtomicI64,
    is_valid: AtomicBool,
    root: UnsafeCell<AvlLink>,
    free_item: ErtsThrPrgrLaterOp,
}

impl BaseNode {
    // Port of erl_db_catree.c (create_base_node), OTP-29.1.1.
    fn new(root: AvlLink, frequent_read: bool, force_split: bool) -> Self {
        let mut options = EthrRwMutexOptions::default();
        if frequent_read {
            options.kind = EthrRwMutexType::FrequentRead;
        }
        options.main_spincount = crate::db::ets_rwmtx_spin_count();
        Self {
            is_base_node: true,
            lock: ErtsRwMtx::with_options(options),
            lock_statistics: AtomicI64::new(if force_split { i64::from(i32::MAX) } else { 0 }),
            is_valid: AtomicBool::new(true),
            root: UnsafeCell::new(root),
            free_item: ErtsThrPrgrLaterOp::new(),
        }
    }

    // Port of erl_db_catree.c (wlock_base_node), OTP-29.1.1.
    fn write(&self) -> BaseWriteGuard<'_> {
        if let Some(root) = self.try_write_root() {
            self.adjust_stat(LOCK_SUCCESS_CONTRIBUTION);
            root
        } else {
            let root = self.write_root();
            self.adjust_stat(LOCK_FAILURE_CONTRIBUTION);
            root
        }
    }

    // Port of erl_db_catree.c (rlock_base_node), OTP-29.1.1.
    fn read(&self) -> BaseReadGuard<'_> {
        if let Some(root) = self.try_read_root() {
            root
        } else {
            self.adjust_stat(LOCK_FAILURE_CONTRIBUTION);
            self.read_root()
        }
    }

    fn adjust_stat(&self, amount: i64) {
        let _ = self
            .lock_statistics
            .fetch_update(Relaxed, Relaxed, |value| {
                let can_add = if amount > 0 {
                    value < HIGH_NO_CONTRIBUTION_LIMIT
                } else {
                    value > LOW_NO_CONTRIBUTION_LIMIT
                };
                can_add.then(|| value.saturating_add(amount))
            });
    }
}

#[repr(C)]
struct RouteNode {
    is_base_node: bool,
    free_item: ErtsThrPrgrLaterOp,
    lock: ErtsMtx,
    is_valid: AtomicBool,
    left: Link,
    right: Link,
    key: RouteKey,
}

impl RouteNode {
    fn child(&self, right: bool) -> &Link {
        if right { &self.right } else { &self.left }
    }
}

#[repr(C)]
struct RouteKey {
    term: Term,
    first_oh: usize,
    size: usize,
}

/// One mutation requested by the ordered match traversal.
pub(in crate::db) enum SelectModifyAction {
    Keep,
    Delete,
    Replace(TreeDbTerm),
}

/// Ordered ETS storage whose AVL bases split and join as lock contention changes.
pub(in crate::db) struct CATree {
    root: Link,
    deletion: bool,
    nr_of_deleted_items: usize,
    nr_of_deleted_items_wb: Option<MagicBin>,
}

// Port of erts/emulator/beam/erl_db_catree.c (DbCATreeNrOfItemsDeletedWb), OTP-29.1.1.
struct NrOfItemsDeletedWb(AtomicUsize);

arinsal_term::magic_payload!(NrOfItemsDeletedWb => db_catree_nr_of_items_deleted_wb_dtor,);

pub(super) struct FindBaseNode<'a> {
    base: &'a BaseNode,
    parent: Option<&'a RouteNode>,
    level: usize,
}

/// Base-node write lock and the CA-tree fields of `DbUpdateHandle`.
// Port of erts/emulator/beam/erl_db_util.h (DbUpdateHandle.u.catree), OTP-29.1.1.
pub(super) type CATreeDbLock<'a> = (FindBaseNode<'a>, BaseWriteGuard<'a>);

/// A held AVL slot and the base-node fields needed to adapt and unlock it.
pub(super) type CATreeDbHandle<'a> = TreeDbHandle<'a, CATreeDbLock<'a>>;

/// The base lock owned by the root iterator's read or write mode.
enum BaseRoot<'a> {
    Read(BaseReadGuard<'a>),
    Write(BaseWriteGuard<'a>),
}

/// The root iterator keeps the route boundary and locks one base at a time.
// Port of erts/emulator/beam/erl_db_catree.h (CATreeRootIterator), OTP-29.1.1.
struct RootIterator<'a> {
    tree: &'a CATree,
    /// `tb->common.counters` of the iterated table.
    common: &'a DbTableCommon,
    read_only: bool,
    locked: Option<(FindBaseNode<'a>, BaseRoot<'a>)>,
    next_route_key: Option<Term>,
    search_key: Option<SavedKey>,
}

impl<'a> RootIterator<'a> {
    // Port of erl_db_catree.c (init_root_iterator), OTP-29.1.1.
    fn new(tree: &'a CATree, common: &'a DbTableCommon, read_only: bool) -> Self {
        Self {
            tree,
            common,
            read_only,
            locked: None,
            next_route_key: None,
            search_key: None,
        }
    }

    // Port of erl_db_catree.c (lock_iter_base_node), OTP-29.1.1.
    fn lock_base(&mut self, found: FindBaseNode<'a>, boundary: Option<&RouteNode>) -> bool {
        let base = found.base;
        let root = if self.read_only {
            BaseRoot::Read(base.read())
        } else {
            BaseRoot::Write(base.write())
        };
        self.locked = Some((found, root));
        if base.is_valid.load(Relaxed) {
            self.next_route_key = boundary.map(|route| route.key.term);
            true
        } else {
            self.unlock_base();
            false
        }
    }

    // Port of erl_db_catree.c (unlock_iter_base_node), OTP-29.1.1.
    fn unlock_base(&mut self) {
        if let Some((found, root)) = self.locked.take() {
            match root {
                BaseRoot::Read(root) => {
                    drop(root);
                    self.tree.random_join(self.common, found.base);
                }
                BaseRoot::Write(root) if found.base.is_valid.load(Relaxed) => {
                    self.tree.adapt(self.common, found, root);
                }
                BaseRoot::Write(_) => {}
            }
        }
    }

    // Port of erl_db_catree.c (catree_find_root), OTP-29.1.1.
    fn find_root(&mut self, key: Term) {
        loop {
            let found = self.tree.find_base_node(key);
            if self.lock_base(found, None) {
                return;
            }
        }
    }

    // Port of erl_db_catree.c (catree_find_firstlast_root, catree_find_nextprev_root,
    // catree_find_next_from_pb_key_root and catree_find_prev_from_pb_key_root), OTP-29.1.1.
    fn seek(&mut self, route_key: Option<Term>, partial: Option<Term>, reverse: bool) {
        loop {
            let (found, boundary) = self.tree.find_iter_base(route_key, partial, reverse);
            if self.lock_base(found, boundary) {
                return;
            }
        }
    }

    // Port of erl_db_catree.c (catree_find_nextprev_root), OTP-29.1.1.
    fn advance(&mut self, reverse: bool) -> bool {
        loop {
            let boundary = self.next_route_key;
            self.unlock_base();
            let Some(boundary) = boundary else {
                return false;
            };
            self.seek(Some(boundary), None, reverse);
            if self.root().is_some() {
                return true;
            }
        }
    }

    fn root(&self) -> &AvlLink {
        match &self.locked.as_ref().expect("root iterator holds a base").1 {
            BaseRoot::Read(root) => root,
            BaseRoot::Write(root) => root,
        }
    }

    fn find_map<R>(
        &mut self,
        reverse: bool,
        mut visit: impl FnMut(&BaseNode, &AvlLink) -> Option<R>,
    ) -> Option<R> {
        loop {
            let base = self
                .locked
                .as_ref()
                .expect("root iterator holds a base")
                .0
                .base;
            let result = visit(base, self.root());
            if result.is_some() || !self.advance(reverse) {
                return result;
            }
        }
    }

    fn write_root(&mut self) -> (&mut AvlLink, &mut Option<SavedKey>) {
        match &mut self.locked.as_mut().expect("root iterator holds a base").1 {
            BaseRoot::Write(root) => (root, &mut self.search_key),
            BaseRoot::Read(_) => unreachable!("the stored base lock is in write mode"),
        }
    }
}

impl Drop for RootIterator<'_> {
    // Port of erl_db_catree.c (destroy_root_iterator), OTP-29.1.1.
    fn drop(&mut self) {
        self.unlock_base();
    }
}

impl CATree {
    // Port of erl_db_catree.c (db_create_catree), OTP-29.1.1.
    pub(in crate::db) fn new(common: &DbTableCommon) -> Self {
        Self {
            root: Self::create_base_node(common, None),
            deletion: false,
            nr_of_deleted_items: 0,
            nr_of_deleted_items_wb: None,
        }
    }

    pub(in crate::db) fn count(&self, common: &DbTableCommon) -> usize {
        common.counters.read_approx(NITEMS_COUNTER_ID).max(0) as usize
    }

    // Port of erl_db_catree.c (find_base_node), OTP-29.1.1.
    fn find_base_node<'a>(&'a self, key: Term) -> FindBaseNode<'a> {
        let mut node = self.root.load();
        let mut parent = None;
        let mut level = 0;
        loop {
            match node {
                NodeRef::Base(base) => {
                    return FindBaseNode {
                        base,
                        parent,
                        level,
                    };
                }
                NodeRef::Route(route) => {
                    parent = Some(route);
                    level += 1;
                    node = route.child(cmp(key, route.key.term) >= 0).load();
                }
            }
        }
    }

    // Port of erl_db_catree.c (find_wlock_valid_base_node), OTP-29.1.1.
    fn find_wlock_valid_base_node<'a>(
        &'a self,
        key: Term,
    ) -> (FindBaseNode<'a>, BaseWriteGuard<'a>) {
        loop {
            let found = self.find_base_node(key);
            let root = found.base.write();
            if found.base.is_valid.load(Relaxed) {
                return (found, root);
            }
        }
    }

    // Port of erl_db_catree.c (find_rlock_valid_base_node / runlock_base_node), OTP-29.1.1.
    #[inline]
    fn with_read<R>(
        &self,
        common: &DbTableCommon,
        key: Term,
        visit: impl FnOnce(&AvlLink) -> R,
    ) -> R {
        loop {
            let base = self.find_base_node(key).base;
            let root = base.read();
            if base.is_valid.load(Relaxed) {
                let result = visit(&root);
                drop(root);
                self.random_join(common, base);
                return result;
            }
        }
    }

    // Port of erl_db_catree.c (db_put_catree), OTP-29.1.1.
    pub(in crate::db) fn insert(&self, common: &DbTableCommon, object: TreeDbTerm) {
        self.insert_owned(common, object, false);
    }

    fn insert_owned(&self, common: &DbTableCommon, object: TreeDbTerm, new_only: bool) -> bool {
        let key = object.key(common.keypos as usize);
        let (found, mut root) = self.find_wlock_valid_base_node(key);
        let result = put_dbterm_tree(
            &common.counters,
            &mut root,
            object,
            key,
            common.keypos as usize,
            new_only,
        );
        let inserted = self.account_insert(common, result);
        self.adapt(common, found, root);
        inserted
    }

    // Port of erl_db_catree.c (db_put_catree with db_put_tree_common), OTP-29.1.1.
    pub(in crate::db) fn insert_term(
        &self,
        common: &DbTableCommon,
        term: Term,
        key: Term,
        compressed: bool,
        new_only: bool,
    ) -> Result<bool, EtsError> {
        let (found, mut root) = self.find_wlock_valid_base_node(key);
        let result = put_tree_term(
            &common.counters,
            &mut root,
            term,
            key,
            common.keypos as usize,
            compressed,
            new_only,
        )
        .map(|result| self.account_insert(common, result));
        self.adapt(common, found, root);
        result
    }

    fn account_insert(&self, common: &DbTableCommon, result: InsertResult) -> bool {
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
        let lock = self.find_wlock_valid_base_node(key);
        match TreeDbHandle::lookup_base(lock, key, default, tb, &common.counters, heap) {
            Ok(handle) => Ok(Some(handle)),
            Err(((found, root), error)) => {
                self.adapt(common, found, root);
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
    ) -> Result<(), EtsError> {
        let ((found, root), result) = handle.finalize_common(update, ok, tb);
        self.adapt(common, found, root);
        result
    }

    // Port of erl_db_catree.c (db_get_binary_info_catree), OTP-29.1.1.
    pub(in crate::db) fn binary_info<H: HeapAlloc>(
        &self,
        common: &DbTableCommon,
        key: Term,
        dst: &mut H,
    ) -> Result<Vec<Term>, EtsError> {
        let (_, root) = self.find_wlock_valid_base_node(key);
        Node::get(&root, key, common.keypos as usize)
            .map(|object| object.refc_binaries(dst))
            .unwrap_or_else(|| Ok(Vec::new()))
    }

    pub(in crate::db) fn lookup_list<H: HeapAlloc>(
        &self,
        common: &DbTableCommon,
        key: Term,
        dst: &mut H,
    ) -> Result<Term, EtsError> {
        self.with_read(common, key, |root| {
            Node::get(root, key, common.keypos as usize)
                .map(|object| object.copy_cons(common.keypos as usize, TREE_DBTERM_OFFSET, dst))
                .transpose()
                .map(|list| list.unwrap_or(Term::NIL))
        })
    }

    // Port of erl_db_catree.c (db_member_catree), OTP-29.1.1.
    pub(in crate::db) fn member(&self, common: &DbTableCommon, key: Term) -> bool {
        self.with_read(common, key, |root| {
            Node::get(root, key, common.keypos as usize).is_some()
        })
    }

    // Port of erl_db_catree.c (db_get_element_catree), OTP-29.1.1.
    pub(in crate::db) fn lookup_element<H: HeapAlloc>(
        &self,
        common: &DbTableCommon,
        key: Term,
        index: usize,
        dst: &mut H,
    ) -> Result<Term, EtsError> {
        self.with_read(common, key, |root| {
            Node::get(root, key, common.keypos as usize)
                .ok_or(EtsError::BadArgCause(arinsal_term::atoms::BADKEY))?
                .copy_element_out(index, TREE_DBTERM_OFFSET, dst)
        })
    }

    pub(in crate::db) fn with_matching<R>(
        &self,
        common: &DbTableCommon,
        key: Term,
        visit: impl FnOnce(Option<&StoredTerm>) -> R,
    ) -> R {
        let mut iter = RootIterator::new(self, common, true);
        iter.find_root(key);
        visit(Node::get(iter.root(), key, common.keypos as usize))
    }

    // Port of erl_db_catree.c (db_erase_catree), OTP-29.1.1.
    pub(in crate::db) fn delete(&self, common: &DbTableCommon, key: Term) {
        self.erase(common, key, |_| true);
    }

    // Port of erl_db_catree.c (db_erase_object_catree), OTP-29.1.1.
    pub(in crate::db) fn delete_object(&self, common: &DbTableCommon, key: Term, object: Term) {
        self.erase(common, key, |found| {
            found.exact_eq_input(object, common.keypos as usize, TREE_DBTERM_OFFSET)
        });
    }

    // Port of erl_db_catree.c (db_take_catree) and erl_db_tree.c (db_take_tree_common),
    // OTP-29.1.1: the object is unlinked and copied under the base node's write lock.
    pub(in crate::db) fn take<H: HeapAlloc>(
        &self,
        common: &DbTableCommon,
        key: Term,
        ret: &mut H,
    ) -> Result<Term, EtsError> {
        let (found, mut root) = self.find_wlock_valid_base_node(key);
        let this = tree_linkout(&mut root, key, common.keypos as usize, &mut |_| true);
        let copied = this.as_ref().map_or(Ok(Term::NIL), |this| {
            this.copy_cons(common.keypos as usize, TREE_DBTERM_OFFSET, ret)
        });
        self.account_delete(common, this);
        self.adapt(common, found, root);
        copied
    }

    fn erase(
        &self,
        common: &DbTableCommon,
        key: Term,
        mut matches: impl FnMut(&StoredTerm) -> bool,
    ) {
        let (found, mut root) = self.find_wlock_valid_base_node(key);
        self.account_delete(
            common,
            tree_linkout(&mut root, key, common.keypos as usize, &mut matches),
        );
        self.adapt(common, found, root);
    }

    fn account_delete(&self, common: &DbTableCommon, removed: Option<TreeDbTerm>) -> bool {
        if let Some(removed) = removed {
            common.counters.add(NITEMS_COUNTER_ID, -1);
            db_free_term(&common.counters, removed);
            true
        } else {
            false
        }
    }

    // Port of erl_db_catree.c (db_select_delete_catree and db_select_replace_catree) and
    // erl_db_tree.c (traverse_backwards and traverse_update_backwards), OTP-29.1.1.
    pub(in crate::db) fn traverse_modify(
        &self,
        common: &DbTableCommon,
        operation: SelectModify,
        bounds: (Option<Term>, Option<Term>, Option<Term>),
        evaluate: impl FnMut(&StoredTerm) -> Result<Option<SelectModifyAction>, EtsError>,
    ) -> Result<TreeModifyEnd, EtsError> {
        if operation == SelectModify::Replace {
            // db_select_replace_tree_common takes get_any_stack(tb, NULL), a CA tree having no
            // static stack; db_select_delete_tree_common recurses without one.
            let mut stack = DbTreeStackGuard::dynamic(&common.counters);
            self.traverse_modify_using(&mut *stack, common, operation, bounds, evaluate)
        } else {
            let mut slots = DbTreeStack::inline_storage();
            let mut stack = DbTreeStack::with_inline(&mut slots);
            self.traverse_modify_using(&mut stack, common, operation, bounds, evaluate)
        }
    }

    fn traverse_modify_using<S: StackStorage>(
        &self,
        stack: &mut DbTreeStack<S>,
        common: &DbTableCommon,
        operation: SelectModify,
        (bound, after, partial): (Option<Term>, Option<Term>, Option<Term>),
        mut evaluate: impl FnMut(&StoredTerm) -> Result<Option<SelectModifyAction>, EtsError>,
    ) -> Result<TreeModifyEnd, EtsError> {
        let mut end = TreeModifyEnd::new(bound.is_some());
        let mut iter = RootIterator::new(self, common, false);
        if let Some(key) = bound {
            iter.find_root(key);
        } else if after.is_some() {
            iter.next_route_key = after;
            if !iter.advance(true) {
                return Ok(end);
            }
        } else {
            iter.seek(None, partial, true);
        }
        let mut upper = partial;
        let result = loop {
            let resume = iter.search_key.as_ref().map(SavedKey::term).or(after);
            let (root, search) = iter.write_root();
            stack.reset();
            let done = crate::db::dbterm::raw_select::traverse_modify(
                (root, &mut *stack),
                &common.counters,
                (common.keypos as usize, operation),
                (bound, resume, upper),
                Some(search),
                &mut evaluate,
                &mut end,
            );
            match done {
                Ok(false) if iter.advance(true) => upper = None,
                result => break result,
            }
        };
        end.free_last_erased(&common.counters);
        result?;
        Ok(end)
    }

    // Port of erl_db_catree.c (wunlock_adapt_base_node), OTP-29.1.1.
    fn adapt(&self, common: &DbTableCommon, found: FindBaseNode<'_>, root: BaseWriteGuard<'_>) {
        let stat = found.base.lock_statistics.load(Relaxed);
        // Port of erl_db_catree.c (dbg_provoke_random_splitjoin), OTP-29.1.1.
        if cfg!(debug_assertions)
            && common.status.get() & (DB_CATREE_FORCE_SPLIT | DB_CATREE_DEBUG_RANDOM_SPLIT_JOIN)
                == DB_CATREE_DEBUG_RANDOM_SPLIT_JOIN
        {
            match erts_sched_local_random(0) % 8 {
                1 => found.base.adjust_stat(1 + HIGH_CONTENTION_LIMIT),
                2 => found.base.adjust_stat(LOW_CONTENTION_LIMIT - 1),
                _ => (),
            }
        }
        if (root.is_none()
            && found.parent.is_some()
            && common.status.get() & DB_CATREE_FORCE_SPLIT == 0)
            || stat < LOW_CONTENTION_LIMIT
        {
            self.join_catree(common, found, root);
        } else if stat > HIGH_CONTENTION_LIMIT && found.level < MAX_ROUTE_NODE_LAYER_HEIGHT {
            self.split_catree(common, found, root);
        }
    }

    // Port of erl_db_catree.c (split_catree), OTP-29.1.1.
    fn split_catree(
        &self,
        common: &DbTableCommon,
        found: FindBaseNode<'_>,
        mut root: BaseWriteGuard<'_>,
    ) {
        // Port of erl_db_catree.c (less_than_two_elements), OTP-29.1.1.
        if root
            .as_deref()
            .is_none_or(|node| node.prefix.left.is_none() && node.prefix.right.is_none())
        {
            if common.status.get() & DB_CATREE_FORCE_SPLIT == 0 {
                found.base.lock_statistics.store(0, Relaxed);
            }
            return;
        }
        let (left, right, key) = split_tree(
            root.take().expect("at least two objects"),
            common.keypos as usize,
        );
        let left = Self::create_base_node(common, left);
        let right = Self::create_base_node(common, right);
        let key_words = arinsal_term::size_object(key);
        let route = Link::route(left, right, key, key_words, &common.counters);
        let replaced = NodeRef::Base(found.base);
        self.link_to(found.parent, replaced).publish(route);
        found.base.is_valid.store(false, Relaxed);
        drop(root);
        replaced.retire(&common.counters);
    }

    // Port of erl_db_catree.c (create_base_node), OTP-29.1.1.
    fn create_base_node(common: &DbTableCommon, root: AvlLink) -> Link {
        Link::base(
            root,
            common.r#type & DB_FREQ_READ != 0,
            common.status.get() & DB_CATREE_FORCE_SPLIT != 0,
            &common.counters,
        )
    }

    fn link_to<'a>(&'a self, parent: Option<&'a RouteNode>, child: NodeRef<'_>) -> &'a Link {
        if let Some(parent) = parent {
            parent.child(!parent.left.contains(child))
        } else {
            &self.root
        }
    }

    // Port of erl_db_catree.c (parent_of), OTP-29.1.1.
    fn parent_of<'a>(&'a self, child: &RouteNode) -> Option<&'a RouteNode> {
        let mut node = self.root.load();
        let mut parent = None;
        while !node.is_route(child) {
            let NodeRef::Route(route) = node else {
                unreachable!("a locked route stays linked")
            };
            parent = Some(route);
            let right = cmp(child.key.term, route.key.term) >= 0;
            node = route.child(right).load();
        }
        parent
    }

    // Port of erl_db_catree.c (leftmost_base_node / rightmost_base_node), OTP-29.1.1.
    fn extreme_base<'a>(
        mut node: NodeRef<'a>,
        right: bool,
    ) -> (&'a BaseNode, Option<&'a RouteNode>) {
        let mut parent = None;
        while let NodeRef::Route(route) = node {
            parent = Some(route);
            node = route.child(right).load();
        }
        let NodeRef::Base(base) = node else {
            unreachable!()
        };
        (base, parent)
    }

    // Port of erl_db_catree.c (join_catree), OTP-29.1.1.
    fn join_catree(
        &self,
        common: &DbTableCommon,
        found: FindBaseNode<'_>,
        mut root: BaseWriteGuard<'_>,
    ) {
        let thiz = NodeRef::Base(found.base);
        let Some(parent) = found.parent else {
            found.base.lock_statistics.store(0, Relaxed);
            return;
        };
        let thiz_on_right = !parent.left.contains(thiz);
        let sibling_link = parent.child(!thiz_on_right);
        let (neighbor, _) = Self::extreme_base(sibling_link.load(), thiz_on_right);
        let Some(mut neighbor_root) = neighbor.try_write_root() else {
            found.base.lock_statistics.store(0, Relaxed);
            return;
        };
        if !neighbor.is_valid.load(Relaxed) {
            found.base.lock_statistics.store(0, Relaxed);
            drop(root);
            return;
        }

        let parent_guard = parent.lock_route();
        parent.is_valid.store(false, Relaxed);
        neighbor.is_valid.store(false, Relaxed);
        found.base.is_valid.store(false, Relaxed);
        let grandparent = loop {
            let grandparent = self.parent_of(parent);
            let grandparent_guard = grandparent.map(RouteNode::lock_route);
            if grandparent.is_some_and(|route| !route.is_valid.load(Relaxed)) {
                continue;
            }
            self.link_to(grandparent, NodeRef::Route(parent))
                .publish_existing(sibling_link.load());
            drop(parent_guard);
            drop(grandparent_guard);
            break grandparent;
        };

        let this_tree = std::mem::take(&mut *root);
        let other_tree = std::mem::take(&mut *neighbor_root);
        let (left, right) = if thiz_on_right {
            (other_tree, this_tree)
        } else {
            (this_tree, other_tree)
        };
        let replacement = Self::create_base_node(common, join_trees(left, right));
        let (_, neighbor_parent) = Self::extreme_base(sibling_link.load(), thiz_on_right);
        let neighbor = NodeRef::Base(neighbor);
        self.link_to(neighbor_parent.or(grandparent), neighbor)
            .publish(replacement);
        drop(root);
        drop(neighbor_root);
        NodeRef::Route(parent).retire(&common.counters);
        thiz.retire(&common.counters);
        neighbor.retire(&common.counters);
    }

    // Port of erl_db_catree.c (do_random_join_with_low_probability), OTP-29.1.1.
    #[inline]
    fn random_join(&self, common: &DbTableCommon, unlocked: &BaseNode) {
        let random = erts_sched_local_random(std::ptr::from_ref(unlocked) as usize as u64);
        if random & LOCK_GRAVITY_PATTERN == 0 {
            self.do_random_join(common, random);
        }
    }

    // Port of erl_db_catree.c (do_random_join), OTP-29.1.1.
    #[cold]
    fn do_random_join(&self, common: &DbTableCommon, random: u32) {
        let mut node = self.root.load();
        let mut parent = None;
        let mut level = 0;
        while let NodeRef::Route(route) = node {
            parent = Some(route);
            node = route.child((random & (1 << level)) != 0).load();
            level += 1;
        }
        let NodeRef::Base(base) = node else {
            unreachable!()
        };
        base.adjust_stat(LOCK_GRAVITY_CONTRIBUTION);
        let stat = base.lock_statistics.load(Relaxed);
        if !(LOW_CONTENTION_LIMIT..=HIGH_CONTENTION_LIMIT).contains(&stat)
            && parent.is_some()
            && let Some(root) = base.try_write_root()
            && base.is_valid.load(Relaxed)
        {
            self.adapt(
                common,
                FindBaseNode {
                    base,
                    parent,
                    level,
                },
                root,
            );
        }
    }

    // Port of erl_db_catree.c (db_catree_force_split), OTP-29.1.1.
    pub(in crate::db) fn force_split(&self, common: &DbTableCommon, on: bool) {
        let mut first = true;
        self.with_roots(common, None, None, false, |base, root| {
            if first || root.is_some() {
                base.lock_statistics
                    .store(if on { i64::from(i32::MAX) } else { 0 }, Relaxed);
            }
            first = false;
            None::<()>
        });
        common.set_status_bit(DB_CATREE_FORCE_SPLIT, on);
    }

    #[cfg(test)]
    fn adjust_contention(&self, common: &DbTableCommon, key: Term, amount: i64) {
        let (found, root) = self.find_wlock_valid_base_node(key);
        found.base.adjust_stat(amount);
        self.adapt(common, found, root);
    }

    // Port of erl_db_catree.c (catree_find_firstlast_root, catree_find_nextprev_root and
    // catree_find_{next,prev}_from_pb_key_root), OTP-29.1.1.
    fn find_iter_base<'a>(
        &'a self,
        route_key: Option<Term>,
        partial: Option<Term>,
        reverse: bool,
    ) -> (FindBaseNode<'a>, Option<&'a RouteNode>) {
        let mut node = self.root.load();
        let mut parent = None;
        let mut level = 0;
        let mut next_route = None;
        while let NodeRef::Route(route) = node {
            parent = Some(route);
            level += 1;
            let take_near_side = if let Some(bound) = partial {
                let order = cmp_partly_bound(bound, route.key.term);
                if reverse { order >= 0 } else { order <= 0 }
            } else {
                route_key.is_none_or(|key| {
                    let order = cmp(key, route.key.term);
                    if reverse { order > 0 } else { order < 0 }
                })
            };
            if take_near_side {
                next_route = Some(route);
            }
            node = route.child(reverse == take_near_side).load();
        }
        let NodeRef::Base(base) = node else {
            unreachable!()
        };
        (
            FindBaseNode {
                base,
                parent,
                level,
            },
            next_route,
        )
    }

    // The next boundary stays live until the scheduler passes thread progress.
    fn with_roots<R>(
        &self,
        common: &DbTableCommon,
        route_key: Option<Term>,
        partial: Option<Term>,
        reverse: bool,
        visit: impl FnMut(&BaseNode, &AvlLink) -> Option<R>,
    ) -> Option<R> {
        let mut iter = RootIterator::new(self, common, true);
        iter.seek(route_key, partial, reverse);
        iter.find_map(reverse, visit)
    }

    // Port of erl_db_catree.c (db_first_catree_common and db_last_catree_common), OTP-29.1.1.
    pub(in crate::db) fn edge<H: HeapAlloc>(
        &self,
        common: &DbTableCommon,
        last: bool,
        dst: &mut H,
    ) -> Result<Option<Term>, EtsError> {
        Ok(self.with_roots(common, None, None, last, |_, root| {
            Node::edge(root, last)
                .map(|obj| arinsal_term::copy_term(obj.key(common.keypos as usize), dst))
        }))
    }

    // Port of erl_db_catree.c (db_next_catree_common / db_prev_catree_common), OTP-29.1.1.
    pub(in crate::db) fn next<H: HeapAlloc>(
        &self,
        common: &DbTableCommon,
        key: Term,
        reverse: bool,
        dst: &mut H,
    ) -> Result<Option<Term>, EtsError> {
        Ok(self.with_next(common, key, reverse, |object| {
            arinsal_term::copy_term(object.key(common.keypos as usize), dst)
        }))
    }

    fn with_next<R>(
        &self,
        common: &DbTableCommon,
        key: Term,
        reverse: bool,
        mut visit: impl FnMut(&StoredTerm) -> R,
    ) -> Option<R> {
        let mut slots = DbTreeStack::inline_storage();
        let mut stack = DbTreeStack::with_inline(&mut slots);
        self.with_roots(common, Some(key), None, reverse, |_, root| {
            // Port of erl_db_catree.c (init_tree_stack, db_next_catree_common), OTP-29.1.1.
            stack.reset();
            let node = if reverse {
                stack.find_prev(root, key, common.keypos as usize)
            } else {
                stack.find_next(root, key, common.keypos as usize)
            }?;
            Some(visit(&node.data))
        })
    }

    // Port of erl_db_catree.c (db_slot_catree) and erl_db_tree.c (slot_search), OTP-29.1.1.
    pub(in crate::db) fn nth<H: HeapAlloc>(
        &self,
        common: &DbTableCommon,
        index: usize,
        dst: &mut H,
    ) -> Result<Option<Term>, EtsError> {
        let mut iter = RootIterator::new(self, common, true);
        iter.seek(None, None, false);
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
        // slot_search takes get_any_stack(tb, NULL) on reaching the first nonempty root, a CA tree
        // having no static stack.
        let mut stack: Option<DbTreeStackGuard<'_>> = None;
        let mut search: Option<SavedKey> = None;
        let result = iter.find_map(false, |_, root| {
            if root.is_none() && stack.is_none() {
                return None;
            }
            let stack = stack.get_or_insert_with(|| DbTreeStackGuard::dynamic(&common.counters));
            let visited = stack.slot();
            let found = if let Some(last) = &search {
                stack
                    .find_next(root, last.term(), common.keypos as usize)
                    .is_some()
            } else {
                stack.push_left_spine(root)
            };
            if !found {
                stack.set_slot(visited);
                return None;
            }
            stack.set_slot(visited + 1);
            match stack.walk_to(index + 1, root) {
                Ok(object) => {
                    Some(object.copy_out(common.keypos as usize, TREE_DBTERM_OFFSET, dst))
                }
                Err(Some(last)) => match SavedKey::new(last.key(common.keypos as usize)) {
                    Ok(key) => {
                        search = Some(key);
                        None
                    }
                    Err(error) => Some(Err(error)),
                },
                Err(None) => None,
            }
        });
        match result {
            Some(object) => object.map(Some),
            // slot_search can report EOT only after visiting a nonempty root.
            None if search.is_some()
                && stack.as_ref().is_some_and(|stack| stack.slot() == index) =>
            {
                Ok(None)
            }
            None => Err(EtsError::BadArg),
        }
    }

    // Port of erl_db_catree.c (db_select_catree) and erl_db_tree.c (db_select_tree_common),
    // OTP-29.1.1.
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
        let mut iter = RootIterator::new(self, common, true);
        if after.is_some() {
            iter.next_route_key = after;
            if !iter.advance(reverse) {
                return Ok(false);
            }
        } else {
            iter.seek(None, partial, reverse);
        }
        let mut last_key = after;
        let mut partial = partial;
        loop {
            stack.reset();
            if Node::scan_with_stack_using(
                iter.root(),
                &mut *stack,
                reverse,
                (&mut last_key, partial.take()),
                common.keypos as usize,
                &mut visit,
            )? {
                return Ok(true);
            }
            if let Some(key) = last_key {
                SavedKey::save_search_key(&mut iter.search_key, key)?;
                last_key = iter.search_key.as_ref().map(SavedKey::term);
            }
            if !iter.advance(reverse) {
                return Ok(false);
            }
        }
    }

    // Port of erl_db_catree.c (db_calc_stats_catree), OTP-29.1.1. The caller holds the table lock.
    pub(in crate::db) fn stats(&self) -> (usize, usize) {
        let mut bases = 0;
        let mut depth = 0;
        Self::visit_bases(self.root.load(), 0, &mut |_, level| {
            bases += 1;
            depth = depth.max(level);
        });
        (bases, depth)
    }

    #[cfg(test)]
    fn validate(&self, common: &DbTableCommon) -> bool {
        self.with_roots(common, None, None, false, |_, root| {
            (!Node::validate(root)).then_some(())
        })
        .is_none()
    }

    fn visit_bases<'a>(node: NodeRef<'a>, depth: usize, visit: &mut impl FnMut(&BaseNode, usize)) {
        match node {
            NodeRef::Base(base) => visit(base, depth),
            NodeRef::Route(route) => {
                Self::visit_bases(route.left.load(), depth + 1, visit);
                Self::visit_bases(route.right.load(), depth + 1, visit);
            }
        }
    }

    // Port of erts/emulator/beam/erl_db_catree.c (db_free_table_continue_catree), OTP-29.1.1.
    pub(in crate::db) fn free_table_continue(&mut self, common: &DbTableCommon, reds: &mut isize) {
        if !self.deletion {
            self.deletion = true;
            self.nr_of_deleted_items = 0;
        }
        self.root
            .free_table_continue(reds, &common.counters, &mut self.nr_of_deleted_items);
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
            self.root = Self::create_base_node(common, None);
            self.deletion = false;
        }
    }
}

impl CATree {
    /// Release what deletion left before the suffix is reused for `release.data`.
    // Port of erts/emulator/beam/erl_db_catree.c (db_free_table_continue_catree), OTP-29.1.1.
    pub(in crate::db) fn free_suffix(&mut self, common: &DbTableCommon) {
        let mut reds = isize::MAX;
        self.free_table_continue(common, &mut reds);
    }
}

// The `db_catree` entries of `tb->common.meth`; the CA tree locks its route and base nodes
// itself, so a shared table lock is enough for every record operation.
use crate::db::{
    DbUpdateHandle, DbUpdateU, TableGuard, TableReadGuard, db_key_and_objects, key_of,
};
use arinsal_term::ProcessHeapHandle;

// Port of erts/emulator/beam/erl_db_catree.c (db_first_catree), OTP-29.1.1.
pub(super) fn db_first_catree(
    tb: &TableReadGuard<'_>,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Option<Term>, EtsError> {
    tb.catree().edge(tb.common(), false, ret)
}

// Port of erts/emulator/beam/erl_db_catree.c (db_last_catree), OTP-29.1.1.
pub(super) fn db_last_catree(
    tb: &TableReadGuard<'_>,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Option<Term>, EtsError> {
    tb.catree().edge(tb.common(), true, ret)
}

// Port of erts/emulator/beam/erl_db_catree.c (db_next_catree), OTP-29.1.1.
pub(super) fn db_next_catree(
    tb: &TableReadGuard<'_>,
    key: Term,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Option<Term>, EtsError> {
    tb.catree().next(tb.common(), key, false, ret)
}

// Port of erts/emulator/beam/erl_db_catree.c (db_prev_catree), OTP-29.1.1.
pub(super) fn db_prev_catree(
    tb: &TableReadGuard<'_>,
    key: Term,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Option<Term>, EtsError> {
    tb.catree().next(tb.common(), key, true, ret)
}

// Port of erts/emulator/beam/erl_db_catree.c (db_put_catree), OTP-29.1.1.
pub(super) fn db_put_catree(
    tb: &mut TableGuard<'_>,
    obj: Term,
    key_clash_fail: bool,
) -> Result<bool, EtsError> {
    let key = key_of(obj, tb.keypos())?;
    tb.catree().insert_term(
        tb.common(),
        obj,
        key,
        tb.db_table().is_compressed(),
        key_clash_fail,
    )
}

/// `db_print` of `db_catree`: `db_print_tree_common` for the root of every base node.
// Port of erts/emulator/beam/erl_db_catree.c (db_print_catree), OTP-29.1.1.
pub(super) fn db_print_catree(out: &mut Vec<u8>, show: bool, tb: &TableReadGuard<'_>) {
    let (bases, _) = tb.catree().stats();
    for _ in 0..bases {
        crate::db::tree::db_print_tree_common(out, show, tb);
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
pub(super) fn db_finalize_dbterm_catree(
    ok: bool,
    handle: &mut DbUpdateHandle<'_>,
) -> Result<(), EtsError> {
    let DbUpdateHandle { tb, update, u } = handle;
    let DbUpdateU::CATree(held, tree) = u else {
        unreachable!("db_catree method on a CA tree table handle")
    };
    tree.db_finalize_dbterm(tb.common(), held, update, ok, tb)
}

// Port of erts/emulator/beam/erl_db_catree.c (db_get_catree), OTP-29.1.1.
pub(super) fn db_get_catree(
    tb: &TableReadGuard<'_>,
    key: Term,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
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
    let binaries = tb.catree().binary_info(tb.common(), key, ret)?;
    Ok(TermBuilder::new(ret).list_from_iter(binaries))
}

// Port of erts/emulator/beam/erl_db_catree.c (db_first_lookup_catree), OTP-29.1.1.
pub(super) fn db_first_lookup_catree(
    tb: &TableReadGuard<'_>,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    let key = db_first_catree(tb, ret)?;
    db_key_and_objects(tb, key, ret)
}

// Port of erts/emulator/beam/erl_db_catree.c (db_last_lookup_catree), OTP-29.1.1.
pub(super) fn db_last_lookup_catree(
    tb: &TableReadGuard<'_>,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    let key = db_last_catree(tb, ret)?;
    db_key_and_objects(tb, key, ret)
}

// Port of erts/emulator/beam/erl_db_catree.c (db_next_lookup_catree), OTP-29.1.1.
pub(super) fn db_next_lookup_catree(
    tb: &TableReadGuard<'_>,
    key: Term,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    let next = db_next_catree(tb, key, ret)?;
    db_key_and_objects(tb, next, ret)
}

// Port of erts/emulator/beam/erl_db_catree.c (db_prev_lookup_catree), OTP-29.1.1.
pub(super) fn db_prev_lookup_catree(
    tb: &TableReadGuard<'_>,
    key: Term,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    let prev = db_prev_catree(tb, key, ret)?;
    db_key_and_objects(tb, prev, ret)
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
pub(super) fn db_foreach_offheap_catree(
    tb: &TableReadGuard<'_>,
    func: &mut dyn FnMut(&StoredTerm),
) {
    let _ = tb
        .catree()
        .scan(tb.common(), false, (None, None), |object| {
            func(object);
            Ok(false)
        });
}

// Port of erts/emulator/beam/erl_db_catree.c (db_free_table_continue_catree), OTP-29.1.1.
pub(super) fn db_free_table_continue_catree(
    tb: &mut crate::db::TableWriteGuard<'_>,
    reds: &mut isize,
) {
    let common = tb.common();
    tb.catree_mut().free_table_continue(common, reds);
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
            heir: None,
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
        let (common, _) = DbTable::ets_new_common(options, btid).unwrap();
        assert!(common.r#type & crate::db::DB_CA_ORDERED_SET != 0);
        ManuallyDrop::new(common)
    }

    #[test]
    fn split_empty_base_uses_tree_shape_not_item_count() {
        let _registration = crate::nif_test_support::register_ets_test_thread();
        let common = catree_common();
        let tree = CATree::new(&common);
        let key = Term::small(0).unwrap();
        tree.adjust_contention(&common, key, 30_000);
        assert_eq!(tree.stats().0, 1);
        assert!(tree.validate(&common));
    }

    #[test]
    fn contention_splits_and_quiet_writes_join_base_trees() {
        let _registration = crate::nif_test_support::register_ets_test_thread();
        let common = catree_common();
        let tree = CATree::new(&common);
        let mut heap = arinsal_term::VecHeap::new();
        for value in 0..3000 {
            let key = Term::small(value).unwrap();
            let row = arinsal_term::TermBuilder::new(&mut heap).tuple2(key, key);
            assert!(tree.insert_term(&common, row, key, false, false).unwrap());
        }
        assert_eq!(tree.stats().0, 1);
        let key = Term::small(0).unwrap();
        tree.adjust_contention(&common, key, 30_000);
        assert_eq!(tree.stats().0, 2);
        assert!(tree.validate(&common));
        tree.adjust_contention(&common, key, -1500);
        assert_eq!(tree.stats().0, 1);
        assert!(tree.validate(&common));
        assert_eq!(tree.count(&common), 3000);
    }
}
