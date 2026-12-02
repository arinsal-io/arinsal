//! Intrusive signal queues: singly linked lists of signal nodes with a tail pointer, so that a
//! queue is appended to another in O(1) without copying a signal.
//!
//! Port of the list handling of erts/emulator/beam/erl_proc_sig_queue.c/.h and erl_message.h
//! (`ErtsSignalCommon.next`, `ErtsSignalInQueue`/`ErtsSignalPrivQueues` `first`/`last`,
//! `enqueue_signals`, the splice of `erts_proc_sig_fetch__`), OTP-29.1.1.
//!
//! The in-queue is initialized at its final address, where its link fields can name its head
//! slot or a signal's `next` slot. Node allocation is in `arinsal_term::message`.

use crate::mailbox::non_message_signal;
use std::cell::UnsafeCell;
use std::marker::PhantomData;
use std::ptr::{NonNull, null_mut};

pub use arinsal_term::message::{OwnedSignal, SignalHost, SignalNode};

use crate::mailbox::InSignal;

/// Integer values for the queue unit tests: a node's tag is a message tag, or a signal tag
/// for a negative value (the tests' stand-in for a non-message signal).
#[cfg(test)]
pub(crate) mod test_value {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct Val<T>(pub T);

    impl<T> SignalHost for Val<T> {
        unsafe fn take_host(_: usize, _: NonNull<u8>) -> Self {
            unreachable!("test values are never host-overlaid")
        }
    }

    const MSG: usize = arinsal_term::message::sigtag::msg_tag(false);
    const SIGNAL: usize = arinsal_term::message::sigtag::make_tag(
        arinsal_term::message::sigtag::OP_FLUSH,
        arinsal_term::message::sigtag::TYPE_UNDEFINED,
        0,
    );

    impl InSignal for Val<i32> {
        fn tag(&self) -> usize {
            if self.0 >= 0 { MSG } else { SIGNAL }
        }
    }

    impl InSignal for Val<i64> {
        fn tag(&self) -> usize {
            if self.0 >= 0 { MSG } else { SIGNAL }
        }
    }

    impl InSignal for Val<u32> {
        fn tag(&self) -> usize {
            MSG
        }
    }

    impl InSignal for Val<(usize, usize)> {
        fn tag(&self) -> usize {
            MSG
        }
    }
}

mod cont;
pub(crate) mod group_leader;
mod msgq;
mod raw;
pub use cont::{SavedNMSignals, SigCont, SigContRef, SigContToken};
pub use msgq::{
    MessageQueueList, NextField, RECV_MARKER_TYPE_PRIO_Q_CONT, RECV_MARKER_TYPE_PRIO_Q_END,
    RECV_MARKER_TYPE_RECV, RECV_MARKER_TYPE_YIELD, RecvMarker, YieldAdjMsgQ,
};
pub use raw::YieldAdjMsgQOwner;

/// A link to a node of a queue (`ErtsMessage *`).
pub(crate) type NodePtr<T> = NonNull<SignalNode<T>>;

/// An `ErtsMessage **`: the slot that links to a signal.
pub(crate) type InqField<T> = *mut Option<NodePtr<T>>;

/// An in-queue (`ErtsSignalInQueue`, also the queue of a sender buffer): `first`, `last`, the
/// messages after the last non-message signal (`mlenoffs`) and the links to the first and the
/// last non-message signal (`nmsigs`). The non-message signals are chained through their
/// `specific.next`; each carries the messages between it and the one before (`mlenoffs`).
// Port of erts/emulator/beam/erl_message.h (ErtsSignalInQueue, ErtsMsgQNMSigs), OTP-29.1.1.
#[repr(C)]
pub struct SignalQueue<T: SignalHost> {
    first: UnsafeCell<Option<NodePtr<T>>>,
    last: InqField<T>,
    /// `mlenoffs`: messages after the last non-message signal.
    mlenoffs: isize,
    /// `nmsigs.next`: the field that points at the first non-message signal.
    nmsigs_next: InqField<T>,
    /// `nmsigs.last`: the field that points at the last non-message signal.
    nmsigs_last: InqField<T>,
}

// SAFETY: the queue owns its nodes like a `Vec` owns its values.
unsafe impl<T: SignalHost + Send> Send for SignalQueue<T> {}

