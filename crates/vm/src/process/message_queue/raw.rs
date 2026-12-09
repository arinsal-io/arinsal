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
            (
                MessageNode::message_words_of(entry.message).term,
                entry.size,
            )
        })
    }
}

/// `offsetof(ErtsMessage, m[0])`: byte offset of the term of a message in its queue node, which
/// generated code loads after peeking the node at `sig_qs.save`.
// Port of erts/emulator/beam/erl_message.h (`ErtsMessage`: `m[0]` is ERL_MESSAGE_TERM),
// OTP-29.1.1.
pub(crate) const MESSAGE_TERM_OFFSET: usize = arinsal_term::message::ErtsMessageRef::TERM_OFFSET;

/// The `ErtsMessage` list `p->msg_frag`, first to last.
// Port of erts/emulator/beam/erl_node_tables.c (insert_process: `msg_list[] = {proc->msg_frag}`),
// OTP-29.1.1.
pub(crate) fn msg_frag_nodes(heap: &ProcessHeap) -> impl Iterator<Item = MessageNodePtr> {
    let mut next = heap
        .abi
        .msg_frag
        .map(std::ptr::NonNull::cast::<arinsal_term::message::SignalNode<crate::Event>>);
    std::iter::from_fn(move || {
        let node = next?;
        // SAFETY: the caller blocks thread progress; every node of the list is live and linked
        // by `save_message`, whose `next` is the rest of the list.
        next = unsafe { node.as_ref().next };
        Some(node)
    })
}

// Port of erts/emulator/beam/erl_message.c:998-999 (erts_save_message_in_proc), OTP-29.1.1.
pub(super) fn save_message(heap: &mut ProcessHeap, message: MessageNode) {
    let node = message.into_raw();
    // SAFETY: the unlinked node is exclusively owned by this process and joins its saved list.
    unsafe { (*node.as_ptr()).next = heap.abi.msg_frag.map(std::ptr::NonNull::cast) };
    heap.abi.msg_frag = Some(node.cast());
}
