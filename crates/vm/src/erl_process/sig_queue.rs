//! Intrusive signal queues: singly linked lists of signal nodes with a tail pointer, so that a
//! queue is appended to another in O(1) without copying a signal.
//!
//! Port of the list handling of erts/emulator/beam/erl_proc_sig_queue.c/.h and erl_message.h
//! (`ErtsSignalCommon.next`, `ErtsSignalInQueue`/`ErtsSignalPrivQueues` `first`/`last`,
//! `enqueue_signals`, the splice of `erts_proc_sig_fetch__`), OTP-29.1.1.
//!
//! The in-queue is initialized at its final address, where its link fields can name its head
//! slot or a signal's `next` slot. Node allocation is in `arinsal_term::message`.

pub use arinsal_term::message::{OwnedSignal, SignalHost, SignalNode};

#[cfg(test)]
use crate::mailbox::InSignal;
#[cfg(test)]
use std::ptr::NonNull;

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
pub(crate) use msgq::erts_msg_attached_data_size;
pub use msgq::{
    MessageQueueList, NextField, RECV_MARKER_TYPE_PRIO_Q_CONT, RECV_MARKER_TYPE_PRIO_Q_END,
    RECV_MARKER_TYPE_RECV, RECV_MARKER_TYPE_YIELD, RecvMarker, YieldAdjMsgQ,
};
pub use raw::YieldAdjMsgQOwner;

pub use arinsal_term::erl_proc_sig_queue::{ErtsSignalInQueue, InqField, NodePtr};

/// `ErtsSignalCommon` words of a linked node.
pub(crate) use arinsal_term::message::ErtsMessageRef as Sig;

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;

    use super::test_value::{Val, node_val, val};

    /// The non-message chain from `nmsigs.next` through `specific.next`: each signal's value and
    /// `mlenoffs`, then the queue's trailing `mlenoffs`. Checks that `nmsigs.last` names the
    /// last signal of the chain.
    fn chain(queue: &ErtsSignalInQueue) -> (Vec<(i64, isize)>, isize) {
        let mut out = Vec::new();
        let mut field = queue.nmsigs_next;
        let mut last = None;
        while !field.is_null() {
            let node = Sig::load_next(field).expect("non-message signal");
            out.push((
                raw::value_of::<Val<i64>>(node).unwrap().0,
                Sig::mlenoffs(node),
            ));
            last = Some(field);
            field = Sig::specific(node);
        }
        assert_eq!(
            (!queue.nmsigs_last.is_null()).then_some(queue.nmsigs_last),
            last
        );
        assert_eq!(Sig::load_next(queue.last), None);
        if queue.is_empty() {
            assert_eq!(queue.last, queue.first_field());
        }
        (out, queue.mlenoffs)
    }

    #[test]
    fn push_pop_and_append_keep_order_and_offsets() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut first = ErtsSignalInQueue::new_unbound();
        first.init();
        let mut second = ErtsSignalInQueue::new_unbound();
        second.init();
        for value in [1_i64, -2, 3] {
            first.push_back_node(Val(value).into_node());
        }
        for value in [4_i64, -5, -6, 7] {
            second.push_back_node(Val(value).into_node());
        }
        assert_eq!(chain(&first), (vec![(-2, 1)], 1));
        assert_eq!(chain(&second), (vec![(-5, 1), (-6, 0)], 1));
        first.append(&mut second);
        assert!(second.is_empty());
        assert_eq!(chain(&first), (vec![(-2, 1), (-5, 2), (-6, 0)], 1));
        assert_eq!(
            first
                .nodes::<Val<i64>>()
                .map(|n| node_val(n).0)
                .collect::<Vec<_>>(),
            [1, -2, 3, 4, -5, -6, 7]
        );
        for node in first.nodes::<Val<i64>>() {
            match OwnedSignal::message_mut_of(node) {
                Some(message) => {
                    message.term =
                        arinsal_term::Term::make_small(message.term.as_small().unwrap() * 10);
                }
                None => OwnedSignal::value_mut_of(node).unwrap().0 *= 10,
            }
        }
        assert_eq!(first.pop_front_signal().map(val), Some(Val(10_i64)));
        assert_eq!(chain(&first), (vec![(-20, 0), (-50, 2), (-60, 0)], 1));
        assert_eq!(first.pop_front_signal().map(val), Some(Val(-20_i64)));
        assert_eq!(chain(&first), (vec![(-50, 2), (-60, 0)], 1));
        assert_eq!(first.pop_front_signal().map(val), Some(Val(30_i64)));
        assert_eq!(first.pop_front_signal().map(val), Some(Val(40_i64)));
        assert_eq!(first.pop_front_signal().map(val), Some(Val(-50_i64)));
        assert_eq!(chain(&first), (vec![(-60, 0)], 1));
        // A queue starting with a non-message signal appended to one without any.
        second.push_back_node(Val(-8_i64).into_node());
        second.push_back_node(Val(9_i64).into_node());
        let mut third = ErtsSignalInQueue::new_unbound();
        third.init();
        third.push_back_node(Val(11_i64).into_node());
        third.append(&mut second);
        assert_eq!(chain(&third), (vec![(-8, 1)], 1));
        first.append(&mut third);
        assert_eq!(chain(&first), (vec![(-60, 0), (-8, 2)], 1));
        assert_eq!(
            first
                .nodes::<Val<i64>>()
                .map(|n| node_val(n).0)
                .collect::<Vec<_>>(),
            [-60, 70, 11, -8, 9]
        );
        assert!(first.has_messages() && first.has_non_messages());
        while first.pop_front_signal::<Val<i64>>().map(val).is_some() {}
        assert!(first.is_empty());
        assert_eq!(chain(&first), (vec![], 0));
        first.push_back_node(Val(7_i64).into_node());
        assert_eq!(
            first
                .nodes::<Val<i64>>()
                .next()
                .and_then(OwnedSignal::message_of)
                .map(Val::of),
            Some(Val(7_i64))
        );
        assert!(first.has_messages() && !first.has_non_messages());
    }

    #[test]
    fn cleanup_frees_the_queued_values() {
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
        let mut queue = ErtsSignalInQueue::new_unbound();
        queue.init();
        for _ in 0..10 {
            queue.push_back_node(Counted(counter.clone()).into_node());
        }
        let taken = queue.pop_front_signal::<Counted>().expect("node");
        assert_eq!(std::sync::Arc::strong_count(&counter), 11);
        queue.erts_cleanup_messages::<Counted>();
        assert_eq!(std::sync::Arc::strong_count(&counter), 2);
        drop(taken);
        assert_eq!(std::sync::Arc::strong_count(&counter), 1);
    }
}
