//! The time tree: the red-black tree of the timers too far ahead for the wheel, ordered by
//! their timeout, and the rings of same-time timers that hang off its nodes.
//!
//! Port of erts/emulator/beam/erl_hl_timer.c (the time tree and its same-time lists) and of
//! erts/emulator/beam/erl_rbtree.h (the `time_rbt_*` instance), OTP-29.1.1.

use super::raw::{self, TimerPtr};
use std::cell::Cell;

const TREE_FLAGS: usize = raw::TIME_RBT_FLAGS;
const RED: usize = raw::TIME_RBT_RED;
pub(super) const SAME_TIME: usize = raw::TIME_RBT_SAME_TIME;
pub(super) const NOT_IN_TABLE: usize = raw::TIME_RBT_NOT_IN_TABLE;

/// The `time_rbt_*` instance of `erl_rbtree.h`, with every node embedded in its timer.
pub(super) struct TimerTree {
    pub(super) root: Cell<Option<TimerPtr>>,
}

impl TimerTree {
    pub(super) fn new() -> Self {
        Self {
            root: Cell::new(None),
        }
    }

    #[cfg(test)]
    pub(super) fn root(&self) -> Option<TimerPtr> {
        self.root.get()
    }

    fn parent(node: TimerPtr) -> Option<TimerPtr> {
        let parent = node.time_parent_word() & !TREE_FLAGS;
        (parent != 0 && parent != NOT_IN_TABLE)
            .then(|| TimerPtr::from_arg(std::ptr::with_exposed_provenance_mut(parent)))
    }

    fn left(node: TimerPtr) -> Option<TimerPtr> {
        node.time_children().0
    }

    fn right(node: TimerPtr) -> Option<TimerPtr> {
        node.time_children().1
    }

    fn red(node: Option<TimerPtr>) -> bool {
        node.is_some_and(|node| node.time_parent_word() & RED != 0)
    }

    fn set_red(node: TimerPtr) {
        node.set_time_parent_word(node.time_parent_word() | RED);
    }

    fn set_black(node: TimerPtr) {
        node.set_time_parent_word(node.time_parent_word() & !RED);
    }

    fn set_parent(node: TimerPtr, parent: Option<TimerPtr>) {
        let flags = node.time_parent_word() & TREE_FLAGS;
        node.set_time_parent_word(Self::address(parent) | flags);
    }

    fn set_left(node: TimerPtr, left: Option<TimerPtr>) {
        node.set_time_children(left, Self::right(node));
    }

    fn set_right(node: TimerPtr, right: Option<TimerPtr>) {
        node.set_time_children(Self::left(node), right);
    }

