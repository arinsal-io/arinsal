//! Port of erts/emulator/beam/erl_proc_sig_queue.c and erl_message.c, OTP-29.1.1.

use super::*;

mod raw;

pub(crate) use self::raw::MESSAGE_TERM_OFFSET;

/// Which part of a queued message a collection root stands for.
#[derive(Clone, Copy)]
pub(crate) struct RootSlot {
    entry: usize,
    token: bool,
}

/// The message queue (the inner queue of erts `ErtsSignalPrivQueues`): message nodes in
/// arrival order, each owning its data when that is not on the process heap.
///
/// Port of erts/emulator/beam/erl_proc_sig_queue.c (private message queue), OTP-29.1.1.
/// Priority messages lead, up to the end marker in `ERTS_PSD_PRIO_Q_INFO`.
#[derive(Default)]
#[repr(C)]
pub(crate) struct MessageQueue {
    /// Handle to `sig_qs.first`/`last`/`save`/`mq_len`/`flags` in the process prefix.
    pub(crate) entries: arinsal_sched::MessageQueueList<Event<Message>>,
}

/// A message in the message queue: the signal node it arrived in, relinked from the middle
/// queue without a copy (erl_proc_sig_queue.c, erts_proc_sig_handle_incoming moves message
/// signals onto the message queue as they are), or a node allocated for a message the process
/// built itself.
/// A `next` field of the message queue.
pub(crate) type SaveField = arinsal_sched::NextField<Event<Message>>;

pub(crate) type MessageNode = arinsal_sched::OwnedSignal<Event<Message>>;

/// A message or signal still linked in one of the process queues (`ErtsMessage *`).
pub(crate) type MessageNodePtr =
    std::ptr::NonNull<arinsal_term::message::SignalNode<Event<Message>>>;

/// The term of a message node.
pub(crate) fn queued_term(node: &MessageNode) -> Term {
    queued(node).term
}

/// The message of a message-queue node.
pub(super) fn queued(event: &Event<Message>) -> &Message {
    match &event.payload {
        Payload::Message(message, _) => message,
        _ => unreachable!("the message queue holds message nodes only"),
    }
}

pub(super) fn queued_mut(event: &mut Event<Message>) -> &mut Message {
    match &mut event.payload {
        Payload::Message(message, _) => message,
        _ => unreachable!("the message queue holds message nodes only"),
    }
}

/// A message node outside the queue.
struct QueuedMessage;

impl QueuedMessage {
    fn node(term: Term, data: Option<MessageData>, seq_nil: bool) -> MessageNode {
        let mut message = Message::immediate(term);
        message.data = data;
        message.seq_nil = seq_nil;
        arinsal_sched::plain_message_node(Pid::from_data(0).into(), message)
    }
}

impl Process {
    /// `erts_save_message_in_proc(p, msgp)`: the message node, unlinked from the queue, hands
    /// its data to the process. The heap fragment inline in the node (`ERTS_MSG_COMBINED_HFRAG`)
    /// stays with the node, which joins `p->msg_frag`; a separate heap fragment
    /// (`data.heap_frag`) or the heap of attached signal data joins the process heap; a
    /// message whose term is on the heap already counts toward call_memory
    /// (`erts_adjust_message_break`) and its node is freed (`erts_free_message`).
    // Port of erts/emulator/beam/erl_message.c:965 (erts_save_message_in_proc), OTP-29.1.1.
    #[inline]
    pub(crate) fn erts_save_message_in_proc(&mut self, mut msgp: MessageNode) {
        let message = queued_mut(&mut msgp);
        if message.combined {
            if let Some(fragment) = msgp.into_fragment() {
                self.heap.adopt_message_node(fragment);
            }
            return;
        }
        let term = message.term;
        let on_heap = match message.data.take() {
            None => true,
            Some(data) => match data.into_heap_frag() {
                Ok(heap_frag) => {
                    self.heap.adopt_message_node(heap_frag);
                    false
                }
                Err(mut attached) => {
                    let heap = attached
                        .as_attached_mut()
                        .and_then(|fragment| fragment.heap.take());
                    drop(attached);
                    match heap {
                        Some(heap) => {
                            self.heap.adopt_message_heap(heap);
                            false
                        }
                        None => true,
                    }
                }
            },
        };
        if on_heap {
            crate::trace_bp::erts_adjust_message_break(self, term);
        }
        // `erts_free_message`: the node owns nothing any more.
        msgp.free_message();
    }
}

