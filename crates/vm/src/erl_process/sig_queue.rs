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

    const SIGNAL: usize = arinsal_term::message::sigtag::make_tag(
        arinsal_term::message::sigtag::OP_FLUSH,
        arinsal_term::message::sigtag::TYPE_UNDEFINED,
        0,
    );

    /// A test value as a message term (`m[0]`), and back.
    pub(crate) trait TestTerm: Sized {
        fn to_term(&self) -> arinsal_term::Term;
        fn from_term(term: arinsal_term::Term) -> Self;
        /// A negative number stands in for a non-message signal, which keeps its value.
        fn is_signal(&self) -> bool {
            false
        }
    }

    impl TestTerm for i32 {
        fn to_term(&self) -> arinsal_term::Term {
            arinsal_term::Term::make_small(i64::from(*self))
        }
        fn from_term(term: arinsal_term::Term) -> Self {
            term.as_small().expect("small") as i32
        }
        fn is_signal(&self) -> bool {
            *self < 0
        }
    }

    impl TestTerm for i64 {
        fn to_term(&self) -> arinsal_term::Term {
            arinsal_term::Term::make_small(*self)
        }
        fn from_term(term: arinsal_term::Term) -> Self {
            term.as_small().expect("small")
        }
        fn is_signal(&self) -> bool {
            *self < 0
        }
    }

    impl TestTerm for u32 {
        fn to_term(&self) -> arinsal_term::Term {
            arinsal_term::Term::make_small(i64::from(*self))
        }
        fn from_term(term: arinsal_term::Term) -> Self {
            term.as_small().expect("small") as u32
        }
    }

    impl TestTerm for (usize, usize) {
        fn to_term(&self) -> arinsal_term::Term {
            arinsal_term::Term::make_small(((self.0 << 32) | self.1) as i64)
        }
        fn from_term(term: arinsal_term::Term) -> Self {
            let word = term.as_small().expect("small") as usize;
            (word >> 32, word & 0xffff_ffff)
        }
    }

    impl<T: TestTerm> Val<T> {
        /// The value a message node carries in `m[0]`.
        pub(crate) fn of(message: &arinsal_term::message::MessageWords) -> Self {
            Val(T::from_term(message.term))
        }
    }

    /// The value of a node a queue holds: `m[0]` of a message, the value of a signal.
    pub(crate) fn node_val<T: TestTerm + Copy>(node: NonNull<SignalNode<Val<T>>>) -> Val<T> {
        match OwnedSignal::message_of(node) {
            Some(message) => Val::of(message),
            None => *OwnedSignal::value_of(node).expect("a signal value"),
        }
    }

    /// The value of a node taken out of a queue: `m[0]` of a message, the value of a signal.
    pub(crate) fn val<T: TestTerm>(node: OwnedSignal<Val<T>>) -> Val<T> {
        if node.is_message() {
            Val::of(node.message_words())
        } else {
            node.into_value()
        }
    }

    impl<T: TestTerm> InSignal for Val<T> {
        fn tag(&self) -> usize {
            if self.0.is_signal() {
                SIGNAL
            } else {
                self.0.to_term().word() as usize
            }
        }

        fn into_node(self) -> OwnedSignal<Self> {
            if self.0.is_signal() {
                OwnedSignal::new(SIGNAL, self)
            } else {
                OwnedSignal::new_message(
                    arinsal_term::message::MessageWords::immediate(self.0.to_term()),
                    0,
                )
            }
        }
    }

    impl<T: TestTerm> Val<T> {
        /// The value as a node of a process in-queue: a message carrying it in `m[0]`, or, for
        /// a value that stands in for a non-message signal, an unlink signal carrying it as
        /// the unlink id.
        pub(crate) fn ev(self) -> OwnedSignal<crate::Event> {
            if self.0.is_signal() {
                crate::Event {
                    payload: crate::Signal::Unlink {
                        from: arinsal_term::Term::NIL,
                        id: self.0.to_term().as_small().expect("small") as u64,
                    },
                }
                .into_node()
            } else {
                OwnedSignal::new_message(
                    arinsal_term::message::MessageWords::immediate(self.0.to_term()),
                    0,
                )
            }
        }
    }

    /// The test value of a signal the in-queue holds (see [`Val::ev`]).
    fn event_signal_val<T: TestTerm>(event: &crate::Event) -> Val<T> {
        match event.payload {
            crate::Signal::Unlink { id, .. } => {
                Val(T::from_term(arinsal_term::Term::make_small(id as i64)))
            }
            _ => unreachable!("test in-queue signals are unlink signals"),
        }
    }

    /// The test value of an in-queue node: `m[0]` of a message, the value of a signal.
    pub(crate) fn node_ev<T: TestTerm>(node: NonNull<SignalNode<crate::Event>>) -> Val<T> {
        match OwnedSignal::message_of(node) {
            Some(message) => Val::of(message),
            None => event_signal_val(OwnedSignal::value_of(node).expect("a signal value")),
        }
    }

    /// The test value of a node taken out of an in-queue.
    pub(crate) fn ev_val<T: TestTerm>(node: OwnedSignal<crate::Event>) -> Val<T> {
        if node.is_message() {
            Val::of(node.message_words())
        } else {
            event_signal_val(&node.into_value())
        }
    }
}

