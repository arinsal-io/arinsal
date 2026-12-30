// Port of erts/emulator/beam/erl_process.c, OTP-29.1.1.

use super::{
    CONTEXT_REDS_SYS, CP, DirtyKind, ERTS_POLL_NO_TIMEOUT, ERTS_SSI_FLG_SUSPENDED, Enqueue,
    ErtsSchedulerData, HeldMainLock, MsaccState, PendingSlot, Priority, ProcPtr, ProcRef, Process,
    PsFlg, SchedDataAddr, SchedulerType, Stolen, aux_work_tmo, balance, context_reds,
    dirty_run_queue, erl_process_psd, erl_time_sup, erts_aux_work_timeout_late_init, erts_check_io,
    erts_create_pollset_thread, erts_create_timer_wheel, erts_io_clear_nif_select_handles,
    erts_msacc_init_thread, erts_msacc_push_and_set_state, erts_port_task_outstanding_io_tasks,
    erts_proc_sig_send_pending, erts_sched_chk_cpu_bind_flag, erts_sched_init_check_cpu_bind,
    erts_sched_poll_enabled, erts_sched_set_wakeup_other_threshold,
    erts_sched_set_wakeup_other_type, erts_sched_wall_time_change, erts_time2reds, erts_tse_fetch,
    erts_tse_prepare_timed, erts_tse_return, erts_tse_wait, handle_aux_work, have_dirty_work,
    immigrate, need_dirty_sig_handling, poll_spin, port_ref, proc_ref, psflg, run_queue,
    runq_check_wakeup_other, sched_active, sched_data_key, sched_stat, sched_waiting, ssi,
    suspend_scheduler, thr_progress, timer, try_steal_task, twheel,
};
use arinsal_thr_progress::{ErtsCacheAligned, erts_cache_aligned};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::thread;
use std::time::Duration;

/// `function_calls` and `doing_sys_schedule`, neighbours in erl_process.c.
struct SysSchedule {
    /// `function_calls`: reductions since the last system-level check.
    function_calls: AtomicU32,
    /// `doing_sys_schedule`: one scheduler at a time owns the scheduler pollset.
    doing_sys_schedule: AtomicBool,
}
erts_cache_aligned! {
    static SYS_SCHEDULE: SysSchedule = SysSchedule {
        function_calls: AtomicU32::new(0),
        doing_sys_schedule: AtomicBool::new(false),
    };
}

// Port of erts/emulator/beam/erl_process.c:71-84 (ERTS_SCHED_SYS_SLEEP_SPINCOUNT_*,
// ERTS_SCHED_AUX_WORK_SLEEP_SPINCOUNT_FACT_*, ERTS_SCHED_TSE_SLEEP_SPINCOUNT_FACT), OTP-29.1.1.
const ERTS_SCHED_SYS_SLEEP_SPINCOUNT_VERY_LONG: i32 = 40;
const ERTS_SCHED_AUX_WORK_SLEEP_SPINCOUNT_FACT_VERY_LONG: i32 = 1000;
const ERTS_SCHED_SYS_SLEEP_SPINCOUNT_LONG: i32 = 20;
const ERTS_SCHED_AUX_WORK_SLEEP_SPINCOUNT_FACT_LONG: i32 = 1000;
const ERTS_SCHED_SYS_SLEEP_SPINCOUNT_MEDIUM: i32 = 10;
const ERTS_SCHED_AUX_WORK_SLEEP_SPINCOUNT_FACT_MEDIUM: i32 = 1000;
const ERTS_SCHED_SYS_SLEEP_SPINCOUNT_SHORT: i32 = 10;
const ERTS_SCHED_AUX_WORK_SLEEP_SPINCOUNT_FACT_SHORT: i32 = 0;
const ERTS_SCHED_SYS_SLEEP_SPINCOUNT_VERY_SHORT: i32 = 5;
const ERTS_SCHED_AUX_WORK_SLEEP_SPINCOUNT_FACT_VERY_SHORT: i32 = 0;
const ERTS_SCHED_SYS_SLEEP_SPINCOUNT_NONE: i32 = 0;
const ERTS_SCHED_AUX_WORK_SLEEP_SPINCOUNT_FACT_NONE: i32 = 0;
const ERTS_SCHED_TSE_SLEEP_SPINCOUNT_FACT: i32 = 1000;

/// `ErtsBusyWaitParams`: the spin counts of one scheduler type's sleep.
// Port of erts/emulator/beam/erl_process.c:161 (ErtsBusyWaitParams), OTP-29.1.1.
pub(super) struct ErtsBusyWaitParams {
    pub(super) aux_work: AtomicI32,
    pub(super) tse: AtomicI32,
}

impl ErtsBusyWaitParams {
    const fn new() -> Self {
        Self {
            aux_work: AtomicI32::new(0),
            tse: AtomicI32::new(0),
        }
    }
}

/// `sched_busy_wait_params[type]`, zero until `erts_early_init_scheduling` sets the defaults
/// and erl_start's `-sbwt*` switches override them, all before the scheduler threads start.
// Port of erts/emulator/beam/erl_process.c:166 (sched_busy_wait_params), OTP-29.1.1.
pub(super) static SCHED_BUSY_WAIT_PARAMS: [ErtsBusyWaitParams; 3] =
    [const { ErtsBusyWaitParams::new() }; 3];

/// `erts_early_init_scheduling(max_no_aux_work_threads)`: the aux-work timeout storage, then
/// each scheduler type's wakeup-other and busy-wait defaults. `early_init` calls it just before
/// `erts_alloc_init`.
// Port of erts/emulator/beam/erl_process.c:5796 (erts_early_init_scheduling), OTP-29.1.1.
pub(crate) fn erts_early_init_scheduling(max_no_aux_work_threads: usize) {
    aux_work_tmo::aux_work_timeout_early_init(max_no_aux_work_threads);
    for kind in [
        SchedulerType::Normal,
        SchedulerType::DirtyCpu,
        SchedulerType::DirtyIo,
    ] {
        erts_sched_set_wakeup_other_threshold(kind, "medium");
        erts_sched_set_wakeup_other_type(kind, "default");
        erts_sched_set_busy_wait_threshold(kind, "medium");
    }
    erts_sched_set_busy_wait_threshold(SchedulerType::DirtyCpu, "short");
    erts_sched_set_busy_wait_threshold(SchedulerType::DirtyIo, "short");
}

// Port of erts/emulator/beam/erl_process.c:168 (sched_get_busy_wait_params), OTP-29.1.1.
#[inline(always)]
fn sched_get_busy_wait_params(esdp: &ErtsSchedulerData) -> &'static ErtsBusyWaitParams {
    &SCHED_BUSY_WAIT_PARAMS[esdp.sched_type as usize]
}

/// `erts_sched_set_busy_wait_threshold(type, str)`: 0, or `EINVAL` for an unknown level.
// Port of erts/emulator/beam/erl_process.c:5852 (erts_sched_set_busy_wait_threshold), OTP-29.1.1.
pub(crate) fn erts_sched_set_busy_wait_threshold(kind: SchedulerType, arg: &str) -> i32 {
    let params = &SCHED_BUSY_WAIT_PARAMS[kind as usize];
    let (sys_sched, aux_work_fact) = match arg {
        "very_long" => (
            ERTS_SCHED_SYS_SLEEP_SPINCOUNT_VERY_LONG,
            ERTS_SCHED_AUX_WORK_SLEEP_SPINCOUNT_FACT_VERY_LONG,
        ),
        "long" => (
            ERTS_SCHED_SYS_SLEEP_SPINCOUNT_LONG,
            ERTS_SCHED_AUX_WORK_SLEEP_SPINCOUNT_FACT_LONG,
        ),
        "medium" => (
            ERTS_SCHED_SYS_SLEEP_SPINCOUNT_MEDIUM,
            ERTS_SCHED_AUX_WORK_SLEEP_SPINCOUNT_FACT_MEDIUM,
        ),
        "short" => (
            ERTS_SCHED_SYS_SLEEP_SPINCOUNT_SHORT,
            ERTS_SCHED_AUX_WORK_SLEEP_SPINCOUNT_FACT_SHORT,
        ),
        "very_short" => (
            ERTS_SCHED_SYS_SLEEP_SPINCOUNT_VERY_SHORT,
            ERTS_SCHED_AUX_WORK_SLEEP_SPINCOUNT_FACT_VERY_SHORT,
        ),
        "none" => (
            ERTS_SCHED_SYS_SLEEP_SPINCOUNT_NONE,
            ERTS_SCHED_AUX_WORK_SLEEP_SPINCOUNT_FACT_NONE,
        ),
        _ => return libc::EINVAL,
    };
    params.tse.store(
        sys_sched * ERTS_SCHED_TSE_SLEEP_SPINCOUNT_FACT,
        Ordering::Relaxed,
    );
    params
        .aux_work
        .store(sys_sched * aux_work_fact, Ordering::Relaxed);
    0
}

