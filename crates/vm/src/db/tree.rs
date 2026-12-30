//! Port of erts/emulator/beam/erl_db_tree.c.

use super::{EtsError, StoredTerm, Term, TreeDbTerm, cmp};
use crate::db::NITEMS_COUNTER_ID;
pub(super) use crate::db::dbterm::InsertResult;
use crate::db::dbterm::db_free_term;
use crate::db::dbterm::{
    DbTreeStack, Link, SlotSearch, StackStorage, TreeDbHandle, put_dbterm_tree, slot_search,
    tree_linkout, tree_put,
};
use crate::db::flxctr::FlxCtr;
use std::cell::UnsafeCell;
use std::sync::atomic::AtomicUsize;

/// The root of an AVL tree of `TreeDbTerm` blocks (`DbTableTree.root`) with the item count and
/// the static slot stack (`DbTableTree.static_stack`) the `ets:slot/2` walk keeps between calls.
// Port of erts/emulator/beam/erl_db_tree.h (DbTableTree), OTP-29.1.1.
#[repr(C)]
pub(super) struct TreeRoot {
    pub(super) root: Link,
    deletion: usize,
    pub(super) is_stack_busy: AtomicUsize,
    pub(super) static_stack: UnsafeCell<DbTreeStack>,
}

impl TreeRoot {
    /// An empty tree table; its centralized counters hold the item count and the object memory
    /// (`erts_flxctr_init(.., 0, 2, ..)` of `ets:new/2`, a tree table is never decentralized).
    // Port of erts/emulator/beam/erl_db_tree.c (db_create_tree), OTP-29.1.1.
    pub(super) fn new(counters: &FlxCtr) -> Self {
        Self {
            root: None,
            deletion: 0,
            is_stack_busy: AtomicUsize::new(0),
            static_stack: UnsafeCell::new(DbTreeStack::create_static(counters)),
        }
    }

    /// The tree's root link.
    pub(super) fn link(&self) -> &Link {
        &self.root
    }

    /// `NITEMS` of a plain tree table. CA-tree base nodes do not keep it.
    pub(super) fn count(counters: &FlxCtr) -> usize {
        counters.read_centralized(NITEMS_COUNTER_ID) as usize
    }

    /// Reset the table's static stack under the exclusive write lock.
    // Port of erts/emulator/beam/erl_db_tree.c (reset_static_stack), OTP-29.1.1.
    #[inline]
    fn reset_static_stack(&mut self) {
        self.static_stack.get_mut().reset();
        *self.is_stack_busy.get_mut() = 0;
    }

