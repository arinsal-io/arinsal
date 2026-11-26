//! The process BIFs of bif.c.
//!
//! Port of erts/emulator/beam/bif.c (monitor_2, monitor_3, monitor, demonitor_1, demonitor_2,
//! demonitor, self_0, group_leader_0, erts_internal_group_leader_2, process_flag_2,
//! ebif_bang_2, send_2, send_3, erl_send, list_to_pid_1, erts_internal_garbage_collect_1,
//! dt_put_tag_1, dt_get_tag_0, dt_get_tag_data_0, dt_prepend_vm_tag_data_1,
//! dt_append_vm_tag_data_1, dt_spread_tag_1, dt_restore_tag_1, hibernate_3), OTP-29.1.1. Each BIF is
//! `bif_table[].f`, called by
//! `call_light_bif_shared` / `call_bif_shared` with `(c_p, reg, I)`; GC after the BIF is the
//! fragment's. Only the arms that need it (a distributed monitor, a send that is not to an
//! internal pid of an untraced sender) reach the scheduler's data, as erts reaches `esdp`
//! through `erts_proc_sched_data(c_p)` only where a BIF needs it.

use crate::bif_table::bif_args;
use crate::natives::erl_process::{
    CreateError, ErlSpawnOpts, ParseResult, erl_create_process, erts_parse_spawn_opts,
};
use crate::proc_create::{AliasMode, MonitorInfo, OriginMonitor};
use crate::process::Message;
use crate::signals::OriginDemonitor;
use crate::{Process, Vm, VmError};
use arinsal_beamasm::ProcessHeader;
use arinsal_sched::{Pid, RunCtx};
use arinsal_term::{
    AtomEncoding, AtomError, Term, TermBuilder, TermKind, atoms, cmp_exact, global_atoms, phash,
};
use std::cmp::Ordering;

pub(crate) fn badarg() -> VmError {
    VmError::Trap(crate::exceptions::Trap::error(Term::atom(atoms::BADARG)))
}

/// `BIF_ERROR(c_p, BADARG | EXF_HAS_EXT_INFO)` with `c_p->fvalue = cause`.
fn badarg_cause(arity: usize, cause: arinsal_term::Atom) -> VmError {
    let mut trap = crate::exceptions::Trap::error(Term::atom(atoms::BADARG));
    trap.top = Some(crate::stacktrace::TopFrame::BifRegisters {
        module: atoms::ERLANG,
        function: atoms::MONITOR,
        arity,
        info: crate::stacktrace::BifErrorInfo::Cause(Term::atom(cause)),
    });
    VmError::Trap(trap)
}

/// `BIF_RET` / `BIF_ERROR` / `BIF_TRAP*` of a body below. `BIF_ERROR` only sets the process'
/// `freason` / `fvalue`; `BIF_TRAP*` (and `ERTS_BIF_YIELD*`, which names its export) is
/// [`erts_bif_prep_trap`] of the trap export the body named.
// Port of erts/emulator/beam/bif.h (BIF_RET, BIF_ERROR, BIF_TRAP*), OTP-29.1.1.
#[inline(always)]
pub(crate) fn bif_ret(c_p: *mut ProcessHeader, _i: u64, result: Result<Term, VmError>) -> u64 {
    match result {
        Ok(value) => crate::native_hooks::raw(value),
        Err(VmError::Freason(freason)) => bif_error(c_p, freason),
        Err(VmError::Trap(trap)) => crate::native_helpers::bif_error_trap(c_p, trap),
        Err(VmError::TrapExport(trap)) => bif_trap(c_p, trap),
        Err(VmError::Exception { reason, frame }) => bif_error_legacy(c_p, reason, frame),
        // erts has no "not implemented" outcome; an unresolved native export is EXC_UNDEF.
        Err(VmError::Unsupported(_)) => bif_error(c_p, arinsal_term::exc::EXC_UNDEF),
        Err(error) => crate::native_helpers::bif_return_current(c_p, error),
    }
}

/// Trap a successful spawn-family result to the preloaded `erlang:delay_trap/2` export.
// Port of erts/emulator/beam/bif.c:101-104, 1018-1021, 1068-1074, 1140-1145 and
// erl_init.c:319, OTP-29.1.1.
fn modified_timing_result(result: Result<Term, VmError>) -> Result<Term, VmError> {
    let Some(delay) = crate::erl_init::modified_timing_delay() else {
        return result;
    };
    match result {
        Ok(value) => Err(VmError::TrapExport(crate::ExportTrap::new(
            crate::natives::sys::delay_trap_export(),
            vec![
                value,
                Term::small(i64::try_from(delay).expect("timing delay fits a small integer"))
                    .expect("timing delay fits a small integer"),
            ],
        ))),
        Err(error) => Err(error),
    }
}

/// `BIF_ERROR` of a body that still reports its exception by legacy reason text: the reason
/// becomes `freason` / `fvalue`; `handle_error` names the BIF from `c_p->current` and the
/// argument registers.
// Port of erts/emulator/beam/bif.h (BIF_ERROR), OTP-29.1.1.
#[cold]
#[inline(never)]
fn bif_error_legacy(c_p: *mut ProcessHeader, reason: String, frame: String) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let reg: &[Term] = (crate::Vm {}).x_regs().ok().map_or(&[], |reg| &*reg);
    match crate::process::legacy_exception_trap(process, reg, &reason, &frame) {
        Ok(trap) => crate::native_helpers::bif_error_trap(c_p, trap),
        Err(error) => crate::native_helpers::bif_return_current(c_p, error),
    }
}

/// `BIF_TRAPn(Trap, p, A0..)` of a `bif_table[].f` body: [`erts_bif_prep_trap`], then
/// THE_NON_VALUE. The call fragment sees `freason == TRAP` and context-switches to `c_p->i`.
// Port of erts/emulator/beam/bif.h:392-434 (BIF_TRAP0..4), OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn bif_trap(c_p: *mut ProcessHeader, trap: crate::ExportTrap) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let reg = crate::beam_common::erts_proc_sched_x_reg_array(process);
    erts_bif_prep_trap(process, reg, &trap);
    arinsal_term::THE_NON_VALUE
}

/// `ERTS_BIF_PREP_TRAPn(Ret, Trap, Proc, A0..)` under BEAMASM: the arguments go to `reg[0..n]`,
/// `c_p->i = beam_bif_export_trap`, `c_p->arity = n`, `c_p->freason = TRAP` and
/// `c_p->current = &Trap->info.mfa`. `beam_bif_export_trap` calls that export on schedule-in;
/// nothing here looks at the BIF that trapped.
// Port of erts/emulator/beam/bif.h:316-388 (ERTS_BIF_PREP_TRAP, ERTS_BIF_PREP_TRAP0..4) and
// jit/x86/beam_asm_global.cpp:143-154 (emit_bif_export_trap), OTP-29.1.1.
pub(crate) fn erts_bif_prep_trap(
    process: &mut Process,
    reg: &mut [Term],
    trap: &crate::ExportTrap,
) {
    let arity = trap.args.len();
    debug_assert!(arity <= 4, "BIF_TRAP passes at most four arguments");
    // `erts_set_gc_state(c_p, 0)` of a body whose trap state holds heap terms (bif.c
    // erts_dsend_export_trap_context). The call fragment's erts_gc_after_bif_call_lhf saves
    // live_hf_end on the first trap with F_DISABLE_GC.
    if trap.gc_disabled {
        process.set_gc_enabled(false);
    }
    reg[..arity].copy_from_slice(&trap.args);
    process.gc_live = arity;
    process.heap.abi.i = crate::beam_jit_main::beam_bif_export_trap() as *const _;
    process.heap.abi.arity = arity as u8;
    process.heap.abi.exc.freason = arinsal_term::exc::TRAP;
    process.heap.abi.current = std::ptr::from_ref(&trap.entry.info.mfa).cast();
}

/// `ERTS_BIF_YIELDn(BIF_TRAP_EXPORT(bif), p, args..)`: `ERTS_VBUMP_ALL_REDS`, then `BIF_TRAPn`
/// to the BIF's own export with its own arguments, so it runs again in the next slice.
// Port of erts/emulator/beam/bif.h (ERTS_BIF_YIELD1..4), OTP-29.1.1.
#[cold]
pub(crate) fn erts_bif_yield(process: &mut Process, bif_number: usize, args: &[Term]) -> VmError {
    crate::bif_traps::vbump_all_reds(process);
    VmError::TrapExport(crate::ExportTrap::new(
        crate::bif_table::trap_export(bif_number),
        args.to_vec(),
    ))
}

/// `hibernate/3`.
// Port of erts/emulator/beam/bif.c:1366-1428 (`hibernate_3`), OTP-29.1.1.
pub(crate) extern "C" fn hibernate_3(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some((process, registers)) = crate::native_hooks::enter_runtime_reg(c_p, reg) else {
        return 0;
    };
    let [module, function, args] = crate::bif_table::bif_args::<3>(reg);
    if module.as_atom().is_none() || function.as_atom().is_none() {
        return bif_badarg(c_p);
    }
    // `MAX_ARG` (erl_vm.h): walk `is_list(args) && arity <= MAX_ARG`, then SYSTEM_LIMIT
    // when the remainder is still a list (`arity > MAX_ARG`), else BADARG if not NIL.
    const MAX_ARG: usize = 255;
    let mut arity = 0usize;
    let mut rest = args;
    while rest.classify() == TermKind::List && arity <= MAX_ARG {
        let Ok(cell) = arinsal_term::raw::Cons::try_from(rest) else {
            break;
        };
        rest = cell.tail();
        arity += 1;
    }
    if rest != Term::NIL {
        if arity > MAX_ARG {
            return bif_system_limit(c_p);
        }
        return bif_badarg(c_p);
    }

    // `BIF_P->stop = BIF_P->hend - CP_SIZE`; `return_trace_frames = 0`; `catches = 0`.
    let keep = arinsal_term::CP_WORDS;
    if process.heap.stack_words() >= keep {
        process
            .heap
            .release_stack(process.heap.stack_words() - keep);
    }
    process.return_trace_frames = 0;
    process.heap.abi.catches = 0;

    crate::beam_common::erts_hibernate(process, &mut registers.x_reg_array, 3);
    // `BIF_TRAP_CODE_PTR(BIF_P, beam_run_process, 3)`.
    process.heap.abi.arity = 3;
    process.heap.abi.i = crate::beam_jit_main::beam_run_process() as *const _;
    process.heap.abi.exc.freason = arinsal_term::exc::TRAP;
    arinsal_term::THE_NON_VALUE
}

/// `BIF_ERROR(c_p, freason)`: only `freason` (a cause is already in `fvalue`); `handle_error`
/// names the BIF from `c_p->current` and its arguments from the register array the BIF was
/// called with.
// Port of erts/emulator/beam/bif.h (BIF_ERROR), OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn bif_error(c_p: *mut ProcessHeader, freason: u64) -> u64 {
    if let Some(process) = crate::native_hooks::process_from_header(c_p) {
        process.heap.abi.exc.freason = freason;
    }
    arinsal_term::THE_NON_VALUE
}

/// `ERTS_BIF_PREP_ERROR_TRAPPED1/2/3`: restore the original BIF's export and argument
/// registers before returning `THE_NON_VALUE` with its reason.
// Port of erts/emulator/beam/bif.h (ERTS_BIF_ERROR_TRAPPED0..3), OTP-29.1.1.
pub(crate) fn bif_error_trapped(
    process: &mut crate::Process,
    reg: *mut u64,
    bif: &'static arinsal_term::ExportEntry,
    args: &[Term],
    freason: u64,
) -> u64 {
    process.heap.abi.current = std::ptr::from_ref(bif.mfa()).cast();
    for (index, arg) in args.iter().copied().enumerate() {
        crate::bif_table::set_bif_arg(reg, index, arg);
    }
    process.heap.abi.exc.freason = freason;
    arinsal_term::THE_NON_VALUE
}

/// `BIF_ERROR(c_p, BADARG)`.
// Port of erts/emulator/beam/bif.h (BIF_ERROR), OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn bif_badarg(c_p: *mut ProcessHeader) -> u64 {
    bif_error(c_p, arinsal_term::exc::EXC_BADARG)
}

/// `BIF_ERROR(c_p, BADARG | EXF_HAS_EXT_INFO)` with `c_p->fvalue = cause`.
// Port of erts/emulator/beam/bif.h (BIF_ERROR), OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn bif_badarg_with_cause(c_p: *mut ProcessHeader, cause: Term) -> u64 {
    if let Some(process) = crate::native_hooks::process_from_header(c_p) {
        process.heap.abi.exc.freason =
            arinsal_term::exc::EXC_BADARG | arinsal_term::exc::EXF_HAS_EXT_INFO;
        process.heap.abi.exc.fvalue = crate::native_hooks::raw(cause);
    }
    arinsal_term::THE_NON_VALUE
}

/// `BIF_ERROR(c_p, SYSTEM_LIMIT)`.
// Port of erts/emulator/beam/bif.h (BIF_ERROR), OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn bif_system_limit(c_p: *mut ProcessHeader) -> u64 {
    bif_error(c_p, arinsal_term::exc::EXC_SYSTEM_LIMIT)
}

/// `BUMP_REDS(p, gc)`: FCALLS goes down by `gc`, never below zero, or below `-CONTEXT_REDS`
/// while the process saves calls (FCALLS then counts up from `-CONTEXT_REDS`).
// Port of erts/emulator/beam/bif.h (BUMP_REDS), OTP-29.1.1.
pub(crate) fn bump_reds(process: &mut Process, gc: i32) {
    let fcalls = process.heap.abi.fcalls.saturating_sub(gc);
    process.heap.abi.fcalls = if fcalls >= 0 {
        fcalls
    } else if !crate::trace::saves_calls(process) {
        0
    } else {
        fcalls.max(-crate::process::CONTEXT_REDS)
    };
}

/// `bump_reductions/1`: `BIF_RET2(am_true, min(reds, CONTEXT_REDS))`.
// Port of erts/emulator/beam/bif.c (bump_reductions_1), OTP-29.1.1.
pub(crate) extern "C" fn bump_reductions_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let [reds] = bif_args::<1>(reg);
    let Some(reds) = reds.as_small().filter(|reds| *reds >= 0) else {
        return bif_badarg(c_p);
    };
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    // `reds > CONTEXT_REDS` is capped; BIF_RET2 bumps after the cap.
    let reds = reds.min(i64::from(crate::process::CONTEXT_REDS)) as i32;
    bump_reds(process, reds);
    crate::native_hooks::raw(Term::atom(atoms::TRUE))
}

/// `monitor/2`.
// Port of erts/emulator/beam/bif.c (monitor_2), OTP-29.1.1.
pub(crate) extern "C" fn monitor_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let args = crate::bif_table::bif_args::<2>(reg);
    let result = monitor(process, reg, &args);
    bif_ret(c_p, i, result)
}

/// `monitor/3`.
// Port of erts/emulator/beam/bif.c (monitor_3), OTP-29.1.1.
pub(crate) extern "C" fn monitor_3(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let args = crate::bif_table::bif_args::<3>(reg);
    let result = monitor(process, reg, &args);
    bif_ret(c_p, i, result)
}

/// `demonitor/1`.
// Port of erts/emulator/beam/bif.c (demonitor_1), OTP-29.1.1.
pub(crate) extern "C" fn demonitor_1(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let args = crate::bif_table::bif_args::<1>(reg);
    let result = demonitor(process, &args);
    bif_ret(c_p, i, result)
}

/// `demonitor/2`.
// Port of erts/emulator/beam/bif.c (demonitor_2), OTP-29.1.1.
pub(crate) extern "C" fn demonitor_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let args = crate::bif_table::bif_args::<2>(reg);
    let result = demonitor(process, &args);
    bif_ret(c_p, i, result)
}

/// `monitor(Type, Item [, Opts])`: `erts_monitor_opts` for `monitor/3`, then the type arms.
// Port of erts/emulator/beam/bif.c (monitor_3: erts_monitor_opts, am_badopt; monitor),
// OTP-29.1.1.
fn monitor(process: &mut Process, reg: *mut u64, args: &[Term]) -> Result<Term, VmError> {
    let (tag, alias_mode, priority) = if args.len() == 3 {
        crate::signals::monitor_options(args).map_err(|_| badarg_cause(3, atoms::BADOPT))?
    } else {
        (Term::atom(atoms::DOWN), None, false)
    };
    let (kind, target) = (args[0], args[1]);
    let me = process.self_pid().ok_or_else(badarg)?;
    if kind == Term::atom(atoms::PROCESS) {
        // `is_internal_pid`, then `is_atom` (a local name).
        if let Some(pid) = Pid::from_term(target) {
            return monitor_process(
                process,
                me,
                Some(pid),
                None,
                target,
                (tag, alias_mode, priority),
            );
        }
        if let Some(name) = target.as_atom() {
            let runtime = process.runtime.ok_or_else(badarg)?;
            let pid = runtime.reg.whereis_proc(name);
            let name = arinsal_term::global_atoms().text(name).map(str::to_owned);
            return monitor_process(
                process,
                me,
                pid,
                name.as_deref(),
                target,
                (tag, alias_mode, priority),
            );
        }
        // `is_external_pid` or `{Name, Node}` of another node: the distribution.
        if let Some(node) = crate::dist::remote_node(target)? {
            return monitor_remote_native(process, reg, args, node);
        }
        // `{Name, Node}` of this node is a local name.
        if let Some((name, _node)) = crate::dist::name_node_tuple(target)? {
            let runtime = process.runtime.ok_or_else(badarg)?;
            let pid = runtime.reg.whereis_proc_str(&name);
            return monitor_process(
                process,
                me,
                pid,
                Some(&name),
                target,
                (tag, alias_mode, priority),
            );
        }
        // A pid of another incarnation of this node never matches a live process.
        if matches!(
            arinsal_term::to_owned(target),
            Ok(arinsal_etf::OwnedTerm::Pid { .. })
        ) {
            return monitor_process(process, me, None, None, target, (tag, alias_mode, priority));
        }
        return Err(badarg());
    }
    if kind == Term::atom(atoms::PORT) {
        return crate::signals::monitor_port(process, me, target, tag, alias_mode);
    }
    if kind == Term::atom(atoms::TIME_OFFSET) {
        // Port of erts/emulator/beam/erl_time_sup.c (erts_monitor_time_offset), OTP-29.1.1.
        // There is no clock warp source in this runtime; the monitor is a reference.
        if target != Term::atom(atoms::CLOCK_SERVICE) {
            return Err(badarg());
        }
        let id = process.next_ref();
        return Ok(crate::signals::reference(process, id));
    }
    Err(badarg_cause(args.len(), atoms::BADTYPE))
}

