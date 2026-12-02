//! Port of erts/emulator/beam/erl_message.c and erl_proc_sig_queue.c, OTP-29.1.1.

use super::*;
use crate::seq_trace::SeqState;
use arinsal_term::message::sigtag;

/// A term already measured by `size_object_litopt` against `literals`.
#[derive(Clone, Copy)]
struct CountedSend<'a> {
    value: Term,
    words: usize,
    /// Words of the sequential trace token copied after the message, 0 without a token.
    token_words: usize,
    alias_words: usize,
    literals: arinsal_term::LiteralAreas<'a>,
}

/// The sender's scheduler data and the receiver `erts_proc_lookup_raw` found.
type Found<'a, 'b> = (
    &'a arinsal_sched::ErtsSchedulerData<crate::Process>,
    &'a arinsal_sched::RawProc<'b, crate::Process>,
);

/// Allocate `value` on `receiver`'s young heap when `erts_try_alloc_message_on_heap` would.
///
/// `None` means the caller should build a heap fragment. The seq-trace token
/// stays with the caller in that case.
// Port of erts/emulator/beam/erl_message.c:621 (`erts_try_alloc_message_on_heap`), OTP-29.1.1.
fn message_on_receiver_heap(
    receiver: &mut Process,
    counted: CountedSend<'_>,
    seq_token: &mut SeqState,
) -> Option<Message> {
    let CountedSend {
        value,
        words,
        token_words,
        literals,
        ..
    } = counted;
    let total_words = words + token_words;
    if total_words == 0 || receiver.sender_off_heap_msgq() || !receiver.heap.gc_enabled() {
        return None;
    }
    // erl_message.c:640: `HEAP_LIMIT - HEAP_TOP <= sz` uses a fragment.
    // One word stricter than `HAlloc`'s `HeapWordsLeft < sz`. Does not grow the heap.
    let left = receiver.heap.halloc_words_left()?;
    if left <= total_words {
        return None;
    }
    let term = if words == 0 {
        value
    } else {
        arinsal_term::copy_struct_litopt_infallible(value, &mut receiver.heap, words, &literals)
    };
    if let SeqState::Token(token) = seq_token {
        *token.heap_ref_mut() =
            token.build_on(&mut arinsal_term::ProcessHeapHandle(&mut receiver.heap));
    }
    let mut envelope = Message::immediate(term);
    envelope.apply_seq_state(std::mem::take(seq_token));
    Some(envelope)
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_altact_msg, info tuple),
// OTP-29.1.1. Eterm fields precede the two halves of the attached fragment address, if any.
fn altact_info(
    heap: &mut impl arinsal_term::HeapAlloc,
    sender: Term,
    counted: CountedSend<'_>,
    alias: Term,
    token: Option<&crate::seq_trace::Token>,
    fragment: Option<usize>,
) -> Term {
    let msg = arinsal_term::copy_struct_litopt_infallible(
        counted.value,
        heap,
        counted.words,
        &counted.literals,
    );
    let mut fields: smallvec::SmallVec<[Term; 6]> = smallvec::smallvec![sender, msg];
    if alias != Term::NIL {
        let alias =
            arinsal_term::copy_struct(alias, heap, counted.alias_words).expect("measured alias");
        fields.push(alias);
    }
    if let Some(token) = token {
        fields.push(token.build_on(heap));
    }
    if let Some(fragment) = fragment {
        fields.push(Term::make_small((fragment & 0xffff_ffff) as i64));
        fields.push(Term::make_small((fragment >> 32) as i64));
    }
    arinsal_term::TermBuilder::new(heap)
        .tuple(&fields)
        .expect("reserved alternative-action info tuple")
}

/// Words of a sent message that cost one reduction of the sender.
///
/// Port of erts/emulator/beam/erl_message.h:33-35 (ERTS_MSG_COPY_WORDS_PER_REDUCTION), OTP-29.1.1.
pub(crate) const ERTS_MSG_COPY_WORDS_PER_REDUCTION: usize = 64;