mod cont;
pub(crate) mod group_leader;
mod msgq;
mod raw;
pub use cont::{SavedNMSignals, SigCont, SigContRef};
pub use msgq::{
    MessageQueueList, NextField, RECV_MARKER_TYPE_PRIO_Q_CONT, RECV_MARKER_TYPE_PRIO_Q_END,
    RECV_MARKER_TYPE_RECV, RECV_MARKER_TYPE_YIELD, RecvMarker, YieldAdjMsgQ,
};
pub use raw::YieldAdjMsgQOwner;

/// A link to a node of a queue (`ErtsMessage *`): the queues walk and relink nodes through
/// the `ERL_MESSAGE_REF_FIELDS__`/`ErtsSignalCommon` words and tell them apart by tag.
pub type NodePtr = NonNull<arinsal_term::message::ErtsMessageRef>;

/// An `ErtsMessage **`: the slot that links to a signal.
pub(crate) type InqField = *mut Option<NodePtr>;

/// `ErtsSignalCommon` words of a linked node.
pub(crate) use arinsal_term::message::ErtsMessageRef as Sig;

/// An in-queue (`ErtsSignalInQueue`, also the queue of a sender buffer): `first`, `last`, the
/// messages after the last non-message signal (`mlenoffs`) and the links to the first and the
/// last non-message signal (`nmsigs`). The non-message signals are chained through their
/// `specific.next`; each carries the messages between it and the one before (`mlenoffs`).
// Port of erts/emulator/beam/erl_message.h (ErtsSignalInQueue, ErtsMsgQNMSigs), OTP-29.1.1.
#[repr(C)]
pub struct SignalQueue<T: SignalHost> {
    first: UnsafeCell<Option<NodePtr>>,
    last: InqField,
    /// `mlenoffs`: messages after the last non-message signal.
    mlenoffs: isize,
    /// `nmsigs.next`: the field that points at the first non-message signal.
    nmsigs_next: InqField,
    /// `nmsigs.last`: the field that points at the last non-message signal.
    nmsigs_last: InqField,
    /// The queue owns the signals of its nodes.
    _signals: PhantomData<T>,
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
            _signals: PhantomData,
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
            drop(raw::owned_signal::<T>(current));
        }
    }
}