    /// Run the ordered mutation traversal with the table's static stack.
    // Port of erts/emulator/beam/erl_db_tree.c (db_select_delete_tree, db_select_replace_tree),
    // OTP-29.1.1.
    pub(super) fn traverse_modify(
        &mut self,
        counters: &FlxCtr,
        keypos: usize,
        operation: super::SelectModify,
        (bound, after, upper): (Option<Term>, Option<Term>, Option<Term>),
        evaluate: impl FnMut(
            &StoredTerm,
        ) -> Result<Option<crate::db::catree::SelectModifyAction>, EtsError>,
    ) -> Result<super::TreeModifyEnd, EtsError> {
        *self.is_stack_busy.get_mut() = 0;
        let stack = self.static_stack.get_mut();
        stack.reset();
        let mut end = super::TreeModifyEnd::new(bound.is_some());
        let result = crate::db::dbterm::raw_select::traverse_modify(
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

    // Port of erts/emulator/beam/erl_db_tree.c (db_free_table_continue_tree,
    // do_free_tree_continue), OTP-29.1.1.
    pub(super) fn free_table_continue(&mut self, counters: &FlxCtr, reds: &mut isize) {
        *self.is_stack_busy.get_mut() = 0;
        let stack = self.static_stack.get_mut();
        stack.free_table_continue(&mut self.root, &mut self.deletion, counters, reds);
        if *reds >= 0 {
            stack.free_static(counters);
        }
    }

    // Port of erts/emulator/beam/erl_db_tree.c (db_delete_all_objects_tree), OTP-29.1.1.
    pub(super) fn delete_all_objects_continue(&mut self, counters: &FlxCtr, reds: &mut isize) {
        self.free_table_continue(counters, reds);
        if *reds >= 0 {
            *self.static_stack.get_mut() = DbTreeStack::create_static(counters);
            *self.is_stack_busy.get_mut() = 0;
            self.deletion = 0;
            counters.reset(NITEMS_COUNTER_ID);
        }
    }

    /// Port of erts/emulator/beam/erl_db_tree.c (db_put_dbterm_tree_common), OTP-29.1.1.
    pub(super) fn insert(&mut self, counters: &FlxCtr, object: TreeDbTerm, keypos: usize) {
        let key = object.key(keypos);
        self.insert_with_key(counters, object, key, keypos, false);
    }

    /// Insert or replace using the key already read by the caller. `key_clash_fail` ports
    /// `insert_new`'s single-path check.
    // Port of erts/emulator/beam/erl_db_tree.c (db_put_dbterm_tree_common), OTP-29.1.1.
    pub(super) fn insert_with_key(
        &mut self,
        counters: &FlxCtr,
        object: TreeDbTerm,
        key: Term,
        keypos: usize,
        key_clash_fail: bool,
    ) -> InsertResult {
        self.reset_static_stack();
        let result = put_dbterm_tree(
            counters,
            &mut self.root,
            object,
            key,
            keypos,
            key_clash_fail,
        );
        if result == InsertResult::Inserted {
            counters.add(NITEMS_COUNTER_ID, 1);
        }
        result
    }

    /// Store the source object `term` under `key` in place, as `db_put_tree_common` does: an
    /// equal key's block is reused (`replace_dbterm`), a new key gets a new block.
    // Port of erts/emulator/beam/erl_db_tree.c (db_put_tree_common), OTP-29.1.1.
    pub(super) fn put_term(
        &mut self,
        counters: &FlxCtr,
        term: Term,
        key: Term,
        keypos: usize,
        compressed: bool,
        key_clash_fail: bool,
    ) -> InsertResult {
        self.reset_static_stack();
        put_tree_term(
            counters,
            &mut self.root,
            term,
            key,
            keypos,
            compressed,
            key_clash_fail,
        )
    }

    /// Locate the update slot in the root protected by the table write lock.
    // Port of erts/emulator/beam/erl_db_tree.c (db_lookup_dbterm_tree), OTP-29.1.1.
    pub(super) fn db_lookup_dbterm<'a, H: arinsal_term::HeapAlloc>(
        &'a mut self,
        counters: &'a FlxCtr,
        key: Term,
        default: Option<Term>,
        tb: &super::DbTable,
        heap: &mut H,
    ) -> Result<Option<TreeDbHandle<'a>>, EtsError> {
        TreeDbHandle::lookup(
            &mut self.root,
            key,
            default,
            tb,
            counters,
            self.static_stack.get_mut(),
            heap,
        )
    }

    /// Unlink the object with `key` for which `matches` holds, and return it.
    // Port of erts/emulator/beam/erl_db_tree.c (linkout_tree / linkout_object_tree),
    // OTP-29.1.1.
    pub(super) fn linkout_matching(
        &mut self,
        counters: &FlxCtr,
        key: Term,
        keypos: usize,
        mut matches: impl FnMut(&StoredTerm) -> bool,
    ) -> Option<TreeDbTerm> {
        let removed = tree_linkout(&mut self.root, key, keypos, &mut matches)?;
        self.reset_static_stack();
        counters.add(NITEMS_COUNTER_ID, -1);
        Some(removed)
    }

    /// Remove by key and free the object (`db_erase_tree_common`'s `free_term`).
    pub(super) fn remove_matching(
        &mut self,
        counters: &FlxCtr,
        key: Term,
        keypos: usize,
        matches: impl FnMut(&StoredTerm) -> bool,
    ) -> bool {
        match self.linkout_matching(counters, key, keypos, matches) {
            Some(removed) => {
                db_free_term(counters, removed);
                true
            }
            None => false,
        }
    }

    /// Find an edge object while saving the path to its slot when the stack is available.
    // Port of erts/emulator/beam/erl_db_tree.c (db_first_tree_common, db_last_tree_common),
    // OTP-29.1.1.
    pub(super) fn edge(&self, counters: &FlxCtr, last: bool) -> Option<&StoredTerm> {
        let Some(mut stack) = self.get_static_stack(counters) else {
            return Node::edge(&self.root, last);
        };
        stack.reset();
        if last {
            if stack.push_right_spine(&self.root) {
                stack.set_slot(Self::count(counters));
            }
        } else if stack.push_left_spine(&self.root) {
            stack.set_slot(1);
        }
        stack.top(&self.root).map(|node| &node.data)
    }

    // Port of erts/emulator/beam/erl_db_tree.c (find_node, cmp_key_eq), OTP-29.1.1.
    pub(super) fn get(&self, counters: &FlxCtr, key: Term, keypos: usize) -> Option<&StoredTerm> {
        if self.has_cached_stack() {
            return self.get_with_stack(counters, key, keypos);
        }
        Node::get(&self.root, key, keypos)
    }

