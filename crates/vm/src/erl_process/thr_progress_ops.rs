// Port of erts/emulator/beam/erl_process.c, OTP-29.1.1.

use super::{
    CP, ERTS_PROC_LOCKS_ALL, ErtsProcLocks, ErtsSchedulerData, ErtsTracerRefs, Event, F_SENSITIVE,
    MainLock, ProcPtr, ProcRef, Process, Scheduler, erts_proc, sched_data_key, thr_progress,
};
use std::thread;
use std::time::Duration;

/// `func(later, data)` for every later op of every normal scheduler whose function is
/// `callback`. The caller blocks thread progress.
// Port of erts/emulator/beam/erl_process.c (erts_debug_later_op_foreach), OTP-29.1.1.
pub(crate) fn erts_debug_later_op_foreach(
    callback: fn(*mut ()),
    mut func: impl FnMut(u64, *mut ()),
) {
    assert!(
        arinsal_thr_progress::erts_thr_progress_is_blocking(),
        "Not blocking thread progress"
    );
    for esdp in sched_data_key::erts_normal_schedulers() {
        arinsal_thr_progress::raw::aux_work_later_ref(esdp.aux_work_data.later_cell())
            .debug_later_op_foreach(callback, &mut func);
    }
}

/// `esdp->current_process` of a normal scheduler, whose main lock the slice holds, or `None`
/// off a process. A process that blocks thread progress first releases that lock: a managed
/// thread waiting for it (`wait_for_locks` sleeps without a thread-progress wait) has to get
/// it to reach the progress point the block waits for.
// Port of the erts callers of erts_thr_progress_block running a process:
// beam_bif_load.c:467,713,857, bif.c:5056,5072,5096,5150, dist.c:5016,7175,
// erl_bif_info.c:2957,4456,5085,5375, erl_process.c:12122, erl_bif_trace.c:1089,3578,3711
// (`erts_proc_unlock(c_p, ERTS_PROC_LOCK_MAIN); erts_thr_progress_block();`), OTP-29.1.1.
pub(super) fn current_main_holder(esdp: &ErtsSchedulerData) -> Option<ProcPtr> {
    if esdp.sched_type.is_dirty() {
        return None;
    }
    esdp.current_process()
}

/// `erts_proc_unlock(c_p, ERTS_PROC_LOCK_MAIN)` of the main lock [`current_main_holder`]'s
/// slice holds without a guard.
pub(super) fn unlock_current_main(c_p: Option<&Process>) {
    if let Some(c_p) = c_p {
        MainLock::safelock_unlock(c_p.native_abi());
    }
}

/// `erts_proc_lock(c_p, ERTS_PROC_LOCK_MAIN)`: retake what [`unlock_current_main`] released.
pub(super) fn relock_current_main(c_p: Option<&Process>) {
    if let Some(c_p) = c_p {
        MainLock::safelock_relock(c_p.native_abi());
    }
}

/// Block thread progress for `duration` from this scheduler, the caller's main lock released
/// meanwhile.
// Port of erts/emulator/beam/erl_bif_info.c:5079-5091 (erts_debug:set_internal_state(block,
// Ms): unlock MAIN, erts_thr_progress_block, sleep, erts_thr_progress_unblock, lock MAIN),
// OTP-29.1.1.
pub fn erts_thr_progress_block_for(esdp: &ErtsSchedulerData, duration: Duration) {
    erts_thr_progress_block_with_main_released(esdp, || {
        if !duration.is_zero() {
            thread::sleep(duration);
        }
    });
}

/// Release the current process's MAIN lock throughout the thread progress block.
// Port of erts/emulator/beam/bif.c (system_flag_2, heap limits), OTP-29.1.1.
pub(crate) fn erts_thr_progress_block_with_main_released(
    esdp: &ErtsSchedulerData,
    op: impl FnOnce(),
) {
    let c_p = current_main_holder(esdp);
    unlock_current_main(c_p.as_ref().map(ProcPtr::process));
    thr_progress::erts_thr_progress_block();
    op();
    thr_progress::erts_thr_progress_unblock();
    relock_current_main(c_p.as_ref().map(ProcPtr::process));
}

/// Run `op` as the only thread: the caller's MAIN released, `current_process` cleared, and
/// thread progress blocked; then the reverse.
// Port of erts/emulator/beam/erl_bif_info.c:2956-2973 (system_info_1: info/procs/loaded/dist),
// OTP-29.1.1.
pub(crate) fn erts_info_dump_blocked(c_p: &mut CP<'_>, op: impl FnOnce()) {
    let esdp = sched_data_key::erts_get_scheduler_data_ref().expect("a BIF runs on a scheduler");
    let process = c_p.process();
    unlock_current_main(Some(process));
    esdp.set_current_process(None);
    thr_progress::erts_thr_progress_block();
    op();
    thr_progress::erts_thr_progress_unblock();
    relock_current_main(Some(process));
    esdp.set_current_process(Some(c_p.proc_ptr()));
}

