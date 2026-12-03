//! Port of erts/emulator/beam/erl_db_tree.c.

use super::{EtsError, StoredTerm, Term, TreeDbTerm, cmp};
pub(super) use crate::dbterm::InsertResult;
use crate::dbterm::{
    DbTreeStack, Link, SlotSearch, StackStorage, TreeDbHandle, join_trees, slot_search, split_tree,
    tree_insert, tree_linkout, tree_put,
};
use crate::flxctr::FlxCtr;
use crate::{MEM_COUNTER_ID, NITEMS_COUNTER_ID};
use smallvec::SmallVec;
use std::cmp::Ordering;

// Port of erl_db_tree_util.h (STACK_NEED): 90 entries on 64-bit, 50 on 32-bit.
const TREE_STACK_NEED: usize = crate::dbterm::STACK_NEED;

struct TreeStack<T> {
    entries: SmallVec<[T; TREE_STACK_NEED]>,
}

impl<T> TreeStack<T> {
    fn new() -> Self {
        Self {
            entries: SmallVec::new(),
        }
    }

    fn push(&mut self, entry: T) {
        self.entries.push(entry);
    }

    fn pop(&mut self) -> Option<T> {
        self.entries.pop()
    }
}

/// The root of an AVL tree of `TreeDbTerm` blocks (`DbTableTree.root`) with the item count and
/// the static slot stack (`DbTableTree.static_stack`) the `ets:slot/2` walk keeps between calls.
pub(super) struct TreeRoot {
    pub(super) root: Link,
    /// `DbTableTree.common.counters`. CA-tree base nodes keep none: the CA-tree table counts.
    counters: Option<FlxCtr>,
    /// Bumped when the tree's nodes move; the static stack keeps pointers to the nodes.
    version: u64,
    stack: parking_lot::Mutex<DbTreeStack>,
    deletion: bool,
}

impl Default for TreeRoot {
    fn default() -> Self {
        Self::new()
    }
}

impl TreeRoot {
    /// An empty tree table; its centralized counters hold the item count and the object memory
    /// (`erts_flxctr_init(.., 0, 2, ..)` of `ets:new/2`, a tree table is never decentralized).
    pub(super) fn new() -> Self {
        let mut tree = Self::from_link(None);
        tree.counters = Some(FlxCtr::new(false, 2));
        tree
    }

    /// An empty CA-tree base node tree.
    pub(super) fn base() -> Self {
        Self::from_link(None)
    }

    pub(super) fn from_link(root: Link) -> Self {
        Self {
            root,
            counters: None,
            version: 0,
            stack: parking_lot::Mutex::new(DbTreeStack::new()),
            deletion: false,
        }
    }

    /// The tree's root link.
    pub(super) fn link(&self) -> &Link {
        &self.root
    }

    /// `NITEMS` of a plain tree table. CA-tree base nodes do not keep it.
    pub(super) fn count(&self) -> usize {
        self.counters.as_ref().map_or(0, |counters| {
            counters.read_centralized(NITEMS_COUNTER_ID) as usize
        })
    }

    /// `ERTS_DB_TABLE_NITEMS_COUNTER_ID` update of a plain tree table.
    fn add_nitems(&self, to_add: isize) {
        if let Some(counters) = &self.counters {
            counters.add(NITEMS_COUNTER_ID, to_add);
        }
    }

    /// `ERTS_DB_ALC_MEM_UPDATE_` of a plain tree table.
    fn add_memory(&self, words: isize) {
        if let Some(counters) = &self.counters {
            counters.add(MEM_COUNTER_ID, words);
        }
    }

    /// The counters of a plain tree table (`DbTableCommon.counters`).
    pub(super) fn counters(&self) -> &FlxCtr {
        self.counters
            .as_ref()
            .expect("only a plain tree table has counters")
    }

