//! The scheduler's timer service on top of its timer wheel.
//!
//! Port of erts/emulator/beam/erl_hl_timer.c (the timer service: `ErtsHLTimerService` with its
//! wheel timers, the time tree of timers too far ahead for the wheel and the service timer that
//! fires the earliest of them), OTP-29.1.1. The wheel itself is [`crate::twheel`] (time.c).

mod cq;
mod raw;

use std::{cell::Cell, pin::Pin, sync::atomic::Ordering};

use crate::twheel::TWheelTimer;
#[cfg(test)]
use crate::twheel::{TIMER_WHEEL_MSEC, TimerWheel};

pub(crate) use cq::CanceledTimerQueue;

pub use arinsal_drv::PortTimerReceiver;
use arinsal_term::message::{MessageData, MessageWords, NodeFragment, OwnedSignal};
use arinsal_term::{Term, atoms};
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
    /// The absolute position in the timer wheel's millisecond ticks.
    pub pos: u64,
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
    pub fn erts_set_proc_timer_term(&self, position: TimeoutPos) {
        let timer = self.proc.receive_timer();
        if timer.word.load(Ordering::Relaxed) != 0 {
            return;
        }
        let service = self
            .esdp
            .timer_service()
            .expect("a receive timer has a normal scheduler");
        let tmr = service.insert_proc(self.esdp, position, self.proc);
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
            if !super::is_wheel_timer(word) {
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
    root: Cell<Option<TimerPtr<T>>>,
}

impl<T: crate::Task> TimerTree<T> {
    fn new() -> Self {
        Self {
            root: Cell::new(None),
        }
    }

    #[cfg(test)]
    fn root(&self) -> Option<TimerPtr<T>> {
        self.root.get()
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
    fn lookup_insert(&self, node: TimerPtr<T>) -> Option<TimerPtr<T>> {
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
    fn rotate_left(&self, x: TimerPtr<T>) {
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
    fn rotate_right(&self, x: TimerPtr<T>) {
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
    fn insert_fixup(&self, mut node: TimerPtr<T>) {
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

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_smallest), OTP-29.1.1.
    fn smallest(&self) -> Option<TimerPtr<T>> {
        let mut node = self.root.get()?;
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
    fn replace(&self, old: TimerPtr<T>, new: TimerPtr<T>) {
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
    fn delete(&self, node: TimerPtr<T>) {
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
    fn transplant(&self, old: TimerPtr<T>, new: Option<TimerPtr<T>>) {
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
        mut node: Option<TimerPtr<T>>,
        mut parent: Option<TimerPtr<T>>,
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
        if let Some(root) = self.root.get() {
            assert!(!Self::red(Some(root)));
            assert_eq!(Self::parent(root), None);
        }
        walk(self.root.get(), None, None);
    }
}

#[derive(Clone, Copy, Default)]
struct SameTimeListYieldState {
    dummy: i32,
}

#[repr(C)]
struct ErtsYieldingTimeoutState<T: crate::Task> {
    root: Cell<Option<TimerPtr<T>>>,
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

// Port of erts/emulator/beam/erl_hl_timer.c (same_time_list_foreach_destroy_yielding),
// OTP-29.1.1.
fn same_time_list_foreach_destroy_yielding<T: crate::Task>(
    root: TimerPtr<T>,
    state: &SameTimeListYieldState,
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

/// The high-level timer service of one normal scheduler.
// Port of erts/emulator/beam/erl_hl_timer.c (ErtsHLTimerService), OTP-29.1.1.
#[repr(C)]
pub(crate) struct TimerService<T: crate::Task> {
    /// The cross-scheduler cancellation queue, with a scheduler-owned head.
    pub(crate) canceled_queue: CanceledTimerQueue,
    /// `srv->time_tree`: representative timer nodes too far ahead for the wheel.
    time_tree: TimerTree<T>,
    /// `srv->btm_tree`: the BIF timers started with a reference, by `refn`.
    btm_tree: BtmTree<T>,
    next_timeout: Cell<Option<TimerPtr<T>>>,
    yielding: ErtsYieldingTimeoutState<T>,
    /// Wheel node set at the earliest time-tree timeout.
    service_timer: TWheelTimer,
}

/// Create the permanent service of a normal scheduler.
// Port of erts/emulator/beam/erl_hl_timer.c (erts_create_timer_service), OTP-29.1.1.
pub(crate) fn erts_create_timer_service<T: crate::Task>(current: u64) -> &'static TimerService<T> {
    let service = Box::leak(Box::new(TimerService {
        canceled_queue: CanceledTimerQueue::new(),
        time_tree: TimerTree::new(),
        btm_tree: BtmTree::default(),
        next_timeout: Cell::new(None),
        yielding: ErtsYieldingTimeoutState {
            root: Cell::new(None),
            state: SameTimeListYieldState::default(),
        },
        service_timer: TWheelTimer::new(),
    }));
    service.canceled_queue.init(current);
    service
}

impl<T: crate::Task> TimerService<T> {
    fn service_timer(&'static self) -> Pin<&'static TWheelTimer> {
        Pin::static_ref(&self.service_timer)
    }

    /// `create_tw_timer` / `create_hl_timer` with `ERTS_TMR_BIF`: a timer of reference
    /// `refn` to the registered name `name`, or to a process the caller sets as
    /// `receiver.proc`.
    // Port of erts/emulator/beam/erl_hl_timer.c (create_tw_timer, create_hl_timer,
    // init_btm_specifics), OTP-29.1.1.
    pub(crate) fn insert_bif_timer(
        &'static self,
        esdp: &crate::ErtsSchedulerData<T>,
        position: TimeoutPos,
        name: Option<arinsal_term::Atom>,
        refn: [u32; 3],
        message: Term,
    ) -> TimerPtr<T> {
        let index = TimerPtr::create_bif(
            position.hlt,
            position.short_time,
            esdp.worker.expect("BIF timer scheduler") + 1,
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
        self.set_timer(esdp, index, tw_bif_timer_timeout::<T>, position.pos);
        index
    }

    /// A port timer (`ERTS_TMR_PORT`): the returned `ErtsTimer *` word goes into
    /// `prt->common.timer`, which holds the second reference.
    pub(crate) fn insert_port(
        &'static self,
        esdp: &crate::ErtsSchedulerData<T>,
        hlt: bool,
        deadline: u64,
        receiver: PortTimerReceiver,
    ) -> u64 {
        let index = TimerPtr::create(
            hlt,
            esdp.worker.expect("port timer scheduler") + 1,
            deadline,
        );
        index.set_port_receiver(receiver);
        self.set_timer(esdp, index, tw_port_timeout::<T>, deadline);
        index.to_word()
    }

    /// A receive timer (`ERTS_TMR_PROC`) of the process whose reference `proc_` holds: the
    /// returned `ErtsTimer *` word goes into `c_p->common.timer`, which holds the second of
    /// the timer's two references.
    pub(crate) fn insert_proc(
        &'static self,
        esdp: &crate::ErtsSchedulerData<T>,
        position: TimeoutPos,
        process: crate::ProcPtr<T>,
    ) -> u64 {
        let index = TimerPtr::create(
            position.hlt,
            esdp.worker.expect("receive timer scheduler") + 1,
            position.pos,
        );
        index.set_proc_receiver(process);
        self.set_timer(esdp, index, tw_proc_timeout::<T>, position.pos);
        index.to_word()
    }

    /// A callback timer (`ERTS_TMR_CALLBACK`).
    pub(crate) fn insert_callback(
        &'static self,
        esdp: &crate::ErtsSchedulerData<T>,
        hlt: bool,
        deadline: u64,
        callback: crate::TimerCallback,
        arg: usize,
    ) {
        let index = TimerPtr::create(
            hlt,
            esdp.worker.expect("callback timer scheduler") + 1,
            deadline,
        );
        index.set_callback(callback, arg);
        self.set_timer(esdp, index, tw_callback_timeout::<T>, deadline);
    }

    fn set_timer(
        &'static self,
        esdp: &crate::ErtsSchedulerData<T>,
        index: TimerPtr<T>,
        timeout: crate::twheel::TimeoutProc,
        deadline: u64,
    ) {
        if index.hlt() {
            self.insert_hl_timer(esdp, index);
        } else {
            let pos = deadline.min(i64::MAX as u64) as i64;
            esdp.timer_wheel()
                .expect("normal scheduler wheel")
                .set_timer(index.tw(), timeout, index.as_arg(), pos);
        }
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (create_hl_timer), OTP-29.1.1.
    fn insert_hl_timer(&'static self, esdp: &crate::ErtsSchedulerData<T>, index: TimerPtr<T>) {
        let deadline = index.hl_timeout();
        let next_timeout = self.next_timeout.get();
        if next_timeout.is_none_or(|current| deadline < current.hl_timeout()) {
            if next_timeout.is_some() {
                esdp.timer_wheel()
                    .expect("normal scheduler wheel")
                    .cancel_timer(self.service_timer());
            }
            self.set_service_timer(esdp, deadline);
            self.next_timeout.set(Some(index));
        }

        if let Some(representative) = self.time_tree.lookup_insert(index) {
            index.set_time_same_time(Some(representative));
            same_time_list_insert(representative, index);
        }
    }

    // Port of erl_hl_timer.c (create_hl_timer and hlt_service_timeout), OTP-29.1.1.
    fn set_service_timer(&'static self, esdp: &crate::ErtsSchedulerData<T>, deadline: u64) {
        esdp.timer_wheel()
            .expect("normal scheduler wheel")
            .set_timer(
                self.service_timer(),
                raw::hlt_service_timeout::<T>,
                std::ptr::from_ref(esdp).cast_mut().cast(),
                deadline.min(i64::MAX as u64) as i64,
            );
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (hlt_delete_timer), OTP-29.1.1.
    fn delete_hl_timer(&'static self, esdp: &crate::ErtsSchedulerData<T>, index: TimerPtr<T>) {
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
            if self.next_timeout.get() == Some(index) {
                self.next_timeout.set(Some(container));
            }
        } else {
            self.time_tree.delete(index);
            if self.next_timeout.get() == Some(index) {
                esdp.timer_wheel()
                    .expect("normal scheduler wheel")
                    .cancel_timer(self.service_timer());
                let next = self.time_tree.smallest();
                self.next_timeout.set(next);
                if let Some(next) = next {
                    self.set_service_timer(esdp, next.hl_timeout());
                }
            }
        }
        index.set_time_parent_word(NOT_IN_TABLE);
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (tw_timer_dec_refc, hl_timer_dec_refc),
    // OTP-29.1.1.
    #[inline]
    fn release_entry(index: TimerPtr<T>) {
        if index.get().release_reference() {
            index.schedule_destroy();
        }
    }
}

// Port of erts/emulator/beam/erl_hl_timer.c (init_btm_message), OTP-29.1.1.
fn init_btm_message(message: Term) -> (Term, Option<NodeFragment>) {
    let words = if message.is_immed() {
        0
    } else {
        arinsal_term::size_object(message)
    };
    if words == 0 {
        return (message, None);
    }
    let mut bp = NodeFragment::new_message_buffer(words);
    let message = arinsal_term::copy_struct(message, &mut bp.fragment_mut(), words)
        .expect("a live BIF timer term has a valid copy layout");
    (message, Some(bp))
}

/// A paused timer's remaining time, term and independently owned message buffer.
// Port of erts/emulator/beam/erl_hl_timer.c (ErtsPausedBifTimer, create_paused_bif_timer),
// OTP-29.1.1.
pub(crate) struct PausedBifTimer {
    pub(crate) remaining: u64,
    pub(crate) message: Term,
    pub(crate) bp: Option<NodeFragment>,
}

impl PausedBifTimer {
    fn new<T: crate::Task>(timer: TimerPtr<T>, now: impl FnOnce() -> u64) -> Self {
        let (message, bp) = init_btm_message(timer.btm().message());
        Self {
            remaining: timer.read_timeout().saturating_sub(now()),
            message,
            bp,
        }
    }
}

// Port of erts/emulator/beam/erl_hl_timer.c (bif_timer_timeout), OTP-29.1.1.
fn bif_timer_timeout<T: crate::Task>(
    esdp: &crate::ErtsSchedulerData<T>,
    service: &TimerService<T>,
    index: TimerPtr<T>,
) {
    if index.btm().time_out() {
        let send = |process: &crate::ProcRef<T>| {
            let btm = index.btm();
            let mut node = OwnedSignal::<crate::Event<T::Message>>::new_message(
                MessageWords {
                    data: btm.take_buffer().map(MessageData::heap_frag),
                    term: btm.message(),
                    token: Term::atom(atoms::UNDEFINED),
                },
                0,
            );
            node.set_from(Term::atom(atoms::CLOCK_SERVICE));
            let _ = crate::erts_queue_message(esdp, process, 0, node);
            if index.unlink_bif_timer(process) {
                index.get().pre_dec_refc();
            }
        };
        if let Some(name) = index.receiver_name() {
            if let Some(pid) = T::erts_whereis_name_to_id(name) {
                crate::erts_proc_lookup(esdp, pid, |receiver| send(receiver.proc_ref()));
            }
        } else {
            index.with_receiver_proc(send);
        }
        drop(index.btm().take_buffer());
    }
    service.btm_tree.delete_timer(index);
}

// Port of erts/emulator/beam/erl_hl_timer.c (hlt_proc_timeout), OTP-29.1.1.
fn hlt_proc_timeout<T: crate::Task>(esdp: &crate::ErtsSchedulerData<T>, index: TimerPtr<T>) {
    if proc_timeout_common(esdp, index) {
        TimerService::release_entry(index);
    }
}

// Port of erts/emulator/beam/erl_hl_timer.c (proc_timeout_common), OTP-29.1.1.
// MSG_RECEIVE serializes the timeout's state read with the receiver clearing ACTIVE.
fn proc_timeout_common<T: crate::Task>(
    esdp: &crate::ErtsSchedulerData<T>,
    index: TimerPtr<T>,
) -> bool {
    index
        .with_receiver_proc(|process| {
            if process
                .rtimer
                .word
                .compare_exchange(
                    index.to_word(),
                    super::PTMR_TIMEDOUT,
                    Ordering::SeqCst,
                    Ordering::Relaxed,
                )
                .is_err()
            {
                return false;
            }
            process.shared.input.take_receive_lock();
            let state = process.shared.input.state().load(Ordering::Acquire);
            process.shared.input.release_receive_lock();
            if state & (crate::psflg::ACTIVE | crate::psflg::EXITING) == 0 {
                esdp.run_queue.schedule_process(process, Some(state), 0);
            }
            true
        })
        .unwrap_or(false)
}

// Port of erts/emulator/beam/erl_hl_timer.c (hlt_port_timeout), OTP-29.1.1.
fn hlt_port_timeout<T: crate::Task>(index: TimerPtr<T>) {
    if index.port_timeout() {
        TimerService::release_entry(index);
    }
}

// Port of erts/emulator/beam/erl_hl_timer.c (hlt_timeout), OTP-29.1.1.
fn hlt_timeout<T: crate::Task>(
    esdp: &crate::ErtsSchedulerData<T>,
    service: &TimerService<T>,
    index: TimerPtr<T>,
) {
    if index.is_bif_timer() {
        bif_timer_timeout(esdp, service, index);
    } else if index.is_proc_timer() {
        hlt_proc_timeout(esdp, index);
    } else if index.is_port_timer() {
        hlt_port_timeout(index);
    } else {
        debug_assert!(index.is_callback_timer());
        index.run_callback();
    }
    index.set_time_parent_word(NOT_IN_TABLE);
    TimerService::release_entry(index);
}

// Port of erts/emulator/beam/erl_hl_timer.c (hlt_service_timeout), OTP-29.1.1.
fn hlt_service_timeout<T: crate::Task>(esdp: &crate::ErtsSchedulerData<T>) {
    let service = esdp.timer_service().expect("normal scheduler service");
    let timer = service
        .next_timeout
        .get()
        .expect("service timer's next timeout");
    let yield_root = service.yielding.root.get();
    debug_assert!(yield_root.is_none_or(|root| root == timer));
    debug_assert!(timer.hl_timeout() <= esdp.last_monotonic_time.get() / 1_000_000);
    if yield_root.is_none() {
        service.time_tree.delete(timer);
        timer.set_time_parent_word(NOT_IN_TABLE);
    }

    let yielding = (timer.time_same_time().is_some() || yield_root.is_some())
        && same_time_list_foreach_destroy_yielding(
            timer,
            &service.yielding.state,
            TIMEOUT_YIELD_LIMIT,
            |index| hlt_timeout(esdp, service, index),
        );
    let next = if yielding {
        service.yielding.root.set(Some(timer));
        Some(timer)
    } else {
        service.yielding.root.set(None);
        hlt_timeout(esdp, service, timer);
        let next = service.time_tree.smallest();
        service.next_timeout.set(next);
        next
    };
    if let Some(next) = next {
        service.set_service_timer(esdp, next.hl_timeout());
    }
}

// Port of erts/emulator/beam/erl_hl_timer.c (tw_bif_timer_timeout), OTP-29.1.1.
fn tw_bif_timer_timeout<T: crate::Task>(arg: *mut ()) {
    crate::erts_get_scheduler_data::<T, _>(|esdp| {
        let service = esdp.timer_service().expect("normal scheduler service");
        let index = TimerPtr::from_arg(arg);
        bif_timer_timeout(esdp, service, index);
        TimerService::release_entry(index);
    })
    .expect("wheel timer timeout runs on the owning scheduler");
}

// Port of erts/emulator/beam/erl_hl_timer.c (tw_proc_timeout), OTP-29.1.1.
fn tw_proc_timeout<T: crate::Task>(arg: *mut ()) {
    let index = TimerPtr::from_arg(arg);
    crate::erts_get_scheduler_data::<T, _>(|esdp| {
        if proc_timeout_common(esdp, index) {
            TimerService::release_entry(index);
        }
        TimerService::release_entry(index);
    })
    .expect("wheel timer timeout runs on the owning scheduler");
}

// Port of erts/emulator/beam/erl_hl_timer.c (tw_port_timeout), OTP-29.1.1.
fn tw_port_timeout<T: crate::Task>(arg: *mut ()) {
    let index = TimerPtr::<T>::from_arg(arg);
    if index.port_timeout() {
        TimerService::release_entry(index);
    }
    TimerService::release_entry(index);
}

// Port of erts/emulator/beam/erl_hl_timer.c (tw_callback_timeout), OTP-29.1.1.
fn tw_callback_timeout<T: crate::Task>(arg: *mut ()) {
    let index = TimerPtr::<T>::from_arg(arg);
    let (callback, arg) = index.callback();
    TimerService::release_entry(index);
    callback(arg);
}

impl<T: crate::Task> TimerService<T> {
    /// The BIF timer of `refn` while still set: in `btm_tree` (`btm_rbt_lookup`) until it
    /// times out or its cancel is cleaned up.
    fn lookup_bif_timer(&self, refn: [u32; 3]) -> Option<TimerPtr<T>> {
        self.btm_tree.lookup_timer(refn)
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
        paused: &mut super::PausedBifTimers,
        now: impl FnOnce() -> u64,
    ) {
        paused.list.push(PausedBifTimer::new(index, now));
    }

    /// setup_bif_timer discarded a timer before it published a receiver-tree reference.
    // Port of erts/emulator/beam/erl_hl_timer.c (setup_bif_timer: btm_rbt_delete,
    // free_message_buffer, cancel_tw_timer/hlt_delete_timer, timer_destroy), OTP-29.1.1.
    pub(crate) fn discard_unlinked_bif_timer(
        &'static self,
        esdp: &crate::ErtsSchedulerData<T>,
        index: TimerPtr<T>,
    ) {
        self.btm_tree.delete_timer(index);
        drop(index.btm().take_buffer());
        self.cancel_timer(esdp, index);
        index.destroy();
    }

    fn cancel_timer(&'static self, esdp: &crate::ErtsSchedulerData<T>, index: TimerPtr<T>) {
        if index.hlt() {
            self.delete_hl_timer(esdp, index);
        } else {
            esdp.timer_wheel()
                .expect("normal scheduler wheel")
                .cancel_timer(index.tw());
        }
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (access_btm, cancel_bif_timer), OTP-29.1.1.
    pub(crate) fn access_btm(
        &'static self,
        esdp: &crate::ErtsSchedulerData<T>,
        refn: [u32; 3],
        cancel: bool,
        now: impl FnOnce() -> u64,
    ) -> Option<u64> {
        let index = self.lookup_bif_timer(refn)?;
        let (remaining, unlinked) = index.access_btm(cancel, now)?;
        if !cancel {
            return Some(remaining);
        }
        self.btm_tree.delete_timer(index);
        if unlinked {
            let last = index.get().release_reference();
            debug_assert!(!last, "the wheel still retains the timer");
        }
        self.cancel_timer(esdp, index);
        Self::release_entry(index);
        Some(remaining)
    }

    /// Clean up a timer canceled on its owner's behalf (the receiver's cancel of its receive
    /// timer, a won BIF-timer cancel), queued or local: out of `btm_tree`, off the wheel or
    /// the time tree with the wheel's reference, then the canceller's reference dropped. A
    /// timer whose timeout ran meanwhile has already left the wheel and dropped that one.
    // Port of erts/emulator/beam/erl_hl_timer.c (cleanup_sched_local_canceled_timer, called by
    // continue_cancel_ptimer, exit_cancel_bif_timer, access_btm and handle_canceled_queue),
    // OTP-29.1.1.
    pub(crate) fn cleanup_canceled(
        &'static self,
        esdp: &crate::ErtsSchedulerData<T>,
        index: TimerPtr<T>,
    ) {
        debug_assert_eq!(Some(index.sid() - 1), esdp.worker);
        if index.is_bif_timer() {
            self.btm_tree.delete_timer(index);
        }
        if index.wheel_active() {
            self.cancel_timer(esdp, index);
            Self::release_entry(index);
        }
        Self::release_entry(index);
    }

    /// Messages of the active BIF timers (`send_after`, `start_timer`) of this service, for the
    /// debug node-reference accounting.
    // Port of erts/emulator/beam/erl_hl_timer.c (debug_btm_foreach: only an active timer's
    // message is reported), OTP-29.1.1.
    pub(crate) fn bif_timer_messages(&self) -> Vec<Term> {
        let mut messages = Vec::new();
        self.btm_tree.for_each_timer(|index| {
            let node = index.btm().get_ref();
            if node.is_active() {
                messages.push(node.message());
            }
        });
        messages
    }

    #[cfg(test)]
    pub(crate) fn has_timers(&self, wheel: &TimerWheel) -> bool {
        let mut wheel_timer = false;
        for callback in [
            tw_bif_timer_timeout::<T>,
            tw_proc_timeout::<T>,
            tw_port_timeout::<T>,
            tw_callback_timeout::<T>,
        ] {
            wheel.debug_foreach(callback, |_, _| wheel_timer = true);
        }
        wheel_timer || self.time_tree.root.get().is_some() || self.yielding.root.get().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::unique::ordinary_ref_words;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Barrier, mpsc};
    use std::{cell::RefCell, process::Command};

    struct DropMessage(Arc<AtomicBool>);

    impl Drop for DropMessage {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    struct ObservedMessage(u64);
    arinsal_term::magic_payload!(
        DropMessage => drop_canceled_timer_message,
        ObservedMessage => drop_expired_timer_message,
    );

    thread_local! {
        static DELIVERED: RefCell<Vec<(u64, Option<u64>)>> = const { RefCell::new(Vec::new()) };
    }

    impl Drop for ObservedMessage {
        fn drop(&mut self) {
            let root = crate::erts_get_scheduler_data::<TestTask, _>(|esdp| {
                esdp.timer_service()
                    .unwrap()
                    .yielding
                    .root
                    .get()
                    .map(|t| t.refn_value())
            })
            .flatten();
            DELIVERED.with_borrow_mut(|delivered| delivered.push((self.0, root)));
        }
    }

    /// A BIF timer to a pid, with the receiver tree's reference but no `receiver.proc`.
    fn insert_to_process(
        esdp: &crate::ErtsSchedulerData<TestTask>,
        refn: u64,
        deadline: u64,
        payload: impl arinsal_term::MagicPayload,
    ) -> TimerPtr<TestTask> {
        let mut heap = arinsal_term::VecHeap::new();
        let message = arinsal_term::TermBuilder::new(&mut heap)
            .magic_ref(arinsal_term::MagicBin::new(payload));
        let position = TimeoutPos {
            pos: deadline,
            hlt: false,
            short_time: false,
        };
        esdp.timer_service().unwrap().insert_bif_timer(
            esdp,
            position,
            None,
            ordinary_ref_words(refn),
            message,
        )
    }

    struct TestTask {
        id: u64,
    }

    impl crate::Task for TestTask {
        type Message = ();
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
    fn insert(wheel: &TimerTest, refn: u64, deadline: u64) -> TimerPtr<TestTask> {
        let tmo = deadline.saturating_sub(wheel.now());
        let position = TimeoutPos {
            pos: deadline,
            hlt: tmo >= TIMER_WHEEL_MSEC as u64,
            short_time: tmo < BIF_TIMER_SHORT_TIME as u64,
        };
        let mut heap = arinsal_term::VecHeap::new();
        let message = arinsal_term::TermBuilder::new(&mut heap)
            .magic_ref(arinsal_term::MagicBin::new(ObservedMessage(refn)));
        wheel.service().insert_bif_timer(
            wheel.esdp,
            position,
            Some(arinsal_term::Atom(1)),
            ordinary_ref_words(refn),
            message,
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
            wheel.service().time_tree.validate();
        }
        for key in keys {
            wheel.cancel(refn(key)).expect("timer remains in the tree");
            wheel.service().time_tree.validate();
        }
        similar_asserts::assert_eq!(wheel.service().time_tree.root(), None);
        similar_asserts::assert_eq!(thread_progress(), 2_000);
    }

    // Let the owner's real later-op list reach a reclamation point, then process it.
    fn thread_progress() -> usize {
        crate::erts_get_scheduler_data::<TestTask, _>(|esdp| {
            let managed = esdp.thr_progress_data().unwrap();
            let progress = &esdp.run_queue.progress;
            let target = crate::thr_progress::erts_thr_progress_later(managed);
            while !progress.reached(target) {
                crate::thr_progress::scheduler_progress(managed);
            }
            drain_cleanup_ops(esdp)
        })
        .unwrap()
    }

    fn pending_cleanup_ops<T: crate::Task>(esdp: &crate::ErtsSchedulerData<T>) -> usize {
        crate::thr_progress::raw::aux_work_later_ref(esdp.aux_work_data.later_cell()).list_len()
    }

    fn drain_cleanup_ops<T: crate::Task>(esdp: &crate::ErtsSchedulerData<T>) -> usize {
        use crate::thr_progress::{LaterOpHandle, handle_thr_prgr_later_op};
        let count = pending_cleanup_ops(esdp);
        let current = esdp.run_queue.progress.current_value();
        loop {
            match handle_thr_prgr_later_op(
                esdp.aux_work_data.later_cell(),
                current,
                &esdp.ssi.aux_work,
            ) {
                LaterOpHandle::Empty => return count,
                LaterOpHandle::More => {}
                LaterOpHandle::Waiting => panic!("cleanup is still waiting for thread progress"),
            }
        }
    }

    /// `btm.refn` of the BIF timer made with reference number `n`.
    const fn refn(n: u64) -> u64 {
        n
    }

    struct TimerTest {
        _key: crate::sched_data_key::SchedDataKey,
        scheduler: crate::Scheduler<TestTask>,
        esdp: &'static crate::ErtsSchedulerData<TestTask>,
    }

    impl std::ops::Deref for TimerTest {
        type Target = TimerService<TestTask>;

        fn deref(&self) -> &Self::Target {
            self.service()
        }
    }

    impl TimerTest {
        fn service(&self) -> &'static TimerService<TestTask> {
            self.esdp.timer_service().unwrap()
        }

        fn wheel(&self) -> &TimerWheel {
            self.esdp.timer_wheel().unwrap()
        }

        fn now(&self) -> u64 {
            self.esdp.last_monotonic_time.get() / 1_000_000
        }

        fn bump_timers(&self, now: u64) {
            self.esdp.last_monotonic_time.set(now * 1_000_000);
            self.wheel().bump_timers(now as i64);
        }

        fn cancel(&self, id: u64) -> Option<u64> {
            self.service()
                .access_btm(self.esdp, ordinary_ref_words(id), true, || self.now())
        }

        fn remaining(&self, id: u64) -> Option<u64> {
            self.service()
                .access_btm(self.esdp, ordinary_ref_words(id), false, || self.now())
        }

        fn cleanup_canceled(&self, timer: TimerPtr<TestTask>) {
            self.service().cleanup_canceled(self.esdp, timer);
        }

        fn has_timers(&self) -> bool {
            self.service().has_timers(self.wheel())
        }

        fn insert_receive_timer(&self, deadline: u64, active: bool) -> u64 {
            let pid = self.scheduler.spawn(TestTask { id: 0 }).unwrap();
            let process = self.scheduler.inner.table.lookup(pid).unwrap();
            let position = TimeoutPos {
                pos: deadline,
                hlt: false,
                short_time: true,
            };
            let timer =
                self.service()
                    .insert_proc(self.esdp, position, crate::ProcPtr::of(&process));
            if active {
                process.rtimer.word.store(timer, Ordering::Relaxed);
            }
            timer
        }
    }

    fn test_scheduler(workers: usize) -> crate::Scheduler<TestTask> {
        arinsal_alloc::typed::configure(workers, 0).expect("start emulator allocators");
        crate::Scheduler::erts_init_scheduling(
            crate::Config {
                workers,
                max_processes: 32,
                ..crate::Config::default()
            },
            1,
        )
    }

    fn test_wheel(worker: usize) -> TimerTest {
        let scheduler = test_scheduler(worker + 1);
        let esdp = scheduler.inner.scheduler_data[worker].data().unwrap();
        init_test_time_sup(esdp);
        let progress = &scheduler.inner.progress;
        std::thread::scope(|scope| {
            park_other_managed_threads(scope, progress, &[worker + 1]);
            let managed =
                crate::ssi::raw::register_managed(progress, esdp.ssi, Some(worker + 1), false);
            assert!(
                esdp.normal
                    .as_ref()
                    .unwrap()
                    .thr_progress_data
                    .set(managed)
                    .is_ok()
            );
        });
        TimerTest {
            _key: crate::sched_data_key::SchedDataKey::set(esdp),
            scheduler,
            esdp,
        }
    }

    fn init_test_time_sup<T: crate::Task>(esdp: &crate::ErtsSchedulerData<T>) {
        // These wheel walks use exact ticks on a manually advanced clock.
        let wheel = Box::leak(Box::new(TimerWheel::new(0)));
        esdp.timer_wheel.set(Some(wheel));
        esdp.next_tmo_ref
            .set(Some(crate::twheel::erts_get_next_timeout_reference(wheel)));
        let service = erts_create_timer_service(esdp.run_queue.progress.current_value());
        esdp.timer_service.set(Some(service));
    }

    fn park_other_managed_threads<'scope, 'env>(
        scope: &'scope std::thread::Scope<'scope, 'env>,
        progress: &'scope Arc<crate::thr_progress::ThrProgress>,
        active: &[usize],
    ) {
        for (id, ssi) in crate::ssi::aligned_sched_sleep_info().iter().enumerate() {
            if !active.contains(&id) {
                scope.spawn(move || {
                    let _managed =
                        crate::ssi::raw::register_managed(progress, ssi, Some(id), false);
                    crate::thr_progress::scheduler_prepare_wait();
                });
            }
        }
    }

    #[test]
    fn remote_cancellation_waits_for_queue_progress_and_timer_reclamation_progress() {
        let scheduler = test_scheduler(2);
        let progress = &scheduler.inner.progress;
        let esdp = scheduler.inner.scheduler_data[0].data().unwrap();
        let source_ssi = scheduler.inner.scheduler_data[1].ssi();
        init_test_time_sup(esdp);
        let _key = crate::sched_data_key::SchedDataKey::set(esdp);
        let freed = Arc::new(AtomicBool::new(false));
        let timer_id = refn(77);
        let service = esdp.timer_service().unwrap();
        insert_to_process(esdp, timer_id, 100, DropMessage(Arc::clone(&freed)));
        let timer = service
            .lookup_bif_timer(ordinary_ref_words(timer_id))
            .expect("inserted timer");
        let timer_word = timer.to_word();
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
        std::thread::scope(|scope| {
            park_other_managed_threads(scope, progress, &[1, 2]);
            let progress_ref = Arc::clone(progress);
            let queue_ref = &service.canceled_queue;
            let barrier_ref = Arc::clone(&barrier);
            let freed_ref = &freed;
            let target_ref = &target;
            scope.spawn(move || {
                let managed =
                    crate::ssi::raw::register_managed(&progress_ref, source_ssi, Some(2), false);
                let timer = TimerPtr::<TestTask>::from_word(timer_word);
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

            let managed = crate::ssi::raw::register_managed(progress, esdp.ssi, Some(1), false);
            ready_rx.recv().unwrap();
            let handle = || {
                handle_canceled_queue::<TestTask>(
                    &service.canceled_queue,
                    service,
                    progress,
                    &managed,
                    true,
                    100,
                    |timer| service.cleanup_canceled(esdp, timer),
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
            assert!(first.need_thr_progress);
            assert!(!last_need_thr_progress);
        });
        assert!(freed.load(Ordering::SeqCst));
        // The timer remains addressable with refc zero until the scheduled later-op runs.
        similar_asserts::assert_eq!(pending_cleanup_ops(esdp), 1);
        similar_asserts::assert_eq!(
            TimerPtr::<TestTask>::from_word(timer_word)
                .get()
                .references(),
            0
        );
        similar_asserts::assert_eq!(drain_cleanup_ops(esdp), 1);
        similar_asserts::assert_eq!(pending_cleanup_ops(esdp), 0);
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
            if wheel.wheel().next_timeout_time() as u64 > now || !wheel.has_timers() {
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
    fn bif_timer_queues_its_existing_buffer_on_a_message_reference() {
        let wheel = test_wheel(0);
        let pid = wheel.scheduler.spawn(TestTask { id: 0 }).unwrap();
        let process = wheel.scheduler.inner.table.lookup(pid).unwrap();
        let mut heap = arinsal_term::VecHeap::new();
        let message = Term::local_ref(&mut heap, ordinary_ref_words(refn(2)));
        let timer = wheel.service().insert_bif_timer(
            wheel.esdp,
            TimeoutPos {
                pos: 10,
                hlt: false,
                short_time: true,
            },
            None,
            ordinary_ref_words(refn(1)),
            message,
        );
        {
            let process = crate::ProcPtr::of(&process);
            let mut btm = process.lock_btm();
            TimerService::link_bif_target(timer, process.inc_refc(), &mut btm.tree);
        }
        let copied = timer.btm().message();
        assert_ne!(copied, message);
        drop(heap);

        wheel.bump_timers(10);
        let node = process.input.fetch_first().0.expect("timer message");
        similar_asserts::assert_eq!(node.from(), Term::atom(atoms::CLOCK_SERVICE));
        assert!(node.fragment_words().is_none());
        let words = node.message_words();
        similar_asserts::assert_eq!(words.token, Term::atom(atoms::UNDEFINED));
        similar_asserts::assert_eq!(words.term, copied);
        assert!(words.has_heap_frag());
        similar_asserts::assert_eq!(
            words.term.local_ref_numbers(),
            Some(ordinary_ref_words(refn(2)))
        );
    }

    #[test]
    fn process_exit_retires_each_timer_targeting_that_process() {
        let wheel = test_wheel(0);
        insert_to_process(wheel.esdp, refn(1), 10, ObservedMessage(1));
        insert_to_process(wheel.esdp, refn(2), 20, ObservedMessage(2));
        insert_to_process(wheel.esdp, refn(3), 30, ObservedMessage(3));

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
        insert_to_process(wheel.esdp, refn(1), 10, ObservedMessage(1));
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
            similar_asserts::assert_eq!(TimerPtr::<TestTask>::from_word(tmr).sid(), 5);
            similar_asserts::assert_eq!(TimerPtr::<TestTask>::from_word(tmr).get().references(), 2);
        }

        // The timeout wins the word: the handle's reference goes with the wheel's.
        let timer = TimerPtr::<TestTask>::from_word(timed_out);
        let process = timer.with_receiver_proc(Clone::clone).unwrap();
        wheel.bump_timers(10);
        similar_asserts::assert_eq!(
            process.rtimer.word.load(Ordering::Relaxed),
            crate::erl_process::PTMR_TIMEDOUT
        );
        similar_asserts::assert_eq!(thread_progress(), 1);

        // The receiver cancels first: the owner's cleanup unlinks it and drops both.
        wheel.cleanup_canceled(TimerPtr::<TestTask>::from_word(canceled));
        similar_asserts::assert_eq!(thread_progress(), 1);
        similar_asserts::assert_eq!(drain(&wheel, 25), Vec::<u64>::new());

        // The receiver's cancel is queued while the timeout runs and loses the word: the
        // timeout drops only the wheel's reference, the queued cleanup the handle's.
        wheel.bump_timers(30);
        let timer = TimerPtr::<TestTask>::from_word(lost);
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
        let timed_out = wheel
            .service()
            .insert_port(wheel.esdp, false, 10, expired_port.receiver());
        wheel_handle.store(timed_out, Ordering::Relaxed);
        expired_port.driver_port().set_timer(10);
        let canceled = wheel
            .service()
            .insert_port(wheel.esdp, false, 20, cancel_port.receiver());
        wheel_handle.store(canceled, Ordering::Relaxed);
        cancel_port.driver_port().set_timer(20);
        for tmr in [timed_out, canceled] {
            similar_asserts::assert_eq!(TimerPtr::<TestTask>::from_word(tmr).sid(), 2);
            similar_asserts::assert_eq!(TimerPtr::<TestTask>::from_word(tmr).get().references(), 2);
        }

        // port_timeout_common wins the word: the handle's reference goes with the wheel's.
        let expired_owner = Arc::downgrade(&expired_port);
        drop(expired_port);
        wheel.bump_timers(10);
        let queued_port = run_queue.try_recv().unwrap();
        similar_asserts::assert_eq!(queued_port.id(), timeout_id);
        similar_asserts::assert_eq!(expired_owner.strong_count(), 1);
        assert!(!queued_port.execute(1).active);
        drop(queued_port);
        similar_asserts::assert_eq!(callbacks.try_recv().unwrap(), timeout_id);
        assert!(expired_owner.upgrade().is_none());
        // The expired timer and the executed timeout task each retire a later op.
        similar_asserts::assert_eq!(thread_progress(), 2);

        // The port cancels first: the owner's cleanup unlinks it and drops both.
        cancel_port.driver_port().cancel_timer();
        let canceled_handle = wheel_handle.swap(0, Ordering::Relaxed);
        similar_asserts::assert_eq!(canceled_handle, canceled);
        wheel.cleanup_canceled(TimerPtr::<TestTask>::from_word(canceled_handle));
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
        insert_to_process(wheel.esdp, id, 10, ObservedMessage(1));
        let index = wheel.lookup_bif_timer(ordinary_ref_words(id)).unwrap();

        similar_asserts::assert_eq!(wheel.cancel(id), Some(10));
        similar_asserts::assert_eq!(wheel.lookup_bif_timer(ordinary_ref_words(id)), None);
        similar_asserts::assert_eq!(thread_progress(), 0);
        // exit_cancel_bif_timer: the process tree drops the last reference and schedules the
        // destroy itself.
        similar_asserts::assert_eq!(index.get().references(), 1);
        index.release_exiting_bif_timer();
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
        assert!(wheel.wheel().check_next_timeout_time(|| 50) as u64 <= deadline);
        similar_asserts::assert_eq!(bump(&wheel, deadline - 1), Vec::<u64>::new());
        similar_asserts::assert_eq!(bump(&wheel, deadline), [refn(3), refn(1)]);
        similar_asserts::assert_eq!(wheel.remaining(refn(4)), Some(5));
        similar_asserts::assert_eq!(bump(&wheel, deadline + 5), [refn(4)]);
        assert!(!wheel.has_timers());
        assert!(!wheel.service_timer.is_active());
    }

    #[test]
    fn deleting_a_same_time_representative_promotes_the_last_list_timer() {
        let wheel = test_wheel(0);
        let deadline = TIMER_WHEEL_MSEC as u64 + 100;
        for id in 1..=3 {
            insert(&wheel, refn(id), deadline);
        }

        wheel.cancel(refn(1)).expect("representative is active");
        wheel.time_tree.validate();
        similar_asserts::assert_eq!(
            wheel.next_timeout.get().map(|timer| timer.refn_value()),
            Some(refn(3))
        );
        similar_asserts::assert_eq!(
            wheel.time_tree.smallest().map(|timer| timer.refn_value()),
            Some(refn(3))
        );

        similar_asserts::assert_eq!(drain(&wheel, deadline), [refn(2), refn(3)]);
        assert!(wheel.time_tree.root().is_none());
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
        assert!(wheel.yielding.root.get().is_none());
        assert!(wheel.next_timeout.get().is_none());
        assert!(!wheel.service_timer.is_active());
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
        assert!(wheel.wheel().next_timeout_time() as u64 <= deadline);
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
