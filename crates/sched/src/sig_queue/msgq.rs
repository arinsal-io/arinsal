//! The message queue of a process: the inner queue of `ErtsSignalPrivQueues` with its
//! `first`, `last` and `save` pointers. The only `unsafe` of the message queue.
//!
//! Port of erts/emulator/beam/erl_message.h (`ErtsSignalPrivQueues`: `ErtsMessage *first`,
//! `ErtsMessage **last`, `ErtsMessage **save`, `mq_len`) and erl_proc_sig_queue.h
//! (`erts_msgq_peek_msg`, `erts_msgq_unlink_msg`, `erts_msgq_set_save_first`,
//! `erts_msgq_set_save_next`, `erts_msgq_set_save_end`) and erl_proc_sig_queue.c
//! (erts_proc_sig_fetch__: `*sig_qs.last = sig_inq.first`), OTP-29.1.1.
//!
//! `last` and `save` point at a `next` field: either `first` of the queue itself or `next` of
//! a node. Like erts, which sets them to `&p->sig_qs.first` in erl_create_process once the
//! process block is placed, the queue must be anchored with [`MessageQueueList::init_in_place`]
//! where it stays and must not move while anchored.

use std::marker::PhantomData;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, Ordering};

use super::raw::{self, PrivQInner};
use super::{
    Iter, IterMut, OwnedSignal, SigCont, SigContToken, SignalHost, SignalNode, SignalQueue,
};
use arinsal_term::ErtsSignalPrivQueues;

/// A `next` field: `&first` or `&node.next` (`ErtsMessage **`).
type NextPtr<T> = *mut Option<NonNull<SignalNode<T>>>;

/// A `next` field of a message queue (`ErtsMessage **`), as callers hold it: the save pointer,
/// `last`, or the `prev_next` of a marker. Only this module reads through it.
pub struct NextField<T: SignalHost>(pub(super) NextPtr<T>);

impl<T: SignalHost> Clone for NextField<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: SignalHost> Copy for NextField<T> {}

impl<T: SignalHost> PartialEq for NextField<T> {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.0, other.0)
    }
}

impl<T: SignalHost> Eq for NextField<T> {}

impl<T: SignalHost> std::fmt::Debug for NextField<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "NextField({:p})", self.0)
    }
}

/// `ERTS_RECV_MARKER_TYPE_RECV`.
pub const RECV_MARKER_TYPE_RECV: i8 = 0;
/// `ERTS_RECV_MARKER_TYPE_YIELD`.
pub const RECV_MARKER_TYPE_YIELD: i8 = 1;
/// `ERTS_RECV_MARKER_TYPE_PRIO_Q_END`.
pub const RECV_MARKER_TYPE_PRIO_Q_END: i8 = 2;
/// `ERTS_RECV_MARKER_TYPE_PRIO_Q_CONT`.
pub const RECV_MARKER_TYPE_PRIO_Q_CONT: i8 = 3;

/// `ERTS_RECV_MARKER_TAG`.
// Port of erts/emulator/beam/erl_proc_sig_queue.h (ERTS_RECV_MARKER_TAG), OTP-29.1.1.
pub const RECV_MARKER_TAG: usize = arinsal_term::message::sigtag::make_tag(
    arinsal_term::message::sigtag::OP_RECV_MARK,
    arinsal_term::message::sigtag::TYPE_UNDEFINED,
    0,
);

const NODE_HEADER_WORDS: usize =
    arinsal_term::message::NODE_HEADER_BYTES / std::mem::size_of::<usize>();

/// `ErtsRecvMarker`: a marker of the process's marker block. While queued, its header is the
/// signal node (a host-overlaid node tagged [`RECV_MARKER_TAG`]) linked in the middle queue
/// or the message queue; the block owns it, the queues never free it.
// Port of erts/emulator/beam/erl_message.h (ErtsRecvMarker), OTP-29.1.1.
#[repr(C)]
pub struct RecvMarker<T: SignalHost> {
    /// `sig`: the queue header, written when the marker is inserted.
    header: [usize; NODE_HEADER_WORDS],
    /// `prev_next`: the `next` field that points at this marker in the message queue.
    pub(super) prev_next: NextPtr<T>,
    pub mark_type: i8,
    pub pass: i8,
    pub set_save: i8,
    pub in_prioq: i8,
    pub in_sigq: i8,
    pub in_msgq: i8,
    pub prev_ix: i8,
    pub next_ix: i8,
}

