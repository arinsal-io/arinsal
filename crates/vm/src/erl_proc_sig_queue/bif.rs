// Port of erts/emulator/beam/erl_proc_sig_queue.c, OTP-29.1.1.

use arinsal_beamasm::ProcessHeader;
use arinsal_term::{ErtsCodePtr, Term};

/// `erts_internal:dirty_process_handle_signals/1`.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:8893, OTP-29.1.1.
pub(crate) extern "C" fn dirty_process_handle_signals_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [target] = crate::bif_table::bif_args::<1>(reg);
    crate::erts_proc_sched_data(p, |p, esdp| {
        crate::erl_proc_sig_queue::dirty_process_handle_signals(p, esdp, target)
    })
    .expect("a dirty signal handler runs on a scheduler")
}
