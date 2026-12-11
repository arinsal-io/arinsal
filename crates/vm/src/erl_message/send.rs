// Port of erts/emulator/beam/erl_message.c, OTP-29.1.1.

use super::{Message, erts_alloc_message_heap_state};
use crate::process::CONTEXT_REDS;
use crate::{ERTS_PROC_LOCK_MAIN, ErtsProcLocks, MessageNode, Pid, Process};
use arinsal_term::{Term, size_object};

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
}

impl crate::CP<'_> {
    /// Send an ordinary message to the receiver found by `do_send`.
    // Port of erts/emulator/beam/erl_message.c (erts_send_message), OTP-29.1.1.
    pub(crate) fn erts_send_message(
        &mut self,
        esdp: &crate::ErtsSchedulerData,
        receiver: &crate::RawProc<'_>,
        receiver_locks: ErtsProcLocks,
        value: Term,
    ) {
        let (token, token_words) = if crate::seq_trace::has_token(self.process()) {
            std::hint::cold_path();
            let stoken =
                crate::seq_trace::on_send(self.as_ptr(), receiver.proc_ref().pid().into(), value);
            let stoken_words = if stoken.is_pointer() {
                size_object(stoken)
            } else {
                0
            };
            (stoken, stoken_words)
        } else {
            (Term::NIL, 0)
        };
        if arinsal_term::validate::active() {
            arinsal_term::validate::check_roots_if_active(
                self.heap(),
                &[value],
                &[],
                "send_counted value",
            );
            arinsal_term::validate::check_deep_if_active(self.heap(), value, "send_counted value");
        }
        // Port of erts/emulator/beam/erl_message.c (erts_send_message), OTP-29.1.1: a process
        // that sends to itself, with no sequential trace token and an on-heap message queue,
        // queues the term itself. It is neither sized nor copied, and no reductions are bumped
        // for its size.
        let mut state = receiver.state();
        let sender = self.pid();
        let me = self.process();
        let shares_own_term = receiver_locks & ERTS_PROC_LOCK_MAIN != 0
            && token == Term::NIL
            && state & crate::psflg::OFF_HEAP_MSGQ == 0;
        let (envelope, words) = if shares_own_term {
            let mut node = Process::message_node(sender, value);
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
            let current = if receiver_locks & ERTS_PROC_LOCK_MAIN != 0 {
                Some(self.as_ptr())
            } else {
                None
            };
            if let Some((mut on_heap, mut node)) = erts_alloc_message_heap_state(
                receiver.proc_ref(),
                current,
                &mut state,
                words + token_words,
            ) {
                on_heap.copy_message(&mut node, value, words, token, token_words, &literals);
                crate::erts_queue_proc_message(
                    esdp,
                    me,
                    receiver.proc_ref(),
                    receiver_locks | ERTS_PROC_LOCK_MAIN,
                    node,
                    None,
                );
                // bif.c (do_send): erts_proc_unlock(rp, rp_locks) after erts_send_message.
                self.bump_send_reds(words);
                drop(on_heap);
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
                        let term = arinsal_term::copy_struct_litopt(value, heap, words, &literals);
                        token_copy = arinsal_term::copy_struct(token, heap, token_words);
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
                node.message_words_mut().set_token(token);
                node
            };
            (node, words)
        };
        crate::erts_queue_proc_message(
            esdp,
            me,
            receiver.proc_ref(),
            receiver_locks,
            envelope,
            None,
        );
        self.bump_send_reds(words);
    }

    pub(crate) fn bump_send_reds(&mut self, words: usize) {
        if words <= ERTS_MSG_COPY_WORDS_PER_REDUCTION {
            return;
        }
        let reds = (words / ERTS_MSG_COPY_WORDS_PER_REDUCTION).min(CONTEXT_REDS as usize) as i32;
        crate::natives::bif::bump_reds(self, reds);
    }
}