impl<T: SignalHost + std::fmt::Debug> std::fmt::Debug for SignalQueue<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignalQueue")
            .field("mlenoffs", &self.mlenoffs)
            .finish_non_exhaustive()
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

    fn first_field(&self) -> InqField {
        self.first.get()
    }

    fn first_node(&self) -> Option<NodePtr> {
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
            if Sig::mlenoffs(nmsig) != 0 {
                return true;
            }
            next = Sig::specific(nmsig);
        }
        false
    }

    /// The first signal. `None` when the queue is empty or its first node is host-overlaid (a monitor
    /// half queued as the signal itself, which has no value to lend before it is taken out).
    pub fn front(&self) -> Option<&T> {
        // The queue owns its nodes; the borrow of the queue covers the node.
        raw::value_of(self.first_node()?)
    }

    /// [`SignalQueue::front`], mutably.
    pub fn front_mut(&mut self) -> Option<&mut T> {
        // As in `front`, with the queue borrowed exclusively.
        raw::value_mut_of(self.first_node()?)
    }

    /// `*last = first; last = &last_node->next` in `enqueue_signals` and `LINK_MESSAGE`.
    #[inline]
    fn link_tail(&mut self, first: NodePtr, last: NodePtr) {
        raw::store_next(self.last, Some(first));
        self.last = raw::next_field(last);
    }

    /// Link one ordinary message directly to the in-queue.
    // Port of erts/emulator/beam/erl_message.h (LINK_MESSAGE), OTP-29.1.1.
    #[inline]
    pub(crate) fn link_message(&mut self, message: OwnedSignal<T>) {
        let node = raw::into_node(message);
        self.link_tail(node, node);
        self.mlenoffs += 1;
    }

    /// Attach a detached message-only run. `first` owns the head and `last` is the final node's
    /// null `next` field. Ownership of all nodes in the run passes to the queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:898 (enqueue_signals), OTP-29.1.1.
    pub(crate) fn link_message_run(&mut self, first: OwnedSignal<T>, last: InqField, len: usize) {
        raw::store_next(self.last, Some(raw::into_node(first)));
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
    ) -> InqField {
        let Some(last) = last else {
            if num_msgs == 0 {
                first.clear_next();
                Sig::set_specific(first.raw_header().cast(), std::ptr::null_mut());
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
            Sig::set_mlenoffs(last, 0);
            Sig::set_specific(last, std::ptr::null_mut());
            Sig::set_specific(first, next);
            next
        } else {
            Sig::set_specific(first, std::ptr::null_mut());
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
        last_next: InqField,
        num_msgs: usize,
    ) -> u32 {
        use crate::mailbox::psflg;

        let nmsig = non_message_signal(&first);
        let first = raw::into_node(first);
        let this = self.last;
        let last = last.map_or(first, raw::into_node);
        self.link_tail(first, last);

        let mut set = if num_msgs != 0 {
            psflg::MSG_SIG_IN_Q
        } else {
            0
        };
        if nmsig {
            if !self.nmsigs_next.is_null() {
                let sig = raw::load_next(self.nmsigs_last).expect("nmsigs.last names a signal");
                debug_assert!(Sig::specific(sig).is_null());
                Sig::set_specific(sig, this);
            } else {
                self.nmsigs_next = this;
                set |= psflg::NMSG_SIG_IN_Q;
            }
            Sig::set_mlenoffs(first, self.mlenoffs);
            self.mlenoffs = 0;
            self.nmsigs_last = if last_next.is_null() { this } else { last_next };
        }
        self.mlenoffs += num_msgs as isize;
        set
    }

    /// Unlink the first node, keeping `nmsigs` and the message offsets.
    fn pop_front_node(&mut self) -> Option<NodePtr> {
        let first = self.first_node()?;
        let head = self.first_field();
        let next_field = raw::next_field(first);
        if arinsal_term::message::sigtag::is_signal(Sig::tag(first)) {
            debug_assert_eq!(self.nmsigs_next, head);
            debug_assert_eq!(Sig::mlenoffs(first), 0);
            self.nmsigs_next = Sig::specific(first);
            if self.nmsigs_next.is_null() {
                self.nmsigs_last = null_mut();
            }
        } else if self.nmsigs_next.is_null() {
            self.mlenoffs -= 1;
        } else {
            let nmsig = raw::load_next(self.nmsigs_next).expect("nmsigs.next names a signal");
            Sig::set_mlenoffs(nmsig, Sig::mlenoffs(nmsig) - 1);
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
                debug_assert!(Sig::specific(sig).is_null());
                Sig::set_specific(sig, next);
            }
            self.nmsigs_last = other.relink_head(other.nmsigs_last, first_queue_last);
            Sig::set_mlenoffs(nmsig, Sig::mlenoffs(nmsig) + self.mlenoffs);
            self.mlenoffs = other.mlenoffs;
        }
        raw::store_next(first_queue_last, Some(first));
        self.last = other.last;
        other.reset();
    }

    /// Translate a link into this queue's head to the slot at the splice point.
    fn relink_head(&self, field: InqField, splice: InqField) -> InqField {
        if field == self.first_field() {
            splice
        } else {
            field
        }
    }

    /// The nodes first to last (`ErtsMessage *`), for a walk that switches on each node's
    /// tag (`ERTS_SIG_IS_MSG`); a node is not unlinked while the walk lends it.
    pub fn nodes(&mut self) -> impl Iterator<Item = NonNull<SignalNode<T>>> + use<T> {
        let mut next = self.first_node();
        std::iter::from_fn(move || {
            let node = next?;
            next = raw::load_next(raw::next_field(node));
            Some(raw::typed(node))
        })
    }
}

