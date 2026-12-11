//! The signal in-queue of a process (`p->sig_inq`) and of each sender buffer: an intrusive
//! singly linked list of signal nodes with a tail pointer, so a queue is appended to another in
//! O(1) without copying a signal.
//!
//! Port of erts/emulator/beam/erl_message.h (`ErtsSignalInQueue`, `ErtsMsgQNMSigs`) and the list
//! handling of erl_proc_sig_queue.c (`enqueue_signals`, the splice of `erts_proc_sig_fetch__`),
//! OTP-29.1.1.
//!
//! The queue is not generic: as in erts it links `ErtsMessage *` nodes and tells them apart by
//! tag. It owns no `Drop`: a process frees what is left in it when it is cleaned up
//! (`erts_proc_sig_cleanup_queues`), and a local chain is consumed by the queue it is appended to.

use std::cell::UnsafeCell;
use std::ptr::NonNull;

#[allow(unsafe_code)]
pub mod raw;

pub use raw::{
    BufferArraySlot, ErlTraceMessageQueue, PaddedBuffer, SignalBuffers, TraceMessageQueues,
    owned_signal,
};

use crate::Term;
use crate::message::{ErtsMessageRef as Sig, OwnedSignal, SignalHost, SignalNode, sigtag};

/// A link to a node of a queue (`ErtsMessage *`): the queues walk and relink nodes through
/// the `ERL_MESSAGE_REF_FIELDS__`/`ErtsSignalCommon` words and tell them apart by tag.
pub type NodePtr = NonNull<Sig>;

pub use crate::message::InqField;

/// The tag of a queued receive marker node (`ERTS_RECV_MARKER_TAG`, host-overlaid).
const RECV_MARKER_HOST_TAG: usize = sigtag::with_host(
    sigtag::make_tag(sigtag::OP_RECV_MARK, sigtag::TYPE_UNDEFINED, 0),
    true,
);

/// Whether a node is a non-message signal (`ERTS_SIG_IS_NON_MSG`), read from its tag word
/// without touching its value.
#[inline(always)]
pub fn non_message_signal<T: SignalHost>(signal: &OwnedSignal<T>) -> bool {
    sigtag::is_signal(signal.tag())
}

/// The node of an owned signal, given up to a queue.
#[inline(always)]
pub fn into_node<T: SignalHost>(signal: OwnedSignal<T>) -> NodePtr {
    signal.into_raw().cast()
}

/// The typed view of a node a queue holds, for the handler of its tag.
#[inline(always)]
pub fn typed<T: SignalHost>(node: NodePtr) -> NonNull<SignalNode<T>> {
    node.cast()
}

/// The value of a node a queue holds; `None` for a host-overlaid node.
#[inline(always)]
pub fn value_of<'a, T: SignalHost>(node: NodePtr) -> Option<&'a T> {
    OwnedSignal::value_of(node.cast())
}

/// [`value_of`], mutably.
#[inline(always)]
pub fn value_mut_of<'a, T: SignalHost>(node: NodePtr) -> Option<&'a mut T> {
    OwnedSignal::value_mut_of(node.cast())
}

/// The detached `first..last` range passed to `enqueue_signals`. The tail and
/// last non-message links point into the owned nodes, so the range can move.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:826 (enqueue_signals), OTP-29.1.1.
pub struct ErtsSignalRun<T: SignalHost> {
    first: Option<NodePtr>,
    last: InqField,
    last_next: InqField,
    num_msgs: usize,
    host: std::marker::PhantomData<OwnedSignal<T>>,
}