/// Port of erts/emulator/beam/erl_process.c:3392-3405 (prepare_for_sys_schedule,
/// try_set_sys_scheduling) and erl_port_task.h (erts_port_task_have_outstanding_io_tasks),
/// OTP-29.1.1: claim the scheduler pollset unless an I/O task already waits for a scheduler.
#[inline(always)]
fn prepare_for_sys_schedule() -> bool {
    if !erts_sched_poll_enabled() {
        return false;
    }
    let have_outstanding_io_tasks =
        || erts_port_task_outstanding_io_tasks().load(Ordering::Acquire) != 0;
    while !have_outstanding_io_tasks()
        && SYS_SCHEDULE
            .doing_sys_schedule
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    {
        if !have_outstanding_io_tasks() {
            return true;
        }
        clear_sys_scheduling();
    }
    false
}

fn clear_sys_scheduling() {
    SYS_SCHEDULE.function_calls.store(0, Ordering::Release);
    SYS_SCHEDULE
        .doing_sys_schedule
        .store(false, Ordering::SeqCst);
}

// Port of erts/emulator/beam/erl_process.c:352-390 (dirty_count, dirty_active), OTP-29.1.1.
pub(super) static DIRTY_COUNT: [ErtsCacheAligned<AtomicU32>; 2] =
    [const { ErtsCacheAligned::new(AtomicU32::new(0)) }; 2];

pub(super) fn dirty_active(kind: DirtyKind, add: i32) {
    let active = &DIRTY_COUNT[kind.index()];
    // The dirty run queue lock serializes changes to its active count.
    active.store(
        active.load(Ordering::Relaxed).wrapping_add_signed(add),
        Ordering::Relaxed,
    );
}

/// Execute the first port of this scheduler's run queue, if any.
///
/// Port of erts/emulator/beam/erl_port_task.c:1677 (erts_port_task_execute: pop_port,
/// re-enqueue and ERTS_PORT_REDUCTIONS_EXECUTED), OTP-29.1.1.
// Out of line, as erts_port_task_execute is in erts: erts_schedule's loop keeps only its own state live.
#[inline(never)]
fn execute_port(esdp: &ErtsSchedulerData, rq: &mut run_queue::RqHold<'_>) {
    let id = rq.run_queue().ix;
    let Some(port) = rq.locked().pop_port() else {
        return;
    };
    rq.unlock();
    // Port of erts/emulator/beam/erl_port_task.c:1704 (`*curr_port_pp = pp`), OTP-29.1.1.
    let pp = port_ref(&port);
    debug_assert!(esdp.current_port.get().is_null());
    esdp.current_port.set(pp.as_ptr().cast_const());
    let crate::drv::ports::PortExecution { active, reds } = pp.execute(id);
    // Port of erts/emulator/beam/erl_port_task.c:1881 (`*curr_port_pp = NULL`), OTP-29.1.1.
    debug_assert_eq!(esdp.current_port.get(), pp.as_ptr().cast_const());
    esdp.current_port.set(std::ptr::null());
    rq.lock();
    if active {
        if let Some(target) =
            balance::erts_check_emigration_need(rq.run_queue(), balance::PORT_PRIO_LEVEL)
        {
            pp.run_queue().set(target);
            rq.unlock();
            let mut destination = run_queue::erts_port_runq(&pp);
            destination.enqueue_port(port);
            let target = destination.run_queue();
            drop(destination);
            // Emigrate port; no need to notify ourselves about an increase in our own
            // run queue.
            target.erts_notify_inc_runq();
            rq.lock();
        } else {
            rq.locked().enqueue_port(port);
        }
    }
    let reds = reds.max(0);
    // Port of erts/emulator/beam/erl_port_task.c:1917 (`scheduler->reductions += reds`).
    esdp.add_reductions(reds as u64);
    let rq = rq.run_queue();
    rq.reductions_executed(balance::PORT_PRIO_LEVEL, reds);
    rq.add_wakeup_other_reds(reds as u32);
    esdp.add_check_time_reds(reds as u32);
}

/// The scheduler's monotonic time for this pass.
///
/// Port of erts/emulator/beam/erl_process.c (schedule: check_activities_to_run) and
/// erl_time_sup.c (erts_get_monotonic_time), OTP-29.1.1: the clock is read once check_time_reds
/// reaches ERTS_CHECK_TIME_REDS, the read resets check_time_reds and is kept in
/// last_monotonic_time, and every other consumer in the pass uses that cached time.
pub(super) fn scheduler_time(esdp: &ErtsSchedulerData, force: bool) -> u64 {
    if force || esdp.check_time_reds.get() >= CONTEXT_REDS_SYS {
        erl_time_sup::erts_get_monotonic_time(esdp)
    } else {
        esdp.last_monotonic_time.get()
    }
}

/// The timers of this scheduler at this pass: `erts_bump_timers` once the cached monotonic
/// time has reached the next timeout time, each timeout run as the wheel hands it over.
/// `before_bump` runs first (`erts_runq_unlock`).
// Port of erts/emulator/beam/erl_process.c:9803-9814 (schedule: one clock read per
// ERTS_CHECK_TIME_REDS reductions, erts_bump_timers only when the cached monotonic time
// has reached erts_next_timeout_time, with the run queue unlocked) and time.c:784
// (erts_bump_timers), OTP-29.1.1.
fn poll_timers_with(esdp: &ErtsSchedulerData, force: bool, before_bump: &mut dyn FnMut()) {
    let now = scheduler_time(esdp, force);
    if now < esdp.next_timeout_time() {
        return;
    }
    before_bump();
    bump_timers(esdp, now);
}

// Port of erts/emulator/beam/time.c (erts_bump_timers), OTP-29.1.1.
// Out of line, as erts_bump_timers is in erts: erts_schedule's loop keeps only its own state live.
#[inline(never)]
pub(super) fn bump_timers(esdp: &ErtsSchedulerData, now: u64) {
    esdp.timer_wheel()
        .expect("normal scheduler wheel")
        .bump_timers((now / 1_000_000) as i64);
}

fn poll_timers(esdp: &ErtsSchedulerData, force: bool) {
    poll_timers_with(esdp, force, &mut || {});
}

/// `unset_psflags` of schedule_out_process for the state word `a` it starts from: the running
/// bits of the scheduler type, and on a normal scheduler `ERTS_PSFLG_DIRTY_ACTIVE_SYS` when the
/// process has GC delayed or disabled (`p_flags`, read under the main lock): the dirty GC is
/// delayed until the next collection asks for it again.
// Port of erts/emulator/beam/erl_process.c:6744-6763 (schedule_out_process: unset_psflags),
// OTP-29.1.1.
fn schedule_out_unset_psflags(a: PsFlg, dirty_sched: bool, p_flags: arinsal_term::PFlags) -> PsFlg {
    use arinsal_term::pflags::{F_DELAY_GC, F_DISABLE_GC};
    if dirty_sched {
        psflg::DIRTY_RUNNING | psflg::DIRTY_RUNNING_SYS
    } else if a.intersects(psflg::DIRTY_ACTIVE_SYS) && p_flags.intersects(F_DELAY_GC | F_DISABLE_GC)
    {
        psflg::RUNNING | psflg::RUNNING_SYS | psflg::DIRTY_ACTIVE_SYS
    } else {
        psflg::RUNNING | psflg::RUNNING_SYS
    }
}

/// `erts_hibernate`: the running process waits, `ERTS_PSFLG_ACTIVE` cleared in its state word
/// `state`. The caller holds MSGQ, which every sender holds while it enqueues: a signal
/// enqueued after the last fetch finds the process inactive and schedules it
/// (erts_proc_notify_new_message).
// Port of erts/emulator/beam/beam_common.c:1588-1601 (erts_hibernate:
// `erts_atomic32_read_band_relb(&c_p->state, ~ERTS_PSFLG_ACTIVE)`), OTP-29.1.1.
pub fn erts_wait_clear_active(state: &arinsal_term::ErtsPsState) {
    state.read_band_relb(!psflg::ACTIVE);
}

/// Run one slice of a process on a dirty scheduler (no per-scheduler `Local`); its outcome is
/// in `p->state` for the next [`erts_schedule_dirty`].
// Port of erts/emulator/beam/beam_common.c:179 (erts_dirty_process_main: one dirty job),
// OTP-29.1.1.
fn run_slice(
    esdp: &ErtsSchedulerData,
    process: &ProcRef,
    held: HeldMainLock,
    start_time: Option<u64>,
) -> (HeldMainLock, u32) {
    let mut cell = process.resume_main(held);
    if process
        .proc_state()
        .read_nob()
        .intersects(psflg::DIRTY_RUNNING_SYS)
    {
        // beam_common.c:206: system tasks work on the saved registers with MAIN held.
        crate::process::executor_run::erts_execute_dirty_system_task(
            &mut CP::new(process, &mut cell),
            esdp,
        );
    } else {
        let mut c_p = CP::new(process, &mut cell);
        crate::process::schedule::copy_in_registers(&mut c_p, &esdp.registers);
        use crate::{erl_nfunc_sched as nfunc, proc_create::raw};
        raw::verify_dirty_gc_roots(
            c_p.as_ptr(),
            usize::from(raw::saved_arity(&c_p)),
            "dirty job entry",
        );
        // Port of beam_common.c:274-293 (erts_dirty_process_main), OTP-29.1.1.
        let i = raw::code_i(&c_p).addr();
        let op = nfunc::code_word(i);
        let codemfa = std::ptr::from_ref(
            &nfunc::nfunc_at(nfunc::i_beam_op_to_nfunc(i))
                .trampoline
                .info
                .mfa,
        );
        raw::set_current(&mut c_p, codemfa);
        let exiting;
        (cell, exiting) = if op == arinsal_term::OP_CALL_BIF_W {
            crate::natives::bif::erts_call_dirty_bif(esdp, process, cell, i)
        } else {
            debug_assert_eq!(op, arinsal_term::OP_CALL_NIF_WWW);
            crate::natives::erl_nif::erts_call_dirty_nif(esdp, process, cell, i)
        };
        if !exiting {
            let mut c_p = CP::new(process, &mut cell);
            crate::process::schedule::copy_out_registers(&mut c_p, &esdp.registers);
        }
    }
    // Port of erts/emulator/beam/beam_common.c:152-179 (do_dirty_schedule), OTP-29.1.1.
    let virtual_reds = esdp.virtual_reds();
    let calls = match start_time {
        Some(start) => {
            let now = erl_time_sup::erts_get_monotonic_time(esdp);
            (erts_time2reds(Duration::from_nanos(now - start)) + u64::from(virtual_reds))
                .min(i32::MAX as u64) as u32
        }
        None => virtual_reds + 1,
    };
    crate::erl_proc_sig_queue::handle::raw::erts_proc_sig_handle_pending_suspend(&mut CP::new(
        process, &mut cell,
    ));
    (cell.keep_locked(), calls)
}

