// Port of erts/emulator/beam/erl_process.c (erts_schedule, erts_execute_dirty_system_task)
// and jit/x86/process_main.cpp (schedule_next), OTP-29.1.1.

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

/// Run the collection and answer the pending dirty system tasks with MAIN held.
// Port of erts/emulator/beam/erl_process.c:11094-11238 (erts_execute_dirty_system_task),
// OTP-29.1.1.
pub(super) fn erts_execute_dirty_system_task(c_p: &mut CP<'_>, esdp: &ErtsSchedulerData) {
    use arinsal_sched::psflg;
    debug_assert_eq!(
        esdp.scheduler_type(),
        arinsal_sched::SchedulerType::DirtyCpu
    );
    esdp.with_ctx(c_p, |c_p, ctx| {
        debug_assert_ne!(
            ctx.proc_state().load(Ordering::Relaxed) & psflg::DIRTY_RUNNING_SYS,
            0
        );
        // erl_process.c:11127-11139 orders literal copying before hibernate, major and minor GC.
        crate::signals::execute_dirty_sys_tasks(c_p, ctx);
    });
}

/// Prepare the native call on the scheduler's dirty shadow while the real process holds MAIN.
// Port of erts/emulator/beam/beam_common.c:214-285 (erts_dirty_process_main), OTP-29.1.1.
pub(super) fn take_dirty_job(
    c_p: &mut CP<'_>,
    _kind: arinsal_sched::DirtyKind,
    esdp: &SchedulerData,
) -> arinsal_sched::DirtyJob {
    use crate::{erl_nfunc_sched as nfunc, proc_create::raw};
    raw::verify_dirty_gc_roots(
        c_p.as_ptr(),
        usize::from(raw::saved_arity(c_p)),
        "dirty job entry",
    );
    let i = raw::code_i(c_p) as usize;
    let codemfa = nfunc::trampoline_codemfa(raw::psd(c_p), i)
        .expect("dirty execution starts at its native trampoline");
    raw::set_current(c_p, codemfa);
    if nfunc::i_is_call_bif(raw::psd(c_p), i) {
        crate::natives::bif::erts_call_dirty_bif(c_p, i, esdp)
    } else {
        crate::natives::nif::DirtyNifJob::new(i).prepare(c_p, esdp)
    }
}

/// `schedule_next` after `erts_schedule` returned, up to `jmp c_p->i`.
// Port of erts/emulator/beam/jit/arm/process_main.cpp:223-267 (schedule_next:
// copy_in_registers, REDS_IN, code index, `br c_p->i`), OTP-29.1.1.
#[inline(always)]
pub(super) fn schedule_in_native(
    esdp: &ErtsSchedulerData,
    reg: &mut SchedulerRegisters,
    arity: u8,
    psd: &std::sync::atomic::AtomicPtr<arinsal_sched::erl_process_psd::ErtsPSD>,
) {
    let data = arinsal_sched::erts_sched_registers(esdp);
    // `esdp->registers` of this scheduler: the VM paths the slice runs reach `reg` here.
    data.registers_addr
        .set(std::ptr::from_mut(&mut *reg) as usize);
    if crate::xreg_poison_enabled() {
        reg.x_reg_array[usize::from(arity)..].fill(crate::XREG_POISON);
    }
    // Port of jit/arm/process_main.cpp:236-247 and jit/x86/process_main.cpp:289-300,
    // OTP-29.1.1: resolve once per schedule_next. x86 generated process_main then loads the
    // same value into `active_code_ix` (r12) from `erts_psd_get` / `the_active_code_index`.
    reg.active_code_ix = crate::code_ix::process_code_ix(crate::trace::saves_calls(psd)) as u64;
    crate::native_bridge::native_schedule_in(reg);
}