    /// Run the ordered mutation traversal with the table's static stack.
    // Port of erts/emulator/beam/erl_db_tree.c (db_select_delete_tree, db_select_replace_tree),
    // OTP-29.1.1.
    pub(super) fn traverse_modify(
        &mut self,
        keypos: usize,
        operation: super::SelectModify,
        (bound, after, upper): (Option<Term>, Option<Term>, Option<Term>),
        evaluate: impl FnMut(&StoredTerm) -> Result<Option<crate::catree::SelectModifyAction>, EtsError>,
    ) -> Result<super::TreeModifyEnd, EtsError> {
        let counters = self
            .counters
            .as_ref()
            .expect("plain ordered table counters");
        let stack = self.stack.get_mut();
        self.version += 1;
        stack.reset(self.version);
        let mut end = super::TreeModifyEnd::new(bound.is_some());
        let result = crate::dbterm::raw_select::traverse_modify(
            (&mut self.root, stack),
            counters,
            (keypos, operation),
            (bound, after, upper),
            None,
            evaluate,
            &mut end,
        );
        end.free_last_erased(counters);
        result?;
        Ok(end)
    }

    /// Borrow the mutable AVL root for a traversal holding the CA-tree base write lock.
    pub(super) fn write_link(&mut self) -> &mut Link {
        self.version += 1;
        &mut self.root
    }

    /// Whether the AVL root has fewer than two nodes, as checked before a CA-tree split.
    // Port of erts/emulator/beam/erl_db_catree.c (less_than_two_elements), OTP-29.1.1.
    pub(super) fn has_fewer_than_two_nodes(&self) -> bool {
        self.root
            .as_deref()
            .is_none_or(|root| root.prefix.left.is_none() && root.prefix.right.is_none())
    }

    /// `ERTS_DB_TABLE_MEM_COUNTER_ID` of a plain tree table (`erl_db.h:167`).
    pub(super) fn object_memory_words(&self) -> isize {
        self.counters
            .as_ref()
            .map_or(0, |counters| counters.read_centralized(MEM_COUNTER_ID))
    }

    // Port of erts/emulator/beam/erl_db_tree.c (db_free_table_continue_tree,
    // do_free_tree_continue), OTP-29.1.1.
    pub(super) fn free_table_continue(&mut self, reds: &mut isize) {
        self.stack.get_mut().free_table_continue(
            &mut self.root,
            &mut self.deletion,
            self.counters.as_ref().expect("plain tree counters"),
            reds,
        );
    }

    // Port of erts/emulator/beam/erl_db_tree.c (db_delete_all_objects_tree), OTP-29.1.1.
    pub(super) fn delete_all_objects_continue(&mut self, reds: &mut isize) {
        self.free_table_continue(reds);
        if *reds >= 0 {
            self.deletion = false;
            self.counters().reset(NITEMS_COUNTER_ID);
        }
    }

    // Port of erts/emulator/beam/erl_db_catree.c (do_delete_base_node_cont), OTP-29.1.1.
    pub(super) fn free_base_continue(
        &mut self,
        reds: &mut isize,
        mut free: impl FnMut(TreeDbTerm),
    ) {
        fn release(
            link: &mut Link,
            root: bool,
            reds: &mut isize,
            free: &mut impl FnMut(TreeDbTerm),
        ) {
            if let Some(node) = link.as_mut() {
                release(&mut node.prefix.left, false, reds, free);
                if *reds < 0 {
                    return;
                }
                release(&mut node.prefix.right, false, reds, free);
                if *reds < 0 {
                    return;
                }
                free(link.take().expect("visited a linked CA-tree object"));
                *reds -= isize::from(!root);
            }
        }
        release(&mut self.root, true, reds, &mut free);
    }

    /// Port of erts/emulator/beam/erl_db_tree.c (db_put_dbterm_tree_common), OTP-29.1.1.
    pub(super) fn insert(&mut self, object: TreeDbTerm, keypos: usize) {
        let key = object.key(keypos);
        self.insert_with_key(object, key, keypos, false);
    }

    /// Insert or replace using the key already read by the caller. `key_clash_fail` ports
    /// `insert_new`'s single-path check.
    // Port of erts/emulator/beam/erl_db_tree.c (db_put_dbterm_tree_common), OTP-29.1.1.
    pub(super) fn insert_with_key(
        &mut self,
        object: TreeDbTerm,
        key: Term,
        keypos: usize,
        key_clash_fail: bool,
    ) -> InsertResult {
        self.version += 1;
        let new_words = object.db_size_words() as isize;
        let result = tree_insert(&mut self.root, object, key, keypos, key_clash_fail);
        match result {
            InsertResult::Inserted => {
                self.add_nitems(1);
                self.add_memory(new_words);
            }
            InsertResult::Replaced(old_words) => {
                self.add_memory(new_words - old_words as isize);
            }
            InsertResult::Exists => {}
        }
        result
    }