/// The schedule-in half of `erts_schedule`: take MAIN of the selected process (beyond erts,
/// which takes STATUS too: docs/runtime/process-locks.md), set `p->scheduler_data`, emit the schedule-in
/// trace events and run the `ERTS_PSFLG_RUNNING_SYS` work (`process::schedule::schedule_in`). Returns
/// with the main lock held, which `process_main` keeps for the slice, and whether the
/// process executes; `false` (`goto sched_out_proc`) comes with the reductions the
/// schedule-in used in `calls`.
// Port of erts/emulator/beam/erl_process.c:10193-10450 (erts_schedule: MAIN|STATUS,
// `p->scheduler_data = esdp`, dirty admission, trace_schedule_in, the RUNNING_SYS
// signal handling and system tasks, the GC check, then `return p` with the main lock held),
// OTP-29.1.1.
fn schedule_in(
    esdp: &ErtsSchedulerData,
    process: &ProcRef,
    calls: &mut u32,
) -> (HeldMainLock, bool) {
    crate::msacc::erts_msacc_set_state(MsaccState::Emulator);
    let mut cell = process.lock_main();
    let length_limit =
        crate::proc_create::raw::schedule_in_long_msgq(&mut CP::new(process, &mut cell));
    let state = process.proc_state().read_nob();
    if !esdp.sched_type.is_dirty() {
        record_sched_stat(process, state, esdp.no);
    }
    let context_reds = if esdp.sched_type.is_dirty() {
        CONTEXT_REDS_SYS
    } else {
        context_reds()
    };
    let execute = {
        let mut c_p = CP::new(process, &mut cell);
        let can_execute = if let Some(kind) = esdp.dirty_kind() {
            dirty_schedule_in(kind, state)
        } else {
            c_p.process().scheduler_data().set_scheduler(Some(esdp));
            !state.intersects(psflg::DIRTY_WORK) || state.intersects(psflg::RUNNING_SYS)
        };
        if length_limit
            && c_p
                .heap()
                .abi
                .sig_qs
                .unfetched
                .load(std::sync::atomic::Ordering::Relaxed)
                != 0
        {
            // Beyond erts (docs/runtime/direct-signals.md).
            crate::erl_proc_sig_queue::give_back_unfetched(&mut c_p, &mut process.lock_msgq());
        }
        // Port of erts/emulator/beam/erl_process.c:10287-10293 (erts_schedule:
        // `if (ERTS_IS_P_TRACED(p)) trace_schedule_in(p, state)`), OTP-29.1.1.
        if c_p.process().erts_trace_flags() & !crate::trace::F_SENSITIVE != 0 {
            crate::process::schedule::trace_schedule_in(&c_p, state);
        }
        can_execute
            && crate::process::schedule::schedule_in(&mut c_p, esdp, state, context_reds, calls)
    };
    (cell.keep_locked(), execute)
}

// Port of erts/emulator/beam/erl_process.c:10246-10285 (erts_schedule), OTP-29.1.1.
// Normal system tasks take precedence. Dirty system work takes precedence over a native call.
pub(super) fn dirty_schedule_in(kind: DirtyKind, state: PsFlg) -> bool {
    match kind {
        DirtyKind::Io => {
            !state.intersects(
                psflg::SYS_TASKS | psflg::EXITING | psflg::DIRTY_ACTIVE_SYS | psflg::SUSPENDED,
            ) && state.intersects(psflg::DIRTY_IO_PROC)
        }
        DirtyKind::Cpu => {
            !state.intersects(psflg::SYS_TASKS | psflg::EXITING)
                && (state.intersects(psflg::DIRTY_ACTIVE_SYS)
                    || state & (psflg::DIRTY_CPU_PROC | psflg::SUSPENDED) == psflg::DIRTY_CPU_PROC)
        }
    }
}

/// The schedule-out of `c_p`, whose slice used `calls` reductions, that a normal and a dirty
/// `erts_schedule` share: `p->reds += actual_reds`, then trace_schedule_out of a traced
/// process. Process_main stored the slice's
/// state (`c_p->i`, `c_p->arity`, `c_p->fcalls`) before it called erts_schedule.
// Port of erts/emulator/beam/erl_process.c:9700-9718 (erts_schedule: `p->reds += actual_reds`
// through trace_schedule_out), OTP-29.1.1.
fn internal_sched_out_proc(c_p: &mut CP<'_>, actual_reds: u32) {
    crate::proc_create::raw::add_reds(c_p, u64::from(actual_reds));
    let state = c_p.process().proc_state().read_nob();
    let flags = c_p.process().erts_trace_flags();
    crate::proc_create::raw::sched_out_fetch_signals(c_p, state, flags);
    // Port of erts/emulator/beam/erl_process.c:9715-9718 (erts_schedule: `if
    // (ERTS_IS_P_TRACED_FL(p, F_TRACE_CALLS | F_TRACE_SCHED_EXIT | F_TRACE_SCHED |
    // F_TRACE_SCHED_PROCS)) trace_schedule_out(p, state)`), OTP-29.1.1.
    if crate::trace::is_traced_word(
        flags,
        crate::trace::CALL | crate::trace::EXITING | crate::trace::SCHED_PROCS,
    ) {
        crate::process::schedule::trace_schedule_out(c_p, state, flags);
    }
}

// Port of erts/emulator/beam/erl_process.c:9678-9694 (erts_schedule, both scheduler types),
// OTP-29.1.1. Polling gets the context-switch cost, as does esdp->reductions.
#[inline(always)]
fn sched_out_reductions(esdp: &ErtsSchedulerData, calls: u32) -> (u32, u32) {
    let actual = calls - esdp.take_virtual_reds();
    let reds = actual.max(CONTEXT_REDS_SYS / 10);
    esdp.duties.add_function_calls(reds);
    (reds, actual)
}

/// `fcalls = function_calls += reds` for the slices since the last round of duties; 0 with no
/// scheduler polling, which nobody then compares.
#[inline(always)]
fn charge_function_calls(esdp: &ErtsSchedulerData) -> u32 {
    let reds = esdp.duties.take_function_calls();
    if !erts_sched_poll_enabled() {
        return 0;
    }
    SYS_SCHEDULE
        .function_calls
        .fetch_add(reds, Ordering::AcqRel)
        .wrapping_add(reds)
}