/// The `local_process` arm of `monitor`: one `erts_monitor_create` for both halves, the origin
/// into `ERTS_P_MONITORS(c_p)`, the target half sent by `erts_proc_sig_send_monitor`; a target
/// that does not exist gets the `noproc` DOWN.
// Port of erts/emulator/beam/bif.c (monitor: local_process) and erl_proc_sig_queue.c
// (erts_proc_sig_send_monitor), OTP-29.1.1.
fn monitor_process(
    process: &mut Process,
    me: Pid,
    pid: Option<Pid>,
    name: Option<&str>,
    target: Term,
    (tag, alias_mode, priority): (Term, Option<AliasMode>, bool),
) -> Result<Term, VmError> {
    let id = process.next_ref();
    let ref_term = if alias_mode.is_some() {
        crate::signals::pid_reference(process, id, me)?
    } else {
        crate::signals::reference(process, id)
    };
    // No monitoring of self.
    if pid == Some(me) {
        return Ok(ref_term);
    }
    let info = if tag == Term::atom(atoms::DOWN) && name.is_none() {
        MonitorInfo::default()
    } else {
        crate::signals::monitor_info_for(tag, name)?
    };
    // `erts_proc_sig_send_monitor(c_p, ...)` keeps both `c_p` and its scheduler data at the
    // proc_queue_signal call, where a normal scheduler holds the monitor as pending_signal.
    if let Some(pid) = pid {
        let (origin, target_half) = crate::proc_create::create_monitor_with_reference_at(
            process.heap.alloc_ix(),
            prio_ml(
                crate::proc_create::monitor_reference(id, alias_mode, false),
                priority,
            ),
            me.data(),
            pid.data(),
            info,
            OriginMonitor::Process(crate::proc_create::OriginHalf),
        );
        process.monitors.insert(origin);
        // The target half is the signal node itself.
        let node = crate::proc_create::ProcessMonitorData::half_signal(target_half, me.into());
        let sent = arinsal_sched::erts_proc_sched_data(process, |_, esdp| {
            arinsal_sched::erts_proc_sig_send_signal_node(esdp, me, pid, node)
        })
        .ok_or_else(|| VmError::Unsupported("monitor: no scheduler data".into()))?;
        match sent {
            Ok(()) => {
                if priority {
                    // bif.c monitor `done:` (add_oflags & ERTS_ML_FLG_PRIO_ML).
                    process.prio_item_added(crate::receive::PrioItemType::Monitor);
                }
            }
            Err(error) => {
                let (cause, signal) = error.into_parts();
                if cause != arinsal_sched::Error::NoProcess {
                    return Err(VmError::Unsupported(format!("monitor: {cause}")));
                }
                let arinsal_sched::Signal::Monitor { half } = signal else {
                    unreachable!("rejected monitor send returns its target half");
                };
                crate::signals::send_noproc_down_half(process, me, pid, half)?;
            }
        }
    } else {
        crate::signals::send_noproc_down(
            process, me, id, name, pid, target, tag, alias_mode, priority,
        )?;
    }
    Ok(ref_term)
}

/// The monitor reference with `ERTS_ML_FLG_PRIO_ML` when the `priority` option was given
/// (bif.c erts_monitor_opts).
pub(crate) fn prio_ml(
    reference: crate::monitor_link::MonitorReference,
    priority: bool,
) -> crate::monitor_link::MonitorReference {
    if priority {
        reference.with_prio_ml()
    } else {
        reference
    }
}

/// The `remote_process` arm called from native code: `erts_dsig_prepare` needs the
/// scheduler's distribution state, reached through the process.
// Port of erts/emulator/beam/bif.c (monitor: remote_process, erts_dsig_prepare with
// `c_p`), OTP-29.1.1.
#[cold]
#[inline(never)]
fn monitor_remote_native(
    process: &mut Process,
    reg: *mut u64,
    args: &[Term],
    node: String,
) -> Result<Term, VmError> {
    // The call site a suspending BIF names (`c_p->i` at the call).
    crate::native_hooks::note_call_site(process, reg);
    let result = arinsal_sched::erts_proc_sched_data(process, |process, esdp| {
        arinsal_sched::RunCtx::with_current(esdp, |ctx| {
            crate::dist::monitor_remote(process, ctx, args, node)
        })
    })
    .flatten()
    .ok_or_else(|| VmError::Unsupported("monitor: no scheduler data".into()))?;
    process.native_call_pc = 0;
    result
}

/// `demonitor(Ref [, Opts])`: the option list walked in place, then `demonitor` by the type
/// of the origin found in `ERTS_P_MONITORS(c_p)`; a flush of a monitor already gone traps to
/// `erts_internal:flush_monitor_messages/3`.
// Port of erts/emulator/beam/bif.c (demonitor, demonitor_1, demonitor_2), OTP-29.1.1.
fn demonitor(process: &mut Process, args: &[Term]) -> Result<Term, VmError> {
    let reference = args[0];
    let (flush, info) = match args.get(1) {
        Some(options) => crate::signals::demonitor_flags(*options).ok_or_else(badarg)?,
        None => (false, false),
    };
    let id = crate::signals::ref_id(reference).ok_or_else(badarg)?;
    let me = process.self_pid().ok_or_else(badarg)?;
    // `am_true` / `am_false` of erts `demonitor`: whether a monitor was removed.
    let was_active = match crate::signals::demonitor_origin(process, id) {
        OriginDemonitor::Alias | OriginDemonitor::Missing => false,
        // ERTS_MON_TYPE_PROC: the origin half itself is the demonitor signal
        // (erts_proc_sig_send_demonitor).
        OriginDemonitor::Process(origin) => {
            let target = Pid::from_data(origin.view().other());
            let node = crate::proc_create::ProcessMonitorData::half_signal(origin, me.into());
            let sent = arinsal_sched::erts_proc_sched_data(process, |_, esdp| {
                arinsal_sched::erts_proc_sig_send_signal_node(esdp, me, target, node)
            })
            .ok_or_else(|| VmError::Unsupported("demonitor: no scheduler data".into()))?;
            let _ = sent;
            true
        }
        // ERTS_MON_TYPE_PORT: `erts_port_demonitor`; ERTS_MON_TYPE_DIST_PORT: released.
        OriginDemonitor::Port(port_id, origin) => {
            if let (Some(port_id), Some(origin)) = (port_id, origin) {
                crate::port::demonitor_port(process, me, port_id, origin);
            }
            true
        }
        // ERTS_MON_TYPE_DIST_PROC: erts_dsig_send_demonitor.
        OriginDemonitor::Distributed(origin) => {
            if let Some(cold) = process.cold.as_mut() {
                cold.dist_monitors.remove(&id);
            }
            crate::dist::demonitor_remote(process.runtime, me, origin);
            true
        }
    };
    // demonitor_1 returns `true` either way; demonitor_2 `false` for `am_false` with `info`.
    let result = Term::atom(if info && !was_active {
        atoms::FALSE
    } else {
        atoms::TRUE
    });
    if flush && !was_active {
        return Err(crate::signals::flush_monitor_trap(reference, result));
    }
    Ok(result)
}

/// `BIF_ERROR(c_p, BADARG | EXF_HAS_EXT_INFO)` with `c_p->fvalue = cause`, for `module:function`.
pub(crate) fn badarg_ext(
    module: arinsal_term::Atom,
    function: &str,
    arity: usize,
    cause: Term,
) -> VmError {
    let mut trap = crate::exceptions::Trap::error(Term::atom(atoms::BADARG));
    let function = crate::atom_cache::put(function)
        .as_atom()
        .expect("BIF name is an atom");
    trap.top = Some(crate::stacktrace::TopFrame::BifRegisters {
        module,
        function,
        arity,
        info: crate::stacktrace::BifErrorInfo::Cause(cause),
    });
    VmError::Trap(trap)
}

/// `make_fun/3`: `BIF_RET(ep->lambda)` of the export, made a stub when it does not exist.
// Port of erts/emulator/beam/bif.c (make_fun_3), OTP-29.1.1.
pub(crate) extern "C" fn make_fun_3(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let [module, function, arity] = bif_args::<3>(reg);
    let (Some(module), Some(function), Some(arity)) =
        (module.as_atom(), function.as_atom(), arity.as_small())
    else {
        return bif_badarg(c_p);
    };
    // `arity < 0 || arity > MAX_ARG`.
    let Ok(arity) = u32::try_from(arity) else {
        return bif_badarg(c_p);
    };
    if arity > u32::from(u8::MAX) {
        return bif_badarg(c_p);
    }
    // erts_export_get_or_make_stub, then `BIF_RET(ep->lambda)`: the export's shared literal
    // fun, built at its first request.
    crate::native_hooks::raw(arinsal_term::export_lambda(module, function, arity))
}

/// `self/0`: `c_p->common.id`, already the tagged pid on the header.
// Port of erts/emulator/beam/bif.c (self_0), OTP-29.1.1.
pub(crate) extern "C" fn self_0(c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    process.heap.abi.self_pid
}

/// `group_leader/0`: `BIF_RET(BIF_P->group_leader)`.
// Port of erts/emulator/beam/bif.c (group_leader_0), OTP-29.1.1.
pub(crate) extern "C" fn group_leader_0(c_p: *mut ProcessHeader, _reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let result = process
        .self_pid()
        .and_then(|me| process.group_leader_pid(me).to_term())
        .ok_or_else(badarg);
    bif_ret(c_p, i, result)
}

/// `erts_internal:group_leader/2`: sets the group leader of the caller itself, or of another
/// process whose main lock it would have to take; that one is reported busy (`false`) and the
/// Erlang wrapper `erlang:group_leader/2` sends the `group_leader/3` signal instead.
// Port of erts/emulator/beam/bif.c (erts_internal_group_leader_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_group_leader_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [leader, target] = crate::bif_table::bif_args::<2>(reg);
    let result = group_leader_2(process, leader, target);
    bif_ret(c_p, i, result)
}

fn group_leader_2(process: &mut Process, leader: Term, target: Term) -> Result<Term, VmError> {
    let (Some(leader), Some(pid)) = (Pid::from_term(leader), Pid::from_term(target)) else {
        return Ok(Term::atom(atoms::BADARG));
    };
    if Some(pid) == process.self_pid() {
        crate::natives::proc::set_group_leader(process, leader)?;
        return Ok(Term::atom(atoms::TRUE));
    }
    // erts_try_lock_sig_free_proc: a process that does not exist is `badarg`; any other is
    // treated as ERTS_PROC_LOCK_BUSY.
    if !crate::natives::proc::live(process, pid)? {
        return Ok(Term::atom(atoms::BADARG));
    }
    Ok(Term::atom(atoms::FALSE))
}

/// `process_flag/2`.
// Port of erts/emulator/beam/bif.c (process_flag_2), OTP-29.1.1.
pub(crate) extern "C" fn process_flag_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [flag, value] = crate::bif_table::bif_args::<2>(reg);
    let result = process_flag(process, reg, flag, value);
    bif_ret(c_p, i, result)
}

/// The arms of `process_flag_2`, then `process_flag_aux` (`save_calls`). The scheduling arms
/// change the process struct the scheduler reads (its user priority, run queue binding and
/// signal buffers) through the process itself, as erts changes them on `BIF_P`.
// Port of erts/emulator/beam/bif.c (process_flag_2, process_flag_aux), OTP-29.1.1.
fn process_flag(
    process: &mut Process,
    reg: *mut u64,
    flag: Term,
    value: Term,
) -> Result<Term, VmError> {
    // Port of erts/emulator/beam/bif.c:2028-2237 (process_flag_2): compare BIF_ARG_1 to
    // each `am_*` in order. `trap_exit` is `BIF_P->flags & F_TRAP_EXIT`, not a string table.
    if flag == Term::atom(atoms::ASYNC_DIST) {
        let old = process.heap.has_flag(arinsal_term::pflags::F_ASYNC_DIST);
        if value == Term::atom(atoms::FALSE) {
            process
                .heap
                .set_flag(arinsal_term::pflags::F_ASYNC_DIST, false);
        } else if value == Term::atom(atoms::TRUE) {
            process
                .heap
                .set_flag(arinsal_term::pflags::F_ASYNC_DIST, true);
        } else {
            return Err(badarg());
        }
        return Ok(Term::atom(if old { atoms::TRUE } else { atoms::FALSE }));
    }
    if flag == Term::atom(atoms::ERROR_HANDLER) {
        return crate::natives::proc::flag(process, atoms::ERROR_HANDLER, value);
    }
    if flag == Term::atom(atoms::PRIORITY) {
        let old = crate::natives::proc::flag(process, atoms::PRIORITY, value)?;
        let priority = arinsal_term::global_atoms()
            .text(value.as_atom().ok_or_else(badarg)?)
            .and_then(crate::natives::proc::scheduler_priority)
            .ok_or_else(badarg)?;
        if let Some(probe) = process.signal_probe() {
            probe.set_user_priority(priority, crate::signals::delayed_gc_qmask(process));
        }
        return Ok(old);
    }
    if flag == Term::atom(atoms::TRAP_EXIT) {
        let old = process.trap_exit();
        if value == Term::atom(atoms::TRUE) {
            process.set_trap_exit(true);
        } else if value == Term::atom(atoms::FALSE) {
            process.set_trap_exit(false);
        } else {
            return Err(badarg());
        }
        return Ok(Term::atom(if old { atoms::TRUE } else { atoms::FALSE }));
    }
    if flag == Term::atom(atoms::SCHEDULER) {
        let scheduler_count = process
            .runtime
            .ok_or_else(badarg)?
            .scheduler()?
            .scheduler_count();
        let sched = value
            .as_small()
            .filter(|&sched| sched >= 0 && sched as usize <= scheduler_count)
            .ok_or_else(badarg)? as usize;
        let (old, moves) = process
            .signal_probe()
            .map_or((0, false), |probe| probe.bind_scheduler(sched));
        let old_value = Term::small(old as i64).ok_or_else(badarg)?;
        if moves {
            // ERTS_BIF_YIELD_RETURN_X(BIF_P, old_value, am_scheduler).
            crate::bif_traps::vbump_all_reds(process);
            return Err(VmError::TrapExport(crate::ExportTrap::new(
                crate::natives::sys::bif_return_trap_export(),
                vec![old_value, flag],
            )));
        }
        return Ok(old_value);
    }
    if flag == Term::atom(atoms::FULLSWEEP_AFTER) {
        return crate::natives::proc::flag(process, atoms::FULLSWEEP_AFTER, value);
    }
    if flag == Term::atom(atoms::MIN_HEAP_SIZE) {
        return crate::natives::proc::flag(process, atoms::MIN_HEAP_SIZE, value);
    }
    if flag == Term::atom(atoms::MIN_BIN_VHEAP_SIZE) {
        return crate::natives::proc::flag(process, atoms::MIN_BIN_VHEAP_SIZE, value);
    }
    if flag == Term::atom(atoms::MAX_HEAP_SIZE) {
        return crate::natives::proc::max_heap_flag(process, value);
    }
    if flag == Term::atom(atoms::MESSAGE_QUEUE_DATA) {
        // erts_change_message_queue_management.
        let off_heap = if value == Term::atom(atoms::OFF_HEAP) {
            true
        } else if value == Term::atom(atoms::ON_HEAP) {
            false
        } else {
            return Err(badarg());
        };
        let previous = process.cold.as_ref().is_some_and(|cold| cold.off_heap_msgq);
        process.set_off_heap_msgq(off_heap);
        return Ok(Term::atom(if previous {
            atoms::OFF_HEAP
        } else {
            atoms::ON_HEAP
        }));
    }
    if flag == Term::atom(atoms::SENSITIVE) {
        // Port of erts/emulator/beam/bif.c:2173-2197 (am_sensitive): F_SENSITIVE in
        // ERTS_P_ALL_TRACE_FLAGS(BIF_P), written with BIF_P's locks held.
        let on = if value == Term::atom(atoms::TRUE) {
            true
        } else if value == Term::atom(atoms::FALSE) {
            false
        } else {
            return Err(badarg());
        };
        let old = with_sched(process, reg, |_vm, _process, ctx| {
            crate::trace::set_sensitive(ctx, on)
        })?;
        let old = Term::atom(if old { atoms::TRUE } else { atoms::FALSE });
        // BIF_RET2(old_value, CONTEXT_REDS): rescheduled at once so the setting takes
        // effect.
        process.heap.abi.fcalls = (process.heap.abi.fcalls - CONTEXT_REDS).max(0);
        return Ok(old);
    }
    if flag == Term::atom(atoms::MONITOR_NODES) {
        return monitor_nodes(process, value, None);
    }
    // SAFETY: `flag` is a live term of the caller's heap (BIF_ARG_1).
    if let Some(tuple) = unsafe { flag.tuple_ref() }
        && tuple.len() == 2
        && tuple.get(0) == Some(Term::atom(atoms::MONITOR_NODES))
    {
        let options = tuple.get(1).expect("2-tuple");
        return monitor_nodes(process, value, Some(options));
    }
    // process_flag_aux: `c_p->fvalue = am_none` for save_calls, else `am_badopt`.
    if flag == Term::atom(atoms::SAVE_CALLS) {
        return crate::natives::proc::save_calls_flag(process, value);
    }
    Err(badarg_ext(
        atoms::ERLANG,
        "process_flag",
        2,
        Term::atom(atoms::BADOPT),
    ))
}

