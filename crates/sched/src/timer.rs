//! The scheduler's timer service on top of its timer wheel.
//!
//! Port of erts/emulator/beam/erl_hl_timer.c (the timer service: `ErtsHLTimerService` with its
//! wheel timers, the time tree of timers too far ahead for the wheel and the service timer that
//! fires the earliest of them), OTP-29.1.1. The wheel itself is [`crate::twheel`] (time.c).

mod cq;
mod raw;

use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::sync::Arc;

use crate::twheel::{TIMER_WHEEL_MSEC, TWheelTimer, TimeoutContext, TimerWheel};

use crate::Pid;
pub(crate) use cq::CanceledTimerQueue;
pub(crate) use raw::ScheduleLaterCleanup;

pub(crate) use raw::BifTimerYieldCursor;
pub use raw::BifTimerYieldState;
use raw::BtmTree;
pub use raw::PortTimerReceiver;
pub(crate) use raw::{
    BifTimerOwner, BifTimerTree, TimerPtr, handle_canceled_queue, queue_canceled_timer,
};
pub(crate) use raw::{TimerWalk, with_scheduler_timer_service};

const TREE_FLAGS: usize = raw::TIME_RBT_FLAGS;
const RED: usize = raw::TIME_RBT_RED;
const SAME_TIME: usize = raw::TIME_RBT_SAME_TIME;
const NOT_IN_TABLE: usize = raw::TIME_RBT_NOT_IN_TABLE;
const TIMEOUT_YIELD_LIMIT: usize = 100;
/// BIF timers shorter than this many milliseconds come from `bif_timer_pre`.
// Port of erts/emulator/beam/erl_hl_timer.c (ERTS_BIF_TIMER_SHORT_TIME), OTP-29.1.1.
pub(crate) const BIF_TIMER_SHORT_TIME: i64 = 5000;

/// A parsed BIF timer timeout: the position, whether it goes to the high-level tree and
/// whether it is a short timer.
// Port of erts/emulator/beam/erl_hl_timer.c (parse_timeout_pos: `tposp`, `stimep`;
// setup_bif_timer: `tmo < ERTS_TIMER_WHEEL_MSEC`), OTP-29.1.1.
#[derive(Clone, Copy, Debug)]
pub struct TimeoutPos {
    pub(crate) pos: u64,
    pub(crate) hlt: bool,
    pub(crate) short_time: bool,
}

/// Creates the timer pools; run once, after `erts_thr_progress_init`.
// Port of erts/emulator/beam/erl_hl_timer.c (erts_hl_timer_init), OTP-29.1.1.
pub(crate) fn erts_hl_timer_init<M: crate::SignalMessage>(schedulers: usize) {
    raw::init_bif_timer_pre_alloc::<M>(schedulers);
}

/// The `time_rbt_*` instance of `erl_rbtree.h`, with every node embedded in its timer.
struct TimerTree<M: crate::SignalMessage> {
    root: Option<TimerPtr<M>>,
}

impl<M: crate::SignalMessage> TimerTree<M> {
    fn new() -> Self {
        Self { root: None }
    }

    #[cfg(test)]
    fn root(&self) -> Option<TimerPtr<M>> {
        self.root
    }

    fn parent(node: TimerPtr<M>) -> Option<TimerPtr<M>> {
        let parent = node.time_parent_word() & !TREE_FLAGS;
        (parent != 0 && parent != NOT_IN_TABLE)
            .then(|| TimerPtr::from_arg(std::ptr::with_exposed_provenance_mut(parent)))
    }

    fn left(node: TimerPtr<M>) -> Option<TimerPtr<M>> {
        node.time_children().0
    }

    fn right(node: TimerPtr<M>) -> Option<TimerPtr<M>> {
        node.time_children().1
    }

    fn red(node: Option<TimerPtr<M>>) -> bool {
        node.is_some_and(|node| node.time_parent_word() & RED != 0)
    }

    fn set_red(node: TimerPtr<M>) {
        node.set_time_parent_word(node.time_parent_word() | RED);
    }

    fn set_black(node: TimerPtr<M>) {
        node.set_time_parent_word(node.time_parent_word() & !RED);
    }

    fn set_parent(node: TimerPtr<M>, parent: Option<TimerPtr<M>>) {
        let flags = node.time_parent_word() & TREE_FLAGS;
        node.set_time_parent_word(Self::address(parent) | flags);
    }

    fn set_left(node: TimerPtr<M>, left: Option<TimerPtr<M>>) {
        node.set_time_children(left, Self::right(node));
    }

    fn set_right(node: TimerPtr<M>, right: Option<TimerPtr<M>>) {
        node.set_time_children(Self::left(node), right);
    }

    fn address(node: Option<TimerPtr<M>>) -> usize {
        node.map_or(0, |node| node.as_arg().expose_provenance())
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_lookup_insert), OTP-29.1.1.
    fn lookup_insert(&mut self, node: TimerPtr<M>) -> Option<TimerPtr<M>> {
        node.set_time_parent_word(0);
        node.set_time_children(None, None);
        node.set_time_same_time(None);
        let key = node.get().deadline();
        let mut parent = None;
        let mut cursor = self.root;
        while let Some(current) = cursor {
            parent = Some(current);
            match key.cmp(&current.get().deadline()) {
                std::cmp::Ordering::Less => cursor = Self::left(current),
                std::cmp::Ordering::Greater => cursor = Self::right(current),
                std::cmp::Ordering::Equal => return Some(current),
            }
        }

        if let Some(parent) = parent {
            Self::set_parent(node, Some(parent));
            Self::set_red(node);
            if key < parent.get().deadline() {
                Self::set_left(parent, Some(node));
            } else {
                Self::set_right(parent, Some(node));
            }
            self.insert_fixup(node);
        } else {
            Self::set_black(node);
            self.root = Some(node);
        }
        None
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_left_rotate__), OTP-29.1.1.
    fn rotate_left(&mut self, x: TimerPtr<M>) {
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
            self.root = Some(y);
        }
        Self::set_left(y, Some(x));
        Self::set_parent(x, Some(y));
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_right_rotate__), OTP-29.1.1.
    fn rotate_right(&mut self, x: TimerPtr<M>) {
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
            self.root = Some(y);
        }
        Self::set_right(y, Some(x));
        Self::set_parent(x, Some(y));
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_insert_fixup__), OTP-29.1.1.
    fn insert_fixup(&mut self, mut node: TimerPtr<M>) {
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
        if let Some(root) = self.root {
            Self::set_black(root);
        }
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_smallest), OTP-29.1.1.
    fn smallest(&self) -> Option<TimerPtr<M>> {
        let mut node = self.root?;
        while let Some(left) = Self::left(node) {
            node = left;
        }
        Some(node)
    }

    fn minimum(mut node: TimerPtr<M>) -> TimerPtr<M> {
        while let Some(left) = Self::left(node) {
            node = left;
        }
        node
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_replace__), OTP-29.1.1.
    fn replace(&mut self, old: TimerPtr<M>, new: TimerPtr<M>) {
        debug_assert_eq!(old.get().deadline(), new.get().deadline());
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
            debug_assert_eq!(self.root, Some(old));
            self.root = Some(new);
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
    fn delete(&mut self, node: TimerPtr<M>) {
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
    fn transplant(&mut self, old: TimerPtr<M>, new: Option<TimerPtr<M>>) {
        let parent = Self::parent(old);
        if let Some(parent) = parent {
            if Self::left(parent) == Some(old) {
                Self::set_left(parent, new);
            } else {
                Self::set_right(parent, new);
            }
        } else {
            self.root = new;
        }
        if let Some(new) = new {
            Self::set_parent(new, parent);
        }
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_delete), OTP-29.1.1.
    fn delete_fixup(
        &mut self,
        mut node: Option<TimerPtr<M>>,
        mut parent: Option<TimerPtr<M>>,
        mut node_is_left: bool,
    ) {
        while node != self.root && !Self::red(node) {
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
                    node = self.root;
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
                    node = self.root;
                    parent = None;
                    node_is_left = false;
                }
            }
        }
        if let Some(node) = node {
            Self::set_black(node);
        }
    }

    /// `time_rbt_foreach`: callback order is unspecified by erts.
    fn for_each(&self, mut op: impl FnMut(TimerPtr<M>)) {
        fn walk<M: crate::SignalMessage>(
            node: Option<TimerPtr<M>>,
            op: &mut impl FnMut(TimerPtr<M>),
        ) {
            if let Some(node) = node {
                walk(TimerTree::<M>::left(node), op);
                op(node);
                walk(TimerTree::<M>::right(node), op);
            }
        }
        walk(self.root, &mut op);
    }

    #[cfg(test)]
    fn validate(&self) {
        fn walk<M: crate::SignalMessage>(
            node: Option<TimerPtr<M>>,
            low: Option<u64>,
            high: Option<u64>,
        ) -> usize {
            let Some(node) = node else {
                return 1;
            };
            let key = node.get().deadline();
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
        if let Some(root) = self.root {
            assert!(!Self::red(Some(root)));
            assert_eq!(Self::parent(root), None);
        }
        walk(self.root, None, None);
    }
}