/// The `ERTS_PSFLG_RUNNING_SYS` part of a normal scheduler's `erts_schedule` schedule-in,
/// Signal handling and system tasks debit the local schedule-in budget before the
/// `RUNNING_SYS` to `RUNNING` transition and the GC check. Returns false for the branches
/// that go to `sched_out_proc`.
// Port of erts/emulator/beam/erl_process.c:10318-10427 (erts_schedule), OTP-29.1.1.
pub(super) fn schedule_in_running_sys(
    c_p: &mut CP<'_>,
    ctx: &mut RunCtx<'_, crate::Process>,
    state: &mut u32,
    reds: &mut i32,
) -> bool {
    use crate::proc_create::raw;
    use arinsal_sched::psflg;
    if *state & psflg::RUNNING_SYS != 0 {
        // `if (state & (ERTS_PSFLG_SIG_Q|ERTS_PSFLG_NMSG_SIG_IN_Q))`.
        if *state & (psflg::SIG_Q | psflg::NMSG_SIG_IN_Q) != 0 {
            *reds -= schedule_in_signals(c_p, ctx, state, *reds);
        }
        // `if ((state & (ERTS_PSFLG_SYS_TASKS | ERTS_PSFLG_EXITING)) == ERTS_PSFLG_SYS_TASKS)`
        // with `!(p->flags & F_DELAY_GC)`: a process scheduled out with a delayed GC (the hand
        // written receive of prim_eval) runs no system task (erl_process.c:10352-10372).
        if *state & (psflg::SYS_TASKS | psflg::EXITING) == psflg::SYS_TASKS
            && raw::process_flags(c_p) & arinsal_term::pflags::F_DELAY_GC == 0
            && raw::signal_flags(c_p.as_ptr()) & crate::receive::FS_FLUSHING_SIGS == 0
        {
            *reds -= crate::signals::execute_sys_tasks(c_p, ctx, *reds);
        }
        // `if (reds <= 0 || (state & ERTS_PSFLGS_DIRTY_WORK)) goto sched_out_proc;`
        if *reds <= 0 || ctx.proc_state().load(Ordering::Acquire) & psflg::DIRTY_WORK != 0 {
            return false;
        }
        // The cmpxchg loop: without Erlang work (`ACTIVE`, not suspended) and not exiting, the
        // process is collected if desired and scheduled out.
        if ctx.running_sys_to_running().is_err() {
            collect_on_schedule_in(c_p, reds);
            return false;
        }
    }
    // An exit signal made the process exiting: it continues at `beam_exit` or its exit
    // continuation, and `ERTS_IS_GC_DESIRED` is not acted on (`!(state & ERTS_PSFLG_EXITING)`).
    *state = ctx.proc_state().load(Ordering::Acquire);
    if *state & psflg::FREE != 0 {
        return false;
    }
    // `if (ERTS_IS_GC_DESIRED(p)) { if (!(state & ERTS_PSFLG_EXITING) ...) scheduler_gc_proc`;
    // `reds <= 0` or a dirty collection goes to sched_out_proc.
    raw::has_exit_cont(c_p) || *state & psflg::EXITING != 0 || !collect_on_schedule_in(c_p, reds)
}

/// The signal handling of a `RUNNING_SYS` schedule-in: at most
/// `SIG_HANDLE_REDS_MAX_PREFERED` reductions of signals when the process has Erlang work and
/// no dirty work, all its reductions otherwise.
// Port of erts/emulator/beam/erl_process.c:10319-10350 (erts_schedule:
// erts_proc_sig_handle_incoming with `sig_reds`, then `reds -= sig_reds`), OTP-29.1.1.
fn schedule_in_signals(
    c_p: &mut CP<'_>,
    ctx: &mut RunCtx<'_, crate::Process>,
    state: &mut u32,
    reds: i32,
) -> i32 {
    use arinsal_sched::psflg;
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
    crate::proc_create::raw::handle_incoming(
        c_p.as_ptr(),
        ctx,
        state,
        &mut sig_reds,
        max_reds,
        false,
    );
    sig_reds
}
