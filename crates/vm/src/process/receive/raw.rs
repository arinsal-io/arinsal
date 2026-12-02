//! Port of erts/emulator/beam/erl_proc_sig_queue.c (receive helper), OTP-29.1.1.

use super::{ErtsSchedulerData, Ordering, Process, ReceiveHelper, SIG_HANDLE_REDS_MAX_PREFERED};
use arinsal_sched::{SigCont, psflg};

impl Process {
    /// Fetch messages and handle signals until `loop_rec` can continue or schedule out.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:7730-7868
    // (erts_proc_sig_receive_helper), OTP-29.1.1.
    pub(crate) fn receive_helper(
        c_p: *mut Self,
        esdp: &ErtsSchedulerData,
        fcalls: i32,
        neg_o_reds: i32,
    ) -> (i32, ReceiveHelper) {
        let mut left_reds = fcalls - neg_o_reds;
        let mut consumed_reds = 0;
        // SAFETY: loop_rec enters with MAIN held for c_p. Field borrows for fetch and peek
        // end before signal dispatch, which can temporarily release MAIN.
        unsafe {
            let probe = crate::proc_create::raw::signal_probe(c_p);
            loop {
                if (*c_p).heap.abi.sig_qs.cont == 0 {
                    consumed_reds += 4;
                    left_reds -= 4;
                    let inbox = &mut (*c_p).inbox;
                    let (locked, spliced) = probe.fetch_signals_receive(
                        esdp,
                        &mut SigCont::from_raw(
                            &raw mut (*c_p).heap.abi.sig_qs,
                            &mut inbox.cont_token,
                        ),
                        &mut inbox.entries,
                        |flags| crate::trace::is_traced_word(flags, crate::trace::RECEIVE),
                    );
                    // erl_proc_sig_queue.c:1370-1379 tests the system monitor after a splice.
                    if spliced {
                        crate::natives::erts_debug::erts_chk_sys_mon_long_msgq_on(
                            &mut (*c_p).psd,
                            inbox,
                            (*c_p).runtime,
                            (*c_p).heap.abi.self_pid,
                        );
                    }
                    if locked {
                        // The wait or timeout instruction inherits ERTS_PROC_LOCK_MSGQ.
                        return (consumed_reds, ReceiveHelper::Wait);
                    }
                    if let Some(message) = inbox.entries.peek_node() {
                        return (consumed_reds, ReceiveHelper::Message(message));
                    }
                    if left_reds <= 0 {
                        break;
                    }
                }

                let mut reds = SIG_HANDLE_REDS_MAX_PREFERED;
                let max_reds = left_reds.max(reds);
                let mut state = (*c_p).heap.abi.state.load(Ordering::Relaxed);
                esdp.with_c_p(&probe, c_p, |c_p, ctx| {
                    crate::proc_create::raw::handle_incoming(
                        c_p, ctx, &mut state, &mut reds, max_reds, true,
                    );
                });
                consumed_reds += reds;
                left_reds -= reds;

                if state & psflg::SUSPENDED != 0 {
                    break;
                }
                if state & psflg::EXITING != 0 {
                    (*c_p).heap.abi.flags &= !arinsal_term::pflags::F_DELAY_GC;
                    (*c_p).heap.abi.arity = 0;
                    (*c_p).heap.abi.current = std::ptr::null();
                    return (consumed_reds, ReceiveHelper::Exiting);
                }
                if let Some(message) = (*c_p).inbox.entries.peek_node() {
                    return (consumed_reds, ReceiveHelper::Message(message));
                }
                if left_reds <= 0 {
                    break;
                }
            }
        }
        (consumed_reds, ReceiveHelper::Yield)
    }
}