/// The schedule-out half of `erts_schedule` of either scheduler type (`sched_out_proc:` up to the unlock) of
/// the process `p` that just ran, its main lock `held` since the slice, in erts order: the
/// reductions (`reds`, `actual_reds`, `function_calls`, `p->reds`), trace_schedule_out,
/// `esdp->reductions`, schedule_out_process (one `p->state` cmpxchg, then the run queue
/// selected by select_enqueue_run_queue, its own `rq` locked), ERTS_PROC_REDUCTIONS_EXECUTED,
/// `esdp->current_process = NULL`, `p->scheduler_data = NULL` (normal) and the main lock
/// released, then the dirty scheduler's run-queue reference given back unless the process
/// went back to its own dirty run queue. Returns with `rq` locked, as schedule_out_process does.
// Port of erts/emulator/beam/erl_process.c:9660-9790 (erts_schedule: `internal_sched_out_proc:`)
// and :6695-6865 (schedule_out_process), OTP-29.1.1.
fn sched_out_proc(
    esdp: &ErtsSchedulerData,
    previous: (ProcPtr, HeldMainLock),
    calls: u32,
    proxy: Option<ProcPtr>,
    rq: &mut run_queue::RqHold<'_>,
) {
    let is_normal_sched = !esdp.sched_type.is_dirty();
    let (proc_ptr, held) = previous;
    let p = &*proc_ptr;
    let mut cell = p.resume_main(held);
    let mut calls = calls;
    if proc_ref::raw::p_flags(p.ptr()).intersects(arinsal_term::pflags::F_DEMONITORED) {
        // Beyond erts (docs/runtime/direct-signals.md).
        let mut c_p = CP::new(p, &mut cell);
        calls += crate::erl_proc_sig_queue::collect_after_reply(&mut c_p, context_reds());
    }
    let (reds, actual) = sched_out_reductions(esdp, calls);
    let p_flags = {
        let mut c_p = CP::new(p, &mut cell);
        internal_sched_out_proc(&mut c_p, actual);
        proc_ref::raw::p_flags(p.ptr())
    };
    super::wake_affinity::record_run(p, is_normal_sched, actual);
    // Beyond erts (docs/runtime/process-locks.md), which takes STATUS and TRACE around every
    // schedule-out: the transition is one cmpxchg of `p->state`, and STATUS only keeps the
    // runnable-process profile messages in order (erl_process.c:6811).
    if p.has_trace_messages() {
        super::erl_trace::schedule_flush_trace_messages(p, true);
    }
    let profiled = crate::natives::misc::profile_runnable_procs();
    let status = profiled.then(|| p.lock_status());
    // erl_process.c:9739 (`esdp->reductions += reds`).
    esdp.add_reductions(u64::from(reds));
    // erl_process.c:9744 (schedule_out_process "returns with rq locked", the process enqueued
    // on it). The lock covers the enqueue of the slice that just ended up to the dequeue, so a
    // thief (trylock EBUSY) cannot take the process between the two.
    // erl_process.c:9737 (`state = erts_atomic32_read_nob(&p->state)`), passed on to
    // schedule_out_process, which returns the word it stored.
    let state = p.proc_state().read_nob();
    let (own, state) = schedule_out_process(esdp, p, state, p_flags, profiled, proxy);
    rq.lock();
    // erl_process.c:6826/6851/6859 (`return !is_normal_sched`, but 0 when enqueued on the
    // same dirty run queue, which takes over the reference).
    let dec_refc = !is_normal_sched && own.is_none();
    if let Some((prio, sched_p)) = own {
        rq.locked().enqueue_process(prio, sched_p);
    }
    // erl_process.c:9748 (ERTS_PROC_REDUCTIONS_EXECUTED(esdp, rq, usr_prio, reds,
    // actual_reds), erl_process.h:529).
    esdp.erts_proc_reductions_executed(psflg::usr_prio(state) as usize, reds, actual);
    // erl_process.c:9753-9761 (`esdp->current_process = NULL; p->scheduler_data = NULL;
    // erts_proc_unlock(p, ERTS_PROC_LOCK_MAIN|...)`).
    esdp.set_current_process(None);
    if is_normal_sched {
        let c_p = CP::new(p, &mut cell);
        c_p.process().scheduler_data().set_scheduler(None);
    }
    drop(status);
    drop(cell);
    if need_dirty_sig_handling(state) {
        rq.unlock();
        let priority = Priority::from_index(psflg::act_prio(state) as u8);
        p.erts_ensure_dirty_proc_signals_handled(state, Some(priority), 0);
        rq.lock();
    }
    // erl_process.c:9770 (ERTS_MSACC_SET_STATE_CACHED(ERTS_MSACC_STATE_OTHER) after the unlock).
    crate::msacc::erts_msacc_set_state(MsaccState::Other);
    // erl_process.c:9775-9780 (`if (state & ERTS_PSFLG_FREE) esdp->free_process = NULL`), under
    // the `rq` lock erts_process_status reads it with.
    if is_normal_sched && state.intersects(psflg::FREE) {
        debug_assert_eq!(
            esdp.free_process().map(ProcPtr::as_non_null),
            Some(p.ptr().as_non_null())
        );
        esdp.set_free_process(None);
    }
    // erl_process.c:9782-9785 (`if (dec_refc) erts_proc_dec_refc_free_func(p, unlock_lock_rq,
    // rq)`): the reference the dirty run queue entry carried (erl_process.c:6846/6886).
    if dec_refc {
        proc_ptr.adopt_dirty_runq_refc().dec_refc_free_func(rq);
    }
    // erl_process.c:9788-9789 (`ASSERT(!esdp->free_process); ASSERT(!esdp->current_process)`).
    debug_assert!(esdp.free_process().is_none());
    debug_assert!(esdp.current_process().is_none());
}

/// schedule_out_process of either scheduler type for the process `p` it ran (`p_flags` read
/// under the main lock): the state transition `p->state` asks for, then the run queue
/// select_enqueue_run_queue picks. Returns the entry (`prio`, `sched_p`) for this scheduler's own run
/// queue, which the caller enqueues with it locked; an entry for another run queue (bound elsewhere,
/// emigrating, or dirty) is enqueued here. A process left inactive in no run queue reports
/// `inactive` to the runnable-process profiler (`profiled`, ERTS_PROC_LOCK_STATUS held).
// Port of erts/emulator/beam/erl_process.c:6695-6865 (schedule_out_process)
// and :6600-6680 (select_enqueue_run_queue), OTP-29.1.1. `state` is the caller's read of
// `p->state` (`*statep`); the word stored is returned with the entry.
fn schedule_out_process(
    esdp: &ErtsSchedulerData,
    p: &ProcRef,
    state: arinsal_term::PsFlg,
    p_flags: arinsal_term::PFlags,
    profiled: bool,
    mut proxy: Option<ProcPtr>,
) -> (Option<(usize, ProcPtr)>, PsFlg) {
    let unset = schedule_out_unset_psflags(state, esdp.sched_type.is_dirty(), p_flags);
    let (state, enqueue, dirty) = p.run_state().schedule_out_process(state, unset);
    let prio = psflg::act_prio(state) as usize;
    // erl_process.c:6640-6656: finish reserving the queue bit in xstate.
    let runq = match dirty {
        Some(kind) if p.fin_dirty_enq_s_change(enqueue == Enqueue::Real, prio, kind) => {
            Some(dirty_run_queue(kind))
        }
        Some(_) => None,
        None if enqueue != Enqueue::Not => {
            // Beyond erts: the optimizing tier's hotness sample, taken where a normal scheduler
            // puts a process that left its slice runnable back in a run queue, so waits and exits
            // cost nothing. A process continuing its exit is no position: erts leaves its `current`
            // at `&p->u.initial` (erl_create_process) or its last yield.
            if !state.intersects(psflg::EXITING)
                && let Some(ring) = esdp.tier2_samples.as_deref()
            {
                crate::beamasm_integration::tier2::erts_tier2_sample(
                    esdp,
                    ring,
                    proc_ref::raw::current(p),
                );
            }
            Some(p.select_enqueue_run_queue(prio))
        }
        None => None,
    };
    if let Some(runq) = runq {
        let process = p.ptr();
        let sched_p = if enqueue == Enqueue::Proxy {
            run_queue::make_proxy_proc(proxy.take(), process, prio)
        } else {
            process
        };
        if let Some(proxy) = proxy {
            run_queue::free_proxy_proc(proxy);
        }
        if std::ptr::eq(runq, esdp.runq()) {
            (Some((prio, sched_p)), state)
        } else {
            // erl_process.c:6836: a different dirty queue needs its own reference.
            if dirty.is_some() {
                std::mem::forget(process.inc_refc());
            }
            runq.enqueue_process(prio, sched_p);
            if dirty.is_some() {
                runq.wake_dirty_scheduler();
            } else {
                runq.wake_scheduler();
            }
            (None, state)
        }
    } else {
        if profiled
            && !state.intersects(psflg::ACTIVE_SYS | psflg::DIRTY_ACTIVE_SYS)
            && (!state.intersects(psflg::ACTIVE) || state.intersects(psflg::SUSPENDED))
        {
            p.profile_runnable_proc(false);
        }
        if let Some(proxy) = proxy {
            run_queue::free_proxy_proc(proxy);
        }
        (None, state)
    }
}

/// Claim the dequeued or stolen process using the selected priority and state.
/// A selected proxy remains available to schedule-out during this scheduler call.
// Port of erts/emulator/beam/erl_process.c:10046-10165 (erts_schedule: execute_process;
// clear_proc_dirty_queue_bit on a dirty scheduler, then the psflg_band_mask transition, which
// sets ERTS_PSFLG_DIRTY_RUNNING for a dirty scheduler), OTP-29.1.1.
#[inline]
fn execute_process(
    p: ProcPtr,
    mut state: arinsal_term::PsFlg,
    dirty: Option<DirtyKind>,
    proxy: &mut Option<ProcPtr>,
    rq: &mut run_queue::RqHold<'_>,
) -> Option<ProcPtr> {
    let prio = psflg::prq_prio(state) as usize;
    let mut band_mask = !PsFlg::EMPTY;
    if dirty.is_none() {
        band_mask &= !psflg::in_prq(prio as u32);
    }
    let real = if !state.intersects(psflg::PROXY) {
        band_mask &= !psflg::IN_RUNQ;
        p
    } else {
        *proxy = Some(p);
        let real = p.proxy_real_proc();
        state = real.state_word().read_nob();
        real
    };
    if let Some(kind) = dirty {
        real.clear_dirty_queue_bit(prio, kind);
    }
    let (runs, state) = real.run_state().claim(state, band_mask, dirty);
    if runs {
        return Some(real);
    }
    // Port of erts/emulator/beam/erl_process.c:10142-10154 (erts_schedule: an inactive free
    // process reached by its own entry, not a proxy: erts_proc_dec_refc of the reference
    // erts_continue_exit_process took because the entry was still queued), OTP-29.1.1.
    if let Some(proxy) = proxy.take() {
        run_queue::free_proxy_proc(proxy);
    } else if state & (psflg::ACTIVE | psflg::FREE) == psflg::FREE {
        debug_assert!(state.intersects(psflg::IN_RUNQ));
        drop(real.adopt_exit_refc());
    }
    // Port of erts/emulator/beam/erl_process.c:10155-10167 (erts_schedule: a process that
    // does not run, with signals in its outer queue and a message-queue-length monitor or
    // receive trace, fetches them under MAIN|MSGQ with the run queue unlocked), OTP-29.1.1.
    if state.intersects(psflg::MSG_SIG_IN_Q) {
        rq.unlock();
        crate::proc_create::raw::execute_process_fetch_signals(&real);
        rq.lock();
    }
    if dirty.is_some() {
        drop(real.adopt_dirty_runq_refc());
    }
    None
}