// SAFETY: a marker is owned by its block; `prev_next` only names a field of the same process's
// queues.
unsafe impl<T: SignalHost + Send> Send for RecvMarker<T> {}

impl<T: SignalHost> Default for RecvMarker<T> {
    fn default() -> Self {
        Self {
            header: [0; NODE_HEADER_WORDS],
            prev_next: std::ptr::null_mut(),
            mark_type: RECV_MARKER_TYPE_RECV,
            pass: 0,
            set_save: 0,
            in_prioq: 0,
            in_sigq: 0,
            in_msgq: 0,
            prev_ix: 0,
            next_ix: 0,
        }
    }
}

impl<T: SignalHost> RecvMarker<T> {
    /// Initialise one of the two markers stored on an `ErtsYieldAdjMsgQ`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:7893-7914 (init_yield_marker), OTP-29.1.1.
    pub fn init_yield(&mut self) {
        self.prev_next = std::ptr::null_mut();
        self.mark_type = RECV_MARKER_TYPE_YIELD;
        self.pass = 100;
        self.set_save = 0;
        self.in_sigq = 0;
        self.in_msgq = 0;
        self.in_prioq = 0;
        self.prev_ix = -100;
        self.next_ix = -100;
    }

    /// The signal node of the marker, to link into a queue (`markp->sig.common.tag =
    /// ERTS_RECV_MARKER_TAG`). `take_host` is never called for a marker: the queues hand
    /// marker nodes back to the block.
    pub fn signal(&mut self) -> OwnedSignal<T> {
        OwnedSignal::host_node(NonNull::from(&mut self.header).cast(), RECV_MARKER_TAG)
    }

    /// `prev_next`.
    pub fn prev_next(&self) -> NextField<T> {
        NextField(self.prev_next)
    }

    /// The `next` field of the marker's node (`&markp->sig.common.next`).
    pub fn next_field(&mut self) -> NextField<T> {
        NextField(
            NonNull::from(&mut self.header)
                .cast::<SignalNode<T>>()
                .as_ptr() as NextPtr<T>,
        )
    }

    /// The marker whose header is `node`, when `node` is a marker node.
    pub(super) fn of(node: NonNull<SignalNode<T>>) -> Option<NonNull<RecvMarker<T>>> {
        Self::is_marker_node(node).then(|| node.cast())
    }

    /// `ERTS_SIG_IS_RECV_MARKER` of a node a queue holds.
    pub fn is_marker_node(node: NonNull<SignalNode<T>>) -> bool {
        OwnedSignal::tag_of(node) == arinsal_term::message::sigtag::with_host(RECV_MARKER_TAG, true)
    }

    /// The address of the marker of a marker node taken out of a queue; the block keeps
    /// owning the marker and finds it by the address.
    pub fn from_signal(signal: OwnedSignal<T>) -> usize {
        let node = signal.into_raw();
        Self::of(node).expect("a recv marker node").as_ptr() as usize
    }

    /// Whether `signal` is a marker node.
    pub fn is_marker(signal: &OwnedSignal<T>) -> bool {
        Self::is_marker_node(NonNull::cast(signal.raw_header()))
    }
}

/// The two queue markers retained by `ErtsCLAData` while a copy-literal operation yields.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:224-230 (ErtsYieldAdjMsgQ), OTP-29.1.1.
pub struct YieldAdjMsgQ<T: SignalHost> {
    /// The next position to scan in the message queue.
    pub next: RecvMarker<T>,
    /// The end of the message range preceding the copy-literal signal.
    pub last: RecvMarker<T>,
}

impl<T: SignalHost> YieldAdjMsgQ<T> {
    pub(super) fn new() -> Self {
        let mut next = RecvMarker::default();
        let mut last = RecvMarker::default();
        next.init_yield();
        last.init_yield();
        Self { next, last }
    }
}

impl<T: SignalHost> std::fmt::Debug for YieldAdjMsgQ<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("YieldAdjMsgQ")
            .field("next_in_msgq", &self.next.in_msgq)
            .field("last_in_msgq", &self.last.in_msgq)
            .finish()
    }
}

impl<T: SignalHost> PartialEq for YieldAdjMsgQ<T> {
    fn eq(&self, other: &Self) -> bool {
        self.next.in_msgq == other.next.in_msgq && self.last.in_msgq == other.last.in_msgq
    }
}

impl<T: SignalHost> Eq for YieldAdjMsgQ<T> {}

