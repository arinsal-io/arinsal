//! Port of erts/emulator/beam/erl_nif.c (enif_send, erts_flush_trace_messages), OTP-29.1.1.

use crate::sig_queue::SignalQueue;
use crate::{Event, Pid, Process, SignalMessage, Task};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_term::message::OwnedSignal;
use std::ptr::NonNull;

// Port of erts/emulator/beam/erl_process.h (ErlTraceMessageQueue), OTP-29.1.1.
struct ErlTraceMessageQueue<M: SignalMessage> {
    next: Option<NonNull<Self>>,
    receiver: Pid,
    messages: SignalQueue<Event<M>>,
}

/// `Process.trace_msg_q`, a linked list of FIFO message chains, one per receiver.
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

    pub(crate) fn for_receiver(&mut self, receiver: Pid) -> Option<&mut SignalQueue<Event<M>>> {
        let mut next = self.first;
        while let Some(mut pointer) = next {
            // SAFETY: every node is in this list, uniquely accessible while TRACE is held.
            let entry = unsafe { pointer.as_mut() };
            if entry.receiver == receiver {
                return Some(&mut entry.messages);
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
        let mut messages = SignalQueue::default();
        messages.push_back_node(message);
        // SAFETY: the allocator returned uninitialized storage for one aligned node.
        unsafe {
            entry.write(ErlTraceMessageQueue {
                next: self.first,
                receiver,
                messages,
            })
        };
        self.first = Some(entry);
    }

    fn remove_empty(&mut self) {
        let mut link = &mut self.first;
        while let Some(mut pointer) = *link {
            // SAFETY: TRACE is held and the only flusher owns MAIN, so the link is live.
            let entry = unsafe { pointer.as_mut() };
            if entry.messages.is_empty() {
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
    mut enqueue: impl FnMut(Pid, SignalQueue<Event<T::Message>>) -> bool,
) -> i32 {
    #[cfg(debug_assertions)]
    assert!(tracee.cell.is_owned());
    let mut queue = tracee.lock_trace();
    let mut entry = queue.first;
    let mut reds = 0;
    while let Some(mut pointer) = entry {
        // SAFETY: the list owns this entry. TRACE protects its fields and MAIN prevents
        // another flusher from unlinking it while this flusher releases TRACE.
        let data = unsafe { pointer.as_mut() };
        let messages = std::mem::take(&mut data.messages);
        let receiver = data.receiver;
        entry = data.next;
        drop(queue);
        let len = messages.len() as i32;
        if enqueue(receiver, messages) {
            reds += len;
        }
        reds += 1;
        queue = tracee.lock_trace();
    }
    queue.remove_empty();
    reds
}