/// Update the process's last scheduler and record its selection when statistics are enabled.
// Port of erts/emulator/beam/erl_process.c:10208-10224 (schedule), OTP-29.1.1.
fn record_sched_stat(process: &Process, state: arinsal_term::PsFlg, scheduler_id: usize) {
    use erl_process_psd::ERTS_PSD_SCHED_ID;

    if !sched_stat::enabled() {
        return;
    }
    let _status = process.lock_status();
    if let Some(psd) = process.erts_psd(ERTS_PSD_SCHED_ID) {
        let previous_scheduler =
            crate::proc_create::raw::erts_psd_set_word(psd, ERTS_PSD_SCHED_ID, scheduler_id);
        sched_stat::record_execution(
            psflg::usr_prio(state) as usize,
            previous_scheduler != 0 && previous_scheduler != scheduler_id,
        );
    }
}

/// `erts_break_requested` (sys.c): set by the signal dispatcher on SIGINT, handled by the
/// standard aux thread.
static ERTS_BREAK_REQUESTED: AtomicU32 = AtomicU32::new(0);

/// `ERTS_BREAK_REQUESTED`.
// Port of erts/emulator/beam/sys.h:577 (ERTS_BREAK_REQUESTED), OTP-29.1.1.
pub fn erts_break_requested() -> bool {
    ERTS_BREAK_REQUESTED.load(Ordering::Relaxed) != 0
}

/// `ERTS_SET_BREAK_REQUESTED` / `ERTS_UNSET_BREAK_REQUESTED`.
// Port of erts/emulator/sys/unix/sys.c:125-128, OTP-29.1.1.
pub fn erts_set_break_requested(requested: bool) {
    ERTS_BREAK_REQUESTED.store(u32::from(requested), Ordering::Relaxed);
}

/// Wake the standard aux thread.
// Port of erts/emulator/beam/erl_process.c (erts_aux_thread_poke), OTP-29.1.1.
pub fn erts_aux_thread_poke() {
    if let Some(ssi) = ssi::aligned_sched_sleep_info().first() {
        ssi::erts_sched_poke(ssi);
    }
}

/// The timers, the balance of the run queues and the processes to take over from another one.
/// Entered and left with `rq` locked; returns whether there may be more to take over.
// Port of erts/emulator/beam/erl_process.c:9803-9822 (erts_schedule: check_activities_to_run),
// OTP-29.1.1.
fn check_timers_and_balance(esdp: &ErtsSchedulerData, rq: &mut run_queue::RqHold<'_>) -> bool {
    // Beyond erts: before the timers are looked at and progress is reported.
    esdp.unread_deadlines.settle(esdp);
    // Port of erts/emulator/beam/erl_process.c:9803 (check_time_reds) and erl_time_sup.c
    // (erts_get_monotonic_time resets check_time_reds), OTP-29.1.1: a busy scheduler reads the
    // clock once per ERTS_CHECK_TIME_REDS reductions. erts_bump_timers runs with the run queue
    // unlocked, and only once a timer is due.
    poll_timers_with(esdp, false, &mut || rq.unlock());
    rq.lock();
    let own_rq = esdp.runq();
    if own_rq.check_balance_reds.load(Ordering::Relaxed) <= 0 {
        // It unlocks rq only when it does the check.
        balance::check_balance(rq);
    }
    let path = balance::migration_path_managed(own_rq.ix);
    if path.flags & balance::IMMIGRATE_QMASK == 0 {
        return false;
    }
    immigrate(rq, path);
    // One process of a priority at each pass, as long as the path stands.
    true
}

/// Thread progress and auxiliary work. Leader work can block for thread progress; it and the
/// auxiliary work share one interval with `rq` unlocked, and the flags of the latter are read
/// before either runs. Returns whether auxiliary work is left that can continue at once.
// Port of erts/emulator/beam/erl_process.c:9857-9866 (erts_schedule), OTP-29.1.1.
fn report_progress_and_do_aux_work(
    esdp: &ErtsSchedulerData,
    rq: &mut run_queue::RqHold<'_>,
) -> bool {
    // Before the auxiliary work, which runs an operation that has its progress.
    esdp.duties.see_progress(thr_progress::has_reached_value);
    let managed_thread = &esdp.thr_progress_data;
    let leader_update = thr_progress::erts_thr_progress_update(managed_thread);
    let aux_work = esdp.ssi.aux_work.load(Ordering::Acquire);
    let aux_work_due = esdp.aux_work_is_due(aux_work);
    if !leader_update && !aux_work_due {
        return false;
    }
    rq.unlock();
    if leader_update {
        thr_progress::erts_thr_progress_leader_update(managed_thread);
    }
    let unfinished = aux_work_due && esdp.handle_due_aux_work(aux_work);
    rq.lock();
    unfinished
}

/// Poll for I/O, without waiting for any, and look at the timers, with `rq` unlocked meanwhile.
// Port of erts/emulator/beam/erl_process.c:9953-9968 (erts_schedule: `sys_schedule`),
// OTP-29.1.1.
#[cold]
fn sys_schedule(esdp: &ErtsSchedulerData, rq: &mut run_queue::RqHold<'_>) {
    // ERTS_MSACC_PUSH_STATE_CACHED_M() before the unlock, then
    // ERTS_MSACC_SET_STATE_CACHED_M(ERTS_MSACC_STATE_CHECK_IO) and ERTS_MSACC_POP_STATE_M()
    // around erts_check_io.
    let msacc = crate::msacc::erts_msacc_push_state();
    rq.unlock();
    crate::msacc::erts_msacc_set_state(MsaccState::CheckIo);
    erts_check_io(
        esdp.ssi.poll_thread().expect("scheduler poll thread"),
        ERTS_POLL_NO_TIMEOUT,
        false,
    );
    drop(msacc);
    poll_timers(esdp, true);
    rq.lock();
}