impl<T: SignalHost> ErtsSignalRun<T> {
    /// Begin a range with one message or control signal.
    // Port of erl_message.c:500 (erts_queue_message) and erl_proc_sig_queue.c:1192
    // (proc_queue_signal, first_last_done), OTP-29.1.1.
    #[inline(always)]
    pub fn new(mut signal: OwnedSignal<T>, num_msgs: usize) -> Self {
        debug_assert_eq!(num_msgs, usize::from(signal.is_message()));
        if num_msgs == 0 {
            signal.clear_next();
            Sig::set_specific(signal.raw_header().cast(), InqField::NULL);
        }
        let first = into_node(signal);
        Self {
            first: Some(first),
            last: Sig::next_field(first),
            last_next: InqField::NULL,
            num_msgs,
            host: std::marker::PhantomData,
        }
    }

    /// Number of message signals in the range (`len`).
    #[inline(always)]
    pub fn num_msgs(&self) -> usize {
        self.num_msgs
    }

    /// Whether the leading node is a non-message signal.
    #[inline(always)]
    pub fn has_non_messages(&self) -> bool {
        sigtag::is_signal(Sig::tag(self.first.expect("nonempty signal range")))
    }

    /// The first message of the range: `ERTS_SIG_IS_MSG(first) ? first : first->next`
    /// (queue_messages' debug check, erl_message.c, OTP-29.1.1).
    pub fn first_message(&self) -> Option<NonNull<SignalNode<T>>> {
        let first = self.first?;
        let node = if sigtag::is_signal(Sig::tag(first)) {
            Sig::load_next(Sig::next_field(first))?
        } else {
            first
        };
        Some(typed(node))
    }

    /// Whether `last == &first->next`.
    #[inline(always)]
    pub fn is_single(&self) -> bool {
        self.last == Sig::next_field(self.first.expect("nonempty signal range"))
    }

    /// Prepend a pending monitor or a trace-change signal to the range.
    // Port of erl_message.c:463 (prepend_pending_sig_maybe) and
    // erl_proc_sig_queue.c:1149 (proc_queue_signal), OTP-29.1.1.
    #[inline]
    pub fn prepend_non_message(&mut self, signal: OwnedSignal<T>) {
        debug_assert!(non_message_signal(&signal));
        let nonmsg = self.has_non_messages();
        let signal = into_node(signal);
        let next = Sig::next_field(signal);
        Sig::store_next(next, self.first.replace(signal));
        if nonmsg {
            let successor = Sig::load_next(next).expect("prepended signal has a successor");
            Sig::set_mlenoffs(successor, 0);
            Sig::set_specific(signal, next);
            if self.last_next.is_null() {
                self.last_next = next;
            }
        } else {
            Sig::set_specific(signal, InqField::NULL);
        }
        Sig::set_mlenoffs(signal, 0);
    }

    /// Unlink the first node of a range a receiver rejected.
    pub fn pop_front(&mut self) -> Option<OwnedSignal<T>> {
        let first = self.first?;
        self.first = Sig::take_next(first);
        Some(owned_signal(first))
    }
}

impl<T: SignalHost> Drop for ErtsSignalRun<T> {
    // Port of erts/emulator/beam/erl_message.c (erts_cleanup_messages), OTP-29.1.1.
    fn drop(&mut self) {
        let mut next = self.first.take();
        while let Some(node) = next {
            next = Sig::take_next(node);
            drop(owned_signal::<T>(node));
        }
    }
}

/// An in-queue (`ErtsSignalInQueue`, also the queue of a sender buffer): `first`, `last`, the
/// messages after the last non-message signal (`mlenoffs`) and the links to the first and the
/// last non-message signal (`nmsigs`). The non-message signals are chained through their
/// `specific.next`; each carries the messages between it and the one before (`mlenoffs`).
// Port of erts/emulator/beam/erl_message.h (ErtsSignalInQueue, ErtsMsgQNMSigs), OTP-29.1.1.
#[repr(C)]
pub struct ErtsSignalInQueue {
    /// `first`: the first node.
    pub first: UnsafeCell<Option<NodePtr>>,
    /// `last`: the `next` field of the last node, or `&first`.
    pub last: InqField,
    /// `mlenoffs`: messages after the last non-message signal.
    pub mlenoffs: isize,
    /// `nmsigs.next`: the field that points at the first non-message signal.
    pub nmsigs_next: InqField,
    /// `nmsigs.last`: the field that points at the last non-message signal.
    pub nmsigs_last: InqField,
}

