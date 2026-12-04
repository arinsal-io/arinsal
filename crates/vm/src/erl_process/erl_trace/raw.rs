//! Port of erts/emulator/beam/erl_nif.c (enif_send, erts_flush_trace_messages), OTP-29.1.1.

use super::{ErtsTracee, ErtsTracerRef, F_SENSITIVE};

// Port of erts/emulator/beam/erl_process.c:11752 (erts_schedule_flush_trace_messages), OTP-29.1.1.
pub(super) fn schedule_flush_dirty_trace_messages<T: super::Task>(pid: super::Pid) {
    let arg = std::ptr::without_provenance_mut(arinsal_term::Term::from(pid).word() as usize);
    // SAFETY: flush_dirty_trace_messages interprets the opaque argument as an immediate PID.
    unsafe {
        arinsal_sched::erts_schedule_misc_aux_work(1, super::flush_dirty_trace_messages::<T>, arg);
    }
}
use crate::erl_process::{ErtsTracerRefs, Event, Pid, Process, SignalMessage, Task};
use crate::sig_queue::{InqField, NodePtr, SignalQueue};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_term::message::{NODE_HEADER_BYTES, OwnedSignal, sigtag};
use std::cell::{Cell, UnsafeCell};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, Ordering};

// Port of erts/emulator/beam/erl_proc_sig_queue.c:161-167 (ErtsSigTraceInfo), OTP-29.1.1.
#[repr(C)]
struct ErtsSigTraceInfo<M: SignalMessage> {
    common: [usize; NODE_HEADER_BYTES / size_of::<usize>()],
    flags_on: u64,
    flags_off: u64,
    tracer: M::Tracer,
    session: M::TraceSessionOwner,
}

/// Ownership of one `ErtsSigTraceInfo`, transferred from the signal queue.
pub struct TraceInfo<M: SignalMessage>(NonNull<ErtsSigTraceInfo<M>>);

// SAFETY: the node has one owner and its tracer and counted session can move across threads.
unsafe impl<M: SignalMessage> Send for TraceInfo<M> {}

impl<M: SignalMessage> std::fmt::Debug for TraceInfo<M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ErtsSigTraceInfo").field(&self.0).finish()
    }
}

impl<M: SignalMessage> PartialEq for TraceInfo<M> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<M: SignalMessage> Eq for TraceInfo<M> {}

impl<M: SignalMessage> TraceInfo<M> {
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (sig_enqueue_trace), OTP-29.1.1.
    pub(super) fn into_signal(
        flags_on: u64,
        flags_off: u64,
        tracer: M::Tracer,
        session: M::TraceSessionOwner,
    ) -> OwnedSignal<Event<M>> {
        let bytes = size_of::<ErtsSigTraceInfo<M>>();
        let block = erts_alloc_fnf(ErtsAlcType::SIG_DATA, bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::SIG_DATA, bytes));
        // SAFETY: the fresh SIG_DATA block is aligned and sized for the signal.
        unsafe {
            block
                .cast::<ErtsSigTraceInfo<M>>()
                .as_ptr()
                .write(ErtsSigTraceInfo {
                    common: [0; NODE_HEADER_BYTES / size_of::<usize>()],
                    flags_on,
                    flags_off,
                    tracer,
                    session,
                });
        }
        OwnedSignal::host_node(
            block,
            sigtag::make_tag(
                sigtag::OP_TRACE_CHANGE_STATE,
                sigtag::TYPE_ADJUST_TRACE_INFO,
                0,
            ),
        )
    }

    /// Claim the node removed from the queue.
    ///
    /// # Safety
    /// The header must be a live trace-info node whose ownership is transferred once.
    pub unsafe fn take_host(header: NonNull<u8>) -> Self {
        Self(header.cast())
    }

    /// Read the flags, tracer and counted session before removing the incoming signal.
    ///
    /// # Safety
    /// The header must be a live trace-info node held by the receiver.
    pub unsafe fn with_header<R>(
        header: NonNull<u8>,
        f: impl FnOnce(u64, u64, &M::Tracer, &M::TraceSessionOwner) -> R,
    ) -> R {
        // SAFETY: the receiver owns the queue node throughout this read.
        let info = unsafe { header.cast::<ErtsSigTraceInfo<M>>().as_ref() };
        f(info.flags_on, info.flags_off, &info.tracer, &info.session)
    }
}