/// `CONTEXT_REDS`.
const CONTEXT_REDS: i32 = 4000;

/// `erts_monitor_nodes(c_p, on, options)`: the previous count of node monitors of the caller.
// Port of erts/emulator/beam/dist.c (erts_monitor_nodes), OTP-29.1.1.
fn monitor_nodes(
    process: &mut Process,
    value: Term,
    options: Option<Term>,
) -> Result<Term, VmError> {
    let enabled = if value == Term::atom(atoms::TRUE) {
        true
    } else if value == Term::atom(atoms::FALSE) {
        false
    } else {
        return Err(badarg());
    };
    let options = match options {
        None => crate::node_tables::NodeMonitorOptions::default(),
        Some(options) => {
            let options = arinsal_term::to_owned(options).map_err(|_| badarg())?;
            crate::node_tables::parse_nodes_monitor_options(&options).map_err(|_| badarg())?
        }
    };
    let me = process.self_pid().ok_or_else(badarg)?;
    let mut nodes = crate::node_tables::lock();
    let previous = nodes.monitor_nodes(me, options, enabled);
    if enabled
        && let Some(runtime) = process.runtime.as_ref()
        && !runtime.publish_proc_flag(me, arinsal_sched::proc_flags::NODE_MON)
    {
        nodes.monitor_nodes(me, options, false);
    }
    drop(nodes);
    let count = process.cold.as_ref().map_or(0, |cold| cold.monitor_nodes);
    process.cold_mut().monitor_nodes = if enabled {
        count.saturating_add(1)
    } else {
        count.saturating_sub(1)
    };
    Term::small(previous as i64).ok_or_else(badarg)
}

/// `erlang:'!'/2` (`ebif_bang_2`): `erl_send`.
// Port of erts/emulator/beam/bif.c (ebif_bang_2), OTP-29.1.1.
pub(crate) extern "C" fn ebif_bang_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    erl_send(c_p, reg, i)
}

/// `send/2`: `erl_send`. The `send` instruction calls it through the `send/2` export
/// (`emit_send`).
// Port of erts/emulator/beam/bif.c (send_2) and jit/arm/instr_bif.cpp (emit_send), OTP-29.1.1.
pub(crate) extern "C" fn send_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    erl_send(c_p, reg, i)
}

/// `erl_send(c_p, reg, BIF_ARG_1, BIF_ARG_2)`: `do_send`, then `ERTS_VBUMP_REDS(p, 4)` and the
/// message as the value, or `ERTS_BIF_PREP_YIELD_RETURN` when that used up the slice.
// Port of erts/emulator/beam/bif.c (erl_send), OTP-29.1.1.
#[inline(always)]
fn erl_send(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [to, msg] = crate::bif_table::bif_args::<2>(reg);
    let mut refp = Term::NIL;
    let mut ctxp = None;
    let result = do_send(
        process,
        reg,
        to,
        msg,
        SendOptions::default(),
        &mut refp,
        &mut ctxp,
    );
    let result = if result >= 0 {
        send_return(process, msg)
    } else {
        match result {
            SEND_NOCONNECT => Ok(msg),
            // The sender is suspended on the busy port; the send is redone through the send/2
            // export once it is resumed.
            SEND_YIELD => Err(send_yield(
                process,
                crate::bif_table::BIF_ERLANG_SEND_2,
                vec![to, msg],
            )),
            SEND_YIELD_RETURN => send_yield_return(process, msg),
            SEND_AWAIT_RESULT => send_await_result(process, refp, msg, msg),
            SEND_BADARG => Err(badarg()),
            SEND_SYSTEM_LIMIT => Err(VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT)),
            SEND_USER_ERROR => Err(VmError::Freason(arinsal_term::exc::EXC_ERROR)),
            SEND_INTERNAL_ERROR => Err(VmError::Freason(arinsal_term::exc::EXC_INTERNAL_ERROR)),
            SEND_YIELD_CONTINUE => send_yield_continue(
                process,
                ctxp.expect("SEND_YIELD_CONTINUE carries its dist context"),
                msg,
            ),
            _ => unreachable!("invalid send result code {result}"),
        }
    };
    bif_ret(c_p, i, result)
}

/// `SEND_YIELD_CONTINUE`: `BUMP_ALL_REDS`, then `BIF_TRAP1` to `dsend_continue_trap_export`
/// with the send context.
// Port of erts/emulator/beam/bif.c (erl_send, send_3: SEND_YIELD_CONTINUE), OTP-29.1.1.
#[cold]
#[inline(never)]
fn send_yield_continue(
    process: &mut Process,
    ctx: crate::dist::DsigSendContext,
    return_term: Term,
) -> Result<Term, VmError> {
    process.heap.abi.fcalls = 0;
    let trap = crate::bif_traps::dsend_export_trap(process, ctx, return_term)
        .map_err(|_| VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT))?;
    Err(VmError::TrapExport(trap))
}

/// `erts_internal:dsend_continue_trap/1`, the hidden trap export a fragmented distributed send
/// traps to: resume `erts_dsig_send` on the context in the magic binary, and trap again while
/// fragments remain. Collection stays disabled while the send is parked.
// Port of erts/emulator/beam/bif.c:2806-2843 (dsend_continue_trap_1), OTP-29.1.1.
pub(crate) extern "C" fn dsend_continue_trap_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [context] = bif_args::<1>(reg);
    let Some(sender) = process.self_pid() else {
        return bif_badarg(c_p);
    };
    let outcome = context
        .with_magic_payload_mut::<crate::bif_traps::TrapContext<crate::dist::DsigSendContext>, _>(
            |ctx| {
                let ctx = &mut ctx.0;
                let result = crate::dist::dsend_continue(process, ctx, sender).ok()?;
                Some((result, ctx.return_term()))
            },
        )
        .flatten();
    let Some((result, return_term)) = outcome else {
        process.set_gc_enabled(true);
        return bif_badarg(c_p);
    };
    let result = match result {
        crate::dist::DsendContinue::Done => {
            process.set_gc_enabled(true);
            Ok(return_term)
        }
        crate::dist::DsendContinue::Yield { no_suspend: true } => {
            process.set_gc_enabled(true);
            Ok(Term::atom(atoms::NOSUSPEND))
        }
        crate::dist::DsendContinue::Yield { no_suspend: false } => {
            // ERTS_BIF_YIELD_RETURN(BIF_P, ctx->return_term).
            process.set_gc_enabled(true);
            crate::bif_traps::vbump_all_reds(process);
            Err(VmError::TrapExport(crate::ExportTrap::new(
                crate::natives::sys::bif_return_trap_export(),
                vec![return_term, Term::atom(atoms::UNDEFINED)],
            )))
        }
        crate::dist::DsendContinue::TooLarge => {
            // ERTS_DSIG_SEND_TOO_LRG: erts_set_gc_state(BIF_P, 1); BIF_ERROR(SYSTEM_LIMIT).
            process.set_gc_enabled(true);
            Err(VmError::Trap(crate::exceptions::Trap::error(Term::atom(
                atoms::SYSTEM_LIMIT,
            ))))
        }
        crate::dist::DsendContinue::Continue => {
            // BUMP_ALL_REDS(BIF_P); BIF_TRAP1(&dsend_continue_trap_export, BIF_P, BIF_ARG_1).
            process.heap.abi.fcalls = 0;
            let mut trap =
                crate::ExportTrap::new(crate::bif_traps::dsend_continue_export(), vec![context]);
            trap.gc_disabled = true;
            Err(VmError::TrapExport(trap))
        }
    };
    bif_ret(c_p, i, result)
}

/// `result >= 0`: `ERTS_VBUMP_REDS(p, 4)`, then the value, or `ERTS_BIF_PREP_YIELD_RETURN`
/// (`bif_return_trap/2`) when the send used up the slice (`ERTS_IS_PROC_OUT_OF_REDS`).
// Port of erts/emulator/beam/bif.c (erl_send, send_3: yield_return) and bif.h
// (ERTS_VBUMP_REDS, ERTS_IS_PROC_OUT_OF_REDS), OTP-29.1.1.
#[inline(always)]
fn send_return(process: &mut Process, value: Term) -> Result<Term, VmError> {
    crate::native_helpers::vbump_reds(process, 4);
    if process.heap.abi.fcalls > 0 {
        return Ok(value);
    }
    send_yield_return(process, value)
}

/// `ERTS_BIF_PREP_YIELD_RETURN(retval, p, value)`: `ERTS_VBUMP_ALL_REDS`, then the value
/// through `bif_return_trap/2`.
// Port of erts/emulator/beam/bif.h (ERTS_BIF_PREP_YIELD_RETURN_X), OTP-29.1.1.
#[cold]
#[inline(never)]
fn send_yield_return(process: &mut Process, value: Term) -> Result<Term, VmError> {
    crate::bif_traps::vbump_all_reds(process);
    Err(VmError::TrapExport(crate::ExportTrap::new(
        crate::natives::sys::bif_return_trap_export(),
        vec![value, Term::atom(atoms::UNDEFINED)],
    )))
}

/// Trap to the preloaded `erts_internal:await_port_send_result/3` export with the reference
/// and the BIF-specific busy and success values.
// Port of erts/emulator/beam/bif.c (`erl_send`, `send_3`: SEND_AWAIT_RESULT) and
// erts/preloaded/src/erts_internal.erl (`await_port_send_result/3`), OTP-29.1.1.
#[cold]
#[inline(never)]
fn send_await_result(
    _process: &mut Process,
    reference: Term,
    busy: Term,
    ok: Term,
) -> Result<Term, VmError> {
    let entry = crate::export::active_export_entry((
        atoms::ERTS_INTERNAL,
        atoms::AWAIT_PORT_SEND_RESULT,
        3,
    ))
    .expect("erts_internal:await_port_send_result/3 is preloaded")
    .as_ref();
    Err(VmError::TrapExport(crate::ExportTrap::new(
        entry,
        vec![reference, busy, ok],
    )))
}

/// `do_send`: every local destination (internal pid, alias, registered name, `{Name, node()}`,
/// port) is sent from `c_p`; only `remote_send` reaches the scheduler's distribution state.
/// A sender with trace hooks (`trace_send`, seq trace, `save_calls`) evaluates them with the
/// scheduler's data, which Arinsal's trace evaluation needs.
// Port of erts/emulator/beam/bif.c (do_send, remote_send), OTP-29.1.1.
const SEND_NOCONNECT: isize = -1;
const SEND_YIELD: isize = -2;
const SEND_YIELD_RETURN: isize = -3;
const SEND_BADARG: isize = -4;
const SEND_USER_ERROR: isize = -5;
const SEND_INTERNAL_ERROR: isize = -6;
const SEND_AWAIT_RESULT: isize = -7;
const SEND_YIELD_CONTINUE: isize = -8;
const SEND_SYSTEM_LIMIT: isize = -9;

// Port of erts/emulator/beam/bif.c (`do_send`), OTP-29.1.1.
#[inline(always)]
fn do_send(
    process: &mut Process,
    reg: *mut u64,
    to: Term,
    msg: Term,
    opts: SendOptions,
    refp: &mut Term,
    ctxp: &mut Option<crate::dist::DsigSendContext>,
) -> isize {
    let result = if !crate::trace::send_hooks_idle(process) {
        do_send_hooked(process, reg, to, msg, opts, refp, ctxp)
    } else if !opts.priority
        && let Some(pid) = Pid::from_term(to)
    {
        let Some(sender) = process.self_pid() else {
            return SEND_INTERNAL_ERROR;
        };
        process.send_to_pid_idle(sender, pid, msg);
        return 0;
    } else {
        match crate::dist::is_remote_target(to) {
            Ok(true) => remote_send(process, reg, to, msg, opts, ctxp),
            Ok(false) => do_send_local(process, to, msg, opts, refp),
            Err(error) => Err(error),
        }
    };
    result.unwrap_or_else(send_code_from_error)
}

/// The local arms of `do_send` other than an internal pid without `priority`: an alias, a
/// registered name, `{Name, node()}`, a port (`port_common`, with `nosuspend`).
// Port of erts/emulator/beam/bif.c (do_send: is_internal_ref, is_atom, is_internal_port,
// is_tuple with `dep == erts_this_dist_entry`, port_common), OTP-29.1.1.
fn do_send_local(
    process: &mut Process,
    to: Term,
    msg: Term,
    opts: SendOptions,
    refp: &mut Term,
) -> Result<isize, VmError> {
    let sent = process.send_message_prio(None, None, to, msg, opts.priority, !opts.nosuspend)?;
    Ok(send_code_from_port(sent, refp))
}

/// `do_send` of a sender with trace hooks: `trace_send`, the seq trace token and
/// `save_calls(p, &exp_send)`, evaluated with the scheduler's data.
// Port of erts/emulator/beam/bif.c (do_send: trace_send, save_calls), OTP-29.1.1.
#[cold]
#[inline(never)]
fn do_send_hooked(
    process: &mut Process,
    reg: *mut u64,
    to: Term,
    msg: Term,
    opts: SendOptions,
    refp: &mut Term,
    ctxp: &mut Option<crate::dist::DsigSendContext>,
) -> Result<isize, VmError> {
    if crate::trace::saves_calls(process) {
        crate::trace::save_call(process, crate::trace::SavedCall::Send);
    }
    if crate::dist::is_remote_target(to)? {
        return remote_send(process, reg, to, msg, opts, ctxp);
    }
    with_sched(process, reg, |vm, process, ctx| {
        let sent = process.send_message_prio(
            Some(vm),
            Some(ctx),
            to,
            msg,
            opts.priority,
            !opts.nosuspend,
        )?;
        Ok(send_code_from_port(sent, refp))
    })?
}

/// `remote_send`: the distribution entry is the scheduler's (`erts_dsig_prepare` with
/// `esdp`). `SEND_NOCONNECT` and a `nosuspend` busy entry come back as errors `send_3` maps.
// Port of erts/emulator/beam/bif.c (remote_send), OTP-29.1.1.
#[cold]
#[inline(never)]
fn remote_send(
    process: &mut Process,
    reg: *mut u64,
    to: Term,
    msg: Term,
    opts: SendOptions,
    ctxp: &mut Option<crate::dist::DsigSendContext>,
) -> Result<isize, VmError> {
    use crate::dist::RemoteSendOutcome;
    with_sched(
        process,
        reg,
        |_vm, process, ctx| match crate::dist::try_remote_send_with_options(
            process,
            ctx,
            to,
            msg,
            !opts.noconnect,
            !opts.nosuspend,
            true,
            opts.priority,
        )? {
            RemoteSendOutcome::Sent => {
                crate::trace::emit_process(
                    process,
                    ctx.pid(),
                    crate::trace::SEND,
                    "send",
                    &[msg, to],
                );
                Ok(0)
            }
            RemoteSendOutcome::Continue(send_ctx) => {
                crate::trace::emit_process(
                    process,
                    ctx.pid(),
                    crate::trace::SEND,
                    "send",
                    &[msg, to],
                );
                *ctxp = Some(send_ctx);
                Ok(SEND_YIELD_CONTINUE)
            }
            RemoteSendOutcome::Yield => Ok(SEND_YIELD_RETURN),
            RemoteSendOutcome::NotConnected => Ok(SEND_NOCONNECT),
            RemoteSendOutcome::WouldSuspend => Ok(SEND_YIELD),
            RemoteSendOutcome::NotRemote => Err(badarg()),
        },
    )?
}

/// `port_common`'s `erts_port_command` outcome and `do_send` error translation.
// Port of erts/emulator/beam/bif.c (do_send: port_common), OTP-29.1.1.
#[inline(always)]
fn send_code_from_port(sent: crate::port::PortSend, _refp: &mut Term) -> isize {
    match sent {
        crate::port::PortSend::Sent => 0,
        crate::port::PortSend::SentSuspended => SEND_YIELD_RETURN,
        crate::port::PortSend::Busy => SEND_YIELD,
    }
}

/// Convert the existing scheduler/helper errors to the `SEND_*` result consumed by `erl_send`.
// Port of erts/emulator/beam/bif.c (do_send result codes), OTP-29.1.1.
fn send_code_from_error(error: VmError) -> isize {
    match error {
        VmError::Trap(_) => SEND_BADARG,
        VmError::Freason(reason) if reason == arinsal_term::exc::EXC_SYSTEM_LIMIT => {
            SEND_SYSTEM_LIMIT
        }
        VmError::Freason(reason) if reason == arinsal_term::exc::EXC_ERROR => SEND_USER_ERROR,
        VmError::Yield => SEND_YIELD,
        _ => SEND_INTERNAL_ERROR,
    }
}

/// `send/3`: the option list, then `do_send` with its `connect`/`suspend`/`prio` flags.
// Port of erts/emulator/beam/bif.c (send_3), OTP-29.1.1.
pub(crate) extern "C" fn send_3(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [to, msg, list] = crate::bif_table::bif_args::<3>(reg);
    let Some(opts) = send_options(list) else {
        // `BIF_P->fvalue = am_badopt; BADARG | EXF_HAS_EXT_INFO`.
        let error = badarg_ext(atoms::ERLANG, "send", 3, Term::atom(atoms::BADOPT));
        return bif_ret(c_p, i, Err(error));
    };
    let ok = Term::atom(atoms::OK);
    let mut refp = Term::NIL;
    let mut ctxp = None;
    let code = do_send(process, reg, to, msg, opts, &mut refp, &mut ctxp);
    let result = if code >= 0 {
        send_return(process, ok)
    } else {
        match code {
            SEND_NOCONNECT => Ok(Term::atom(if opts.noconnect {
                atoms::NOCONNECT
            } else {
                atoms::OK
            })),
            SEND_YIELD if opts.nosuspend => Ok(Term::atom(atoms::NOSUSPEND)),
            SEND_YIELD => Err(send_yield(
                process,
                crate::bif_table::BIF_ERLANG_SEND_3,
                vec![to, msg, list],
            )),
            SEND_YIELD_RETURN if opts.nosuspend => Ok(Term::atom(atoms::NOSUSPEND)),
            SEND_YIELD_RETURN => send_yield_return(process, ok),
            SEND_AWAIT_RESULT => send_await_result(process, refp, Term::atom(atoms::NOSUSPEND), ok),
            SEND_BADARG => Err(badarg()),
            SEND_SYSTEM_LIMIT => Err(VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT)),
            SEND_USER_ERROR => Err(VmError::Freason(arinsal_term::exc::EXC_ERROR)),
            SEND_INTERNAL_ERROR => Err(VmError::Freason(arinsal_term::exc::EXC_INTERNAL_ERROR)),
            SEND_YIELD_CONTINUE => send_yield_continue(
                process,
                ctxp.expect("SEND_YIELD_CONTINUE carries its dist context"),
                ok,
            ),
            _ => unreachable!("invalid send result code {code}"),
        }
    };
    bif_ret(c_p, i, result)
}