impl ErtsSignalInQueue {
    pub const fn new_unbound() -> Self {
        Self {
            first: UnsafeCell::new(None),
            last: InqField::NULL,
            mlenoffs: 0,
            nmsigs_next: InqField::NULL,
            nmsigs_last: InqField::NULL,
        }
    }
}

impl ErtsSignalInQueue {
    /// Initialize the links in the process, sender slot, or stack-allocated queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (proc_sig_queue_install_buffers)
    // and erl_process.c (alloc_process), OTP-29.1.1.
    pub fn init(&mut self) {
        debug_assert!(self.last.is_null());
        self.last = self.first_field();
    }

    pub fn first_field(&self) -> InqField {
        InqField::cell(&self.first)
    }

    pub fn first_node(&self) -> Option<NodePtr> {
        Sig::load_next(self.first_field())
    }

    pub fn reset(&mut self) {
        let first = self.first_field();
        Sig::store_next(first, None);
        self.last = first;
        self.mlenoffs = 0;
        self.nmsigs_next = InqField::NULL;
        self.nmsigs_last = InqField::NULL;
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
            let nmsig = Sig::load_next(next).expect("nmsigs.next names a signal");
            if Sig::mlenoffs(nmsig) != 0 {
                return true;
            }
            next = Sig::specific(nmsig);
        }
        false
    }

    /// The first signal. `None` when the queue is empty or its first node is host-overlaid (a monitor
    /// half queued as the signal itself, which has no value to lend before it is taken out).
    pub fn front<T: SignalHost>(&self) -> Option<&T> {
        // The queue owns its nodes; the borrow of the queue covers the node.
        value_of(self.first_node()?)
    }

    /// [`SignalQueue::front`], mutably.
    pub fn front_mut<T: SignalHost>(&mut self) -> Option<&mut T> {
        // As in `front`, with the queue borrowed exclusively.
        value_mut_of(self.first_node()?)
    }

    /// Link one ordinary message directly to the in-queue.
    // Port of erts/emulator/beam/erl_message.h (LINK_MESSAGE), OTP-29.1.1.
    #[inline]
    pub fn link_message<T: SignalHost>(&mut self, message: &mut ErtsSignalRun<T>) {
        debug_assert!(message.is_single() && message.num_msgs == 1);
        let node = message.first.take().expect("one message");
        self.link_node_run(node, message.last, 1);
    }

    /// Attach a detached message-only run. `first` owns the head and `last` is the final node's
    /// null `next` field. Ownership of all nodes in the run passes to the queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:898 (enqueue_signals), OTP-29.1.1.
    pub fn link_message_run<T: SignalHost>(
        &mut self,
        first: OwnedSignal<T>,
        last: InqField,
        len: usize,
    ) {
        self.link_node_run(into_node(first), last, len);
    }

    /// [`Self::link_message_run`] of a run of linked message nodes.
    pub fn link_node_run(&mut self, first: NodePtr, last: InqField, len: usize) {
        Sig::store_next(self.last, Some(first));
        self.last = last;
        self.mlenoffs += len as isize;
    }

    /// Append a prepared sender run and return its in-queue state flags.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:826-975 (enqueue_signals), OTP-29.1.1.
    #[inline]
    pub fn enqueue_signals<T: SignalHost>(&mut self, run: &mut ErtsSignalRun<T>) -> crate::PsFlg {
        use crate::psflg;

        let nmsig = run.has_non_messages();
        let first = run.first.take().expect("nonempty signal range");
        let this = self.last;
        Sig::store_next(this, Some(first));
        self.last = run.last;

        let mut set = if run.num_msgs != 0 {
            psflg::MSG_SIG_IN_Q
        } else {
            crate::PsFlg::EMPTY
        };
        if nmsig {
            if !self.nmsigs_next.is_null() {
                let sig = Sig::load_next(self.nmsigs_last).expect("nmsigs.last names a signal");
                debug_assert!(Sig::specific(sig).is_null());
                Sig::set_specific(sig, this);
            } else {
                self.nmsigs_next = this;
                set |= psflg::NMSG_SIG_IN_Q;
            }
            Sig::set_mlenoffs(first, self.mlenoffs);
            self.mlenoffs = 0;
            self.nmsigs_last = if run.last_next.is_null() {
                this
            } else {
                run.last_next
            };
        }
        self.mlenoffs += run.num_msgs as isize;
        set
    }

    /// Unlink the first node, keeping `nmsigs` and the message offsets.
    fn pop_front_node(&mut self) -> Option<NodePtr> {
        let first = self.first_node()?;
        let head = self.first_field();
        let next_field = Sig::next_field(first);
        if arinsal_term::message::sigtag::is_signal(Sig::tag(first)) {
            debug_assert_eq!(self.nmsigs_next, head);
            debug_assert_eq!(Sig::mlenoffs(first), 0);
            self.nmsigs_next = Sig::specific(first);
            if self.nmsigs_next.is_null() {
                self.nmsigs_last = InqField::NULL;
            }
        } else if self.nmsigs_next.is_null() {
            self.mlenoffs -= 1;
        } else {
            let nmsig = Sig::load_next(self.nmsigs_next).expect("nmsigs.next names a signal");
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
        Sig::store_next(head, Sig::take_next(first));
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
            let nmsig = Sig::load_next(other.nmsigs_next).expect("nmsigs.next names a signal");
            let next = other.relink_head(other.nmsigs_next, first_queue_last);
            if self.nmsigs_next.is_null() {
                self.nmsigs_next = next;
            } else {
                let sig = Sig::load_next(self.nmsigs_last).expect("nmsigs.last names a signal");
                debug_assert!(Sig::specific(sig).is_null());
                Sig::set_specific(sig, next);
            }
            self.nmsigs_last = other.relink_head(other.nmsigs_last, first_queue_last);
            Sig::set_mlenoffs(nmsig, Sig::mlenoffs(nmsig) + self.mlenoffs);
            self.mlenoffs = other.mlenoffs;
        }
        Sig::store_next(first_queue_last, Some(first));
        self.last = other.last;
        other.reset();
    }

    /// Translate a link into this queue's head to the slot at the splice point.
    pub fn relink_head(&self, field: InqField, splice: InqField) -> InqField {
        if field == self.first_field() {
            splice
        } else {
            field
        }
    }

    /// The nodes first to last (`ErtsMessage *`), for a walk that switches on each node's
    /// tag (`ERTS_SIG_IS_MSG`); a node is not unlinked while the walk lends it.
    pub fn nodes<T: SignalHost>(
        &mut self,
    ) -> impl Iterator<Item = NonNull<SignalNode<T>>> + use<T> {
        let mut next = self.first_node();
        std::iter::from_fn(move || {
            let node = next?;
            next = Sig::load_next(Sig::next_field(node));
            Some(typed(node))
        })
    }
}

