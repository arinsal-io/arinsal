//! Port of erts/emulator/beam/erl_proc_sig_queue.c (suspend monitor transitions), OTP-29.1.1.

use super::{ACTIVE, AtomicUsize, Ordering, Process, resume_self, suspend_self};

/// Activate a suspend monitor under the receiver's MAIN lock.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (activate_suspend_monitor), OTP-29.1.1.
pub(crate) fn activate(process: &mut Process, state: &AtomicUsize) {
    process.runtime.erts_pause_proc_timer(process);
    let probe = process.signal_probe().expect("a live suspended process");
    process
        .scheduler_data
        .erts_proc_sched_data(|esdp| {
            // SAFETY: signal handling holds MAIN for the process whose timers it pauses.
            unsafe { probe.erts_pause_bif_timers(esdp) };
        })
        .expect("suspend runs on a scheduler thread");
    let old = state.fetch_or(ACTIVE, Ordering::Acquire);
    debug_assert_eq!(old & ACTIVE, 0);
    suspend_self(process);
}

/// Release a suspend monitor under the receiver's MAIN lock.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_DEMONITOR), OTP-29.1.1.
pub(crate) fn release(process: &mut Process, state: &AtomicUsize) {
    if state.fetch_and(!ACTIVE, Ordering::Acquire) & ACTIVE != 0 {
        resume_self(process);
        process.runtime.erts_resume_proc_timer(process);
        let probe = process.signal_probe().expect("a live suspended process");
        process
            .scheduler_data
            .erts_proc_sched_data(|esdp| {
                // SAFETY: signal handling holds MAIN for the process whose timers it resumes.
                unsafe { probe.erts_resume_paused_bif_timers(esdp) };
            })
            .expect("resume runs on a scheduler thread");
    }
}