/// `ERTS_BIF_PREP_YIELD2(retval, BIF_TRAP_EXPORT(BIF_send_2), p, to, msg)` (`YIELD3` with the
/// options for `send/3`): `ERTS_VBUMP_ALL_REDS`, then a trap to the BIF's own export, which
/// the process runs again once the busy port resumes it.
// Port of erts/emulator/beam/bif.c (erl_send, send_3: SEND_YIELD) and bif.h
// (ERTS_BIF_PREP_YIELD2, ERTS_BIF_PREP_YIELD3), OTP-29.1.1.
#[cold]
#[inline(never)]
fn send_yield(process: &mut Process, bif_number: usize, args: Vec<Term>) -> VmError {
    crate::bif_traps::vbump_all_reds(process);
    VmError::TrapExport(crate::ExportTrap::new(
        crate::bif_table::trap_export(bif_number),
        args,
    ))
}

/// The options `send_3` reads.
#[derive(Clone, Copy, Default)]
struct SendOptions {
    noconnect: bool,
    nosuspend: bool,
    priority: bool,
}

/// `send_3`'s option loop: a proper list of `noconnect`, `nosuspend` and `priority`.
// Port of erts/emulator/beam/bif.c (send_3: the option loop), OTP-29.1.1.
fn send_options(list: Term) -> Option<SendOptions> {
    let mut options = SendOptions::default();
    let mut bad = false;
    crate::signals::each_list_item(list, |option| match option.as_atom() {
        Some(atom) if atom == atoms::NOCONNECT => options.noconnect = true,
        Some(atom) if atom == atoms::NOSUSPEND => options.nosuspend = true,
        Some(atom) if atom == atoms::PRIORITY => options.priority = true,
        _ => bad = true,
    })?;
    (!bad).then_some(options)
}

/// `erts_proc_sched_data(c_p)` for a BIF arm that needs it. The call site a suspending BIF
/// names (`c_p->i` at the call) is recorded first.
// Port of erts/emulator/beam/erl_process.h (erts_proc_sched_data), OTP-29.1.1.
pub(crate) fn with_sched<R>(
    c_p: &mut Process,
    reg: *mut u64,
    f: impl FnOnce(&mut Vm, &mut Process, &mut RunCtx<'_, crate::Process>) -> R,
) -> Result<R, VmError> {
    crate::native_hooks::note_call_site(c_p, reg);
    let result = arinsal_sched::erts_proc_sched_data(c_p, |c_p, esdp| {
        // OTP BIFs pass their `c_p` directly to signal and RPC operations. Its saved probe
        // names that same process; selecting `esdp.current_process` would replace the caller.
        c_p.signal_probe()
            .copied()
            .map(|probe| esdp.with_c_p(&probe, c_p, |c_p, ctx| f(&mut Vm {}, c_p, ctx)))
    })
    .flatten()
    .ok_or_else(|| VmError::Unsupported("BIF: c_p has no scheduler process context".into()));
    c_p.native_call_pc = 0;
    result
}

/// `(c_p, reg, I)` entry whose body only needs the process.
pub(crate) fn bif_process<const N: usize>(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
    body: impl FnOnce(&mut Process, [Term; N]) -> Result<Term, VmError>,
) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let args = bif_args::<N>(reg);
    bif_ret(c_p, i, body(process, args))
}

/// `(c_p, reg, I)` entry that reaches `esdp` through `erts_proc_sched_data(c_p)`.
pub(crate) fn bif_sched<const N: usize>(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
    body: impl FnOnce(
        &mut Vm,
        &mut Process,
        &mut RunCtx<'_, crate::Process>,
        [Term; N],
    ) -> Result<Term, VmError>,
) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let args = bif_args::<N>(reg);
    let result = with_sched(process, reg, |vm, process, ctx| {
        body(vm, process, ctx, args)
    })
    .unwrap_or_else(Err);
    bif_ret(c_p, i, result)
}

/// `link/1`.
// Port of erts/emulator/beam/bif.c (link_1), OTP-29.1.1.
pub(crate) extern "C" fn link_1(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [other] = crate::bif_table::bif_args::<1>(reg);
    let result = link_opt(process, reg, other, Term::NIL, 1);
    bif_ret(c_p, i, result)
}

/// `link/2`.
// Port of erts/emulator/beam/bif.c (link_2), OTP-29.1.1.
pub(crate) extern "C" fn link_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [other, opts] = crate::bif_table::bif_args::<2>(reg);
    let result = link_opt(process, reg, other, opts, 2);
    bif_ret(c_p, i, result)
}

/// `erts_link_opts`: whether `priority` is in the proper option list, `None` for a bad list.
// Port of erts/emulator/beam/bif.c (erts_link_opts), OTP-29.1.1.
pub(crate) fn erts_link_opts(opts: Term) -> Option<bool> {
    let mut priority = false;
    let mut bad = false;
    crate::signals::each_list_item(opts, |opt| {
        if opt == Term::atom(atoms::PRIORITY) {
            priority = true;
        } else {
            bad = true;
        }
    })?;
    (!bad).then_some(priority)
}

/// The id kinds `link_opt`, `unlink_1` and `send_exit_signal_bif` tell apart after the internal
/// pid and port arms.
enum External {
    /// `is_external_pid` (or ref) of another node: the distribution.
    Remote(String),
    /// An id of an old incarnation of this node (`dep == erts_this_dist_entry`).
    ThisNode,
    /// Not an id of this kind.
    No,
}

/// `is_external_pid(id)` (`ref` too when `refs`), or `is_external_port(id)` when `port`, with
/// its dist entry.
fn external(id: Term, refs: bool, port: bool) -> External {
    if id.is_immed() {
        return External::No;
    }
    let owned = arinsal_term::to_owned(id);
    let node = match &owned {
        Ok(arinsal_etf::OwnedTerm::Pid { node, .. }) => node.clone(),
        Ok(arinsal_etf::OwnedTerm::Ref { node, .. }) if refs => node.clone(),
        Ok(arinsal_etf::OwnedTerm::Port { node, .. }) if port => node.clone(),
        _ => return External::No,
    };
    if node == crate::node_tables::this_node().0 || node == "nonode@nohost" {
        External::ThisNode
    } else {
        External::Remote(node)
    }
}

/// `link_opt(c_p, other, opts)`.
// Port of erts/emulator/beam/bif.c (link_opt), OTP-29.1.1.
fn link_opt(
    process: &mut Process,
    reg: *mut u64,
    other: Term,
    opts: Term,
    arity: usize,
) -> Result<Term, VmError> {
    let me = process.self_pid().ok_or_else(badarg)?;
    if crate::trace::is_c_p_traced_fl(process, crate::trace::PROCS) {
        trace_procs(process, reg, me, "link", other);
    }
    let Some(priority) = erts_link_opts(opts) else {
        return Err(badarg_ext(
            atoms::ERLANG,
            "link",
            arity,
            Term::atom(atoms::BADOPT),
        ));
    };
    let ok = Ok(Term::atom(atoms::TRUE));
    if let Some(pid) = Pid::from_term(other) {
        if pid == me {
            return ok;
        }
        let scheduler = process.runtime.ok_or_else(badarg)?.scheduler()?;
        if !process.trap_exit() && !scheduler.lookup(pid) {
            return link_no_proc(process);
        }
        // erts_link_internal_tree_lookup_create; a link that exists and is not unlinking sends
        // nothing.
        if !link_node_create(
            process,
            pid.data(),
            || crate::proc_create::process_link(pid, priority),
            priority,
        ) {
            return ok;
        }
        if crate::trace::is_c_p_traced_fl(process, crate::trace::SET_ON_LINK) {
            send_link_trace_changes(process, reg, me, pid);
        }
        // rlnk = erts_link_internal_create(ERTS_LNK_TYPE_PROC, c_p->common.id);
        // erts_proc_sig_send_link(&c_p->common, c_p->common.id, other, rlnk): the ErtsLink
        // itself is the signal.
        let rlnk = crate::proc_create::process_link(me, false);
        let node = crate::proc_create::ProcessMonitorData::link_signal(rlnk, me.into());
        let sent = arinsal_sched::erts_proc_sched_data(process, |_, esdp| {
            arinsal_sched::erts_proc_sig_send_signal_node(esdp, me, pid, node)
        })
        .ok_or_else(|| VmError::Unsupported("link: no scheduler data".into()))?;
        match sent {
            Ok(()) => {}
            // erts_proc_sig_send_link_exit(NULL, other, rlnk, am_noproc, NIL): the target is
            // gone; a `noproc` link exit from it dissolves the link.
            Err(error) if error.error() == arinsal_sched::Error::NoProcess => {
                let reason = Message::copy_from(Term::atom(atoms::NOPROC))?;
                scheduler
                    .signal(pid, me, arinsal_sched::Signal::ExitLinked(Box::new(reason)))
                    .map_err(|_| badarg())?;
            }
            Err(error) if error.error() == arinsal_sched::Error::Capacity => {
                return Err(VmError::Trap(crate::exceptions::Trap::error(Term::atom(
                    atoms::SYSTEM_LIMIT,
                ))));
            }
            Err(error) => return Err(VmError::Unsupported(format!("link signal: {error}"))),
        }
        return ok;
    }
    if let Some(id) = other.as_port() {
        // `!prt && !(c_p->flags & F_TRAP_EXIT)`: res_no_proc.
        let live = crate::port::is_live(process, id);
        if !live && !process.trap_exit() {
            return link_no_proc(process);
        }
        // erts_link_internal_tree_lookup_create + link_modify_flags: the link (with its
        // priority flag) is in the caller's tree whatever the port answers. A link that exists
        // and is not unlinking sends nothing; an unlink in progress is cancelled
        // (`ilnk->unlinking = 0`), so its late acknowledgement leaves the link.
        let key = crate::proc_create::port_link_key(id);
        let send = link_node_create(process, key, || crate::proc_create::port_link(id), priority);
        if !send {
            return ok;
        }
        let linked = live && crate::port::link(process, other, me, true)?;
        if !linked {
            // ERTS_PORT_OP_BADARG: erts_proc_sig_send_link_exit(NULL, other, rlnk, am_noproc,
            // NIL). `sender` is NULL (no MAYBE_SELF_SIGS); `from` is the port, which hashes
            // the outer-queue buffer slot. Handling the GEN_EXIT removes the link and, when
            // trapping exits, converts it with insert_prepared_prio_msg if the link is
            // ERTS_ML_FLG_PRIO_ML.
            let signal = arinsal_sched::Signal::PortExit(Box::new(arinsal_sched::PortExitSignal {
                port: Message::copy_from(other)?,
                reason: Message::copy_from(Term::atom(atoms::NOPROC))?,
            }));
            process
                .runtime
                .ok_or_else(badarg)?
                .scheduler()?
                .signal_null_sender(other, me, signal)
                .map_err(|_| badarg())?;
        }
        return ok;
    }
    match external(other, false, false) {
        External::Remote(node) => with_sched(process, reg, |_vm, process, ctx| {
            crate::dist::link_remote(process, ctx, &node, other, priority)
        })?,
        // An old incarnation of this node: `noproc`, or its link exit when trapping exits.
        External::ThisNode if !process.trap_exit() => link_no_proc(process),
        External::ThisNode => {
            let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
            let exit = arinsal_term::TermBuilder::new(&mut heap)
                .tuple(&[Term::atom(atoms::EXIT_2), other, Term::atom(atoms::NOPROC)])
                .map_err(|_| badarg())?;
            process.inbox.push_back(exit);
            ok
        }
        External::No => Err(badarg()),
    }
}

/// `res_no_proc`: `ERTS_BIF_PREP_ERROR(ret_val, c_p, EXC_NOPROC)`.
// Port of erts/emulator/beam/bif.c (link_opt: res_no_proc), OTP-29.1.1.
fn link_no_proc(process: &mut Process) -> Result<Term, VmError> {
    let reason = Term::atom(atoms::NOPROC);
    process.heap.abi.exc.fvalue = reason.tagged_word();
    Err(VmError::Trap(crate::exceptions::Trap::error(reason)))
}

/// `erts_link_internal_tree_lookup_create` with `link_modify_flags` and the `unlinking` reset
/// of `link_opt`: whether a link signal must be sent. `create` builds the half for a new link.
/// A link that gains or loses `ERTS_ML_FLG_PRIO_ML` adds or deletes a priority item (`done:`).
// Port of erts/emulator/beam/bif.c (link_opt: is_internal_pid, is_internal_port, done;
// link_modify_flags), OTP-29.1.1.
fn link_node_create(
    process: &mut Process,
    key: u64,
    create: impl FnOnce() -> crate::monitor_link::Link,
    priority: bool,
) -> bool {
    let (mut node, created) = process.links.lookup_create(key, create);
    let before = !created && node.view().is_priority();
    let send = created || node.view().unlinking() != 0;
    if !created && send {
        node.set_unlinking(0);
    }
    node.set_priority(priority);
    match (before, priority) {
        (false, true) => process.prio_item_added(crate::receive::PrioItemType::Link),
        (true, false) => process.prio_item_deleted(crate::receive::PrioItemType::Link),
        _ => {}
    }
    send
}

/// `trace_proc(c_p, ..., am_link | am_unlink, other)` when the caller traces `procs`.
// Port of erts/emulator/beam/bif.c (link_opt, unlink_1: ERTS_IS_P_TRACED_FL(F_TRACE_PROCS)),
// OTP-29.1.1.
#[cold]
#[inline(never)]
fn trace_procs(process: &mut Process, reg: *mut u64, me: Pid, event: &str, other: Term) {
    let _ = with_sched(process, reg, |vm, process, ctx| {
        crate::trace::emit(
            Some(vm),
            process,
            ctx,
            me,
            crate::trace::PROCS,
            event,
            &[other],
        );
    });
}

/// The `set_on_link` / `set_on_first_link` trace flags the new link passes to the target.
#[cold]
#[inline(never)]
fn send_link_trace_changes(process: &mut Process, reg: *mut u64, me: Pid, pid: Pid) {
    let Some(scheduler) = process.runtime.and_then(|runtime| runtime.scheduler().ok()) else {
        return;
    };
    let Ok(changes) = with_sched(process, reg, |_, process, ctx| {
        crate::trace::linked(process, ctx, me)
    }) else {
        return;
    };
    for change in changes {
        let signal = arinsal_sched::Signal::TraceChangeState(arinsal_sched::SharedPayload(
            std::sync::Arc::new(change),
        ));
        if scheduler.signal_ordered(me, pid, signal).is_err() {
            break;
        }
    }
}

/// `unlink/1`.
// Port of erts/emulator/beam/bif.c (unlink_1), OTP-29.1.1.
pub(crate) extern "C" fn unlink_1(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [other] = crate::bif_table::bif_args::<1>(reg);
    let Some(me) = process.self_pid() else {
        return bif_ret(c_p, i, Err(badarg()));
    };
    // `unlink_1` traces before testing the identifier type.
    if crate::trace::is_c_p_traced_fl(process, crate::trace::PROCS) {
        trace_procs(process, reg, me, "unlink", other);
    }
    if let Some(pid) = Pid::from_term(other) {
        return unlink_local_pid(c_p, i, process, me, pid);
    }
    let result = unlink(process, reg, other, me);
    bif_ret(c_p, i, result)
}

/// The arms of `unlink_1`.
// Port of erts/emulator/beam/bif.c (unlink_1), OTP-29.1.1.
fn unlink_local_pid(
    c_p: *mut ProcessHeader,
    i: u64,
    process: &mut Process,
    me: Pid,
    pid: Pid,
) -> u64 {
    // `erts_proc_sched_data(c_p)`: the scheduler data the signal send needs, taken before the
    // link node is held (erts keeps `ilnk` as a pointer across the send).
    let result = arinsal_sched::erts_proc_sched_data(process, |process, esdp| {
        // erts_link_tree_lookup; a link already unlinking sends nothing.
        let Some(mut node) = process.links.get_mut(pid.data()) else {
            return;
        };
        if node.view().unlinking() != 0 {
            return;
        }
        // erts_proc_sig_send_unlink: erts_proc_sig_make_unlink_op takes `c_p->uniq++`.
        let id = crate::process::erts_proc_sig_new_unlink_id(&mut process.uniq_counter);
        let op = crate::monitor_link::UnlinkOp::signal::<
            MonitorInfo,
            OriginMonitor,
            arinsal_sched::Event<Message>,
        >(me, id, false);
        let sent = arinsal_sched::erts_proc_sig_send_signal_node(esdp, me, pid, op).is_ok();
        // unlink_clear_prio, then `ilnk->unlinking = id`, or the link deleted when the target
        // is gone (erts_proc_sig_send_unlink returned 0).
        let prio = node.view().is_priority();
        if sent {
            node.set_unlinking(id);
            node.set_priority(false);
        } else {
            process.links.remove(pid.data());
        }
        if prio {
            process.prio_item_deleted(crate::receive::PrioItemType::Link);
        }
    });
    if result.is_none() {
        return bif_ret(
            c_p,
            i,
            Err(VmError::Unsupported("unlink: no scheduler data".into())),
        );
    }
    crate::native_hooks::raw(Term::atom(atoms::TRUE))
}