impl ErtsSignalInQueue {
    /// Detach a batch built in a local queue for the caller of `queue_messages`.
    pub fn take_run<T: SignalHost>(&mut self, num_msgs: usize) -> ErtsSignalRun<T> {
        debug_assert!(num_msgs > 0 && self.mlenoffs == num_msgs as isize);
        let run = ErtsSignalRun {
            first: self.first.get_mut().take(),
            last: self.last,
            last_next: InqField::NULL,
            num_msgs,
            host: std::marker::PhantomData,
        };
        debug_assert!(run.first.is_some());
        debug_assert!(self.nmsigs_last.is_null() || self.nmsigs_last == self.first_field());
        self.reset();
        run
    }

    /// Link an allocated node at the end.
    pub fn push_back_node<T: SignalHost>(&mut self, signal: OwnedSignal<T>) {
        let num_msgs = usize::from(signal.is_message());
        self.enqueue_signals(&mut ErtsSignalRun::new(signal, num_msgs));
    }

    /// Prepend a prepared message to the batch built by `convert_to_nodedown_messages`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (convert_to_nodedown_messages), OTP-29.1.1.
    pub fn prepend_message_node<T: SignalHost>(&mut self, message: OwnedSignal<T>) {
        debug_assert!(message.is_message() && !self.has_non_messages());
        let node = into_node(message);
        let next = Sig::next_field(node);
        let first = self.first_node();
        if first.is_none() {
            self.last = next;
        }
        Sig::store_next(next, first);
        Sig::store_next(self.first_field(), Some(node));
        self.mlenoffs += 1;
    }