    fn address(node: Option<TimerPtr>) -> usize {
        node.map_or(0, |node| node.as_arg().expose_provenance())
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_lookup_insert), OTP-29.1.1.
    pub(super) fn lookup_insert(&self, node: TimerPtr) -> Option<TimerPtr> {
        node.set_time_parent_word(0);
        node.set_time_children(None, None);
        node.set_time_same_time(None);
        let key = node.hl_timeout();
        let mut parent = None;
        let mut cursor = self.root.get();
        while let Some(current) = cursor {
            parent = Some(current);
            match key.cmp(&current.hl_timeout()) {
                std::cmp::Ordering::Less => cursor = Self::left(current),
                std::cmp::Ordering::Greater => cursor = Self::right(current),
                std::cmp::Ordering::Equal => return Some(current),
            }
        }

        if let Some(parent) = parent {
            Self::set_parent(node, Some(parent));
            Self::set_red(node);
            if key < parent.hl_timeout() {
                Self::set_left(parent, Some(node));
            } else {
                Self::set_right(parent, Some(node));
            }
            self.insert_fixup(node);
        } else {
            Self::set_black(node);
            self.root.set(Some(node));
        }
        None
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_left_rotate__), OTP-29.1.1.
    fn rotate_left(&self, x: TimerPtr) {
        let y = Self::right(x).expect("left rotation has a right child");
        let beta = Self::left(y);
        Self::set_right(x, beta);
        if let Some(beta) = beta {
            Self::set_parent(beta, Some(x));
        }
        let parent = Self::parent(x);
        Self::set_parent(y, parent);
        if let Some(parent) = parent {
            if Self::left(parent) == Some(x) {
                Self::set_left(parent, Some(y));
            } else {
                Self::set_right(parent, Some(y));
            }
        } else {
            self.root.set(Some(y));
        }
        Self::set_left(y, Some(x));
        Self::set_parent(x, Some(y));
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_right_rotate__), OTP-29.1.1.
    fn rotate_right(&self, x: TimerPtr) {
        let y = Self::left(x).expect("right rotation has a left child");
        let beta = Self::right(y);
        Self::set_left(x, beta);
        if let Some(beta) = beta {
            Self::set_parent(beta, Some(x));
        }
        let parent = Self::parent(x);
        Self::set_parent(y, parent);
        if let Some(parent) = parent {
            if Self::right(parent) == Some(x) {
                Self::set_right(parent, Some(y));
            } else {
                Self::set_left(parent, Some(y));
            }
        } else {
            self.root.set(Some(y));
        }
        Self::set_right(y, Some(x));
        Self::set_parent(x, Some(y));
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_insert_fixup__), OTP-29.1.1.
    fn insert_fixup(&self, mut node: TimerPtr) {
        while Self::red(Self::parent(node)) {
            let parent = Self::parent(node).expect("red parent exists");
            let grand = Self::parent(parent).expect("red parent has a parent");
            if Some(parent) == Self::left(grand) {
                let uncle = Self::right(grand);
                if Self::red(uncle) {
                    Self::set_black(parent);
                    Self::set_black(uncle.expect("red uncle exists"));
                    Self::set_red(grand);
                    node = grand;
                } else {
                    if Some(node) == Self::right(parent) {
                        node = parent;
                        self.rotate_left(node);
                    }
                    let parent = Self::parent(node).expect("rotated parent exists");
                    let grand = Self::parent(parent).expect("rotated grandparent exists");
                    Self::set_black(parent);
                    Self::set_red(grand);
                    self.rotate_right(grand);
                }
            } else {
                let uncle = Self::left(grand);
                if Self::red(uncle) {
                    Self::set_black(parent);
                    Self::set_black(uncle.expect("red uncle exists"));
                    Self::set_red(grand);
                    node = grand;
                } else {
                    if Some(node) == Self::left(parent) {
                        node = parent;
                        self.rotate_right(node);
                    }
                    let parent = Self::parent(node).expect("rotated parent exists");
                    let grand = Self::parent(parent).expect("rotated grandparent exists");
                    Self::set_black(parent);
                    Self::set_red(grand);
                    self.rotate_left(grand);
                }
            }
        }
        if let Some(root) = self.root.get() {
            Self::set_black(root);
        }
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_foreach), OTP-29.1.1.
    pub(super) fn foreach(&self, mut op: impl FnMut(TimerPtr)) {
        fn walk(node: Option<TimerPtr>, op: &mut impl FnMut(TimerPtr)) {
            if let Some(node) = node {
                walk(TimerTree::left(node), op);
                op(node);
                walk(TimerTree::right(node), op);
            }
        }
        walk(self.root.get(), &mut op);
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_smallest), OTP-29.1.1.
    pub(super) fn smallest(&self) -> Option<TimerPtr> {
        let mut node = self.root.get()?;
        while let Some(left) = Self::left(node) {
            node = left;
        }
        Some(node)
    }