impl Process {
    /// Place `value` on a waiting on-heap receiver and queue it before the main lock drops.
    ///
    /// Port of erts/emulator/beam/erl_message.c:621 (`erts_try_alloc_message_on_heap`)
    /// and erl_process.h:2878 (`erts_alloc_message_heap_state`), OTP-29.1.1.
    /// `Ok(None)`: queued. `Ok(Some(off_heap))`: not queued; `off_heap` is the receiver's
    /// `ERTS_PSFLG_OFF_HEAP_MSGQ` as read by the same lookup, which picks the message layout.
    fn try_send_on_receiver_heap(
        &self,
        (esdp, receiver): Found<'_, '_>,
        from: Pid,
        counted: CountedSend<'_>,
        seq_token: &mut SeqState,
    ) -> Option<bool> {
        use arinsal_sched::OnHeapSend;
        // No data: a message reference either way, whatever the queue mode.
        if counted.words + counted.token_words == 0 {
            return Some(false);
        }
        let sent =
            arinsal_sched::erts_try_alloc_message_on_heap(esdp, receiver, from, |receiver| {
                message_on_receiver_heap(receiver, counted, seq_token)
            });
        match sent {
            OnHeapSend::Unavailable | OnHeapSend::Declined => Some(false),
            OnHeapSend::OffHeapMsgq => Some(true),
            OnHeapSend::Queued => None,
        }
    }

    /// The part of a local send after the destination and the trace hooks are settled: size
    /// the term once, try the receiver's heap, else queue a copy.
    // Port of erts/emulator/beam/erl_message.c (erts_send_message from the size computation on),
    // OTP-29.1.1.
    /// A message envelope in a node of its own.
    fn message_node(from: Pid, envelope: Message) -> MessageNode {
        arinsal_sched::plain_message_node(from.into(), envelope)
    }

    /// Send an ordinary message to the process found by `do_send`.
    // Port of erts/emulator/beam/erl_message.c (erts_send_message), OTP-29.1.1.
    pub(crate) fn erts_send_message(
        &mut self,
        esdp: &arinsal_sched::ErtsSchedulerData<crate::Process>,
        receiver: &arinsal_sched::RawProc<'_, crate::Process>,
        sender: Pid,
        pid: Pid,
        value: Term,
    ) {
        let mut token = SeqState::Nil;
        if crate::seq_trace::has_token(self) {
            let to = pid.to_term().expect("local receiver has an internal pid");
            if let Some(next) = crate::seq_trace::on_send(self, None, sender, to, value) {
                token = SeqState::Token(next);
            }
        }
        self.erts_send_message_to((esdp, receiver), sender, pid, value, &mut token);
    }