/// The message queue (`sig_qs.first`/`last`/`save`/`mq_len`).
///
/// The words live in `ErtsSignalPrivQueues` of the process prefix (`p->sig_qs`, inline in the
/// process struct as in erts), which [`MessageQueueList::bind`] names once the block is placed.
/// A handle, not a second copy of the list.
pub struct MessageQueueList<T: SignalHost> {
    bound: *mut ErtsSignalPrivQueues,
    _values: PhantomData<T>,
}

// SAFETY: the list owns its nodes like a `Vec` owns its values; `last` and `save` only name
// fields of the list or of its nodes. `bound` is either null or the process prefix.
unsafe impl<T: SignalHost + Send> Send for MessageQueueList<T> {}

impl<T: SignalHost> Default for MessageQueueList<T> {
    /// A queue not yet placed: erts' process block before erl_create_process sets
    /// `last = save = &first`. It holds no words until [`MessageQueueList::bind`].
    fn default() -> Self {
        Self {
            bound: std::ptr::null_mut(),
            _values: PhantomData,
        }
    }
}

impl<T: SignalHost> Drop for MessageQueueList<T> {
    fn drop(&mut self) {
        self.clear();
    }
}

impl<T: SignalHost> MessageQueueList<T> {
    /// Unlink the inner queue before freeing the blocks that own its marker nodes.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_cleanup_queues),
    // OTP-29.1.1.
    pub fn clear(&mut self) {
        if self.bound.is_null() {
            return;
        }
        let q = self.q_mut();
        let mut node = q.first.take();
        q.last = &raw mut q.first;
        q.save = q.last;
        q.len = 0;
        while let Some(current) = node {
            // SAFETY: the list owned the node, which came from `OwnedSignal::into_raw`; a marker
            // node is the block's and is only unlinked.
            unsafe {
                node = (*current.as_ptr()).next.take();
                if RecvMarker::of(current).is_none() {
                    drop(OwnedSignal::from_raw(current));
                }
            }
        }
    }

    fn q(&self) -> &PrivQInner<T> {
        raw::privq_inner(self.qs())
    }

    fn q_mut(&mut self) -> &mut PrivQInner<T> {
        raw::privq_inner_mut(self.qs_mut())
    }

    fn qs(&self) -> *const ErtsSignalPrivQueues {
        debug_assert!(
            !self.bound.is_null(),
            "message queue used before it is bound"
        );
        self.bound
    }

    fn qs_mut(&mut self) -> *mut ErtsSignalPrivQueues {
        debug_assert!(
            !self.bound.is_null(),
            "message queue used before it is bound"
        );
        self.bound
    }

    /// Bind this handle to live `c_p->sig_qs` in the process prefix.
    pub fn bind(&mut self, qs: &mut ErtsSignalPrivQueues) {
        debug_assert!(self.bound.is_null(), "bind_erts_prefix binds a queue once");
        self.bound = qs;
    }

    /// Borrow the middle queue of these same private queues.
    // Port of erts/emulator/beam/erl_message.h (ERTS_FOREACH_SIG_PRIVQS), OTP-29.1.1.
    pub fn middle_queue<'a>(&'a mut self, token: &'a mut SigContToken) -> SigCont<'a, T> {
        SigCont::from_bound(
            NonNull::new(self.qs_mut()).expect("bound private queues"),
            token,
        )
    }

    /// `sig_qs.flags`.
    pub fn flags(&self) -> u32 {
        *raw::privq_flags(self.qs())
    }

    /// `sig_qs.flags`, mutably.
    pub fn flags_mut(&mut self) -> &mut u32 {
        raw::privq_flags_mut(self.qs_mut())
    }

    /// Anchor the queue where it stays: `last = save = &first`.
    // Port of erts/emulator/beam/erl_process.c:12723-12727 (erl_create_process), OTP-29.1.1.
    pub fn init_in_place(&mut self) {
        debug_assert!(self.q().first.is_none(), "a queue is anchored while empty");
        let first = std::ptr::addr_of_mut!(self.q_mut().first);
        let q = self.q_mut();
        q.last = first;
        q.save = first;
    }

    #[inline(always)]
    fn debug_check_anchor(&self) {
        let q = self.q();
        debug_assert!(
            !q.last.is_null() && (q.first.is_some() || std::ptr::eq(q.last, &q.first)),
            "message queue used unanchored or after a move"
        );
    }

    pub fn len(&self) -> usize {
        self.q().len
    }

    pub fn is_empty(&self) -> bool {
        self.q().first.is_none()
    }

