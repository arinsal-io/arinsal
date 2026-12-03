//! Port of erts/emulator/beam/erl_db_catree.c, OTP-29.1.1.

use super::{EtsError, HeapAlloc, StoredTerm, TableOptions, Term, TreeDbTerm, cmp};
use crate::dbterm::{DbTreeStack, TreeDbHandle};
use crate::flxctr::FlxCtr;
use crate::match_spec::cmp_partly_bound;
use crate::rwmtx::{RwMtxLock, RwMtxReadGuard, RwMtxWriteGuard};
use crate::tree::{InsertResult, Node, TreeRoot};
use crate::{
    CATREE_BASE_SHRINK, MEM_COUNTER_ID, MUTEX_SHRINK, NITEMS_COUNTER_ID, SavedKey, SelectModify,
    TreeModifyEnd,
};
use arinsal_erts_process::sched_random::erts_sched_local_random;
use arinsal_term::{MagicBin, TermBuilder};
use arinsal_thr_progress::{ErtsThrPrgrLaterOp, UnmanagedDelay, erts_thr_progress_unmanaged_delay};
use std::cmp::Ordering;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering::Relaxed};

mod raw;
use crate::TREE_DBTERM_OFFSET;
use raw::{Link, NodeRef};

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
    root: RwMtxLock<TreeRoot>,
    lock_statistics: AtomicI64,
    is_valid: AtomicBool,
    free_item: ErtsThrPrgrLaterOp,
}

impl BaseNode {
    // Port of erl_db_catree.c (create_base_node), OTP-29.1.1.
    fn new(root: TreeRoot, frequent_read: bool, force_split: bool) -> Self {
        Self {
            is_base_node: true,
            root: if frequent_read {
                RwMtxLock::new_freq_read(root)
            } else {
                RwMtxLock::new(root)
            },
            lock_statistics: AtomicI64::new(if force_split { i64::MAX } else { 0 }),
            is_valid: AtomicBool::new(true),
            free_item: ErtsThrPrgrLaterOp::new(),
        }
    }

    // Port of erl_db_catree.c (wlock_base_node), OTP-29.1.1.
    fn write(&self) -> RwMtxWriteGuard<'_, TreeRoot> {
        if let Some(root) = self.root.try_write() {
            self.adjust_stat(LOCK_SUCCESS_CONTRIBUTION);
            root
        } else {
            let root = self.root.write();
            self.adjust_stat(LOCK_FAILURE_CONTRIBUTION);
            root
        }
    }

    // Port of erl_db_catree.c (rlock_base_node), OTP-29.1.1.
    fn read(&self, group: usize) -> RwMtxReadGuard<'_, TreeRoot> {
        if let Some(root) = self.root.try_read_at(group) {
            root
        } else {
            self.adjust_stat(LOCK_FAILURE_CONTRIBUTION);
            self.root.read_at(group)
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
    lock: Mutex<bool>,
    left: Link,
    right: Link,
    key: RouteKey,
}

impl RouteNode {
    fn child(&self, right: bool) -> &Link {
        if right { &self.right } else { &self.left }
    }
}

struct RouteKey {
    term: Term,
    first_oh: usize,
    size: usize,
}

/// One mutation requested by the ordered match traversal.
pub(crate) enum SelectModifyAction {
    Keep,
    Delete,
    Replace(TreeDbTerm),
}

/// Ordered ETS storage whose AVL bases split and join as lock contention changes.
pub(crate) struct CATree {
    keypos: usize,
    frequent_read: bool,
    root: Link,
    force_split: AtomicBool,
    debug_random_split_join: AtomicBool,
    counters: FlxCtr,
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
pub(super) type CATreeDbLock<'a> = (FindBaseNode<'a>, RwMtxWriteGuard<'a, TreeRoot>);

/// A held AVL slot and the base-node fields needed to adapt and unlock it.
pub(super) type CATreeDbHandle<'a> = TreeDbHandle<'a, CATreeDbLock<'a>>;

/// The base lock owned by the root iterator's read or write mode.
enum BaseRoot<'a> {
    Read(RwMtxReadGuard<'a, TreeRoot>),
    Write(RwMtxWriteGuard<'a, TreeRoot>),
}

/// The root iterator keeps the route boundary and locks one base at a time.
// Port of erts/emulator/beam/erl_db_catree.h (CATreeRootIterator), OTP-29.1.1.
struct RootIterator<'a, 'p> {
    tree: &'a CATree,
    progress: &'a UnmanagedDelay<'p>,
    read_only: bool,
    locked: Option<(FindBaseNode<'a>, BaseRoot<'a>)>,
    next_route_key: Option<Term>,
    search_key: Option<SavedKey>,
}

impl<'a, 'p> RootIterator<'a, 'p> {
    // Port of erl_db_catree.c (init_root_iterator), OTP-29.1.1.
    fn new(tree: &'a CATree, progress: &'a UnmanagedDelay<'p>, read_only: bool) -> Self {
        Self {
            tree,
            progress,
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
            BaseRoot::Read(base.read(self.tree.read_group()))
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
                    self.tree.random_join(found.base, self.progress);
                }
                BaseRoot::Write(root) if found.base.is_valid.load(Relaxed) => {
                    self.tree.adapt(found, root, self.progress);
                }
                BaseRoot::Write(_) => {}
            }
        }
    }

