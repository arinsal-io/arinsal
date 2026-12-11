// Port of erts/emulator/beam/erl_proc_sig_queue.c, OTP-29.1.1.

use crate::erl_message::{Message, MessageData, erts_alloc_message_heap_state};
use crate::{MessageNode, Pid};
use arinsal_term::{Term, message::sigtag, size_object};

/// A term already measured by `size_object_litopt` against `literals`.
#[derive(Clone, Copy)]
struct CountedSend {
    value: Term,
    words: usize,
    /// Words of the sequential trace token copied after the message, 0 without a token.
    token_words: usize,
    alias_words: usize,
    literals: arinsal_term::LiteralAreas,
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_altact_msg, info tuple),
// OTP-29.1.1. Eterm fields precede the two halves of the attached fragment address, if any.
fn altact_info(
    heap: &mut impl arinsal_term::HeapAlloc,
    sender: Term,
    counted: CountedSend,
    alias: Term,
    token: Term,
    fragment: Option<usize>,
) -> Term {
    let msg =
        arinsal_term::copy_struct_litopt(counted.value, heap, counted.words, &counted.literals);
    let mut fields: smallvec::SmallVec<[Term; 6]> = smallvec::smallvec![sender, msg];
    if alias != Term::NIL {
        let alias = arinsal_term::copy_struct(alias, heap, counted.alias_words);
        fields.push(alias);
    }
    if token != Term::NIL {
        fields.push(arinsal_term::copy_struct(token, heap, counted.token_words));
    }
    if let Some(fragment) = fragment {
        fields.push(Term::make_small((fragment & 0xffff_ffff) as i64));
        fields.push(Term::make_small((fragment >> 32) as i64));
    }
    arinsal_term::TermBuilder::new(heap).tuple(&fields)
}

impl crate::CP<'_> {
    /// Send an alternative-action signal for an internal reference or a priority send.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_altact_msg), OTP-29.1.1.
    #[cold]
    pub(crate) fn erts_proc_sig_send_altact_msg(&mut self, to: Term, value: Term, priority: bool) {
        let (pid, alias) = if let Some(pid) = Pid::from_term(to) {
            (pid, Term::NIL)
        } else if let Some(data) = to.local_pid_ref_pid_data() {
            (Pid::from_data(data), to)
        } else {
            return;
        };
        let alias_words = size_object(alias);
        let sender = self.pid();
        crate::erts_proc_sched_data(self, |process, esdp| {
            crate::erts_proc_lookup(esdp, pid, |receiver| {
                let current = if std::ptr::eq(process.process(), &**receiver.proc_ref()) {
                    Some(process.as_ptr())
                } else {
                    None
                };
                let token = if crate::seq_trace::has_token(process.process()) {
                    crate::seq_trace::on_send(process.as_ptr(), to, value)
                } else {
                    Term::NIL
                };
                let literals = arinsal_term::copy_literal_areas();
                let words = if value.is_pointer() {
                    arinsal_term::size_object_litopt(value, &literals)
                } else {
                    0
                };
                let token_words = size_object(token);
                let counted = CountedSend {
                    value,
                    words,
                    token_words,
                    alias_words,
                    literals,
                };
                let hsz = 3
                    + words
                    + alias_words
                    + usize::from(alias != Term::NIL)
                    + token_words
                    + usize::from(token != Term::NIL);
                let extra = (u32::from(priority) * sigtag::ALTACT_PRIO)
                    | (u32::from(alias != Term::NIL) * sigtag::ALTACT_ALIAS)
                    | (u32::from(token != Term::NIL) * sigtag::ALTACT_TOKEN);
                let from = Term::from(sender);
                let queue = |mut node: MessageNode, ty| {
                    // The message node becomes the ERTS_SIG_Q_OP_ALTACT_MSG signal; its info
                    // tuple, referred from `ERL_MESSAGE_FROM`, is all of the signal's data
                    // (erl_proc_sig_queue.c, erts_proc_sig_send_altact_msg).
                    let info = node.message_words().term;
                    // ERTS_SIG_Q_TYPE_HEAP_FRAG: the info tuple names the fragment now.
                    node.convert_to_altact(
                        sigtag::make_tag(sigtag::OP_ALTACT_MSG, ty, extra),
                        info,
                    );
                    crate::proc_queue_signal(
                        Some(process.process()),
                        from,
                        pid,
                        &mut Some(node),
                        false,
                        sigtag::OP_ALTACT_MSG,
                    );
                };
                let mut state = receiver.state();
                let off_heap = state & crate::psflg::OFF_HEAP_MSGQ != 0;
                if let Some((mut on_heap, mut node)) =
                    erts_alloc_message_heap_state(receiver.proc_ref(), current, &mut state, hsz + 2)
                {
                    node.message_words_mut().term = on_heap.build(hsz + 2, |heap| {
                        altact_info(heap, from, counted, alias, token, None)
                    });
                    queue(node, sigtag::TYPE_HEAP);
                    drop(on_heap);
                    process.bump_send_reds(hsz);
                } else if off_heap {
                    let node = Message::alloc_message_fragment(from, hsz, true, |heap| {
                        altact_info(heap, from, counted, alias, token, None)
                    });
                    queue(node, sigtag::TYPE_OFF_HEAP);
                    process.bump_send_reds(hsz);
                } else {
                    let mut node = crate::erts_alloc_message(0);
                    let mut fragment =
                        arinsal_term::message::NodeFragment::new_message_buffer(hsz + 2);
                    let address = fragment.header_address();
                    let info = altact_info(
                        &mut fragment.fragment_mut(),
                        from,
                        counted,
                        alias,
                        token,
                        Some(address),
                    );
                    node.message_words_mut().term = info;
                    node.message_words_mut().data = Some(MessageData::heap_frag(fragment));
                    queue(node, sigtag::TYPE_HEAP_FRAG);
                    process.bump_send_reds(hsz + 2);
                }
            });
        });
    }
}
