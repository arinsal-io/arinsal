//! Port of erts/emulator/beam/erl_proc_sig_queue.c and erl_message.c, OTP-29.1.1.

use super::*;

mod raw;

pub(crate) use self::raw::{MESSAGE_TERM_OFFSET, msg_frag_nodes};

/// The message queue (the inner queue of erts `ErtsSignalPrivQueues`) of a process: message
/// nodes in arrival order, each owning its data when that is not on the process heap. A
/// borrow of `c_p->sig_qs`, made where a queue operation runs.
///
/// Port of erts/emulator/beam/erl_proc_sig_queue.c (private message queue), OTP-29.1.1.
/// Priority messages lead, up to the end marker in `ERTS_PSD_PRIO_Q_INFO`.
pub(crate) type MessageQueue<'a> = crate::MessageQueueList<'a, Event>;

/// A message in the message queue: the signal node it arrived in, relinked from the middle
/// queue without a copy (erl_proc_sig_queue.c, erts_proc_sig_handle_incoming moves message
/// signals onto the message queue as they are), or a node allocated for a message the process
/// built itself.
/// A `next` field of the message queue.
pub(crate) type SaveField = crate::NextField;

pub(crate) type MessageNode = crate::OwnedSignal<Event>;

/// A message or signal still linked in one of the process queues (`ErtsMessage *`).
pub(crate) type MessageNodePtr = std::ptr::NonNull<arinsal_term::message::SignalNode<Event>>;

/// Convert a prepared signal node taken out of its queue into the message `msg` built in its
/// inline fragment, in place (erl_proc_sig_queue.c, convert_prepared_sig_to_msg_attached).
pub(crate) fn prepared_into_message(mut node: MessageNode, msg: Term) -> MessageNode {
    node.convert_to_message(MessageWords::prepared(msg));
    node
}

/// A message node outside the queue.
#[cfg(test)]
struct QueuedMessage;

#[cfg(test)]
impl QueuedMessage {
    fn node(term: Term, data: Option<MessageData>, token: Term) -> MessageNode {
        let mut node = MessageNode::new_message(MessageWords { data, term, token }, 0);
        node.set_from(Pid::from_data(0).into());
        node
    }
}

impl Process {
    /// Scan saved messages for references to retiring literals.
    // Port of erts/emulator/beam/beam_bif_load.c:1078-1094, OTP-29.1.1.
    pub(crate) fn copy_literal_message_fragments_reference(
        heap: &ProcessHeap,
        mut is_area_pointer: impl FnMut(Term) -> bool,
    ) -> (bool, usize) {
        let mut scanned = 0;
        let found = heap.for_each_saved_message_fragment(|words| {
            scanned += words.len();
            ProcessHeap::words_have_heap_reference(words, &mut is_area_pointer)
        });
        (found, scanned)
    }
}

impl crate::CP<'_> {
    /// `erts_save_message_in_proc(p, msgp)`: the message node, unlinked from the queue, hands
    /// its data to the process. The heap fragment inline in the node (`ERTS_MSG_COMBINED_HFRAG`)
    /// or the separate heap fragment chain (`data.heap_frag`) stays with the message,
    /// which joins `p->msg_frag`. A message on the heap already counts toward call_memory
    /// (`erts_adjust_message_break`) and its node is freed (`erts_free_message`).
    // Port of erts/emulator/beam/erl_message.c:965 (erts_save_message_in_proc), OTP-29.1.1.
    #[inline]
    pub(crate) fn erts_save_message_in_proc(&mut self, mut msgp: MessageNode) {
        if msgp.message_words().combined() {
            msgp.heap_fragment()
                .expect("combined message has an inline heap fragment")
                .save_in_process(self.heap_mut());
        } else {
            let message = msgp.message_words_mut();
            let fragment = message.data.as_mut().and_then(MessageData::heap_frag_mut);
            let Some(mut fragment) = fragment else {
                crate::trace_bp::erts_adjust_message_break(self, message.term);
                msgp.free_message();
                return;
            };
            fragment.save_in_process(self.heap_mut());
        }
        raw::save_message(self.heap_mut(), msgp);
    }
}