    /// `erts_msgq_peek_msg`: the message at the save pointer.
    #[inline(always)]
    pub fn peek(&self) -> Option<&T> {
        self.debug_check_anchor();
        OwnedSignal::value_of(raw::load_next(self.q().save)?)
    }

    /// The node at the save pointer, for reading its term without a borrow of the value type.
    #[inline(always)]
    pub fn peek_node(&self) -> Option<NonNull<SignalNode<T>>> {
        self.debug_check_anchor();
        raw::load_next(self.q().save)
    }

    /// [`MessageQueueList::peek`], mutably.
    pub fn peek_mut(&mut self) -> Option<&mut T> {
        self.debug_check_anchor();
        OwnedSignal::value_mut_of(raw::load_next(self.q().save)?)
    }

    /// Whether the save pointer is at the first message (`save == &first`).
    pub fn save_is_first(&self) -> bool {
        let q = self.q();
        std::ptr::eq(q.save, &q.first)
    }

    /// `erts_msgq_set_save_first`.
    #[inline(always)]
    pub fn set_save_first(&mut self) {
        let first = std::ptr::addr_of_mut!(self.q_mut().first);
        self.q_mut().save = first;
    }

    /// `erts_msgq_set_save_next`: step past the message at the save pointer.
    #[inline(always)]
    pub fn set_save_next(&mut self) {
        self.debug_check_anchor();
        let node = raw::load_next(self.q().save).expect("set_save_next at a message");
        // SAFETY: `save` names a `next` field of this list; a message is at it.
        unsafe {
            self.q_mut().save = &raw mut (*node.as_ptr()).next;
        }
    }

    /// `erts_msgq_set_save_end`: the save pointer at the end of the queue.
    #[inline(always)]
    pub fn set_save_end(&mut self) {
        self.debug_check_anchor();
        let last = self.q().last;
        self.q_mut().save = last;
    }

    /// The last signal: the node whose `next` field `last` names (`next` is the first field of
    /// a node).
    pub fn back(&self) -> Option<&T> {
        self.debug_check_anchor();
        self.q().first?;
        // SAFETY: a nonempty queue's `last` is the `next` field of its last node, which is at
        // offset 0 of the `#[repr(C)]` node.
        OwnedSignal::value_of(NonNull::new(self.q().last.cast::<SignalNode<T>>())?)
    }

    /// Walk the queue once, letting `f` put a node of its own in place of each node; `last`
    /// and `save` follow a node that is replaced.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (move_msgs_to_heap: each message of the
    // queue is relinked in place as the walk passes it), OTP-29.1.1.
    pub fn relink_each(&mut self, mut f: impl FnMut(usize, OwnedSignal<T>) -> OwnedSignal<T>) {
        self.debug_check_anchor();
        let mut field: NextPtr<T> = std::ptr::addr_of_mut!(self.q_mut().first);
        let mut index = 0;
        // SAFETY: `field` is always `first` or the `next` of a node of this list; each node is
        // unlinked before `f` owns it and the node `f` gives back is linked in its place.
        unsafe {
            while let Some(node) = *field {
                if let Some(marker) = RecvMarker::of(node) {
                    (*marker.as_ptr()).prev_next = field;
                    field = &raw mut (*node.as_ptr()).next;
                    continue;
                }
                let old_next: NextPtr<T> = &raw mut (*node.as_ptr()).next;
                let next = (*old_next).take();
                let new = f(index, OwnedSignal::from_raw(node)).into_raw();
                let new_next: NextPtr<T> = &raw mut (*new.as_ptr()).next;
                *new_next = next;
                *field = Some(new);
                let q = self.q_mut();
                if std::ptr::eq(q.save, old_next) {
                    q.save = new_next;
                }
                if std::ptr::eq(q.last, old_next) {
                    q.last = new_next;
                }
                field = new_next;
                index += 1;
            }
        }
    }

    pub fn front_mut(&mut self) -> Option<&mut T> {
        OwnedSignal::value_mut_of(self.q().first?)
    }

