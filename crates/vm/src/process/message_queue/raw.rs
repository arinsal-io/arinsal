//! Layout of a message node as generated code reads it: the one `unsafe` of the message queue
//! module.

use super::*;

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