    /// Store the source object `term` under `key` in place, as `db_put_tree_common` does: an
    /// equal key's block is reused (`replace_dbterm`), a new key gets a new block. Returns the
    /// outcome and the accounting size of the stored object.
    // Port of erts/emulator/beam/erl_db_tree.c (db_put_tree_common), OTP-29.1.1.
    pub(super) fn put_term(
        &mut self,
        term: Term,
        key: Term,
        keypos: usize,
        compressed: bool,
        key_clash_fail: bool,
    ) -> Result<(InsertResult, usize), EtsError> {
        const PREFIX_WORDS: usize = 3;
        self.version += 1;
        let mut new_words = 0;
        let result = tree_put(
            &mut self.root,
            key,
            keypos,
            key_clash_fail,
            |old| match old {
                Some(old) => {
                    StoredTerm::replace_from_input(old, term, compressed, keypos, PREFIX_WORDS)?;
                    new_words = old.db_size_words();
                    Ok(None)
                }
                None => {
                    let new = StoredTerm::copy_for_table(term, compressed, keypos, PREFIX_WORDS)?;
                    new_words = new.db_size_words();
                    Ok(Some(new))
                }
            },
        )?;
        match result {
            InsertResult::Inserted => {
                self.add_nitems(1);
                self.add_memory(new_words as isize);
            }
            InsertResult::Replaced(old_words) => {
                self.add_memory(new_words as isize - old_words as isize);
            }
            InsertResult::Exists => {}
        }
        Ok((result, new_words))
    }