    #[inline(never)]
    fn get_with_stack(&self, counters: &FlxCtr, key: Term, keypos: usize) -> Option<&StoredTerm> {
        let stack = self.get_static_stack(counters);
        let top = stack.as_ref().and_then(|stack| stack.top(&self.root));
        let found = top.filter(|node| {
            let obj_key = node.key(keypos);
            key == obj_key || cmp(key, obj_key) == 0
        });
        let found = found
            .map(|node| &node.data)
            .or_else(|| Node::get(&self.root, key, keypos));
        if let Some(stack) = stack {
            stack.release();
        }
        found
    }

    /// Port of erts/emulator/beam/erl_db_tree.c (slot_search), OTP-29.1.1; `slot` counts from 1.
    pub(super) fn slot_search(&self, counters: &FlxCtr, slot: usize) -> SlotSearch<'_> {
        let mut stack = self.get_any_stack(counters);
        slot_search(&self.root, slot, &mut stack)
    }

    /// Find the adjacent object using the table's reusable stack.
    // Port of erts/emulator/beam/erl_db_tree.c:97 (get_any_stack), :647 (db_next_tree_common),
    // and :724 (db_prev_tree_common), OTP-29.1.1.
    pub(super) fn find_next_prev(
        &self,
        counters: &FlxCtr,
        key: Term,
        reverse: bool,
        keypos: usize,
    ) -> Option<&StoredTerm> {
        let mut stack = self.get_any_stack(counters);
        self.find_next_prev_with_stack(key, reverse, keypos, &mut *stack)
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
        let node = if reverse {
            stack.find_prev(&self.root, key, keypos)
        } else {
            stack.find_next(&self.root, key, keypos)
        }?;
        Some(&node.data)
    }
}

// Port of erts/emulator/beam/erl_db_tree.c (db_put_tree_common), OTP-29.1.1.
pub(super) fn put_tree_term(
    counters: &FlxCtr,
    root: &mut Link,
    term: Term,
    key: Term,
    keypos: usize,
    compressed: bool,
    key_clash_fail: bool,
) -> InsertResult {
    tree_put(root, key, keypos, key_clash_fail, |old| match old {
        Some(old) => {
            StoredTerm::replace_from_input(counters, old, term, compressed, keypos);
            None
        }
        None => {
            counters.add(NITEMS_COUNTER_ID, 1);
            Some(StoredTerm::copy_for_table(
                Some(counters),
                term,
                compressed,
                keypos,
            ))
        }
    })
}

/// Read access to an AVL tree of `TreeDbTerm` blocks.
pub(super) struct Node;

impl Node {
    /// Port of erts/emulator/beam/erl_db_tree.c (find_node), OTP-29.1.1.
    #[inline(always)]
    pub(super) fn get(root: &Link, key: Term, keypos: usize) -> Option<&StoredTerm> {
        let mut node = root.as_deref()?;
        if key.tagged_word() & 15 == 15 {
            let key_i64 = key.tagged_word() as i64;
            loop {
                let obj_key = node.key(keypos);
                if obj_key.tagged_word() & 15 == 15 {
                    let obj_i64 = obj_key.tagged_word() as i64;
                    if key_i64 == obj_i64 {
                        return Some(node);
                    }
                    node = if key_i64 < obj_i64 {
                        node.prefix.left.as_deref()?
                    } else {
                        node.prefix.right.as_deref()?
                    };
                } else {
                    let res = arinsal_term::cmp_compound(key, obj_key, false, false);
                    if res == 0 {
                        return Some(node);
                    }
                    node = if res < 0 {
                        node.prefix.left.as_deref()?
                    } else {
                        node.prefix.right.as_deref()?
                    };
                }
            }
        }
        if let Some(key_atom) = key.as_atom() {
            loop {
                let obj_key = node.key(keypos);
                if key == obj_key {
                    return Some(node);
                }
                let res = if let Some(obj_atom) = obj_key.as_atom() {
                    arinsal_term::global_atoms().cmp_atoms(key_atom, obj_atom)
                } else {
                    arinsal_term::cmp_compound(key, obj_key, false, false)
                };
                node = if res < 0 {
                    node.prefix.left.as_deref()?
                } else {
                    node.prefix.right.as_deref()?
                };
            }
        }
        loop {
            let res = cmp(key, node.key(keypos));
            if res == 0 {
                return Some(node);
            }
            node = if res < 0 {
                node.prefix.left.as_deref()?
            } else {
                node.prefix.right.as_deref()?
            };
        }
    }