impl MessageQueue<'_> {
    /// Words the on-heap GC reserves for attached data in both private queues.
    // Port of erts/emulator/beam/erl_gc.c:606-642 (young_gen_usage), OTP-29.1.1.
    pub(super) fn gc_attached_words(&mut self, ext_msg_usage: &mut usize) -> usize {
        let inner = self
            .iter_mut()
            .map(|message| gc_attached_words(message, ext_msg_usage))
            .sum::<usize>();
        inner
            + self
                .middle_queue()
                .nodes()
                .filter_map(MessageNode::message_mut_of)
                .map(|message| gc_attached_words(message, ext_msg_usage))
                .sum::<usize>()
    }

    /// Move the save pointer past markers to `field`.
    pub(crate) fn pass_save_to(&mut self, field: SaveField) {
        self.set_save_field(field);
    }

    /// Append a process-owned term to the inner queue in a receive test.
    #[cfg(test)]
    pub(crate) fn push_back_term(&mut self, term: Term) {
        self.push_back(QueuedMessage::node(
            term,
            None,
            Term::atom(arinsal_term::atoms::UNDEFINED),
        ));
    }

    #[cfg(test)]
    /// Append a scheduler message while applying the active queue policy.
    // Port of erts/emulator/beam/erl_message.c:698 (erts_send_message), OTP-29.1.1.
    pub(crate) fn push_message(&mut self, mut node: MessageNode) -> Result<(), VmError> {
        node.set_from(Pid::from_data(0).into());
        self.push_back(node);
        Ok(())
    }

    /// The fragment words of messages whose data is inline in their node, with the message.
    fn with_inline_words(&self) -> impl Iterator<Item = (&MessageWords, Option<&[u64]>)> {
        self.iter_with_fragments()
            .map(|(message, words)| (message, words.filter(|_| message.combined())))
    }

    /// Words in message fragments that `process_info(total_heap_size)` counts for on-heap
    /// queues: `erts_msg_attached_data_size` of every message with attached data. An
    /// undecoded distribution message counts the heap its payload decodes to, which is
    /// cached in its `edep->heap_size`.
    // Port of erts/emulator/beam/erl_bif_info.c:2032-2041 (total_heap_size) and
    // erl_message.h (erts_msg_attached_data_size), OTP-29.1.1.
    pub(crate) fn attached_message_words(&mut self) -> usize {
        let external = self
            .iter_mut()
            .filter(|message| message.is_external() && message.data.is_some())
            .map(erts_msg_attached_data_size_aux)
            .fold(0, usize::saturating_add);
        self.with_inline_words()
            .filter(|(entry, _)| !entry.is_external())
            .map(|(entry, inline)| inline.map_or(0, <[u64]>::len) + entry.heap_frag_size())
            .fold(external, usize::saturating_add)
    }

    /// Size and copy the retiring literals in one queued message. Their copies stay in
    /// the message's fragment chain, including when the process runs on a dirty scheduler.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:8128 (handle_cla), OTP-29.1.1.
    pub(crate) fn copy_message_literals(
        &mut self,
        field: SaveField,
        area: &arinsal_term::LiteralAreas,
    ) -> (usize, usize) {
        self.with_message_at(field, |message, inline| {
            if message.is_external() {
                return (0, 0);
            }
            let fragment = if message.combined() {
                inline
            } else {
                message.data.as_mut().and_then(MessageData::heap_frag_mut)
            };
            let (scanned, copied, new) =
                arinsal_term::message::copy_message_literals(&mut message.term, fragment, |term| {
                    area.contains(term)
                });
            if let Some(new) = new {
                message.data = Some(MessageData::heap_frag(new));
            }
            (scanned, copied)
        })
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_move_msgq_off_heap),
    // OTP-29.1.1. Attach one fragment to the existing message node.
    pub(crate) fn move_message_off_heap(&mut self, field: SaveField) -> usize {
        self.with_message_at(field, |message, _| {
            if data_attached(message) || message.is_external() {
                return 0;
            }
            let literals = arinsal_term::copy_literal_areas();
            let term_words = if message.term.is_pointer() {
                arinsal_term::size_object_litopt(message.term, &literals)
            } else {
                0
            };
            let token = message.token;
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
                message.term = arinsal_term::copy_struct_litopt(
                    message.term,
                    &mut heap,
                    term_words,
                    &literals,
                );
            }
            if token_words != 0 {
                message.token = arinsal_term::copy_struct(token, &mut heap, token_words);
            }
            message.data = Some(MessageData::heap_frag(buffer));
            words
        })
    }

    /// The decode step of `erts_proc_sig_prep_msgq_for_inspection`: every external message is
    /// decoded (`erts_proc_sig_decode_dist`), and one that does not decode is removed from the
    /// queue (`remove_innerq_m_sig`) and freed (`erts_cleanup_messages`).
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_prep_msgq_for_inspection),
    // OTP-29.1.1.
    pub(crate) fn prep_msgq_for_inspection(
        &mut self,
        self_on_heap: bool,
    ) -> (raw::MessageInfoArray, usize) {
        let mut messages = raw::MessageInfoArray::new(self.len());
        let mut heap_need = 0;
        let mut field = self.first_field();
        while let Some(node) = self.node_at(field) {
            let bad = match MessageNode::message_mut_of(node) {
                None => false,
                Some(message) => {
                    if message.is_external()
                        && !super::message::erts_proc_sig_decode_dist(node, true)
                    {
                        true
                    } else {
                        let term = message.term;
                        let size = if term.is_pointer() && (!self_on_heap || data_attached(message))
                        {
                            arinsal_term::size_object(term)
                        } else {
                            0
                        };
                        heap_need += size;
                        messages.push(node, size);
                        false
                    }
                }
            };
            if bad {
                drop(self.unlink_field(field));
                continue;
            }
            match self.next_of(field) {
                Some(next) => field = next,
                None => break,
            }
        }
        (messages, heap_need)
    }
}

