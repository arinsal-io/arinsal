//! Port of erts/emulator/beam/erl_proc_sig_queue.c (receive helper), OTP-29.1.1.

use super::{Process, ReceiveHelper, SIG_HANDLE_REDS_MAX_PREFERED};
use crate::psflg;

impl Process {
    /// Fetch messages and handle signals until `loop_rec` can continue or schedule out.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:7730-7868
    // (erts_proc_sig_receive_helper), OTP-29.1.1.
    pub(crate) fn receive_helper(
        c_p: *mut Self,
        fcalls: i32,
        neg_o_reds: i32,
    ) -> (i32, ReceiveHelper) {
        let mut left_reds = fcalls - neg_o_reds;
        let mut consumed_reds = 0;
        // SAFETY: loop_rec enters with MAIN held for c_p. Field borrows for fetch and peek
        // end before signal dispatch, which can temporarily release MAIN.
        unsafe {
            loop {
                if (*c_p).heap.abi.sig_qs.cont.is_none() {
                    // Beyond erts (docs/runtime/direct-signals.md), which charges for every look:
                    // only a queue that holds something is fetched.
                    if crate::proc_create::raw::fetch_signals(&mut crate::CP::bif_p(c_p.cast())) {
                        consumed_reds += 4;
                        left_reds -= 4;
                    }
                    if let Some(message) =
                        crate::process::MessageQueue::new(&mut (*c_p).heap.abi.sig_qs).peek_node()
                    {
                        return (consumed_reds, ReceiveHelper::Message(message));
                    }
                    if (*c_p).heap.abi.sig_qs.cont.is_none() {
                        // Beyond erts, whose wait or timeout inherits ERTS_PROC_LOCK_MSGQ: the
                        // wait looks for a signal queued since (`clear_active_unless_queued`).
                        return (consumed_reds, ReceiveHelper::Wait);
                    }
                    if left_reds <= 0 {
                        break;
                    }
                }

                let mut reds = SIG_HANDLE_REDS_MAX_PREFERED;
                let max_reds = left_reds.max(reds);
                let mut state = (*c_p).heap.abi.state.read_nob();
                crate::proc_create::raw::handle_incoming(
                    c_p, &mut state, &mut reds, max_reds, true,
                );
                consumed_reds += reds;
                left_reds -= reds;

                if state.intersects(psflg::SUSPENDED) {
                    break;
                }
                if state.intersects(psflg::EXITING) {
                    (*c_p).heap.abi.flags &= !arinsal_term::pflags::F_DELAY_GC;
                    (*c_p).heap.abi.arity = 0;
                    (*c_p).heap.abi.current = std::ptr::null();
                    return (consumed_reds, ReceiveHelper::Exiting);
                }
                if let Some(message) =
                    crate::process::MessageQueue::new(&mut (*c_p).heap.abi.sig_qs).peek_node()
                {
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