impl<T: SignalHost> SignalQueue<T> {
    pub(crate) const fn new_unbound() -> Self {
        Self {
            first: UnsafeCell::new(None),
            last: null_mut(),
            mlenoffs: 0,
            nmsigs_next: null_mut(),
            nmsigs_last: null_mut(),
        }
    }
}

impl<T: SignalHost> Drop for SignalQueue<T> {
    fn drop(&mut self) {
        let mut node = self.first.get_mut().take();
        while let Some(current) = node {
            node = raw::take_next(current);
            // A receive marker belongs to its block (erts_proc_sig_cleanup_queues).
            if RecvMarker::is_marker_node(current) {
                continue;
            }
            // SAFETY: the queue owned the node, which came from `OwnedSignal::into_raw`.
            drop(unsafe { OwnedSignal::from_raw(current) });
        }
    }
}

impl<T: SignalHost + std::fmt::Debug> std::fmt::Debug for SignalQueue<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl<T: SignalHost> SignalQueue<T> {
    /// Initialize the links in the process, sender slot, or stack-allocated queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (proc_sig_queue_install_buffers)
    // and erl_process.c (alloc_process), OTP-29.1.1.
    pub(crate) fn init(&mut self) {
        debug_assert!(self.last.is_null());
        self.last = self.first_field();
    }

    fn first_field(&self) -> InqField<T> {
        self.first.get()
    }

    fn first_node(&self) -> Option<NodePtr<T>> {
        raw::load_next(self.first_field())
    }

    fn reset(&mut self) {
        let first = self.first_field();
        raw::store_next(first, None);
        self.last = first;
        self.mlenoffs = 0;
        self.nmsigs_next = null_mut();
        self.nmsigs_last = null_mut();
    }

    pub fn is_empty(&self) -> bool {
        self.first_node().is_none()
    }

    /// `mlenoffs`: the messages after the last non-message signal.
    pub fn mlenoffs(&self) -> isize {
        self.mlenoffs
    }

    /// Whether a non-message signal is queued (`nmsigs.next != NULL`).
    pub fn has_non_messages(&self) -> bool {
        !self.nmsigs_next.is_null()
    }

    /// Whether a message is queued: `mlenoffs` of the queue or of a non-message signal.
    pub fn has_messages(&self) -> bool {
        if self.mlenoffs != 0 {
            return true;
        }
        let mut next = self.nmsigs_next;
        while !next.is_null() {
            let nmsig = raw::load_next(next).expect("nmsigs.next names a signal");
            if OwnedSignal::mlenoffs_of(nmsig) != 0 {
                return true;
            }
            next = OwnedSignal::specific_of(nmsig);
        }
        false
    }

    /// The first signal. `None` when the queue is empty or its first node is host-overlaid (a monitor
    /// half queued as the signal itself, which has no value to lend before it is taken out).
    pub fn front(&self) -> Option<&T> {
        // The queue owns its nodes; the borrow of the queue covers the node.
        OwnedSignal::value_of(self.first_node()?)
    }

    /// [`SignalQueue::front`], mutably.
    pub fn front_mut(&mut self) -> Option<&mut T> {
        // As in `front`, with the queue borrowed exclusively.
        OwnedSignal::value_mut_of(self.first_node()?)
    }

    /// `*last = first; last = &last_node->next` in `enqueue_signals` and `LINK_MESSAGE`.
    #[inline]
    fn link_tail(&mut self, first: NodePtr<T>, last: NodePtr<T>) {
        raw::store_next(self.last, Some(first));
        self.last = raw::next_field(last);
    }

    /// Link one ordinary message directly to the in-queue.
    // Port of erts/emulator/beam/erl_message.h (LINK_MESSAGE), OTP-29.1.1.
    #[inline]
    pub(crate) fn link_message(&mut self, message: OwnedSignal<T>) {
        let node = message.into_raw();
        self.link_tail(node, node);
        self.mlenoffs += 1;
    }

