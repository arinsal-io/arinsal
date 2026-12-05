//! The dirty-process signal handling BIF of `erl_proc_sig_queue.c`.

use arinsal_beamasm::ProcessHeader;

/// `erts_internal:dirty_process_handle_signals/1`.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:8893, OTP-29.1.1.
pub(crate) extern "C" fn dirty_process_handle_signals_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let [target] = crate::bif_table::bif_args::<1>(reg);
    crate::erts_proc_sched_data(process, |process, esdp| {
        crate::signals::dirty_process_handle_signals(process, esdp, target)
    })
    .expect("a dirty signal handler runs on a scheduler")
    .word()
}
