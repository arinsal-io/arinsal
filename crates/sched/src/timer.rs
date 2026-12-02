//! The scheduler's timer service on top of its timer wheel.
//!
//! Port of erts/emulator/beam/erl_hl_timer.c (the timer service: `ErtsHLTimerService` with its
//! wheel timers, the time tree of timers too far ahead for the wheel and the service timer that
//! fires the earliest of them), OTP-29.1.1. The wheel itself is [`crate::twheel`] (time.c).

mod cq;
mod raw;

use std::{cell::RefCell, pin::Pin, sync::atomic::Ordering};

use crate::twheel::{TIMER_WHEEL_MSEC, TWheelTimer, TimerWheel};

pub(crate) use cq::CanceledTimerQueue;
pub(crate) use raw::{ScheduleLaterCleanup, scheduler_timer_wheel};

pub use arinsal_drv::PortTimerReceiver;
pub(crate) use raw::BifTimerYieldCursor;
pub use raw::BifTimerYieldState;
use raw::BtmTree;
pub(crate) use raw::{BifTimerTree, TimerPtr, handle_canceled_queue, queue_canceled_timer};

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
pub(crate) fn erts_hl_timer_init<T: crate::Task>(schedulers: usize) {
    raw::init_tw_timer_alloc(schedulers);
    raw::init_bif_timer_pre_alloc::<T>(schedulers);
}

impl<T: crate::Task> crate::RunCtx<'_, T> {
    /// Arm the running process's receive timer at `timeout_pos`. A receive that is already
    /// in the sleep queue keeps its original timer.
    // Port of erts/emulator/beam/erl_hl_timer.c (erts_set_proc_timer_term,
    // set_proc_timer_common, create_tw_timer, create_hl_timer), OTP-29.1.1.
    pub fn erts_set_proc_timer_term(&self, timeout_pos: u64) {
        let timer = self.proc.receive_timer();
        if timer.word.load(Ordering::Relaxed) != 0 {
            return;
        }
        let service = self
            .esdp
            .timer_wheel()
            .expect("a receive timer has a normal scheduler");
        let tmr = service.wheel.insert_proc(timeout_pos, self.proc);
        timer.word.store(tmr, Ordering::Release);
    }
}

impl crate::ReceiveTimer {
    /// Read the time left on the process's started timer while holding MAIN on a scheduler.
    // Port of erts/emulator/beam/erl_hl_timer.c:984 (time_left_for_timer_in_msec) and
    // :1029 (create_paused_proc_timer), OTP-29.1.1.
    pub fn time_left_for_proc_timer<T: crate::Task>(&self) -> Option<u64> {
        crate::erts_get_scheduler_data::<T, _>(|esdp| {
            let word = self.word.load(Ordering::Acquire);
            if !crate::is_wheel_timer(word) {
                return None;
            }
            // Thread progress keeps the allocation live even if the timer fires
            // on its owner's scheduler before CANCEL_TIMER takes the handle.
            let deadline = TimerPtr::<T>::from_word(word).read_timeout();
            Some(deadline.saturating_sub(esdp.run_queue.time_left_now_ms(esdp)))
        })
        .expect("the receiver pauses its timer on a scheduler thread")
    }
}

/// The `time_rbt_*` instance of `erl_rbtree.h`, with every node embedded in its timer.
struct TimerTree<T: crate::Task> {
    root: Option<TimerPtr<T>>,
}

impl<T: crate::Task> TimerTree<T> {
    fn new() -> Self {
        Self { root: None }
    }

    #[cfg(test)]
    fn root(&self) -> Option<TimerPtr<T>> {
        self.root
    }

    fn parent(node: TimerPtr<T>) -> Option<TimerPtr<T>> {
        let parent = node.time_parent_word() & !TREE_FLAGS;
        (parent != 0 && parent != NOT_IN_TABLE)
            .then(|| TimerPtr::from_arg(std::ptr::with_exposed_provenance_mut(parent)))
    }

    fn left(node: TimerPtr<T>) -> Option<TimerPtr<T>> {
        node.time_children().0
    }

    fn right(node: TimerPtr<T>) -> Option<TimerPtr<T>> {
        node.time_children().1
    }

    fn red(node: Option<TimerPtr<T>>) -> bool {
        node.is_some_and(|node| node.time_parent_word() & RED != 0)
    }

    fn set_red(node: TimerPtr<T>) {
        node.set_time_parent_word(node.time_parent_word() | RED);
    }

    fn set_black(node: TimerPtr<T>) {
        node.set_time_parent_word(node.time_parent_word() & !RED);
    }

    fn set_parent(node: TimerPtr<T>, parent: Option<TimerPtr<T>>) {
        let flags = node.time_parent_word() & TREE_FLAGS;
        node.set_time_parent_word(Self::address(parent) | flags);
    }

    fn set_left(node: TimerPtr<T>, left: Option<TimerPtr<T>>) {
        node.set_time_children(left, Self::right(node));
    }

    fn set_right(node: TimerPtr<T>, right: Option<TimerPtr<T>>) {
        node.set_time_children(Self::left(node), right);
    }