    /// Take the first node out.
    pub fn pop_front_signal<T: SignalHost>(&mut self) -> Option<OwnedSignal<T>> {
        let node = self.pop_front_node()?;
        Some(owned_signal(node))
    }
}

impl ErtsSignalInQueue {
    /// Free every node left in the queue as a signal of type `T`, and leave it empty. A receive
    /// marker belongs to its block and is only unlinked.
    // Port of erts/emulator/beam/erl_message.c (erts_cleanup_messages), OTP-29.1.1.
    pub fn erts_cleanup_messages<T: SignalHost>(&mut self) {
        let mut node = self.first.get_mut().take();
        while let Some(current) = node {
            node = Sig::take_next(current);
            if Sig::tag(current) == RECV_MARKER_HOST_TAG {
                continue;
            }
            drop(owned_signal::<T>(current));
        }
        self.last = InqField::NULL;
        self.mlenoffs = 0;
        self.nmsigs_next = InqField::NULL;
        self.nmsigs_last = InqField::NULL;
    }
}

/// `ERTS_PROC_SIG_INQ_BUFFERED_NR_OF_BUFFERS`.
pub const SIGNAL_BUFFER_COUNT: usize = 64;
/// `ERTS_PROC_SIG_INQ_BUFFERED_MIN_FLUSH_ALL_OPS_BEFORE_CHANGE`: the flushes between two checks whether the
/// buffers are still worth keeping.
const BUFFER_FLUSH_ROUNDS: usize = 8192;
/// `ERTS_PROC_SIG_INQ_BUFFERED_MIN_NO_ENQUEUES_TO_KEEP`.
const BUFFER_ENQUEUES_TO_KEEP: usize = BUFFER_FLUSH_ROUNDS + BUFFER_FLUSH_ROUNDS / 2;

/// One parallel sender buffer (erts `ErtsSignalInQueueBuffer`).
// Port of erts/emulator/beam/erl_message.h (ErtsSignalInQueueBuffer), OTP-29.1.1.
#[repr(C)]
pub struct SignalBuffer {
    /// Cleared when the buffers are uninstalled; a sender then enqueues directly.
    pub alive: i32,
    pub enqueues: usize,
    pub queue: ErtsSignalInQueue,
}

/// A `next` field of a message queue (`ErtsMessage **`), as callers hold it: the save pointer,
/// `last`, or the `prev_next` of a marker.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct NextField(pub InqField);

impl std::fmt::Debug for NextField {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "NextField({:?})", self.0)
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
pub const RECV_MARKER_TAG: usize =
    sigtag::make_tag(sigtag::OP_RECV_MARK, sigtag::TYPE_UNDEFINED, 0);

// ErtsSignal's largest union member is ErtsMessageRef, wider than ErtsNonMsgSignal.
const SIGNAL_WORDS: usize = std::mem::size_of::<Sig>() / std::mem::size_of::<usize>();

