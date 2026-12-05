//! Port of erts/emulator/beam/erl_message.c and erl_proc_sig_queue.c, OTP-29.1.1.

use super::*;
use crate::{ERTS_PROC_LOCK_MAIN, ErtsProcLocks, ProcRef};
use arinsal_term::message::sigtag;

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

/// Copy the message and token into the space reserved on the receiver's young heap.
// Port of erts/emulator/beam/erl_message.c:621 (`erts_try_alloc_message_on_heap`), OTP-29.1.1.
fn message_on_receiver_heap(
    heap: &mut ProcessHeap,
    psd: &mut std::sync::atomic::AtomicPtr<crate::proc_create::raw::ErtsPSD>,
    counted: CountedSend,
    token: Term,
) -> MessageNode {
    let CountedSend {
        value,
        words,
        token_words,
        literals,
        ..
    } = counted;
    let mut heap = arinsal_term::HeapReservation::new(heap, words + token_words);
    let mut mp = crate::erts_alloc_message(0);
    crate::trace_bp::adjust_memory_break(psd, -((words + token_words) as i64));
    let term = if words == 0 {
        value
    } else {
        arinsal_term::copy_struct_litopt_infallible(value, &mut heap, words, &literals)
    };
    // erl_message.c (erts_send_message): `ERL_MESSAGE_TOKEN(mp) = token`, the token tuple
    // copied by `copy_struct(stoken, seq_trace_size, &hp, ohp)`.
    let token = if token_words == 0 {
        token
    } else {
        arinsal_term::copy_struct(token, &mut heap, token_words).expect("measured token")
    };
    drop(heap);
    let message = mp.message_words_mut();
    message.term = term;
    message.set_token(token);
    mp
}