    /// Locate the update slot in the root protected by the table write lock.
    // Port of erts/emulator/beam/erl_db_tree.c (db_lookup_dbterm_tree), OTP-29.1.1.
    pub(super) fn db_lookup_dbterm<'a, H: arinsal_term::HeapAlloc>(
        &'a mut self,
        key: Term,
        default: Option<Term>,
        options: &super::TableOptions,
        heap: &mut H,
    ) -> Result<Option<TreeDbHandle<'a>>, EtsError> {
        TreeDbHandle::lookup(
            &mut self.root,
            key,
            default,
            options,
            self.counters
                .as_ref()
                .expect("plain ordered table counters"),
            (&mut self.version, self.stack.get_mut()),
            heap,
        )
    }

    /// Unlink the object with `key` and return it.
    // Port of erts/emulator/beam/erl_db_tree.c (linkout_tree), OTP-29.1.1.
    pub(super) fn linkout(&mut self, key: Term, keypos: usize) -> Option<TreeDbTerm> {
        self.linkout_matching(key, keypos, |_| true)
    }

    /// Unlink the object with `key` for which `matches` holds, and return it.
    // Port of erts/emulator/beam/erl_db_tree.c (linkout_tree / linkout_object_tree),
    // OTP-29.1.1.
    pub(super) fn linkout_matching(
        &mut self,
        key: Term,
        keypos: usize,
        mut matches: impl FnMut(&StoredTerm) -> bool,
    ) -> Option<TreeDbTerm> {
        let removed = tree_linkout(&mut self.root, key, keypos, &mut matches)?;
        self.version += 1;
        self.add_nitems(-1);
        self.add_memory(-(removed.db_size_words() as isize));
        Some(removed)
    }

    /// Remove by key; the removed object's accounting size, for CA-tree memory updates.
    pub(super) fn remove_matching(
        &mut self,
        key: Term,
        keypos: usize,
        matches: impl FnMut(&StoredTerm) -> bool,
    ) -> Option<usize> {
        self.linkout_matching(key, keypos, matches)
            .map(|removed| removed.db_size_words())
    }

    /// Prime the slot stack as `db_first_tree_common` / `db_last_tree_common` do.
    // Port of erts/emulator/beam/erl_db_tree.c (db_first_tree_common, db_last_tree_common),
    // OTP-29.1.1.
    pub(super) fn prime_stack(&self, last: bool) {
        let mut stack = self.stack.lock();
        stack.reset(self.version);
        if last {
            if stack.push_right_spine(&self.root) {
                stack.set_slot(self.count());
            }
        } else if stack.push_left_spine(&self.root) {
            stack.set_slot(1);
        }
    }

    /// Port of erts/emulator/beam/erl_db_tree.c (slot_search), OTP-29.1.1; `slot` counts from 1.
    pub(super) fn slot_search(&self, slot: usize) -> SlotSearch<'_> {
        let mut stack = self.stack.lock();
        if stack.version != self.version {
            stack.reset(self.version);
        }
        slot_search(&self.root, slot, &mut stack)
    }

    /// Find the adjacent object using the table's reusable stack.
    // Port of erts/emulator/beam/erl_db_tree.c:97 (get_any_stack), :647 (db_next_tree_common),
    // and :724 (db_prev_tree_common), OTP-29.1.1.
    pub(super) fn find_next_prev(
        &self,
        key: Term,
        reverse: bool,
        keypos: usize,
    ) -> Option<&StoredTerm> {
        if let Some(mut stack) = self.stack.try_lock() {
            self.find_next_prev_with_stack(key, reverse, keypos, &mut stack)
        } else {
            // A busy table stack gets a call-local stack in `get_any_stack`.
            let mut stack = DbTreeStack::new();
            self.find_next_prev_with_stack(key, reverse, keypos, &mut stack)
        }
    }

    /// Search with a caller-owned stack, as `db_next_catree_common` does for each base node.
    // Port of erts/emulator/beam/erl_db_catree.c:1615 (db_next_catree_common), :1679
    // (db_prev_catree_common), OTP-29.1.1.
    pub(super) fn find_next_prev_with_stack<'a, S: StackStorage>(
        &'a self,
        key: Term,
        reverse: bool,
        keypos: usize,
        stack: &mut DbTreeStack<S>,
    ) -> Option<&'a StoredTerm> {
        if stack.version != self.version {
            stack.reset(self.version);
        }
        let node = if reverse {
            stack.find_prev(&self.root, key, keypos)
        } else {
            stack.find_next(&self.root, key, keypos)
        }?;
        Some(&node.data)
    }

    /// Search one CA-tree base after `init_tree_stack` resets the shared call-local slots.
    // Port of erts/emulator/beam/erl_db_catree.c:1205 (init_tree_stack), :1615
    // (db_next_catree_common), and :1679 (db_prev_catree_common), OTP-29.1.1.
    pub(super) fn find_next_prev_in_base_with_stack<'a, S: StackStorage>(
        &'a self,
        key: Term,
        reverse: bool,
        keypos: usize,
        stack: &mut DbTreeStack<S>,
    ) -> Option<&'a StoredTerm> {
        stack.reset(self.version);
        self.find_next_prev_with_stack(key, reverse, keypos, stack)
    }

    /// Split into the objects below the split key, the rest and the split key.
    // Port of erts/emulator/beam/erl_db_catree.c (split_tree), OTP-29.1.1.
    pub(super) fn split_for_catree(mut self, keypos: usize) -> (Self, Self, Term) {
        let root = self.root.take().expect("non-empty CA-tree base");
        let (left, right, split_key) = split_tree(root, keypos);
        // CA-tree base nodes keep no item count: the table counts (`DbTableCATree` counters).
        (Self::from_link(left), Self::from_link(right), split_key)
    }

    /// Port of erts/emulator/beam/erl_db_catree.c (join_trees), OTP-29.1.1.
    pub(super) fn join_ordered(mut left: Self, mut right: Self) -> Self {
        Self::from_link(join_trees(left.root.take(), right.root.take()))
    }
}

impl Drop for TreeRoot {
    fn drop(&mut self) {
        if self.deletion {
            let mut reds = isize::MAX;
            self.free_table_continue(&mut reds);
        }
    }
}

/// Read access to an AVL tree of `TreeDbTerm` blocks.
pub(super) struct Node;

impl Node {
    /// Port of erts/emulator/beam/erl_db_tree.c (find_node), OTP-29.1.1.
    pub(super) fn get(root: &TreeRoot, key: Term, keypos: usize) -> Option<&StoredTerm> {
        let mut node = root.link().as_deref();
        while let Some(current) = node {
            match cmp(key, current.key(keypos)) {
                Ordering::Equal => return Some(current),
                Ordering::Less => node = current.prefix.left.as_deref(),
                Ordering::Greater => node = current.prefix.right.as_deref(),
            }
        }
        None
    }