fn unlink(process: &mut Process, reg: *mut u64, other: Term, me: Pid) -> Result<Term, VmError> {
    let ok = Ok(Term::atom(atoms::TRUE));
    if let Some(id) = other.as_port() {
        // A port that is gone has its link deleted.
        if crate::port::is_live(process, id) {
            crate::port::link(process, other, me, false)?;
        } else if let Some(link) = process.links.remove(crate::proc_create::port_link_key(id))
            && link.view().is_priority()
        {
            // bif.c unlink_1: unlink_clear_prio before the link is deleted.
            process.prio_item_deleted(crate::receive::PrioItemType::Link);
        }
        return ok;
    }
    match external(other, false, false) {
        External::Remote(node) => with_sched(process, reg, |_vm, process, ctx| {
            crate::dist::unlink_remote(process, ctx, &node, other)
        })?,
        External::ThisNode => ok,
        // is_external_port of this node: the link is released; links to remote ports are not
        // supported.
        External::No => match external(other, false, true) {
            External::ThisNode => ok,
            _ => Err(badarg()),
        },
    }
}

/// `exit/2`.
// Port of erts/emulator/beam/bif.c (exit_2), OTP-29.1.1.
pub(crate) extern "C" fn exit_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    exit_signal_bif(c_p, reg, i, 2, true)
}

/// `exit/3`.
// Port of erts/emulator/beam/bif.c (exit_3), OTP-29.1.1.
pub(crate) extern "C" fn exit_3(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    exit_signal_bif(c_p, reg, i, 3, true)
}

/// `exit_signal/2`.
// Port of erts/emulator/beam/bif.c (exit_signal_2), OTP-29.1.1.
pub(crate) extern "C" fn exit_signal_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    exit_signal_bif(c_p, reg, i, 2, false)
}

/// `exit_signal/3`.
// Port of erts/emulator/beam/bif.c (exit_signal_3), OTP-29.1.1.
pub(crate) extern "C" fn exit_signal_3(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    exit_signal_bif(c_p, reg, i, 3, false)
}

#[inline(always)]
fn exit_signal_bif(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
    arity: usize,
    exit2: bool,
) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [id, reason] = crate::bif_table::bif_args::<2>(reg);
    let opts = if arity == 3 {
        crate::bif_table::bif_args::<3>(reg)[2]
    } else {
        Term::NIL
    };
    let result = send_exit_signal_bif(process, reg, id, reason, opts, exit2, arity);
    bif_ret(c_p, i, result)
}

/// `send_exit_signal_bif(c_p, id, reason, opts, exit2)`.
// Port of erts/emulator/beam/bif.c (send_exit_signal_bif), OTP-29.1.1.
fn send_exit_signal_bif(
    process: &mut Process,
    reg: *mut u64,
    id: Term,
    reason: Term,
    opts: Term,
    exit2: bool,
    arity: usize,
) -> Result<Term, VmError> {
    let Some(prio) = erts_link_opts(opts) else {
        let function = if exit2 { "exit" } else { "exit_signal" };
        return Err(badarg_ext(
            atoms::ERLANG,
            function,
            arity,
            Term::atom(atoms::BADOPT),
        ));
    };
    let ok = Ok(Term::atom(atoms::TRUE));
    let me = process.self_pid().ok_or_else(badarg)?;
    // is_internal_pid(id) || is_internal_ref(id): an alias names its creator.
    let target = if let Some(pid) = Pid::from_term(id) {
        Some((pid, 0))
    } else if let (Some(pid_data), Some(alias)) =
        (id.local_pid_ref_pid_data(), crate::signals::ref_id(id))
    {
        Some((Pid::from_data(pid_data), alias))
    } else if id.local_ref_numbers().is_some() {
        // An internal reference that is not an alias of a process: no receiver.
        return ok;
    } else {
        None
    };
    if let Some((pid, alias)) = target {
        // "Preserve the very old and *very strange* behaviour of erlang:exit/2": the caller
        // terminates itself before exit/2 returns, even for `normal`, unless it traps exits.
        let exit2_suicide = exit2
            && alias == 0
            && pid == me
            && (reason == Term::atom(atoms::KILL) || !process.trap_exit());
        // erts_proc_sig_send_exit(&c_p->common, c_p->common.id, id, reason, NIL,
        // exit2_suicide, prio).
        let mut message = Message::copy_from(reason)?;
        if exit2_suicide {
            message = message.with_normal_kills();
        }
        if alias != 0 {
            message = message.with_alias(alias);
            if prio {
                message = message.with_priority();
            }
        }
        let scheduler = process.runtime.ok_or_else(badarg)?.scheduler()?;
        let _ = scheduler.signal_ordered(me, pid, arinsal_sched::Signal::Exit(Box::new(message)));
        if exit2_suicide {
            // Port of erts/emulator/beam/bif.c:1763-1771: fetch the self-signal before trapping
            // to the hidden erts_internal:await_exit/0 export.
            return with_sched(process, reg, |_vm, process, ctx| {
                process.fetch_signals(ctx);
                Err(VmError::TrapExport(crate::ExportTrap::new(
                    crate::natives::sys::await_exit_trap_export(),
                    Vec::new(),
                )))
            })?;
        }
        return ok;
    }
    if let Some(port_id) = id.as_port() {
        // An exit signal to a port that is gone is dropped.
        if crate::port::is_live(process, port_id) {
            crate::port::exit_port(process, id, reason)?;
        }
        return ok;
    }
    match external(id, true, false) {
        External::Remote(node) => with_sched(process, reg, |_vm, process, ctx| {
            crate::dist::exit2_remote(process, ctx, &node, id, reason, prio)
        })?,
        External::ThisNode => ok,
        // is_external_port: an old incarnation of this node is `true`, another node `badarg`.
        External::No => match external(id, false, true) {
            External::ThisNode => ok,
            _ => Err(badarg()),
        },
    }
}

/// `spawn/3`.
// Port of erts/emulator/beam/bif.c (spawn_3), OTP-29.1.1.
pub(crate) extern "C" fn spawn_3(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [module, function, args] = crate::bif_table::bif_args::<3>(reg);
    let mut so = ErlSpawnOpts::new(process.runtime());
    let result = erl_create_process(process, reg, module, function, args, &mut so)
        .map_err(CreateError::into_bif_error);
    bif_ret(c_p, i, modified_timing_result(result))
}

/// `spawn_link/3`: `spawn/3` with `SPO_LINK` and `link` in `so.opts`.
// Port of erts/emulator/beam/bif.c (spawn_link_3), OTP-29.1.1.
pub(crate) extern "C" fn spawn_link_3(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [module, function, args] = crate::bif_table::bif_args::<3>(reg);
    let mut so = ErlSpawnOpts::new(process.runtime());
    so.link = true;
    // `so.opts = CONS(&tmp_heap[0], am_link, so.opts)`: only seq_trace reads it.
    if crate::seq_trace::has_token(process) {
        let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
        so.opts = arinsal_term::TermBuilder::new(&mut heap).cons(Term::atom(atoms::LINK), so.opts);
    }
    let result = erl_create_process(process, reg, module, function, args, &mut so)
        .map_err(CreateError::into_bif_error);
    bif_ret(c_p, i, modified_timing_result(result))
}

/// `spawn_opt/4`. Fail order: bad types, then bad options; a bad option list is
/// `badarg` with `cause => badopt` whatever the MFA.
// Port of erts/emulator/beam/bif.c (spawn_opt_4), OTP-29.1.1.
pub(crate) extern "C" fn spawn_opt_4(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [module, function, args, opts] = crate::bif_table::bif_args::<4>(reg);
    let result = spawn_opt(process, reg, module, function, args, opts);
    bif_ret(c_p, i, modified_timing_result(result))
}

fn spawn_opt(
    process: &mut Process,
    reg: *mut u64,
    module: Term,
    function: Term,
    args: Term,
    opts: Term,
) -> Result<Term, VmError> {
    let mut so = ErlSpawnOpts::new(process.runtime());
    if erts_parse_spawn_opts(&mut so, process.runtime(), opts, None, false) != ParseResult::Ok {
        // The arity cannot exceed MAX_SMALL here, so every failure is BADARG with badopt.
        return Err(badarg_ext(
            atoms::ERLANG,
            "spawn_opt",
            4,
            Term::atom(atoms::BADOPT),
        ));
    }
    so.opts = opts;
    so.tag = Term::atom(atoms::SPAWN_REPLY);
    let pid = erl_create_process(process, reg, module, function, args, &mut so)
        .map_err(CreateError::into_bif_error)?;
    if so.monitor.is_none() {
        return Ok(pid);
    }
    let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
    arinsal_term::TermBuilder::new(&mut heap)
        .tuple(&[pid, so.mref])
        .map_err(|_| crate::natives::erl_process::system_limit())
}

/// `erts_internal:spawn_request/4`: the reference, or `badarg`/`badopt` as a value. The child
/// runs `erts_internal:spawn_init({M, F, A})` with `{M, F, length(A)}` as its initial call.
// Port of erts/emulator/beam/bif.c (erts_internal_spawn_request_4), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_spawn_request_4(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [module, function, args, opts] = crate::bif_table::bif_args::<4>(reg);
    let result = spawn_request(process, reg, module, function, args, opts);
    bif_ret(c_p, i, result)
}

fn spawn_request(
    process: &mut Process,
    reg: *mut u64,
    module: Term,
    function: Term,
    args: Term,
    opts: Term,
) -> Result<Term, VmError> {
    let badarg_atom = Ok(Term::atom(atoms::BADARG));
    let (Some(m), Some(f)) = (module.as_atom(), function.as_atom()) else {
        return badarg_atom;
    };
    let Some(arity) = crate::signals::list_length(args) else {
        return badarg_atom;
    };
    let mut so = ErlSpawnOpts::new(process.runtime());
    let mut tag = Term::NIL;
    let error = match erts_parse_spawn_opts(&mut so, process.runtime(), opts, Some(&mut tag), true)
    {
        ParseResult::NotList => return Ok(Term::atom(atoms::BADOPT)),
        ParseResult::BadOpt => atoms::BADOPT,
        ParseResult::Ok => {
            // Argument list for erts_internal:spawn_init/1: [{M, F, A}].
            let init_args = {
                let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
                let mut builder = arinsal_term::TermBuilder::new(&mut heap);
                let mfa = builder.tuple3(module, function, args);
                builder.cons(mfa, Term::NIL)
            };
            so.mfa = Some((m, f, arity));
            so.r#async = true;
            so.tag = tag;
            so.opts = opts;
            match erl_create_process(
                process,
                reg,
                Term::atom(atoms::ERTS_INTERNAL),
                Term::atom(atoms::SPAWN_INIT),
                init_args,
                &mut so,
            ) {
                Ok(_) => return modified_timing_result(Ok(so.mref)),
                Err(CreateError::SystemLimit) => atoms::SYSTEM_LIMIT,
                Err(CreateError::Badarg) => {
                    return Err(VmError::Unsupported(
                        "unexpected error from erl_create_process()".into(),
                    ));
                }
                Err(CreateError::Vm(error)) => return Err(error),
            }
        }
    };
    // send_error: `{Tag, Ref, error, Error}` to the caller unless SPO_NO_EMSG.
    let reference = crate::signals::reference(process, process.next_ref());
    if !so.no_emsg {
        let me = process
            .self_pid()
            .and_then(Pid::to_term)
            .ok_or_else(badarg)?;
        let message = {
            let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
            arinsal_term::TermBuilder::new(&mut heap)
                .tuple(&[tag, reference, Term::atom(atoms::ERROR), Term::atom(error)])
                .map_err(|_| crate::natives::erl_process::system_limit())?
        };
        process.send_message(me, message)?;
    }
    Ok(reference)
}

/// `spawn_request_abandon/1`.
// Port of erts/emulator/beam/bif.c (spawn_request_abandon_1), OTP-29.1.1.
pub(crate) extern "C" fn spawn_request_abandon_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [id] = crate::bif_table::bif_args::<1>(reg);
    let result = if id.local_ref_numbers().is_none() {
        // is_not_internal_ref: `badarg` for a non-reference, otherwise not an outstanding
        // spawn_request of this process.
        if id.classify() == arinsal_term::TermKind::Ref {
            Ok(Term::atom(atoms::FALSE))
        } else {
            Err(badarg())
        }
    } else {
        // A local request has completed when spawn_request returned; only a distributed one
        // has a spawn-pending monitor in the process monitor tree.
        let abandoned = crate::signals::ref_id(id)
            .is_some_and(|key| crate::dist::spawn_request_abandon(process, key));
        Ok(Term::atom(if abandoned {
            atoms::TRUE
        } else {
            atoms::FALSE
        }))
    };
    bif_ret(c_p, i, result)
}

/// `alias/1`.
// Port of erts/emulator/beam/bif.c (alias_1), OTP-29.1.1.
pub(crate) extern "C" fn alias_1(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [opts] = crate::bif_table::bif_args::<1>(reg);
    let result = alias(process, opts);
    bif_ret(c_p, i, result)
}

fn alias(process: &mut Process, opts: Term) -> Result<Term, VmError> {
    let mut mode = AliasMode::ExplicitUnalias;
    let mut priority = false;
    let mut bad = false;
    crate::signals::each_list_item(opts, |option| match option.as_atom() {
        Some(atom) if atom == atoms::EXPLICIT_UNALIAS => mode = AliasMode::ExplicitUnalias,
        Some(atom) if atom == atoms::REPLY => mode = AliasMode::ReplyDemonitor,
        Some(atom) if atom == atoms::PRIORITY => priority = true,
        _ => bad = true,
    })
    .ok_or_else(badarg)?;
    if bad {
        return Err(badarg());
    }
    let me = process.self_pid().ok_or_else(badarg)?;
    let id = process.next_ref();
    let reference = crate::signals::pid_reference(process, id, me)?;
    process
        .monitors
        .insert(crate::proc_create::origin_monitor_with_reference(
            crate::proc_create::monitor_reference(id, Some(mode), priority),
            me.data(),
            0,
            OriginMonitor::Alias,
        ));
    if priority {
        process.prio_item_added(crate::receive::PrioItemType::Alias);
    }
    Ok(reference)
}

/// `unalias/1`.
// Port of erts/emulator/beam/bif.c (unalias_1), OTP-29.1.1.
pub(crate) extern "C" fn unalias_1(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [reference] = crate::bif_table::bif_args::<1>(reg);
    // erts_get_pid_of_ref: the pid of a pid reference, `undefined` for another reference.
    let result = if reference.classify() != arinsal_term::TermKind::Ref {
        Err(badarg())
    } else {
        let mine = reference
            .local_pid_ref_pid_data()
            .is_some_and(|pid| Some(pid) == process.self_pid().map(Pid::data));
        let unaliased = mine
            && crate::signals::ref_id(reference)
                .is_some_and(|id| crate::signals::unalias_origin(process, id));
        Ok(Term::atom(if unaliased {
            atoms::TRUE
        } else {
            atoms::FALSE
        }))
    };
    bif_ret(c_p, i, result)
}

/// `hd/1`. The JIT has its own implementation (`get_hd` and the guard BIF); this is the body
/// `apply` and the export entry reach.
// Port of erts/emulator/beam/bif.c (hd_1), OTP-29.1.1.
pub(crate) extern "C" fn hd_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let [list] = bif_args::<1>(reg);
    match arinsal_term::raw::Cons::try_from(list) {
        Ok(cons) => crate::native_hooks::raw(cons.head()),
        Err(_) => bif_badarg(c_p),
    }
}

/// `tl/1`.
// Port of erts/emulator/beam/bif.c (tl_1), OTP-29.1.1.
pub(crate) extern "C" fn tl_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let [list] = bif_args::<1>(reg);
    match arinsal_term::raw::Cons::try_from(list) {
        Ok(cons) => crate::native_hooks::raw(cons.tail()),
        Err(_) => bif_badarg(c_p),
    }
}

/// `element/2`.
// Port of erts/emulator/beam/bif.c (element_2), OTP-29.1.1.
pub(crate) extern "C" fn element_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let [index, tuple] = bif_args::<2>(reg);
    let element = index
        .as_small()
        .filter(|ix| *ix >= 1)
        .zip(arinsal_term::raw::Tuple::try_from(tuple).ok())
        .and_then(|(ix, tuple)| tuple.get(ix as usize - 1));
    match element {
        Some(value) => crate::native_hooks::raw(value),
        None => bif_badarg(c_p),
    }
}

/// `tuple_size/1`.
// Port of erts/emulator/beam/bif.c (tuple_size_1), OTP-29.1.1.
pub(crate) extern "C" fn tuple_size_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let [term] = bif_args::<1>(reg);
    match arinsal_term::raw::Tuple::try_from(term) {
        // A tuple's arity is below 2^24, a small integer.
        Ok(tuple) => Term::small(tuple.arity() as i64).map_or(0, crate::native_hooks::raw),
        Err(_) => bif_badarg(c_p),
    }
}

/// `setelement/3`: one `HAlloc` of `arity + 1` words, the copy of the tuple, then the replaced
/// element.
// Port of erts/emulator/beam/bif.c:2976-3000 (setelement_3), OTP-29.1.1.
pub(crate) extern "C" fn setelement_3(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [index, tuple, value] = bif_args::<3>(reg);
    let Some((ix, source)) = index
        .as_small()
        .zip(arinsal_term::raw::Tuple::try_from(tuple).ok())
        .filter(|(ix, source)| *ix >= 1 && *ix as usize <= source.arity())
    else {
        return bif_badarg(c_p);
    };
    crate::native_hooks::raw(process.heap.setelement(source, ix as usize, value))
}

/// `BIF_P->fvalue = BIF_ARG_1; BIF_ERROR(BIF_P, freason)`.
#[inline(always)]
fn primary_exception(c_p: *mut ProcessHeader, reg: *mut u64, freason: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [reason] = bif_args::<1>(reg);
    let abi = &mut process.heap.abi;
    abi.exc.freason = freason;
    abi.exc.fvalue = reason.word();
    abi.ftrace = 0;
    arinsal_term::THE_NON_VALUE
}