    /// Attach a detached message-only run. `first` owns the head and `last` is the final node's
    /// null `next` field. Ownership of all nodes in the run passes to the queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:898 (enqueue_signals), OTP-29.1.1.
    pub(crate) fn link_message_run(
        &mut self,
        first: OwnedSignal<T>,
        last: InqField<T>,
        len: usize,
    ) {
        raw::store_next(self.last, Some(first.into_raw()));
        self.last = last;
        self.mlenoffs += len as isize;
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1141-1205 (proc_queue_signal)
    // and erl_message.c:463-480 (prepend_pending_sig_maybe), OTP-29.1.1.
    #[inline]
    pub(crate) fn prepare_signal_run(
        first: &mut OwnedSignal<T>,
        last: Option<&mut OwnedSignal<T>>,
        num_msgs: usize,
    ) -> InqField<T> {
        let Some(last) = last else {
            if num_msgs == 0 {
                first.clear_next();
                OwnedSignal::<T>::set_specific_of(first.raw_header().cast(), std::ptr::null_mut());
            }
            return null_mut();
        };
        debug_assert!(non_message_signal(first));
        last.clear_next();
        let first = first.raw_header().cast();
        let last = last.raw_header().cast();
        let next = raw::next_field(first);
        raw::store_next(next, Some(last));
        if num_msgs == 0 {
            OwnedSignal::set_mlenoffs_of(last, 0);
            OwnedSignal::set_specific_of(last, std::ptr::null_mut());
            OwnedSignal::set_specific_of(first, next);
            next
        } else {
            OwnedSignal::set_specific_of(first, std::ptr::null_mut());
            null_mut()
        }
    }

    /// Append a prepared sender run and return its in-queue state flags.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:826-975 (enqueue_signals), OTP-29.1.1.
    #[inline]
    pub(crate) fn enqueue_signals(
        &mut self,
        first: OwnedSignal<T>,
        last: Option<OwnedSignal<T>>,
        last_next: InqField<T>,
        num_msgs: usize,
    ) -> u32 {
        use crate::mailbox::psflg;

        let nmsig = non_message_signal(&first);
        let first = first.into_raw();
        let this = self.last;
        let last = last.map_or(first, OwnedSignal::into_raw);
        self.link_tail(first, last);

        let mut set = if num_msgs != 0 {
            psflg::MSG_SIG_IN_Q
        } else {
            0
        };
        if nmsig {
            if !self.nmsigs_next.is_null() {
                let sig = raw::load_next(self.nmsigs_last).expect("nmsigs.last names a signal");
                debug_assert!(OwnedSignal::specific_of(sig).is_null());
                OwnedSignal::set_specific_of(sig, this);
            } else {
                self.nmsigs_next = this;
                set |= psflg::NMSG_SIG_IN_Q;
            }
            OwnedSignal::set_mlenoffs_of(first, self.mlenoffs);
            self.mlenoffs = 0;
            self.nmsigs_last = if last_next.is_null() { this } else { last_next };
        }
        self.mlenoffs += num_msgs as isize;
        set
    }

    /// Unlink the first node, keeping `nmsigs` and the message offsets.
    fn pop_front_node(&mut self) -> Option<NonNull<SignalNode<T>>> {
        let first = self.first_node()?;
        let head = self.first_field();
        let next_field = raw::next_field(first);
        if arinsal_term::message::sigtag::is_signal(OwnedSignal::tag_of(first)) {
            debug_assert_eq!(self.nmsigs_next, head);
            debug_assert_eq!(OwnedSignal::mlenoffs_of(first), 0);
            self.nmsigs_next = OwnedSignal::specific_of(first);
            if self.nmsigs_next.is_null() {
                self.nmsigs_last = null_mut();
            }
        } else if self.nmsigs_next.is_null() {
            self.mlenoffs -= 1;
        } else {
            let nmsig = raw::load_next(self.nmsigs_next).expect("nmsigs.next names a signal");
            OwnedSignal::set_mlenoffs_of(nmsig, OwnedSignal::mlenoffs_of(nmsig) - 1);
        }
        if self.nmsigs_next == next_field {
            self.nmsigs_next = head;
        }
        if self.nmsigs_last == next_field {
            self.nmsigs_last = head;
        }
        if self.last == next_field {
            self.last = head;
        }
        raw::store_next(head, raw::take_next(first));
        Some(first)
    }

    /// Append the whole of `other`, leaving it empty.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10424-10492 (sig_inq_concat), OTP-29.1.1.
    pub fn append(&mut self, other: &mut Self) {
        let Some(first) = other.first_node() else {
            return;
        };
        let first_queue_last = self.last;
        if other.nmsigs_next.is_null() {
            self.mlenoffs += other.mlenoffs;
        } else {
            let nmsig = raw::load_next(other.nmsigs_next).expect("nmsigs.next names a signal");
            let next = other.relink_head(other.nmsigs_next, first_queue_last);
            if self.nmsigs_next.is_null() {
                self.nmsigs_next = next;
            } else {
                let sig = raw::load_next(self.nmsigs_last).expect("nmsigs.last names a signal");
                debug_assert!(OwnedSignal::specific_of(sig).is_null());
                OwnedSignal::set_specific_of(sig, next);
            }
            self.nmsigs_last = other.relink_head(other.nmsigs_last, first_queue_last);
            OwnedSignal::set_mlenoffs_of(nmsig, OwnedSignal::mlenoffs_of(nmsig) + self.mlenoffs);
            self.mlenoffs = other.mlenoffs;
        }
        raw::store_next(first_queue_last, Some(first));
        self.last = other.last;
        other.reset();
    }

    /// Translate a link into this queue's head to the slot at the splice point.
    fn relink_head(&self, field: InqField<T>, splice: InqField<T>) -> InqField<T> {
        if field == self.first_field() {
            splice
        } else {
            field
        }
    }

    pub fn iter(&self) -> Iter<'_, T> {
        Iter {
            node: self.first_node(),
            _queue: PhantomData,
        }
    }

