//! Port of erts/emulator/beam/erl_db_tree.c (traverse_backwards,
//! traverse_update_backwards, find_ptr), OTP-29.1.1.

use super::{DbTreeStack, Link, StackStorage, TreeNode, tree_linkout};
use crate::db::catree::SelectModifyAction;
use crate::db::flxctr::FlxCtr;
use crate::db::{
    EtsError, MEM_COUNTER_ID, NITEMS_COUNTER_ID, SavedKey, SelectModify, StoredTerm, TreeModifyEnd,
};
use arinsal_term::{Term, cmp};
use std::cmp::Ordering;
use std::ptr::NonNull;

// Port of erts/emulator/beam/erl_db_tree.c (find_node2), OTP-29.1.1.
fn find_bound<S: StackStorage>(
    root: &Link,
    stack: &mut DbTreeStack<S>,
    key: Term,
    keypos: usize,
) -> Option<NonNull<TreeNode>> {
    let mut link = root;
    while let Some(node) = link.as_ref() {
        stack.push(node);
        link = match cmp(key, node.key(keypos)) {
            Ordering::Less => &node.prefix.left,
            Ordering::Greater => &node.prefix.right,
            Ordering::Equal => return Some(node.ptr),
        };
    }
    None
}

// Port of erts/emulator/beam/erl_db_tree.c (find_ptr), OTP-29.1.1.
fn find_ptr<'tree, S: StackStorage>(
    root: &'tree mut Link,
    stack: &DbTreeStack<S>,
    current: NonNull<TreeNode>,
) -> &'tree mut Link {
    debug_assert_eq!(stack.entries.top(stack.pos), Some(current));
    let Some(parent) = stack.entries.top(stack.pos - 1) else {
        return root;
    };
    // SAFETY: the stack contains owner pointers from this unchanged tree. The exclusive root
    // borrow came from the table or base write lock, and neither node has an outstanding borrow.
    let parent = unsafe { &mut *parent.as_ptr() };
    if parent
        .prefix
        .left
        .as_ref()
        .is_some_and(|node| node.ptr == current)
    {
        &mut parent.prefix.left
    } else {
        debug_assert!(
            parent
                .prefix
                .right
                .as_ref()
                .is_some_and(|node| node.ptr == current)
        );
        &mut parent.prefix.right
    }
}

/// Traverse an ordered tree under its write lock. Return whether the call's traversal is done.
// Port of erts/emulator/beam/erl_db_tree.c (traverse_backwards, traverse_update_backwards,
// doit_select_delete, doit_select_replace), OTP-29.1.1.
pub(in crate::db) fn traverse_modify<S: StackStorage>(
    (root, stack): (&mut Link, &mut DbTreeStack<S>),
    counters: &FlxCtr,
    (keypos, operation): (usize, SelectModify),
    (bound, after, upper): (Option<Term>, Option<Term>, Option<Term>),
    search: Option<&mut Option<SavedKey>>,
    mut evaluate: impl FnMut(&StoredTerm) -> Result<Option<SelectModifyAction>, EtsError>,
    end: &mut TreeModifyEnd,
) -> Result<bool, EtsError> {
    let prev = |stack: &mut DbTreeStack<S>, root: &Link, key| {
        stack.find_prev(root, key, keypos)?;
        stack.entries.top(stack.pos)
    };
    // find_next_from_pb_key positions the stack at the first key above the upper
    // bound. traverse_backwards then starts at the predecessor of that key.
    let last = after.or_else(|| {
        upper.and_then(|upper| stack.find_from_partly_bound(root, upper, false, keypos))
    });
    let mut next = if let Some(key) = bound {
        find_bound(root, stack, key, keypos)
    } else if let Some(key) = last {
        prev(stack, root, key)
    } else {
        stack.push_right_spine(root);
        stack.entries.top(stack.pos)
    };
    let mut last_key = last;
    while let Some(current) = next {
        // SAFETY: this owner pointer is either the stack top or the predecessor saved before
        // linkout. AVL rebalancing changes links without relocating other row allocations.
        let node = unsafe { current.as_ref() };
        let mut key = node.key(keypos);
        next = if bound.is_none() && operation == SelectModify::Delete {
            prev(stack, root, key)
        } else {
            None
        };
        end.free_last_erased(counters);
        let Some(action) = evaluate(&node.data)? else {
            return Ok(true);
        };
        match action {
            SelectModifyAction::Keep => {}
            SelectModifyAction::Delete => {
                stack.clear();
                stack.slot = 0;
                let old = tree_linkout(root, key, keypos, &mut |_| true)
                    .expect("traversed tree node is linked");
                counters.add(NITEMS_COUNTER_ID, -1);
                end.last_erased = Some(old);
                end.changed += 1;
            }
            SelectModifyAction::Replace(mut replacement) => {
                let slot = find_ptr(root, stack, current);
                let mut old = slot.take().expect("traversed tree node is linked");
                replacement.prefix.left = old.prefix.left.take();
                replacement.prefix.right = old.prefix.right.take();
                replacement.prefix.balance = old.prefix.balance;
                let delta = replacement.db_size_words() as isize - old.db_size_words() as isize;
                key = replacement.key(keypos);
                stack.pop();
                stack.push(&replacement);
                *slot = Some(replacement);
                counters.add(MEM_COUNTER_ID, delta);
                end.changed += 1;
            }
        }
        if bound.is_some() {
            return Ok(true);
        }
        end.iterations_left -= 1;
        if end.iterations_left == 0 {
            end.resume_key = Some(SavedKey::new(key)?);
            return Ok(true);
        }
        last_key = Some(key);
        if operation == SelectModify::Replace {
            next = prev(stack, root, key);
        }
    }
    if let (Some(search), Some(key)) = (search, last_key) {
        // The next base's predecessor lookup must survive unlocking this base.
        SavedKey::save_search_key(search, key)?;
    }
    Ok(false)
}