    /// The first or last object in key order.
    // Port of erts/emulator/beam/erl_db_tree.c (db_first_tree_common / db_last_tree_common),
    // OTP-29.1.1.
    pub(super) fn edge(root: &Link, last: bool) -> Option<&StoredTerm> {
        let mut node = root.as_deref()?;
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

    /// Traverse a range with `DbTreeStack`, as `traverse_forward` and `traverse_backwards` do.
    // Port of erts/emulator/beam/erl_db_tree.c (`traverse_forward`, `traverse_backwards`,
    // `find_next`, `find_prev`), OTP-29.1.1.
    pub(super) fn scan_with_stack<F>(
        root: &TreeRoot,
        counters: &FlxCtr,
        reverse: bool,
        (after, partial): (Option<Term>, Option<Term>),
        keypos: usize,
        visit: &mut F,
    ) -> Result<bool, EtsError>
    where
        F: FnMut(&StoredTerm) -> Result<bool, EtsError>,
    {
        let mut last_key = after;
        let mut stack = root.get_any_stack(counters);
        stack.reset();
        Self::scan_with_stack_using(
            root.link(),
            &mut *stack,
            reverse,
            (&mut last_key, partial),
            keypos,
            visit,
        )
    }

    pub(super) fn scan_with_stack_using<S: StackStorage, F>(
        root: &Link,
        stack: &mut DbTreeStack<S>,
        reverse: bool,
        (last_key, partial): (&mut Option<Term>, Option<Term>),
        keypos: usize,
        visit: &mut F,
    ) -> Result<bool, EtsError>
    where
        F: FnMut(&StoredTerm) -> Result<bool, EtsError>,
    {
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
    pub(super) fn validate(root: &Link) -> bool {
        Self::validate_links(root).is_some()
    }

    /// The number of objects when the balance factors are right.
    #[cfg(test)]
    fn validate_links(root: &Link) -> Option<usize> {
        fn check(node: &Link) -> Option<(i32, usize)> {
            let Some(node) = node else {
                return Some((0, 0));
            };
            let (lh, ls) = check(&node.prefix.left)?;
            let (rh, rs) = check(&node.prefix.right)?;
            (node.prefix.balance == rh - lh && (lh - rh).abs() <= 1)
                .then_some((1 + lh.max(rh), 1 + ls + rs))
        }
        check(root).map(|(_, count)| count)
    }
}

// The `db_tree` entries of `tb->common.meth`; an ordered set is never fine-locked, so every
// change holds the exclusive table lock.
use crate::db::{
    DbUpdateHandle, DbUpdateU, LockedHeap, TREE_DBTERM_OFFSET, TableGuard, TableReadGuard, dbterm,
    key_of,
};
use arinsal_term::{ProcessHeapHandle, TermBuilder, atoms, copy_term};

// Port of erts/emulator/beam/erl_db_tree.c (db_first_tree, db_first_tree_common), OTP-29.1.1.
pub(super) fn db_first_tree(
    tb: &TableReadGuard<'_>,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Option<Term>, EtsError> {
    let keypos = tb.keypos();
    Ok(tb
        .tree()
        .edge(&tb.common().counters, false)
        .map(|object| copy_term(object.key(keypos), ret)))
}

// Port of erts/emulator/beam/erl_db_tree.c (db_last_tree, db_last_tree_common), OTP-29.1.1.
pub(super) fn db_last_tree(
    tb: &TableReadGuard<'_>,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Option<Term>, EtsError> {
    let keypos = tb.keypos();
    Ok(tb
        .tree()
        .edge(&tb.common().counters, true)
        .map(|object| copy_term(object.key(keypos), ret)))
}

/// What `func` makes of the object behind `key`, or before it with `reverse`; `None` at the end.
// Port of erts/emulator/beam/erl_db_tree.c (db_next_tree_common, db_prev_tree_common),
// OTP-29.1.1.
fn db_next_prev_tree_common<R>(
    tb: &TableReadGuard<'_>,
    key: Term,
    reverse: bool,
    func: impl FnOnce(&StoredTerm) -> R,
) -> Result<Option<R>, EtsError> {
    if key == Term::atom(atoms::EOT) {
        return Err(EtsError::BadArg);
    }
    Ok(tb
        .tree()
        .find_next_prev(&tb.common().counters, key, reverse, tb.keypos())
        .map(func))
}

// Port of erts/emulator/beam/erl_db_tree.c (db_next_tree), OTP-29.1.1.
pub(super) fn db_next_tree(
    tb: &TableReadGuard<'_>,
    key: Term,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Option<Term>, EtsError> {
    db_next_prev_tree_common(tb, key, false, |object| {
        copy_term(object.key(tb.keypos()), ret)
    })
}

// Port of erts/emulator/beam/erl_db_tree.c (db_prev_tree), OTP-29.1.1.
pub(super) fn db_prev_tree(
    tb: &TableReadGuard<'_>,
    key: Term,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Option<Term>, EtsError> {
    db_next_prev_tree_common(tb, key, true, |object| {
        copy_term(object.key(tb.keypos()), ret)
    })
}

// Port of erts/emulator/beam/erl_db_tree.c (db_put_tree, db_put_tree_common), OTP-29.1.1.
pub(super) fn db_put_tree(
    tb: &mut TableGuard<'_>,
    obj: Term,
    key_clash_fail: bool,
    _consumed_reds_p: &mut isize,
) -> Result<bool, EtsError> {
    let tb = tb.write_guard();
    let counters = &tb.common().counters;
    let keypos = tb.keypos();
    let key = dbterm::getkey(obj, keypos);
    let compressed = tb.db_table().is_compressed();
    let result = tb
        .tree_mut()
        .put_term(counters, obj, key, keypos, compressed, key_clash_fail);
    Ok(!matches!(result, InsertResult::Exists))
}

/// One tree root of `db_print`: without `TREE_DEBUG` erts prints the object count only.
// Port of erts/emulator/beam/erl_db_tree.c (db_print_tree_common), OTP-29.1.1.
pub(super) fn db_print_tree_common(
    to: &mut dyn std::io::Write,
    _show: bool,
    tb: &TableReadGuard<'_>,
) {
    let elements = tb.counters().read_approx(NITEMS_COUNTER_ID);
    crate::erl_printf::erts_println!(to, "Ordered set (AVL tree), Elements: {}", elements as i32);
}

/// `db_print` of `db_tree`.
// Port of erts/emulator/beam/erl_db_tree.c (db_print_tree), OTP-29.1.1.
pub(super) fn db_print_tree(to: &mut dyn std::io::Write, show: bool, tb: &TableReadGuard<'_>) {
    db_print_tree_common(to, show, tb);
}

/// `db_lookup_dbterm` of `db_tree`: the update slot in the root under the table write lock.
// Port of erts/emulator/beam/erl_db_tree.c (db_lookup_dbterm_tree), OTP-29.1.1.
pub(super) fn db_lookup_dbterm_tree<'h, 'o>(
    tb: &'h mut TableGuard<'_>,
    key: Term,
    obj: Option<Term>,
    heap: &mut crate::ProcessHeap,
    handle: &'o mut std::mem::MaybeUninit<DbUpdateHandle<'h>>,
) -> Result<Option<&'o mut DbUpdateHandle<'h>>, EtsError> {
    let tb = tb.write_guard();
    let counters = &tb.common().counters;
    let table = tb.db_table();
    Ok(tb
        .tree_mut()
        .db_lookup_dbterm(counters, key, obj, table, heap)?
        .map(|mut found| {
            handle.write(DbUpdateHandle {
                tb: table,
                update: crate::db::DbUpdateTerm::new(found.dbterm()),
                u: DbUpdateU::Tree(found),
            })
        }))
}

/// `db_finalize_dbterm` of `db_tree`.
// Port of erts/emulator/beam/erl_db_tree.c (db_finalize_dbterm_tree), OTP-29.1.1.
pub(super) fn db_finalize_dbterm_tree(ok: bool, handle: &mut DbUpdateHandle<'_>) {
    let DbUpdateHandle { tb, update, u } = handle;
    let DbUpdateU::Tree(tree) = u else {
        unreachable!("db_tree method on a tree table handle")
    };
    tree.db_finalize_dbterm(update, ok, tb)
}

// Port of erts/emulator/beam/erl_db_tree.c (db_get_tree, db_get_tree_common), OTP-29.1.1.
pub(super) fn db_get_tree(tb: &TableReadGuard<'_>, key: Term, ret: LockedHeap<'_>) -> Term {
    let keypos = tb.keypos();
    match tb.tree().get(&tb.common().counters, key, keypos) {
        Some(object) => object.look_up(keypos, TREE_DBTERM_OFFSET, ret),
        None => Term::NIL,
    }
}

// Port of erts/emulator/beam/erl_db_tree.c (db_get_element_tree, db_get_element_tree_common),
// OTP-29.1.1.
pub(super) fn db_get_element_tree(
    tb: &TableReadGuard<'_>,
    key: Term,
    ndex: usize,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    debug_assert!(ndex >= 1);
    tb.tree()
        .get(&tb.common().counters, key, tb.keypos())
        .ok_or(EtsError::BadArgCause(arinsal_term::atoms::BADKEY))?
        .copy_element_out(ndex - 1, TREE_DBTERM_OFFSET, ret)
}

// Port of erts/emulator/beam/erl_db_tree.c (db_member_tree, db_member_tree_common),
// OTP-29.1.1.
pub(super) fn db_member_tree(tb: &TableReadGuard<'_>, key: Term) -> bool {
    tb.tree()
        .get(&tb.common().counters, key, tb.keypos())
        .is_some()
}

// Port of erts/emulator/beam/erl_db_tree.c (db_erase_tree, db_erase_tree_common), OTP-29.1.1.
pub(super) fn db_erase_tree(tb: &mut TableGuard<'_>, key: Term) {
    let tb = tb.write_guard();
    let counters = &tb.common().counters;
    let keypos = tb.keypos();
    tb.tree_mut()
        .remove_matching(counters, key, keypos, |_| true);
}

// Port of erts/emulator/beam/erl_db_tree.c (db_erase_object_tree,
// db_erase_object_tree_common), OTP-29.1.1.
pub(super) fn db_erase_object_tree(tb: &mut TableGuard<'_>, object: Term) -> Result<(), EtsError> {
    let tb = tb.write_guard();
    let counters = &tb.common().counters;
    let keypos = tb.keypos();
    let key = key_of(object, keypos)?;
    tb.tree_mut()
        .remove_matching(counters, key, keypos, |found| {
            found.exact_eq_input(object, keypos, TREE_DBTERM_OFFSET)
        });
    Ok(())
}

// Port of erts/emulator/beam/erl_db_tree.c (db_slot_tree, db_slot_tree_common), OTP-29.1.1.
pub(super) fn db_slot_tree(
    tb: &TableReadGuard<'_>,
    slot: usize,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Option<Term>, EtsError> {
    let counters = &tb.common().counters;
    if slot > TreeRoot::count(counters) {
        return Err(EtsError::BadArg);
    }
    if slot == TreeRoot::count(counters) {
        return Ok(None);
    }
    match tb.tree().slot_search(counters, slot + 1) {
        dbterm::SlotSearch::Found(object) => {
            let object = object.copy_out(tb.keypos(), TREE_DBTERM_OFFSET, ret)?;
            Ok(Some(TermBuilder::new(ret).list_from_iter([object])))
        }
        dbterm::SlotSearch::EndOfTable => Ok(None),
        dbterm::SlotSearch::Out => Err(EtsError::BadArg),
    }
}

// Port of erts/emulator/beam/erl_db_tree.c (db_take_tree, db_take_tree_common), OTP-29.1.1.
pub(super) fn db_take_tree(
    tb: &mut TableGuard<'_>,
    key: Term,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    let tb = tb.write_guard();
    let counters = &tb.common().counters;
    let keypos = tb.keypos();
    let Some(this) = tb
        .tree_mut()
        .linkout_matching(counters, key, keypos, |_| true)
    else {
        return Ok(Term::NIL);
    };
    let copied = this.copy_cons(keypos, TREE_DBTERM_OFFSET, ret);
    db_free_term(counters, this);
    if copied.is_non_value() {
        return Err(EtsError::BadArg);
    }
    Ok(copied)
}

// Port of erts/emulator/beam/erl_db_tree.c
// (db_delete_all_objects_get_nitems_from_holder_tree), OTP-29.1.1.
pub(super) fn db_delete_all_objects_get_nitems_from_holder_tree(
    nitems_holder: Term,
    _ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    Ok(nitems_holder)
}

// Port of erts/emulator/beam/erl_db_tree.c (db_get_binary_info_tree), OTP-29.1.1.
pub(super) fn db_get_binary_info_tree(
    tb: &TableReadGuard<'_>,
    key: Term,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    let binaries = match tb.tree().get(&tb.common().counters, key, tb.keypos()) {
        Some(object) => object.refc_binaries(ret),
        None => Vec::new(),
    };
    Ok(TermBuilder::new(ret).list_from_iter(binaries))
}

// Port of erts/emulator/beam/erl_db_tree.c (db_copy_key_and_object_tree), OTP-29.1.1.
pub(super) fn db_copy_key_and_object_tree<H: arinsal_term::HeapWithOffHeap>(
    keypos: usize,
    object: &StoredTerm,
    ret: &mut H,
) -> Result<Term, EtsError> {
    let key = copy_term(object.key(keypos), ret);
    let list = object.copy_cons(keypos, TREE_DBTERM_OFFSET, ret);
    if list.is_non_value() {
        return Err(EtsError::BadArg);
    }
    Ok(TermBuilder::new(ret).tuple2(key, list))
}

// Port of erts/emulator/beam/erl_db_tree.c (db_first_lookup_tree), OTP-29.1.1.
pub(super) fn db_first_lookup_tree(
    tb: &TableReadGuard<'_>,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    tb.tree()
        .edge(&tb.common().counters, false)
        .map_or(Ok(Term::atom(atoms::EOT)), |object| {
            db_copy_key_and_object_tree(tb.keypos(), object, ret)
        })
}

// Port of erts/emulator/beam/erl_db_tree.c (db_last_lookup_tree), OTP-29.1.1.
pub(super) fn db_last_lookup_tree(
    tb: &TableReadGuard<'_>,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    tb.tree()
        .edge(&tb.common().counters, true)
        .map_or(Ok(Term::atom(atoms::EOT)), |object| {
            db_copy_key_and_object_tree(tb.keypos(), object, ret)
        })
}

// Port of erts/emulator/beam/erl_db_tree.c (db_next_lookup_tree), OTP-29.1.1.
pub(super) fn db_next_lookup_tree(
    tb: &TableReadGuard<'_>,
    key: Term,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    db_next_prev_tree_common(tb, key, false, |object| {
        db_copy_key_and_object_tree(tb.keypos(), object, ret)
    })?
    .unwrap_or(Ok(Term::atom(atoms::EOT)))
}

// Port of erts/emulator/beam/erl_db_tree.c (db_prev_lookup_tree), OTP-29.1.1.
pub(super) fn db_prev_lookup_tree(
    tb: &TableReadGuard<'_>,
    key: Term,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    db_next_prev_tree_common(tb, key, true, |object| {
        db_copy_key_and_object_tree(tb.keypos(), object, ret)
    })?
    .unwrap_or(Ok(Term::atom(atoms::EOT)))
}

// Port of erts/emulator/beam/erl_db_tree.c (db_put_dbterm_tree), OTP-29.1.1.
pub(super) fn db_put_dbterm_tree(
    tb: &mut crate::db::TableWriteGuard<'_>,
    obj: crate::db::PreparedObject,
) -> usize {
    let counters = &tb.common().counters;
    let keypos = tb.keypos();
    tb.tree_mut()
        .insert(counters, obj.stored.tree_object(), keypos);
    0
}

// Port of erts/emulator/beam/erl_db_tree.c (db_foreach_offheap_tree), OTP-29.1.1.
pub(super) fn db_foreach_offheap_tree(tb: &TableReadGuard<'_>, func: &mut dyn FnMut(usize)) {
    db_foreach_offheap_tree_common(tb.tree().link(), func);
}

// Port of erts/emulator/beam/erl_db_tree.c (do_db_tree_foreach_offheap), OTP-29.1.1.
pub(super) fn db_foreach_offheap_tree_common(root: &Link, func: &mut dyn FnMut(usize)) {
    if let Some(node) = root.as_deref() {
        db_foreach_offheap_tree_common(&node.prefix.left, func);
        func(node.data.first_oh());
        db_foreach_offheap_tree_common(&node.prefix.right, func);
    }
}

// Port of erts/emulator/beam/erl_db_tree.c (db_free_empty_table_tree), OTP-29.1.1.
pub(super) fn db_free_empty_table_tree(tb: &mut crate::db::TableWriteGuard<'_>) {
    debug_assert!(tb.tree().root.is_none());
    loop {
        let mut reds = isize::MAX;
        db_free_table_continue_tree(tb, &mut reds);
        if reds >= 0 {
            break;
        }
    }
}

// Port of erts/emulator/beam/erl_db_tree.c (db_free_table_continue_tree), OTP-29.1.1.
pub(super) fn db_free_table_continue_tree(
    tb: &mut crate::db::TableWriteGuard<'_>,
    reds: &mut isize,
) {
    let counters = &tb.common().counters;
    tb.tree_mut().free_table_continue(counters, reds);
    if *reds >= 0 {
        crate::db::debug_assert_table_memory(tb, &[0, crate::db::raw::SIZEOF_DB_FIXATION]);
    }
}

// Port of erts/emulator/beam/erl_db_tree.c (db_delete_all_objects_tree), OTP-29.1.1.
pub(super) fn db_delete_all_objects_tree(
    tb: &mut crate::db::TableWriteGuard<'_>,
    reds: &mut isize,
    nitems_holder_wb: Option<(&mut ProcessHeapHandle<'_>, &mut Term)>,
) {
    let counters = &tb.common().counters;
    if let Some((p, holder)) = nitems_holder_wb {
        *holder = TermBuilder::new(p).int_from_i128(TreeRoot::count(counters) as i128);
    }
    tb.tree_mut().delete_all_objects_continue(counters, reds);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::dbterm::{join_trees, split_tree};
    use arinsal_term::{TermBuilder, VecHeap};
    use similar_asserts::assert_eq;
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
        let tuple =
            TermBuilder::new(heap).tuple2(Term::small(key).unwrap(), Term::small(key * 2).unwrap());
        StoredTerm::copy_for_table::<crate::db::TreePrefix>(None, tuple, false, 1)
    }

    fn keys(root: &Link) -> Vec<i64> {
        let mut keys = Vec::new();
        let mut pending = Vec::new();
        let mut current = root.as_deref();
        loop {
            while let Some(node) = current {
                pending.push(node);
                current = node.prefix.left.as_deref();
            }
            let Some(node) = pending.pop() else { break };
            keys.push(node.key(1).as_small().unwrap());
            current = node.prefix.right.as_deref();
        }
        keys
    }

    /// Random inserts, replacements and deletes keep the AVL invariants, the item count and
    /// the in-order sequence, and `slot_search` agrees with the sequence from any stack state.
    #[test]
    fn avl_operations_match_a_sorted_set() {
        crate::nif_test_support::run_on_normal_scheduler(|| {
            let mut heap = VecHeap::new();
            let mut rng = Lcg(7);
            let counters = FlxCtr::new(false);
            let mut tree = TreeRoot::new(&counters);
            let mut model = BTreeSet::new();
            for round in 0..4000 {
                let key = (rng.next() % 600) as i64;
                if !rng.next().is_multiple_of(3) {
                    let result = tree.insert_with_key(
                        &counters,
                        object(&mut heap, key),
                        Term::small(key).unwrap(),
                        1,
                        false,
                    );
                    assert_eq!(model.insert(key), matches!(result, InsertResult::Inserted));
                } else {
                    let removed =
                        tree.remove_matching(&counters, Term::small(key).unwrap(), 1, |_| true);
                    assert_eq!(model.remove(&key), removed);
                }
                assert!(Node::validate(&tree.root), "round {round}");
                if round % 50 == 0 {
                    let expected: Vec<_> = model.iter().copied().collect();
                    assert_eq!(keys(&tree.root), expected);
                    assert_eq!(TreeRoot::count(&counters), model.len());
                    // Callers range-check the slot against the item count first (db_slot_tree_common).
                    for _ in 0..20 {
                        if expected.is_empty() {
                            break;
                        }
                        let slot = (rng.next() as usize % expected.len()) + 1;
                        match tree.slot_search(&counters, slot) {
                            SlotSearch::Found(found) => {
                                assert_eq!(found.key(1).as_small(), Some(expected[slot - 1]));
                            }
                            _ => panic!("slot {slot} of {} not found", expected.len()),
                        }
                    }
                }
            }
        });
    }

    /// Splitting a tree and joining the halves again gives back the same sequence in a valid tree.
    #[test]
    fn split_and_join_round_trip() {
        crate::nif_test_support::run_on_normal_scheduler(|| {
            let mut heap = VecHeap::new();
            for size in [2_i64, 3, 10, 100, 777] {
                let counters = FlxCtr::new(false);
                let mut tree = TreeRoot::new(&counters);
                for key in 0..size {
                    tree.insert(&counters, object(&mut heap, key), 1);
                }
                let (left, right, split_key) = split_tree(tree.root.take().unwrap(), 1);
                assert!(Node::validate(&left) && Node::validate(&right));
                let split = split_key.as_small().unwrap();
                assert!(keys(&left).iter().all(|&key| key < split));
                assert_eq!(keys(&right).first().copied(), Some(split));
                assert_eq!(keys(&left).len() + keys(&right).len(), size as usize);
                let joined = join_trees(left, right);
                assert!(Node::validate(&joined));
                assert_eq!(keys(&joined), (0..size).collect::<Vec<_>>());
            }
            // Unbalanced halves exercise the descent of `join_trees`.
            let counters_small = FlxCtr::new(false);
            let mut small = TreeRoot::new(&counters_small);
            let counters_big = FlxCtr::new(false);
            let mut big = TreeRoot::new(&counters_big);
            for key in 0..3 {
                small.insert(&counters_small, object(&mut heap, key), 1);
            }
            for key in 3..500 {
                big.insert(&counters_big, object(&mut heap, key), 1);
            }
            let joined = join_trees(small.root.take(), big.root.take());
            assert!(Node::validate(&joined));
            assert_eq!(keys(&joined), (0..500).collect::<Vec<_>>());
            let counters_left = FlxCtr::new(false);
            let mut left = TreeRoot::new(&counters_left);
            let counters_right = FlxCtr::new(false);
            let mut right = TreeRoot::new(&counters_right);
            for key in 0..500 {
                left.insert(&counters_left, object(&mut heap, key), 1);
            }
            for key in 500..503 {
                right.insert(&counters_right, object(&mut heap, key), 1);
            }
            let joined = join_trees(left.root.take(), right.root.take());
            assert!(Node::validate(&joined));
            assert_eq!(keys(&joined), (0..503).collect::<Vec<_>>());
        });
    }
}
