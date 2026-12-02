//! Port of erts/emulator/beam/erl_proc_sig_queue.c (suspend monitor transitions), OTP-29.1.1.

use super::{ACTIVE, AtomicUsize, Ordering, Process, RunCtx, resume_self, suspend_self};

/// Activate a suspend monitor under the receiver's MAIN lock.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (activate_suspend_monitor), OTP-29.1.1.
pub(crate) fn activate(process: &mut Process, ctx: &RunCtx<'_, Process>, state: &AtomicUsize) {
    process.runtime.erts_pause_proc_timer(process);
    // SAFETY: signal handling holds MAIN for the process whose context it passes here.
    unsafe { ctx.pause_target_timers() };
    let old = state.fetch_or(ACTIVE, Ordering::Acquire);
    debug_assert_eq!(old & ACTIVE, 0);
    suspend_self(process);
}

/// Release a suspend monitor under the receiver's MAIN lock.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_DEMONITOR), OTP-29.1.1.
pub(crate) fn release(process: &mut Process, ctx: &RunCtx<'_, Process>, state: &AtomicUsize) {
    if state.fetch_and(!ACTIVE, Ordering::Acquire) & ACTIVE != 0 {
        resume_self(process);
        process.runtime.erts_resume_proc_timer(process);
        // SAFETY: signal handling holds MAIN for the process whose context it passes here.
        unsafe { ctx.resume_target_timers() };
    }
}