/// `erts_schedule(esdp, p, calls)`: the schedule-out of `p` (the process that ran last, its main
/// lock held, `calls` its reductions; `sched_out_proc:`), then `check_activities_to_run` (timers,
/// balance, CPU binding, aux work, ports, the dequeue, the schedule-in). Every path without a
/// process to run, and a schedule-in that ended in `goto sched_out_proc`, continues the loop; it
/// returns the process selected with its main lock held.
// Port of erts/emulator/beam/erl_process.c:9607-10450 (erts_schedule, with the label
// `check_activities_to_run` as the loop head and :9853-9866 continue_check_activities_to_run:
// ERTS_RUNQ_FLG_CHK_CPU_BIND -> erts_sched_check_cpu_bind), OTP-29.1.1.
fn erts_schedule(
    esdp: &ErtsSchedulerData,
    mut p: Option<(ProcPtr, HeldMainLock)>,
    mut calls: u32,
) -> (ProcPtr, HeldMainLock) {
    // erl_process.c:9645/9657 (`is_normal_sched = !esdp`): the C ABI caller (process_main) is
    // a normal scheduler, erts_dirty_process_main passes its own `esdp`.
    let is_normal_sched = !esdp.sched_type.is_dirty();
    // erl_process.c:10055-10067 (execute_process: `if (!is_normal_sched)
    // clear_proc_dirty_queue_bit(p, rq, qbit)`): the dirty run queue this scheduler serves.
    let dirty_kind = esdp.dirty_kind();
    // erl_process.c:9640 (`rq = erts_get_runq_current(esdp)`): this scheduler's run queue,
    // its counters and flags, found once.
    let own_rq = esdp.runq();
    // erl_process.c:9612 (`int fcalls = 0`): the function_calls total the schedule-out reads,
    // checked by every pass of this call.
    let mut fcalls = 0;
    let mut proxy = None;
    // Port of erts/emulator/beam/erl_process.c:9666-9668 (erts_schedule: `if
    // (esdp->pending_signal.sig) erts_proc_sig_send_pending(p, esdp)` once, at entry, with only
    // the main lock of `p` held), OTP-29.1.1: the send may look the receiver up, which needs this
    // scheduler's local state, not yet borrowed here. `goto sched_out_proc` does not send again.
    if is_normal_sched
        && let Some((process, _)) = &p
        && esdp.pending_signal.to.get() != PendingSlot::NO_TARGET
    {
        erts_proc_sig_send_pending(process, esdp);
    }
    // erts_schedule keeps rq->mtx across the jump from scheduler_wait back
    // to check_activities_to_run, until a path explicitly releases it.
    let mut rq = run_queue::RqHold::new(own_rq);
    'check_activities_to_run: loop {
        // The schedule-out half of the slice that just ran comes first; every `None` below
        // happens after it.
        match p.take() {
            Some(previous) => {
                sched_out_proc(esdp, previous, calls, proxy.take(), &mut rq);
            }
            // erts_schedule(NULL, ...) and scheduler_wait both continue with rq locked.
            None => rq.lock(),
        }
        calls = 0;
        // Beyond erts (docs/runtime/scheduler-duties.md), which sees to them at every pass. So
        // does this scheduler while a thread asks all of them to stand still: the request is
        // answered at the first switch, not after the reductions of a round.
        let duties = esdp.duties.are_due(esdp.reductions.load(Ordering::Relaxed))
            || thr_progress::erts_thr_progress_block_requested();
        let mut unfinished = false;
        if duties {
            fcalls = charge_function_calls(esdp);
        }
        if duties && is_normal_sched {
            unfinished = check_timers_and_balance(esdp, &mut rq);
        }
        // erl_process.c:9833 (`continue_check_activities_to_run:`): the label the sys-schedule,
        // steal and suspend paths return to, past the timers and the balance check.
        'continue_check_activities_to_run: loop {
            // Port of erts/emulator/beam/erl_process.c:9841-9854 (continue_check_activities_to_run:
            // ERTS_RUNQ_FLG_SUSPENDED or ERTS_RUNQ_FLG_MSB_EXEC → unset EXEC, suspend_scheduler,
            // set EXEC; ERTS_RUNQ_FLG_CHK_CPU_BIND → unset it, erts_sched_check_cpu_bind),
            // OTP-29.1.1. Under blocked multi-scheduling scheduler 1 passes here on every pass;
            // msb_scheduler_type_switch keeps it running unless dirty work takes over.
            // Port of erts/emulator/beam/erl_process.c:9829-9833 (`if (!is_normal_sched)`: a
            // dirty scheduler with ERTS_SSI_FLG_SUSPENDED or ERTS_SSI_FLG_MSB_EXEC goes to
            // suspend_scheduler), OTP-29.1.1.
            if !is_normal_sched {
                if esdp.ssi.flags.load(Ordering::Acquire)
                    & (ERTS_SSI_FLG_SUSPENDED | ssi::ERTS_SSI_FLG_MSB_EXEC)
                    != 0
                {
                    suspend_scheduler(esdp, &mut rq);
                }
            } else {
                let mut flags = own_rq.flags.load(Ordering::Acquire);
                if flags
                    & (balance::FLG_CHK_CPU_BIND | balance::FLG_SUSPENDED | balance::FLG_MSB_EXEC)
                    != 0
                {
                    if flags & (balance::FLG_SUSPENDED | balance::FLG_MSB_EXEC) != 0 {
                        own_rq.set_executing(false);
                        suspend_scheduler(esdp, &mut rq);
                        flags = own_rq.set_executing(true);
                        esdp.duties.set_due();
                        // This pass looked at the timers before the suspension.
                        unfinished = true;
                    }
                    if flags & balance::FLG_CHK_CPU_BIND != 0 {
                        erts_sched_chk_cpu_bind_flag(esdp, &mut rq);
                    }
                }
                if duties {
                    unfinished |= report_progress_and_do_aux_work(esdp, &mut rq);
                    if !unfinished {
                        esdp.duties.done(esdp.reductions.load(Ordering::Relaxed));
                    }
                }
            }
            // Port of erts/emulator/beam/erl_process.c:9871-9879 (`if (!is_normal_sched &
            // !!(flags & ERTS_RUNQ_FLG_HALTING))`: wait for the emulator to terminate),
            // OTP-29.1.1.
            if !is_normal_sched && own_rq.flags.load(Ordering::Relaxed) & balance::FLG_HALTING != 0
            {
                rq.unlock();
                loop {
                    thread::sleep(Duration::from_secs(1000));
                }
            }
            // erl_process.c:9871 (`flags = ERTS_RUNQ_FLGS_GET_NOB(rq)`) and :9881
            // (`runq_got_work_to_execute_flags(flags)`).
            let process = 'item: {
                'activities: {
                    if !own_rq.has_runnable_work() {
                        // Port of erts/emulator/beam/erl_process.c:9881-9942 (prepare for scheduler
                        // wait: wakeup_other cleared, suspended → back to the flags, INACTIVE →
                        // empty_runq, otherwise try_steal_task, the suspend check after it, then
                        // scheduler_wait), OTP-29.1.1.
                        rq.locked().reset_wakeup_other();
                        let flags = own_rq.flags.load(Ordering::Acquire);
                        if flags & balance::FLG_SUSPENDED != 0 {
                            continue 'continue_check_activities_to_run;
                        }
                        if flags & balance::FLG_INACTIVE != 0 {
                            own_rq.empty_runq();
                        } else if !is_normal_sched {
                            // erl_process.c:9893-9900 (dirty scheduler: "Go suspend..." with
                            // SUSPENDED or MSB_EXEC in the ssi flags, else empty_runq).
                            if esdp.ssi.flags.load(Ordering::Acquire)
                                & (ERTS_SSI_FLG_SUSPENDED | ssi::ERTS_SSI_FLG_MSB_EXEC)
                                != 0
                            {
                                continue 'continue_check_activities_to_run;
                            }
                            own_rq.empty_runq();
                        } else {
                            // Port of erts/emulator/beam/erl_process.c:9906-9914 (try_steal_task
                            // enters and returns with `rq` locked), OTP-29.1.1.
                            match try_steal_task(&mut rq) {
                                Some(Stolen::Process(found)) => {
                                    let state = found.state_word().read_acqb();
                                    if let Some(process) = execute_process(
                                        found, state, dirty_kind, &mut proxy, &mut rq,
                                    ) {
                                        break 'item process;
                                    }
                                    break 'activities;
                                }
                                Some(Stolen::Work) => {
                                    continue 'continue_check_activities_to_run;
                                }
                                None => {}
                            }
                            // Port of erts/emulator/beam/erl_process.c:9915-9930 (the suspend check
                            // after try_steal_task: suspended, or blocked multi-scheduling with dirty
                            // work and no halt; non_empty_runq, then "Go suspend..."), OTP-29.1.1.
                            let flags = own_rq.flags.load(Ordering::Acquire);
                            if flags & balance::FLG_SUSPENDED != 0
                                || (flags & (balance::FLG_HALTING | balance::FLG_MSB_EXEC)
                                    == balance::FLG_MSB_EXEC
                                    && have_dirty_work())
                            {
                                own_rq.non_empty_runq();
                                continue 'continue_check_activities_to_run;
                            }
                        }
                        // Port of erts/emulator/beam/erl_process.c:9938-9943 (erts_schedule), OTP-29.1.1.
                        own_rq.set_executing(false);
                        scheduler_wait(esdp, &mut fcalls, &mut rq);
                        own_rq.set_executing(true);
                        own_rq.non_empty_runq();
                        esdp.duties.set_due();
                        continue 'check_activities_to_run;
                    }
                    // Whoever queued the first entry marked the queue non-empty under this lock
                    // (erts_add_runq_len, erts_schedule_misc_op), and only this scheduler clears
                    // the mark, under the same lock and without work. A halting queue does not
                    // count its processes as work.
                    debug_assert_ne!(
                        own_rq.flags.load(Ordering::Relaxed)
                            & (balance::FLG_NONEMPTY | balance::FLG_HALTING),
                        0,
                        "run queue {} has work and is marked empty",
                        own_rq.ix
                    );
                    // Port of erts/emulator/beam/erl_process.c:9946-9949 (`is_normal_sched && fcalls >
                    // (2 * context_reds) && prepare_for_sys_schedule(esdp)`), OTP-29.1.1.
                    if is_normal_sched && fcalls > 2 * context_reds() && prepare_for_sys_schedule()
                    {
                        sys_schedule(esdp, &mut rq);
                        fcalls = 0;
                        clear_sys_scheduling();
                        continue 'continue_check_activities_to_run;
                    }
                    // Port of erts/emulator/beam/erl_process.c:9973-9974 (`if (flags &
                    // ERTS_RUNQ_FLG_MISC_OP) exec_misc_ops(rq)`), OTP-29.1.1.
                    if own_rq.misc_ops_pending() {
                        let ops = rq.locked().detach_misc_ops(run_queue::ERTS_MAX_MISC_OPS);
                        if ops.is_some() {
                            rq.unlock();
                            run_queue::raw::execute_misc_ops(ops);
                            rq.lock();
                        }
                    }
                    // Hold the run-queue lock across the wakeup check. A scheduler woken here
                    // must not steal the process this scheduler is about to run.
                    // Port of erts/emulator/beam/erl_process.c:9976 (`runq_get_wakeup_other_params(rq)
                    // ->check(rq, flags)`), OTP-29.1.1.
                    if duties {
                        let passes = match is_normal_sched {
                            true => esdp.duties.take_switches(own_rq.context_switches()).max(1),
                            // Its queue is shared, and every pass has its duties.
                            false => 1,
                        };
                        runq_check_wakeup_other(own_rq, passes as i32);
                    }
                    // Port of erts/emulator/beam/erl_process.c:9977-9986 (find a new port to run:
                    // `if (flags & PORT_BIT) { erts_port_task_execute(rq, ...); if (flags &
                    // ERTS_RUNQ_FLG_HALTING) goto check_activities_to_run; }`), OTP-29.1.1. Port
                    // execution releases the run queue, so another scheduler can steal a port while
                    // this one is inside erts_port_task_execute.
                    let flags = own_rq.flags.load(Ordering::Relaxed);
                    if flags & balance::PORT_BIT != 0 {
                        execute_port(esdp, &mut rq);
                        if flags & balance::FLG_HALTING != 0 {
                            continue 'check_activities_to_run;
                        }
                    }
                }
                // Port of erts/emulator/beam/erl_process.c:9988-10020 (pick_next_process), OTP-29.1.1:
                // one list per priority; bound processes sit in it like any other. A stale entry
                // is dropped and `goto pick_next_process` with rq still locked (:10046-10170,
                // execute_process); no process at all is `goto check_activities_to_run` (:10014).
                let mut state = PsFlg::EMPTY;
                loop {
                    let Some(found) = rq.locked().pick_next_process(&mut state) else {
                        continue 'check_activities_to_run;
                    };
                    if let Some(process) =
                        execute_process(found, state, dirty_kind, &mut proxy, &mut rq)
                    {
                        break 'item process;
                    }
                }
            };
            own_rq.inc_context_switches();
            debug_assert!(esdp.free_process().is_none());
            esdp.set_current_process(Some(process));
            // The chosen process is off the run queue. Release the lock for the slice so another
            // scheduler can steal work that is still queued (erts_runq_unlock after
            // execute_process).
            rq.unlock();
            let mut in_calls = 0;
            let (held, execute) = schedule_in(esdp, &process, &mut in_calls);
            if execute {
                if let Some(proxy) = proxy.take() {
                    run_queue::free_proxy_proc(proxy);
                }
                return (process, held);
            }
            // erl_process.c:10370-10427 (`goto sched_out_proc`): the schedule-in work used the
            // process's reductions or left it dirty work; it is scheduled out without running.
            calls = in_calls;
            p = Some((process, held));
            continue 'check_activities_to_run;
        }
    }
}

