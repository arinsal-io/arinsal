//! Intrusive signal queues: singly linked lists of signal nodes with a tail pointer, so that a
//! queue is appended to another in O(1) without copying a signal.
//!
//! Port of the list handling of erts/emulator/beam/erl_proc_sig_queue.c/.h and erl_message.h
//! (`ErtsSignalCommon.next`, `ErtsSignalInQueue`/`ErtsSignalPrivQueues` `first`/`last`,
//! `enqueue_signals`, the splice of `erts_proc_sig_fetch__`), OTP-29.1.1.
//!
//! The queue links of nodes are only touched in this module; node allocation is in
//! `arinsal_term::message`. Deviation from erts, for a
//! queue that may move in memory: `last` points to the last node rather than to the last `next`
//! field (`ErtsMessage **last`); an empty queue has no `last`.

use crate::mailbox::non_message_signal;
use std::marker::PhantomData;
use std::ptr::NonNull;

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
        unsafe fn take_host(_: usize, _: arinsal_term::Term, _: NonNull<u8>) -> Self {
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

mod msgq;
mod raw;
pub use msgq::{
    MessageQueueList, NextField, RECV_MARKER_TYPE_PRIO_Q_CONT, RECV_MARKER_TYPE_PRIO_Q_END,
    RECV_MARKER_TYPE_RECV, RECV_MARKER_TYPE_YIELD, RecvMarker, YieldAdjMsgQ,
};
pub(crate) use raw::HeldNode;

/// A queue of signal nodes (`first`/`last` of `ErtsSignalInQueue` and of the private queues),
/// with the count of its signals and of its non-message signals (erts tracks the latter with
/// `nmsigs`).
#[repr(C)]
pub struct SignalQueue<T: SignalHost> {
    first: Option<NonNull<SignalNode<T>>>,
    /// `sig_qs.cont` of the process prefix once bound; null while this queue is standalone.
    bound_first: *mut Option<NonNull<SignalNode<T>>>,
    last: Option<NonNull<SignalNode<T>>>,
    len: usize,
    non_messages: usize,
    _values: PhantomData<T>,
}

// SAFETY: the queue owns its nodes like a `Vec` owns its values.
unsafe impl<T: SignalHost + Send> Send for SignalQueue<T> {}

impl<T: SignalHost> SignalQueue<T> {
    /// Byte offset of `first` (`sig_qs.cont` for the middle queue). The layout does not depend
    /// on `T`.
    pub const FIRST_OFFSET: usize = std::mem::offset_of!(SignalQueue<T>, first);
}

impl<T: SignalHost> Default for SignalQueue<T> {
    fn default() -> Self {
        Self {
            first: None,
            bound_first: std::ptr::null_mut(),
            last: None,
            len: 0,
            non_messages: 0,
            _values: PhantomData,
        }
    }
}

impl<T: SignalHost> Drop for SignalQueue<T> {
    fn drop(&mut self) {
        while let Some(node) = self.pop_front_node() {
            // A receive marker belongs to its block (erts_proc_sig_cleanup_queues).
            if RecvMarker::is_marker_node(node) {
                continue;
            }
            // SAFETY: the queue owned the node, which came from `OwnedSignal::into_raw`.
            drop(unsafe { OwnedSignal::from_raw(node) });
        }
    }
}

impl<T: SignalHost + std::fmt::Debug> std::fmt::Debug for SignalQueue<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl<T: SignalHost> SignalQueue<T> {
    /// Bind `first` to `c_p->sig_qs.cont` in the process prefix.
    pub fn bind(&mut self, qs: &mut arinsal_term::ErtsSignalPrivQueues) {
        debug_assert!(
            self.is_empty(),
            "bind_erts_prefix only on an empty middle queue"
        );
        self.bound_first = std::ptr::addr_of_mut!(qs.cont).cast::<Option<NonNull<SignalNode<T>>>>();
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        raw::signal_queue_first(self).is_none()
    }

    /// Non-message signals in the queue.
    pub fn non_messages(&self) -> usize {
        self.non_messages
    }

    /// The first signal. `None` when the queue is empty or its first node is host-overlaid (a monitor
    /// half queued as the signal itself, which has no value to lend before it is taken out).
    pub fn front(&self) -> Option<&T> {
        // The queue owns its nodes; the borrow of the queue covers the node.
        OwnedSignal::value_of(raw::signal_queue_first(self)?)
    }

    /// [`SignalQueue::front`], mutably.
    pub fn front_mut(&mut self) -> Option<&mut T> {
        // As in `front`, with the queue borrowed exclusively.
        OwnedSignal::value_mut_of(raw::signal_queue_first(self)?)
    }

    /// Unlink the first node.
    fn pop_front_node(&mut self) -> Option<NonNull<SignalNode<T>>> {
        let first = raw::signal_queue_first_mut(self).take()?;
        // SAFETY: `first` is a node this queue owns.
        let next = unsafe { (*first.as_ptr()).next.take() };
        *raw::signal_queue_first_mut(self) = next;
        if next.is_none() {
            self.last = None;
        }
        self.len -= 1;
        Some(first)
    }

    /// Append the whole of `other`, leaving it empty (the splice of erts_proc_sig_fetch__ and
    /// enqueue_signals: `*last = first; last = other_last`).
    pub fn append(&mut self, other: &mut Self) {
        let Some(other_first) = raw::signal_queue_first_mut(other).take() else {
            return;
        };
        match self.last {
            // SAFETY: `last` is a node this queue owns, and has no successor.
            Some(last) => unsafe { (*last.as_ptr()).next = Some(other_first) },
            None => *raw::signal_queue_first_mut(self) = Some(other_first),
        }
        self.last = other.last.take();
        self.len += std::mem::take(&mut other.len);
        self.non_messages += std::mem::take(&mut other.non_messages);
    }

    pub fn iter(&self) -> Iter<'_, T> {
        Iter {
            node: raw::signal_queue_first(self),
            _queue: PhantomData,
        }
    }

    pub fn iter_mut(&mut self) -> IterMut<'_, T> {
        IterMut {
            node: raw::signal_queue_first(self),
            _queue: PhantomData,
        }
    }
}

