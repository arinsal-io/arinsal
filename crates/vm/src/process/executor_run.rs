// Port of erts/emulator/beam/erl_process.c (erts_schedule, erts_execute_dirty_system_task)
// and jit/x86/process_main.cpp (schedule_next), OTP-29.1.1.

use super::*;

/// Run the collection and answer the pending dirty system tasks with MAIN held.
// Port of erts/emulator/beam/erl_process.c:11094-11238 (erts_execute_dirty_system_task),
// OTP-29.1.1.
pub(crate) fn erts_execute_dirty_system_task(c_p: &mut CP<'_>, esdp: &ErtsSchedulerData) {
    use crate::psflg;
    debug_assert_eq!(esdp.scheduler_type(), crate::SchedulerType::DirtyCpu);
    debug_assert!(
        c_p.process()
            .proc_state()
            .read_nob()
            .intersects(psflg::DIRTY_RUNNING_SYS)
    );
    crate::signals::execute_dirty_sys_tasks(c_p.as_ptr(), esdp);
}

/// The `ERTS_PSFLG_RUNNING_SYS` part of a normal scheduler's `erts_schedule` schedule-in,
/// Signal handling and system tasks debit the local schedule-in budget before the
/// `RUNNING_SYS` to `RUNNING` transition and the GC check. Returns false for the branches
/// that go to `sched_out_proc`.
// Port of erts/emulator/beam/erl_process.c:10318-10427 (erts_schedule), OTP-29.1.1.
pub(super) fn schedule_in_running_sys(
    c_p: &mut CP<'_>,
    esdp: &ErtsSchedulerData,
    state: &mut arinsal_term::PsFlg,
    reds: &mut i32,
) -> bool {
    use crate::proc_create::raw;
    use crate::psflg;
    use arinsal_term::pflags::{F_DELAY_GC, F_DIRTY_MAJOR_GC, F_DIRTY_MINOR_GC, F_DISABLE_GC};
    if (*state).intersects(psflg::RUNNING_SYS) {
        // `if (state & (ERTS_PSFLG_SIG_Q|ERTS_PSFLG_NMSG_SIG_IN_Q))`.
        if (*state).intersects(psflg::SIG_Q | psflg::NMSG_SIG_IN_Q) {
            *reds -= schedule_in_signals(c_p, state, *reds);
        }
        // `if ((state & (ERTS_PSFLG_SYS_TASKS | ERTS_PSFLG_EXITING)) == ERTS_PSFLG_SYS_TASKS)`
        // with `!(p->flags & F_DELAY_GC)`: a process scheduled out with a delayed GC (the hand
        // written receive of prim_eval) runs no system task (erl_process.c:10352-10372).
        if *state & (psflg::SYS_TASKS | psflg::EXITING) == psflg::SYS_TASKS
            && !raw::process_flags(c_p).intersects(arinsal_term::pflags::F_DELAY_GC)
            && raw::signal_flags(c_p.as_ptr()) & crate::receive::FS_FLUSHING_SIGS == 0
        {
            *reds -= crate::signals::execute_sys_tasks(c_p.as_ptr(), esdp, state, *reds);
        }
        // `if (reds <= 0 || (state & ERTS_PSFLGS_DIRTY_WORK)) goto sched_out_proc;`
        if *reds <= 0 || (*state).intersects(psflg::DIRTY_WORK) {
            return false;
        }
        // The cmpxchg loop: without Erlang work (`ACTIVE`, not suspended) and not exiting, the
        // process is collected if desired and scheduled out; an exiting process always goes
        // to RUNNING.
        match c_p.process().running_sys_to_running() {
            Ok(n) => *state = n,
            Err(_) => {
                if raw::is_gc_desired(c_p)
                    && !raw::process_flags(c_p).intersects(F_DELAY_GC | F_DISABLE_GC)
                {
                    *reds -= raw::scheduler_gc_proc(c_p.as_ptr(), *reds);
                }
                return false;
            }
        }
    }
    if raw::is_gc_desired(c_p)
        && !state.intersects(psflg::EXITING)
        && !raw::process_flags(c_p).intersects(F_DELAY_GC | F_DISABLE_GC)
    {
        std::hint::cold_path();
        let cost = raw::scheduler_gc_proc(c_p.as_ptr(), *reds);
        // erl_process.c:10421: a heap-limit exit installs beam_exit during collection.
        // The receive timeout branch must see the state from this read.
        *state = c_p.process().proc_state().read_nob();
        *reds -= cost;
        if *reds <= 0 || raw::process_flags(c_p).intersects(F_DIRTY_MAJOR_GC | F_DIRTY_MINOR_GC) {
            return false;
        }
    }
    true
}

/// The signal handling of a `RUNNING_SYS` schedule-in: at most
/// `SIG_HANDLE_REDS_MAX_PREFERED` reductions of signals when the process has Erlang work and
/// no dirty work, all its reductions otherwise.
// Port of erts/emulator/beam/erl_process.c:10319-10350 (erts_schedule:
// erts_proc_sig_handle_incoming with `sig_reds`, then `reds -= sig_reds`), OTP-29.1.1.
fn schedule_in_signals(c_p: &mut CP<'_>, state: &mut arinsal_term::PsFlg, reds: i32) -> i32 {
    use crate::psflg;
    // `sig_reds = reds`, limited to ERTS_SIG_HANDLE_REDS_MAX_PREFERED when the process has
    // Erlang work (`ERTS_PSFLG_ACTIVE`) and no dirty work, unless a BIF is flushing signals.
    // Port of erl_process.c:10334-10344, OTP-29.1.1.
    let mut sig_reds = if *state & (psflg::DIRTY_WORK | psflg::ACTIVE) == psflg::ACTIVE
        && crate::proc_create::raw::signal_flags(c_p.as_ptr()) & crate::receive::FS_FLUSHING_SIGS
            == 0
    {
        SIG_HANDLE_REDS_MAX_PREFERED
    } else {
        reds
    };
    let max_reds = sig_reds;
    crate::proc_create::raw::handle_incoming(c_p.as_ptr(), state, &mut sig_reds, max_reds, false);
    sig_reds
}