/// `Process *erts_schedule(ErtsSchedulerData *esdp, Process *p, int calls)` as the generated
/// `process_main` calls it: `esdp` is NULL (a normal scheduler, found with
/// `erts_get_scheduler_data()`), `p` the process whose slice just ended with its main lock
/// held (NULL in the first call), `scheduler_data` the `p->scheduler_data` the caller read
/// (`None` with `p` NULL), `calls` its reductions. Returns the next process with its main
/// lock held; never NULL.
// Port of erts/emulator/beam/erl_process.c:9607-9660 (erts_schedule: `is_normal_sched =
// !esdp`, `esdp = p->scheduler_data` or erts_get_scheduler_data(), `ASSERT(esdp->current_process
// == p)`), OTP-29.1.1.
pub fn erts_schedule_c_abi(
    p: *mut crate::Process,
    scheduler_data: Option<SchedDataAddr>,
    calls: i32,
) -> *mut crate::Process {
    let schedule = |esdp: &ErtsSchedulerData| {
        let previous = (!p.is_null()).then(|| proc_ref::raw::current_process_held(esdp, p));
        debug_assert!(calls >= 0, "erts_schedule: calls >= 0");
        let (next, _held) = erts_schedule(esdp, previous, calls as u32);
        // `esdp->current_process` keeps the process. BeamAsm carries its address to the
        // next erts_schedule call with MAIN still held.
        thr_progress::erts_debug_check_code_barrier(&esdp.thr_progress_data);
        next.task_ptr()
    };
    match scheduler_data {
        Some(esdp) => sched_data_key::erts_proc_sched_data_addr(esdp, schedule),
        None => sched_data_key::erts_get_scheduler_data(schedule),
    }
    .expect("erts_schedule runs on a normal scheduler thread")
}

// Port of erts/emulator/beam/erl_process.c:3452-3672 (scheduler_wait), OTP-29.1.1.
// Normal scheduler wait enters and leaves with rq->mtx held. A poke ends the
// sleep, but the scheduler stays in this loop until a wake clears WAITING.
// Out of line, as scheduler_wait is in erts: erts_schedule's loop keeps only its own state live.
#[inline(never)]
fn scheduler_wait(esdp: &ErtsSchedulerData, fcalls: &mut u32, rq: &mut run_queue::RqHold<'_>) {
    let run_queue = esdp.runq();
    // ERTS_SCHEDULER_IS_DIRTY(esdp). sched_waiting/sched_active get `esdp->no`, which is 0 on
    // a dirty scheduler; they only use it on a normal one.
    let dirty = esdp.dirty_kind();
    let no = esdp.no() as u32;
    let managed_thread = &esdp.thr_progress_data;
    let ssi = esdp.ssi;
    let mut flgs = ssi::sched_prep_spin_wait(ssi);
    if flgs & ssi::ERTS_SSI_FLG_SUSPENDED != 0 {
        // "Go suspend instead..."
        return;
    }
    // erl_process.c:3424-3442 (ERTS_RUNQ_IX_IS_DIRTY(rq->ix): join rq->sleepers,
    // dirty_active(esdp, -1)).
    if let Some(kind) = dirty {
        run_queue.sleepers.insert(ssi);
        dirty_active(kind, -1);
    }
    // The sleep is published under the lock that the last look at the queue was made with: there
    // is no work, and the queue is marked empty (erts_schedule, end_try_steal_task), so the ones
    // that look for a sleeper find this scheduler.
    debug_assert!(
        !run_queue.has_runnable_work(),
        "scheduler of run queue {} waits beside its own work",
        run_queue.ix
    );
    debug_assert_eq!(
        run_queue.flags.load(Ordering::Relaxed) & balance::FLG_NONEMPTY,
        0,
        "scheduler of run queue {} waits with the queue marked non-empty",
        run_queue.ix
    );
    sched_waiting(no, run_queue);
    rq.unlock();
    // Beyond erts: before the timers are looked at and progress is reported.
    esdp.unread_deadlines.settle(esdp);

    let mut spincount = sched_get_busy_wait_params(esdp).tse.load(Ordering::Relaxed) as u32;
    let mut thr_prgr_active = true;
    // erl_process.c:3450-3453 (dirty_sched_wall_time_change(esdp, working = 0)).
    if dirty.is_some() {
        esdp.sched_wall_time_change(false);
    }
    loop {
        let mut aux_work = ssi.aux_work.load(Ordering::Acquire);
        if aux_work != 0 && dirty.is_some() {
            // ERTS_INTERNAL_ERROR (global.h): `erts_exit(ERTS_ABORT_EXIT, ...)`.
            arinsal_term::erts_exit(
                arinsal_term::ExitMode::Abort,
                "erl_process.c:scheduler_wait(): Internal error: Executing aux work on a dirty scheduler.\n",
            );
        }
        if aux_work != 0 {
            if !thr_prgr_active {
                thr_progress::erts_thr_progress_active(managed_thread, true);
                thr_prgr_active = true;
                erts_sched_wall_time_change(esdp, true);
            }
            aux_work = handle_aux_work(
                Some(esdp),
                &esdp.aux_work_data,
                &esdp.alcu_blockscan,
                aux_work,
                true,
            );
            if aux_work != 0 {
                thr_progress::scheduler_progress(managed_thread);
            }
        }

        if aux_work != 0 {
            flgs = ssi.flags.load(Ordering::Acquire);
            let now = scheduler_time(esdp, true);
            if now >= esdp.next_timeout_time() {
                bump_timers(esdp, now);
            }
        } else if dirty.is_some() {
            // Port of erts/emulator/beam/erl_process.c:3533-3614 (scheduler_wait on a dirty
            // scheduler: no timeout, no thread progress; spin, then erts_tse_twait(ssi->event,
            // -1) until a wake), OTP-29.1.1.
            flgs = ssi::sched_spin_wait(ssi, spincount);
            if flgs & ssi::ERTS_SSI_FLG_SLEEPING != 0 {
                flgs = ssi::sched_set_sleeptype(ssi, ssi::ERTS_SSI_FLG_TSE_SLEEPING);
                if flgs & ssi::ERTS_SSI_FLG_SLEEPING != 0 {
                    let msacc = erts_msacc_push_and_set_state(MsaccState::Sleep);
                    while erts_tse_wait(ssi.event()) == libc::EINTR {}
                    drop(msacc);
                }
                erts_tse_return(ssi.event());
            }
        } else {
            // Port of erts/emulator/beam/erl_process.c:3533-3614 (scheduler_wait), OTP-29.1.1.
            let timer_wheel = esdp.timer_wheel().expect("normal scheduler wheel");
            let timeout_time = timer_wheel
                .check_next_timeout_time(|| (scheduler_time(esdp, true) / 1_000_000) as i64)
                as u64;
            let mut current_time = scheduler_time(esdp, true);
            // Port of erl_process.c:3544-3546 (scheduler_wait), OTP-29.1.1.
            if erts_sched_poll_enabled() {
                erts_io_clear_nif_select_handles(esdp);
            }
            if current_time >= timeout_time {
                if !thr_prgr_active {
                    thr_progress::erts_thr_progress_active(managed_thread, true);
                    thr_prgr_active = true;
                    erts_sched_wall_time_change(esdp, true);
                }
            } else if prepare_for_sys_schedule() {
                if thr_prgr_active {
                    thr_progress::erts_thr_progress_active(managed_thread, false);
                    thr_prgr_active = false;
                    erts_sched_wall_time_change(esdp, false);
                }
                // Beyond erts, which always blocks at once: poll_spin.rs.
                let polled;
                (flgs, polled) = if spincount != 0 && esdp.poll_wakes.spin_first() {
                    poll_spin::sched_spin_wait_polling(esdp, spincount, current_time)
                } else {
                    (ssi::sched_spin_wait(ssi, 0), false)
                };
                if !polled && flgs & ssi::ERTS_SSI_FLG_SLEEPING != 0 {
                    flgs = ssi::sched_set_sleeptype(ssi, ssi::ERTS_SSI_FLG_POLL_SLEEPING);
                    if flgs & ssi::ERTS_SSI_FLG_SLEEPING != 0 {
                        let had_io = erts_check_io(
                            ssi.poll_thread().expect("scheduler poll thread"),
                            // The i64 from check_next_timeout_time, round-tripped.
                            timeout_time as i64,
                            false,
                        );
                        let polled_from = current_time;
                        current_time = scheduler_time(esdp, true);
                        poll_spin::poll_ended(esdp, had_io, polled_from, current_time);
                    }
                }
                *fcalls = 0;
                clear_sys_scheduling();
            } else {
                if thr_prgr_active {
                    thr_progress::erts_thr_progress_active(managed_thread, false);
                    thr_prgr_active = false;
                    erts_sched_wall_time_change(esdp, false);
                }
                thr_progress::erts_thr_progress_prepare_wait(managed_thread);
                flgs = ssi::sched_spin_wait(ssi, spincount);
                if flgs & ssi::ERTS_SSI_FLG_SLEEPING != 0 {
                    flgs = ssi::sched_set_sleeptype(ssi, ssi::ERTS_SSI_FLG_TSE_SLEEPING);
                    if flgs & ssi::ERTS_SSI_FLG_SLEEPING != 0 {
                        current_time = scheduler_time(esdp, true);
                        loop {
                            if current_time >= timeout_time {
                                break;
                            }
                            // ERTS_MONOTONIC_TO_NSEC(timeout_time - current_time - 1) + 1.
                            let timeout = timeout_time - current_time;
                            let msacc = erts_msacc_push_and_set_state(MsaccState::Sleep);
                            let res = ssi::tse_twait(ssi, timeout);
                            drop(msacc);
                            current_time = scheduler_time(esdp, true);
                            if res != thr_progress::WaitResult::Interrupted {
                                break;
                            }
                        }
                    }
                    erts_tse_return(ssi.event());
                }
                thr_progress::erts_thr_progress_finalize_wait(managed_thread);
            }
            if current_time >= timeout_time {
                bump_timers(esdp, current_time);
            }
        }

        if flgs & ssi::ERTS_SSI_FLG_WAITING == 0 {
            break;
        }
        flgs = ssi::sched_prep_cont_spin_wait(ssi);
        spincount = sched_get_busy_wait_params(esdp)
            .aux_work
            .load(Ordering::Relaxed) as u32;
        if flgs & ssi::ERTS_SSI_FLG_WAITING == 0 {
            break;
        }
    }

    ssi::sched_wait_clear(ssi, flgs);
    // erl_process.c:3640-3667 (dirty: dirty_sched_wall_time_change(esdp, 1) and leave
    // rq->sleepers; normal: thread progress active again).
    if dirty.is_some() {
        esdp.sched_wall_time_change(true);
        run_queue.sleepers.remove(ssi);
    } else if !thr_prgr_active {
        thr_progress::erts_thr_progress_active(managed_thread, true);
        erts_sched_wall_time_change(esdp, true);
    }
    rq.lock();
    sched_active(no, run_queue);
    if let Some(kind) = dirty {
        dirty_active(kind, 1);
    }
}