    // Port of erl_db_catree.c (catree_find_root), OTP-29.1.1.
    fn find_root(&mut self, key: Term) {
        loop {
            let found = self.tree.find_base_node(key, self.progress);
            if self.lock_base(found, None) {
                return;
            }
        }
    }

    // Port of erl_db_catree.c (catree_find_firstlast_root, catree_find_nextprev_root,
    // catree_find_next_from_pb_key_root and catree_find_prev_from_pb_key_root), OTP-29.1.1.
    fn seek(&mut self, route_key: Option<Term>, partial: Option<Term>, reverse: bool) {
        loop {
            let (found, boundary) =
                self.tree
                    .find_iter_base(route_key, partial, reverse, self.progress);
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
            if self.root().link().is_some() {
                return true;
            }
        }
    }

    fn root(&self) -> &TreeRoot {
        match &self.locked.as_ref().expect("root iterator holds a base").1 {
            BaseRoot::Read(root) => root,
            BaseRoot::Write(root) => root,
        }
    }

    fn find_map<R>(
        &mut self,
        reverse: bool,
        mut visit: impl FnMut(&BaseNode, &TreeRoot) -> Option<R>,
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

    fn write_root(&mut self) -> (&mut TreeRoot, &mut Option<SavedKey>) {
        match &mut self.locked.as_mut().expect("root iterator holds a base").1 {
            BaseRoot::Write(root) => (root, &mut self.search_key),
            BaseRoot::Read(_) => unreachable!("the stored base lock is in write mode"),
        }
    }
}

impl Drop for RootIterator<'_, '_> {
    // Port of erl_db_catree.c (destroy_root_iterator), OTP-29.1.1.
    fn drop(&mut self) {
        self.unlock_base();
    }
}

impl CATree {
    // Port of erl_db_catree.c (db_create_catree), OTP-29.1.1.
    pub(crate) fn new(keypos: usize, frequent_read: bool, decentralized_counters: bool) -> Self {
        Self {
            keypos,
            frequent_read,
            root: Link::base(BaseNode::new(TreeRoot::base(), frequent_read, false)),
            force_split: AtomicBool::new(false),
            debug_random_split_join: AtomicBool::new(false),
            counters: FlxCtr::new(decentralized_counters, 2),
            deletion: false,
            nr_of_deleted_items: 0,
            nr_of_deleted_items_wb: None,
        }
    }

    pub(crate) fn counters(&self) -> &FlxCtr {
        &self.counters
    }

    pub(crate) fn object_memory_words(&self) -> isize {
        self.counters.read_approx(MEM_COUNTER_ID)
    }

    pub(crate) fn count(&self) -> usize {
        self.counters.read_approx(NITEMS_COUNTER_ID).max(0) as usize
    }

    fn read_group(&self) -> usize {
        if self.frequent_read {
            arinsal_term::current_reader_group()
        } else {
            0
        }
    }

