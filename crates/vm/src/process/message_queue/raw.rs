//! Layout of a message node as generated code reads it: the one `unsafe` of the message queue
//! module.

use super::*;

/// One sized message in the TMP allocation made under the target's main lock.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_prep_msgq_for_inspection),
// OTP-29.1.1.
#[repr(C)]
struct ErtsMessageInfo {
    message: MessageNodePtr,
    size: usize,
}

/// The request handler keeps the inner queue stable through the sizing and build passes.
pub(crate) struct MessageInfoArray {
    entries: crate::raw::tmp::TmpBuf<ErtsMessageInfo>,
    len: usize,
    capacity: usize,
}

impl MessageInfoArray {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            entries: crate::raw::tmp::TmpBuf::with_capacity(capacity),
            len: 0,
            capacity,
        }
    }

    pub(super) fn push(&mut self, message: MessageNodePtr, size: usize) {
        assert!(
            self.len < self.capacity,
            "message queue length bounds inspection"
        );
        // SAFETY: this next slot is in bounds and has not been initialized.
        unsafe {
            self.entries
                .as_mut_ptr()
                .add(self.len)
                .write(ErtsMessageInfo { message, size });
        }
        self.len += 1;
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn iter(&mut self) -> impl DoubleEndedIterator<Item = (Term, usize)> + '_ {
        // SAFETY: push initialized this prefix, and the handler owns MAIN and leaves the
        // inspected nodes linked until after the build pass.
        let entries = unsafe { std::slice::from_raw_parts(self.entries.as_mut_ptr(), self.len) };
        entries.iter().map(|entry| {
            let event = MessageNode::value_of(entry.message).expect("inspected message node");
            (queued(event).term, entry.size)
        })
    }
}

/// `offsetof(ErtsMessage, m[0])`: byte offset of the term of a message in its queue node, which
/// generated code loads after peeking the node at `sig_qs.save`. The variant's place in
/// `Payload` is a property of the type, measured on a value built at compile time.
// Port of erts/emulator/beam/erl_message.h (`ErtsMessage`: `m[0]` is ERL_MESSAGE_TERM),
// OTP-29.1.1.
pub(crate) const MESSAGE_TERM_OFFSET: usize = {
    let event = Event {
        payload: Payload::Message(Message::immediate(Term::NIL), Term::NIL),
    };
    let term = match &event.payload {
        Payload::Message(message, _) => std::ptr::addr_of!(message.term),
        _ => unreachable!(),
    };
    // SAFETY: both pointers are into `event`, which is alive here.
    let offset = unsafe { term.byte_offset_from(&raw const event) };
    std::mem::forget(event);
    MessageNode::VALUE_OFFSET + offset as usize
};

// Port of erts/emulator/beam/erl_message.c:998-999 (erts_save_message_in_proc), OTP-29.1.1.
pub(super) fn save_message(heap: &mut ProcessHeap, message: MessageNode) {
    let node = message.into_raw();
    // SAFETY: the unlinked node is exclusively owned by this process and joins its saved list.
    unsafe { (*node.as_ptr()).next = heap.abi.msg_frag.map(std::ptr::NonNull::cast) };
    heap.abi.msg_frag = Some(node.cast());
}

// Port of erts/emulator/beam/erl_message.c:241 (erts_cleanup_messages), OTP-29.1.1.
pub(super) fn cleanup_saved_messages(msg_frag: &mut Option<std::ptr::NonNull<u8>>) {
    let mut next: Option<MessageNodePtr> = msg_frag.take().map(std::ptr::NonNull::cast);
    while let Some(node) = next {
        // SAFETY: the process owns the entire list, which was taken from the process above.
        unsafe {
            next = (*node.as_ptr()).next;
            drop(MessageNode::from_raw(node));
        }
    }
}

// Port of erts/emulator/beam/erl_message.h (erts_message_to_heap_frag) and beam_bif_load.c
// (erts_check_copy_literals_gc_need), OTP-29.1.1.
pub(super) fn saved_fragments(heap: &ProcessHeap, mut visit: impl FnMut(&[u64]) -> bool) -> bool {
    let mut next: Option<MessageNodePtr> = heap.abi.msg_frag.map(std::ptr::NonNull::cast);
    while let Some(node) = next {
        // SAFETY: this is a shared walk of the process's live saved messages. The handle
        // only borrows a non-host message; its destructor must not free the borrowed node.
        let message = std::mem::ManuallyDrop::new(unsafe {
            next = (*node.as_ptr()).next;
            MessageNode::from_raw(node)
        });
        let message_data = queued(&message);
        let done = if message_data.combined {
            message.for_each_inline_fragment(&mut visit)
        } else {
            message_data
                .data
                .as_ref()
                .is_some_and(|data| data.for_each_heap_fragment(&mut visit))
        };
        if done {
            return true;
        }
    }
    false
}