    /// The first or last object in key order.
    // Port of erts/emulator/beam/erl_db_tree.c (db_first_tree_common / db_last_tree_common),
    // OTP-29.1.1.
    pub(super) fn edge(root: &TreeRoot, last: bool) -> Option<&StoredTerm> {
        let mut node = root.link().as_deref()?;
        loop {
            let child = if last {
                &node.prefix.right
            } else {
                &node.prefix.left
            };
            match child.as_deref() {
                Some(child) => node = child,
                None => return Some(node),
            }
        }
    }

    /// Visit each object in key order without materializing an object-reference vector.
    // Port of erts/emulator/beam/erl_db_tree.c (traverse_forward), OTP-29.1.1.
    pub(super) fn walk_each<F>(root: &TreeRoot, visit: &mut F) -> Result<(), EtsError>
    where
        F: FnMut(&StoredTerm) -> Result<(), EtsError>,
    {
        let mut pending = TreeStack::new();
        let mut current = root.link().as_deref();
        loop {
            while let Some(node) = current {
                pending.push(node);
                current = node.prefix.left.as_deref();
            }
            let Some(node) = pending.pop() else { break };
            visit(node)?;
            current = node.prefix.right.as_deref();
        }
        Ok(())
    }

    /// Traverse a range with `DbTreeStack`, as `traverse_forward` and `traverse_backwards` do.
    // Port of erts/emulator/beam/erl_db_tree.c (`traverse_forward`, `traverse_backwards`,
    // `find_next`, `find_prev`), OTP-29.1.1.
    pub(super) fn scan_with_stack<F>(
        root: &TreeRoot,
        reverse: bool,
        (after, partial): (Option<Term>, Option<Term>),
        keypos: usize,
        visit: &mut F,
    ) -> Result<bool, EtsError>
    where
        F: FnMut(&StoredTerm) -> Result<bool, EtsError>,
    {
        let mut last_key = after;
        if let Some(mut stack) = root.stack.try_lock() {
            stack.reset(root.version);
            Self::scan_with_stack_using(
                root,
                &mut stack,
                reverse,
                (&mut last_key, partial),
                keypos,
                visit,
            )
        } else {
            let mut stack = DbTreeStack::new();
            stack.reset(root.version);
            Self::scan_with_stack_using(
                root,
                &mut stack,
                reverse,
                (&mut last_key, partial),
                keypos,
                visit,
            )
        }
    }