impl<M: SignalMessage> Drop for TraceInfo<M> {
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (destroy_trace_info), OTP-29.1.1.
    fn drop(&mut self) {
        // SAFETY: this is the only owner of the tracer, session and allocated signal.
        unsafe { self.0.as_ptr().drop_in_place() };
        erts_free(ErtsAlcType::SIG_DATA, self.0.cast());
    }
}

// SAFETY: the tracee owns its whole list and transfer moves that ownership.
unsafe impl<Tr: Send, S: Send> Send for ErtsTracee<Tr, S> {}
// SAFETY: shared access can only read nodes or mark their atomic flags.
unsafe impl<Tr: Sync, S: Sync> Sync for ErtsTracee<Tr, S> {}

impl<Tr, S> ErtsTracee<Tr, S> {
    /// Whether `first_ref` is NULL.
    pub fn is_empty(&self) -> bool {
        self.first_ref.is_none()
    }

    /// Walk the live tracer references with the tracee locked.
    pub fn iter(&self) -> impl Iterator<Item = &ErtsTracerRef<Tr, S>> {
        // SAFETY: the list owns all nodes until this borrow ends.
        let reference = |pointer: NonNull<ErtsTracerRef<Tr, S>>| unsafe { pointer.as_ref() };
        std::iter::successors(self.first_ref.map(reference), move |r| {
            r.next.map(reference)
        })
    }

    /// Find a tracer reference while holding all locks needed for a write.
    pub fn find_mut(
        &mut self,
        mut matches: impl FnMut(&ErtsTracerRef<Tr, S>) -> bool,
    ) -> Option<&mut ErtsTracerRef<Tr, S>> {
        let mut next = self.first_ref;
        while let Some(mut pointer) = next {
            // SAFETY: the caller holds exclusive access to this list and all its nodes.
            let reference = unsafe { pointer.as_mut() };
            if matches(reference) {
                return Some(reference);
            }
            next = reference.next;
        }
        None
    }

    /// Allocate a tracer reference and link it at the head.
    // Port of erts/emulator/beam/erl_trace.c:3673 (new_tracer_ref), OTP-29.1.1.
    pub fn insert(&mut self, session: S, flags: u64, tracer: Tr) {
        let reference = Box::new(ErtsTracerRef {
            next: self.first_ref,
            session,
            flags: AtomicU32::new(flags.try_into().expect("32-bit trace flags")),
            tracer,
        });
        self.first_ref = Some(NonNull::from(Box::leak(reference)));
    }

    /// Unlink and free refs that no longer belong to the tracee.
    // Port of erts/emulator/beam/erl_trace.c:3746 (delete_unalive_trace_refs), OTP-29.1.1.
    pub fn retain(&mut self, mut keep: impl FnMut(&ErtsTracerRef<Tr, S>) -> bool) {
        let mut link = &mut self.first_ref;
        while let Some(mut pointer) = *link {
            // SAFETY: exclusive list access keeps every linked node live and writable.
            let node = unsafe { pointer.as_mut() };
            if keep(node) {
                link = &mut node.next;
            } else {
                *link = node.next;
                // SAFETY: the node was allocated by insert and is now unlinked.
                drop(unsafe { Box::from_raw(pointer.as_ptr()) });
            }
        }
    }

    /// Free all tracer refs (`delete_all_trace_refs`).
    pub fn clear(&mut self) {
        self.retain(|_| false);
    }
}

impl<T: Task> Process<T> {
    // Port of erts/emulator/beam/erl_trace.c:3792 (erts_sum_all_trace_flags), OTP-29.1.1.
    pub(crate) fn publish_trace_flags(&self) {
        // SAFETY: the tracee's MAIN and minor locks keep all refs stable for this read.
        let flags = unsafe {
            self.tracee().read(|refs| {
                refs.iter()
                    .fold(0, |all, reference| all | reference.flags() as u32)
            })
        };
        let sensitive = self.erts_trace_flags() & F_SENSITIVE;
        self.trace_flags_word().store(
            if sensitive == 0 { flags } else { sensitive },
            Ordering::Release,
        );
    }