impl MessageQueue {
    /// Bytes the queued messages occupy: each node and its on-heap data.
    // Port of erts/emulator/beam/erl_process_dump.c:117 (erts_process_memory, the message
    // queue loop: `sizeof(ErtsMessage)` plus `erts_msg_attached_data_size`), OTP-29.1.1.
    pub(crate) fn memory_bytes(&self) -> usize {
        let node = std::mem::size_of::<arinsal_term::message::SignalNode<Event<Message>>>();
        self.entries
            .iter_with_fragments()
            .map(|(_, words)| node + words.map_or(0, std::mem::size_of_val))
            .sum()
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Move the save pointer past markers to `field`.
    pub(crate) fn pass_save_to(&mut self, field: SaveField) {
        self.entries.set_save_field(field);
    }

    /// Set the save pointer to a `next` field of the queue.
    pub(crate) fn set_save_field(&mut self, field: SaveField) {
        self.entries.set_save_field(field);
    }

    /// Anchor `last` and `save` at `first` where the process block stays.
    // Port of erts/emulator/beam/erl_process.c:12723-12727 (erl_create_process), OTP-29.1.1.
    /// `sig_qs.flags`.
    pub(crate) fn flags(&self) -> u32 {
        self.entries.flags()
    }

    /// `sig_qs.flags`, mutably.
    pub(crate) fn flags_mut(&mut self) -> &mut u32 {
        self.entries.flags_mut()
    }

    pub(crate) fn init_in_place(&mut self) {
        self.entries.init_in_place();
    }

    /// `erts_msgq_peek_msg`: the message at the save pointer.
    #[inline(always)]
    pub(crate) fn peek(&self) -> Option<&Term> {
        self.entries.peek().map(|entry| &queued(entry).term)
    }

    /// `erts_msgq_set_save_first`.
    #[inline(always)]
    pub(crate) fn set_save_first(&mut self) {
        self.entries.set_save_first();
    }

    /// `erts_msgq_set_save_next`.
    #[inline(always)]
    pub(crate) fn set_save_next(&mut self) {
        self.entries.set_save_next();
    }

    /// `erts_msgq_set_save_end`.
    #[inline(always)]
    pub(crate) fn set_save_end(&mut self) {
        self.entries.set_save_end();
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Append a process-owned term, such as a locally generated control message.
    pub(crate) fn push_back(&mut self, term: Term) {
        self.entries
            .push_back(QueuedMessage::node(term, None, false));
    }

    #[cfg(test)]
    /// Append a scheduler message while applying the active queue policy.
    // Port of erts/emulator/beam/erl_message.c:698 (erts_send_message), OTP-29.1.1.
    pub(crate) fn push_message(&mut self, message: Message) -> Result<(), VmError> {
        debug_assert!(
            !message.combined,
            "a message with inline data stays in its node"
        );
        let node = QueuedMessage::node(message.term, message.data, message.seq_nil);
        self.entries.push_back(node);
        Ok(())
    }

    /// The fragment words of messages whose data is inline in their node, with the message.
    fn with_inline_words(&self) -> impl Iterator<Item = (&Message, Option<&[u64]>)> {
        self.entries.iter_with_fragments().map(|(entry, words)| {
            let message = queued(entry);
            (message, words.filter(|_| message.combined))
        })
    }

    /// Words in message fragments that `process_info(total_heap_size)` counts for on-heap queues.
    // Port of erts/emulator/beam/erl_message.h (erts_msg_attached_data_size), OTP-29.1.1.
    pub(crate) fn attached_message_words(&self) -> usize {
        self.with_inline_words()
            .map(|(entry, inline)| {
                inline.map_or(0, <[u64]>::len)
                    + entry.heap_frag_size()
                    + entry
                        .fragment()
                        .and_then(|fragment| fragment.heap.as_ref())
                        .map_or(0, arinsal_term::message::MessageHeap::message_data_size)
            })
            .fold(0, usize::saturating_add)
    }

    /// `ERL_MESSAGE_TOKEN(erts_msgq_peek_msg(c_p))`, taken out of the matched message for the
    /// receiver: `Nil` for a message from a process without a token, `Undefined` for one from
    /// a port.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:1092-1146 (beam_jit_remove_message:
    // ERL_MESSAGE_TOKEN(msgp)), OTP-29.1.1.
    #[inline]
    pub(crate) fn take_token_at_save(&mut self) -> crate::seq_trace::SeqState {
        let entry = queued_mut(
            self.entries
                .peek_mut()
                .expect("the matched message is at save"),
        );
        if let Some(token) = entry
            .fragment_mut()
            .and_then(|fragment| fragment.seq_token.take())
        {
            return crate::seq_trace::SeqState::Token(token);
        }
        if entry.seq_nil {
            crate::seq_trace::SeqState::Nil
        } else {
            crate::seq_trace::SeqState::Undefined
        }
    }

    /// Obtain and later rewrite only the mailbox entries scanned by process GC: the message
    /// terms that live on the heap and, like erts' `ERL_MESSAGE_TOKEN` roots, the copies of
    /// sequential trace tokens that live there.
    pub(crate) fn gc_root_snapshot(&self) -> (Vec<RootSlot>, Vec<Term>) {
        let mut roots = Vec::new();
        let slots = self.gc_root_slots();
        // The slots are in queue order, one walk reaches them all.
        let mut entries = self.entries.iter().map(queued).enumerate().peekable();
        for slot in &slots {
            while entries.next_if(|(index, _)| *index < slot.entry).is_some() {}
            let &(_, entry) = entries.peek().expect("root index");
            roots.push(if slot.token {
                entry
                    .fragment()
                    .unwrap()
                    .seq_token
                    .as_ref()
                    .unwrap()
                    .heap_ref()
            } else {
                entry.term
            });
        }
        (slots, roots)
    }

    /// Describe only message terms that already live on the process heap.
    fn gc_root_slots(&self) -> Vec<RootSlot> {
        let mut slots = Vec::new();
        for (index, entry) in self.entries.iter().map(queued).enumerate() {
            let on_heap = !entry.combined
                && !entry.has_heap_frag()
                && entry
                    .fragment()
                    .is_none_or(|fragment| fragment.heap.is_none());
            if !on_heap {
                continue;
            }
            if entry.term.is_pointer() {
                slots.push(RootSlot {
                    entry: index,
                    token: false,
                });
            }
            if let Some(token) = entry
                .fragment()
                .and_then(|fragment| fragment.seq_token.as_ref())
                && token.root().is_pointer()
            {
                slots.push(RootSlot {
                    entry: index,
                    token: true,
                });
            }
        }
        slots
    }

    /// Rewrite mailbox terms after an operation that explicitly snapshots and transforms them.
    pub(crate) fn update_gc_roots(&mut self, slots: &[RootSlot], roots: &[Term]) {
        // The slots are in queue order, one walk reaches them all.
        let mut entries = self.entries.iter_mut().enumerate().peekable();
        for (slot, &term) in slots.iter().zip(roots) {
            while entries.next_if(|(index, _)| *index < slot.entry).is_some() {}
            let (_, event) = entries.peek_mut().expect("root index");
            let entry = queued_mut(event);
            if slot.token {
                if let Some(token) = entry
                    .fragment_mut()
                    .and_then(|fragment| fragment.seq_token.as_mut())
                {
                    *token.heap_ref_mut() = term;
                }
            } else {
                entry.term = term;
            }
        }
    }

    /// Whether a message's data refers to the retiring `area`.
    /// Size and copy the retiring literals in one queued message. Their copies stay in
    /// the message's fragment chain, including when the process runs on a dirty scheduler.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:8128 (handle_cla), OTP-29.1.1.
    pub(crate) fn copy_message_literals(
        &mut self,
        field: SaveField,
        area: &RetiredArea,
    ) -> (usize, usize) {
        self.entries.with_signal_at(field, |event, inline| {
            let message = queued_mut(event);
            if message.is_external() {
                return (0, 0);
            }
            let fragment = if message.combined {
                inline
            } else {
                message.data.as_mut().and_then(|data| {
                    if data.heap_frag_words().is_some() {
                        data.heap_frag_mut()
                    } else {
                        data.as_attached_mut()?
                            .heap
                            .as_mut()
                            .map(|heap| heap.fragment_mut())
                    }
                })
            };
            let (scanned, copied, new) =
                arinsal_term::message::copy_message_literals(&mut message.term, fragment, |term| {
                    area.contains(term)
                });
            if let Some(new) = new {
                if let Some(attached) = message.fragment_mut() {
                    attached.heap = Some(arinsal_term::message::MessageHeap::Node(new));
                } else {
                    message.data = Some(MessageData::heap_frag(new));
                }
            }
            (scanned, copied)
        })
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_move_msgq_off_heap),
    // OTP-29.1.1. Attach one fragment to the existing message node.
    pub(crate) fn move_message_off_heap(&mut self, field: SaveField) -> usize {
        self.entries.with_signal_at(field, |event, _| {
            let message = queued_mut(event);
            if message.data_attached() || message.is_external() {
                return 0;
            }
            let literals = arinsal_term::copy_literal_areas();
            let term_words = if message.term.is_pointer() {
                arinsal_term::size_object_litopt(message.term, &literals)
            } else {
                0
            };
            let token = message
                .fragment()
                .and_then(|data| data.seq_token.as_ref())
                .map_or(Term::NIL, |token| token.root());
            let token_words = if token.is_pointer() {
                size_object(token)
            } else {
                0
            };
            let words = term_words + token_words;
            if words == 0 {
                return 0;
            }

            let mut buffer = arinsal_term::message::NodeFragment::new_message_buffer(words);
            let mut heap = buffer.fragment_mut();
            if term_words != 0 {
                message.term = arinsal_term::copy_struct_litopt_infallible(
                    message.term,
                    &mut heap,
                    term_words,
                    &literals,
                );
            }
            if let Some(data) = message.fragment_mut() {
                if token_words != 0 {
                    let copied = arinsal_term::copy_struct(token, &mut heap, token_words)
                        .expect("sized message token copy");
                    *data.seq_token.as_mut().expect("token").heap_ref_mut() = copied;
                }
                data.heap = Some(arinsal_term::message::MessageHeap::Node(buffer));
            } else {
                message.data = Some(MessageData::heap_frag(buffer));
            }
            words
        })
    }

    /// The decode step of `erts_proc_sig_prep_msgq_for_inspection`: every external message is
    /// decoded (`erts_proc_sig_decode_dist`), and one that does not decode is removed from the
    /// queue (`remove_innerq_m_sig`) and freed (`erts_cleanup_messages`).
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_prep_msgq_for_inspection),
    // OTP-29.1.1.
    pub(crate) fn prep_msgq_for_inspection(&mut self, runtime: &Runtime) {
        let mut field = self.entries.first_field();
        loop {
            let bad = match self.entries.at_mut(field) {
                None => break,
                Some(None) => false,
                Some(Some(event)) => {
                    let message = queued_mut(event);
                    message.is_external()
                        && !super::message::erts_proc_sig_decode_dist(Some(runtime), message, true)
                }
            };
            if bad {
                drop(self.entries.unlink_field(field));
                continue;
            }
            match self.entries.next_of(field) {
                Some(next) => field = next,
                None => break,
            }
        }
    }

    /// Terms in arrival order after `erts_proc_sig_prep_msgq_for_inspection`.
    pub(crate) fn terms_for_inspection(&self) -> Vec<Term> {
        self.entries
            .iter()
            .map(|entry| queued(entry).term)
            .collect()
    }
}

impl Message {
    /// Whether the message data is still attached to the message (`mp->data.attached`): in
    /// the node's inline fragment or a heap fragment of its own.
    fn data_attached(&self) -> bool {
        self.combined
            || self.has_heap_frag()
            || self
                .fragment()
                .is_some_and(|fragment| fragment.heap.is_some())
    }
}

// Port of erts/emulator/beam/erl_gc.c (young_gen_usage, setup_rootset, offset_mqueue) and
// erl_proc_sig_queue.c (erts_proc_sig_move_msgs_to_heap, move_msg_to_heap), OTP-29.1.1.
impl arinsal_term::GcMessageQueue for MessageQueue {
    fn attached_words(&self) -> usize {
        self.entries
            .iter_with_fragments()
            .map(|(event, inline)| {
                let message = queued(event);
                // erl_gc.c (young_gen_usage): a combined message stays in its node.
                let _ = inline;
                message.heap_frag_size()
                    + message
                        .fragment()
                        .and_then(|fragment| fragment.heap.as_ref())
                        .map_or(0, arinsal_term::message::MessageHeap::message_data_size)
            })
            .fold(0usize, usize::saturating_add)
    }

