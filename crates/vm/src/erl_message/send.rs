// Port of erts/emulator/beam/erl_message.c, OTP-29.1.1.

use crate::process::CONTEXT_REDS;
use crate::{ERTS_PROC_LOCK_MAIN, ErtsProcLocks};
use arinsal_term::{Term, size_object};

/// Words of a sent message that cost one reduction of the sender.
///
/// Port of erts/emulator/beam/erl_message.h:33-35 (ERTS_MSG_COPY_WORDS_PER_REDUCTION), OTP-29.1.1.
pub(crate) const ERTS_MSG_COPY_WORDS_PER_REDUCTION: usize = 64;

impl crate::CP<'_> {
    /// Send an ordinary message to the receiver found by `do_send`.
    // Port of erts/emulator/beam/erl_message.c (erts_send_message), OTP-29.1.1.
    pub(crate) fn erts_send_message(
        &mut self,
        receiver: &crate::RawProc<'_>,
        receiver_locks: ErtsProcLocks,
        value: Term,
    ) {
        let mut state = receiver.state();
        let has_token = crate::seq_trace::has_token(self.process());
        let (token, token_words) = if has_token {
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
        // The no-token branch of erts_send_message: `receiver == sender &&
        // !(receiver_state & ERTS_PSFLG_OFF_HEAP_MSGQ)` queues the sender's own term. It is
        // neither sized nor copied, and no reductions are bumped for its size.
        let mut receiver_locks = receiver_locks;
        if !has_token
            && std::ptr::eq(self.process(), &**receiver.proc_ref())
            && !state.intersects(crate::psflg::OFF_HEAP_MSGQ)
        {
            // erts: ASSERT((*receiver_locks) & ERTS_PROC_LOCK_MAIN) under lock checking.
            debug_assert!(receiver_locks & ERTS_PROC_LOCK_MAIN != 0);
            let mut mp = crate::erts_alloc_message(0);
            mp.message_words_mut().set_token(Term::NIL);
            crate::erts_queue_proc_message(
                self.process(),
                receiver.proc_ref(),
                receiver_locks,
                mp,
                value,
                None,
            );
            return;
        }
        let literals = arinsal_term::copy_literal_areas();
        // Beyond erts (docs/runtime/one-pass-message-copy.md): with the receiver's heap at hand
        // the message is copied there without sizing it, when it fits and is of plain terms.
        let mut on_heap = super::raw::try_lock_receiver_heap(
            receiver.proc_ref(),
            &mut state,
            &mut receiver_locks,
        );
        if value.is_pointer()
            && !has_token
            && let Some(heap) = &mut on_heap
            && heap.takes_messages(state)
            && let Some((message, words)) = heap.copy_in_one_pass(value, &literals)
        {
            let mut mp = crate::erts_alloc_message(0);
            mp.message_words_mut().set_token(Term::NIL);
            crate::erts_queue_proc_message(
                self.process(),
                receiver.proc_ref(),
                receiver_locks,
                mp,
                message,
                None,
            );
            self.bump_send_reds(words);
            drop(on_heap);
            return;
        }
        // Size once; the on-heap attempt and the fragment both take it (erts_send_message:
        // size_object_litopt, then erts_alloc_message_heap_state, then copy_struct_litopt).
        let words = if value.is_pointer() {
            arinsal_term::size_object_litopt(value, &literals)
        } else {
            0
        };
        let (mut mp, mut hp) =
            super::raw::alloc_message_on(on_heap, &state, &mut receiver_locks, words + token_words);
        let (message, [token]) =
            hp.copy_message(&mut mp, value, words, [(token, token_words)], &literals);
        mp.message_words_mut().set_token(token);
        crate::erts_queue_proc_message(
            self.process(),
            receiver.proc_ref(),
            receiver_locks,
            mp,
            message,
            None,
        );
        self.bump_send_reds(words);
        // bif.c (do_send): erts_proc_unlock(rp, rp_locks) after erts_send_message.
        drop(hp);
    }

    pub(crate) fn bump_send_reds(&mut self, words: usize) {
        if words <= ERTS_MSG_COPY_WORDS_PER_REDUCTION {
            return;
        }
        std::hint::cold_path();
        let reds = (words / ERTS_MSG_COPY_WORDS_PER_REDUCTION).min(CONTEXT_REDS as usize) as i32;
        crate::natives::bif::bump_reds(self, reds);
    }
}