/// Run `op` with thread progress blocked and the caller's main lock held: released before
/// the block and retaken once every other managed thread is blocked.
// Port of erts/emulator/beam/beam_bif_load.c:465-469 (finish_loading: unlock MAIN,
// erts_thr_progress_block, lock MAIN) and :516 (erts_thr_progress_unblock), OTP-29.1.1.
fn erts_thr_progress_block_during(esdp: &ErtsSchedulerData, op: &mut dyn FnMut()) {
    let c_p = current_main_holder(esdp);
    unlock_current_main(c_p.as_ref().map(ProcPtr::process));
    thr_progress::erts_thr_progress_block();
    relock_current_main(c_p.as_ref().map(ProcPtr::process));
    op();
    thr_progress::erts_thr_progress_unblock();
}

impl Process {
    /// `erts_proc_unlock(c_p, ERTS_PROC_LOCK_MAIN)` around a runtime callback.
    // Port of erts/emulator/beam/erl_process.c (erts_proc_exit_handle_monitor), OTP-29.1.1.
    pub fn erts_proc_unlock_main(&self) {
        unlock_current_main(Some(self));
    }

    /// Reacquire the process's MAIN lock after the callback returns.
    // Port of erts/emulator/beam/erl_process.c (erts_proc_exit_handle_monitor), OTP-29.1.1.
    pub fn erts_proc_lock_main(&self) {
        relock_current_main(Some(self));
    }
}

impl ErtsSchedulerData {
    /// Runs `op` with every other managed thread blocked (`erts_thr_progress_block`).
    // Port of erts/emulator/beam/erl_process.c (erts_sched_stat_modify), OTP-29.1.1.
    pub fn with_thread_progress_blocked(&self, op: impl FnOnce()) {
        let mut op = Some(op);
        erts_thr_progress_block_during(self, &mut || op.take().expect("operation runs once")());
    }
}

impl Scheduler {
    /// Run `op` between `erts_thr_progress_block` and `erts_thr_progress_unblock`. On a
    /// normal scheduler running a process (a BIF that reaches the scheduler through its
    /// handle) the process's main lock is released before the block and retaken after it,
    /// as every erts caller in a process does ([`current_main_holder`]).
    // Port of erts/emulator/beam/erl_thr_progress.c:1386,1441 and erl_bif_info.c:4454-4460
    // (unlock MAIN, erts_thr_progress_block, lock MAIN), OTP-29.1.1.
    pub fn with_thread_progress_blocked(&self, op: impl FnOnce()) {
        let c_p = sched_data_key::erts_get_scheduler_data(current_main_holder).flatten();
        unlock_current_main(c_p.as_ref().map(ProcPtr::process));
        thr_progress::erts_thr_progress_block();
        relock_current_main(c_p.as_ref().map(ProcPtr::process));
        op();
        thr_progress::erts_thr_progress_unblock();
    }
}

/// Apply a trace operation to the existing tracees with thread progress blocked.
// Port of erts/emulator/beam/erl_bif_trace.c:1100-1166 (trace), OTP-29.1.1.
pub fn erts_trace_existing(
    esdp: &ErtsSchedulerData,
    procs: bool,
    mut trace_process: impl FnMut(&ProcRef, ErtsProcLocks, &mut ErtsTracerRefs) -> bool,
    trace_ports_and_new: impl FnOnce() -> usize,
) -> usize {
    let c_p = current_main_holder(esdp);
    unlock_current_main(c_p.as_ref().map(ProcPtr::process));
    thr_progress::erts_thr_progress_block();
    let mut matches = 0;
    if procs {
        let table = erts_proc();
        crate::erl_process::proc_tab_with_slot_range(0, table.r.o.max(), |process| {
            let _main = process.lock_main();
            matches += usize::from(process.change_own_tracee(F_SENSITIVE, |refs| {
                trace_process(process, ERTS_PROC_LOCKS_ALL, refs)
            }));
        });
    }
    matches += trace_ports_and_new();
    thr_progress::erts_thr_progress_unblock();
    relock_current_main(c_p.as_ref().map(ProcPtr::process));
    matches
}

/// Reset sequential tracing for every process while thread progress is blocked.
// Port of erts/emulator/beam/bif.c (system_flag_2, am_reset_seq_trace), OTP-29.1.1.
pub fn erts_reset_seq_trace(
    esdp: &ErtsSchedulerData,
    mut reset: impl FnMut(&mut crate::CP<'_>),
    mut clear_private: impl FnMut(&mut crate::CP<'_>),
    mut clear_token: impl FnMut(std::ptr::NonNull<arinsal_term::message::SignalNode<Event>>),
) {
    let c_p = current_main_holder(esdp);
    unlock_current_main(c_p.as_ref().map(ProcPtr::process));
    thr_progress::erts_thr_progress_block();
    let table = erts_proc();
    crate::erl_process::proc_tab_with_slot_range(0, table.r.o.max(), |process| {
        let mut main = process.lock_main();
        reset(&mut CP::new(process, &mut main));
        process.erts_proc_sig_clear_seq_trace_tokens(
            || clear_private(&mut CP::new(process, &mut main)),
            &mut clear_token,
        );
    });
    thr_progress::erts_thr_progress_unblock();
    relock_current_main(c_p.as_ref().map(ProcPtr::process));
}