    /// Send an alternative-action signal for an internal reference or a priority send.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_altact_msg), OTP-29.1.1.
    #[cold]
    pub(crate) fn erts_proc_sig_send_altact_msg(
        &mut self,
        sender: Pid,
        to: Term,
        value: Term,
        priority: bool,
    ) {
        let (pid, alias) = if let Some(pid) = Pid::from_term(to) {
            (pid, Term::NIL)
        } else if let Some(data) = to.local_pid_ref_pid_data() {
            (Pid::from_data(data), to)
        } else {
            return;
        };
        let alias_words = size_object(alias);
        arinsal_sched::erts_proc_sched_data(self, |process, esdp| {
            arinsal_sched::erts_proc_lookup(esdp, pid, |receiver| {
                let token = if crate::seq_trace::has_token(process) {
                    crate::seq_trace::on_send(process, None, sender, to, value)
                } else {
                    None
                };
                let literals = arinsal_term::copy_literal_areas();
                let words = if value.is_pointer() {
                    arinsal_term::size_object_litopt(value, &literals)
                } else {
                    0
                };
                let token_words = token
                    .as_deref()
                    .map_or(0, crate::seq_trace::Token::heap_words);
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
                    + usize::from(token.is_some());
                let extra = (u32::from(priority) * sigtag::ALTACT_PRIO)
                    | (u32::from(alias != Term::NIL) * sigtag::ALTACT_ALIAS)
                    | (u32::from(token.is_some()) * sigtag::ALTACT_TOKEN);
                let from = Term::from(sender);
                let queue = |mut node: MessageNode, ty| {
                    node.set_tag(sigtag::make_tag(sigtag::OP_ALTACT_MSG, ty, extra));
                    let _ = arinsal_sched::erts_proc_sig_send_signal_node(
                        esdp,
                        sender,
                        pid,
                        node,
                        sigtag::OP_ALTACT_MSG,
                    );
                };
                let state = receiver.state();
                let off_heap = state & arinsal_sched::psflg::OFF_HEAP_MSGQ != 0;
                let on_heap = |receiver: &mut Process, state| {
                    if !super::message::erts_try_alloc_message_on_heap(receiver, state, hsz + 2) {
                        return false;
                    }
                    let info = altact_info(
                        &mut receiver.heap,
                        from,
                        counted,
                        alias,
                        token.as_deref(),
                        None,
                    );
                    queue(
                        Self::message_node(sender, Message::immediate(info)),
                        sigtag::TYPE_HEAP,
                    );
                    true
                };
                let allocated = if off_heap {
                    false
                } else if sender == pid {
                    on_heap(process, state)
                } else {
                    receiver.try_lock_main(on_heap).unwrap_or(false)
                };
                if allocated {
                    process.bump_send_reds(hsz);
                } else if off_heap {
                    let node = Message::alloc_message_fragment(from, hsz, true, |heap| {
                        altact_info(heap, from, counted, alias, token.as_deref(), None)
                    });
                    queue(node, sigtag::TYPE_OFF_HEAP);
                    process.bump_send_reds(hsz);
                } else {
                    let mut fragment =
                        arinsal_term::message::NodeFragment::new_message_buffer(hsz + 2);
                    let address = fragment.header_address();
                    let info = altact_info(
                        &mut fragment.fragment_mut(),
                        from,
                        counted,
                        alias,
                        token.as_deref(),
                        Some(address),
                    );
                    let mut message = Message::immediate(info);
                    message.data = Some(MessageData::heap_frag(fragment));
                    queue(Self::message_node(sender, message), sigtag::TYPE_HEAP_FRAG);
                    process.bump_send_reds(hsz + 2);
                }
            });
        });
    }