/// `error/1`.
// Port of erts/emulator/beam/bif.c (error_1), OTP-29.1.1.
pub(crate) extern "C" fn error_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    primary_exception(c_p, reg, arinsal_term::exc::EXC_ERROR)
}

/// `erlang:error/2`: retain the explicit arguments in the BIF error value.
// Port of erts/emulator/beam/bif.c (error_2), OTP-29.1.1.
pub(crate) extern "C" fn error_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [reason, arguments] = bif_args::<2>(reg);
    error_with_value(
        c_p,
        process,
        &[reason, arguments],
        arinsal_term::exc::EXC_ERROR | arinsal_term::exc::EXF_ARGLIST,
    )
}

/// `erlang:nif_error/1`: `error/1` for NIF stubs.
// Port of erts/emulator/beam/bif.c:1512-1516 (nif_error_1), OTP-29.1.1.
pub(crate) extern "C" fn nif_error_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    primary_exception(c_p, reg, arinsal_term::exc::EXC_ERROR)
}

/// `erlang:nif_error/2`: `error/2` for NIF stubs.
// Port of erts/emulator/beam/bif.c:1525-1531 (nif_error_2: EXC_ERROR_2), OTP-29.1.1.
pub(crate) extern "C" fn nif_error_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [reason, arguments] = bif_args::<2>(reg);
    error_with_value(
        c_p,
        process,
        &[reason, arguments],
        arinsal_term::exc::EXC_ERROR | arinsal_term::exc::EXF_ARGLIST,
    )
}

/// `erlang:error/3`: use the first valid error-info map, or the error/2 form.
// Port of erts/emulator/beam/bif.c (error_3), OTP-29.1.1.
pub(crate) extern "C" fn error_3(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [reason, arguments, options] = bif_args::<3>(reg);
    if let Some(info) = crate::exceptions::error_info_term(options) {
        error_with_value(
            c_p,
            process,
            &[reason, arguments, info],
            arinsal_term::exc::EXC_ERROR
                | arinsal_term::exc::EXF_ARGLIST
                | arinsal_term::exc::EXF_HAS_EXT_INFO,
        )
    } else {
        error_with_value(
            c_p,
            process,
            &[reason, arguments],
            arinsal_term::exc::EXC_ERROR | arinsal_term::exc::EXF_ARGLIST,
        )
    }
}

fn error_with_value(
    c_p: *mut ProcessHeader,
    process: &mut Process,
    values: &[Term],
    freason: u64,
) -> u64 {
    let Ok(value) =
        TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap)).tuple(values)
    else {
        return bif_system_limit(c_p);
    };
    let abi = &mut process.heap.abi;
    abi.exc.freason = freason;
    abi.exc.fvalue = value.word();
    abi.ftrace = 0;
    arinsal_term::THE_NON_VALUE
}

/// `atom_to_list/1`.
// Port of erts/emulator/beam/bif.c (atom_to_list_1), OTP-29.1.1.
pub(crate) extern "C" fn atom_to_list_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [term] = bif_args::<1>(reg);
    let Some(name) = term.as_atom().and_then(|atom| global_atoms().text(atom)) else {
        return bif_badarg(c_p);
    };
    let count = name.chars().count();
    let list = match TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
        .reserve_cons_list(count)
    {
        Ok(list) => list,
        Err(_) => return bif_system_limit(c_p),
    };
    let values = name
        .chars()
        .rev()
        .map(|character| Term::small(i64::from(character as u32)).expect("Unicode point is small"));
    match list.prepend_exact_with_tail(values, Term::NIL) {
        Ok(result) => crate::native_hooks::raw(result),
        Err(_) => bif_system_limit(c_p),
    }
}

const MAX_ATOM_CHARACTERS: usize = 255;
const MAX_ATOM_BYTES: usize = MAX_ATOM_CHARACTERS * 4;

fn unicode_list_bytes(list: Term, bytes: &mut [u8; MAX_ATOM_BYTES]) -> Result<usize, bool> {
    let mut written = 0;
    let mut characters = 0;
    let mut tail = list;
    while let Ok(cons) = arinsal_term::raw::Cons::try_from(tail) {
        if characters == MAX_ATOM_CHARACTERS {
            return Err(true);
        }
        let Some(value) = cons
            .head()
            .as_small()
            .and_then(|value| u32::try_from(value).ok())
        else {
            return Err(false);
        };
        let character = char::from_u32(value).ok_or(false)?;
        let mut encoded = [0; 4];
        let encoded = character.encode_utf8(&mut encoded).as_bytes();
        let Some(destination) = bytes.get_mut(written..written + encoded.len()) else {
            return Err(true);
        };
        destination.copy_from_slice(encoded);
        written += encoded.len();
        characters += 1;
        tail = cons.tail();
    }
    if tail != Term::NIL {
        return Err(false);
    }
    Ok(written)
}

/// `list_to_atom/1`.
// Port of erts/emulator/beam/bif.c (list_to_atom_1), OTP-29.1.1.
pub(crate) extern "C" fn list_to_atom_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    atom_from_list(c_p, reg, false)
}

/// `list_to_existing_atom/1`.
// Port of erts/emulator/beam/bif.c (list_to_existing_atom_1), OTP-29.1.1.
pub(crate) extern "C" fn list_to_existing_atom_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    atom_from_list(c_p, reg, true)
}

fn atom_from_list(c_p: *mut ProcessHeader, reg: *mut u64, existing: bool) -> u64 {
    let [list] = bif_args::<1>(reg);
    let mut bytes = [0; MAX_ATOM_BYTES];
    let written = match unicode_list_bytes(list, &mut bytes) {
        Ok(written) => written,
        Err(true) if !existing => return bif_system_limit(c_p),
        Err(_) => return bif_badarg(c_p),
    };
    if existing {
        return global_atoms()
            .existing(&bytes[..written], AtomEncoding::Utf8)
            .map_or_else(
                || bif_badarg(c_p),
                |atom| crate::native_hooks::raw(Term::atom(atom)),
            );
    }
    match global_atoms().put(&bytes[..written], AtomEncoding::Utf8, false) {
        Ok(atom) => crate::native_hooks::raw(Term::atom(atom)),
        Err(AtomError::TooLong | AtomError::SystemLimit) => bif_system_limit(c_p),
        Err(AtomError::BadEncoding) => bif_badarg(c_p),
    }
}

/// `erlang:phash/2`.
// Port of erts/emulator/beam/bif.c (phash_2), OTP-29.1.1.
pub(crate) extern "C" fn phash_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [term, range_term] = bif_args::<2>(reg);
    let Some(range) = crate::natives::raw::integer(range_term).and_then(|n| n.to_u64()) else {
        return bif_badarg(c_p);
    };
    let Some(value) = phash(term, range) else {
        return bif_badarg(c_p);
    };
    crate::native_hooks::raw(
        TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
            .int_from_u64(value),
    )
}

/// `erts_internal:cmp_term/2`.
// Port of erts/emulator/beam/bif.c (erts_internal_cmp_term_2), OTP-29.1.1.
pub(crate) extern "C" fn cmp_term_2(_c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let [left, right] = bif_args::<2>(reg);
    let value = match cmp_exact(left, right) {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    };
    crate::native_hooks::raw(Term::small(value).expect("comparison result is small"))
}

/// `erlang:is_builtin/3`.
// Port of erts/emulator/beam/bif.c (is_builtin_3), OTP-29.1.1.
pub(crate) extern "C" fn is_builtin_3(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let [module, function, arity] = bif_args::<3>(reg);
    let (Some(module), Some(function), Some(arity)) = (
        module.as_atom().and_then(|atom| global_atoms().text(atom)),
        function
            .as_atom()
            .and_then(|atom| global_atoms().text(atom)),
        arity.as_small(),
    ) else {
        return bif_badarg(c_p);
    };
    let instruction = module == "erlang"
        && ((function == "apply" && matches!(arity, 2 | 3)) || (function == "yield" && arity == 0));
    let builtin = instruction
        || u8::try_from(arity)
            .ok()
            .and_then(|arity| arinsal_spec::bif_lookup(module, function, arity))
            .is_some();
    crate::native_hooks::raw(Term::atom(if builtin { atoms::TRUE } else { atoms::FALSE }))
}

// Port of erts/emulator/beam/bif.c (do_float_to_charbuf), OTP-29.1.1.
fn float_to_charbuf(
    value: Term,
    option_list: Term,
    buffer: &mut arinsal_float::FloatBuffer,
) -> Option<usize> {
    use arinsal_float::{FloatFormatOpts, FloatNotation};

    let value = crate::natives::raw::float(value)?;
    let mut options = FloatFormatOpts::default();
    let mut tail = option_list;
    while let Ok(cons) = arinsal_term::raw::Cons::try_from(tail) {
        let option = cons.head();
        if option == Term::atom(atoms::COMPACT) {
            options.compact = true;
        } else if option == Term::atom(atoms::SHORT) {
            options.notation = FloatNotation::Short;
        } else if let Ok(tuple) = arinsal_term::raw::Tuple::try_from(option)
            && tuple.arity() == 2
        {
            let name = tuple.get(0)?;
            let digits = tuple.get(1)?.as_small()? as i32;
            options.notation = if name == Term::atom(atoms::DECIMALS) {
                FloatNotation::Decimals(digits)
            } else if name == Term::atom(atoms::SCIENTIFIC) {
                FloatNotation::Scientific(digits)
            } else {
                return None;
            };
        } else {
            return None;
        }
        tail = cons.tail();
    }
    if tail != Term::NIL {
        return None;
    }
    arinsal_float::float_to_raw_buffer(value, &options, buffer).ok()
}

/// `float_to_list/1` and `/2`.
// Port of erts/emulator/beam/bif.c (do_float_to_charbuf, do_float_to_list), OTP-29.1.1.
pub(crate) extern "C" fn float_to_list_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let args = bif_args::<1>(reg);
    float_to_list_output(c_p, &args)
}

/// `float_to_list/2`.
// Port of erts/emulator/beam/bif.c (float_to_list_2), OTP-29.1.1.
pub(crate) extern "C" fn float_to_list_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let args = bif_args::<2>(reg);
    float_to_list_output(c_p, &args)
}

/// `float_to_binary/1` and `/2`.
// Port of erts/emulator/beam/bif.c (do_float_to_charbuf, do_float_to_binary), OTP-29.1.1.
pub(crate) extern "C" fn float_to_binary_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let args = bif_args::<1>(reg);
    float_to_binary_output(c_p, &args)
}

/// `float_to_binary/2`.
// Port of erts/emulator/beam/bif.c (float_to_binary_2), OTP-29.1.1.
pub(crate) extern "C" fn float_to_binary_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let args = bif_args::<2>(reg);
    float_to_binary_output(c_p, &args)
}

/// `do_float_to_list`.
// Port of erts/emulator/beam/bif.c (do_float_to_list), OTP-29.1.1.
fn float_to_list_output(c_p: *mut ProcessHeader, args: &[Term]) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let mut buffer = arinsal_float::FloatBuffer::new();
    let option_list = args.get(1).copied().unwrap_or(Term::NIL);
    let Some(length) = float_to_charbuf(args[0], option_list, &mut buffer) else {
        return bif_badarg(c_p);
    };
    let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
    let mut builder = TermBuilder::new(&mut heap);
    let list = match builder.reserve_cons_list(length) {
        Ok(list) => list,
        Err(_) => return bif_system_limit(c_p),
    };
    let values = buffer
        .as_bytes(length)
        .iter()
        .rev()
        .map(|byte| Term::small(i64::from(*byte)).expect("ASCII byte is a small integer"));
    match list.prepend_exact_with_tail(values, Term::NIL) {
        Ok(result) => crate::native_hooks::raw(result),
        Err(_) => bif_system_limit(c_p),
    }
}

/// `do_float_to_binary`.
// Port of erts/emulator/beam/bif.c (do_float_to_binary), OTP-29.1.1.
fn float_to_binary_output(c_p: *mut ProcessHeader, args: &[Term]) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let mut buffer = arinsal_float::FloatBuffer::new();
    let option_list = args.get(1).copied().unwrap_or(Term::NIL);
    let Some(length) = float_to_charbuf(args[0], option_list, &mut buffer) else {
        return bif_badarg(c_p);
    };
    let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
    let result = TermBuilder::new(&mut heap).binary(buffer.as_bytes(length));
    match result {
        Ok(result) => crate::native_hooks::raw(result),
        Err(_) => bif_system_limit(c_p),
    }
}

/// `list_to_float/1`.
// Port of erts/emulator/beam/bif.c (list_to_float_1), OTP-29.1.1.
pub(crate) extern "C" fn list_to_float(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [list] = bif_args::<1>(reg);
    let mut bytes = Vec::new();
    let mut tail = list;
    while let Ok(cons) = arinsal_term::raw::Cons::try_from(tail) {
        let Some(byte) = cons.head().as_small().and_then(|n| u8::try_from(n).ok()) else {
            return bif_badarg(c_p);
        };
        bytes.push(byte);
        tail = cons.tail();
    }
    if tail != Term::NIL {
        return bif_badarg(c_p);
    }
    parse_float(c_p, process, &bytes)
}

/// `string:list_to_float/1`.
// Port of erts/emulator/beam/bif.c:3517 (string_list_to_float_1), OTP-29.1.1.
pub(crate) extern "C" fn string_list_to_float_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    bif_process(c_p, reg, i, |process, [list]| {
        crate::natives::misc::string_list_to_float(process, list)
    })
}

/// `binary_to_float/1`.
// Port of erts/emulator/beam/bif.c (binary_to_float_1), OTP-29.1.1.
pub(crate) extern "C" fn binary_to_float(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [binary] = bif_args::<1>(reg);
    let Some(bytes) = arinsal_term::raw::BinRef::try_from(binary)
        .ok()
        .and_then(|binary| binary.bytes())
    else {
        return bif_badarg(c_p);
    };
    parse_float(c_p, process, bytes)
}

fn parse_float(c_p: *mut ProcessHeader, process: &mut Process, bytes: &[u8]) -> u64 {
    let Ok(value) = arinsal_float::list_to_float(bytes) else {
        return bif_badarg(c_p);
    };
    crate::native_hooks::raw(
        TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap)).float(value),
    )
}

/// `integer_to_binary/1` and `/2`.
// Port of erts/emulator/beam/binary.c (integer_to_binary_1, integer_to_binary_2), OTP-29.1.1.
pub(crate) extern "C" fn integer_to_binary_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let args = bif_args::<1>(reg);
    integer_to_binary_for_base(c_p, &args)
}

/// `integer_to_binary/2`.
// Port of erts/emulator/beam/binary.c (integer_to_binary_2), OTP-29.1.1.
pub(crate) extern "C" fn integer_to_binary_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let args = bif_args::<2>(reg);
    integer_to_binary_for_base(c_p, &args)
}

fn integer_to_binary_for_base(c_p: *mut ProcessHeader, args: &[Term]) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let result = if args.len() == 1 {
        arinsal_arith::integer_to_binary_decimal(
            args[0],
            &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
        )
    } else {
        arinsal_arith::integer_to_binary(
            args[0],
            args[1],
            &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
        )
    };
    match result {
        Ok(result) => crate::native_hooks::raw(result),
        Err(arinsal_arith::ArithError::Badarith | arinsal_arith::ArithError::Badarg) => {
            bif_badarg(c_p)
        }
        Err(_) => bif_system_limit(c_p),
    }
}

/// `exit/1`.
// Port of erts/emulator/beam/bif.c (exit_1), OTP-29.1.1.
pub(crate) extern "C" fn exit_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    primary_exception(c_p, reg, arinsal_term::exc::EXC_EXIT)
}

/// `throw/1`.
// Port of erts/emulator/beam/bif.c (throw_1), OTP-29.1.1.
pub(crate) extern "C" fn throw_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    primary_exception(c_p, reg, arinsal_term::exc::EXC_THROWN)
}

/// `erlang:raise/3` stores a sanitized `freason` and erts' internal ftrace tuple.
// Port of erts/emulator/beam/bif.c:1549-1696 (raise_3), OTP-29.1.1.
pub(crate) extern "C" fn raise_3(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    use arinsal_term::exc::{EXC_ERROR, EXC_EXIT, EXC_THROWN, EXF_SAVETRACE};
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [class, value, stacktrace] = bif_args::<3>(reg);
    let reason = match class.as_atom() {
        Some(atom) if atom == atoms::ERROR => {
            process.heap.abi.exc.fvalue = value.word();
            EXC_ERROR
        }
        Some(atom) if atom == atoms::EXIT => {
            process.heap.abi.exc.fvalue = value.word();
            EXC_EXIT
        }
        Some(atom) if atom == atoms::THROW => {
            process.heap.abi.exc.fvalue = value.word();
            EXC_THROWN
        }
        _ => return crate::native_hooks::raw(Term::atom(atoms::BADARG)),
    } & !EXF_SAVETRACE;
    if crate::raw::stacktrace::raise_3_store(&mut process.heap, reason, stacktrace).is_none() {
        return crate::native_hooks::raw(Term::atom(atoms::BADARG));
    }
    process.heap.abi.exc.freason = reason;
    arinsal_term::THE_NON_VALUE
}

/// `ERTS_MAX_TUPLE_SIZE`.
// Port of erts/emulator/beam/erl_term.h (ERTS_MAX_TUPLE_SIZE), OTP-29.1.1.
const ERTS_MAX_TUPLE_SIZE: usize = (1 << 24) - 1;

/// `tuple_to_list/1`: `n` cons cells, filled from the last element to the first.
// Port of erts/emulator/beam/bif.c:3762-3786 (tuple_to_list_1), OTP-29.1.1.
pub(crate) extern "C" fn tuple_to_list_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [term] = bif_args::<1>(reg);
    let Ok(tuple) = arinsal_term::raw::Tuple::try_from(term) else {
        return bif_badarg(c_p);
    };
    crate::native_hooks::raw(process.heap.tuple_to_list(tuple))
}