/// Whether the message data is still attached to the message (`mp->data.attached`): in
/// the node's inline fragment or a heap fragment of its own.
fn data_attached(message: &MessageWords) -> bool {
    message.data.is_some()
}

/// `erts_msg_attached_data_size` of a message whose data is attached and not the node's
/// combined fragment (the messages erl_gc.c young_gen_usage counts).
// Port of erts/emulator/beam/erl_message.h (erts_msg_attached_data_size), OTP-29.1.1.
fn gc_attached_words(message: &mut MessageWords, ext_msg_usage: &mut usize) -> usize {
    if message.combined() || message.data.is_none() {
        return 0;
    }
    if !message.is_external() {
        return message.heap_frag_size();
    }
    let words = erts_msg_attached_data_size_aux(message);
    *ext_msg_usage += words;
    words
}

/// The attached size of an undecoded distribution message: the heap its payload decodes to
/// (sized once into `edep->heap_size`), plus the token's words when it has a token.
// Port of erts/emulator/beam/erl_message.c:593-619 (erts_msg_attached_data_size_aux),
// OTP-29.1.1.
pub(crate) fn erts_msg_attached_data_size_aux(message: &mut MessageWords) -> usize {
    let this = message;
    // erl_message.c (erts_msg_attached_data_size_aux): `is_not_nil(ERL_MESSAGE_TOKEN(msg))`.
    let has_token = this.token != Term::NIL;
    let token_words = if has_token {
        this.heap_frag_words().map_or(0, <[u64]>::len)
    } else {
        0
    };
    let external = this.dist_ext_mut().expect("external term");
    if external.heap_size() < 0 {
        // `edep->heap_size = sz`: the size pass stores an accepted size itself
        // (`ErtsDistExternal::set_heap_size`) and leaves `-1` otherwise.
        arinsal_external::external_dist::erts_decode_dist_ext_size(external, true, true);
    }
    if external.heap_size() < 0 {
        return 0;
    }
    external.heap_size() as usize + token_words
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;

    #[test]
    fn received_message_fragments_are_collected_with_the_process() {
        let mut process = crate::boot::test_empty_process();
        // A message built in its own inline heap fragment (erts_factory_message_create).
        let mut combined = crate::erts_alloc_message(16);
        let term = {
            let mut fragment = combined.heap_fragment().unwrap();
            let mut builder = TermBuilder::new(&mut fragment);
            let binary = builder.binary(&[1; 80]);
            builder.tuple(&[binary, Term::small(3).unwrap()]).unwrap()
        };
        combined.set_from(Pid::from_data(0).into());
        combined.message_words_mut().term = term;
        let combined_term = combined.message_words().term;
        let combined_node = combined.raw_header();
        process.c_p().erts_save_message_in_proc(combined);
        assert_eq!(process.heap.abi.msg_frag, Some(combined_node));
        let separate = Message::node_heap_frag(
            Pid::from_data(0).into(),
            combined_term,
            arinsal_term::size_object(combined_term),
            &arinsal_term::copy_literal_areas(),
        );
        let separate_term = separate.message_words().term;
        let separate_node = separate.raw_header();
        process.c_p().erts_save_message_in_proc(separate);
        assert_eq!(process.heap.abi.msg_frag, Some(separate_node));
        assert_eq!(process.heap.fragment_count(), 0);
        assert_eq!(process.heap.fragment_words(), 22);
        assert_eq!(process.heap.off_heap_count(), 2);

        let expected = arinsal_term::to_owned(combined_term).unwrap();
        let mut roots = [separate_term];
        process.c_p().collect_heap_roots_objv(
            arinsal_term::raw::INVALID_HFRAG_PTR,
            &mut roots,
            &mut [],
            0,
        );
        assert_eq!(process.heap.abi.msg_frag, None);
        assert_eq!(process.heap.fragment_words(), 0);
        assert_eq!(process.heap.off_heap_count(), 1);
        assert_eq!(arinsal_term::to_owned(roots[0]).unwrap(), expected);
    }
}