    /// Size and copy the message and token into the receiver heap or a message fragment.
    // Port of erts/emulator/beam/erl_message.c (erts_send_message), OTP-29.1.1.
    fn erts_send_message_to(
        &mut self,
        found: Found<'_, '_>,
        sender: Pid,
        pid: Pid,
        value: Term,
        seq_token: &mut SeqState,
    ) {
        if arinsal_term::validate::active() {
            arinsal_term::validate::check_roots_if_active(
                &self.heap,
                &self.inbox,
                &[value],
                &[],
                "send_counted value",
            );
            arinsal_term::validate::check_deep_if_active(
                &self.heap,
                &self.inbox,
                value,
                "send_counted value",
            );
        }
        // Port of erts/emulator/beam/erl_message.c (erts_send_message), OTP-29.1.1: a process
        // that sends to itself, with no sequential trace token and an on-heap message queue,
        // queues the term itself. It is neither sized nor copied, and no reductions are bumped
        // for its size.
        let shares_own_term =
            pid == sender && matches!(seq_token, SeqState::Nil) && !self.sender_off_heap_msgq();
        let (envelope, words) = if shares_own_term {
            let mut envelope = Message::immediate(value);
            envelope.apply_seq_state(std::mem::take(seq_token));
            (Self::message_node(sender, envelope), 0)
        } else {
            // Size once. The on-heap attempt and the fragment fallback both consume it
            // (erts_send_message: size_object_litopt, then alloc, then copy_struct_litopt).
            let literals = arinsal_term::copy_literal_areas();
            let words = if value.is_pointer() {
                arinsal_term::size_object_litopt(value, &literals)
            } else {
                0
            };
            // erts_send_message tests `SEQ_TRACE_TOKEN(sender) == NIL` once.
            let token_words = match seq_token {
                SeqState::Token(token) => token.heap_words(),
                _ => 0,
            };
            let counted = CountedSend {
                value,
                words,
                token_words,
                alias_words: 0,
                literals,
            };
            let mut on_heap = None;
            // erts_send_message reads `receiver->state` (ERTS_PSFLG_OFF_HEAP_MSGQ) from the
            // receiver it found; the heap attempt below reports it from the same lookup.
            let receiver_off_heap = if pid == sender {
                let off_heap = self.sender_off_heap_msgq();
                if !off_heap {
                    // Port of erts/emulator/beam/erl_message.c (erts_try_alloc_message_on_heap),
                    // OTP-29.1.1: a process that sends to itself holds its own main lock, so
                    // the message and its token are allocated on its own young heap when they
                    // fit.
                    on_heap = message_on_receiver_heap(self, counted, seq_token);
                }
                off_heap
            } else {
                match self.try_send_on_receiver_heap(found, sender, counted, seq_token) {
                    None => {
                        self.bump_send_reds(words);
                        return;
                    }
                    Some(off_heap) => off_heap,
                }
            };
            let node = if let Some(envelope) = on_heap {
                Self::message_node(sender, envelope)
            } else if let SeqState::Token(token) = seq_token {
                let mut node = Message::alloc_message_fragment(
                    sender.into(),
                    words + token_words,
                    receiver_off_heap,
                    |heap| {
                        let term = arinsal_term::copy_struct_litopt_infallible(
                            value, heap, words, &literals,
                        );
                        *token.heap_ref_mut() = token.build_on(heap);
                        term
                    },
                );
                queued_mut(&mut node).apply_seq_state(std::mem::take(seq_token));
                node
            } else {
                // Port of erts/emulator/beam/erl_message.c (erts_send_message ->
                // erts_alloc_message_heap_state), OTP-29.1.1: an off-heap queue takes the
                // message and its data in one allocation (`ERTS_MSG_COMBINED_HFRAG`); an on-heap
                // receiver that did not take the data on its heap gets a message reference with
                // a heap fragment of its own (`in_message_fragment`).
                let mut node = if receiver_off_heap {
                    Message::node_counted(sender, value, words, Term::NIL, &literals)
                } else {
                    Message::node_heap_frag(sender, value, words, Term::NIL, &literals)
                };
                if let Payload::Message(envelope, _) = &mut node.payload {
                    envelope.apply_seq_state(std::mem::take(seq_token));
                }
                node
            };
            (node, words)
        };
        let (esdp, receiver) = found;
        let _ = arinsal_sched::erts_queue_message(esdp, receiver, sender, envelope);
        self.bump_send_reds(words);
    }

    /// Charge the sender one reduction per `ERTS_MSG_COPY_WORDS_PER_REDUCTION` words copied,
    /// at most one slice. A process sending to itself with an on-heap queue copies nothing.
    // Port of erts/emulator/beam/erl_message.c (erts_send_message, the `BUMP_REDS` after
    // `erts_queue_proc_message`), OTP-29.1.1.
    /// A new reference id from the running scheduler's `ErtsSchedulerData`.
    // Port of erts/emulator/beam/erl_bif_unique.h:170-177 (`erts_sched_make_ref_in_array`),
    // OTP-29.1.1.
    #[inline]
    pub(crate) fn next_ref(&self) -> u64 {
        arinsal_sched::unique::next_ref_id()
    }

    fn bump_send_reds(&mut self, words: usize) {
        if words <= ERTS_MSG_COPY_WORDS_PER_REDUCTION {
            return;
        }
        let reds = (words / ERTS_MSG_COPY_WORDS_PER_REDUCTION).min(CONTEXT_REDS as usize) as i32;
        crate::natives::bif::bump_reds(&mut self.heap.abi.fcalls, &self.psd, reds);
    }
}