/// `list_to_tuple/1`.
// Port of erts/emulator/beam/bif.c:3789-3814 (list_to_tuple_1), OTP-29.1.1.
pub(crate) extern "C" fn list_to_tuple_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [list] = bif_args::<1>(reg);
    let Ok(proper_list) = arinsal_term::raw::ProperList::try_from(list) else {
        return bif_badarg(c_p);
    };
    if proper_list.len() > ERTS_MAX_TUPLE_SIZE {
        return bif_badarg(c_p);
    }
    crate::native_hooks::raw(process.heap.list_to_tuple(list, proper_list.len()))
}

/// The arity argument of `make_tuple/2,3`, `None` for `BADARG`.
fn make_tuple_arity(n: Term) -> Option<usize> {
    n.as_small()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| *n <= ERTS_MAX_TUPLE_SIZE)
}

/// `make_tuple/2`.
// Port of erts/emulator/beam/bif.c:3006-3024 (make_tuple_2), OTP-29.1.1.
pub(crate) extern "C" fn make_tuple_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [n, initial] = bif_args::<2>(reg);
    let Some(n) = make_tuple_arity(n) else {
        return bif_badarg(c_p);
    };
    crate::native_hooks::raw(process.heap.make_tuple(n, initial))
}

/// `make_tuple/3`: the tuple of `BIF_ARG_2`, then each `{Index, Value}` of the list stored.
// Port of erts/emulator/beam/bif.c:3027-3077 (make_tuple_3), OTP-29.1.1.
pub(crate) extern "C" fn make_tuple_3(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [n, initial, list] = bif_args::<3>(reg);
    let Some(limit) = make_tuple_arity(n) else {
        return bif_badarg(c_p);
    };
    match process.heap.make_tuple_with_list(limit, initial, list) {
        Ok(tuple) => crate::native_hooks::raw(tuple),
        Err(_) => bif_badarg(c_p),
    }
}

/// `append_element/2`.
// Port of erts/emulator/beam/bif.c:3083-3108 (append_element_2), OTP-29.1.1.
pub(crate) extern "C" fn append_element_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [tuple, value] = bif_args::<2>(reg);
    let Some(source) = arinsal_term::raw::Tuple::try_from(tuple)
        .ok()
        .filter(|source| source.arity() < ERTS_MAX_TUPLE_SIZE)
    else {
        return bif_badarg(c_p);
    };
    crate::native_hooks::raw(process.heap.append_element(source, value))
}

/// `delete_element/2`.
// Port of erts/emulator/beam/bif.c:3144-3180 (delete_element_2), OTP-29.1.1.
pub(crate) extern "C" fn delete_element_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [index, tuple] = bif_args::<2>(reg);
    let Ok(source) = arinsal_term::raw::Tuple::try_from(tuple) else {
        return bif_badarg(c_p);
    };
    let Some(ix) = index
        .as_small()
        .filter(|ix| *ix >= 1 && *ix as usize <= source.arity())
    else {
        return bif_badarg(c_p);
    };
    crate::native_hooks::raw(process.heap.delete_element(source, ix as usize))
}

/// `insert_element/3`.
// Port of erts/emulator/beam/bif.c:3110-3141 (insert_element_3), OTP-29.1.1.
pub(crate) extern "C" fn insert_element_3(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [index, tuple, value] = bif_args::<3>(reg);
    let Ok(source) = arinsal_term::raw::Tuple::try_from(tuple) else {
        return bif_badarg(c_p);
    };
    let Some(ix) = index
        .as_small()
        .filter(|ix| *ix >= 1 && *ix as usize <= source.arity() + 1)
    else {
        return bif_badarg(c_p);
    };
    crate::native_hooks::raw(process.heap.insert_element(source, ix as usize, value))
}

/// `erlang:function_exported/3`: the export of the active code index, plus `apply/2,3` and
/// `yield/0`, which have none.
// Port of erts/emulator/beam/bif.c (function_exported_3), OTP-29.1.1.
pub(crate) extern "C" fn function_exported_3(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [module, function, arity] = bif_args::<3>(reg);
    let result = (|| -> Result<Term, VmError> {
        let module = module.as_atom().ok_or_else(badarg)?;
        let function = function.as_atom().ok_or_else(badarg)?;
        let arity = arity.as_small().ok_or_else(badarg)?;
        let Ok(arity) = u32::try_from(arity) else {
            return Ok(Term::atom(atoms::FALSE));
        };
        let code = process.runtime.as_ref().ok_or_else(badarg)?.code_indexes();
        let code_ix = code.active();
        let exported = code.with_active_tables(|tables| {
            tables
                .exports
                .function_exported((module, function, arity), code_ix)
                || (module == atoms::ERLANG
                    && ((function == atoms::APPLY && matches!(arity, 2 | 3))
                        || (function == atoms::YIELD && arity == 0)))
        });
        Ok(Term::atom(if exported {
            atoms::TRUE
        } else {
            atoms::FALSE
        }))
    })();
    bif_ret(c_p, i, result)
}

/// `erlang:pid_to_list/1`.
// Port of erts/emulator/beam/bif.c (pid_to_list_1), OTP-29.1.1.
pub(crate) extern "C" fn pid_to_list_1(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    bif_process::<1>(c_p, reg, i, |process, [pid]| {
        if pid.classify() != TermKind::Pid {
            return Err(badarg());
        }
        crate::natives::proc::term2list_dsprintf(process, pid)
    })
}

/// `erlang:ref_to_list/1`.
// Port of erts/emulator/beam/bif.c (ref_to_list_1), OTP-29.1.1.
pub(crate) extern "C" fn ref_to_list_1(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    bif_process::<1>(c_p, reg, i, |process, [reference]| {
        if reference.classify() != TermKind::Ref {
            return Err(badarg());
        }
        reference.save_magic_ref();
        crate::natives::proc::term2list_dsprintf(process, reference)
    })
}

/// `erlang:port_to_list/1`.
// Port of erts/emulator/beam/bif.c (port_to_list_1), OTP-29.1.1.
pub(crate) extern "C" fn port_to_list_1(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    bif_process::<1>(c_p, reg, i, |process, [port]| {
        if port.classify() != TermKind::Port {
            return Err(badarg());
        }
        crate::natives::proc::term2list_dsprintf(process, port)
    })
}

/// `erlang:fun_to_list/1`.
// Port of erts/emulator/beam/bif.c (fun_to_list_1), OTP-29.1.1.
pub(crate) extern "C" fn fun_to_list_1(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    bif_process::<1>(c_p, reg, i, |process, [fun]| {
        if fun.classify() != TermKind::Fun {
            return Err(badarg());
        }
        crate::natives::proc::term2list_dsprintf(process, fun)
    })
}

/// `erlang:list_to_port/1`.
// Port of erts/emulator/beam/bif.c (list_to_port_1), OTP-29.1.1.
pub(crate) extern "C" fn list_to_port_1(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    bif_process::<1>(c_p, reg, i, |_process, [chars]| {
        crate::natives::proc::list_to_port(chars)
    })
}

/// `erlang:list_to_ref/1`.
// Port of erts/emulator/beam/bif.c (list_to_ref_1), OTP-29.1.1.
pub(crate) extern "C" fn list_to_ref_1(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    bif_process::<1>(c_p, reg, i, |process, [chars]| {
        crate::natives::proc::list_to_ref(process, chars)
    })
}

/// `erts_internal:process_flag/3`.
// Port of erts/emulator/beam/bif.c (erts_internal_process_flag_3), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_process_flag_3(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    bif_sched::<3>(c_p, reg, i, |_vm, process, ctx, [target, name, value]| {
        crate::natives::proc::process_flag_3(process, ctx, target, name, value)
    })
}

/// `erts_internal:group_leader/3`.
// Port of erts/emulator/beam/bif.c (erts_internal_group_leader_3), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_group_leader_3(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    bif_sched::<3>(
        c_p,
        reg,
        i,
        |_vm, process, ctx, [leader, pid, reference]| {
            crate::natives::proc::group_leader_3(process, ctx, leader, pid, reference)
        },
    )
}

/// `list_to_pid/1`.
// Port of erts/emulator/beam/bif.c:4525 (list_to_pid_1), OTP-29.1.1.
pub(crate) extern "C" fn list_to_pid_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [chars] = bif_args::<1>(reg);
    match crate::natives::proc::list_to_pid(process, chars) {
        Ok(term) => crate::native_hooks::raw(term),
        // erts `BIF_ERROR(BIF_P, BADARG)` on every parse failure.
        Err(_) => bif_badarg(c_p),
    }
}

/// `erts_internal:garbage_collect/1`.
// Port of erts/emulator/beam/bif.c:4077 (erts_internal_garbage_collect_1), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_garbage_collect_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [arg] = bif_args::<1>(reg);
    if arg == Term::atom(atoms::MAJOR) {
        process.heap.request_full_sweep();
    } else if arg != Term::atom(atoms::MINOR) {
        return bif_badarg(c_p);
    }
    // Port of bif.c:4084 (`erts_garbage_collect(BIF_P, 0, NULL, 0)`): the caller spilled
    // live X registers, so this BIF passes no register roots.
    let gc =
        process.collect_heap_roots_objv(arinsal_term::raw::INVALID_HFRAG_PTR, &mut [], &mut [], 0);
    crate::natives::sys::after_collection(process, gc.collections, gc.words_reclaimed);
    process.bump_gc_reds(gc.reductions);
    // Port of bif.c:4085-4088: max-heap collection already set EXITING; THE_NON_VALUE with
    // that state, no extra freason.
    if process.erts_c_p_state_exiting() {
        return arinsal_term::THE_NON_VALUE;
    }
    crate::native_hooks::raw(Term::atom(atoms::TRUE))
}

/// `erlang:dt_put_tag/1`.
// Port of erts/emulator/beam/bif.c:5929 (dt_put_tag_1), OTP-29.1.1: without USE_VM_PROBES
// the argument is not checked and the result is `undefined`.
pub(crate) extern "C" fn dt_put_tag_1(_c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    crate::native_hooks::raw(Term::atom(atoms::UNDEFINED))
}

/// `erlang:dt_get_tag/0`.
// Port of erts/emulator/beam/bif.c:5957 (dt_get_tag_0), OTP-29.1.1: without USE_VM_PROBES
// the result is `undefined`.
pub(crate) extern "C" fn dt_get_tag_0(_c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    crate::native_hooks::raw(Term::atom(atoms::UNDEFINED))
}

/// `erlang:dt_get_tag_data/0`.
// Port of erts/emulator/beam/bif.c:5965 (dt_get_tag_data_0), OTP-29.1.1: without USE_VM_PROBES
// the result is `undefined`.
pub(crate) extern "C" fn dt_get_tag_data_0(
    _c_p: *mut ProcessHeader,
    _reg: *mut u64,
    _i: u64,
) -> u64 {
    crate::native_hooks::raw(Term::atom(atoms::UNDEFINED))
}

/// `erlang:dt_prepend_vm_tag_data/1`.
// Port of erts/emulator/beam/bif.c:5973 (dt_prepend_vm_tag_data_1), OTP-29.1.1: without
// USE_VM_PROBES the argument is returned as is.
pub(crate) extern "C" fn dt_prepend_vm_tag_data_1(
    _c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    crate::native_hooks::raw(bif_args::<1>(reg)[0])
}

/// `erlang:dt_append_vm_tag_data/1`.
// Port of erts/emulator/beam/bif.c:6001 (dt_append_vm_tag_data_1), OTP-29.1.1: without
// USE_VM_PROBES the argument is returned as is.
pub(crate) extern "C" fn dt_append_vm_tag_data_1(
    _c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    crate::native_hooks::raw(bif_args::<1>(reg)[0])
}

/// `erlang:dt_spread_tag/1`.
// Port of erts/emulator/beam/bif.c:6032 (dt_spread_tag_1), OTP-29.1.1: without USE_VM_PROBES
// the BIF only checks the boolean and returns `true`.
pub(crate) extern "C" fn dt_spread_tag_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let [flag] = bif_args::<1>(reg);
    if flag != Term::atom(atoms::TRUE) && flag != Term::atom(atoms::FALSE) {
        return bif_badarg(c_p);
    }
    crate::native_hooks::raw(Term::atom(atoms::TRUE))
}

/// `erlang:dt_restore_tag/1`.
// Port of erts/emulator/beam/bif.c:6066 (dt_restore_tag_1), OTP-29.1.1: without USE_VM_PROBES
// only `true` is accepted.
pub(crate) extern "C" fn dt_restore_tag_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let [flag] = bif_args::<1>(reg);
    if flag != Term::atom(atoms::TRUE) {
        return bif_badarg(c_p);
    }
    crate::native_hooks::raw(Term::atom(atoms::TRUE))
}

// Scheduling of BIFs via ErtsNativeFunc.
// Port of erts/emulator/beam/bif.c:5583-5851 (schedule, dirty_bif_result, dirty_bif_trap,
// dirty_bif_exception, erts_schedule_bif, call_bif, erts_call_dirty_bif), OTP-29.1.1.

/// `ERTS_SCHED_BIF_TRAP_MARKER`: `nep->func` while a scheduled BIF runs; a BIF that reschedules
/// itself overwrites it, an ordinary trap leaves it.
pub(crate) const ERTS_SCHED_BIF_TRAP_MARKER: usize = 1;

/// `reg[0..len]` of a BIF's `(c_p, reg, I)` as the scheduler's X register array.
fn with_bif_reg<R>(reg: *mut u64, len: usize, f: impl FnOnce(&mut [Term]) -> R) -> R {
    crate::raw::bif_regs::with_bif_reg(reg, len, f)
}

/// Port of erts/emulator/beam/bif.c:5589 (schedule), OTP-29.1.1: `erts_nfunc_schedule` with
/// `BeamOpCodeAddr(op_call_bif_W)`.
#[allow(clippy::too_many_arguments)]
fn schedule(
    nep: &mut crate::erl_nfunc_sched::ErtsNativeFunc,
    first: Option<(
        &mut [Term],
        &arinsal_term::ErtsCodeMfa,
        usize,
        *const arinsal_term::ErtsCodeMfa,
    )>,
    used_proc: crate::erl_nfunc_sched::UsedProc<'_>,
    reg: &mut [Term],
    (dfunc, ifunc): (usize, usize),
    (module, function): (Term, Term),
    argv: (*const Term, usize),
) {
    crate::erl_nfunc_sched::erts_nfunc_schedule(
        nep,
        first,
        used_proc,
        reg,
        (arinsal_term::OP_CALL_BIF_W, dfunc, ifunc),
        (module, function),
        argv,
    );
}

/// `dispatch_bif`: `c_p->i` is `&nep->trampoline.call_bif_nif`; run `nep->trampoline.dfunc`.
// Port of erts/emulator/beam/jit/arm/instr_bif.cpp:791-809 (emit_dispatch_bif) then
// call_bif_shared / emit_bif_nif_epilogue, OTP-29.1.1.
pub(crate) fn dispatch_call_bif(c_p: &mut Process, reg: &mut [Term]) -> u64 {
    let i = c_p.heap.abi.i as usize;
    let nep = crate::erl_nfunc_sched::i_beam_op_to_nfunc(i);
    let bf = crate::bif_table::bif_at(crate::erl_nfunc_sched::nfunc_at(nep).trampoline.dfunc);
    let header = std::ptr::from_mut(c_p).cast::<ProcessHeader>();
    bf(header, reg.as_mut_ptr().cast::<u64>(), i as u64)
}

/// `erts_internal:dirty_bif_result/1`: the value a dirty BIF returned, on the normal scheduler.
// Port of erts/emulator/beam/bif.c:5605 (dirty_bif_result), OTP-29.1.1.
pub(crate) extern "C" fn dirty_bif_result(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let [result] = bif_args::<1>(reg);
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let mut current = process.heap.abi.current;
    let nep = crate::erl_nfunc_sched::get_nfunc_trap_wrapper(process)
        .expect("dirty_bif_result with a wrapper");
    crate::erl_nfunc_sched::erts_nfunc_restore(&mut current, nep.get_mut());
    process.heap.abi.current = current;
    crate::native_hooks::raw(result)
}

/// `erts_internal:dirty_bif_trap/N`: a dirty BIF did an ordinary trap; continue at its `i`.
// Port of erts/emulator/beam/bif.c:5612 (dirty_bif_trap), OTP-29.1.1.
pub(crate) extern "C" fn dirty_bif_trap(c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let mut current = process.heap.abi.current;
    let arity = usize::from(process.heap.abi.arity);
    let nep = crate::erl_nfunc_sched::get_nfunc_trap_wrapper(process)
        .expect("dirty_bif_trap with a wrapper");
    // Arity and argument registers already set correct by erts_call_dirty_bif.
    debug_assert_eq!(arity, nep.get().trampoline.info.mfa.arity);
    let func = nep.get().func;
    crate::erl_nfunc_sched::erts_nfunc_restore(&mut current, nep.get_mut());
    process.heap.abi.current = current;
    process.heap.abi.i = func as *const _;
    process.heap.abi.exc.freason = arinsal_term::exc::TRAP;
    arinsal_term::THE_NON_VALUE
}

/// `erts_internal:dirty_bif_exception/2`: raise what a dirty BIF raised, with the original
/// call restored in handle_error.
// Port of erts/emulator/beam/bif.c:5632 (dirty_bif_exception), OTP-29.1.1.
pub(crate) extern "C" fn dirty_bif_exception(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let [freason, fvalue] = bif_args::<2>(reg);
    let freason = freason
        .as_small()
        .expect("dirty_bif_exception freason is a small") as u64;
    if let Some(process) = crate::native_hooks::process_from_header(c_p) {
        process.heap.abi.exc.fvalue = crate::native_hooks::raw(fvalue);
    }
    // Restore orig info for error and clear nif wrapper in handle_error().
    bif_error(c_p, freason | arinsal_term::exc::EXF_RESTORE_NFUNC)
}

