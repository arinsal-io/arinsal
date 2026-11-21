//! The dirty-process signal handling BIF of `erl_proc_sig_queue.c`.

use arinsal_beamasm::ProcessHeader;

/// `erts_internal:dirty_process_handle_signals/1`.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:8893, OTP-29.1.1.
pub(crate) extern "C" fn dirty_process_handle_signals_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_sched(c_p, reg, i, |vm, process, ctx, [target]| {
        crate::signals::dirty_process_handle_signals(vm, process, ctx, target)
    })
}