/// Start function of a normal scheduler thread: initializes its time service, runs [`process_main`],
/// then leaves thread progress.
// Port of erts/emulator/beam/erl_process.c:8840 (sched_thread_func) and :5994
// (init_scheduler_data), OTP-29.1.1.
pub(super) fn worker_loop(esdp: &'static ErtsSchedulerData) {
    let id = esdp.no - 1;
    // Port of erts/emulator/beam/erl_process.c (sched_thread_func: erts_sched_init_time_sup
    // creates the timer wheel and the timer service on the scheduler thread), OTP-29.1.1.
    erts_sched_init_time_sup(esdp);
    if id == 0 {
        erts_aux_work_timeout_late_init(esdp);
    }
    esdp.runq().set_executing(true);
    // Port of erl_process.c (sched_thread_func: tse = erts_tse_fetch();
    // erts_tse_prepare_timed(tse); ssi->event = tse; erts_tse_return(tse)).
    let tse = erts_tse_fetch();
    erts_tse_prepare_timed(tse);
    esdp.ssi.set_event(tse);
    erts_tse_return(tse);
    erts_msacc_init_thread("scheduler", id + 1, true);
    // erl_process.c:8764 (`erts_thr_progress_register_managed_thread(esdp, ...)`): the tpd is
    // `esdp->thr_progress_data`.
    ssi::raw::register_managed(esdp.ssi, Some((&esdp.thr_progress_data, id + 1)), false);
    if erts_sched_poll_enabled() {
        esdp.ssi
            .set_poll_thread(erts_create_pollset_thread(-1, true, None));
    }
    sched_data_key::set_sched_data(esdp);
    // Port of erts/emulator/beam/erl_alloc.c:1896 (erts_alloc_register_scheduler), OTP-29.1.1.
    arinsal_alloc::erts_alloc_register_scheduler(
        arinsal_alloc::ThreadKind::Scheduler(id + 1),
        &esdp.aux_work_data.alloc_data,
    );
    arinsal_alloc::mseg::erts_mseg_late_init();
    // Port of erts/emulator/beam/erl_process.c:8782 (sched_thread_func), OTP-29.1.1.
    esdp.aux_work_data
        .async_ready_queue
        .set(crate::drv::erts_get_async_ready_queue(id + 1));
    erts_sched_init_check_cpu_bind(esdp);
    crate::process::schedule::process_main(esdp)
}

// Port of erts/emulator/beam/erl_time_sup.c (erts_sched_init_time_sup), OTP-29.1.1.
fn erts_sched_init_time_sup(esdp: &ErtsSchedulerData) {
    let wheel = erts_create_timer_wheel(esdp);
    esdp.timer_wheel.set(Some(wheel));
    esdp.next_tmo_ref
        .set(Some(twheel::erts_get_next_timeout_reference(wheel)));
    let service = timer::erts_create_timer_service(thr_progress::current_value());
    esdp.timer_service.set(Some(service));
    if esdp.no == 1 {
        crate::natives::erl_time_sup::late_init_time_correction(esdp);
    }
}

/// Start function of a dirty scheduler thread.
// Port of erts/emulator/beam/erl_process.c:8830, 8880 (sched_dirty_cpu_thread_func,
// sched_dirty_io_thread_func), OTP-29.1.1.
pub(super) fn dirty_scheduler_loop(esdp: &'static ErtsSchedulerData) {
    // erl_process.c:8813, 8863 (`Uint no = esdp->dirty_no`).
    let kind = esdp.dirty_kind().expect("a dirty scheduler has its pool");
    let no = esdp.dirty_no;
    // Port of erl_process.c:8820, 8870 (sched_dirty_*_thread_func: ssi->event =
    // erts_tse_fetch(); erts_tse_return(ssi->event)).
    esdp.ssi.set_event(erts_tse_fetch());
    erts_tse_return(esdp.ssi.event());
    // Port of erl_process.c:8828, 8878 (sched_dirty_*_thread_func:
    // dirty_sched_wall_time_change(esdp, 1)): a dirty scheduler is working from its start
    // until scheduler_wait or suspend_scheduler.
    esdp.sched_wall_time_change(true);
    erts_msacc_init_thread(
        match kind {
            DirtyKind::Cpu => "dirty_cpu_scheduler",
            DirtyKind::Io => "dirty_io_scheduler",
        },
        no,
        false,
    );
    let _unmanaged = ssi::raw::register_unmanaged(esdp.ssi);
    sched_data_key::set_sched_data(esdp);
    // Port of erts/emulator/beam/erl_alloc.c (erts_alloc_register_scheduler), OTP-29.1.1.
    arinsal_alloc::erts_alloc_register_scheduler(
        match kind {
            DirtyKind::Cpu => arinsal_alloc::ThreadKind::DirtyCpu(no),
            DirtyKind::Io => arinsal_alloc::ThreadKind::DirtyIo(no),
        },
        &esdp.aux_work_data.alloc_data,
    );
    erts_dirty_process_main(esdp);
}

/// The scheduling loop of a dirty scheduler: each turn hands the job that just ended to
/// [`erts_schedule`] and runs the process it returns.
// Port of erts/emulator/beam/beam_common.c:179 (erts_dirty_process_main), OTP-29.1.1.
fn erts_dirty_process_main(esdp: &ErtsSchedulerData) -> ! {
    let mut c_p: Option<(ProcPtr, HeldMainLock)> = None;
    let mut calls = 0;
    let kind = esdp.dirty_kind().expect("a dirty scheduler has its pool");
    loop {
        let (item, held) = erts_schedule(esdp, c_p.take(), calls);
        let start_time =
            (kind == DirtyKind::Cpu).then(|| erl_time_sup::erts_get_monotonic_time(esdp));
        let (held, reds) = run_slice(esdp, &item, held, start_time);
        c_p = Some((item, held));
        calls = reds;
    }
}