    fn minimum(mut node: TimerPtr) -> TimerPtr {
        while let Some(left) = Self::left(node) {
            node = left;
        }
        node
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_replace__), OTP-29.1.1.
    pub(super) fn replace(&self, old: TimerPtr, new: TimerPtr) {
        debug_assert_eq!(old.hl_timeout(), new.hl_timeout());
        let parent = Self::parent(old);
        let left = Self::left(old);
        let right = Self::right(old);
        if let Some(parent) = parent {
            if Self::left(parent) == Some(old) {
                Self::set_left(parent, Some(new));
            } else {
                Self::set_right(parent, Some(new));
            }
        } else {
            debug_assert_eq!(self.root.get(), Some(old));
            self.root.set(Some(new));
        }
        if let Some(left) = left {
            Self::set_parent(left, Some(new));
        }
        if let Some(right) = right {
            Self::set_parent(right, Some(new));
        }
        let flags = old.time_parent_word() & TREE_FLAGS;
        new.set_time_parent_word(flags);
        Self::set_parent(new, parent);
        new.set_time_children(left, right);
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_delete), OTP-29.1.1.
    pub(super) fn delete(&self, node: TimerPtr) {
        let mut moved = node;
        let mut moved_was_red = Self::red(Some(moved));
        let replacement;
        let replacement_parent;
        let replacement_is_left;

        if Self::left(node).is_none() {
            replacement = Self::right(node);
            replacement_parent = Self::parent(node);
            replacement_is_left = replacement_parent.is_some_and(|p| Self::left(p) == Some(node));
            self.transplant(node, replacement);
        } else if Self::right(node).is_none() {
            replacement = Self::left(node);
            replacement_parent = Self::parent(node);
            replacement_is_left = replacement_parent.is_some_and(|p| Self::left(p) == Some(node));
            self.transplant(node, replacement);
        } else {
            moved = Self::minimum(Self::right(node).expect("two-child node has a right child"));
            moved_was_red = Self::red(Some(moved));
            replacement = Self::right(moved);
            if Self::parent(moved) == Some(node) {
                replacement_parent = Some(moved);
                replacement_is_left = false;
                if let Some(replacement) = replacement {
                    Self::set_parent(replacement, Some(moved));
                }
            } else {
                replacement_parent = Self::parent(moved);
                replacement_is_left = true;
                self.transplant(moved, replacement);
                let node_right = Self::right(node);
                Self::set_right(moved, node_right);
                Self::set_parent(
                    node_right.expect("two-child node has a right child"),
                    Some(moved),
                );
            }
            self.transplant(node, Some(moved));
            let node_left = Self::left(node).expect("two-child node has a left child");
            Self::set_left(moved, Some(node_left));
            Self::set_parent(node_left, Some(moved));
            if Self::red(Some(node)) {
                Self::set_red(moved);
            } else {
                Self::set_black(moved);
            }
        }

        if !moved_was_red {
            self.delete_fixup(replacement, replacement_parent, replacement_is_left);
        }
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_delete), OTP-29.1.1.
    fn transplant(&self, old: TimerPtr, new: Option<TimerPtr>) {
        let parent = Self::parent(old);
        if let Some(parent) = parent {
            if Self::left(parent) == Some(old) {
                Self::set_left(parent, new);
            } else {
                Self::set_right(parent, new);
            }
        } else {
            self.root.set(new);
        }
        if let Some(new) = new {
            Self::set_parent(new, parent);
        }
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_delete), OTP-29.1.1.
    fn delete_fixup(
        &self,
        mut node: Option<TimerPtr>,
        mut parent: Option<TimerPtr>,
        mut node_is_left: bool,
    ) {
        while node != self.root.get() && !Self::red(node) {
            let Some(parent_node) = parent else {
                break;
            };
            let is_left = node.map_or(node_is_left, |node| Self::left(parent_node) == Some(node));
            if is_left {
                let mut sibling = Self::right(parent_node);
                if Self::red(sibling) {
                    Self::set_black(sibling.expect("red sibling exists"));
                    Self::set_red(parent_node);
                    self.rotate_left(parent_node);
                    sibling = Self::right(parent_node);
                }
                if !Self::red(sibling.and_then(Self::left))
                    && !Self::red(sibling.and_then(Self::right))
                {
                    if let Some(sibling) = sibling {
                        Self::set_red(sibling);
                    }
                    node = Some(parent_node);
                    parent = Self::parent(parent_node);
                    node_is_left = parent.is_some_and(|p| Self::left(p) == node);
                } else {
                    if !Self::red(sibling.and_then(Self::right)) {
                        if let Some(left) = sibling.and_then(Self::left) {
                            Self::set_black(left);
                        }
                        if let Some(sibling_node) = sibling {
                            Self::set_red(sibling_node);
                            self.rotate_right(sibling_node);
                        }
                        sibling = Self::right(parent_node);
                    }
                    if let Some(sibling) = sibling {
                        if Self::red(Some(parent_node)) {
                            Self::set_red(sibling);
                        } else {
                            Self::set_black(sibling);
                        }
                    }
                    Self::set_black(parent_node);
                    if let Some(right) = sibling.and_then(Self::right) {
                        Self::set_black(right);
                    }
                    self.rotate_left(parent_node);
                    node = self.root.get();
                    parent = None;
                    node_is_left = false;
                }
            } else {
                let mut sibling = Self::left(parent_node);
                if Self::red(sibling) {
                    Self::set_black(sibling.expect("red sibling exists"));
                    Self::set_red(parent_node);
                    self.rotate_right(parent_node);
                    sibling = Self::left(parent_node);
                }
                if !Self::red(sibling.and_then(Self::right))
                    && !Self::red(sibling.and_then(Self::left))
                {
                    if let Some(sibling) = sibling {
                        Self::set_red(sibling);
                    }
                    node = Some(parent_node);
                    parent = Self::parent(parent_node);
                    node_is_left = parent.is_some_and(|p| Self::left(p) == node);
                } else {
                    if !Self::red(sibling.and_then(Self::left)) {
                        if let Some(right) = sibling.and_then(Self::right) {
                            Self::set_black(right);
                        }
                        if let Some(sibling_node) = sibling {
                            Self::set_red(sibling_node);
                            self.rotate_left(sibling_node);
                        }
                        sibling = Self::left(parent_node);
                    }
                    if let Some(sibling) = sibling {
                        if Self::red(Some(parent_node)) {
                            Self::set_red(sibling);
                        } else {
                            Self::set_black(sibling);
                        }
                    }
                    Self::set_black(parent_node);
                    if let Some(left) = sibling.and_then(Self::left) {
                        Self::set_black(left);
                    }
                    self.rotate_right(parent_node);
                    node = self.root.get();
                    parent = None;
                    node_is_left = false;
                }
            }
        }
        if let Some(node) = node {
            Self::set_black(node);
        }
    }

