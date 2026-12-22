// Port of erts/emulator/beam/erl_proc_sig_queue.c, OTP-29.1.1.

use crate::Pid;
use crate::erl_message::{MessageData, MessageHp, erts_alloc_message_heap_state};
use arinsal_term::{Term, message::sigtag, size_object};

impl crate::CP<'_> {
    /// Send an alternative-action signal for an internal reference or a priority send.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_altact_msg), OTP-29.1.1.
    #[cold]
    pub(crate) fn erts_proc_sig_send_altact_msg(&mut self, to: Term, value: Term, priority: bool) {
        // `to_sz = size_object(to)` only for an alias; a pid target has `to_sz = 0`.
        let (pid, alias, alias_words) = if let Some(pid) = Pid::from_term(to) {
            (pid, Term::NIL, 0)
        } else if let Some(pid) = to.local_pid_ref_pid() {
            (Pid::from_internal(pid), to, size_object(to))
        } else {
            return;
        };
        let sender = self.pid();
        let process = self;
        crate::erts_proc_lookup(pid, |receiver| {
            let mut rp_locks = if std::ptr::eq(process.process(), &**receiver.proc_ref()) {
                crate::ERTS_PROC_LOCK_MAIN
            } else {
                0
            };
            let token = if crate::seq_trace::has_token(process.process()) {
                crate::seq_trace::on_send(process.as_ptr(), to, value)
            } else {
                Term::NIL
            };
            // Beyond erts (docs/runtime/direct-signals.md): with no signal ahead of this one the
            // alias is what the receiver would find, so its message needs no signal around it.
            let mut _main = None;
            if !priority && alias != Term::NIL && token == Term::NIL {
                _main = super::direct::try_lock_sig_free(receiver.proc_ref());
                if let Some(main) = &mut _main {
                    rp_locks |= crate::ERTS_PROC_LOCK_MAIN;
                    match crate::CP::new(receiver.proc_ref(), main)
                        .take_alias_message(process, alias)
                    {
                        Some(true) => {
                            process.erts_send_message(receiver, rp_locks, value);
                            return;
                        }
                        Some(false) => return,
                        None => {}
                    }
                }
            }
            let literals = arinsal_term::copy_literal_areas();
            let msg_sz = if value.is_immed() {
                0
            } else {
                arinsal_term::size_object_litopt(value, &literals)
            };
            // `has_token = !is_nil(token)`: `token_sz = size_object(token)` only then.
            let has_token = token != Term::NIL;
            let token_sz = if has_token { size_object(token) } else { 0 };
            let alias_present = alias != Term::NIL;
            let mut hsz = 3
                + msg_sz
                + alias_words
                + usize::from(alias_present)
                + token_sz
                + usize::from(has_token);
            let extra = (u32::from(priority) * sigtag::ALTACT_PRIO)
                | (u32::from(alias_present) * sigtag::ALTACT_ALIAS)
                | (u32::from(has_token) * sigtag::ALTACT_TOKEN);
            let mut rp_state = receiver.state();
            let off_heap = rp_state.intersects(crate::psflg::OFF_HEAP_MSGQ);
            if !off_heap {
                // Extra elements in the info tuple if we get a heap fragment.
                hsz += 2;
            }
            let (mut mp, mut hp) = erts_alloc_message_heap_state(
                receiver.proc_ref(),
                &mut rp_state,
                &mut rp_locks,
                hsz,
            );
            // `hfrag = mp->data.heap_frag` of ERTS_SIG_Q_TYPE_HEAP_FRAG; on the heap the two
            // extra words are released (`HRelease(rp, alloc_end_hp, end_hp)`, `hsz -= 2`).
            let (ty, hfrag) = match &mut hp {
                _ if off_heap => (sigtag::TYPE_OFF_HEAP, None),
                MessageHp::OnHeap(on_heap) => {
                    on_heap.hrelease(hsz, hsz - 2);
                    hsz -= 2;
                    (sigtag::TYPE_HEAP, None)
                }
                MessageHp::InMessage(_) => {
                    let hfrag = mp
                        .message_words()
                        .data
                        .as_ref()
                        .and_then(MessageData::header)
                        .expect("ERTS_SIG_Q_TYPE_HEAP_FRAG has a heap fragment")
                        .addr()
                        .get();
                    (sigtag::TYPE_HEAP_FRAG, Some(hfrag))
                }
            };
            let (msg_copy, [to_copy, token_copy]) = hp.copy_message(
                &mut mp,
                value,
                msg_sz,
                [(alias, alias_words), (token, token_sz)],
                &literals,
            );
            // Info tuple referred from ERL_MESSAGE_FROM(mp) while in transit: from,
            // message, alias iff sent to an alias, token iff non-nil, and the two halves of
            // the heap fragment pointer iff in a heap fragment; arity 2-6.
            let from = Term::from(sender);
            let info = hp.altact_info(
                from,
                msg_copy,
                alias_present.then_some(to_copy),
                has_token.then_some(token_copy),
                hfrag,
            );
            // ERL_MESSAGE_TERM(mp) = ERTS_PROC_SIG_MAKE_TAG(ERTS_SIG_Q_OP_ALTACT_MSG, type,
            // extra); ERL_MESSAGE_FROM(mp) = make_tuple(itpl).
            mp.convert_to_altact(sigtag::make_tag(sigtag::OP_ALTACT_MSG, ty, extra), info);
            crate::proc_queue_signal(
                Some(process.process()),
                from,
                pid,
                &mut Some(mp),
                false,
                sigtag::OP_ALTACT_MSG,
            );
            // `erts_proc_unlock(rp, rp_locks)` of a MAIN the allocation took.
            drop(hp);
            process.bump_send_reds(hsz);
        });
    }
}