/// `ErtsRecvMarker`: a marker of the process's marker block. While queued, its header is the
/// signal node (a host-overlaid node tagged [`RECV_MARKER_TAG`]) linked in the middle queue
/// or the message queue; the block owns it, the queues never free it.
// Port of erts/emulator/beam/erl_message.h (ErtsRecvMarker), OTP-29.1.1.
#[repr(C)]
pub struct RecvMarker {
    /// `sig`: an ErtsSignal, initialized as a non-message signal when the marker is inserted.
    header: [usize; SIGNAL_WORDS],
    /// `prev_next`: the `next` field that points at this marker in the message queue.
    pub prev_next: InqField,
    pub mark_type: i8,
    pub pass: i8,
    pub set_save: i8,
    pub in_prioq: i8,
    pub in_sigq: i8,
    pub in_msgq: i8,
    pub prev_ix: i8,
    pub next_ix: i8,
}

impl Default for RecvMarker {
    fn default() -> Self {
        Self {
            header: [0; SIGNAL_WORDS],
            prev_next: InqField::NULL,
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

impl RecvMarker {
    /// Initialise one of the two markers stored on an `ErtsYieldAdjMsgQ`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:7893-7914 (init_yield_marker), OTP-29.1.1.
    pub fn init_yield(&mut self) {
        self.prev_next = InqField::NULL;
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
    /// ERTS_RECV_MARKER_TAG`). The queues never free a marker node: they hand it back to the
    /// block.
    pub fn signal(&mut self) -> NodePtr {
        Sig::write_host_header(NonNull::from(&mut self.header).cast(), RECV_MARKER_TAG)
    }

    /// `prev_next`.
    pub fn prev_next(&self) -> NextField {
        NextField(self.prev_next)
    }

    /// The `next` field of the marker's node (`&markp->sig.common.next`).
    pub fn next_field(&mut self) -> NextField {
        NextField(Sig::next_field(NonNull::from(&mut self.header).cast()))
    }

    /// The marker whose header is `node`, when `node` is a marker node.
    pub fn of(node: NodePtr) -> Option<NonNull<RecvMarker>> {
        Self::is_marker_node(node).then(|| node.cast())
    }

    /// `ERTS_SIG_IS_RECV_MARKER` of a node a queue holds.
    pub fn is_marker_node(node: NodePtr) -> bool {
        Sig::tag(node) == sigtag::with_host(RECV_MARKER_TAG, true)
    }

    /// The address of the marker of a marker node taken out of a queue; the block keeps
    /// owning the marker and finds it by the address.
    pub fn from_signal<T: SignalHost>(signal: OwnedSignal<T>) -> usize {
        let node = into_node(signal);
        Self::of(node).expect("a recv marker node").as_ptr() as usize
    }

    /// Whether `signal` is a marker node.
    pub fn is_marker<T: SignalHost>(signal: &OwnedSignal<T>) -> bool {
        Self::is_marker_node(NonNull::cast(signal.raw_header()))
    }
}

// Port of erts/emulator/beam/erl_message.h:322 (ERTS_RECV_MARKER_BLOCK_SIZE)
// and erl_proc_sig_queue.h:276 (ERTS_RECV_MARKER_PASS_MAX), OTP-29.1.1.
/// `ERTS_RECV_MARKER_BLOCK_SIZE`.
pub const ERTS_RECV_MARKER_BLOCK_SIZE: usize = 8;
/// `ERTS_RECV_MARKER_PASS_MAX`.
pub const ERTS_RECV_MARKER_PASS_MAX: i8 = 4;
const MARKER_SLOTS: usize = ERTS_RECV_MARKER_BLOCK_SIZE;
type Marker = RecvMarker;

/// `ErtsRecvMarkerBlock`: the receive markers of a process, allocated when the first is.
// Port of erts/emulator/beam/erl_message.h:324-332 (ErtsRecvMarkerBlock), OTP-29.1.1.
#[repr(C)]
pub struct ErtsRecvMarkerBlock {
    /// `ref`: the reference of each marker, GC roots (erl_gc.c setup_rootset).
    pub refs: [Term; MARKER_SLOTS],
    /// `marker`.
    pub marker: [Marker; MARKER_SLOTS],
    /// `free_ix`.
    pub free_ix: i8,
    /// `used_ix`.
    pub used_ix: i8,
    /// `unused`.
    pub unused: i8,
    /// `pending_set_save_ix`.
    pub pending_set_save_ix: i8,
    /// `set_save_ix`.
    pub set_save_ix: i8,
}

// erl_alloc.c erts_alloc_init: fix_type_sizes[RECV_MARK_BLK] = sizeof(ErtsRecvMarkerBlock).
const _: () = assert!(size_of::<ErtsRecvMarkerBlock>() == arinsal_alloc::typed::RECV_MARK_BLK_SIZE);

impl ErtsRecvMarkerBlock {
    /// A block with marker 0 available and the rest on the free list.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:4102 (recv_marker_alloc_block),
    // OTP-29.1.1.
    pub fn new_block() -> Self {
        let mut blk = Self {
            refs: [Term::atom(crate::atoms::FREE); MARKER_SLOTS],
            marker: Default::default(),
            free_ix: 1,
            used_ix: 0,
            unused: 0,
            pending_set_save_ix: -1,
            set_save_ix: -1,
        };
        blk.marker[0].next_ix = 0;
        blk.marker[0].prev_ix = 0;
        for ix in 1..MARKER_SLOTS {
            blk.marker[ix].next_ix = if ix == MARKER_SLOTS - 1 {
                -1
            } else {
                i8::try_from(ix + 1).expect("index within the receive marker block")
            };
        }
        blk
    }

    /// The index of the marker at `addr`.
    pub fn ix_of(&self, addr: usize) -> usize {
        let base = self.marker.as_ptr() as usize;
        let ix = (addr - base) / std::mem::size_of::<Marker>();
        debug_assert!(ix < MARKER_SLOTS && std::ptr::from_ref(&self.marker[ix]) as usize == addr);
        ix
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.h (erts_msgq_eq_recv_mark_id__), OTP-29.1.1.
    pub fn find(&self, id: Term) -> Option<usize> {
        self.refs
            .iter()
            .position(|&term| crate::raw::eq_recv_mark_id(term, id))
    }

    /// `ERTS_PROC_SIG_RECV_MARK_CLEAR_PENDING_SET_SAVE__`.
    pub fn clear_pending_set_save(&mut self) {
        if self.pending_set_save_ix >= 0 {
            let ix = self.pending_set_save_ix as usize;
            debug_assert!(self.marker[ix].in_msgq == 0 && self.marker[ix].set_save != 0);
            self.marker[ix].set_save = 0;
            self.pending_set_save_ix = -1;
        }
    }

    /// Return marker `ix` to the free list; `true` when it was the last allocated marker and
    /// the block is to be freed.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:3999 (recv_marker_deallocate),
    // OTP-29.1.1.
    pub fn deallocate(&mut self, ix: usize) -> bool {
        debug_assert_eq!(self.marker[ix].mark_type, RECV_MARKER_TYPE_RECV);
        let nix = self.marker[ix].next_ix;
        if nix as usize == ix {
            return true;
        }
        let pix = self.marker[ix].prev_ix;
        if self.refs[ix] == Term::atom(crate::atoms::UNDEFINED) {
            self.unused -= 1;
        }
        self.marker[pix as usize].next_ix = nix;
        self.marker[nix as usize].prev_ix = pix;
        if self.used_ix as usize == ix {
            self.used_ix = nix;
        }
        self.marker[ix].next_ix = self.free_ix;
        self.free_ix = i8::try_from(ix).expect("index within the receive marker block");
        self.refs[ix] = Term::atom(crate::atoms::FREE);
        false
    }
}