    fn for_each_heap_root(&mut self, visit: &mut dyn FnMut(&mut Term)) {
        use arinsal_term::ErtsSignalPrivQueues as SigQs;
        if self.flags() & (SigQs::FS_OFF_HEAP_MSGQ | SigQs::FS_OFF_HEAP_MSGQ_CHNG)
            == SigQs::FS_OFF_HEAP_MSGQ
        {
            return;
        }
        for event in self.entries.iter_mut() {
            let message = queued_mut(event);
            if message.data_attached() {
                continue;
            }
            if message.term.is_pointer() {
                visit(&mut message.term);
            }
            if let Some(token) = message
                .fragment_mut()
                .and_then(|fragment| fragment.seq_token.as_mut())
                && token.root().is_pointer()
            {
                visit(token.heap_ref_mut());
            }
        }
    }

    fn move_msgs_to_heap(&mut self, heap: &mut arinsal_term::ProcessHeap) {
        self.entries.relink_each(|_, mut node| {
            // erl_proc_sig_queue.c (move_msg_to_heap): a combined message is left as it is.
            if queued(&node).combined || !queued(&node).data_attached() {
                return node;
            }
            let message = queued_mut(&mut node);
            let token = message
                .fragment()
                .and_then(|fragment| fragment.seq_token.as_ref())
                .map_or(Term::NIL, |token| token.root());
            let mut refs = [message.term, token];
            if let Some(heap_frag) = message.take_heap_frag() {
                heap.move_message_heap(
                    arinsal_term::message::MessageHeap::Node(heap_frag),
                    &mut refs,
                );
            } else {
                let data = message
                    .fragment_mut()
                    .and_then(|fragment| fragment.heap.take())
                    .expect("attached message heap");
                heap.move_message_heap(data, &mut refs);
            }
            let message = queued_mut(&mut node);
            message.term = refs[0];
            let mut clear = false;
            if let Some(fragment) = message.fragment_mut() {
                if let Some(token) = fragment.seq_token.as_mut() {
                    *token.heap_ref_mut() = refs[1];
                }
                // mp->data.heap_frag = NULL
                clear = fragment.seq_token.is_none();
            }
            if clear {
                message.data = None;
            }
            node
        });
    }
}