impl<T: InSignal> SignalQueue<T> {
    /// Link an allocated node at the end.
    pub fn push_back_node(&mut self, signal: OwnedSignal<T>) {
        let non_message = non_message_signal(&signal);
        let node = signal.into_raw();
        match self.last {
            // SAFETY: `last` is a node this queue owns, and has no successor.
            Some(last) => unsafe { (*last.as_ptr()).next = Some(node) },
            None => *raw::signal_queue_first_mut(self) = Some(node),
        }
        self.last = Some(node);
        self.len += 1;
        self.non_messages += usize::from(non_message);
    }

    /// Restore a delayed non-message signal at the front of the middle queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:367-382 (`save_delayed_nm_signal`), OTP-29.1.1.
    pub fn push_front_node(&mut self, signal: OwnedSignal<T>) {
        raw::push_front(self, signal);
    }

    /// Allocate a node for `value` and link it at the end.
    pub fn push_back(&mut self, value: T) {
        self.push_back_node(OwnedSignal::new(
            value.tag(),
            arinsal_term::Term::NIL,
            value,
        ));
    }

    /// Take the first node out.
    pub fn pop_front_signal(&mut self) -> Option<OwnedSignal<T>> {
        let node = self.pop_front_node()?;
        // SAFETY: the queue owned the node, which came from `OwnedSignal::into_raw`.
        let signal = unsafe { OwnedSignal::from_raw(node) };
        self.non_messages -= usize::from(non_message_signal(&signal));
        Some(signal)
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

    use super::test_value::Val;

    #[test]
    fn push_pop_and_append_keep_order_and_counts() {
        let mut first = SignalQueue::default();
        let mut second = SignalQueue::default();
        for value in [1_i64, -2, 3] {
            first.push_back(Val(value));
        }
        for value in [4_i64, -5] {
            second.push_back(Val(value));
        }
        assert_eq!((first.len(), first.non_messages()), (3, 1));
        first.append(&mut second);
        assert!(second.is_empty());
        assert_eq!((first.len(), first.non_messages()), (5, 2));
        assert_eq!(
            first.iter().map(|v| v.0).collect::<Vec<_>>(),
            [1, -2, 3, 4, -5]
        );
        for value in first.iter_mut() {
            value.0 *= 10;
        }
        assert_eq!(first.pop_front(), Some(Val(10)));
        assert_eq!(first.pop_front(), Some(Val(-20)));
        assert_eq!(first.non_messages(), 1);
        second.push_back(Val(6));
        first.append(&mut second);
        assert_eq!(
            first.iter().map(|v| v.0).collect::<Vec<_>>(),
            [30, 40, -50, 6]
        );
        while first.pop_front().is_some() {}
        assert!(first.is_empty());
        first.push_back(Val(7));
        assert_eq!(first.front(), Some(&Val(7)));
    }

    #[test]
    fn dropping_a_queue_frees_its_values() {
        let counter = std::sync::Arc::new(());
        struct Counted(#[allow(dead_code)] std::sync::Arc<()>);
        impl SignalHost for Counted {
            unsafe fn take_host(_: usize, _: arinsal_term::Term, _: NonNull<u8>) -> Self {
                unreachable!("counted values are never host-overlaid")
            }
        }
        impl InSignal for Counted {
            fn tag(&self) -> usize {
                arinsal_term::message::sigtag::msg_tag(false)
            }
        }
        let mut queue = SignalQueue::default();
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
