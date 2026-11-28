use super::*;

/// `ARINSAL_XREG_POISON=1` (debug builds only): at schedule-in, every X register above the
/// registers the process saved is filled with [`XREG_POISON`] instead of a stale or NIL value,
/// so code that reads a dead register faults or is caught by the root walk.
///
/// erts copies exactly `c_p->arity` registers into the scheduler array at schedule-in
/// (jit/arm/process_main.cpp, copy_in_registers) and leaves the rest of the array dirty.
#[inline]
pub(crate) fn xreg_poison_enabled() -> bool {
    // debug_env sets the switch only under `debug_assertions`; a release build has no check.
    cfg!(debug_assertions)
        && crate::debug_env::slice::get() & crate::debug_env::slice::XREG_POISON != 0
}

/// A catch-tagged immediate with the largest index: no valid register value looks like it, a
/// dead register used as a list, tuple or `[]` takes the wrong branch, and the root walk can
/// recognize it.
pub(crate) const XREG_POISON: Term = Term::catch(u64::MAX >> 6);

/// The VM half of `erts_dirty_process_main` for one process a dirty scheduler picked: a dirty
/// scheduler never executes Erlang code. With `ERTS_PSFLG_DIRTY_RUNNING_SYS` it runs the
/// dirty system task (the collection, then the system tasks) on the switched-out process and
/// goes to `do_dirty_schedule`; otherwise the dirty call of `c_p->i` (`op_call_nif_WWW` /
/// `op_call_bif_W`) is the scheduler's dirty job ([`Process::take_dirty_job`]), and with no
/// job left to run the process goes back through `context_switch`, to the run queue its
/// `ERTS_PSFLG_DIRTY_*_PROC` bits name.
// Port of erts/emulator/beam/beam_common.c:61-302 (erts_dirty_process_main) and
// erl_process.c:11094-11238 (erts_execute_dirty_system_task), OTP-29.1.1.
pub(super) fn erts_dirty_process_main(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
) -> Result<(), VmError> {
    if ctx.proc_state().load(Ordering::Acquire) & arinsal_sched::psflg::DIRTY_RUNNING_SYS != 0 {
        debug_assert_eq!(ctx.scheduler_type(), arinsal_sched::SchedulerType::DirtyCpu);
        process.run_dirty_gc();
        crate::signals::execute_dirty_sys_tasks(process, ctx);
        // The signals are handled on the normal scheduler the process returns to.
        return Ok(());
    }
    debug_assert!(
        crate::erl_nfunc_sched::i_is_call_nif(process)
            || crate::erl_nfunc_sched::i_is_call_bif(process),
        "a dirty scheduler holds a process at its dirty call"
    );
    match dirty_proc_kind(ctx.proc_state()) {
        Some(kind) => Err(VmError::Dirty(kind)),
        None => Ok(()),
    }
}

/// `schedule_next` after `erts_schedule` returned, up to `jmp c_p->i`: `esdp->registers`
/// (the X registers copy_in_registers loaded) and the code index of the process.
// Port of erts/emulator/beam/jit/x86/process_main.cpp:265-312 and
// jit/arm/process_main.cpp:223-247 (schedule_next: copy_in_registers, the code-index
// sequence), OTP-29.1.1.
#[inline(always)]
fn schedule_next(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    reg: &mut SchedulerRegisters,
) {
    let data = arinsal_sched::erts_sched_registers(ctx.esdp());
    // `esdp->registers` of this scheduler: the VM paths the slice runs reach `reg` here.
    data.registers_addr
        .set(std::ptr::from_mut(&mut *reg) as usize);
    if crate::xreg_poison_enabled() {
        let saved_len = usize::from(process.heap.abi.arity);
        reg.x_reg_array[saved_len..].fill(crate::XREG_POISON);
    }
    // Port of jit/arm/process_main.cpp:236-247 and jit/x86/process_main.cpp:289-300,
    // OTP-29.1.1: resolve once per schedule_next. x86 generated process_main then loads the
    // same value into `active_code_ix` (r12) from `erts_psd_get` / `the_active_code_index`.
    reg.active_code_ix = crate::code_ix::process_code_ix(crate::trace::saves_calls(process)) as u64;
}

/// The end of erts_schedule's schedule-in of a process that runs Erlang code: the
/// `schedule_next` state, then the resume at `c_p->i`, which the generated process_main
/// jumps to.
// Port of erts/emulator/beam/jit/x86/process_main.cpp:265-312 and
// jit/arm/process_main.cpp:223-267 (schedule_next after erts_schedule returns:
// copy_in_registers, REDS_IN, `br c_p->i`), OTP-29.1.1.
pub(super) fn schedule_in_native(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    reg: &mut SchedulerRegisters,
) {
    schedule_next(process, ctx, reg);
    crate::native_bridge::native_schedule_in(reg);
}

