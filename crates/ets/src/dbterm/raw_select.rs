//! Port of erts/emulator/beam/erl_db_tree.c (traverse_backwards,
//! traverse_update_backwards, find_ptr), OTP-29.1.1.

use super::{DbTreeStack, Link, StackStorage, TreeNode, tree_linkout};
use crate::catree::SelectModifyAction;
use crate::flxctr::FlxCtr;
use crate::{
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
pub(crate) fn traverse_modify<S: StackStorage>(
    (root, stack): (&mut Link, &mut DbTreeStack<S>),
    counters: &FlxCtr,
    (keypos, operation): (usize, SelectModify),
    (bound, after, search): (Option<Term>, Option<Term>, Option<&mut Option<SavedKey>>),
    eligible: impl Fn(Term) -> bool,
    mut evaluate: impl FnMut(&StoredTerm) -> Result<Option<SelectModifyAction>, EtsError>,
    end: &mut TreeModifyEnd,
) -> Result<bool, EtsError> {
    let prev = |stack: &mut DbTreeStack<S>, root: &Link, key| {
        stack.find_prev(root, key, keypos)?;
        stack.entries.top(stack.pos)
    };
    let mut next = if let Some(key) = bound {
        find_bound(root, stack, key, keypos)
    } else if let Some(key) = after {
        prev(stack, root, key)
    } else {
        stack.find_first_eligible(root, true, keypos, eligible);
        stack.entries.top(stack.pos)
    };
    let mut removed = None;
    let mut last_key = None;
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
        drop(removed.take());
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
                counters.add(MEM_COUNTER_ID, -(old.db_size_words() as isize));
                removed = Some(old);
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
        if bound.is_none() && operation == SelectModify::Replace {
            next = prev(stack, root, key);
        }
    }
    if let (Some(search), Some(key)) = (search, last_key) {
        // The iterator releases the base lock before crossing to the next root. Keep the
        // key alive across that unlock, including when it belongs to the last removed row.
        *search = Some(SavedKey::new(key)?);
    }
    Ok(false)
}