    #[cfg(test)]
    pub(super) fn validate(&self) {
        fn walk(node: Option<TimerPtr>, low: Option<u64>, high: Option<u64>) -> usize {
            let Some(node) = node else {
                return 1;
            };
            let key = node.hl_timeout();
            assert!(low.is_none_or(|value| value < key));
            assert!(high.is_none_or(|value| key < value));
            if let Some(left) = TimerTree::left(node) {
                similar_asserts::assert_eq!(TimerTree::parent(left), Some(node));
            }
            if let Some(right) = TimerTree::right(node) {
                similar_asserts::assert_eq!(TimerTree::parent(right), Some(node));
            }
            if TimerTree::red(Some(node)) {
                assert!(!TimerTree::red(TimerTree::left(node)));
                assert!(!TimerTree::red(TimerTree::right(node)));
            }
            let left = walk(TimerTree::left(node), low, Some(key));
            let right = walk(TimerTree::right(node), Some(key), high);
            similar_asserts::assert_eq!(left, right, "black height differs at key {key}");
            left + usize::from(!TimerTree::red(Some(node)))
        }
        if let Some(root) = self.root.get() {
            assert!(!Self::red(Some(root)));
            assert_eq!(Self::parent(root), None);
        }
        walk(self.root.get(), None, None);
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct SameTimeListYieldState {
    dummy: i32,
}

// Port of erts/emulator/beam/erl_hl_timer.c (same_time_list_insert), OTP-29.1.1.
pub(super) fn same_time_list_insert(root: TimerPtr, timer: TimerPtr) {
    let Some(first) = root.time_same_time() else {
        let root_slot = root.time_same_time_slot();
        debug_assert_eq!(root_slot & TREE_FLAGS, 0);
        timer.set_time_parent_word(root_slot | SAME_TIME);
        timer.set_time_list_links(Some(timer), Some(timer));
        root.set_time_same_time(Some(timer));
        return;
    };
    let last = first
        .time_list_links()
        .0
        .expect("same-time ring has a tail");
    timer.set_time_parent_word(SAME_TIME);
    timer.set_time_list_links(Some(last), Some(first));
    first.set_time_list_links(Some(timer), first.time_list_links().1);
    last.set_time_list_links(last.time_list_links().0, Some(timer));
}

// Port of erts/emulator/beam/erl_hl_timer.c (same_time_list_delete), OTP-29.1.1.
pub(super) fn same_time_list_delete(timer: TimerPtr) {
    let parent = timer.time_parent_word();
    debug_assert_ne!(parent & SAME_TIME, 0);
    let root_slot = parent & !SAME_TIME;
    let (prev, next) = timer.time_list_links();
    let next = next.expect("linked same-time timer has a next timer");
    if next == timer {
        debug_assert_ne!(root_slot, 0);
        debug_assert_eq!(TimerPtr::time_root_slot_get(root_slot), Some(timer));
        TimerPtr::time_root_slot_set(root_slot, None);
    } else {
        if root_slot != 0 {
            TimerPtr::time_root_slot_set(root_slot, Some(next));
            next.set_time_parent_word(root_slot | SAME_TIME);
        }
        let prev = prev.expect("same-time ring has a previous timer");
        next.set_time_list_links(Some(prev), next.time_list_links().1);
        prev.set_time_list_links(prev.time_list_links().0, Some(next));
    }
}

// Port of erts/emulator/beam/erl_hl_timer.c (same_time_list_new_root), OTP-29.1.1.
pub(super) fn same_time_list_new_root(root: TimerPtr) {
    if let Some(timer) = root.time_same_time() {
        timer.set_time_parent_word(root.time_same_time_slot() | SAME_TIME);
    }
}

// Port of erts/emulator/beam/erl_hl_timer.c (same_time_list_foreach_destroy_yielding),
// OTP-29.1.1.
pub(super) fn same_time_list_foreach_destroy_yielding(
    root: TimerPtr,
    state: &SameTimeListYieldState,
    limit: usize,
    mut op: impl FnMut(TimerPtr),
) -> bool {
    debug_assert_eq!(state.dummy, 0);
    let Some(mut timer) = root.time_same_time() else {
        return false;
    };
    let root_slot = root.time_same_time_slot();
    debug_assert_eq!(timer.time_parent_word(), root_slot | SAME_TIME);
    let end = timer
        .time_list_links()
        .0
        .expect("same-time ring has an end");
    end.set_time_list_links(end.time_list_links().0, None);

    let mut remaining = limit;
    loop {
        let current = timer;
        let next = current.time_list_links().1;
        op(current);
        let Some(next) = next else {
            root.set_time_same_time(None);
            return false;
        };
        timer = next;
        remaining -= 1;
        if remaining == 0 {
            root.set_time_same_time(Some(timer));
            end.set_time_list_links(end.time_list_links().0, Some(timer));
            timer.set_time_list_links(Some(end), timer.time_list_links().1);
            timer.set_time_parent_word(root_slot | SAME_TIME);
            return true;
        }
    }
}