/// Port of erts/emulator/beam/bif.c:5650 (erts_schedule_bif), OTP-29.1.1: schedule `bif` as the
/// process's next call (on a dirty scheduler of `sched_type`, or through [`call_bif`] on a
/// normal one), with `argv` as its arguments; `argc < 0` reschedules the original call `mfa`.
/// `proc` is the BIF's `c_p`: the process itself, or a dirty shadow process standing for it.
/// `reg` is the BIF's register array, the `esdp->registers->x_reg_array` erts_nfunc_schedule
/// writes the arguments to.
#[allow(clippy::too_many_arguments)]
pub(crate) fn erts_schedule_bif(
    proc: *mut ProcessHeader,
    reg: *mut u64,
    argv: *const Term,
    argv_len: usize,
    i: u64,
    mfa: &'static arinsal_term::ErtsCodeMfa,
    bif: crate::bif_table::Bif,
    sched_type: arinsal_sched::SchedulerType,
    (module, func): (Term, Term),
    argc: i32,
) -> u64 {
    use arinsal_sched::{SchedulerType, psflg};
    let Some(proc) = crate::native_hooks::process_from_header(proc) else {
        return 0;
    };
    // dbif - direct bif, ibif - indirect bif.
    let (set, dbif, ibif) = match sched_type {
        SchedulerType::DirtyCpu => (psflg::DIRTY_CPU_PROC, bif as usize, 0),
        SchedulerType::DirtyIo => (psflg::DIRTY_IO_PROC, bif as usize, 0),
        SchedulerType::Normal => (0, crate::bif_table::bif!(call_bif), bif as usize),
    };
    let (module, func, argc, argv_len) = if argc < 0 {
        // Reschedule original call; `argv` is the original argument prefix in `reg`.
        (
            crate::native_hooks::from_raw(mfa.module),
            crate::native_hooks::from_raw(mfa.function),
            mfa.arity,
            mfa.arity,
        )
    } else {
        (module, func, argc as usize, argv_len)
    };
    let argv = (argv, argv_len);
    let len = argc.max(mfa.arity);
    if let Some(next) = crate::erl_nfunc_sched::shadow_next(proc) {
        crate::raw::dirty_shadow::with_main_lock(next, |c_p| {
            if c_p.dirty_exiting() {
                return;
            }
            crate::natives::nif::bset_running_dirty_psflg(c_p, set);
            let current = c_p.heap.abi.current.cast::<arinsal_term::ErtsCodeMfa>();
            let nep = crate::erl_nfunc_sched::erts_get_proc_nfunc(c_p, mfa.arity).as_ptr();
            let first = (crate::erl_nfunc_sched::nfunc_at(nep).argc < 0).then(|| {
                (
                    crate::erl_nfunc_sched::nfunc_argv(nep),
                    mfa,
                    i as usize,
                    current,
                )
            });
            let abi = &mut proc.heap.abi;
            with_bif_reg(reg, len, |reg| {
                schedule(
                    crate::erl_nfunc_sched::nfunc_at(nep),
                    first,
                    crate::erl_nfunc_sched::UsedProc {
                        i: &mut abi.i,
                        arity: &mut abi.arity,
                        freason: &mut abi.exc.freason,
                    },
                    reg,
                    (dbif, ibif),
                    (module, func),
                    argv,
                )
            });
        });
    } else if !proc.dirty_exiting() {
        crate::natives::nif::bset_running_dirty_psflg(proc, set);
        // Port of erts/emulator/beam/erl_nfunc_sched.c:93 (erts_nfunc_schedule:
        // `ERTS_VBUMP_ALL_REDS(c_p)` on a normal scheduler), OTP-29.1.1.
        crate::bif_traps::vbump_all_reds(proc);
        let current = proc.heap.abi.current.cast::<arinsal_term::ErtsCodeMfa>();
        let nep = crate::erl_nfunc_sched::erts_get_proc_nfunc(proc, mfa.arity).as_ptr();
        let first = (crate::erl_nfunc_sched::nfunc_at(nep).argc < 0).then(|| {
            (
                crate::erl_nfunc_sched::nfunc_argv(nep),
                mfa,
                i as usize,
                current,
            )
        });
        let abi = &mut proc.heap.abi;
        with_bif_reg(reg, len, |reg| {
            schedule(
                crate::erl_nfunc_sched::nfunc_at(nep),
                first,
                crate::erl_nfunc_sched::UsedProc {
                    i: &mut abi.i,
                    arity: &mut abi.arity,
                    freason: &mut abi.exc.freason,
                },
                reg,
                (dbif, ibif),
                (module, func),
                argv,
            )
        });
    }
    arinsal_term::THE_NON_VALUE
}

/// Port of erts/emulator/beam/bif.h:567 (erts_reschedule_bif), OTP-29.1.1: reschedule the
/// original call `mfa` as `dbf` on a dirty scheduler of `sched_type` (`argc = -1`).
pub(crate) fn erts_reschedule_bif(
    proc: *mut ProcessHeader,
    argv: *mut u64,
    i: u64,
    mfa: &'static arinsal_term::ErtsCodeMfa,
    dbf: crate::bif_table::Bif,
    sched_type: arinsal_sched::SchedulerType,
) -> u64 {
    erts_schedule_bif(
        proc,
        argv,
        argv.cast::<Term>(),
        mfa.arity,
        i,
        mfa,
        dbf,
        sched_type,
        (Term::NON_VALUE, Term::NON_VALUE),
        -1,
    )
}

/// The `dfunc` of a BIF scheduled on a normal scheduler: calls the BIF in `nep->func`.
// Port of erts/emulator/beam/bif.c:5741 (call_bif), OTP-29.1.1.
pub(crate) extern "C" fn call_bif(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let nep = crate::erl_nfunc_sched::i_beam_op_to_nfunc(i as usize);
    let bif = crate::bif_table::bif_at(crate::erl_nfunc_sched::nfunc_at(nep).func);
    crate::erl_nfunc_sched::nfunc_at(nep).func = ERTS_SCHED_BIF_TRAP_MARKER;
    let ret = bif(c_p, reg, i);
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return ret;
    };
    let ep = crate::erl_nfunc_sched::nfunc_at(nep);
    if ret != arinsal_term::THE_NON_VALUE {
        crate::erl_nfunc_sched::erts_nfunc_restore(&mut process.heap.abi.current, ep);
    } else if process.heap.abi.exc.freason != arinsal_term::exc::TRAP {
        // Restore in handle_error().
        process.heap.abi.exc.freason |= arinsal_term::exc::EXF_RESTORE_NFUNC;
    } else if ep.func == ERTS_SCHED_BIF_TRAP_MARKER {
        // BIF did an ordinary trap...
        crate::erl_nfunc_sched::erts_nfunc_restore(&mut process.heap.abi.current, ep);
    }
    // else: BIF rescheduled itself using erts_schedule_bif().
    ret
}

/// What `erts_call_dirty_bif` reads back from the dirty shadow process after the BIF ran:
/// its result, the shadow's `freason`/`fvalue`/`ftrace`/`i`/`arity` and the registers.
pub(crate) struct DirtyBifDone {
    result: Term,
    freason: u64,
    fvalue: Term,
    ftrace: Term,
    i: usize,
    arity: u8,
    nep: crate::erl_nfunc_sched::NfuncPtr,
}

/// The part of erts_call_dirty_bif that runs with the main lock held, before the call:
/// `nep->func = ERTS_SCHED_BIF_TRAP_MARKER`, `bf = nep->trampoline.dfunc`, the dirty flags
/// cleared, and the shadow set up from `c_p` (`freason`, `fvalue`, `ftrace`, `i`). The job it
/// returns is `(*bf)(dirty_shadow_proc, reg, I)`.
// Port of erts/emulator/beam/bif.c:5760-5797 (erts_call_dirty_bif), OTP-29.1.1.
pub(crate) fn erts_call_dirty_bif(c_p: &mut Process) -> crate::dirty::ShadowJob {
    let i = c_p.heap.abi.i as usize;
    let nep = crate::erl_nfunc_sched::i_beam_op_to_nfunc(i);
    let ep = crate::erl_nfunc_sched::nfunc_at(nep);
    ep.func = ERTS_SCHED_BIF_TRAP_MARKER;
    let bf = crate::bif_table::bif_at(ep.trampoline.dfunc);
    // `c_p->arity` / `nep->argc` after erts_nfunc_schedule; `reg` is `esdp->registers`.
    // erts_atomic32_read_band_mb(&c_p->state, ~(DIRTY_CPU_PROC | DIRTY_IO_PROC)).
    crate::natives::nif::bset_dirty_psflg(c_p.runtime, c_p.self_pid(), 0);
    let (freason, fvalue, ftrace) = (
        c_p.heap.abi.exc.freason,
        c_p.heap.abi.exc.fvalue,
        c_p.heap.abi.ftrace,
    );
    let nep = crate::erl_nfunc_sched::NfuncPtr(nep);
    Box::new(move |sproc: &mut Process| {
        sproc.heap.abi.exc.freason = freason;
        sproc.heap.abi.exc.fvalue = fvalue;
        sproc.heap.abi.ftrace = ftrace;
        sproc.heap.abi.i = i as *const _;
        let header = std::ptr::from_mut(sproc).cast::<ProcessHeader>();
        let result = crate::process::erts_dirty_sched_x_reg_array(|reg| {
            bf(header, reg.as_mut_ptr().cast::<u64>(), i as u64)
        });
        let arity = sproc.heap.abi.arity;
        let abi = &sproc.heap.abi;
        crate::dirty::DirtyDone::Bif(DirtyBifDone {
            result: crate::native_hooks::from_raw(result),
            freason: abi.exc.freason,
            fvalue: crate::native_hooks::from_raw(abi.exc.fvalue),
            ftrace: crate::native_hooks::from_raw(abi.ftrace),
            i: sproc.heap.abi.i as usize,
            arity,
            nep,
        })
    })
}

/// The part of erts_call_dirty_bif that runs after the call, with the main lock held again:
/// unless `c_p` is exiting, the BIF's value, exception or ordinary trap is scheduled as the
/// `erts_internal:dirty_bif_*` continuation (a BIF that rescheduled itself has done that
/// already), and the shadow's `freason`/`fvalue`/`ftrace`/`i`/`arity` and registers move to
/// `c_p`.
// Port of erts/emulator/beam/bif.c:5799-5850 (erts_call_dirty_bif), OTP-29.1.1.
pub(crate) fn erts_call_dirty_bif_finish(c_p: &mut Process, done: DirtyBifDone, reg: &mut [Term]) {
    if c_p.dirty_exiting() {
        return;
    }
    let ep = crate::erl_nfunc_sched::nfunc_at(done.nep.0);
    let mut i = done.i as *const core::ffi::c_void;
    let mut arity = done.arity;
    let mut freason = done.freason;
    let shadow_i = done.i;
    let used_proc = crate::erl_nfunc_sched::UsedProc {
        i: &mut i,
        arity: &mut arity,
        freason: &mut freason,
    };
    let erts_internal = crate::atom_cache::put("erts_internal");
    if !done.result.is_non_value() {
        let result = done.result;
        schedule(
            ep,
            None,
            used_proc,
            reg,
            (crate::bif_table::bif!(dirty_bif_result), 0),
            (erts_internal, crate::atom_cache::put("dirty_bif_result")),
            (&result as *const Term, 1),
        );
    } else if done.freason != arinsal_term::exc::TRAP {
        let argv = [
            Term::small(done.freason as i64).expect("freason <= MAX_SMALL"),
            done.fvalue,
        ];
        schedule(
            ep,
            None,
            used_proc,
            reg,
            (crate::bif_table::bif!(dirty_bif_exception), 0),
            (erts_internal, crate::atom_cache::put("dirty_bif_exception")),
            (argv.as_ptr(), argv.len()),
        );
    } else if ep.func == ERTS_SCHED_BIF_TRAP_MARKER {
        // Dirty BIF did an ordinary trap...
        let argv = (reg.as_ptr(), usize::from(done.arity));
        schedule(
            ep,
            None,
            used_proc,
            reg,
            (crate::bif_table::bif!(dirty_bif_trap), shadow_i),
            (erts_internal, crate::atom_cache::put("dirty_bif_trap")),
            argv,
        );
    }
    // else: BIF rescheduled itself using erts_schedule_bif().
    let abi = &mut c_p.heap.abi;
    abi.exc.freason = freason;
    abi.exc.fvalue = crate::native_hooks::raw(done.fvalue);
    abi.ftrace = crate::native_hooks::raw(done.ftrace);
    abi.i = i;
    abi.arity = arity;
}

#[cfg(test)]
mod process_bif_table_tests {
    use super::*;
    use arinsal_difftest::{CallResult, RefErl};
    use arinsal_etf::OwnedTerm;
    use arinsal_term::to_owned;

    type TableBif = extern "C" fn(*mut ProcessHeader, *mut u64, u64) -> u64;

    fn table_ok(process: &mut Process, f: TableBif, args: &[Term]) -> Term {
        let mut regs = [0u64; 4];
        for (i, arg) in args.iter().enumerate() {
            regs[i] = crate::native_hooks::raw(*arg);
        }
        let raw = f(std::ptr::from_mut(process).cast(), regs.as_mut_ptr(), 0);
        assert_ne!(
            raw,
            arinsal_term::THE_NON_VALUE,
            "freason={}",
            process.heap.abi.exc.freason
        );
        crate::native_hooks::from_raw(raw)
    }

    fn table_badarg(process: &mut Process, f: TableBif, args: &[Term]) {
        let mut regs = [0u64; 4];
        for (i, arg) in args.iter().enumerate() {
            regs[i] = crate::native_hooks::raw(*arg);
        }
        let raw = f(std::ptr::from_mut(process).cast(), regs.as_mut_ptr(), 0);
        assert_eq!(raw, arinsal_term::THE_NON_VALUE);
        assert_eq!(process.heap.abi.exc.freason, arinsal_term::exc::EXC_BADARG);
    }

    #[test]
    fn dt_tag_bifs_match_erts_without_vm_probes() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping dt_* table differential");
            return;
        };
        let undefined = CallResult::Ok(OwnedTerm::atom("undefined"));
        similar_asserts::assert_eq!(reference.call("erlang", "dt_get_tag", &[]), undefined);
        similar_asserts::assert_eq!(reference.call("erlang", "dt_get_tag_data", &[]), undefined);
        similar_asserts::assert_eq!(
            reference.call("erlang", "dt_put_tag", &[OwnedTerm::Int(42)]),
            undefined
        );
        similar_asserts::assert_eq!(
            reference.call("erlang", "dt_spread_tag", &[OwnedTerm::atom("true")]),
            CallResult::Ok(OwnedTerm::atom("true"))
        );
        similar_asserts::assert_eq!(
            reference.call(
                "erlang",
                "dt_prepend_vm_tag_data",
                &[OwnedTerm::atom("foo")]
            ),
            CallResult::Ok(OwnedTerm::atom("foo"))
        );
        let mut process = Process::new();
        similar_asserts::assert_eq!(
            to_owned(table_ok(&mut process, dt_get_tag_0, &[])).unwrap(),
            OwnedTerm::atom("undefined")
        );
        similar_asserts::assert_eq!(
            to_owned(table_ok(&mut process, dt_get_tag_data_0, &[])).unwrap(),
            OwnedTerm::atom("undefined")
        );
        similar_asserts::assert_eq!(
            to_owned(table_ok(
                &mut process,
                dt_put_tag_1,
                &[Term::small(42).unwrap()]
            ))
            .unwrap(),
            OwnedTerm::atom("undefined")
        );
        similar_asserts::assert_eq!(
            to_owned(table_ok(
                &mut process,
                dt_spread_tag_1,
                &[Term::atom(atoms::TRUE)]
            ))
            .unwrap(),
            OwnedTerm::atom("true")
        );
        similar_asserts::assert_eq!(
            to_owned(table_ok(
                &mut process,
                dt_spread_tag_1,
                &[Term::atom(atoms::FALSE)]
            ))
            .unwrap(),
            OwnedTerm::atom("true")
        );
        similar_asserts::assert_eq!(
            to_owned(table_ok(
                &mut process,
                dt_restore_tag_1,
                &[Term::atom(atoms::TRUE)]
            ))
            .unwrap(),
            OwnedTerm::atom("true")
        );
        let foo = Term::atom(global_atoms().intern("foo").unwrap());
        similar_asserts::assert_eq!(
            to_owned(table_ok(&mut process, dt_prepend_vm_tag_data_1, &[foo])).unwrap(),
            OwnedTerm::atom("foo")
        );
        similar_asserts::assert_eq!(
            to_owned(table_ok(&mut process, dt_append_vm_tag_data_1, &[foo])).unwrap(),
            OwnedTerm::atom("foo")
        );
        table_badarg(
            &mut process,
            dt_spread_tag_1,
            &[Term::atom(atoms::UNDEFINED)],
        );
        table_badarg(&mut process, dt_restore_tag_1, &[Term::atom(atoms::FALSE)]);
    }

    #[test]
    fn list_to_pid_matches_erts() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping list_to_pid table differential");
            return;
        };
        let mut process = Process::new();
        let nope = {
            let mut heap = crate::ProcessHeapHandle(&mut process.heap);
            TermBuilder::new(&mut heap)
                .bytes_to_list(b"nope")
                .expect("HAlloc")
        };
        table_badarg(&mut process, list_to_pid_1, &[nope]);
        let remote = {
            let mut heap = crate::ProcessHeapHandle(&mut process.heap);
            TermBuilder::new(&mut heap)
                .bytes_to_list(b"<1.0.0>")
                .expect("HAlloc")
        };
        table_badarg(&mut process, list_to_pid_1, &[remote]);
        let expected_bad = reference.call("erlang", "list_to_pid", &[OwnedTerm::charlist("nope")]);
        assert!(
            matches!(expected_bad, CallResult::Exception { .. }),
            "{expected_bad:?}"
        );
        let local = {
            let mut heap = crate::ProcessHeapHandle(&mut process.heap);
            TermBuilder::new(&mut heap)
                .bytes_to_list(b"<0.0.0>")
                .expect("HAlloc")
        };
        let actual = to_owned(table_ok(&mut process, list_to_pid_1, &[local])).unwrap();
        let expected = reference.call("erlang", "list_to_pid", &[OwnedTerm::charlist("<0.0.0>")]);
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual));
    }
}