    fn address(node: Option<TimerPtr<T>>) -> usize {
        node.map_or(0, |node| node.as_arg().expose_provenance())
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_lookup_insert), OTP-29.1.1.
    fn lookup_insert(&mut self, node: TimerPtr<T>) -> Option<TimerPtr<T>> {
        node.set_time_parent_word(0);
        node.set_time_children(None, None);
        node.set_time_same_time(None);
        let key = node.hl_timeout();
        let mut parent = None;
        let mut cursor = self.root;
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
            self.root = Some(node);
        }
        None
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_left_rotate__), OTP-29.1.1.
    fn rotate_left(&mut self, x: TimerPtr<T>) {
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
    fn rotate_right(&mut self, x: TimerPtr<T>) {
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
    fn insert_fixup(&mut self, mut node: TimerPtr<T>) {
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
    fn smallest(&self) -> Option<TimerPtr<T>> {
        let mut node = self.root?;
        while let Some(left) = Self::left(node) {
            node = left;
        }
        Some(node)
    }

    fn minimum(mut node: TimerPtr<T>) -> TimerPtr<T> {
        while let Some(left) = Self::left(node) {
            node = left;
        }
        node
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_replace__), OTP-29.1.1.
    fn replace(&mut self, old: TimerPtr<T>, new: TimerPtr<T>) {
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
    fn delete(&mut self, node: TimerPtr<T>) {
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
    fn transplant(&mut self, old: TimerPtr<T>, new: Option<TimerPtr<T>>) {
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
        mut node: Option<TimerPtr<T>>,
        mut parent: Option<TimerPtr<T>>,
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
    fn for_each(&self, mut op: impl FnMut(TimerPtr<T>)) {
        fn walk<T: crate::Task>(node: Option<TimerPtr<T>>, op: &mut impl FnMut(TimerPtr<T>)) {
            if let Some(node) = node {
                walk(TimerTree::<T>::left(node), op);
                op(node);
                walk(TimerTree::<T>::right(node), op);
            }
        }
        walk(self.root, &mut op);
    }

    #[cfg(test)]
    fn validate(&self) {
        fn walk<T: crate::Task>(
            node: Option<TimerPtr<T>>,
            low: Option<u64>,
            high: Option<u64>,
        ) -> usize {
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

struct ErtsYieldingTimeoutState<T: crate::Task> {
    root: Option<TimerPtr<T>>,
    state: SameTimeListYieldState,
}

// Port of erts/emulator/beam/erl_hl_timer.c (same_time_list_insert), OTP-29.1.1.
fn same_time_list_insert<T: crate::Task>(root: TimerPtr<T>, timer: TimerPtr<T>) {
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
fn same_time_list_delete<T: crate::Task>(timer: TimerPtr<T>) {
    let parent = timer.time_parent_word();
    debug_assert_ne!(parent & SAME_TIME, 0);
    let root_slot = parent & !SAME_TIME;
    let (prev, next) = timer.time_list_links();
    let next = next.expect("linked same-time timer has a next timer");
    if next == timer {
        debug_assert_ne!(root_slot, 0);
        debug_assert_eq!(TimerPtr::time_root_slot_get(root_slot), Some(timer));
        TimerPtr::<T>::time_root_slot_set(root_slot, None);
    } else {
        if root_slot != 0 {
            TimerPtr::<T>::time_root_slot_set(root_slot, Some(next));
            next.set_time_parent_word(root_slot | SAME_TIME);
        }
        let prev = prev.expect("same-time ring has a previous timer");
        next.set_time_list_links(Some(prev), next.time_list_links().1);
        prev.set_time_list_links(prev.time_list_links().0, Some(next));
    }
}

// Port of erts/emulator/beam/erl_hl_timer.c (same_time_list_new_root), OTP-29.1.1.
fn same_time_list_new_root<T: crate::Task>(root: TimerPtr<T>) {
    if let Some(timer) = root.time_same_time() {
        timer.set_time_parent_word(root.time_same_time_slot() | SAME_TIME);
    }
}

// Port of erts/emulator/beam/erl_hl_timer.c (same_time_list_foreach), OTP-29.1.1.
fn same_time_list_foreach<T: crate::Task>(
    root: Option<TimerPtr<T>>,
    mut op: impl FnMut(TimerPtr<T>),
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
fn same_time_list_foreach_destroy_yielding<T: crate::Task>(
    root: TimerPtr<T>,
    state: &mut SameTimeListYieldState,
    limit: usize,
    mut op: impl FnMut(TimerPtr<T>),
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

/// Timer service state that callbacks access while the wheel walks a slot.
pub(crate) struct WheelData<T: crate::Task> {
    /// `srv->service_timer`: set at the earliest time-tree timeout.
    service_timer: Pin<Box<TWheelTimer>>,
    /// `srv->time_tree`: representative timer nodes too far ahead for the wheel.
    time_tree: TimerTree<T>,
    /// `srv->next_timeout` and `srv->yield`.
    next_timeout: Option<TimerPtr<T>>,
    yielding: ErtsYieldingTimeoutState<T>,
    /// `srv->btm_tree`: the BIF timers started with a reference, by `refn`.
    btm_tree: BtmTree<T>,
    /// Frees a timer after thread progress (`erts_schedule_thr_prgr_later_cleanup_op`).
    schedule_cleanup: ScheduleLaterCleanup,
    /// The timers this service owns are `ErtsTimer<T>` allocations reached by address.
    _timers: std::marker::PhantomData<TimerPtr<T>>,
    /// The time of the latest bump; timeouts are measured from it to pick wheel or tree.
    now: u64,
    /// The scheduler that owns this service; it is the value of the receivers' tree entries.
    worker: usize,
}

impl<T: crate::Task> WheelData<T> {
    fn is_hlt(&self, timeout: u64) -> bool {
        timeout.saturating_sub(self.now) >= TIMER_WHEEL_MSEC as u64
    }

    /// `create_tw_timer` / `create_hl_timer` with `ERTS_TMR_BIF`: a timer of reference
    /// `refn` to the registered name `name`, or to a process the caller sets as
    /// `receiver.proc`.
    // Port of erts/emulator/beam/erl_hl_timer.c (create_tw_timer, create_hl_timer,
    // init_btm_specifics), OTP-29.1.1.
    pub(crate) fn create_bif_timer(
        &mut self,
        tw: &TimerWheel,
        position: TimeoutPos,
        name: Option<arinsal_term::Atom>,
        refn: [u32; 3],
        message: T::Message,
    ) -> TimerPtr<T> {
        let index = TimerPtr::create_bif(
            position.hlt,
            position.short_time,
            self.worker + 1,
            position.pos,
            name,
            refn,
            message,
        );
        // init_btm_specifics: `btm_rbt_insert(&esdp->timer_service->btm_tree, tmr)`.
        debug_assert!(
            self.btm_tree.lookup_timer(refn).is_none(),
            "duplicate timer ref"
        );
        self.btm_tree.insert_timer(index);
        self.set_timer(tw, index, position.pos);
        index
    }

    /// A port timer (`ERTS_TMR_PORT`): the returned `ErtsTimer *` word goes into
    /// `prt->common.timer`, which holds the second reference.
    pub(crate) fn insert_port_on(
        &mut self,
        tw: &TimerWheel,
        hlt: bool,
        deadline: u64,
        receiver: PortTimerReceiver,
    ) -> u64 {
        let index = TimerPtr::create(hlt, self.worker + 1, deadline);
        index.set_port_receiver(receiver);
        self.set_timer(tw, index, deadline);
        index.to_word()
    }

    /// A receive timer (`ERTS_TMR_PROC`) of the process whose reference `proc_` holds: the
    /// returned `ErtsTimer *` word goes into `c_p->common.timer`, which holds the second of
    /// the timer's two references.
    pub(crate) fn insert_proc_on(
        &mut self,
        tw: &TimerWheel,
        deadline: u64,
        process: crate::ProcPtr<T>,
    ) -> u64 {
        let index = TimerPtr::create(self.is_hlt(deadline), self.worker + 1, deadline);
        index.set_proc_receiver(process);
        self.set_timer(tw, index, deadline);
        index.to_word()
    }

    /// A callback timer (`ERTS_TMR_CALLBACK`).
    pub(crate) fn insert_callback_on(
        &mut self,
        tw: &TimerWheel,
        deadline: u64,
        callback: crate::TimerCallback,
        arg: usize,
    ) {
        let index = TimerPtr::create(self.is_hlt(deadline), self.worker + 1, deadline);
        index.set_callback(callback, arg);
        self.set_timer(tw, index, deadline);
    }

    fn set_timer(&mut self, tw: &TimerWheel, index: TimerPtr<T>, deadline: u64) {
        if index.hlt() {
            self.insert_hl_timer(tw, index);
        } else {
            let pos = deadline.min(i64::MAX as u64) as i64;
            tw.set_timer(index.tw(), tw_timer_timeout::<T>, index.as_arg(), pos);
        }
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (create_hl_timer), OTP-29.1.1.
    fn insert_hl_timer(&mut self, tw: &TimerWheel, index: TimerPtr<T>) {
        let deadline = index.hl_timeout();
        if self
            .next_timeout
            .is_none_or(|current| deadline < current.hl_timeout())
        {
            if self.next_timeout.is_some() {
                tw.cancel_timer(self.service_timer.as_ref());
            }
            self.set_service_timer(tw, deadline);
            self.next_timeout = Some(index);
        }

        if let Some(representative) = self.time_tree.lookup_insert(index) {
            index.set_time_same_time(Some(representative));
            same_time_list_insert(representative, index);
        }
    }

    // Port of erl_hl_timer.c (create_hl_timer and hlt_service_timeout), OTP-29.1.1.
    fn set_service_timer(&self, tw: &TimerWheel, deadline: u64) {
        let esdp =
            arinsal_erts_process::with_head(|esdp| std::ptr::from_ref(esdp).cast_mut().cast())
                .expect("the high-level timer service runs on its scheduler");
        tw.set_timer(
            self.service_timer.as_ref(),
            hlt_service_timeout::<T>,
            esdp,
            deadline.min(i64::MAX as u64) as i64,
        );
    }

    fn unlink_bif_target(&mut self, index: TimerPtr<T>) {
        if index.is_bif_timer() && index.unlink_bif_target() {
            let last = index.get().release_reference();
            debug_assert!(!last, "the wheel still retains the timer");
        }
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (hlt_delete_timer), OTP-29.1.1.
    fn delete_hl_timer(&mut self, tw: &TimerWheel, index: TimerPtr<T>) {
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
                    self.set_service_timer(tw, next.hl_timeout());
                }
            }
        }
        index.set_time_parent_word(NOT_IN_TABLE);
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (tw_timer_dec_refc, hl_timer_dec_refc),
    // OTP-29.1.1.
    #[inline]
    fn release_entry(&mut self, index: TimerPtr<T>) {
        if index.get().release_reference() {
            self.retire(index);
        }
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (tw_timer_dec_refc, hl_timer_dec_refc: the
    // last reference schedules the destroy later-op), OTP-29.1.1.
    fn retire(&mut self, index: TimerPtr<T>) {
        debug_assert!(!index.wheel_active());
        debug_assert_eq!(index.get().references(), 0);
        index.schedule_destroy(self.schedule_cleanup);
    }

    /// The receiver's timeout won its `common.timer` word (`proc_timeout_common` /
    /// `port_timeout_common` returned 1): the handle's reference goes. The wheel's reference is
    /// still held by the running timeout.
    // Port of erts/emulator/beam/erl_hl_timer.c (tw_proc_timeout, hlt_proc_timeout,
    // tw_port_timeout, hlt_port_timeout), OTP-29.1.1.
    pub(crate) fn release_ptimer_handle(&mut self, timer: u64) {
        let index = TimerPtr::<T>::from_word(timer);
        if index.get().release_reference() {
            self.retire(index);
        }
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (bif_timer_timeout: the timer leaves
    // `btm_tree` whether or not its timeout won the state CAS), OTP-29.1.1.
    fn timeout_finish(&mut self, index: TimerPtr<T>) {
        if index.is_bif_timer() {
            self.btm_tree.delete_timer(index);
        }
        self.release_entry(index);
    }
}

/// One expired timer. A receive, port or callback timer always runs; a BIF timer only when
/// its `btm.state` goes from active to timed out, with its message taken.
// Port of erts/emulator/beam/erl_hl_timer.c (hlt_timeout, tw_bif_timer_timeout,
// bif_timer_timeout), OTP-29.1.1.
fn timeout_entry<T: crate::Task>(
    esdp: &crate::ErtsSchedulerData<T>,
    service: &Wheel<T>,
    index: TimerPtr<T>,
    high_level: bool,
) {
    let bif = index.is_bif_timer();
    let bif_timed_out = bif && index.btm().time_out();
    if !bif || bif_timed_out {
        let message = if bif {
            index.btm().take_message()
        } else {
            None
        };
        if !high_level && index.is_callback_timer() {
            // tw_callback_timeout drops the wheel's reference before calling out.
            let (callback, arg) = index.callback();
            service.data.borrow_mut().release_entry(index);
            callback(arg);
            return;
        }
        if esdp.run_queue.fire_timer(index, message, esdp.local()) {
            service
                .data
                .borrow_mut()
                .release_ptimer_handle(index.to_word());
        }
        if bif_timed_out {
            service.data.borrow_mut().unlink_bif_target(index);
        }
    }
    if high_level {
        // Port of erts/emulator/beam/erl_hl_timer.c (hlt_timeout), OTP-29.1.1.
        index.set_time_parent_word(NOT_IN_TABLE);
    }
    service.data.borrow_mut().timeout_finish(index);
}

// Port of erts/emulator/beam/erl_hl_timer.c (hlt_service_timeout), OTP-29.1.1.
fn hlt_service_timeout<T: crate::Task>(arg: *mut ()) {
    crate::erts_get_scheduler_data::<T, _>(|esdp| {
        debug_assert_eq!(std::ptr::from_ref(&esdp.common).cast_mut().cast(), arg);
        let service = &esdp.timer_wheel().expect("normal scheduler").wheel;
        let (timer, mut state, has_yield_root) = {
            let mut data = service.data.borrow_mut();
            let timer = data.next_timeout.expect("service timer has a next timeout");
            debug_assert!(data.yielding.root.is_none_or(|root| root == timer));
            debug_assert!(timer.hl_timeout() <= data.now);
            let has_yield_root = data.yielding.root.is_some();
            if !has_yield_root {
                data.time_tree.delete(timer);
                timer.set_time_parent_word(NOT_IN_TABLE);
            }
            (timer, data.yielding.state, has_yield_root)
        };

        let yielding = if timer.time_same_time().is_none() && !has_yield_root {
            false
        } else {
            same_time_list_foreach_destroy_yielding(
                timer,
                &mut state,
                TIMEOUT_YIELD_LIMIT,
                |index| {
                    timeout_entry(esdp, service, index, true);
                },
            )
        };
        {
            let mut data = service.data.borrow_mut();
            data.yielding.state = state;
            data.yielding.root = yielding.then_some(timer);
        }
        if !yielding {
            timeout_entry(esdp, service, timer, true);
            let mut data = service.data.borrow_mut();
            data.next_timeout = data.time_tree.smallest();
        }
        let data = service.data.borrow();
        if let Some(next) = data.next_timeout {
            data.set_service_timer(&service.tw, next.hl_timeout());
        }
    })
    .expect("high-level timer timeout runs on the owning scheduler");
}

// Port of erl_hl_timer.c (tw_proc_timeout, tw_port_timeout, tw_bif_timer_timeout,
// tw_callback_timeout), OTP-29.1.1.
fn tw_timer_timeout<T: crate::Task>(arg: *mut ()) {
    crate::erts_get_scheduler_data::<T, _>(|esdp| {
        let service = &esdp.timer_wheel().expect("normal scheduler").wheel;
        timeout_entry(esdp, service, TimerPtr::from_arg(arg), false);
    })
    .expect("wheel timer timeout runs on the owning scheduler");
}

/// The timer service of one scheduler (`ErtsHLTimerService`) with its timer wheel
/// (`esdp->timer_wheel`). The scheduler serializes requests from other threads into it.
pub(crate) struct Wheel<T: crate::Task> {
    pub(super) tw: Pin<Box<TimerWheel>>,
    data: RefCell<WheelData<T>>,
}

impl<T: crate::Task> Wheel<T> {
    // Port of erts/emulator/beam/erl_hl_timer.c (erts_create_timer_service) and time.c
    // (erts_create_timer_wheel), OTP-29.1.1. Created on the scheduler's own thread, as
    // erts_sched_init_time_sup does.
    pub(crate) fn new(now: u64, schedule_cleanup: ScheduleLaterCleanup) -> Self {
        Self {
            tw: Box::pin(TimerWheel::new(now as i64)),
            data: RefCell::new(WheelData {
                service_timer: Box::pin(TWheelTimer::new()),
                time_tree: TimerTree::new(),
                next_timeout: None,
                yielding: ErtsYieldingTimeoutState {
                    root: None,
                    state: SameTimeListYieldState::default(),
                },
                btm_tree: BtmTree::default(),
                schedule_cleanup,
                _timers: std::marker::PhantomData,
                now,
                worker: 0,
            }),
        }
    }

    pub(crate) fn for_worker(mut self, worker: usize) -> Self {
        self.data.get_mut().worker = worker;
        self
    }

    /// The BIF timer of `refn` while still set: in `btm_tree` (`btm_rbt_lookup`) until it
    /// times out or its cancel is cleaned up.
    fn lookup_bif_timer(&self, refn: [u32; 3]) -> Option<TimerPtr<T>> {
        self.data.borrow().btm_tree.lookup_timer(refn)
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (setup_bif_timer: create_timer), OTP-29.1.1.
    pub(crate) fn insert_bif_timer(
        &self,
        position: TimeoutPos,
        name: Option<arinsal_term::Atom>,
        refn: [u32; 3],
        message: T::Message,
    ) -> TimerPtr<T> {
        self.data
            .borrow_mut()
            .create_bif_timer(&self.tw, position, name, refn, message)
    }

    /// A receive timer; returns the `ErtsTimer *` word for `c_p->common.timer`.
    // Port of erts/emulator/beam/erl_hl_timer.c (set_proc_timer_common -> create_tw_timer /
    // create_hl_timer), OTP-29.1.1.
    pub(crate) fn insert_proc(&self, deadline: u64, process: crate::ProcPtr<T>) -> u64 {
        self.data
            .borrow_mut()
            .insert_proc_on(&self.tw, deadline, process)
    }

    /// Insert a port timer whose `Port *` receiver is stored in `ErtsTmrHead`.
    // Port of erts/emulator/beam/erl_hl_timer.c (create_tw_timer, create_hl_timer), OTP-29.1.1.
    pub(crate) fn insert_port(&self, hlt: bool, deadline: u64, receiver: PortTimerReceiver) -> u64 {
        self.data
            .borrow_mut()
            .insert_port_on(&self.tw, hlt, deadline, receiver)
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (start_callback_timer), OTP-29.1.1.
    pub(crate) fn insert_callback(
        &self,
        deadline: u64,
        callback: crate::TimerCallback,
        arg: usize,
    ) {
        self.data
            .borrow_mut()
            .insert_callback_on(&self.tw, deadline, callback, arg);
    }

    /// Inserts the timer's process-tree node under the receiver's BTM lock.
    // Port of erts/emulator/beam/erl_hl_timer.c:1804-1841 (`setup_bif_timer`:
    // `tmr->type.head.receiver.proc = proc; proc_btm_rbt_insert`), OTP-29.1.1.
    pub(crate) fn link_bif_target(
        index: TimerPtr<T>,
        process: crate::ProcRef<T>,
        tree: &mut BifTimerTree<T>,
    ) {
        index.set_bif_receiver(process);
        tree.insert(index.btm_mut());
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (create_paused_bif_timer), OTP-29.1.1.
    pub(crate) fn create_paused_bif_timer(
        index: TimerPtr<T>,
        paused: &mut crate::PausedBifTimers<T>,
        now: impl FnOnce() -> u64,
    ) {
        let message = index.btm().take_message().expect("new BIF timer message");
        paused
            .list
            .push((index.read_timeout().saturating_sub(now()), message));
    }

    /// setup_bif_timer discarded a timer before it published a receiver-tree reference.
    // Port of erts/emulator/beam/erl_hl_timer.c (setup_bif_timer: btm_rbt_delete,
    // free_message_buffer, cancel_tw_timer/hlt_delete_timer, timer_destroy), OTP-29.1.1.
    pub(crate) fn discard_unlinked_bif_timer(&self, index: TimerPtr<T>) {
        let mut data = self.data.borrow_mut();
        data.btm_tree.delete_timer(index);
        drop(index.btm().take_message());
        self.cancel_wheel(&mut data, index);
        index.destroy();
    }

    fn cancel_wheel(&self, data: &mut WheelData<T>, index: TimerPtr<T>) {
        let tw = &self.tw;
        if index.hlt() {
            data.delete_hl_timer(tw, index);
        } else {
            tw.cancel_timer(index.tw());
        }
    }

    // Port of erts/emulator/beam/erl_hl_timer.c:2210-2248, OTP-29.1.1.
    #[cfg(test)]
    pub(crate) fn cancel(&self, id: u64) -> Option<u64> {
        let now = self.data.borrow().now;
        self.access_btm(crate::unique::ordinary_ref_words(id), true, || now)
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (access_btm, cancel_bif_timer), OTP-29.1.1.
    pub(crate) fn access_btm(
        &self,
        refn: [u32; 3],
        cancel: bool,
        now: impl FnOnce() -> u64,
    ) -> Option<u64> {
        let index = self.lookup_bif_timer(refn)?;
        let (remaining, unlinked) = index.access_btm(cancel, now)?;
        if !cancel {
            return Some(remaining);
        }
        let mut data = self.data.borrow_mut();
        data.btm_tree.delete_timer(index);
        if unlinked {
            let last = index.get().release_reference();
            debug_assert!(!last, "the wheel still retains the timer");
        }
        self.cancel_wheel(&mut data, index);
        data.release_entry(index);
        Some(remaining)
    }

    /// Clean up a timer canceled on its owner's behalf (the receiver's cancel of its receive
    /// timer, a won BIF-timer cancel), queued or local: out of `btm_tree`, off the wheel or
    /// the time tree with the wheel's reference, then the canceller's reference dropped. A
    /// timer whose timeout ran meanwhile has already left the wheel and dropped that one.
    // Port of erts/emulator/beam/erl_hl_timer.c (cleanup_sched_local_canceled_timer, called by
    // continue_cancel_ptimer, exit_cancel_bif_timer, access_btm and handle_canceled_queue),
    // OTP-29.1.1.
    pub(crate) fn cleanup_canceled(&self, index: TimerPtr<T>) {
        let mut data = self.data.borrow_mut();
        debug_assert_eq!(index.sid(), data.worker + 1);
        if index.is_bif_timer() {
            data.btm_tree.delete_timer(index);
        }
        if index.wheel_active() {
            self.cancel_wheel(&mut data, index);
            data.release_entry(index);
        }
        if index.get().release_reference() {
            data.retire(index);
        }
    }

    /// Messages of the active BIF timers (`send_after`, `start_timer`) of this service, for the
    /// debug node-reference accounting.
    // Port of erts/emulator/beam/erl_hl_timer.c (debug_btm_foreach: only an active timer's
    // message is reported), OTP-29.1.1.
    pub(crate) fn bif_timer_messages(&self) -> Vec<&T::Message> {
        let mut messages = Vec::new();
        self.data.borrow().btm_tree.for_each_timer(|index| {
            let node = index.btm().get_ref();
            if node.is_active()
                && let Some(message) = node.message()
            {
                messages.push(message);
            }
        });
        messages
    }

    #[cfg(test)]
    pub(crate) fn remaining(&self, id: u64) -> Option<u64> {
        let now = self.data.borrow().now;
        self.access_btm(crate::unique::ordinary_ref_words(id), false, || now)
    }

    #[cfg(test)]
    pub(crate) fn has_timers(&self) -> bool {
        let mut wheel_timer = false;
        self.tw
            .debug_foreach(tw_timer_timeout::<T>, |_, _| wheel_timer = true);
        let data = self.data.borrow();
        wheel_timer || data.time_tree.root.is_some() || data.yielding.root.is_some()
    }

    /// The cached next timeout in wheel ticks.
    #[cfg(test)]
    pub(crate) fn next_timeout_time(&self) -> u64 {
        self.tw.next_timeout_time().max(0) as u64
    }

    /// `erts_next_timeout_time(esdp->next_tmo_ref)`, in native monotonic units.
    #[inline]
    pub(crate) fn next_timeout_time_nanos(&self) -> u64 {
        self.tw.next_timeout_time_nanos().max(0) as u64
    }

    /// Port of erts/emulator/beam/time.c (erts_check_next_timeout_time), OTP-29.1.1.
    pub(crate) fn check_next_timeout_time(&self, now: impl FnOnce() -> u64) -> u64 {
        self.tw
            .check_next_timeout_time(|| now().min(i64::MAX as u64) as i64)
            .max(0) as u64
    }

    /// Port of erts/emulator/beam/time.c:784 (erts_bump_timers), OTP-29.1.1: every service
    /// timeout runs from `timeout_timer` during the at-once, soon-wheel, or later-wheel walk.
    /// The callback order and yield points are therefore the wheel's own order and boundaries.
    pub(crate) fn bump_timers(&self, now: u64) {
        {
            let mut data = self.data.borrow_mut();
            data.now = data.now.max(now);
        }
        self.tw.bump_timers(now.min(i64::MAX as u64) as i64);
    }
}

/// Runtime teardown: the timers still in the service are unlinked and freed. erts never tears a
/// timer service down; with the scheduler gone no thread can reach them.
impl<T: crate::Task> Drop for Wheel<T> {
    fn drop(&mut self) {
        // The timers the service still holds are the ones in the wheel and in the time tree.
        let mut timers = Vec::new();
        self.tw.debug_foreach(tw_timer_timeout::<T>, |_, arg| {
            timers.push(TimerPtr::<T>::from_arg(arg));
        });
        let data = self.data.get_mut();
        data.time_tree.for_each(|representative| {
            timers.push(representative);
            same_time_list_foreach(representative.time_same_time(), |timer| timers.push(timer));
        });
        if let Some(root) = data.yielding.root {
            timers.push(root);
            same_time_list_foreach(root.time_same_time(), |timer| timers.push(timer));
        }
        for index in timers {
            data.unlink_bif_target(index);
            if !index.hlt() && index.tw().is_active() {
                self.tw.cancel_timer(index.tw());
            }
            index.destroy();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::unique::ordinary_ref_words;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Barrier, mpsc};

    struct DropMessage(Arc<AtomicBool>);

    impl Drop for DropMessage {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    impl crate::SignalMessage for DropMessage {
        type SeqTraceToken = ();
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

    struct ObservedMessage(u64);

    impl crate::SignalMessage for ObservedMessage {
        type SeqTraceToken = ();
        type MonitorData = crate::EmptyMonitorData;
        type Tracer = ();
        type TraceSession = Arc<dyn std::any::Any + Send + Sync>;
        type TraceSessionOwner = Self::TraceSession;
        type MonitorHalf = ();
        type SysTask = ();

        fn monitor_reference(_: &Self::MonitorHalf) -> u64 {
            0
        }

        fn trace_session_owner(session: &Self::TraceSession) -> Option<Self::TraceSessionOwner> {
            Some(Arc::clone(session))
        }
    }

    thread_local! {
        static DELIVERED: RefCell<Vec<(u64, Option<u64>)>> = const { RefCell::new(Vec::new()) };
    }

    impl Drop for ObservedMessage {
        fn drop(&mut self) {
            let root = crate::erts_get_scheduler_data::<TestTask<Self>, _>(|esdp| {
                esdp.timer_wheel()
                    .unwrap()
                    .wheel
                    .data
                    .try_borrow()
                    .ok()
                    .and_then(|data| data.yielding.root.map(|t| t.refn_value()))
            })
            .flatten();
            DELIVERED.with_borrow_mut(|delivered| delivered.push((self.0, root)));
        }
    }

    /// A BIF timer to a pid, with the receiver tree's reference but no `receiver.proc`.
    fn insert_to_process<M: crate::SignalMessage>(
        wheel: &Wheel<TestTask<M>>,
        refn: u64,
        deadline: u64,
        message: M,
    ) -> TimerPtr<TestTask<M>> {
        let position = TimeoutPos {
            pos: deadline,
            hlt: false,
            short_time: false,
        };
        wheel.insert_bif_timer(position, None, ordinary_ref_words(refn), message)
    }

    /// A task type for a wheel whose timers carry `M`.
    struct TestTask<M> {
        id: u64,
        _message: std::marker::PhantomData<M>,
    }

    impl<M: crate::SignalMessage> crate::Task for TestTask<M> {
        type Message = M;
        type SchedulerData = ();
        const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, id);
        fn common_id_mut(&mut self) -> &mut u64 {
            &mut self.id
        }
        fn run(
            _: &mut crate::CP<'_, Self>,
            _: &crate::ErtsSchedulerData<Self>,
            _: u32,
            _: &mut u32,
        ) {
            unreachable!("a timer test task never runs")
        }
    }

    /// A BIF timer to a registered name: no receiver process is needed.
    fn insert(
        wheel: &Wheel<TestTask<ObservedMessage>>,
        refn: u64,
        deadline: u64,
    ) -> TimerPtr<TestTask<ObservedMessage>> {
        let tmo = deadline.saturating_sub(wheel.data.borrow().now);
        let position = TimeoutPos {
            pos: deadline,
            hlt: tmo >= TIMER_WHEEL_MSEC as u64,
            short_time: tmo < BIF_TIMER_SHORT_TIME as u64,
        };
        wheel.insert_bif_timer(
            position,
            Some(arinsal_term::Atom(1)),
            ordinary_ref_words(refn),
            ObservedMessage(refn),
        )
    }

    #[test]
    fn rb_tree_insert_delete_fixups_preserve_invariants() {
        let wheel = test_wheel(0);
        let mut keys: Vec<u64> = (1..=2_000).collect();
        let mut seed = 0x1234_5678_u64;
        for i in (1..keys.len()).rev() {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            keys.swap(i, seed as usize % (i + 1));
        }
        for key in &keys {
            insert(&wheel, refn(*key), TIMER_WHEEL_MSEC as u64 + *key);
            wheel.data.borrow().time_tree.validate();
        }
        for key in keys {
            wheel.cancel(refn(key)).expect("timer remains in the tree");
            wheel.data.borrow().time_tree.validate();
        }
        similar_asserts::assert_eq!(wheel.data.borrow().time_tree.root(), None);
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

    /// `btm.refn` of the BIF timer made with reference number `n`.
    const fn refn(n: u64) -> u64 {
        n
    }

    struct TimerTest {
        _key: crate::sched_data_key::SchedDataKey,
        scheduler: crate::Scheduler<TestTask<ObservedMessage>>,
        wheel: &'static Wheel<TestTask<ObservedMessage>>,
    }

    impl std::ops::Deref for TimerTest {
        type Target = Wheel<TestTask<ObservedMessage>>;

        fn deref(&self) -> &Self::Target {
            self.wheel
        }
    }

    impl TimerTest {
        fn insert_receive_timer(&self, deadline: u64, active: bool) -> u64 {
            let pid = self
                .scheduler
                .spawn(TestTask {
                    id: 0,
                    _message: std::marker::PhantomData,
                })
                .unwrap();
            let process = self.scheduler.inner.table.lookup(pid).unwrap();
            let timer = self
                .wheel
                .insert_proc(deadline, crate::ProcPtr::of(&process));
            if active {
                process.rtimer.word.store(timer, Ordering::Relaxed);
            }
            timer
        }
    }

    fn test_wheel(worker: usize) -> TimerTest {
        arinsal_alloc::typed::configure(worker + 1, 0).expect("start emulator allocators");
        let scheduler = crate::Scheduler::erts_init_scheduling(
            crate::Config {
                workers: worker + 1,
                max_processes: 32,
                ..crate::Config::default()
            },
            1,
        );
        let esdp = scheduler.inner.scheduler_data[worker].data().unwrap();
        crate::erts_sched_init_time_sup(
            esdp,
            Wheel::new(0, test_schedule_cleanup).for_worker(worker),
        );
        TimerTest {
            _key: crate::sched_data_key::SchedDataKey::set(esdp),
            scheduler,
            wheel: &esdp.timer_wheel().unwrap().wheel,
        }
    }

    #[test]
    fn remote_cancellation_waits_for_queue_progress_and_timer_reclamation_progress() {
        arinsal_alloc::typed::configure(2, 0).unwrap();
        let progress = crate::thr_progress::init(2, 2, 0);
        let freed = Arc::new(AtomicBool::new(false));
        let wheel = Wheel::new(0, test_schedule_cleanup).for_worker(0);
        let timer_id = refn(77);
        insert_to_process(&wheel, timer_id, 100, DropMessage(Arc::clone(&freed)));
        let timer = wheel
            .lookup_bif_timer(ordinary_ref_words(timer_id))
            .expect("inserted timer");
        let timer_word = timer.to_word();
        let service = crate::TimerService {
            canceled_queue: CanceledTimerQueue::new(),
            wheel,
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
                let managed = crate::ssi::raw::register_managed(
                    &progress_ref,
                    Box::leak(Box::new(crate::ssi::ErtsSchedulerSleepInfo::new(0))),
                    Some(1),
                    false,
                );
                let timer = TimerPtr::<TestTask<DropMessage>>::from_word(timer_word);
                similar_asserts::assert_eq!(timer.access_btm(true, || 0), Some((100, false)));
                assert!(freed_ref.load(Ordering::SeqCst));
                raw::cq_enqueue(queue_ref, timer, -1);
                ready_tx.send(()).unwrap();
                for _ in 0..8 {
                    barrier_ref.wait();
                    let target = target_ref.load(Ordering::SeqCst);
                    while progress_ref.current_value() < target {
                        crate::thr_progress::scheduler_progress(&managed);
                        std::thread::yield_now();
                    }
                    barrier_ref.wait();
                }
            });

            let managed = crate::ssi::raw::register_managed(
                &progress,
                Box::leak(Box::new(crate::ssi::ErtsSchedulerSleepInfo::new(0))),
                Some(0),
                false,
            );
            ready_rx.recv().unwrap();
            let handle = || {
                handle_canceled_queue::<TestTask<DropMessage>>(
                    &service.canceled_queue,
                    &service,
                    &progress,
                    &managed,
                    true,
                    100,
                    |timer| {
                        service.wheel.cleanup_canceled(timer);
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
                    crate::thr_progress::scheduler_progress(&managed);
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
            TimerPtr::<TestTask<DropMessage>>::from_word(timer_word)
                .get()
                .references(),
            0
        );
        similar_asserts::assert_eq!(thread_progress(), 1);
        similar_asserts::assert_eq!(pending_cleanup_ops(), 0);
    }

    fn drain(wheel: &TimerTest, now: u64) -> Vec<u64> {
        DELIVERED.take();
        wheel.bump_timers(now);
        DELIVERED.take().into_iter().map(|(id, _)| id).collect()
    }

    fn bump(wheel: &TimerTest, now: u64) -> Vec<u64> {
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
        let wheel = test_wheel(0);
        insert(&wheel, refn(1), 1);
        insert(&wheel, refn(2), 257);
        insert(&wheel, refn(3), 65_537);
        similar_asserts::assert_eq!(wheel.cancel(refn(3)), Some(65_537));
        similar_asserts::assert_eq!(bump(&wheel, 1), [refn(1)]);
        similar_asserts::assert_eq!(wheel.remaining(refn(2)), Some(256));
        similar_asserts::assert_eq!(bump(&wheel, 256), Vec::<u64>::new());
        similar_asserts::assert_eq!(bump(&wheel, 257), [refn(2)]);
    }

    #[test]
    fn process_exit_retires_each_timer_targeting_that_process() {
        let wheel = test_wheel(0);
        insert_to_process(&wheel, refn(1), 10, ObservedMessage(1));
        insert_to_process(&wheel, refn(2), 20, ObservedMessage(2));
        insert_to_process(&wheel, refn(3), 30, ObservedMessage(3));

        // exit_cancel_bif_timer: the won cancel passes the process tree's reference to the
        // owner's cleanup.
        for id in [refn(1), refn(2)] {
            let index = wheel.lookup_bif_timer(ordinary_ref_words(id)).unwrap();
            assert!(index.btm().cancel());
            wheel.cleanup_canceled(index);
        }
        similar_asserts::assert_eq!(thread_progress(), 2);
        similar_asserts::assert_eq!(wheel.remaining(refn(1)), None);
        similar_asserts::assert_eq!(wheel.remaining(refn(2)), None);
        similar_asserts::assert_eq!(wheel.remaining(refn(3)), Some(30));
    }

    #[test]
    fn read_timer_ignores_a_canceled_timer_awaiting_owner_cleanup() {
        let wheel = test_wheel(0);
        insert_to_process(&wheel, refn(1), 10, ObservedMessage(1));
        let index = wheel.lookup_bif_timer(ordinary_ref_words(refn(1))).unwrap();
        assert!(index.btm().cancel());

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
        let wheel = test_wheel(4);

        let timed_out = wheel.insert_receive_timer(10, true);
        let canceled = wheel.insert_receive_timer(20, false);
        let lost = wheel.insert_receive_timer(30, false);
        for tmr in [timed_out, canceled, lost] {
            similar_asserts::assert_eq!(
                TimerPtr::<TestTask<ObservedMessage>>::from_word(tmr).sid(),
                5
            );
            similar_asserts::assert_eq!(
                TimerPtr::<TestTask<ObservedMessage>>::from_word(tmr)
                    .get()
                    .references(),
                2
            );
        }

        // The timeout wins the word: the handle's reference goes with the wheel's.
        let timer = TimerPtr::<TestTask<ObservedMessage>>::from_word(timed_out);
        let process = timer.with_receiver_proc(Clone::clone).unwrap();
        wheel.bump_timers(10);
        similar_asserts::assert_eq!(
            process.rtimer.word.load(Ordering::Relaxed),
            crate::PTMR_TIMEDOUT
        );
        similar_asserts::assert_eq!(thread_progress(), 1);

        // The receiver cancels first: the owner's cleanup unlinks it and drops both.
        wheel.cleanup_canceled(TimerPtr::<TestTask<ObservedMessage>>::from_word(canceled));
        similar_asserts::assert_eq!(thread_progress(), 1);
        similar_asserts::assert_eq!(drain(&wheel, 25), Vec::<u64>::new());

        // The receiver's cancel is queued while the timeout runs and loses the word: the
        // timeout drops only the wheel's reference, the queued cleanup the handle's.
        wheel.bump_timers(30);
        let timer = TimerPtr::<TestTask<ObservedMessage>>::from_word(lost);
        similar_asserts::assert_eq!(timer.get().references(), 1);
        similar_asserts::assert_eq!(thread_progress(), 0);
        wheel.cleanup_canceled(timer);
        similar_asserts::assert_eq!(thread_progress(), 1);
        assert!(!wheel.has_timers());
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (create_tw_timer with ERTS_TMR_PORT, refc 2;
    // tw_port_timeout; erts_cancel_port_timer -> continue_cancel_ptimer), OTP-29.1.1: a port
    // timer is reached through `prt->common.timer`, whose word holds the second reference.
    #[test]
    fn port_timer_handle_holds_a_reference_until_timeout_or_cancel() {
        use arinsal_drv::PortOwner;

        let wheel = test_wheel(1);
        let (runnable, run_queue) = mpsc::channel();
        let (timeout, callbacks) = mpsc::channel();
        let wheel_handle = Arc::new(AtomicU64::new(0));
        let timeout_id = arinsal_term::Term::port(1).unwrap();
        let expired_port = raw::port_timer_receiver_tests::TestPort::new(
            timeout_id,
            Arc::clone(&wheel_handle),
            runnable.clone(),
            timeout.clone(),
        );
        let cancel_port = raw::port_timer_receiver_tests::TestPort::new(
            arinsal_term::Term::port(2).unwrap(),
            Arc::clone(&wheel_handle),
            runnable,
            timeout,
        );
        let timed_out = wheel.insert_port(false, 10, expired_port.receiver());
        wheel_handle.store(timed_out, Ordering::Relaxed);
        expired_port.driver_port().set_timer(10);
        let canceled = wheel.insert_port(false, 20, cancel_port.receiver());
        wheel_handle.store(canceled, Ordering::Relaxed);
        cancel_port.driver_port().set_timer(20);
        for tmr in [timed_out, canceled] {
            similar_asserts::assert_eq!(
                TimerPtr::<TestTask<ObservedMessage>>::from_word(tmr).sid(),
                2
            );
            similar_asserts::assert_eq!(
                TimerPtr::<TestTask<ObservedMessage>>::from_word(tmr)
                    .get()
                    .references(),
                2
            );
        }

        // port_timeout_common wins the word: the handle's reference goes with the wheel's.
        let expired_owner = Arc::downgrade(&expired_port);
        drop(expired_port);
        wheel.bump_timers(10);
        let queued_port = run_queue.try_recv().unwrap();
        similar_asserts::assert_eq!(queued_port.id(), timeout_id);
        similar_asserts::assert_eq!(expired_owner.strong_count(), 1);
        assert!(!queued_port.into_run().execute(1).active);
        similar_asserts::assert_eq!(callbacks.try_recv().unwrap(), timeout_id);
        assert!(expired_owner.upgrade().is_none());
        similar_asserts::assert_eq!(thread_progress(), 1);

        // The port cancels first: the owner's cleanup unlinks it and drops both.
        cancel_port.driver_port().cancel_timer();
        let canceled_handle = wheel_handle.swap(0, Ordering::Relaxed);
        similar_asserts::assert_eq!(canceled_handle, canceled);
        wheel.cleanup_canceled(TimerPtr::<TestTask<ObservedMessage>>::from_word(
            canceled_handle,
        ));
        similar_asserts::assert_eq!(thread_progress(), 1);
        similar_asserts::assert_eq!(Arc::strong_count(&cancel_port), 1);
        assert!(run_queue.try_recv().is_err());
        assert!(callbacks.try_recv().is_err());
        assert!(!wheel.has_timers());
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (timer_pre_dec_refc, hl_timer_dec_refc), OTP-29.1.1:
    // the process-tree reference keeps a timer the wheel no longer holds.
    #[test]
    fn process_tree_reference_keeps_the_timer_after_wheel_removal() {
        // A BIF timer: in `btm_tree` by its reference until the cancel takes it out.
        let id = refn(1);
        let wheel = test_wheel(0);
        insert_to_process(&wheel, id, 10, ObservedMessage(1));
        let index = wheel.lookup_bif_timer(ordinary_ref_words(id)).unwrap();

        similar_asserts::assert_eq!(wheel.cancel(id), Some(10));
        similar_asserts::assert_eq!(wheel.lookup_bif_timer(ordinary_ref_words(id)), None);
        similar_asserts::assert_eq!(thread_progress(), 0);
        // exit_cancel_bif_timer: the process tree drops the last reference and schedules the
        // destroy itself.
        similar_asserts::assert_eq!(index.get().references(), 1);
        index.release_exiting_bif_timer(test_schedule_cleanup);
        similar_asserts::assert_eq!(thread_progress(), 1);
    }

    #[test]
    fn bif_timers_are_found_by_reference_until_they_time_out() {
        let wheel = test_wheel(0);
        let ids = [5u64, 1, 9, 3, 7].map(refn);
        for (n, id) in ids.iter().enumerate() {
            insert(&wheel, *id, 10 + n as u64);
        }
        for id in ids {
            similar_asserts::assert_eq!(
                wheel
                    .lookup_bif_timer(ordinary_ref_words(id))
                    .map(|t| t.refn_value()),
                Some(id)
            );
        }
        similar_asserts::assert_eq!(wheel.bif_timer_messages().len(), 5);
        similar_asserts::assert_eq!(drain(&wheel, 11), [ids[0], ids[1]]);
        similar_asserts::assert_eq!(wheel.lookup_bif_timer(ordinary_ref_words(ids[0])), None);
        similar_asserts::assert_eq!(wheel.remaining(ids[2]), Some(1));
        similar_asserts::assert_eq!(wheel.bif_timer_messages().len(), 3);
        similar_asserts::assert_eq!(thread_progress(), 2);
    }

    #[test]
    fn timeout_callback_retires_the_bif_timer_before_cancel() {
        let wheel = test_wheel(0);
        insert(&wheel, refn(1), 1);
        similar_asserts::assert_eq!(drain(&wheel, 1), [refn(1)]);
        assert!(wheel.cancel(refn(1)).is_none());
        assert!(!wheel.has_timers());
    }

    #[test]
    fn time_tree_timers_fire_through_the_service_timer_in_order() {
        let wheel = test_wheel(0);
        let deadline = TIMER_WHEEL_MSEC as u64 + 100;
        for id in (1..=3).map(refn) {
            insert(&wheel, id, deadline);
        }
        insert(&wheel, refn(4), deadline + 5);
        insert(&wheel, refn(5), 50);
        similar_asserts::assert_eq!(
            (1..=5)
                .map(refn)
                .filter(|&id| wheel
                    .lookup_bif_timer(ordinary_ref_words(id))
                    .unwrap()
                    .hlt())
                .count(),
            4
        );
        similar_asserts::assert_eq!(wheel.cancel(refn(2)), Some(deadline));
        similar_asserts::assert_eq!(bump(&wheel, 50), [refn(5)]);
        assert!(wheel.check_next_timeout_time(|| 50) <= deadline);
        similar_asserts::assert_eq!(bump(&wheel, deadline - 1), Vec::<u64>::new());
        similar_asserts::assert_eq!(bump(&wheel, deadline), [refn(3), refn(1)]);
        similar_asserts::assert_eq!(wheel.remaining(refn(4)), Some(5));
        similar_asserts::assert_eq!(bump(&wheel, deadline + 5), [refn(4)]);
        assert!(!wheel.has_timers());
        assert!(!wheel.data.borrow().service_timer.is_active());
    }

    #[test]
    fn deleting_a_same_time_representative_promotes_the_last_list_timer() {
        let wheel = test_wheel(0);
        let deadline = TIMER_WHEEL_MSEC as u64 + 100;
        for id in 1..=3 {
            insert(&wheel, refn(id), deadline);
        }

        wheel.cancel(refn(1)).expect("representative is active");
        wheel.data.borrow().time_tree.validate();
        similar_asserts::assert_eq!(
            wheel
                .data
                .borrow()
                .next_timeout
                .map(|timer| timer.refn_value()),
            Some(refn(3))
        );
        similar_asserts::assert_eq!(
            wheel
                .data
                .borrow()
                .time_tree
                .smallest()
                .map(|timer| timer.refn_value()),
            Some(refn(3))
        );

        similar_asserts::assert_eq!(drain(&wheel, deadline), [refn(2), refn(3)]);
        assert!(wheel.data.borrow().time_tree.root().is_none());
        similar_asserts::assert_eq!(thread_progress(), 3);
    }

    #[test]
    fn same_time_time_tree_yields_after_one_hundred_before_the_representative() {
        let wheel = test_wheel(0);
        let deadline = TIMER_WHEEL_MSEC as u64 + 100;
        for id in 1..=205 {
            insert(&wheel, refn(id), deadline);
        }

        wheel.bump_timers(deadline);
        let deliveries = DELIVERED.take();
        let fired: Vec<_> = deliveries.iter().map(|&(id, _)| id).collect();
        similar_asserts::assert_eq!(fired, (2..=205).chain([1]).map(refn).collect::<Vec<_>>(),);
        assert!(
            deliveries.contains(&(refn(102), Some(refn(1)))),
            "next service callback sees the yielded representative"
        );
        assert!(wheel.data.borrow().yielding.root.is_none());
        assert!(wheel.data.borrow().next_timeout.is_none());
        assert!(!wheel.data.borrow().service_timer.is_active());
        similar_asserts::assert_eq!(thread_progress(), 205);
    }

    #[test]
    fn a_large_bump_yields_and_continues_in_order() {
        let wheel = test_wheel(0);
        let deadline = 16_384 + 123;
        for id in (1..=20_050).map(refn) {
            insert(&wheel, id, deadline);
        }
        let mut ids = drain(&wheel, deadline);
        assert!(ids.len() < 20_050);
        assert!(wheel.next_timeout_time() <= deadline);
        ids.extend(bump(&wheel, deadline));
        similar_asserts::assert_eq!(ids, (1..=20_050).map(refn).collect::<Vec<_>>());
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (access_btm), OTP-29.1.1: a timer whose
    // timeout started cannot be canceled or read, even before its timeout has run.
    #[test]
    fn a_triggered_timer_is_no_longer_cancelable() {
        let wheel = test_wheel(0);
        insert(&wheel, refn(1), 5);
        insert(&wheel, refn(2), 5);
        similar_asserts::assert_eq!(drain(&wheel, 5), [refn(1), refn(2)]);
        assert!(wheel.cancel(refn(2)).is_none());
        similar_asserts::assert_eq!(wheel.remaining(refn(2)), None);
        assert!(!wheel.has_timers());
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (schedule_tw_timer_destroy,
    // scheduled_tw_timer_destroy), OTP-29.1.1: each timer is its own allocation, freed by a
    // later-op only after thread progress, never reused while a reader may still hold it.
    #[test]
    fn timers_are_freed_by_a_later_op_after_timeout_and_cancel() {
        let wheel = test_wheel(0);
        for round in 0..10u64 {
            for id in 0..100 {
                let id = refn(round * 1000 + id);
                insert(&wheel, id, round * 10 + 5);
            }
            for id in 0..50 {
                wheel.cancel(refn(round * 1000 + id));
            }
            similar_asserts::assert_eq!(bump(&wheel, round * 10 + 5).len(), 50);
            similar_asserts::assert_eq!(thread_progress(), 100);
        }
        assert!(!wheel.has_timers());
    }
}