    pub(super) fn scan_with_stack_using<S: StackStorage, F>(
        root: &TreeRoot,
        stack: &mut DbTreeStack<S>,
        reverse: bool,
        (last_key, partial): (&mut Option<Term>, Option<Term>),
        keypos: usize,
        visit: &mut F,
    ) -> Result<bool, EtsError>
    where
        F: FnMut(&StoredTerm) -> Result<bool, EtsError>,
    {
        let root = root.link();
        let step = if reverse {
            DbTreeStack::find_prev
        } else {
            DbTreeStack::find_next
        };
        if let Some(bound) = partial {
            *last_key = stack.find_from_partly_bound(root, bound, !reverse, keypos);
        }
        let mut next = if let Some(key) = *last_key {
            step(stack, root, key, keypos)
        } else {
            if reverse {
                stack.push_right_spine(root);
            } else {
                stack.push_left_spine(root);
            }
            stack.top(root)
        };
        while let Some(current) = next {
            let key = current.key(keypos);
            *last_key = Some(key);
            next = step(stack, root, key, keypos);
            if visit(&current.data)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Check the balance factors against the subtree heights, and the number of objects.
    #[cfg(test)]
    pub(super) fn validate(root: &TreeRoot) -> bool {
        Self::validate_links(root).is_some()
    }

    /// The number of objects when the balance factors are right.
    #[cfg(test)]
    fn validate_links(root: &TreeRoot) -> Option<usize> {
        fn check(node: &Link) -> Option<(i32, usize)> {
            let Some(node) = node else {
                return Some((0, 0));
            };
            let (lh, ls) = check(&node.prefix.left)?;
            let (rh, rs) = check(&node.prefix.right)?;
            (i32::from(node.prefix.balance) == rh - lh && (lh - rh).abs() <= 1)
                .then_some((1 + lh.max(rh), 1 + ls + rs))
        }
        check(root.link()).map(|(_, count)| count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arinsal_term::{TermBuilder, VecHeap};
    use std::collections::BTreeSet;

    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            self.0 >> 33
        }
    }

    fn object(heap: &mut VecHeap, key: i64) -> TreeDbTerm {
        let tuple = TermBuilder::new(heap)
            .tuple(&[Term::small(key).unwrap(), Term::small(key * 2).unwrap()])
            .unwrap();
        StoredTerm::copy_for_table::<crate::TreePrefix>(tuple, false, 1, 3).unwrap()
    }

    fn keys(root: &TreeRoot) -> Vec<i64> {
        let mut keys = Vec::new();
        Node::walk_each(root, &mut |object| {
            keys.push(object.key(1).as_small().unwrap());
            Ok(())
        })
        .unwrap();
        keys
    }

    /// Random inserts, replacements and deletes keep the AVL invariants, the item count and
    /// the in-order sequence, and `slot_search` agrees with the sequence from any stack state.
    #[test]
    fn avl_operations_match_a_sorted_set() {
        let _registration = arinsal_vm::nif_test_support::register_ets_test_thread();
        let mut heap = VecHeap::new();
        let mut rng = Lcg(7);
        let mut tree = TreeRoot::new();
        let mut model = BTreeSet::new();
        for round in 0..4000 {
            let key = (rng.next() % 600) as i64;
            if !rng.next().is_multiple_of(3) {
                let result = tree.insert_with_key(
                    object(&mut heap, key),
                    Term::small(key).unwrap(),
                    1,
                    false,
                );
                assert_eq!(model.insert(key), matches!(result, InsertResult::Inserted));
            } else {
                let removed = tree.linkout(Term::small(key).unwrap(), 1);
                assert_eq!(model.remove(&key), removed.is_some());
            }
            assert!(Node::validate(&tree), "round {round}");
            if round % 50 == 0 {
                let expected: Vec<_> = model.iter().copied().collect();
                assert_eq!(keys(&tree), expected);
                assert_eq!(tree.count(), model.len());
                // Callers range-check the slot against the item count first (db_slot_tree_common).
                for _ in 0..20 {
                    if expected.is_empty() {
                        break;
                    }
                    let slot = (rng.next() as usize % expected.len()) + 1;
                    match tree.slot_search(slot) {
                        SlotSearch::Found(found) => {
                            assert_eq!(found.key(1).as_small(), Some(expected[slot - 1]));
                        }
                        _ => panic!("slot {slot} of {} not found", expected.len()),
                    }
                }
            }
        }
    }

    /// Splitting a tree and joining the halves again gives back the same sequence in a valid tree.
    #[test]
    fn split_and_join_round_trip() {
        let _registration = arinsal_vm::nif_test_support::register_ets_test_thread();
        let mut heap = VecHeap::new();
        for size in [2_i64, 3, 10, 100, 777] {
            let mut tree = TreeRoot::new();
            for key in 0..size {
                tree.insert(object(&mut heap, key), 1);
            }
            let (left, right, split_key) = tree.split_for_catree(1);
            assert!(Node::validate(&left) && Node::validate(&right));
            let split = split_key.as_small().unwrap();
            assert!(keys(&left).iter().all(|&key| key < split));
            assert_eq!(keys(&right).first().copied(), Some(split));
            assert_eq!(keys(&left).len() + keys(&right).len(), size as usize);
            let joined = TreeRoot::join_ordered(left, right);
            assert!(Node::validate(&joined));
            assert_eq!(keys(&joined), (0..size).collect::<Vec<_>>());
        }
        // Unbalanced halves exercise the descent of `join_trees`.
        let mut small = TreeRoot::new();
        let mut big = TreeRoot::new();
        for key in 0..3 {
            small.insert(object(&mut heap, key), 1);
        }
        for key in 3..500 {
            big.insert(object(&mut heap, key), 1);
        }
        let joined = TreeRoot::join_ordered(small, big);
        assert!(Node::validate(&joined));
        assert_eq!(keys(&joined), (0..500).collect::<Vec<_>>());
        let mut left = TreeRoot::new();
        let mut right = TreeRoot::new();
        for key in 0..500 {
            left.insert(object(&mut heap, key), 1);
        }
        for key in 500..503 {
            right.insert(object(&mut heap, key), 1);
        }
        let joined = TreeRoot::join_ordered(left, right);
        assert!(Node::validate(&joined));
        assert_eq!(keys(&joined), (0..503).collect::<Vec<_>>());
    }
}