    /// Walk the refs under MAIN, saving `ref->next` before an enabled callback can remove `ref`.
    ///
    /// # Safety
    /// The caller holds MAIN. The callback may mark flags, and may change the tracee's refs
    /// through the locked tracee writers as a match-spec trace operation does; it never unlinks
    /// the current or the saved next ref. As in erts `trace_send`, a trace operation on another
    /// process can hand MAIN off in `get_proc` for lock order.
    // Port of erts/emulator/beam/erl_trace.c (is_tracer_ref_enabled, delete_tracer_ref),
    // OTP-29.1.1.
    pub unsafe fn erts_for_each_tracer_ref(
        &self,
        mut remove: impl FnMut(
            &super::ErtsTracerRef<
                <T::Message as SignalMessage>::Tracer,
                <T::Message as SignalMessage>::TraceSession,
            >,
        ) -> bool,
    ) {
        #[cfg(debug_assertions)]
        assert!(self.cell.is_owned());
        // SAFETY: MAIN excludes all structural writers while the callback runs.
        let mut next = unsafe {
            self.tracee()
                .read(|refs: &ErtsTracerRefs<T::Message>| refs.first_ref)
        };
        while let Some(pointer) = next {
            // SAFETY: MAIN keeps this node live until we unlink it below.
            let node = unsafe { pointer.as_ref() };
            next = node.next;
            if remove(node) {
                self.change_own_tracee(F_SENSITIVE, |refs| {
                    refs.retain(|candidate| NonNull::from(candidate) != pointer);
                });
            }
        }
    }
}

// Port of erts/emulator/beam/erl_process.h (ErlTraceMessageQueue), OTP-29.1.1.
pub(super) struct ErlTraceMessageQueue<M: SignalMessage> {
    next: Option<NonNull<Self>>,
    receiver: Pid,
    first: UnsafeCell<Option<NodePtr>>,
    last: Cell<InqField>,
    _messages: std::marker::PhantomData<Event<M>>,
    len: Cell<usize>,
}

impl<M: SignalMessage> ErlTraceMessageQueue<M> {
    // Port of erts/emulator/beam/erl_nif.c (enif_send), OTP-29.1.1.
    pub(super) fn push_back_node(&self, message: OwnedSignal<Event<M>>) {
        let node: NodePtr = message.into_raw().cast();
        // SAFETY: TRACE protects the run. `last` names its final link or the entry's `first`.
        unsafe {
            *self.last.get() = Some(node);
        }
        self.last
            .set(arinsal_term::message::ErtsMessageRef::next_field(node));
        self.len.set(self.len.get() + 1);
    }

    // Port of erts/emulator/beam/erl_nif.c (erts_flush_trace_messages), OTP-29.1.1.
    fn detach(&self, messages: &mut SignalQueue<Event<M>>) -> usize {
        // SAFETY: TRACE protects the run, or this is the sole owner dropping the entry.
        let first = unsafe { self.first.get().replace(None) };
        let last = self.last.replace(self.first.get());
        let len = self.len.replace(0);
        if let Some(first) = first {
            // SAFETY: the entry owned the entire run until it was detached above.
            messages.link_message_run(unsafe { OwnedSignal::from_raw(first.cast()) }, last, len);
        }
        len
    }
}

impl<M: SignalMessage> Drop for ErlTraceMessageQueue<M> {
    fn drop(&mut self) {
        let mut messages = SignalQueue::new_unbound();
        messages.init();
        self.detach(&mut messages);
    }
}

/// `Process.trace_msg_q`, a linked list of FIFO message chains, one per receiver.
#[repr(transparent)]
pub(crate) struct TraceMessageQueues<M: SignalMessage> {
    first: Option<NonNull<ErlTraceMessageQueue<M>>>,
}