    pub fn iter_mut(&mut self) -> IterMut<'_, T> {
        IterMut {
            node: self.first_node(),
            _queue: PhantomData,
        }
    }
}

impl<T: InSignal> SignalQueue<T> {
    /// Link an allocated node at the end.
    pub fn push_back_node(&mut self, mut signal: OwnedSignal<T>) {
        let num_msgs = usize::from(!non_message_signal(&signal));
        Self::prepare_signal_run(&mut signal, None, num_msgs);
        self.enqueue_signals(signal, None, null_mut(), num_msgs);
    }

    /// Allocate a node for `value` and link it at the end.
    pub fn push_back(&mut self, value: T) {
        self.push_back_node(OwnedSignal::new(value.tag(), value));
    }

    /// Take the first node out.
    pub fn pop_front_signal(&mut self) -> Option<OwnedSignal<T>> {
        let node = self.pop_front_node()?;
        // SAFETY: the queue owned the node, which came from `OwnedSignal::into_raw`.
        Some(unsafe { OwnedSignal::from_raw(node) })
    }

    /// Take the first signal out and free its node.
    pub fn pop_front(&mut self) -> Option<T> {
        self.pop_front_signal().map(OwnedSignal::into_value)
    }
}

/// Signals of a queue, first to last.
pub struct Iter<'a, T: SignalHost> {
    node: Option<NonNull<SignalNode<T>>>,
    _queue: PhantomData<&'a SignalQueue<T>>,
}

impl<'a, T: SignalHost> Iterator for Iter<'a, T> {
    type Item = &'a T;

    fn next(&mut self) -> Option<&'a T> {
        // Lazy nodes have no value to lend and are skipped.
        loop {
            let node = self.node?;
            // SAFETY: the iterator borrows the queue, which owns the node.
            let (value, next) = unsafe { (OwnedSignal::value_of(node), (*node.as_ptr()).next) };
            self.node = next;
            if value.is_some() {
                return value;
            }
        }
    }
}

/// Signals of a queue, first to last, mutably.
pub struct IterMut<'a, T: SignalHost> {
    node: Option<NonNull<SignalNode<T>>>,
    _queue: PhantomData<&'a mut SignalQueue<T>>,
}

impl<'a, T: SignalHost> Iterator for IterMut<'a, T> {
    type Item = &'a mut T;

    fn next(&mut self) -> Option<&'a mut T> {
        // Lazy nodes have no value to lend and are skipped.
        loop {
            let node = self.node?;
            // SAFETY: the iterator borrows the queue exclusively, and yields each node once.
            let (value, next) = unsafe { (OwnedSignal::value_mut_of(node), (*node.as_ptr()).next) };
            self.node = next;
            if value.is_some() {
                return value;
            }
        }
    }
}

impl<'a, T: SignalHost> IntoIterator for &'a SignalQueue<T> {
    type Item = &'a T;
    type IntoIter = Iter<'a, T>;

    fn into_iter(self) -> Iter<'a, T> {
        self.iter()
    }
}

impl<'a, T: SignalHost> IntoIterator for &'a mut SignalQueue<T> {
    type Item = &'a mut T;
    type IntoIter = IterMut<'a, T>;

    fn into_iter(self) -> IterMut<'a, T> {
        self.iter_mut()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;

    use super::test_value::Val;