/// The `ERTS_PSFLG_RUNNING_SYS` part of a normal scheduler's `erts_schedule` schedule-in,
/// after `p->fcalls = reds`: signal handling and system tasks, the `RUNNING_SYS` to `RUNNING`
/// transition (or, without Erlang work, the GC check and `goto sched_out_proc`), then the GC
/// check. Returns false for the branches that go to `sched_out_proc`.
// Port of erts/emulator/beam/erl_process.c:10318-10427 (erts_schedule), OTP-29.1.1.
pub(super) fn schedule_in_running_sys(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
) -> bool {
    use arinsal_sched::psflg;
    let state = ctx.proc_state().load(Ordering::Acquire);
    if state & psflg::RUNNING_SYS != 0 {
        // `if (state & (ERTS_PSFLG_SIG_Q|ERTS_PSFLG_NMSG_SIG_IN_Q))`.
        if state & (psflg::SIG_Q | psflg::NMSG_SIG_IN_Q) != 0 {
            schedule_in_signals(process, ctx, state);
        }
        // `if ((state & (ERTS_PSFLG_SYS_TASKS | ERTS_PSFLG_EXITING)) == ERTS_PSFLG_SYS_TASKS)`
        // with `!(p->flags & F_DELAY_GC)`: a process scheduled out with a delayed GC (the hand
        // written receive of prim_eval) runs no system task (erl_process.c:10352-10372).
        let state = ctx.proc_state().load(Ordering::Acquire);
        if state & (psflg::SYS_TASKS | psflg::EXITING) == psflg::SYS_TASKS
            && !process.delay_gc()
            && *process.inbox.flags_mut() & crate::receive::FS_FLUSHING_SIGS == 0
        {
            let reds = process.heap.abi.fcalls;
            let executed = crate::signals::execute_sys_tasks(process, ctx, reds);
            process.heap.abi.fcalls = reds.saturating_sub(executed);
        }
        // `if (reds <= 0 || (state & ERTS_PSFLGS_DIRTY_WORK)) goto sched_out_proc;`
        if process.heap.abi.fcalls <= 0
            || ctx.proc_state().load(Ordering::Acquire) & psflg::DIRTY_WORK != 0
        {
            return false;
        }
        // The cmpxchg loop: without Erlang work (`ACTIVE`, not suspended) and not exiting, the
        // process is collected if desired and scheduled out.
        if ctx.running_sys_to_running().is_err() {
            collect_on_schedule_in(process);
            return false;
        }
    }
    // An exit signal made the process exiting: it continues at `beam_exit` or its exit
    // continuation, and `ERTS_IS_GC_DESIRED` is not acted on (`!(state & ERTS_PSFLG_EXITING)`).
    let state = ctx.proc_state().load(Ordering::Acquire);
    if state & psflg::FREE != 0 {
        return false;
    }
    // `if (ERTS_IS_GC_DESIRED(p)) { if (!(state & ERTS_PSFLG_EXITING) ...) scheduler_gc_proc`;
    // `reds <= 0` or a dirty collection goes to sched_out_proc.
    process.has_exit_cont() || state & psflg::EXITING != 0 || !collect_on_schedule_in(process)
}

/// The signal handling of a `RUNNING_SYS` schedule-in: at most
/// `SIG_HANDLE_REDS_MAX_PREFERED` reductions of signals when the process has Erlang work and
/// no dirty work, all its reductions otherwise.
// Port of erts/emulator/beam/erl_process.c:10319-10350 (erts_schedule:
// erts_proc_sig_handle_incoming with `sig_reds`, then `reds -= sig_reds`), OTP-29.1.1.
pub(crate) fn schedule_in_signals(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    state: u32,
) {
    use arinsal_sched::psflg;
    let reds = process.heap.abi.fcalls;
    // `sig_reds = reds`, limited to ERTS_SIG_HANDLE_REDS_MAX_PREFERED when the process has
    // Erlang work (`ERTS_PSFLG_ACTIVE`) and no dirty work, unless a BIF is flushing signals.
    // Port of erl_process.c:10334-10344, OTP-29.1.1.
    let mut sig_reds = if state & (psflg::DIRTY_WORK | psflg::ACTIVE) == psflg::ACTIVE
        && *process.inbox.flags_mut() & crate::receive::FS_FLUSHING_SIGS == 0
    {
        SIG_HANDLE_REDS_MAX_PREFERED
    } else {
        reds
    };
    let max_reds = sig_reds;
    process.handle_incoming(ctx, &mut sig_reds, max_reds, false);
    // Port of erts/emulator/beam/erl_process.c (schedule: `reds -= sig_reds`,
    // then `p->fcalls = reds`; the process's reductions are what the slice
    // used), OTP-29.1.1: the signal handling is the process's own work.
    super::executor::bump_fcalls(process, sig_reds);
}

/// The dirty run queue `ERTS_PSFLG_DIRTY_CPU_PROC` / `ERTS_PSFLG_DIRTY_IO_PROC` in the process
/// state asks for.
pub(super) fn dirty_proc_kind(
    state: &std::sync::atomic::AtomicU32,
) -> Option<arinsal_sched::DirtyKind> {
    use arinsal_sched::psflg;
    let state = state.load(std::sync::atomic::Ordering::Acquire);
    if state & psflg::DIRTY_CPU_PROC != 0 {
        Some(arinsal_sched::DirtyKind::Cpu)
    } else if state & psflg::DIRTY_IO_PROC != 0 {
        Some(arinsal_sched::DirtyKind::Io)
    } else {
        None
    }
}