    // Port of erl_db_catree.c (find_base_node), OTP-29.1.1.
    fn find_base_node<'a>(
        &'a self,
        key: Term,
        progress: &'a UnmanagedDelay<'_>,
    ) -> FindBaseNode<'a> {
        let mut node = self.root.load(progress);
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
                    node = route
                        .child(cmp(key, route.key.term) != Ordering::Less)
                        .load(progress);
                }
            }
        }
    }

    // Port of erl_db_catree.c (find_wlock_valid_base_node), OTP-29.1.1.
    fn find_wlock_valid_base_node<'a>(
        &'a self,
        key: Term,
        progress: &'a UnmanagedDelay<'_>,
    ) -> (FindBaseNode<'a>, RwMtxWriteGuard<'a, TreeRoot>) {
        loop {
            let found = self.find_base_node(key, progress);
            let root = found.base.write();
            if found.base.is_valid.load(Relaxed) {
                return (found, root);
            }
        }
    }

    // Port of erl_db_catree.c (find_rlock_valid_base_node / runlock_base_node), OTP-29.1.1.
    #[inline]
    fn with_read<R>(&self, key: Term, group: usize, visit: impl FnOnce(&TreeRoot) -> R) -> R {
        let progress = erts_thr_progress_unmanaged_delay();
        loop {
            let base = self.find_base_node(key, &progress).base;
            let root = base.read(group);
            if base.is_valid.load(Relaxed) {
                let result = visit(&root);
                drop(root);
                self.random_join(base, &progress);
                return result;
            }
        }
    }

    // Port of erl_db_catree.c (db_put_catree), OTP-29.1.1.
    pub(crate) fn insert(&self, object: TreeDbTerm) {
        self.insert_owned(object, false);
    }

    // Port of erl_db_catree.c (db_put_catree), OTP-29.1.1.
    pub(crate) fn insert_new(&self, object: TreeDbTerm) -> bool {
        self.insert_owned(object, true)
    }

    fn insert_owned(&self, object: TreeDbTerm, new_only: bool) -> bool {
        let progress = erts_thr_progress_unmanaged_delay();
        let key = object.key(self.keypos);
        let (found, mut root) = self.find_wlock_valid_base_node(key, &progress);
        let words = object.db_size_words();
        let result = root.insert_with_key(object, key, self.keypos, new_only);
        let inserted = self.account_insert(result, words);
        self.adapt(found, root, &progress);
        inserted
    }

    // Port of erl_db_catree.c (db_put_catree with db_put_tree_common), OTP-29.1.1.
    pub(crate) fn insert_term(
        &self,
        term: Term,
        key: Term,
        compressed: bool,
        new_only: bool,
    ) -> Result<bool, EtsError> {
        let progress = erts_thr_progress_unmanaged_delay();
        let (found, mut root) = self.find_wlock_valid_base_node(key, &progress);
        let result = root
            .put_term(term, key, self.keypos, compressed, new_only)
            .map(|(result, words)| self.account_insert(result, words));
        self.adapt(found, root, &progress);
        result
    }

    fn account_insert(&self, result: InsertResult, words: usize) -> bool {
        match result {
            InsertResult::Inserted => {
                self.counters.add(NITEMS_COUNTER_ID, 1);
                self.counters.add(MEM_COUNTER_ID, words as isize);
                true
            }
            InsertResult::Replaced(old) => {
                self.counters
                    .add(MEM_COUNTER_ID, words as isize - old as isize);
                true
            }
            InsertResult::Exists => false,
        }
    }

    // Port of erts/emulator/beam/erl_db_catree.c (db_lookup_dbterm_catree), OTP-29.1.1.
    pub(super) fn db_lookup_dbterm<'a, H: HeapAlloc>(
        &'a self,
        key: Term,
        default: Option<Term>,
        options: &TableOptions,
        progress: &'a UnmanagedDelay<'_>,
        heap: &mut H,
    ) -> Result<Option<CATreeDbHandle<'a>>, EtsError> {
        let lock = self.find_wlock_valid_base_node(key, progress);
        match TreeDbHandle::lookup_base(lock, key, default, options, &self.counters, heap) {
            Ok(handle) => Ok(Some(handle)),
            Err(((found, root), error)) => {
                self.adapt(found, root, progress);
                error.map_or(Ok(None), Err)
            }
        }
    }

    // Port of erts/emulator/beam/erl_db_catree.c (db_finalize_dbterm_catree), OTP-29.1.1.
    pub(super) fn db_finalize_dbterm(
        &self,
        handle: CATreeDbHandle<'_>,
        ok: bool,
        options: &TableOptions,
        progress: &UnmanagedDelay<'_>,
    ) -> Result<(), EtsError> {
        let ((found, root), result) = handle.finalize_common(ok, options);
        self.adapt(found, root, progress);
        result
    }

    // Port of erl_db_catree.c (db_get_binary_info_catree), OTP-29.1.1.
    pub(crate) fn binary_info<H: HeapAlloc>(
        &self,
        key: Term,
        dst: &mut H,
    ) -> Result<Vec<Term>, EtsError> {
        let progress = erts_thr_progress_unmanaged_delay();
        let (_, root) = self.find_wlock_valid_base_node(key, &progress);
        Node::get(&root, key, self.keypos)
            .map(|object| object.refc_binaries(dst))
            .unwrap_or_else(|| Ok(Vec::new()))
    }

    // Port of erl_db_catree.c (db_get_catree), OTP-29.1.1.
    pub(crate) fn lookup<H: HeapAlloc>(
        &self,
        key: Term,
        group: usize,
        dst: &mut H,
    ) -> Result<Vec<Term>, EtsError> {
        self.lookup_one_at(key, group, dst)
            .map(|object| object.into_iter().collect())
    }

    pub(crate) fn lookup_one_at<H: HeapAlloc>(
        &self,
        key: Term,
        group: usize,
        dst: &mut H,
    ) -> Result<Option<Term>, EtsError> {
        self.with_read(key, group, |root| {
            Node::get(root, key, self.keypos)
                .map(|object| object.copy_out(self.keypos, TREE_DBTERM_OFFSET, dst))
                .transpose()
        })
    }

    pub(crate) fn lookup_list_at<H: HeapAlloc>(
        &self,
        key: Term,
        group: usize,
        dst: &mut H,
    ) -> Result<Term, EtsError> {
        self.with_read(key, group, |root| {
            Node::get(root, key, self.keypos)
                .map(|object| object.copy_cons(self.keypos, TREE_DBTERM_OFFSET, dst))
                .transpose()
                .map(|list| list.unwrap_or(Term::NIL))
        })
    }

    // Port of erl_db_catree.c (db_member_catree), OTP-29.1.1.
    pub(crate) fn member_at(&self, key: Term, group: usize) -> bool {
        self.with_read(key, group, |root| {
            Node::get(root, key, self.keypos).is_some()
        })
    }

    // Port of erl_db_catree.c (db_get_element_catree), OTP-29.1.1.
    pub(crate) fn lookup_element_at<H: HeapAlloc>(
        &self,
        key: Term,
        index: usize,
        group: usize,
        dst: &mut H,
    ) -> Result<Term, EtsError> {
        self.with_read(key, group, |root| {
            Node::get(root, key, self.keypos)
                .ok_or(EtsError::BadArgCause("badkey"))?
                .copy_element_out(index, TREE_DBTERM_OFFSET, dst)
        })
    }

    pub(crate) fn with_matching<R>(
        &self,
        key: Term,
        visit: impl FnOnce(Option<&StoredTerm>) -> R,
    ) -> R {
        let progress = erts_thr_progress_unmanaged_delay();
        let mut iter = RootIterator::new(self, &progress, true);
        iter.find_root(key);
        visit(Node::get(iter.root(), key, self.keypos))
    }

    // Port of erl_db_catree.c (db_erase_catree), OTP-29.1.1.
    pub(crate) fn delete(&self, key: Term) {
        self.erase(key, |_| true);
    }

    // Port of erl_db_catree.c (db_erase_object_catree), OTP-29.1.1.
    pub(crate) fn delete_object(&self, key: Term, object: Term) {
        self.erase(key, |found| {
            found.exact_eq_input(object, self.keypos, TREE_DBTERM_OFFSET)
        });
    }

    fn erase(&self, key: Term, matches: impl FnMut(&StoredTerm) -> bool) {
        let progress = erts_thr_progress_unmanaged_delay();
        let (found, mut root) = self.find_wlock_valid_base_node(key, &progress);
        self.account_delete(root.remove_matching(key, self.keypos, matches));
        self.adapt(found, root, &progress);
    }

    fn account_delete(&self, words: Option<usize>) -> bool {
        if let Some(words) = words {
            self.counters.add(NITEMS_COUNTER_ID, -1);
            self.counters.add(MEM_COUNTER_ID, -(words as isize));
            true
        } else {
            false
        }
    }

    // Port of erl_db_catree.c (db_select_delete_catree and db_select_replace_catree) and
    // erl_db_tree.c (traverse_backwards and traverse_update_backwards), OTP-29.1.1.
    pub(crate) fn traverse_modify(
        &self,
        operation: SelectModify,
        (bound, after, partial): (Option<Term>, Option<Term>, Option<Term>),
        mut evaluate: impl FnMut(&StoredTerm) -> Result<Option<SelectModifyAction>, EtsError>,
    ) -> Result<TreeModifyEnd, EtsError> {
        let progress = erts_thr_progress_unmanaged_delay();
        let mut slots = DbTreeStack::inline_storage();
        let mut stack = DbTreeStack::with_inline(&mut slots);
        let mut end = TreeModifyEnd::new(bound.is_some());
        let mut iter = RootIterator::new(self, &progress, false);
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
            stack.reset(0);
            let done = crate::dbterm::raw_select::traverse_modify(
                (root.write_link(), &mut stack),
                &self.counters,
                (self.keypos, operation),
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
        end.free_last_erased(&self.counters);
        result?;
        Ok(end)
    }

    // Port of erl_db_catree.c (wunlock_adapt_base_node), OTP-29.1.1.
    fn adapt(
        &self,
        found: FindBaseNode<'_>,
        root: RwMtxWriteGuard<'_, TreeRoot>,
        progress: &UnmanagedDelay<'_>,
    ) {
        let stat = found.base.lock_statistics.load(Relaxed);
        if cfg!(debug_assertions)
            && self.debug_random_split_join.load(Relaxed)
            && !self.force_split.load(Relaxed)
        {
            match erts_sched_local_random(0) % 8 {
                1 => found.base.adjust_stat(1 + HIGH_CONTENTION_LIMIT),
                2 => found.base.adjust_stat(LOW_CONTENTION_LIMIT - 1),
                _ => (),
            }
        }
        if (root.link().is_none() && found.parent.is_some() && !self.force_split.load(Relaxed))
            || stat < LOW_CONTENTION_LIMIT
        {
            self.join_catree(found, root, progress);
        } else if stat > HIGH_CONTENTION_LIMIT && found.level < MAX_ROUTE_NODE_LAYER_HEIGHT {
            self.split_catree(found, root);
        }
    }

    // Port of erl_db_catree.c (split_catree), OTP-29.1.1.
    fn split_catree(&self, found: FindBaseNode<'_>, mut root: RwMtxWriteGuard<'_, TreeRoot>) {
        if root.has_fewer_than_two_nodes() {
            if !self.force_split.load(Relaxed) {
                found.base.lock_statistics.store(0, Relaxed);
            }
            return;
        }
        let (left, right, key) = std::mem::take(&mut *root).split_for_catree(self.keypos);
        let left = self.create_base(left);
        let right = self.create_base(right);
        let key_words = arinsal_term::size_object(key);
        let route = Link::route(left, right, key, key_words);
        self.counters
            .add(MEM_COUNTER_ID, Self::route_memory_words(key_words));
        let replaced = NodeRef::Base(found.base);
        self.link_to(found.parent, replaced).publish(route);
        found.base.is_valid.store(false, Relaxed);
        drop(root);
        self.counters.add(MEM_COUNTER_ID, -self.base_memory_words());
        replaced.retire();
    }

    fn create_base(&self, root: TreeRoot) -> Link {
        let base = Link::base(BaseNode::new(
            root,
            self.frequent_read,
            self.force_split.load(Relaxed),
        ));
        self.counters.add(MEM_COUNTER_ID, self.base_memory_words());
        base
    }

    // Port of erl_db_catree.c (sizeof_base_node / sizeof_route_node), OTP-29.1.1.
    fn base_memory_words(&self) -> isize {
        let reader_words = if self.frequent_read {
            8 * (arinsal_term::reader_group_slots() + 1)
        } else {
            0
        };
        (21 - CATREE_BASE_SHRINK + reader_words) as isize
    }

    fn route_memory_words(key_words: usize) -> isize {
        (19 - MUTEX_SHRINK + key_words) as isize
    }

    fn link_to<'a>(&'a self, parent: Option<&'a RouteNode>, child: NodeRef<'_>) -> &'a Link {
        if let Some(parent) = parent {
            parent.child(!parent.left.contains(child))
        } else {
            &self.root
        }
    }

    // Port of erl_db_catree.c (parent_of), OTP-29.1.1.
    fn parent_of<'a>(
        &'a self,
        child: &RouteNode,
        progress: &'a UnmanagedDelay<'_>,
    ) -> Option<&'a RouteNode> {
        let mut node = self.root.load(progress);
        let mut parent = None;
        while !node.is_route(child) {
            let NodeRef::Route(route) = node else {
                unreachable!("a locked route stays linked")
            };
            parent = Some(route);
            let right = cmp(child.key.term, route.key.term) != Ordering::Less;
            node = route.child(right).load(progress);
        }
        parent
    }

    // Port of erl_db_catree.c (leftmost_base_node / rightmost_base_node), OTP-29.1.1.
    fn extreme_base<'a>(
        mut node: NodeRef<'a>,
        right: bool,
        progress: &'a UnmanagedDelay<'_>,
    ) -> (&'a BaseNode, Option<&'a RouteNode>) {
        let mut parent = None;
        while let NodeRef::Route(route) = node {
            parent = Some(route);
            node = route.child(right).load(progress);
        }
        let NodeRef::Base(base) = node else {
            unreachable!()
        };
        (base, parent)
    }

    // Port of erl_db_catree.c (join_catree), OTP-29.1.1.
    fn join_catree(
        &self,
        found: FindBaseNode<'_>,
        mut root: RwMtxWriteGuard<'_, TreeRoot>,
        progress: &UnmanagedDelay<'_>,
    ) {
        let thiz = NodeRef::Base(found.base);
        let Some(parent) = found.parent else {
            found.base.lock_statistics.store(0, Relaxed);
            return;
        };
        let thiz_on_right = !parent.left.contains(thiz);
        let sibling_link = parent.child(!thiz_on_right);
        let (neighbor, _) =
            Self::extreme_base(sibling_link.load(progress), thiz_on_right, progress);
        let Some(mut neighbor_root) = neighbor.root.try_write() else {
            found.base.lock_statistics.store(0, Relaxed);
            return;
        };
        if !neighbor.is_valid.load(Relaxed) {
            found.base.lock_statistics.store(0, Relaxed);
            drop(root);
            return;
        }

        let mut parent_valid = parent.lock.lock().expect("CA-tree route lock poisoned");
        *parent_valid = false;
        neighbor.is_valid.store(false, Relaxed);
        found.base.is_valid.store(false, Relaxed);
        let grandparent = loop {
            let grandparent = self.parent_of(parent, progress);
            let grandparent_valid =
                grandparent.map(|route| route.lock.lock().expect("CA-tree route lock poisoned"));
            if grandparent_valid.as_deref() == Some(&false) {
                continue;
            }
            self.link_to(grandparent, NodeRef::Route(parent))
                .publish_existing(sibling_link.load(progress));
            drop(parent_valid);
            drop(grandparent_valid);
            break grandparent;
        };

        let this_tree = std::mem::take(&mut *root);
        let other_tree = std::mem::take(&mut *neighbor_root);
        let (left, right) = if thiz_on_right {
            (other_tree, this_tree)
        } else {
            (this_tree, other_tree)
        };
        let replacement = self.create_base(TreeRoot::join_ordered(left, right));
        let (_, neighbor_parent) =
            Self::extreme_base(sibling_link.load(progress), thiz_on_right, progress);
        let neighbor = NodeRef::Base(neighbor);
        self.link_to(neighbor_parent.or(grandparent), neighbor)
            .publish(replacement);
        drop(root);
        drop(neighbor_root);
        self.counters
            .add(MEM_COUNTER_ID, -Self::route_memory_words(parent.key.size));
        NodeRef::Route(parent).retire();
        self.counters.add(MEM_COUNTER_ID, -self.base_memory_words());
        thiz.retire();
        self.counters.add(MEM_COUNTER_ID, -self.base_memory_words());
        neighbor.retire();
    }

    // Port of erl_db_catree.c (do_random_join_with_low_probability), OTP-29.1.1.
    #[inline]
    fn random_join(&self, unlocked: &BaseNode, progress: &UnmanagedDelay<'_>) {
        let random = erts_sched_local_random(std::ptr::from_ref(unlocked) as usize as u64);
        if random & LOCK_GRAVITY_PATTERN == 0 {
            self.do_random_join(random, progress);
        }
    }

    // Port of erl_db_catree.c (do_random_join), OTP-29.1.1.
    #[cold]
    fn do_random_join(&self, random: u32, progress: &UnmanagedDelay<'_>) {
        let mut node = self.root.load(progress);
        let mut parent = None;
        let mut level = 0;
        while let NodeRef::Route(route) = node {
            parent = Some(route);
            node = route.child((random & (1 << level)) != 0).load(progress);
            level += 1;
        }
        let NodeRef::Base(base) = node else {
            unreachable!()
        };
        base.adjust_stat(LOCK_GRAVITY_CONTRIBUTION);
        let stat = base.lock_statistics.load(Relaxed);
        if !(LOW_CONTENTION_LIMIT..=HIGH_CONTENTION_LIMIT).contains(&stat)
            && parent.is_some()
            && let Some(root) = base.root.try_write()
            && base.is_valid.load(Relaxed)
        {
            self.adapt(
                FindBaseNode {
                    base,
                    parent,
                    level,
                },
                root,
                progress,
            );
        }
    }

    // Port of erl_db_catree.c (db_catree_force_split), OTP-29.1.1.
    pub(crate) fn force_split(&self, on: bool) {
        let mut first = true;
        self.with_roots(None, None, false, |base, root| {
            if first || root.link().is_some() {
                base.lock_statistics
                    .store(if on { i64::MAX } else { 0 }, Relaxed);
            }
            first = false;
            None::<()>
        });
        self.force_split.store(on, Relaxed);
    }

    // Port of erl_db_catree.c (db_catree_debug_random_split_join), OTP-29.1.1.
    pub(crate) fn debug_random_split_join(&self, on: bool) {
        self.debug_random_split_join.store(on, Relaxed);
    }

    #[cfg(test)]
    fn adjust_contention(&self, key: Term, amount: i64) {
        let progress = erts_thr_progress_unmanaged_delay();
        let (found, root) = self.find_wlock_valid_base_node(key, &progress);
        found.base.adjust_stat(amount);
        self.adapt(found, root, &progress);
    }

    // Port of erl_db_catree.c (catree_find_firstlast_root, catree_find_nextprev_root and
    // catree_find_{next,prev}_from_pb_key_root), OTP-29.1.1.
    fn find_iter_base<'a>(
        &'a self,
        route_key: Option<Term>,
        partial: Option<Term>,
        reverse: bool,
        progress: &'a UnmanagedDelay<'_>,
    ) -> (FindBaseNode<'a>, Option<&'a RouteNode>) {
        let mut node = self.root.load(progress);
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
                    if reverse {
                        order == Ordering::Greater
                    } else {
                        order == Ordering::Less
                    }
                })
            };
            if take_near_side {
                next_route = Some(route);
            }
            node = route.child(reverse == take_near_side).load(progress);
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

    // The next boundary stays live through the same thread-progress delay.
    fn with_roots<R>(
        &self,
        route_key: Option<Term>,
        partial: Option<Term>,
        reverse: bool,
        visit: impl FnMut(&BaseNode, &TreeRoot) -> Option<R>,
    ) -> Option<R> {
        let progress = erts_thr_progress_unmanaged_delay();
        let mut iter = RootIterator::new(self, &progress, true);
        iter.seek(route_key, partial, reverse);
        iter.find_map(reverse, visit)
    }

    // Port of erl_db_catree.c (db_first_catree_common and db_last_catree_common), OTP-29.1.1.
    pub(crate) fn edge<H: HeapAlloc>(
        &self,
        last: bool,
        dst: &mut H,
    ) -> Result<Option<Term>, EtsError> {
        self.with_roots(None, None, last, |_, root| {
            Node::edge(root, last).map(|obj| {
                arinsal_term::copy_term(obj.key(self.keypos), dst).map_err(EtsError::Term)
            })
        })
        .transpose()
    }

    // Port of erl_db_catree.c (db_next_catree_common / db_prev_catree_common), OTP-29.1.1.
    pub(crate) fn next<H: HeapAlloc>(
        &self,
        key: Term,
        reverse: bool,
        dst: &mut H,
    ) -> Result<Option<Term>, EtsError> {
        self.with_next(key, reverse, |object| {
            arinsal_term::copy_term(object.key(self.keypos), dst).map_err(EtsError::Term)
        })
        .transpose()
    }

    fn with_next<R>(
        &self,
        key: Term,
        reverse: bool,
        mut visit: impl FnMut(&StoredTerm) -> R,
    ) -> Option<R> {
        let mut slots = DbTreeStack::inline_storage();
        let mut stack = DbTreeStack::with_inline(&mut slots);
        self.with_roots(Some(key), None, reverse, |_, root| {
            root.find_next_prev_in_base_with_stack(key, reverse, self.keypos, &mut stack)
                .map(&mut visit)
        })
    }

    // Port of erl_db_catree.c (db_slot_catree) and erl_db_tree.c (slot_search), OTP-29.1.1.
    pub(crate) fn nth<H: HeapAlloc>(
        &self,
        index: usize,
        dst: &mut H,
    ) -> Result<Option<Term>, EtsError> {
        let progress = erts_thr_progress_unmanaged_delay();
        let mut iter = RootIterator::new(self, &progress, true);
        iter.seek(None, None, false);
        // db_slot_tree_common: only a centralized item count can resolve a boundary slot.
        if !self.counters.is_decentralized() {
            let count = self.count();
            if index >= count {
                return if index == count {
                    Ok(None)
                } else {
                    Err(EtsError::BadArg)
                };
            }
        }
        let mut slots = DbTreeStack::inline_storage();
        let mut stack = DbTreeStack::with_inline(&mut slots);
        let mut search: Option<SavedKey> = None;
        let result = iter.find_map(false, |_, root| {
            let visited = stack.slot();
            let found = if let Some(last) = &search {
                stack
                    .find_next(root.link(), last.term(), self.keypos)
                    .is_some()
            } else {
                stack.push_left_spine(root.link())
            };
            if !found {
                stack.set_slot(visited);
                return None;
            }
            stack.set_slot(visited + 1);
            match stack.walk_to(index + 1, root.link()) {
                Ok(object) => Some(object.copy_out(self.keypos, TREE_DBTERM_OFFSET, dst)),
                Err(Some(last)) => match SavedKey::new(last.key(self.keypos)) {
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
            None if search.is_some() && stack.slot() == index => Ok(None),
            None => Err(EtsError::BadArg),
        }
    }

    // Port of erl_db_catree.c (db_select_catree) and erl_db_tree.c (db_select_tree_common),
    // OTP-29.1.1.
    pub(crate) fn scan<F>(
        &self,
        reverse: bool,
        (after, partial): (Option<Term>, Option<Term>),
        mut visit: F,
    ) -> Result<bool, EtsError>
    where
        F: FnMut(&StoredTerm) -> Result<bool, EtsError>,
    {
        let mut slots = DbTreeStack::inline_storage();
        let mut stack = DbTreeStack::with_inline(&mut slots);
        let progress = erts_thr_progress_unmanaged_delay();
        let mut iter = RootIterator::new(self, &progress, true);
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
            stack.reset(0);
            if Node::scan_with_stack_using(
                iter.root(),
                &mut stack,
                reverse,
                (&mut last_key, partial.take()),
                self.keypos,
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

    pub(crate) fn walk<H: HeapAlloc>(
        &self,
        reverse: bool,
        dst: &mut H,
    ) -> Result<Vec<Term>, EtsError> {
        let mut objects = Vec::new();
        self.scan(reverse, (None, None), |obj| {
            objects.push(obj.copy_out(self.keypos, TREE_DBTERM_OFFSET, dst)?);
            Ok(false)
        })?;
        Ok(objects)
    }

    // Port of erl_db_catree.c (db_calc_stats_catree), OTP-29.1.1. The caller holds the table lock.
    pub(crate) fn stats(&self) -> (usize, usize) {
        let progress = erts_thr_progress_unmanaged_delay();
        let mut bases = 0;
        let mut depth = 0;
        Self::visit_bases(self.root.load(&progress), 0, &progress, &mut |_, level| {
            bases += 1;
            depth = depth.max(level);
        });
        (bases, depth)
    }

    #[cfg(test)]
    fn validate(&self) -> bool {
        self.with_roots(None, None, false, |_, root| {
            (!Node::validate(root)).then_some(())
        })
        .is_none()
    }

    fn visit_bases<'a>(
        node: NodeRef<'a>,
        depth: usize,
        progress: &'a UnmanagedDelay<'_>,
        visit: &mut impl FnMut(&BaseNode, usize),
    ) {
        match node {
            NodeRef::Base(base) => visit(base, depth),
            NodeRef::Route(route) => {
                Self::visit_bases(route.left.load(progress), depth + 1, progress, visit);
                Self::visit_bases(route.right.load(progress), depth + 1, progress, visit);
            }
        }
    }

    // Port of erts/emulator/beam/erl_db_catree.c (db_free_table_continue_catree), OTP-29.1.1.
    pub(crate) fn free_table_continue(&mut self, reds: &mut isize) {
        if !self.deletion {
            self.deletion = true;
            self.nr_of_deleted_items = 0;
        }
        let base_words = self.base_memory_words();
        self.root.free_table_continue(
            reds,
            base_words,
            &self.counters,
            &mut self.nr_of_deleted_items,
        );
    }

    // Port of erts/emulator/beam/erl_db_catree.c
    // (create_and_install_num_of_deleted_items_wb_bin), OTP-29.1.1.
    pub(crate) fn delete_all_objects_holder(&mut self, heap: &mut impl HeapAlloc) -> Term {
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
    pub(crate) fn delete_all_objects_count(
        holder: Term,
        heap: &mut impl HeapAlloc,
    ) -> Option<Term> {
        let count =
            holder.with_magic_payload::<NrOfItemsDeletedWb, _>(|data| data.0.load(Relaxed))?;
        Some(TermBuilder::new(heap).int_from_i128(count as i128))
    }

    // Port of erts/emulator/beam/erl_db_catree.c (db_delete_all_objects_catree), OTP-29.1.1.
    pub(crate) fn delete_all_objects_continue(&mut self, reds: &mut isize) {
        self.free_table_continue(reds);
        if *reds >= 0 {
            if let Some(binary) = self.nr_of_deleted_items_wb.take() {
                binary
                    .downcast_ref::<NrOfItemsDeletedWb>()
                    .expect("the CA-tree holds its deleted-items writeback")
                    .0
                    .store(self.nr_of_deleted_items, Relaxed);
            }
            self.root = self.create_base(TreeRoot::base());
            self.deletion = false;
            self.force_split.store(false, Relaxed);
            self.debug_random_split_join.store(false, Relaxed);
        }
    }
}

impl Drop for CATree {
    fn drop(&mut self) {
        let mut reds = isize::MAX;
        self.free_table_continue(&mut reds);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;

    #[test]
    fn split_empty_base_uses_tree_shape_not_item_count() {
        let _registration = arinsal_vm::nif_test_support::register_ets_test_thread();
        let tree = CATree::new(1, false, false);
        let key = Term::small(0).unwrap();
        tree.adjust_contention(key, 30_000);
        assert_eq!(tree.stats().0, 1);
        assert!(tree.validate());
    }

    #[test]
    fn contention_splits_and_quiet_writes_join_base_trees() {
        let _registration = arinsal_vm::nif_test_support::register_ets_test_thread();
        let tree = CATree::new(1, false, false);
        let mut heap = arinsal_term::VecHeap::new();
        for value in 0..3000 {
            let key = Term::small(value).unwrap();
            let row = arinsal_term::TermBuilder::new(&mut heap).tuple2(key, key);
            assert!(tree.insert_term(row, key, false, false).unwrap());
        }
        assert_eq!(tree.stats().0, 1);
        let key = Term::small(0).unwrap();
        tree.adjust_contention(key, 30_000);
        assert_eq!(tree.stats().0, 2);
        assert!(tree.validate());
        tree.adjust_contention(key, -1500);
        assert_eq!(tree.stats().0, 1);
        assert!(tree.validate());
        assert_eq!(tree.count(), 3000);
    }
}