// SAFETY: `TraceMessageQueues` owns the links and messages. TRACE protects access to them.
unsafe impl<M: SignalMessage> Send for TraceMessageQueues<M> {}

impl<M: SignalMessage> Default for TraceMessageQueues<M> {
    fn default() -> Self {
        Self { first: None }
    }
}

impl<M: SignalMessage> TraceMessageQueues<M> {
    pub(crate) fn is_empty(&self) -> bool {
        self.first.is_none()
    }

    pub(super) fn for_receiver(&self, receiver: Pid) -> Option<&ErlTraceMessageQueue<M>> {
        let mut next = self.first;
        while let Some(pointer) = next {
            // SAFETY: every node is in this list while TRACE is held.
            let entry = unsafe { pointer.as_ref() };
            if entry.receiver == receiver {
                return Some(entry);
            }
            next = entry.next;
        }
        None
    }

    pub(crate) fn insert(&mut self, receiver: Pid, message: OwnedSignal<Event<M>>) {
        let size = std::mem::size_of::<ErlTraceMessageQueue<M>>();
        let ty = ErtsAlcType::TRACE_MSG_QUEUE;
        let entry = erts_alloc_fnf(ty, size)
            .unwrap_or_else(|_| erts_alloc_enomem(ty, size))
            .cast();
        let node: NodePtr = message.into_raw().cast();
        // SAFETY: the allocator returned uninitialized storage for one aligned node.
        unsafe {
            entry.write(ErlTraceMessageQueue {
                next: self.first,
                receiver,
                first: UnsafeCell::new(Some(node)),
                last: Cell::new(arinsal_term::message::ErtsMessageRef::next_field(node)),
                _messages: std::marker::PhantomData,
                len: Cell::new(1),
            })
        };
        self.first = Some(entry);
    }

    fn remove_empty(&mut self) {
        let mut link = &mut self.first;
        while let Some(mut pointer) = *link {
            // SAFETY: TRACE is held and the only flusher owns MAIN, so the link is live.
            let entry = unsafe { pointer.as_mut() };
            if entry.len.get() == 0 {
                *link = entry.next;
                free(pointer);
            } else {
                link = &mut entry.next;
            }
        }
    }
}

fn free<M: SignalMessage>(entry: NonNull<ErlTraceMessageQueue<M>>) {
    // SAFETY: the caller unlinked this initialized node and no borrower retains it.
    unsafe { entry.drop_in_place() };
    erts_free(ErtsAlcType::TRACE_MSG_QUEUE, entry.cast());
}

impl<M: SignalMessage> Drop for TraceMessageQueues<M> {
    fn drop(&mut self) {
        while let Some(entry) = self.first.take() {
            // SAFETY: the dying process owns the queue and no sender or flusher can reach it.
            self.first = unsafe { entry.as_ref().next };
            free(entry);
        }
    }
}

/// `erts_flush_trace_messages`: detach one receiver's messages under TRACE, unlock TRACE
/// during enqueue, then remove the empty entries. MAIN serializes the flushers.
pub(crate) fn flush<T: Task>(
    tracee: &Process<T>,
    mut enqueue: impl FnMut(Pid, &mut SignalQueue<Event<T::Message>>, usize) -> bool,
) -> i32 {
    #[cfg(debug_assertions)]
    assert!(tracee.cell.is_owned());
    let mut queue = tracee.lock_trace();
    let mut entry = queue.first;
    let mut reds = 0;
    while let Some(pointer) = entry {
        // SAFETY: the list owns this entry. TRACE protects its fields and MAIN prevents
        // another flusher from unlinking it while this flusher releases TRACE.
        let data = unsafe { pointer.as_ref() };
        let mut messages = SignalQueue::new_unbound();
        messages.init();
        let len = data.detach(&mut messages);
        let receiver = data.receiver;
        entry = data.next;
        drop(queue);
        if enqueue(receiver, &mut messages, len) {
            reds += len as i32;
        }
        drop(messages);
        reds += 1;
        queue = tracee.lock_trace();
    }
    queue.remove_empty();
    reds
}