impl<T: InSignal> SignalQueue<T> {
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (sig_enqueue_trace), OTP-29.1.1.
    // The run contains only non-message signals and ends at the original link.
    pub(crate) fn prepend_non_message(&mut self, signal: OwnedSignal<T>) {
        debug_assert!(non_message_signal(&signal));
        let head = self.first_field();
        let first = self.first_node().expect("nonempty signal run");
        debug_assert_eq!(self.nmsigs_next, head);
        let signal = raw::into_node(signal);
        let next = raw::next_field(signal);
        Sig::set_mlenoffs(signal, 0);
        Sig::set_specific(signal, next);
        raw::store_next(next, Some(first));
        raw::store_next(head, Some(signal));
        if self.nmsigs_last == head {
            self.nmsigs_last = next;
        }
    }

    /// Link an allocated node at the end.
    pub fn push_back_node(&mut self, mut signal: OwnedSignal<T>) {
        let num_msgs = usize::from(!non_message_signal(&signal));
        Self::prepare_signal_run(&mut signal, None, num_msgs);
        self.enqueue_signals(signal, None, null_mut(), num_msgs);
    }

    /// Prepend a prepared message to the batch built by `convert_to_nodedown_messages`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (convert_to_nodedown_messages), OTP-29.1.1.
    pub(crate) fn prepend_message_node(&mut self, message: OwnedSignal<T>) {
        debug_assert!(message.is_message() && !self.has_non_messages());
        let node = raw::into_node(message);
        let next = raw::next_field(node);
        let first = self.first_node();
        if first.is_none() {
            self.last = next;
        }
        raw::store_next(next, first);
        raw::store_next(self.first_field(), Some(node));
        self.mlenoffs += 1;
    }

    /// Allocate a node for `value` and link it at the end.
    pub fn push_back(&mut self, value: T) {
        self.push_back_node(value.into_node());
    }

    /// Take the first node out.
    pub fn pop_front_signal(&mut self) -> Option<OwnedSignal<T>> {
        let node = self.pop_front_node()?;
        Some(raw::owned_signal(node))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;

    use super::test_value::{Val, node_val, val};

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
                raw::value_of::<Val<i64>>(node).unwrap().0,
                Sig::mlenoffs(node),
            ));
            last = Some(field);
            field = Sig::specific(node);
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
            first.nodes().map(|n| node_val(n).0).collect::<Vec<_>>(),
            [1, -2, 3, 4, -5, -6, 7]
        );
        for node in first.nodes() {
            match OwnedSignal::message_mut_of(node) {
                Some(message) => {
                    message.term =
                        arinsal_term::Term::make_small(message.term.as_small().unwrap() * 10);
                }
                None => OwnedSignal::value_mut_of(node).unwrap().0 *= 10,
            }
        }
        assert_eq!(first.pop_front_signal().map(val), Some(Val(10)));
        assert_eq!(chain(&first), (vec![(-20, 0), (-50, 2), (-60, 0)], 1));
        assert_eq!(first.pop_front_signal().map(val), Some(Val(-20)));
        assert_eq!(chain(&first), (vec![(-50, 2), (-60, 0)], 1));
        assert_eq!(first.pop_front_signal().map(val), Some(Val(30)));
        assert_eq!(first.pop_front_signal().map(val), Some(Val(40)));
        assert_eq!(first.pop_front_signal().map(val), Some(Val(-50)));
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
            first.nodes().map(|n| node_val(n).0).collect::<Vec<_>>(),
            [-60, 70, 11, -8, 9]
        );
        assert!(first.has_messages() && first.has_non_messages());
        while first.pop_front_signal().map(val).is_some() {}
        assert!(first.is_empty());
        assert_eq!(chain(&first), (vec![], 0));
        first.push_back(Val(7));
        assert_eq!(
            first
                .nodes()
                .next()
                .and_then(OwnedSignal::message_of)
                .map(Val::of),
            Some(Val(7))
        );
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
                arinsal_term::message::sigtag::make_tag(
                    arinsal_term::message::sigtag::OP_FLUSH,
                    arinsal_term::message::sigtag::TYPE_UNDEFINED,
                    0,
                )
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