/// The message copy of `enif_send` without a `msg_env`: size the term once, then
/// `erts_alloc_message_heap` on the receiver and `copy_struct_litopt`. With `try_heap` (`c_p`
/// outside an `erl_tracer` NIF) the receiver's young heap is tried first and `queue` runs
/// while the receiver's MAIN lock keeps the copy valid; otherwise the node is a combined
/// fragment for an off-heap queue and a message buffer for an on-heap one. `current` is the
/// sender when it is the receiver. Returns the words copied (`copy_sz`).
// Port of erts/emulator/beam/erl_nif.c:975-997 (enif_send, the `else` of `if (menv)`) and
// erl_message.h (erts_alloc_message_heap), OTP-29.1.1.
pub(crate) fn erts_enif_send_copy(
    rp: &ProcRef,
    current: Option<*mut Process>,
    msg: Term,
    try_heap: bool,
    queue: impl FnOnce(MessageNode, bool),
) -> usize {
    let literals = arinsal_term::copy_literal_areas();
    let words = if msg.is_pointer() {
        arinsal_term::size_object_litopt(msg, &literals)
    } else {
        0
    };
    let undefined = Term::atom(arinsal_term::atoms::UNDEFINED);
    let mut state = rp.proc_state().load(std::sync::atomic::Ordering::Relaxed);
    let mut queue = Some(queue);
    if try_heap {
        let counted = CountedSend {
            value: msg,
            words,
            token_words: 0,
            alias_words: 0,
            literals,
        };
        if super::message::erts_alloc_message_heap_state(
            rp,
            current,
            &mut state,
            words,
            |heap, psd| {
                let node = message_on_receiver_heap(heap, psd, counted, undefined);
                queue.take().expect("queued once")(node, true);
            },
        ) {
            return words;
        }
    }
    let mut node = if state & crate::psflg::OFF_HEAP_MSGQ != 0 {
        Message::node_counted(undefined, msg, words, &literals)
    } else {
        Message::node_heap_frag(undefined, msg, words, &literals)
    };
    node.message_words_mut().set_token(undefined);
    queue.take().expect("queued once")(node, false);
    words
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
    if token != Term::NIL {
        fields.push(
            arinsal_term::copy_struct(token, heap, counted.token_words).expect("measured token"),
        );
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
    /// The part of a local send after the destination and the trace hooks are settled: size
    /// the term once, try the receiver's heap, else queue a copy.
    // Port of erts/emulator/beam/erl_message.c (erts_send_message from the size computation on),
    // OTP-29.1.1.
    /// A message envelope in a node of its own.
    fn message_node(from: Pid, term: Term) -> MessageNode {
        let mut mp = crate::erts_alloc_message_term(term);
        mp.set_from(from.into());
        mp
    }

    /// Send an alternative-action signal for an internal reference or a priority send.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_altact_msg), OTP-29.1.1.
    #[cold]
    pub(crate) fn erts_proc_sig_send_altact_msg(
        &mut self,
        c_p: &crate::erl_process::Process,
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
        let sender = c_p.pid();
        crate::erts_proc_sched_data(self, |process, esdp| {
            crate::erts_proc_lookup(esdp, pid, |receiver| {
                let token = if crate::seq_trace::has_token(process) {
                    crate::seq_trace::on_send(&raw mut *process, to, value)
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
                    let _ = crate::erts_proc_sig_send_signal_node(
                        c_p,
                        pid,
                        node,
                        sigtag::OP_ALTACT_MSG,
                    );
                };
                let mut state = receiver.state();
                let off_heap = state & crate::psflg::OFF_HEAP_MSGQ != 0;
                let current = if std::ptr::eq(c_p, &**receiver.proc_ref()) {
                    Some(std::ptr::from_mut(&mut *process))
                } else {
                    None
                };
                let allocated = super::message::erts_alloc_message_heap_state(
                    receiver.proc_ref(),
                    current,
                    &mut state,
                    hsz + 2,
                    |heap, psd| {
                        let mut heap = arinsal_term::HeapReservation::new(heap, hsz + 2);
                        let mut node = crate::erts_alloc_message(0);
                        crate::trace_bp::adjust_memory_break(psd, -((hsz + 2) as i64));
                        node.message_words_mut().term =
                            altact_info(&mut heap, from, counted, alias, token, None);
                        drop(heap);
                        queue(node, sigtag::TYPE_HEAP);
                    },
                );
                if allocated {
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

    /// Send an ordinary message to the receiver found by `do_send`.
    // Port of erts/emulator/beam/erl_message.c (erts_send_message), OTP-29.1.1.
    pub(crate) fn erts_send_message(
        &mut self,
        esdp: &crate::ErtsSchedulerData,
        c_p: &crate::erl_process::Process,
        receiver: &crate::RawProc<'_>,
        receiver_locks: ErtsProcLocks,
        value: Term,
    ) {
        let token = if crate::seq_trace::has_token(self) {
            crate::seq_trace::on_send(&raw mut *self, receiver.proc_ref().pid().into(), value)
        } else {
            Term::NIL
        };
        if arinsal_term::validate::active() {
            arinsal_term::validate::check_roots_if_active(
                &self.heap,
                &[value],
                &[],
                "send_counted value",
            );
            arinsal_term::validate::check_deep_if_active(&self.heap, value, "send_counted value");
        }
        // Port of erts/emulator/beam/erl_message.c (erts_send_message), OTP-29.1.1: a process
        // that sends to itself, with no sequential trace token and an on-heap message queue,
        // queues the term itself. It is neither sized nor copied, and no reductions are bumped
        // for its size.
        let mut state = receiver.state();
        let sender = c_p.pid();
        let shares_own_term = receiver_locks & ERTS_PROC_LOCK_MAIN != 0
            && token == Term::NIL
            && state & crate::psflg::OFF_HEAP_MSGQ == 0;
        let (envelope, words) = if shares_own_term {
            let mut node = Self::message_node(sender, value);
            node.message_words_mut().set_token(Term::NIL);
            (node, 0)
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
            let token_words = size_object(token);
            let counted = CountedSend {
                value,
                words,
                token_words,
                alias_words: 0,
                literals,
            };
            let current = if receiver_locks & ERTS_PROC_LOCK_MAIN != 0 {
                Some(std::ptr::from_mut(&mut *self))
            } else {
                None
            };
            if super::message::erts_alloc_message_heap_state(
                receiver.proc_ref(),
                current,
                &mut state,
                words + token_words,
                |heap, psd| {
                    let node = message_on_receiver_heap(heap, psd, counted, token);
                    let _ = crate::erts_queue_proc_message(
                        esdp,
                        c_p,
                        receiver.proc_ref(),
                        receiver_locks | ERTS_PROC_LOCK_MAIN,
                        node,
                    );
                },
            ) {
                self.bump_send_reds(words);
                return;
            }
            let receiver_off_heap = state & crate::psflg::OFF_HEAP_MSGQ != 0;
            let node = if token_words != 0 {
                let mut token_copy = Term::NIL;
                let mut node = Message::alloc_message_fragment(
                    sender.into(),
                    words + token_words,
                    receiver_off_heap,
                    |heap| {
                        let term = arinsal_term::copy_struct_litopt_infallible(
                            value, heap, words, &literals,
                        );
                        token_copy = arinsal_term::copy_struct(token, heap, token_words)
                            .expect("measured token");
                        term
                    },
                );
                node.message_words_mut().set_token(token_copy);
                node
            } else {
                // Port of erts/emulator/beam/erl_message.c (erts_send_message ->
                // erts_alloc_message_heap_state), OTP-29.1.1: an off-heap queue takes the
                // message and its data in one allocation (`ERTS_MSG_COMBINED_HFRAG`); an on-heap
                // receiver that did not take the data on its heap gets a message reference with
                // a heap fragment of its own (`in_message_fragment`).
                let mut node = if receiver_off_heap {
                    Message::node_counted(sender.into(), value, words, &literals)
                } else {
                    Message::node_heap_frag(sender.into(), value, words, &literals)
                };
                node.message_words_mut().set_token(Term::NIL);
                node
            };
            (node, words)
        };
        let _ = crate::erts_queue_proc_message(
            esdp,
            c_p,
            receiver.proc_ref(),
            receiver_locks,
            envelope,
        );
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
        crate::unique::next_ref_id()
    }

    fn bump_send_reds(&mut self, words: usize) {
        if words <= ERTS_MSG_COPY_WORDS_PER_REDUCTION {
            return;
        }
        let reds = (words / ERTS_MSG_COPY_WORDS_PER_REDUCTION).min(CONTEXT_REDS as usize) as i32;
        crate::natives::bif::bump_reds(&mut self.heap.abi.fcalls, &self.psd, reds);
    }
}