#[derive(Clone, Copy, Default)]
struct SameTimeListYieldState {
    dummy: i32,
}

struct ErtsYieldingTimeoutState<M: crate::SignalMessage> {
    root: Option<TimerPtr<M>>,
    state: SameTimeListYieldState,
}

// Port of erts/emulator/beam/erl_hl_timer.c (same_time_list_insert), OTP-29.1.1.
fn same_time_list_insert<M: crate::SignalMessage>(root: TimerPtr<M>, timer: TimerPtr<M>) {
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
fn same_time_list_delete<M: crate::SignalMessage>(timer: TimerPtr<M>) {
    let parent = timer.time_parent_word();
    debug_assert_ne!(parent & SAME_TIME, 0);
    let root_slot = parent & !SAME_TIME;
    let (prev, next) = timer.time_list_links();
    let next = next.expect("linked same-time timer has a next timer");
    if next == timer {
        debug_assert_ne!(root_slot, 0);
        debug_assert_eq!(TimerPtr::time_root_slot_get(root_slot), Some(timer));
        TimerPtr::<M>::time_root_slot_set(root_slot, None);
    } else {
        if root_slot != 0 {
            TimerPtr::<M>::time_root_slot_set(root_slot, Some(next));
            next.set_time_parent_word(root_slot | SAME_TIME);
        }
        let prev = prev.expect("same-time ring has a previous timer");
        next.set_time_list_links(Some(prev), next.time_list_links().1);
        prev.set_time_list_links(prev.time_list_links().0, Some(next));
    }
}

// Port of erts/emulator/beam/erl_hl_timer.c (same_time_list_new_root), OTP-29.1.1.
fn same_time_list_new_root<M: crate::SignalMessage>(root: TimerPtr<M>) {
    if let Some(timer) = root.time_same_time() {
        timer.set_time_parent_word(root.time_same_time_slot() | SAME_TIME);
    }
}

// Port of erts/emulator/beam/erl_hl_timer.c (same_time_list_foreach), OTP-29.1.1.
fn same_time_list_foreach<M: crate::SignalMessage>(
    root: Option<TimerPtr<M>>,
    mut op: impl FnMut(TimerPtr<M>),
) {
    if let Some(root) = root {
        let first = root;
        let mut timer = first;
        loop {
            op(timer);
            timer = timer
                .time_list_links()
                .1
                .expect("same-time ring has a next timer");
            if timer == first {
                break;
            }
        }
    }
}

// Port of erts/emulator/beam/erl_hl_timer.c (same_time_list_foreach_destroy_yielding),
// OTP-29.1.1.
fn same_time_list_foreach_destroy_yielding<M: crate::SignalMessage>(
    root: TimerPtr<M>,
    state: &mut SameTimeListYieldState,
    limit: usize,
    mut op: impl FnMut(TimerPtr<M>),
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

/// Marks a timer id taken from an Erlang reference key, apart from the sequential ids.
pub(crate) const REF_KEY_TIMER_BIT: u64 = 1 << 63;

/// A timer started with an Erlang reference (`send_after`, `start_timer`): it is in
/// `btm_tree` by that reference's `refn`.
fn is_bif_timer_id(id: u64) -> bool {
    id & REF_KEY_TIMER_BIT != 0
}

/// Reference returned by a timer operation.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TimerRef {
    pub(crate) worker: usize,
    pub(crate) id: u64,
}

impl TimerRef {
    /// One-based scheduler that owns this timer's wheel.
    pub fn worker_id(self) -> usize {
        self.worker + 1
    }

    /// Stable numeric identity for the VM's reference representation.
    pub fn id(self) -> u64 {
        self.id
    }

    /// The reference key a BIF timer was started with, `None` for other timers.
    pub fn ref_key(self) -> Option<u64> {
        self.timer_id().ref_key()
    }

    /// The timer's identity without its owning wheel.
    pub fn timer_id(self) -> TimerId {
        TimerId(self.id)
    }

    /// The timer a reference key names: its wheel is the scheduler whose thread id the key
    /// carries (`erts_get_ref_numbers_thr_id`), so no table maps references to timers. A key
    /// of no normal scheduler names no wheel: its `worker` is past the last scheduler.
    // Port of erts/emulator/beam/erl_hl_timer.c:2237 (access_bif_timer: `sid < 1 ||
    // erts_no_schedulers < sid` -> no_timer), OTP-29.1.1.
    pub fn from_ref_key(key: u64) -> TimerRef {
        TimerRef {
            worker: ((key >> 48) as usize).wrapping_sub(1),
            id: key | REF_KEY_TIMER_BIT,
        }
    }
}

/// A fired timer as its timeout event names it: the timer id without the owning wheel, which
/// only a cancel or a read of a running timer needs. One word, so a queued timeout event is no
/// wider than a monitor DOWN signal.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TimerId(pub(crate) u64);

impl TimerId {
    /// Stable numeric identity for the VM's reference representation.
    pub fn id(self) -> u64 {
        self.0
    }

    /// The reference key a BIF timer was started with, `None` for other timers.
    pub fn ref_key(self) -> Option<u64> {
        (self.0 & REF_KEY_TIMER_BIT != 0).then_some(self.0 & !REF_KEY_TIMER_BIT)
    }
}

fn payload_message<M>(payload: &TimerPayload<M>) -> Option<&M> {
    match payload {
        TimerPayload::Message(_, message, _) | TimerPayload::ResolvedMessage(_, message, _) => {
            Some(message)
        }
        _ => None,
    }
}

/// Work emitted when a timer expires.
pub(crate) enum TimerPayload<M> {
    Message(Pid, M, bool),
    ResolvedMessage(Arc<dyn Fn() -> Option<Pid> + Send + Sync>, M, bool),
    Wake(Pid),
    /// `ERTS_TMR_CALLBACK`: `head.receiver.callback` called with `head.u.arg`
    /// (`erts_start_timer_callback`).
    Callback(crate::TimerCallback, usize),
    /// A port timeout's `ErtsTmrHead` carries its receiver pointer separately.
    Port,
    /// The aux work timer (`start_aux_work_timer`): its callback is `aux_work_timeout`.
    AuxWorkTimeout,
}

/// The `arg` of the service timer (`srv->service_timer`); every other `arg` is a timer.
const SERVICE_TIMER_ARG: *mut () = std::ptr::null_mut();

/// Timer service state that callbacks access while the wheel walks a slot.
pub(crate) struct WheelData<M: crate::SignalMessage> {
    /// `srv->service_timer`: set at the earliest time-tree timeout.
    service_timer: Pin<Box<TWheelTimer>>,
    /// `srv->time_tree`: representative timer nodes too far ahead for the wheel.
    time_tree: TimerTree<M>,
    /// `srv->next_timeout` and `srv->yield`.
    next_timeout: Option<TimerPtr<M>>,
    yielding: ErtsYieldingTimeoutState<M>,
    /// `srv->btm_tree`: the BIF timers started with a reference, by `refn`.
    btm_tree: BtmTree<M>,
    entry_count: usize,
    /// Frees a timer after thread progress (`erts_schedule_thr_prgr_later_cleanup_op`).
    schedule_cleanup: ScheduleLaterCleanup,
    /// The timers this service owns are `ErtsTimer<M>` allocations reached by address.
    _timers: std::marker::PhantomData<TimerPtr<M>>,
    /// The time of the latest bump; timeouts are measured from it to pick wheel or tree.
    now: u64,
    /// The scheduler that owns this service; it is the value of the receivers' tree entries.
    worker: usize,
}

struct StartedTimeout<M: crate::SignalMessage> {
    id: u64,
    payload: TimerPayload<M>,
    port_receiver: Option<PortTimerReceiver>,
}

pub(crate) struct TimerEvent<M> {
    /// The timer that fired, as the `ErtsTimer *` word its handle holds (`tmr` of
    /// `tw_proc_timeout`).
    pub(crate) timer: u64,
    pub(crate) payload: TimerPayload<M>,
    pub(crate) port_receiver: Option<PortTimerReceiver>,
}

impl<M: crate::SignalMessage> WheelData<M> {
    // Port of erts/emulator/beam/erl_hl_timer.c (create_tw_timer, create_hl_timer), OTP-29.1.1.
    pub(crate) fn insert_on(
        &mut self,
        tw: &mut TimerWheel,
        id: u64,
        deadline: u64,
        payload: TimerPayload<M>,
    ) -> TimerPtr<M> {
        let tmo = deadline.saturating_sub(self.now);
        let position = TimeoutPos {
            pos: deadline,
            hlt: tmo >= TIMER_WHEEL_MSEC as u64,
            short_time: tmo < BIF_TIMER_SHORT_TIME as u64,
        };
        self.insert_with_port_receiver(tw, id, position, payload, None)
    }

    /// A port timer (`create_tw_timer` / `create_hl_timer` with `ERTS_TMR_PORT`): the returned
    /// `ErtsTimer *` word goes into `prt->common.timer`, which holds the second reference.
    pub(crate) fn insert_port_on(
        &mut self,
        tw: &mut TimerWheel,
        deadline: u64,
        receiver: PortTimerReceiver,
    ) -> u64 {
        let hlt = deadline.saturating_sub(self.now) >= TIMER_WHEEL_MSEC as u64;
        let position = TimeoutPos {
            pos: deadline,
            hlt,
            short_time: false,
        };
        self.insert_with_port_receiver(tw, 0, position, TimerPayload::Port, Some(receiver))
            .to_word()
    }

    /// A receive timer (`create_tw_timer` / `create_hl_timer` with `ERTS_TMR_PROC`): the
    /// returned `ErtsTimer *` word goes into `c_p->common.timer`, which holds the second of
    /// the timer's two references.
    pub(crate) fn insert_proc_on(&mut self, tw: &mut TimerWheel, deadline: u64, pid: Pid) -> u64 {
        let hlt = deadline.saturating_sub(self.now) >= TIMER_WHEEL_MSEC as u64;
        let position = TimeoutPos {
            pos: deadline,
            hlt,
            short_time: false,
        };
        self.insert_with_port_receiver(tw, 0, position, TimerPayload::Wake(pid), None)
            .to_word()
    }

    fn insert_with_port_receiver(
        &mut self,
        tw: &mut TimerWheel,
        id: u64,
        position: TimeoutPos,
        payload: TimerPayload<M>,
        port_receiver: Option<PortTimerReceiver>,
    ) -> TimerPtr<M> {
        let TimeoutPos {
            pos: deadline,
            hlt,
            short_time,
        } = position;
        let index = TimerPtr::create(
            id,
            deadline,
            hlt,
            short_time,
            self.worker + 1,
            payload,
            port_receiver,
        );
        // Receive and port timers are reached through `common.timer`; callback timers are
        // never reached after their creation.
        if !index.get().is_bif_timer() {
        } else {
            // init_btm_specifics: `btm_rbt_insert(&esdp->timer_service->btm_tree, tmr)`.
            debug_assert!(is_bif_timer_id(id), "a BIF timer has a refn");
            debug_assert!(
                self.btm_tree.lookup_timer(id).is_none(),
                "duplicate timer ref"
            );
            self.btm_tree.insert_timer(index);
        }
        self.entry_count += 1;
        if hlt {
            self.insert_hl_timer(tw, index);
        } else {
            let pos = deadline.min(i64::MAX as u64) as i64;
            tw.set_timer(index.get().tw(), timer_timeout, index.as_arg(), pos);
        }
        index
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (create_hl_timer), OTP-29.1.1.
    fn insert_hl_timer(&mut self, tw: &mut TimerWheel, index: TimerPtr<M>) {
        let deadline = index.get().deadline();
        if self
            .next_timeout
            .is_none_or(|current| deadline < current.get().deadline())
        {
            if self.next_timeout.is_some() {
                tw.cancel_timer(self.service_timer.as_ref());
            }
            tw.set_timer(
                self.service_timer.as_ref(),
                timer_timeout,
                SERVICE_TIMER_ARG,
                deadline.min(i64::MAX as u64) as i64,
            );
            self.next_timeout = Some(index);
        }

        if let Some(representative) = self.time_tree.lookup_insert(index) {
            index.set_time_same_time(Some(representative));
            same_time_list_insert(representative, index);
        }
    }

    fn unlink_bif_target(&mut self, index: TimerPtr<M>) {
        if index.unlink_bif_target() {
            let last = index.get().release_handle_reference();
            debug_assert!(!last, "the wheel still retains the timer");
        }
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (hlt_delete_timer), OTP-29.1.1.
    fn delete_hl_timer(&mut self, tw: &mut TimerWheel, index: TimerPtr<M>) {
        let parent = index.time_parent_word();
        if parent == NOT_IN_TABLE {
            return;
        }
        if parent & SAME_TIME != 0 {
            same_time_list_delete(index);
        } else if let Some(first) = index.time_same_time() {
            let container = first
                .time_list_links()
                .0
                .expect("same-time representative has a tail");
            same_time_list_delete(container);
            container.set_time_same_time(index.time_same_time());
            same_time_list_new_root(container);
            self.time_tree.replace(index, container);
            if self.next_timeout == Some(index) {
                self.next_timeout = Some(container);
            }
        } else {
            self.time_tree.delete(index);
            if self.next_timeout == Some(index) {
                tw.cancel_timer(self.service_timer.as_ref());
                self.next_timeout = self.time_tree.smallest();
                if let Some(next) = self.next_timeout {
                    tw.set_timer(
                        self.service_timer.as_ref(),
                        timer_timeout,
                        SERVICE_TIMER_ARG,
                        next.get().deadline().min(i64::MAX as u64) as i64,
                    );
                }
            }
        }
        index.set_time_parent_word(NOT_IN_TABLE);
    }

    fn release_entry(&mut self, index: TimerPtr<M>) {
        if index.get().release_wheel_reference() {
            self.retire(index);
        }
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (tw_timer_dec_refc, hl_timer_dec_refc: the
    // last reference schedules the destroy later-op), OTP-29.1.1.
    fn retire(&mut self, index: TimerPtr<M>) {
        let mut entry = index.get_mut();
        debug_assert!(!entry.as_ref().wheel_active());
        debug_assert_eq!(entry.as_ref().references(), 0);
        // schedule_tw_timer_destroy: the receiver reference is dropped at once.
        entry.as_mut().clear_owner();
        entry.as_mut().clear_port_receiver();
        index.schedule_destroy(self.schedule_cleanup);
    }

    /// The receiver's timeout won its `common.timer` word (`proc_timeout_common` /
    /// `port_timeout_common` returned 1): the handle's reference goes. The wheel's reference is
    /// still held by the running timeout.
    // Port of erts/emulator/beam/erl_hl_timer.c (tw_proc_timeout, hlt_proc_timeout,
    // tw_port_timeout, hlt_port_timeout), OTP-29.1.1.
    pub(crate) fn release_ptimer_handle(&mut self, timer: u64) {
        let index = TimerPtr::<M>::from_word(timer);
        if index.get().release_handle_reference() {
            self.retire(index);
        }
    }

    fn timeout_start(&mut self, index: TimerPtr<M>) -> Option<StartedTimeout<M>> {
        self.entry_count -= 1;
        if !index.get().bif_node_ref().time_out() {
            return None;
        }
        let entry = index.get();
        let id = entry.id();
        let payload = entry
            .take_payload_after_state_change()
            .expect("active timer message");
        let port_receiver = if matches!(&payload, TimerPayload::Port) {
            index.get_mut().take_port_receiver()
        } else {
            None
        };
        Some(StartedTimeout {
            id,
            payload,
            port_receiver,
        })
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (bif_timer_timeout: the timer leaves
    // `btm_tree` whether or not its timeout won the state CAS), OTP-29.1.1.
    fn timeout_finish(&mut self, index: TimerPtr<M>) {
        self.btm_tree.delete_timer(index);
        self.release_entry(index);
    }
}

fn timeout_entry<M, F>(
    data: &mut WheelData<M>,
    fire: &mut F,
    wheel: &mut TimerWheel,
    index: TimerPtr<M>,
    high_level: bool,
) where
    M: crate::SignalMessage,
    F: FnMut(u64, TimerEvent<M>, &mut TimerWheel, &mut WheelData<M>),
{
    if let Some(timeout) = data.timeout_start(index) {
        (fire)(
            timeout.id,
            TimerEvent {
                timer: index.to_word(),
                payload: timeout.payload,
                port_receiver: timeout.port_receiver,
            },
            wheel,
            data,
        );
        data.unlink_bif_target(index);
    }
    if high_level {
        // Port of erts/emulator/beam/erl_hl_timer.c (hlt_timeout), OTP-29.1.1.
        index.set_time_parent_word(NOT_IN_TABLE);
    }
    data.timeout_finish(index);
}

// Port of erts/emulator/beam/erl_hl_timer.c (hlt_service_timeout), OTP-29.1.1.
fn hlt_service_timeout<M, F>(data: &mut WheelData<M>, fire: &mut F, wheel: &mut TimerWheel)
where
    M: crate::SignalMessage,
    F: FnMut(u64, TimerEvent<M>, &mut TimerWheel, &mut WheelData<M>),
{
    let timer = data.next_timeout.expect("service timer has a next timeout");
    debug_assert!(data.yielding.root.is_none_or(|root| root == timer));
    debug_assert!(timer.get().deadline() <= data.now);

    if data.yielding.root.is_none() {
        data.time_tree.delete(timer);
        timer.set_time_parent_word(NOT_IN_TABLE);
    }

    let mut state = data.yielding.state;
    let yielding = if timer.time_same_time().is_none() && data.yielding.root.is_none() {
        false
    } else {
        same_time_list_foreach_destroy_yielding(timer, &mut state, TIMEOUT_YIELD_LIMIT, |index| {
            timeout_entry(data, fire, wheel, index, true);
        })
    };
    data.yielding.state = state;

    if yielding {
        data.yielding.root = Some(timer);
    } else {
        data.yielding.root = None;
        timeout_entry(data, fire, wheel, timer, true);
        data.next_timeout = data.time_tree.smallest();
    }

    if let Some(next) = data.next_timeout {
        wheel.set_timer(
            data.service_timer.as_ref(),
            timer_timeout,
            SERVICE_TIMER_ARG,
            next.get().deadline().min(i64::MAX as u64) as i64,
        );
    }
}

struct ServiceTimeoutContext<'a, M: crate::SignalMessage, F> {
    data: &'a mut WheelData<M>,
    fire: &'a mut F,
}

impl<M, F> TimeoutContext for ServiceTimeoutContext<'_, M, F>
where
    M: crate::SignalMessage,
    F: FnMut(u64, TimerEvent<M>, &mut TimerWheel, &mut WheelData<M>),
{
    fn timeout(&mut self, wheel: &mut TimerWheel, arg: *mut ()) {
        if arg == SERVICE_TIMER_ARG {
            hlt_service_timeout(self.data, self.fire, wheel);
        } else {
            let index = TimerPtr::<M>::from_arg(arg);
            timeout_entry(self.data, self.fire, wheel, index, false);
        }
    }
}

// Port of erts/emulator/beam/erl_hl_timer.c (tw_proc_timeout, tw_bif_timer_timeout,
// tw_callback_timeout, hlt_service_timeout), OTP-29.1.1. These run inside time.c's wheel walk.
fn timer_timeout(wheel: &mut TimerWheel, esdp: &mut dyn TimeoutContext, arg: *mut ()) {
    esdp.timeout(wheel, arg);
}

/// The timer service of one scheduler (`ErtsHLTimerService`) with its timer wheel
/// (`esdp->timer_wheel`). The scheduler serializes requests from other threads into it.
pub(crate) struct Wheel<M: crate::SignalMessage> {
    /// Declared first: dropping the wheel unlinks the timers before the entries go.
    tw: TimerWheel,
    data: WheelData<M>,
}

impl<M: crate::SignalMessage> Deref for Wheel<M> {
    type Target = WheelData<M>;

    fn deref(&self) -> &Self::Target {
        &self.data
    }
}

impl<M: crate::SignalMessage> DerefMut for Wheel<M> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.data
    }
}

impl<M: crate::SignalMessage> Wheel<M> {
    // Port of erts/emulator/beam/erl_hl_timer.c (erts_create_timer_service) and time.c
    // (erts_create_timer_wheel), OTP-29.1.1. Created on the scheduler's own thread, as
    // erts_sched_init_time_sup does.
    pub(crate) fn new(now: u64, schedule_cleanup: ScheduleLaterCleanup) -> Self {
        Self {
            tw: TimerWheel::new(now as i64),
            data: WheelData {
                service_timer: Box::pin(TWheelTimer::new()),
                time_tree: TimerTree::new(),
                next_timeout: None,
                yielding: ErtsYieldingTimeoutState {
                    root: None,
                    state: SameTimeListYieldState::default(),
                },
                btm_tree: BtmTree::default(),
                entry_count: 0,
                schedule_cleanup,
                _timers: std::marker::PhantomData,
                now,
                worker: 0,
            },
        }
    }

    pub(crate) fn for_worker(mut self, worker: usize) -> Self {
        self.worker = worker;
        self
    }

    /// The timer of `id` while still set: a BIF timer is in `btm_tree` (`btm_rbt_lookup`)
    /// until it times out or its cancel is cleaned up; a triggered timer of another kind is
    /// already timing out.
    fn index_for_id(&self, id: u64) -> Option<TimerPtr<M>> {
        self.btm_tree.lookup_timer(id)
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (create_tw_timer, create_hl_timer), OTP-29.1.1:
    // a timeout below ERTS_TIMER_WHEEL_MSEC goes into the wheel, a later one into the time tree.
    pub(crate) fn insert(&mut self, id: u64, deadline: u64, payload: TimerPayload<M>) {
        self.data.insert_on(&mut self.tw, id, deadline, payload);
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (setup_bif_timer: create_timer), OTP-29.1.1.
    pub(crate) fn insert_bif_timer(
        &mut self,
        id: u64,
        position: TimeoutPos,
        payload: TimerPayload<M>,
    ) -> TimerPtr<M> {
        self.data
            .insert_with_port_receiver(&mut self.tw, id, position, payload, None)
    }

    /// A receive timer; returns the `ErtsTimer *` word for `c_p->common.timer`.
    // Port of erts/emulator/beam/erl_hl_timer.c (set_proc_timer_common -> create_tw_timer /
    // create_hl_timer), OTP-29.1.1.
    pub(crate) fn insert_proc(&mut self, deadline: u64, pid: Pid) -> u64 {
        self.data.insert_proc_on(&mut self.tw, deadline, pid)
    }

    /// Insert a port timer whose `Port *` receiver is stored in `ErtsTmrHead`.
    // Port of erts/emulator/beam/erl_hl_timer.c (create_tw_timer, create_hl_timer), OTP-29.1.1.
    pub(crate) fn insert_port(&mut self, deadline: u64, receiver: PortTimerReceiver) -> u64 {
        self.data.insert_port_on(&mut self.tw, deadline, receiver)
    }

    /// Inserts the timer's process-tree node under the receiver's BTM lock.
    // Port of erts/emulator/beam/erl_hl_timer.c:1804-1841 (`setup_bif_timer`), OTP-29.1.1.
    pub(crate) fn link_bif_target(
        index: TimerPtr<M>,
        owner: BifTimerOwner<M>,
        tree: &mut BifTimerTree<M>,
    ) {
        let mut entry = index.get_mut();
        let mut node = entry.as_mut().bif_node();
        node.as_mut().set_owner(owner);
        node.as_ref().get_ref().retain_timer_btm_reference();
        tree.insert(node);
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (create_paused_bif_timer), OTP-29.1.1.
    pub(crate) fn create_paused_bif_timer(
        index: TimerPtr<M>,
        paused: &mut crate::PausedBifTimers<M>,
        now: impl FnOnce() -> u64,
    ) {
        let mut entry = index.get_mut();
        let payload = entry
            .as_mut()
            .take_payload()
            .expect("new BIF timer message");
        paused
            .list
            .push((entry.deadline().saturating_sub(now()), payload));
    }

    /// setup_bif_timer discarded a timer before it published a receiver-tree reference.
    // Port of erts/emulator/beam/erl_hl_timer.c (setup_bif_timer: btm_rbt_delete,
    // free_message_buffer, cancel_tw_timer/hlt_delete_timer, timer_destroy), OTP-29.1.1.
    pub(crate) fn discard_unlinked_bif_timer(&mut self, index: TimerPtr<M>) {
        self.btm_tree.delete_timer(index);
        drop(index.get_mut().take_payload());
        self.cancel_wheel(index);
        index.destroy();
    }

    fn cancel_wheel(&mut self, index: TimerPtr<M>) {
        let Wheel { tw, data } = self;
        if index.get().hlt() {
            data.delete_hl_timer(tw, index);
        } else {
            tw.cancel_timer(index.get().tw());
        }
        data.entry_count -= 1;
    }

    // Port of erts/emulator/beam/erl_hl_timer.c:2210-2248, OTP-29.1.1.
    #[cfg(test)]
    pub(crate) fn cancel(&mut self, id: u64) -> Option<u64> {
        let now = self.now;
        self.access_btm(id, true, || now)
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (access_btm, cancel_bif_timer), OTP-29.1.1.
    pub(crate) fn access_btm(
        &mut self,
        id: u64,
        cancel: bool,
        now: impl FnOnce() -> u64,
    ) -> Option<u64> {
        let index = self.index_for_id(id)?;
        let (remaining, unlinked) = index.access_btm(cancel, now)?;
        if !cancel {
            return Some(remaining);
        }
        self.btm_tree.delete_timer(index);
        if unlinked {
            let last = index.get().release_handle_reference();
            debug_assert!(!last, "the wheel still retains the timer");
        }
        self.cancel_wheel(index);
        self.release_entry(index);
        Some(remaining)
    }

    /// Clean up a timer canceled on its owner's behalf (the receiver's cancel of its receive
    /// timer, a won BIF-timer cancel), queued or local: out of `btm_tree`, off the wheel or
    /// the time tree with the wheel's reference, then the canceller's reference dropped. A
    /// timer whose timeout ran meanwhile has already left the wheel and dropped that one.
    // Port of erts/emulator/beam/erl_hl_timer.c (cleanup_sched_local_canceled_timer, called by
    // continue_cancel_ptimer, exit_cancel_bif_timer, access_btm and handle_canceled_queue),
    // OTP-29.1.1.
    pub(crate) fn cleanup_canceled(&mut self, index: TimerPtr<M>) {
        debug_assert_eq!(index.sid(), self.worker + 1);
        self.btm_tree.delete_timer(index);
        if index.get().wheel_active() {
            self.cancel_wheel(index);
            self.release_entry(index);
        }
        if index.get().release_handle_reference() {
            self.retire(index);
        }
    }

    /// Messages of the active BIF timers (`send_after`, `start_timer`) of this service, for the
    /// debug node-reference accounting.
    // Port of erts/emulator/beam/erl_hl_timer.c (debug_btm_foreach: only an active timer's
    // message is reported), OTP-29.1.1.
    pub(crate) fn bif_timer_messages(&self) -> Vec<&M> {
        let mut messages = Vec::new();
        self.btm_tree.for_each_timer(|index| {
            let entry = index.get();
            if entry.bif_node_ref().is_active()
                && let Some(message) = entry.get_ref().payload().and_then(payload_message)
            {
                messages.push(message);
            }
        });
        messages
    }

    #[cfg(test)]
    pub(crate) fn remaining(&mut self, id: u64) -> Option<u64> {
        let now = self.now;
        self.access_btm(id, false, || now)
    }

    pub(crate) fn has_timers(&self) -> bool {
        self.entry_count != 0
    }

    /// The cached next timeout time (`erts_next_timeout_time(esdp->next_tmo_ref)`): the
    /// scheduler bumps the timers once its time reaches it.
    #[inline]
    pub(crate) fn next_timeout_time(&self) -> u64 {
        self.tw.next_timeout_time().max(0) as u64
    }

    /// Port of erts/emulator/beam/time.c (erts_check_next_timeout_time), OTP-29.1.1.
    pub(crate) fn check_next_timeout_time(&mut self, now: impl FnOnce() -> u64) -> u64 {
        self.tw
            .check_next_timeout_time(|| now().min(i64::MAX as u64) as i64)
            .max(0) as u64
    }

    /// Port of erts/emulator/beam/time.c:784 (erts_bump_timers), OTP-29.1.1: every service
    /// timeout runs from `timeout_timer` during the at-once, soon-wheel, or later-wheel walk.
    /// The callback order and yield points are therefore the wheel's own order and boundaries.
    pub(crate) fn bump_timers<F>(&mut self, now: u64, fire: &mut F)
    where
        F: FnMut(u64, TimerEvent<M>, &mut TimerWheel, &mut WheelData<M>),
    {
        let Self { tw, data } = self;
        data.now = data.now.max(now);
        let mut context = ServiceTimeoutContext { data, fire };
        tw.bump_timers(now.min(i64::MAX as u64) as i64, &mut context);
    }
}

/// Runtime teardown: the timers still in the service are unlinked and freed. erts never tears a
/// timer service down; with the scheduler gone no thread can reach them.
impl<M: crate::SignalMessage> Drop for Wheel<M> {
    fn drop(&mut self) {
        // The timers the service still holds are the ones in the wheel and in the time tree.
        let mut timers = Vec::new();
        self.tw.debug_foreach(timer_timeout, |_, arg| {
            if arg != SERVICE_TIMER_ARG {
                timers.push(TimerPtr::<M>::from_arg(arg));
            }
        });
        self.time_tree.for_each(|representative| {
            timers.push(representative);
            same_time_list_foreach(representative.time_same_time(), |timer| timers.push(timer));
        });
        if let Some(root) = self.yielding.root {
            timers.push(root);
            same_time_list_foreach(root.time_same_time(), |timer| timers.push(timer));
        }
        for index in timers {
            self.unlink_bif_target(index);
            if !index.get().hlt() && index.get().tw().is_active() {
                self.tw.cancel_timer(index.get().tw());
            }
            index.destroy();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Barrier, mpsc};

    struct DropMessage(Arc<AtomicBool>);

    impl Drop for DropMessage {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    impl crate::SignalMessage for DropMessage {
        type MonitorData = crate::EmptyMonitorData;
        type Tracer = ();
        type TraceSession = std::sync::Arc<dyn std::any::Any + Send + Sync>;
        type TraceSessionOwner = std::sync::Arc<dyn std::any::Any + Send + Sync>;
        type MonitorHalf = ();
        type SysTask = ();

        fn monitor_reference(_: &Self::MonitorHalf) -> u64 {
            0
        }

        fn trace_session_owner(session: &Self::TraceSession) -> Option<Self::TraceSessionOwner> {
            Some(std::sync::Arc::clone(session))
        }
    }

    #[test]
    fn rb_tree_insert_delete_fixups_preserve_invariants() {
        let mut wheel = test_wheel(0);
        let mut keys: Vec<u64> = (1..=2_000).collect();
        let mut seed = 0x1234_5678_u64;
        for i in (1..keys.len()).rev() {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            keys.swap(i, seed as usize % (i + 1));
        }
        for key in &keys {
            wheel.insert(
                refn(*key),
                TIMER_WHEEL_MSEC as u64 + *key,
                TimerPayload::Message(Pid::new(0, 0), *key as u32, true),
            );
            wheel.time_tree.validate();
        }
        for key in keys {
            wheel.cancel(refn(key)).expect("timer remains in the tree");
            wheel.time_tree.validate();
        }
        similar_asserts::assert_eq!(wheel.time_tree.root(), None);
        similar_asserts::assert_eq!(thread_progress(), 2_000);
    }

    /// A scheduled later-op: `lop->func` and `lop->data`.
    type LaterOp = (fn(*mut ()), *mut ());

    thread_local! {
        /// The later-ops this test thread scheduled, waiting for "thread progress".
        static LATER_OPS: std::cell::RefCell<Vec<LaterOp>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    fn test_schedule_cleanup(
        func: fn(*mut ()),
        data: *mut (),
        _lop: *mut crate::thr_progress::ErtsThrPrgrLaterOp,
        _size: usize,
    ) -> bool {
        LATER_OPS.with_borrow_mut(|ops| ops.push((func, data)));
        true
    }

    /// Thread progress reached: run the scheduled later-ops.
    fn thread_progress() -> usize {
        let ops = LATER_OPS.take();
        let count = ops.len();
        for (func, data) in ops {
            func(data);
        }
        count
    }

    fn pending_cleanup_ops() -> usize {
        LATER_OPS.with_borrow(Vec::len)
    }

    /// `btm.refn` of the BIF timer made with reference number `n`: every BIF timer has one.
    const fn refn(n: u64) -> u64 {
        n | REF_KEY_TIMER_BIT
    }

    fn test_wheel(now: u64) -> Wheel<u32> {
        Wheel::new(now, test_schedule_cleanup)
    }

    #[test]
    fn remote_cancellation_waits_for_queue_progress_and_timer_reclamation_progress() {
        let progress = Arc::new(crate::thr_progress::ThrProgress::new(2));
        let freed = Arc::new(AtomicBool::new(false));
        let mut wheel = Wheel::new(0, test_schedule_cleanup).for_worker(0);
        let timer_id = refn(77);
        wheel.insert(
            timer_id,
            100,
            TimerPayload::Message(Pid::new(1, 1), DropMessage(Arc::clone(&freed)), false),
        );
        let timer = wheel.index_for_id(timer_id).expect("inserted timer");
        timer.get().bif_node_ref().retain_timer_btm_reference();
        let timer_word = timer.to_word();
        let service = crate::TimerService {
            canceled_queue: CanceledTimerQueue::new(),
            wheel: std::cell::UnsafeCell::new(wheel),
        };
        service.canceled_queue.init(progress.current_value());

        // Each process stays alive until both have cancelled: a process that exits first
        // cancels its own timer (erl_hl_timer.c erts_cancel_proc_timers via erts_do_exit_process),
        // and the peer's cancel_timer then returns false in erts too.
        let reference = Command::new("timeout")
            .args([
                "60",
                "erl",
                "+S",
                "2:2",
                "-noshell",
                "-eval",
                "Parent=self(), A=spawn_opt(fun() -> receive {peer,B} -> R=erlang:send_after(60000,self(),tick), B!{timer,self(),R}, receive {timer,_,Other} -> C=erlang:cancel_timer(Other), Parent!{done,is_reference(R),is_integer(C)}, receive stop -> ok end end end end,[{scheduler,1}]), B=spawn_opt(fun() -> receive {peer,A} -> R=erlang:send_after(60000,self(),tick), A!{timer,self(),R}, receive {timer,_,Other} -> C=erlang:cancel_timer(Other), Parent!{done,is_reference(R),is_integer(C)}, receive stop -> ok end end end end,[{scheduler,2}]), A!{peer,B}, B!{peer,A}, D1=receive {done,X1,Y1}->{X1,Y1} end, D2=receive {done,X2,Y2}->{X2,Y2} end, A!stop, B!stop, io:format(\"~tp\",[lists:sort([D1,D2])]), halt().",
            ])
            .output();
        match reference {
            Ok(output) if output.status.success() => {
                similar_asserts::assert_eq!(
                    String::from_utf8_lossy(&output.stdout).trim(),
                    "[{true,true},{true,true}]"
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("OTP differential unavailable: erl is not on PATH");
            }
            other => panic!("OTP cross-scheduler cancel_timer probe failed: {other:?}"),
        }

        let barrier = Arc::new(Barrier::new(2));
        let target = std::sync::atomic::AtomicU64::new(0);
        let (ready_tx, ready_rx) = mpsc::channel();
        let (first, last) = std::thread::scope(|scope| {
            let progress_ref = Arc::clone(&progress);
            let queue_ref = &service.canceled_queue;
            let barrier_ref = Arc::clone(&barrier);
            let freed_ref = &freed;
            let target_ref = &target;
            scope.spawn(move || {
                let managed = crate::thr_progress::register_managed_thread(
                    &progress_ref,
                    1,
                    Arc::new(crate::ssi::ErtsSchedulerSleepInfo::new(
                        0,
                        crate::sched_poll_interrupt,
                    )),
                );
                let timer = TimerPtr::<DropMessage>::from_word(timer_word);
                similar_asserts::assert_eq!(timer.access_btm(true, || 0), Some((100, false)));
                assert!(freed_ref.load(Ordering::SeqCst));
                raw::cq_enqueue(queue_ref, timer, -1);
                ready_tx.send(()).unwrap();
                for _ in 0..8 {
                    barrier_ref.wait();
                    let target = target_ref.load(Ordering::SeqCst);
                    while progress_ref.current_value() < target {
                        crate::thr_progress::scheduler_progress(&managed, &mut ());
                        std::thread::yield_now();
                    }
                    barrier_ref.wait();
                }
                crate::thr_progress::unregister_managed_thread();
            });

            let managed = crate::thr_progress::register_managed_thread(
                &progress,
                0,
                Arc::new(crate::ssi::ErtsSchedulerSleepInfo::new(
                    0,
                    crate::sched_poll_interrupt,
                )),
            );
            ready_rx.recv().unwrap();
            let handle = || {
                handle_canceled_queue::<DropMessage>(
                    &service.canceled_queue,
                    &service,
                    &progress,
                    &managed,
                    true,
                    100,
                    |timer| {
                        with_scheduler_timer_service(&service, |wheel| {
                            wheel.cleanup_canceled(timer);
                        });
                    },
                )
            };
            let first = handle();

            let mut last_need_thr_progress = first.need_thr_progress;
            // erl_thr_progress.c: only the leader advances the value, once every other managed
            // thread confirmed it, and erts schedulers keep updating until it does. A round
            // with a fixed number of updates can end with the leader done before the other
            // thread confirmed, so each round runs until the value moved two steps.
            for _ in 0..8 {
                target.store(progress.later_value(), Ordering::SeqCst);
                barrier.wait();
                while progress.current_value() < target.load(Ordering::SeqCst) {
                    crate::thr_progress::scheduler_progress(&managed, &mut ());
                    std::thread::yield_now();
                }
                barrier.wait();
                last_need_thr_progress = handle().need_thr_progress;
            }
            (first.need_thr_progress, last_need_thr_progress)
        });
        assert!(first);
        assert!(!last);
        assert!(freed.load(Ordering::SeqCst));
        // The timer remains addressable with refc zero until the scheduled later-op runs.
        similar_asserts::assert_eq!(pending_cleanup_ops(), 1);
        similar_asserts::assert_eq!(
            TimerPtr::<DropMessage>::from_word(timer_word)
                .get()
                .references(),
            0
        );
        similar_asserts::assert_eq!(thread_progress(), 1);
        similar_asserts::assert_eq!(pending_cleanup_ops(), 0);
        crate::thr_progress::unregister_managed_thread();
    }

    fn drain(wheel: &mut Wheel<u32>, now: u64) -> Vec<u64> {
        let mut ids = Vec::new();
        wheel.bump_timers(now, &mut |id, _, _, _| ids.push(id));
        ids
    }

    fn bump(wheel: &mut Wheel<u32>, now: u64) -> Vec<u64> {
        let mut ids = Vec::new();
        loop {
            ids.extend(drain(wheel, now));
            if wheel.next_timeout_time() > now || !wheel.has_timers() {
                return ids;
            }
        }
    }

    #[test]
    fn deadlines_and_cancel() {
        let pid = Pid::new(0, 0);
        let mut wheel = test_wheel(0);
        wheel.insert(refn(1), 1, TimerPayload::Message(pid, 1, true));
        wheel.insert(refn(2), 257, TimerPayload::Message(pid, 2, true));
        wheel.insert(refn(3), 65_537, TimerPayload::Message(pid, 3, true));
        similar_asserts::assert_eq!(wheel.cancel(refn(3)), Some(65_537));
        similar_asserts::assert_eq!(bump(&mut wheel, 1), [refn(1)]);
        similar_asserts::assert_eq!(wheel.remaining(refn(2)), Some(256));
        similar_asserts::assert_eq!(bump(&mut wheel, 256), Vec::<u64>::new());
        similar_asserts::assert_eq!(bump(&mut wheel, 257), [refn(2)]);
    }

    #[test]
    fn process_exit_retires_each_timer_targeting_that_process() {
        let target = Pid::new(3, 1);
        let other = Pid::new(4, 1);
        let mut wheel = test_wheel(0);
        wheel.insert(refn(1), 10, TimerPayload::Message(target, 1, false));
        wheel.insert(refn(2), 20, TimerPayload::Message(target, 2, true));
        wheel.insert(refn(3), 30, TimerPayload::Message(other, 3, false));

        // exit_cancel_bif_timer: the won cancel passes the process tree's reference to the
        // owner's cleanup.
        for id in [refn(1), refn(2)] {
            let index = wheel.index_for_id(id).unwrap();
            index.get().bif_node_ref().retain_timer_btm_reference();
            assert!(index.get().bif_node_ref().cancel());
            wheel.cleanup_canceled(index);
        }
        similar_asserts::assert_eq!(thread_progress(), 2);
        similar_asserts::assert_eq!(wheel.remaining(refn(1)), None);
        similar_asserts::assert_eq!(wheel.remaining(refn(2)), None);
        similar_asserts::assert_eq!(wheel.remaining(refn(3)), Some(30));
    }

    #[test]
    fn read_timer_ignores_a_canceled_timer_awaiting_owner_cleanup() {
        let target = Pid::new(3, 1);
        let mut wheel = test_wheel(0);
        wheel.insert(refn(1), 10, TimerPayload::Message(target, 1, false));
        let index = wheel.index_for_id(refn(1)).unwrap();
        index.get().bif_node_ref().retain_timer_btm_reference();
        assert!(index.get().bif_node_ref().cancel());

        similar_asserts::assert_eq!(wheel.remaining(refn(1)), None);
        wheel.cleanup_canceled(index);
        similar_asserts::assert_eq!(thread_progress(), 1);
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (set_proc_timer_common, tw_proc_timeout,
    // continue_cancel_ptimer -> cleanup_sched_local_canceled_timer), OTP-29.1.1: a receive
    // timer holds one reference for the wheel and one for `c_p->common.timer`; the timeout that
    // wins the word drops both, a cancel drops both through the owner's cleanup.
    #[test]
    fn receive_timer_handle_holds_a_reference_until_timeout_or_cancel() {
        let pid = Pid::new(3, 1);
        let mut wheel = test_wheel(0).for_worker(4);

        let timed_out = wheel.insert_proc(10, pid);
        let canceled = wheel.insert_proc(20, pid);
        let lost = wheel.insert_proc(30, pid);
        for tmr in [timed_out, canceled, lost] {
            similar_asserts::assert_eq!(TimerPtr::<u32>::from_word(tmr).sid(), 5);
            similar_asserts::assert_eq!(TimerPtr::<u32>::from_word(tmr).get().references(), 2);
        }

        // The timeout wins the word: the handle's reference goes with the wheel's.
        let mut fired = Vec::new();
        wheel.bump_timers(10, &mut |_, event, _, data| {
            fired.push(event.timer);
            data.release_ptimer_handle(event.timer);
        });
        similar_asserts::assert_eq!(fired, [timed_out]);
        similar_asserts::assert_eq!(thread_progress(), 1);

        // The receiver cancels first: the owner's cleanup unlinks it and drops both.
        wheel.cleanup_canceled(TimerPtr::<u32>::from_word(canceled));
        similar_asserts::assert_eq!(thread_progress(), 1);
        similar_asserts::assert_eq!(drain(&mut wheel, 25), Vec::<u64>::new());

        // The receiver's cancel is queued while the timeout runs and loses the word: the
        // timeout drops only the wheel's reference, the queued cleanup the handle's.
        let mut fired = Vec::new();
        wheel.bump_timers(30, &mut |_, event, _, _| fired.push(event.timer));
        similar_asserts::assert_eq!(fired, [lost]);
        similar_asserts::assert_eq!(thread_progress(), 0);
        wheel.cleanup_canceled(TimerPtr::<u32>::from_word(lost));
        similar_asserts::assert_eq!(thread_progress(), 1);
        assert!(!wheel.has_timers());
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (create_tw_timer with ERTS_TMR_PORT, refc 2;
    // tw_port_timeout; erts_cancel_port_timer -> continue_cancel_ptimer), OTP-29.1.1: a port
    // timer is reached through `prt->common.timer`, whose word holds the second reference.
    #[test]
    fn port_timer_handle_holds_a_reference_until_timeout_or_cancel() {
        fn receiver() -> PortTimerReceiver {
            raw::port_timer_receiver_tests::test_port_receiver(1).0
        }
        let mut wheel = test_wheel(0).for_worker(1);
        let timed_out = wheel.insert_port(10, receiver());
        let canceled = wheel.insert_port(20, receiver());
        for tmr in [timed_out, canceled] {
            similar_asserts::assert_eq!(TimerPtr::<u32>::from_word(tmr).sid(), 2);
            similar_asserts::assert_eq!(TimerPtr::<u32>::from_word(tmr).get().references(), 2);
        }

        // port_timeout_common wins the word: the handle's reference goes with the wheel's.
        let mut fired = Vec::new();
        wheel.bump_timers(10, &mut |_, event, _, data| {
            fired.push(event.timer);
            let receiver = event.port_receiver.expect("a port timer has its receiver");
            if receiver.timeout(event.timer) {
                data.release_ptimer_handle(event.timer);
            }
        });
        similar_asserts::assert_eq!(fired, [timed_out]);
        similar_asserts::assert_eq!(thread_progress(), 1);

        // The port cancels first: the owner's cleanup unlinks it and drops both.
        wheel.cleanup_canceled(TimerPtr::<u32>::from_word(canceled));
        similar_asserts::assert_eq!(thread_progress(), 1);
        assert!(!wheel.has_timers());
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (timer_pre_dec_refc, hl_timer_dec_refc), OTP-29.1.1:
    // the process-tree reference keeps a timer the wheel no longer holds.
    #[test]
    fn process_tree_reference_keeps_the_timer_after_wheel_removal() {
        // A BIF timer: in `btm_tree` by its reference until the cancel takes it out.
        let id = refn(1);
        let target = Pid::new(3, 1);
        let mut wheel = test_wheel(0);
        wheel.insert(id, 10, TimerPayload::Message(target, 1, false));
        let index = wheel.index_for_id(id).unwrap();
        index.get().bif_node_ref().retain_timer_btm_reference();

        similar_asserts::assert_eq!(wheel.cancel(id), Some(10));
        similar_asserts::assert_eq!(wheel.index_for_id(id), None);
        similar_asserts::assert_eq!(thread_progress(), 0);
        // exit_cancel_bif_timer: the process tree drops the last reference and schedules the
        // destroy itself.
        assert!(index.get().bif_node_ref().release_timer_btm_reference());
        index
            .get_mut()
            .bif_node()
            .destroy_released_timer(test_schedule_cleanup);
        similar_asserts::assert_eq!(thread_progress(), 1);
    }

    #[test]
    fn bif_timers_are_found_by_reference_until_they_time_out() {
        let target = Pid::new(3, 1);
        let mut wheel = test_wheel(0);
        let ids = [5u64, 1, 9, 3, 7].map(refn);
        for (n, id) in ids.iter().enumerate() {
            wheel.insert(
                *id,
                10 + n as u64,
                TimerPayload::Message(target, n as u32, false),
            );
        }
        for id in ids {
            similar_asserts::assert_eq!(wheel.index_for_id(id).map(|t| t.get().id()), Some(id));
        }
        similar_asserts::assert_eq!(wheel.bif_timer_messages().len(), 5);
        similar_asserts::assert_eq!(drain(&mut wheel, 11), [ids[0], ids[1]]);
        similar_asserts::assert_eq!(wheel.index_for_id(ids[0]), None);
        similar_asserts::assert_eq!(wheel.remaining(ids[2]), Some(1));
        similar_asserts::assert_eq!(wheel.bif_timer_messages().len(), 3);
        similar_asserts::assert_eq!(thread_progress(), 2);
    }

    #[test]
    fn timeout_callback_retires_the_bif_timer_before_cancel() {
        let target = Pid::new(3, 1);
        let mut wheel = test_wheel(0);
        wheel.insert(refn(1), 1, TimerPayload::Message(target, 1, false));
        let mut fired = Vec::new();
        wheel.bump_timers(1, &mut |id, _, _, _| fired.push(id));
        similar_asserts::assert_eq!(fired, [refn(1)]);
        assert!(wheel.cancel(refn(1)).is_none());
        assert!(!wheel.has_timers());
    }

    #[test]
    fn time_tree_timers_fire_through_the_service_timer_in_order() {
        let pid = Pid::new(0, 0);
        let mut wheel = test_wheel(0);
        let deadline = TIMER_WHEEL_MSEC as u64 + 100;
        for id in (1..=3).map(refn) {
            wheel.insert(id, deadline, TimerPayload::Message(pid, 0, true));
        }
        wheel.insert(refn(4), deadline + 5, TimerPayload::Message(pid, 4, true));
        wheel.insert(refn(5), 50, TimerPayload::Message(pid, 5, true));
        similar_asserts::assert_eq!(
            (1..=5)
                .map(refn)
                .filter(|&id| wheel.index_for_id(id).unwrap().get().hlt())
                .count(),
            4
        );
        similar_asserts::assert_eq!(wheel.cancel(refn(2)), Some(deadline));
        similar_asserts::assert_eq!(bump(&mut wheel, 50), [refn(5)]);
        assert!(wheel.check_next_timeout_time(|| 50) <= deadline);
        similar_asserts::assert_eq!(bump(&mut wheel, deadline - 1), Vec::<u64>::new());
        similar_asserts::assert_eq!(bump(&mut wheel, deadline), [refn(3), refn(1)]);
        similar_asserts::assert_eq!(wheel.remaining(refn(4)), Some(5));
        similar_asserts::assert_eq!(bump(&mut wheel, deadline + 5), [refn(4)]);
        assert!(!wheel.has_timers());
        assert!(!wheel.service_timer.is_active());
    }

    #[test]
    fn deleting_a_same_time_representative_promotes_the_last_list_timer() {
        let mut wheel = test_wheel(0);
        let deadline = TIMER_WHEEL_MSEC as u64 + 100;
        for id in 1..=3 {
            wheel.insert(
                refn(id),
                deadline,
                TimerPayload::Message(Pid::new(0, 0), id as u32, true),
            );
        }

        wheel.cancel(refn(1)).expect("representative is active");
        wheel.time_tree.validate();
        similar_asserts::assert_eq!(
            wheel.next_timeout.map(|timer| timer.get().id()),
            Some(refn(3))
        );
        similar_asserts::assert_eq!(
            wheel.time_tree.smallest().map(|timer| timer.get().id()),
            Some(refn(3))
        );

        let mut fired = Vec::new();
        wheel.bump_timers(deadline, &mut |id, _, _, _| fired.push(id));
        similar_asserts::assert_eq!(fired, [refn(2), refn(3)]);
        assert!(wheel.time_tree.root().is_none());
        similar_asserts::assert_eq!(thread_progress(), 3);
    }

    #[test]
    fn same_time_time_tree_yields_after_one_hundred_before_the_representative() {
        let mut wheel = test_wheel(0);
        let deadline = TIMER_WHEEL_MSEC as u64 + 100;
        for id in 1..=205 {
            wheel.insert(
                refn(id),
                deadline,
                TimerPayload::Message(Pid::new(0, 0), id as u32, true),
            );
        }

        let mut fired = Vec::new();
        let mut observed_yield_root = false;
        wheel.bump_timers(deadline, &mut |id, _, _, data| {
            fired.push(id);
            if id == refn(102) {
                observed_yield_root =
                    data.yielding.root.map(|timer| timer.get().id()) == Some(refn(1));
            }
        });
        similar_asserts::assert_eq!(fired, (2..=205).chain([1]).map(refn).collect::<Vec<_>>(),);
        assert!(
            observed_yield_root,
            "next service callback sees the yielded representative"
        );
        assert!(wheel.yielding.root.is_none());
        assert!(wheel.next_timeout.is_none());
        assert!(!wheel.service_timer.is_active());
        similar_asserts::assert_eq!(thread_progress(), 205);
    }

    #[test]
    fn a_large_bump_yields_and_continues_in_order() {
        let pid = Pid::new(0, 0);
        let mut wheel = test_wheel(0);
        let deadline = 16_384 + 123;
        for id in (1..=20_050).map(refn) {
            wheel.insert(id, deadline, TimerPayload::Message(pid, 1, true));
        }
        let mut ids = drain(&mut wheel, deadline);
        assert!(ids.len() < 20_050);
        assert!(wheel.next_timeout_time() <= deadline);
        ids.extend(bump(&mut wheel, deadline));
        similar_asserts::assert_eq!(ids, (1..=20_050).map(refn).collect::<Vec<_>>());
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (access_btm), OTP-29.1.1: a timer whose
    // timeout started cannot be canceled or read, even before its timeout has run.
    #[test]
    fn a_triggered_timer_is_no_longer_cancelable() {
        let pid = Pid::new(0, 0);
        let mut wheel = test_wheel(0);
        wheel.insert(refn(1), 5, TimerPayload::Message(pid, 1, true));
        wheel.insert(refn(2), 5, TimerPayload::Message(pid, 2, true));
        let mut fired = Vec::new();
        wheel.bump_timers(5, &mut |id, _, _, _| fired.push(id));
        similar_asserts::assert_eq!(fired, [refn(1), refn(2)]);
        assert!(wheel.cancel(refn(2)).is_none());
        similar_asserts::assert_eq!(wheel.remaining(refn(2)), None);
        assert!(!wheel.has_timers());
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (schedule_tw_timer_destroy,
    // scheduled_tw_timer_destroy), OTP-29.1.1: each timer is its own allocation, freed by a
    // later-op only after thread progress, never reused while a reader may still hold it.
    #[test]
    fn timers_are_freed_by_a_later_op_after_timeout_and_cancel() {
        let pid = Pid::new(0, 0);
        let mut wheel = test_wheel(0);
        for round in 0..10u64 {
            for id in 0..100 {
                let id = refn(round * 1000 + id);
                wheel.insert(id, round * 10 + 5, TimerPayload::Message(pid, 0, true));
            }
            for id in 0..50 {
                wheel.cancel(refn(round * 1000 + id));
            }
            similar_asserts::assert_eq!(bump(&mut wheel, round * 10 + 5).len(), 50);
            similar_asserts::assert_eq!(thread_progress(), 100);
        }
        assert!(!wheel.has_timers());
    }
}