    pub fn iter(&self) -> Iter<'_, T> {
        Iter {
            node: self.q().first,
            _queue: PhantomData,
        }
    }

    pub fn iter_mut(&mut self) -> IterMut<'_, T> {
        IterMut {
            node: self.q().first,
            _queue: PhantomData,
        }
    }

    /// Each message with the words of its inline data; marker nodes, which have neither, are
    /// passed.
    pub fn iter_with_fragments(&self) -> impl Iterator<Item = (&T, Option<&[u64]>)> {
        let mut node = self.q().first;
        std::iter::from_fn(move || {
            loop {
                let current = node?;
                // SAFETY: the node belongs to this list, which the borrow of `self` keeps
                // unchanged; a marker node's header is not read as a value or a fragment.
                unsafe {
                    node = (*current.as_ptr()).next;
                    if RecvMarker::of(current).is_some() {
                        continue;
                    }
                    return Some((
                        OwnedSignal::value_of(current).expect("an allocated message"),
                        OwnedSignal::fragment_words_of(current),
                    ));
                }
            }
        })
    }

    /// Link an allocated node at the end (`*last = msg; last = &msg->next`).
    #[inline]
    pub fn push_back(&mut self, signal: OwnedSignal<T>) {
        self.debug_check_anchor();
        let node = signal.into_raw();
        // SAFETY: `last` names the `next` field of the last node or `first`; `node` is unlinked
        // and its `next` is empty.
        unsafe {
            let q = self.q_mut();
            match RecvMarker::of(node) {
                Some(marker) => (*marker.as_ptr()).prev_next = q.last,
                None => q.len += 1,
            }
            *q.last = Some(node);
            q.last = &raw mut (*node.as_ptr()).next;
        }
    }

    /// Splice `other` onto the end, leaving it empty (erts_proc_sig_fetch__:
    /// `*sig_qs.last = sig_inq.first; sig_qs.last = sig_inq.last`).
    #[inline]
    pub fn append(&mut self, other: &mut SignalQueue<T>) {
        self.debug_check_anchor();
        debug_assert!(
            !other.has_non_messages(),
            "the message queue holds messages"
        );
        let Some(first) = other.first_node() else {
            return;
        };
        // `sig_qs.mq_len += sig_inq.mlenoffs`.
        let len = other.mlenoffs;
        debug_assert!(len > 0);
        let q = self.q_mut();
        super::raw::store_next(q.last, Some(first));
        q.last = other.last;
        q.len += len as usize;
        other.reset();
    }

    /// Splice a nonempty in-queue onto the inner or middle queue. Returns whether the
    /// inner queue grew and the state flags to publish after accounting for the new length.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1366-1433 (erts_proc_sig_fetch__),
    // OTP-29.1.1.
    #[inline(always)]
    pub fn splice_fetched(
        &mut self,
        incoming: &mut SignalQueue<T>,
        cont: &mut SigCont<'_, T>,
        trace_flags: &AtomicU32,
    ) -> (bool, u32) {
        use crate::erl_trace::{F_SENSITIVE, F_TRACE_RECEIVE};

        debug_assert!(!incoming.is_empty());
        if !incoming.has_non_messages()
            && cont.is_empty()
            && trace_flags.load(Ordering::Acquire) & (F_SENSITIVE | F_TRACE_RECEIVE)
                != F_TRACE_RECEIVE
        {
            self.append(incoming);
            (true, 0)
        } else if cont.append(incoming) {
            (false, crate::psflg::SIG_Q)
        } else {
            (false, 0)
        }
    }

    /// Unlink the node `field` points at; `last` follows. The save pointer is the caller's.
    ///
    /// # Safety
    ///
    /// `field` is a `next` field of this list that points at a node.
    unsafe fn unlink_at(&mut self, field: NextPtr<T>) -> OwnedSignal<T> {
        // SAFETY: guaranteed by the caller.
        unsafe {
            let node = (*field).expect("a node at the field");
            let old_next: NextPtr<T> = &raw mut (*node.as_ptr()).next;
            let next = (*old_next).take();
            *field = next;
            let q = self.q_mut();
            if std::ptr::eq(q.last, old_next) {
                q.last = field;
            }
            if std::ptr::eq(q.save, old_next) {
                q.save = field;
            }
            if let Some(marker) = next.and_then(RecvMarker::of) {
                (*marker.as_ptr()).prev_next = field;
            }
            if RecvMarker::of(node).is_none() {
                q.len -= 1;
            }
            OwnedSignal::from_raw(node)
        }
    }

    /// The node `field` names; `None` at the end.
    pub fn at(&self, field: NextField<T>) -> Option<Option<&T>> {
        // SAFETY: a `NextField` of this list names `first` or the `next` of one of its nodes.
        let node = unsafe { *field.0 }?;
        Some(OwnedSignal::value_of(node))
    }

    /// [`Self::at`], mutably.
    pub fn at_mut(&mut self, field: NextField<T>) -> Option<Option<&mut T>> {
        // SAFETY: as in `at`; `&mut self` keeps the node exclusive while the reference lives.
        let node = unsafe { *field.0 }?;
        Some(OwnedSignal::value_mut_of(node))
    }

    /// `remove_innerq_m_sig`: unlink the message `field` names; `save` and `last` follow.
    pub fn unlink_field(&mut self, field: NextField<T>) -> Option<OwnedSignal<T>> {
        // SAFETY: a `NextField` of this list names `first` or the `next` of one of its nodes.
        unsafe { (*field.0).is_some().then(|| self.unlink_at(field.0)) }
    }

    /// The marker `field` names, when the linked node is a receive marker.
    pub fn marker_at(&self, field: NextField<T>) -> Option<&RecvMarker<T>> {
        raw::marker_at(field.0)
    }

    /// The `next` field after the node `field` names.
    pub fn next_of(&self, field: NextField<T>) -> Option<NextField<T>> {
        // SAFETY: as in `at`.
        unsafe {
            let node = (*field.0)?;
            Some(NextField(&raw mut (*node.as_ptr()).next))
        }
    }

    /// The tag of the node reached by the private-queue cursor.
    pub fn tag_at(&self, field: NextField<T>) -> Option<usize> {
        self.node_at(field).map(OwnedSignal::tag_of)
    }

    /// The node named by a field of this queue, while its owner keeps it linked.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_prep_msgq_for_inspection).
    pub fn node_at(&self, field: NextField<T>) -> Option<NonNull<SignalNode<T>>> {
        raw::load_next(field.0)
    }

    /// Borrow the ordinary node reached by the private-queue cursor in place.
    pub fn with_signal_at<R>(
        &mut self,
        field: NextField<T>,
        f: impl FnOnce(&mut T, Option<arinsal_term::message::FragmentMut<'_>>) -> R,
    ) -> R {
        let node = raw::load_next(field.0).expect("the private-queue cursor names a signal");
        raw::with_signal_mut(node, f)
    }

    /// Link the next yield marker into the logical inner queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (insert_adj_msgq_yield_markers),
    // OTP-29.1.1.
    pub fn insert_yield_marker_at(&mut self, field: NextField<T>, marker: &mut RecvMarker<T>) {
        let node = marker.signal().into_raw();
        let following = raw::load_next(field.0);
        let next = raw::next_field(node);
        marker.prev_next = field.0;
        marker.in_msgq = 1;
        marker.in_sigq = 1;
        raw::store_next(next, following);
        raw::store_next(field.0, Some(node));
        raw::set_marker_prev_next(following, next);
    }

    /// `sig_qs.save`.
    pub fn save_field(&self) -> NextField<T> {
        NextField(self.q().save)
    }

    /// Set `sig_qs.save` to a `next` field of this list.
    pub fn set_save_field(&mut self, field: NextField<T>) {
        self.q_mut().save = field.0;
    }

    /// `sig_qs.last`.
    pub fn last_field(&self) -> NextField<T> {
        NextField(self.q().last)
    }

    /// `&sig_qs.first`.
    pub fn first_field(&mut self) -> NextField<T> {
        NextField(std::ptr::addr_of_mut!(self.q_mut().first))
    }

    /// `insert_prio_q_marker`: link `marker` at `field`; `last`, `save` and the `prev_next`
    /// of a marker that followed move past it.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:8970 (insert_prio_q_marker), OTP-29.1.1.
    pub fn insert_marker_at(&mut self, field: NextField<T>, marker: &mut RecvMarker<T>) {
        let node = marker.signal().into_raw();
        let mark_next = raw::next_field(node);
        self.move_middleq_fields(field.0, mark_next);
        // SAFETY: `field` is a `next` field of this list; `node` is the marker's unlinked node.
        unsafe {
            let q = self.q_mut();
            if std::ptr::eq(q.last, field.0) {
                q.last = mark_next;
            }
            if std::ptr::eq(q.save, field.0) {
                q.save = mark_next;
            }
            if let Some(next) = (*field.0).and_then(RecvMarker::of) {
                (*next.as_ptr()).prev_next = mark_next;
            }
            marker.prev_next = field.0;
            *mark_next = *field.0;
            *field.0 = Some(node);
        }
        marker.in_sigq = 1;
        marker.in_msgq = 1;
    }

    /// Link a message right before `marker` (`*pq_end->prev_next = sig; pq_end->prev_next =
    /// &sig->next; sig->next = pq_end`); a save pointer at that field then names it.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:9475-9480
    // (insert_prepared_prio_msg_attached), OTP-29.1.1.
    pub fn insert_before_marker(&mut self, marker: &mut RecvMarker<T>, signal: OwnedSignal<T>) {
        let node = signal.into_raw();
        let field = marker.prev_next;
        // SAFETY: a queued marker is named by its `prev_next`, a `next` field of this list;
        // `node` is unlinked.
        unsafe {
            debug_assert!(RecvMarker::of((*field).expect("a queued marker")).is_some());
            (*node.as_ptr()).next = *field;
            *field = Some(node);
            marker.prev_next = &raw mut (*node.as_ptr()).next;
        }
        self.q_mut().len += 1;
    }

    /// `remove_innerq_sig` of a marker: unlink it from the message queue at its `prev_next`;
    /// `save`, `last` and the `prev_next` of a following marker move to that field.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (remove_innerq_sig), OTP-29.1.1.
    pub fn remove_marker(&mut self, marker: &mut RecvMarker<T>) {
        let field = marker.prev_next;
        let next = marker.next_field();
        self.move_middleq_fields(next.0, field);
        // SAFETY: a marker in the message queue is named by its `prev_next`.
        let signal = unsafe {
            debug_assert!(RecvMarker::of((*field).expect("a queued marker")).is_some());
            self.unlink_at(field)
        };
        RecvMarker::from_signal(signal);
        marker.prev_next = std::ptr::null_mut();
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c (insert_prio_q_marker,
    // remove_prio_q_marker), OTP-29.1.1: save may be in the handled part of cont.
    fn move_middleq_fields(&mut self, from: NextPtr<T>, to: NextPtr<T>) {
        let qs = NonNull::new(self.qs_mut()).expect("bound private queues");
        let cont = raw::privq_cont_mut::<T>(qs);
        if cont.nmsigs_next == from {
            cont.nmsigs_next = to;
        }
        if cont.nmsigs_last == from {
            cont.nmsigs_last = to;
        }
        if cont.cont_last == from {
            cont.cont_last = to;
        }
    }

    /// Unlink a yield marker from the inner queue and reset its membership.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (remove_yield_marker), OTP-29.1.1.
    pub fn remove_yield_marker(&mut self, marker: &mut RecvMarker<T>) {
        self.remove_marker(marker);
        marker.in_msgq = 0;
        marker.in_sigq = 0;
        marker.in_prioq = 0;
    }

    /// `erts_msgq_unlink_msg`: unlink the message at the save pointer, which stays at the
    /// `next` field that now names the following message.
    #[inline]
    pub fn unlink_at_save(&mut self) -> Option<OwnedSignal<T>> {
        self.debug_check_anchor();
        let save = self.q().save;
        // SAFETY: `save` is a `next` field of this list; `load_next` confirmed a node.
        raw::load_next(save).map(|_| unsafe { self.unlink_at(save) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mailbox::InSignal;

    use crate::sig_queue::test_value::Val;

    type V = Val<u32>;

    fn node(value: u32) -> OwnedSignal<V> {
        OwnedSignal::new(InSignal::tag(&Val(value)), Val(value))
    }

    fn values(list: &MessageQueueList<V>) -> Vec<u32> {
        list.iter().map(|v| v.0).collect()
    }

    #[test]
    fn save_pointer_follows_push_unlink_and_splice() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut qs = Box::<ErtsSignalPrivQueues>::default();
        let mut list = MessageQueueList::<V>::default();
        list.bind(&mut qs);
        list.init_in_place();
        assert!(list.peek().is_none());
        list.push_back(node(1));
        assert_eq!(list.peek(), Some(&Val(1)));
        list.push_back(node(2));
        list.set_save_next();
        assert_eq!(list.peek(), Some(&Val(2)));
        list.set_save_next();
        assert!(list.peek().is_none());
        // A message linked at the end arrives at a save pointer at the end.
        list.push_back(node(3));
        assert_eq!(list.peek(), Some(&Val(3)));
        let mut other = SignalQueue::new_unbound();
        other.init();
        other.push_back(Val(4));
        other.push_back(Val(5));
        list.append(&mut other);
        assert!(other.is_empty());
        assert_eq!(values(&list), [1, 2, 3, 4, 5]);
        assert_eq!(
            list.unlink_at_save().map(OwnedSignal::into_value),
            Some(Val(3))
        );
        assert_eq!(list.peek(), Some(&Val(4)));
        list.set_save_end();
        assert!(list.peek().is_none());
        list.set_save_first();
        for _ in 0..3 {
            list.set_save_next();
        }
        assert_eq!(
            list.unlink_at_save().map(OwnedSignal::into_value),
            Some(Val(5))
        );
        // `last` moved back to the node before the removed one.
        list.push_back(node(6));
        assert_eq!(values(&list), [1, 2, 4, 6]);
        list.set_save_first();
        assert!(list.save_is_first());
        while list.unlink_at_save().is_some() {}
        assert!(list.is_empty());
        list.push_back(node(7));
        assert_eq!((list.len(), list.peek()), (1, Some(&Val(7))));
    }

    #[test]
    fn markers_are_linked_passed_and_removed_without_counting() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut markers: Box<[RecvMarker<V>; 2]> = Box::default();
        let mut qs = Box::<ErtsSignalPrivQueues>::default();
        let mut list = MessageQueueList::<V>::default();
        list.bind(&mut qs);
        list.init_in_place();
        list.push_back(node(1));
        let [first_marker, second_marker] = &mut *markers;
        list.push_back(first_marker.signal());
        list.push_back(second_marker.signal());
        list.push_back(node(2));
        assert_eq!((list.len(), values(&list)), (1 + 1, vec![1, 2]));
        assert_eq!(
            list.iter_with_fragments()
                .map(|(value, words)| (value.0, words.is_none()))
                .collect::<Vec<_>>(),
            [(1, true), (2, true)]
        );
        // The save pointer after message 1 names the first marker.
        list.set_save_next();
        let save = list.save_field();
        assert_eq!(first_marker.prev_next(), save);
        assert_eq!(
            list.marker_at(save).map(std::ptr::from_ref),
            Some(std::ptr::from_ref(&*first_marker))
        );
        // Pass both markers by their `next` fields.
        let after_first = first_marker.next_field();
        assert_eq!(second_marker.prev_next(), after_first);
        let after_second = second_marker.next_field();
        list.set_save_field(after_second);
        assert_eq!(list.peek(), Some(&Val(2)));
        // Unlinking message 1 moves the first marker's `prev_next` to `first`.
        list.set_save_first();
        assert_eq!(
            list.unlink_at_save().map(OwnedSignal::into_value),
            Some(Val(1))
        );
        let first = list.first_field();
        assert_eq!(first_marker.prev_next(), first);
        // Removing a marker whose `next` field is `save` moves `save` back.
        list.set_save_field(after_first);
        list.remove_marker(first_marker);
        assert_eq!(list.save_field(), first);
        assert_eq!(second_marker.prev_next(), first);
        list.set_save_field(after_second);
        assert_eq!(
            list.unlink_at_save().map(OwnedSignal::into_value),
            Some(Val(2))
        );
        assert_eq!(list.last_field(), after_second);
        list.remove_marker(second_marker);
        assert_eq!((list.last_field(), list.len()), (first, 0));
        assert!(list.is_empty());
        // A queue dropped with a marker in it leaves the marker to its block.
        list.push_back(second_marker.signal());
        list.push_back(node(3));
        drop(list);
    }

    #[test]
    fn prio_end_insert_puts_the_message_at_save() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        // Port of erts/emulator/beam/erl_proc_sig_queue.c:9429-9482
        // (insert_prepared_prio_msg_attached): END at first, CONT at save, save at
        // END.prev_next, then the prio message before END.
        let mut markers: Box<[RecvMarker<V>; 2]> = Box::default();
        let mut qs = Box::<ErtsSignalPrivQueues>::default();
        let mut list = MessageQueueList::<V>::default();
        list.bind(&mut qs);
        list.init_in_place();
        list.push_back(node(1));
        let [end, cont] = &mut *markers;
        end.mark_type = RECV_MARKER_TYPE_PRIO_Q_END;
        cont.mark_type = RECV_MARKER_TYPE_PRIO_Q_CONT;
        let first = list.first_field();
        list.insert_marker_at(first, end);
        let save = list.save_field();
        list.insert_marker_at(save, cont);
        list.set_save_field(end.prev_next());
        list.insert_before_marker(end, node(99));
        assert_eq!(list.peek(), Some(&Val(99)));
        assert_eq!(values(&list), [99, 1]);
        assert_eq!(
            list.unlink_at_save().map(OwnedSignal::into_value),
            Some(Val(99))
        );
        assert!(list.marker_at(list.save_field()).is_some());
        assert_eq!(list.peek(), None);
        assert_eq!(values(&list), [1]);
    }
}