    /// The non-message chain from `nmsigs.next` through `specific.next`: each signal's value and
    /// `mlenoffs`, then the queue's trailing `mlenoffs`. Checks that `nmsigs.last` names the
    /// last signal of the chain.
    fn chain(queue: &SignalQueue<Val<i64>>) -> (Vec<(i64, isize)>, isize) {
        let mut out = Vec::new();
        let mut field = queue.nmsigs_next;
        let mut last = None;
        while !field.is_null() {
            let node = raw::load_next(field).expect("non-message signal");
            out.push((
                OwnedSignal::value_of(node).unwrap().0,
                OwnedSignal::mlenoffs_of(node),
            ));
            last = Some(field);
            field = OwnedSignal::specific_of(node);
        }
        assert_eq!(NonNull::new(queue.nmsigs_last).map(NonNull::as_ptr), last);
        assert_eq!(raw::load_next(queue.last), None);
        if queue.is_empty() {
            assert_eq!(queue.last, queue.first_field());
        }
        (out, queue.mlenoffs)
    }

    #[test]
    fn push_pop_and_append_keep_order_and_offsets() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut first = SignalQueue::new_unbound();
        first.init();
        let mut second = SignalQueue::new_unbound();
        second.init();
        for value in [1_i64, -2, 3] {
            first.push_back(Val(value));
        }
        for value in [4_i64, -5, -6, 7] {
            second.push_back(Val(value));
        }
        assert_eq!(chain(&first), (vec![(-2, 1)], 1));
        assert_eq!(chain(&second), (vec![(-5, 1), (-6, 0)], 1));
        first.append(&mut second);
        assert!(second.is_empty());
        assert_eq!(chain(&first), (vec![(-2, 1), (-5, 2), (-6, 0)], 1));
        assert_eq!(
            first.iter().map(|v| v.0).collect::<Vec<_>>(),
            [1, -2, 3, 4, -5, -6, 7]
        );
        for value in first.iter_mut() {
            value.0 *= 10;
        }
        assert_eq!(first.pop_front(), Some(Val(10)));
        assert_eq!(chain(&first), (vec![(-20, 0), (-50, 2), (-60, 0)], 1));
        assert_eq!(first.pop_front(), Some(Val(-20)));
        assert_eq!(chain(&first), (vec![(-50, 2), (-60, 0)], 1));
        assert_eq!(first.pop_front(), Some(Val(30)));
        assert_eq!(first.pop_front(), Some(Val(40)));
        assert_eq!(first.pop_front(), Some(Val(-50)));
        assert_eq!(chain(&first), (vec![(-60, 0)], 1));
        // A queue starting with a non-message signal appended to one without any.
        second.push_back(Val(-8));
        second.push_back(Val(9));
        let mut third = SignalQueue::new_unbound();
        third.init();
        third.push_back(Val(11));
        third.append(&mut second);
        assert_eq!(chain(&third), (vec![(-8, 1)], 1));
        first.append(&mut third);
        assert_eq!(chain(&first), (vec![(-60, 0), (-8, 2)], 1));
        assert_eq!(
            first.iter().map(|v| v.0).collect::<Vec<_>>(),
            [-60, 70, 11, -8, 9]
        );
        assert!(first.has_messages() && first.has_non_messages());
        while first.pop_front().is_some() {}
        assert!(first.is_empty());
        assert_eq!(chain(&first), (vec![], 0));
        first.push_back(Val(7));
        assert_eq!(first.front(), Some(&Val(7)));
        assert!(first.has_messages() && !first.has_non_messages());
    }

    #[test]
    fn dropping_a_queue_frees_its_values() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let counter = std::sync::Arc::new(());
        struct Counted(#[allow(dead_code)] std::sync::Arc<()>);
        impl SignalHost for Counted {
            unsafe fn take_host(_: usize, _: NonNull<u8>) -> Self {
                unreachable!("counted values are never host-overlaid")
            }
        }
        impl InSignal for Counted {
            fn tag(&self) -> usize {
                arinsal_term::message::sigtag::msg_tag(false)
            }
        }
        let mut queue = SignalQueue::new_unbound();
        queue.init();
        for _ in 0..10 {
            queue.push_back(Counted(counter.clone()));
        }
        let taken = queue.pop_front_signal().expect("node");
        assert_eq!(std::sync::Arc::strong_count(&counter), 11);
        drop(queue);
        assert_eq!(std::sync::Arc::strong_count(&counter), 2);
        drop(taken);
        assert_eq!(std::sync::Arc::strong_count(&counter), 1);
    }
}
