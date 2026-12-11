//! The process BIFs of bif.c.
//!
//! Port of erts/emulator/beam/bif.c (monitor_2, monitor_3, monitor, demonitor_1, demonitor_2,
//! demonitor, self_0, group_leader_0, erts_internal_group_leader_2, process_flag_2,
//! ebif_bang_2, send_2, send_3, erl_send, list_to_pid_1, erts_internal_garbage_collect_1,
//! dt_put_tag_1, dt_get_tag_0, dt_get_tag_data_0, dt_prepend_vm_tag_data_1,
//! dt_append_vm_tag_data_1, dt_spread_tag_1, dt_restore_tag_1, hibernate_3), OTP-29.1.1. Each BIF is
//! `bif_table[].f`, called by
//! `call_light_bif_shared` / `call_bif_shared` with `(c_p, reg, I)`; GC after the BIF is the
//! fragment's. The BIFs reach `esdp` through `erts_proc_sched_data(c_p)`.

use crate::Process;
use crate::bif_table::bif_args;
use crate::monitor_link::node_type;
use crate::natives::erl_process::{
    CreateError, ErlSpawnOpts, ParseResult, erl_create_process, erts_parse_spawn_opts,
};
use crate::proc_create::ProcessMonitor;
use crate::{ERTS_PROC_LOCK_MAIN, Pid};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::{
    AtomEncoding, AtomError, ErtsCodePtr, Term, TermBuilder, TermKind, atoms, cmp_exact,
    global_atoms, make_hash,
};

#[cfg(test)]
mod bif_tests;
mod display;
mod raw;
mod system_flag;
mod trap;

pub(crate) use display::{display_1, display_string_2, term_to_string_2};
pub(crate) use system_flag::{scheduler_wall_time_1, system_flag_2};
pub(crate) use trap::{
    await_exit_trap_export, await_result_export, bif_return_trap_export, delay_trap_export,
    dsend_continue_export, erts_format_cpu_topology_trap, erts_init_trap_export,
    handle_signals_from_return, init_delay_trap, init_trap_export, init_trap_exports,
};

/// Trap a successful spawn-family result to the preloaded `erlang:delay_trap/2` export.
// Port of erts/emulator/beam/bif.c:101-104, 1018-1021, 1068-1074, 1140-1145 and
// erl_init.c:319, OTP-29.1.1.
fn modified_timing_result(p: &mut crate::CP<'_>, value: Term) -> Term {
    let Some(delay) = crate::erl_init::modified_timing_delay() else {
        return value;
    };
    erts_bif_prep_trap_ret(
        p,
        crate::natives::bif::delay_trap_export(),
        &[
            value,
            Term::small(i64::try_from(delay).expect("timing delay fits a small integer"))
                .expect("timing delay fits a small integer"),
        ],
    )
}

/// `ERTS_BIF_PREP_TRAPn(Ret, Trap, Proc, A0..)` under BEAMASM: the arguments go to `reg[0..n]`,
/// `c_p->i = beam_bif_export_trap`, `c_p->arity = n`, `c_p->freason = TRAP` and
/// `c_p->current = &Trap->info.mfa`. `beam_bif_export_trap` calls that export on schedule-in;
/// nothing here looks at the BIF that trapped.
// Port of erts/emulator/beam/bif.h:316-388 (ERTS_BIF_PREP_TRAP, ERTS_BIF_PREP_TRAP0..4) and
// jit/x86/beam_asm_global.cpp:143-154 (emit_bif_export_trap), OTP-29.1.1.
pub(crate) fn erts_bif_prep_trap(
    c_p: &mut crate::CP<'_>,
    reg: &mut [Term],
    entry: &'static arinsal_term::ExportEntry,
    args: &[Term],
) {
    let arity = args.len();
    debug_assert!(arity <= 4, "BIF_TRAP passes at most four arguments");
    reg[..arity].copy_from_slice(args);
    let abi = &mut c_p.heap_mut().abi;
    abi.i = crate::beam_jit_main::beam_bif_export_trap();
    abi.arity = arity as u8;
    abi.exc.freason = arinsal_term::exc::TRAP;
    abi.current = std::ptr::from_ref(&entry.info.mfa).cast();
}

/// `ERTS_BIF_PREP_TRAP0..4(Ret, Trap, Proc, A0..)`: prepare the trap export and return
/// `Term::NON_VALUE` without allocating a trap wrapper.
// Port of erts/emulator/beam/bif.h:339-381 (ERTS_BIF_PREP_TRAP0..4), OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn erts_bif_prep_trap_ret(
    c_p: &mut crate::CP<'_>,
    entry: &'static arinsal_term::ExportEntry,
    args: &[Term],
) -> Term {
    let reg = crate::beam_common::erts_proc_sched_x_reg_array(c_p.process());
    erts_bif_prep_trap(c_p, reg, entry, args);
    Term::NON_VALUE
}

/// `ERTS_BIF_YIELD0..4(BIF_TRAP_EXPORT(bif), p, args..)`: `ERTS_VBUMP_ALL_REDS`, then
/// `ERTS_BIF_PREP_TRAPn` to the BIF's own export, returning `Term::NON_VALUE`.
// Port of erts/emulator/beam/bif.h (ERTS_BIF_YIELD0..4), OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn erts_bif_yield_ret(
    c_p: &mut crate::CP<'_>,
    bif_number: usize,
    args: &[Term],
) -> Term {
    crate::bif_traps::vbump_all_reds(c_p);
    erts_bif_prep_trap_ret(c_p, crate::bif_table::trap_export(bif_number), args)
}

/// `BIF_TRAP0..4(Trap, p, A0..)`: prepare the trap export and return `THE_NON_VALUE`.
// Port of erts/emulator/beam/bif.h:392-434 (BIF_TRAP0..4), OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn bif_trap_export(
    c_p: &mut crate::CP<'_>,
    entry: &'static arinsal_term::ExportEntry,
    args: &[Term],
) -> u64 {
    let reg = crate::beam_common::erts_proc_sched_x_reg_array(c_p.process());
    erts_bif_prep_trap(c_p, reg, entry, args);
    arinsal_term::THE_NON_VALUE
}

/// `ERTS_BIF_YIELD0..4` returning `THE_NON_VALUE` directly for `bif_table[].f` bodies.
// Port of erts/emulator/beam/bif.h (ERTS_BIF_YIELD0..4), OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn bif_yield(c_p: &mut crate::CP<'_>, bif_number: usize, args: &[Term]) -> u64 {
    crate::bif_traps::vbump_all_reds(c_p);
    bif_trap_export(c_p, crate::bif_table::trap_export(bif_number), args)
}

/// `hibernate/3`.
// Port of erts/emulator/beam/bif.c:1366-1428 (`hibernate_3`), OTP-29.1.1.
pub(crate) extern "C" fn hibernate_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let registers = crate::proc_create::raw::registers_at(reg.cast());
    let [module, function, args] = crate::bif_table::bif_args::<3>(reg);
    if module.as_atom().is_none() || function.as_atom().is_none() {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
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
            return crate::native_hooks::from_raw(bif_system_limit(c_p));
        }
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }

    // `BIF_P->stop = BIF_P->hend - CP_SIZE`; `return_trace_frames = 0`; `catches = 0`.
    let keep = arinsal_term::erts_cp_size();
    let words = p.heap().stack_words();
    if words >= keep {
        p.heap_mut().release_stack(words - keep);
    }
    if arinsal_term::erts_frame_layout() == arinsal_term::ErtsFrameLayout::FpRa {
        let stop = p.heap().abi.stop;
        p.heap_mut().abi.set_frame_pointer(stop);
    }
    p.heap_mut().abi.return_trace_frames = 0;
    p.heap_mut().abi.catches = 0;

    crate::beam_common::erts_hibernate(p, &mut registers.x_reg_array, 3);
    // `BIF_TRAP_CODE_PTR(BIF_P, beam_run_process, 3)`.
    p.heap_mut().abi.arity = 3;
    p.heap_mut().abi.i = crate::beam_jit_main::beam_run_process();
    p.heap_mut().abi.exc.freason = arinsal_term::exc::TRAP;
    crate::native_hooks::from_raw(arinsal_term::THE_NON_VALUE)
}

/// `BIF_ERROR(c_p, freason)`: only `freason` (a cause is already in `fvalue`); `handle_error`
/// names the BIF from `c_p->current` and its arguments from the register array the BIF was
/// called with.
// Port of erts/emulator/beam/bif.h (BIF_ERROR), OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn bif_error(c_p: *mut ProcessHeader, freason: u64) -> u64 {
    crate::raw::beam_common_ffi::exception_fields(c_p).freason = freason;
    arinsal_term::THE_NON_VALUE
}

/// Store the reason while preparing a BIF helper's `THE_NON_VALUE` return.
// Port of erts/emulator/beam/bif.h (ERTS_BIF_PREP_ERROR), OTP-29.1.1.
pub(crate) fn erts_bif_prep_error(c_p: &mut crate::CP<'_>, freason: u64) -> Term {
    c_p.heap_mut().abi.exc.freason = freason;
    Term::NON_VALUE
}

/// `ERTS_BIF_ERROR_TRAPPED0..3`: restore the original BIF's export and argument
/// registers before returning `THE_NON_VALUE` with its reason.
// Port of erts/emulator/beam/bif.h (ERTS_BIF_ERROR_TRAPPED0..3), OTP-29.1.1.
pub(crate) fn bif_error_trapped(
    c_p: &mut crate::CP<'_>,
    reg: *mut Term,
    bif: &'static arinsal_term::ExportEntry,
    args: &[Term],
    freason: u64,
) -> u64 {
    let abi = &mut c_p.heap_mut().abi;
    abi.exc.freason = freason;
    abi.current = std::ptr::from_ref(&bif.info.mfa).cast();
    for (index, arg) in args.iter().copied().enumerate() {
        crate::bif_table::set_bif_arg(reg, index, arg);
    }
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
    let exc = crate::raw::beam_common_ffi::exception_fields(c_p);
    exc.fvalue = crate::native_hooks::raw(cause);
    exc.freason = arinsal_term::exc::EXC_BADARG | arinsal_term::exc::EXF_HAS_EXT_INFO;
    arinsal_term::THE_NON_VALUE
}

/// `BIF_ERROR(c_p, SYSTEM_LIMIT)`.
// Port of erts/emulator/beam/bif.h (BIF_ERROR), OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn bif_system_limit(c_p: *mut ProcessHeader) -> u64 {
    bif_error(c_p, arinsal_term::exc::EXC_SYSTEM_LIMIT)
}

/// `BUMP_REDS(p, gc)`: consume `gc` reductions from `p->fcalls`, clamping at zero.
// Port of erts/emulator/beam/bif.h:71-78 (BUMP_REDS, BEAMASM branch), OTP-29.1.1.
#[inline(always)]
pub(crate) fn bump_reds(c_p: &mut crate::CP<'_>, gc: i32) {
    let fcalls = &mut c_p.heap_mut().abi.fcalls;
    *fcalls = fcalls.wrapping_sub(gc).max(0);
}

/// `BUMP_ALL_REDS(p)`: consume the rest of the process's reduction budget.
// Port of erts/emulator/beam/bif.h:80-83 (BUMP_ALL_REDS, BEAMASM branch), OTP-29.1.1.
#[inline(always)]
pub(crate) fn bump_all_reds(c_p: &mut crate::CP<'_>) {
    c_p.heap_mut().abi.fcalls = 0;
}

/// `bump_reductions/1`: `BIF_RET2(am_true, min(reds, CONTEXT_REDS))`.
// Port of erts/emulator/beam/bif.c (bump_reductions_1), OTP-29.1.1.
pub(crate) extern "C" fn bump_reductions_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [reds] = bif_args::<1>(reg);
    let Some(reds) = reds.as_small().filter(|reds| *reds >= 0) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    let p = &mut crate::CP::bif_p(c_p);
    // `reds > CONTEXT_REDS` is capped; BIF_RET2 bumps after the cap.
    let reds = reds.min(i64::from(crate::process::CONTEXT_REDS)) as i32;
    bump_reds(p, reds);
    crate::native_hooks::from_raw(crate::native_hooks::raw(Term::atom(atoms::TRUE)))
}

/// `monitor/2`.
// Port of erts/emulator/beam/bif.c:1030 (monitor_2), OTP-29.1.1.
pub(crate) extern "C" fn monitor_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<2>(reg);
    crate::native_hooks::from_raw(monitor(p, args[0], args[1], 0, None).word())
}

/// `monitor/3`.
// Port of erts/emulator/beam/bif.c:1036 (monitor_3), OTP-29.1.1.
pub(crate) extern "C" fn monitor_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<3>(reg);
    let Some((add_oflags, tag)) = erts_monitor_opts(args[2]) else {
        return crate::native_hooks::from_raw(badarg_ext(p, Term::atom(atoms::BADOPT)).word());
    };
    crate::native_hooks::from_raw(monitor(p, args[0], args[1], add_oflags, tag).word())
}

/// `demonitor/1`.
// Port of erts/emulator/beam/bif.c:598 (demonitor_1), OTP-29.1.1.
pub(crate) extern "C" fn demonitor_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<1>(reg);
    crate::native_hooks::from_raw(match erts_demonitor(p, args[0]) {
        Ok((Demonitor::False | Demonitor::True, _)) => Term::atom(atoms::TRUE).word(),
        Ok((Demonitor::Yield, _)) => erts_bif_prep_yield_return(p, Term::atom(atoms::TRUE)).word(),
        Err(()) => erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG).word(),
    })
}

/// `demonitor/2`.
// Port of erts/emulator/beam/bif.c:613 (demonitor_2), OTP-29.1.1.
pub(crate) extern "C" fn demonitor_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<2>(reg);
    let Some((flush, info)) = crate::signals::demonitor_flags(args[1]) else {
        return crate::native_hooks::from_raw(
            erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG).word(),
        );
    };
    let (res, multi) = match erts_demonitor(p, args[0]) {
        Ok(state) => state,
        Err(()) => {
            return crate::native_hooks::from_raw(
                erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG).word(),
            );
        }
    };
    let result = Term::atom(if info && res == Demonitor::False {
        atoms::FALSE
    } else {
        atoms::TRUE
    });
    crate::native_hooks::from_raw(match res {
        Demonitor::False | Demonitor::True => {
            if flush && (res == Demonitor::False || multi) {
                return crate::native_hooks::from_raw(
                    crate::signals::flush_monitor_trap(p, args[0], multi, result).word(),
                );
            }
            result.word()
        }
        // Return true after yield.
        Demonitor::Yield if flush => {
            crate::bif_traps::vbump_all_reds(p);
            crate::signals::flush_monitor_trap(p, args[0], multi, result).word()
        }
        Demonitor::Yield => erts_bif_prep_yield_return(p, result).word(),
    })
}

/// `monitor(Type, Item [, Opts])`: `erts_monitor_opts` for `monitor/3`, then the type arms.
// Port of erts/emulator/beam/bif.c:758 (monitor), OTP-29.1.1.
fn monitor(
    p: &mut crate::CP<'_>,
    kind: Term,
    target: Term,
    add_oflags: u32,
    tag: Option<Term>,
) -> Term {
    if kind == Term::atom(atoms::PROCESS) {
        // `is_internal_pid`, then `is_atom` (a local name).
        if let Some(pid) = Pid::from_term(target) {
            return monitor_process(p, Some(pid), Term::NIL, target, add_oflags, tag);
        }
        return monitor_process_other(p, target, add_oflags, tag);
    }
    monitor_non_process(p, kind, target, add_oflags, tag)
}

#[cold]
#[inline(never)]
fn monitor_process_other(
    p: &mut crate::CP<'_>,
    target: Term,
    add_oflags: u32,
    tag: Option<Term>,
) -> Term {
    if let Some(name) = target.as_atom() {
        let pid = crate::register::whereis_proc(Some(p.process()), name);
        return monitor_process(p, pid, target, target, add_oflags, tag);
    }
    // `is_external_pid` of another node: the distribution.
    if let Some(dep) = crate::dist::monitor_dist_entry(target) {
        return crate::dist::monitor_remote(p, target, add_oflags, tag, dep);
    }
    // `is_tuple(target)`: `{Name, Node}`. A node other than `nonode@nohost` is badarg while this
    // node is not alive, before `erts_find_or_insert_dist_entry` can create its entry.
    if let Some((name, node)) = crate::dist::name_node_tuple(target) {
        if node != atoms::NONAME && !crate::dist::erts_is_this_node_alive() {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        }
        let dep = crate::node_tables::find_or_insert_dist_entry(node);
        if !dep.is_this() {
            return crate::dist::monitor_remote(p, target, add_oflags, tag, dep);
        }
        // This node: a local name.
        let pid = crate::register::whereis_proc(Some(p.process()), name);
        return monitor_process(p, pid, Term::atom(name), target, add_oflags, tag);
    }
    // A pid of another incarnation of this node never matches a live process.
    if target.classify() == arinsal_term::TermKind::Pid {
        return monitor_process(p, None, Term::NIL, target, add_oflags, tag);
    }
    erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG)
}

#[cold]
#[inline(never)]
fn monitor_non_process(
    p: &mut crate::CP<'_>,
    kind: Term,
    target: Term,
    add_oflags: u32,
    tag: Option<Term>,
) -> Term {
    let me = p.process().pid();
    if kind == Term::atom(atoms::PORT) {
        return crate::signals::monitor_port(p, me, target, add_oflags, tag);
    }
    if kind == Term::atom(atoms::TIME_OFFSET) {
        // Port of erts/emulator/beam/bif.c:952-964 (monitor, am_time_offset) and
        // erl_time_sup.c:1964-1970 (erts_monitor_time_offset), OTP-29.1.1.
        if target != Term::atom(atoms::CLOCK_SERVICE) {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        }
        let ref_term = if add_oflags & crate::monitor_link::node_flag::STATE_ALIAS_MASK != 0 {
            crate::natives::erl_bif_unique::erts_make_pid_ref(p)
        } else {
            crate::natives::erl_bif_unique::erts_make_ref(p)
        };
        let (origin, target_half) = ProcessMonitor::create_with_oflags(
            node_type::MONITOR_TIME_OFFSET,
            ref_term,
            add_oflags,
            me.into(),
            target,
            Term::NIL,
            tag,
        );
        p.monitors_mut().insert(origin);
        crate::natives::erl_time_sup::erts_monitor_time_offset(target_half);
        if add_oflags & crate::monitor_link::node_flag::PRIO_ML != 0 {
            p.prio_item_added(crate::receive::PrioItemType::Monitor);
        }
        return ref_term;
    }
    badarg_ext(p, Term::atom(atoms::BADTYPE))
}

/// The `local_process` arm of `monitor`: one `erts_monitor_create` for both halves, the origin
/// into `ERTS_P_MONITORS(c_p)`, the target half sent by `erts_proc_sig_send_monitor`; a target
/// that does not exist gets the `noproc` DOWN.
// Port of erts/emulator/beam/bif.c:779 (monitor: local_process) and erl_proc_sig_queue.c:2954
// (erts_proc_sig_send_monitor), OTP-29.1.1.
#[inline]
fn monitor_process(
    p: &mut crate::CP<'_>,
    pid: Option<Pid>,
    name: Term,
    target: Term,
    add_oflags: u32,
    tag: Option<Term>,
) -> Term {
    let me = p.process().pid();
    let ref_term = if add_oflags & crate::monitor_link::node_flag::STATE_ALIAS_MASK != 0 {
        crate::natives::erl_bif_unique::erts_make_pid_ref(p)
    } else {
        crate::natives::erl_bif_unique::erts_make_ref(p)
    };
    // No monitoring of self.
    if pid == Some(me) {
        return ref_term;
    }
    // `erts_proc_sig_send_monitor(c_p, ...)` keeps both `c_p` and its scheduler data at the
    // proc_queue_signal call, where a normal scheduler holds the monitor as pending_signal.
    if let Some(pid) = pid {
        let (origin, target_half) = ProcessMonitor::create_with_oflags(
            node_type::MONITOR_PROC,
            ref_term,
            add_oflags,
            me.into(),
            pid.into(),
            name,
            crate::signals::monitor_tag(tag),
        );
        p.monitors_mut().insert(origin);
        match crate::erts_proc_sig_send_monitor(Some(p.process()), me.into(), pid, target_half) {
            Ok(()) => {
                if add_oflags & crate::monitor_link::node_flag::PRIO_ML != 0 {
                    // bif.c monitor `done:` (add_oflags & ERTS_ML_FLG_PRIO_ML).
                    p.prio_item_added(crate::receive::PrioItemType::Monitor);
                }
            }
            Err(half) => {
                crate::erl_proc_sig_queue::send_noproc_down_half(p, pid, half);
            }
        }
    } else {
        crate::signals::send_noproc_down(p, me, ref_term, name, pid, target, add_oflags, tag);
    }
    ref_term
}

/// `erts_monitor_opts(opts, &tag)`: the `add_oflags` (`ERTS_ML_FLG_PRIO_ML` and the
/// `ERTS_ML_STATE_ALIAS_*` state) and the tag (`None` for `THE_NON_VALUE`); `None` is the
/// `(Uint32) ~0` of a bad option list.
// Port of erts/emulator/beam/bif.c:702 (erts_monitor_opts), OTP-29.1.1.
pub(crate) fn erts_monitor_opts(opts: Term) -> Option<(u32, Option<Term>)> {
    use crate::monitor_link::node_flag;
    let mut add_oflags = 0;
    let mut tag = None;
    let mut bad = false;
    crate::signals::each_list_item(opts, |opt| {
        if bad {
            return;
        }
        if opt == Term::atom(atoms::PRIORITY) {
            add_oflags |= node_flag::PRIO_ML;
            return;
        }
        match arinsal_term::erl_term::tuple_pair(opt) {
            Some((key, value)) if key == Term::atom(atoms::ALIAS) => {
                add_oflags &= !node_flag::STATE_ALIAS_MASK;
                if value == Term::atom(atoms::EXPLICIT_UNALIAS) {
                    add_oflags |= node_flag::STATE_ALIAS_UNALIAS;
                } else if value == Term::atom(atoms::DEMONITOR) {
                    add_oflags |= node_flag::STATE_ALIAS_DEMONITOR;
                } else if value == Term::atom(atoms::REPLY_DEMONITOR) {
                    add_oflags |= node_flag::STATE_ALIAS_ONCE;
                } else {
                    bad = true;
                }
            }
            Some((key, value)) if key == Term::atom(atoms::TAG) => tag = Some(value),
            _ => bad = true,
        }
    })?;
    (!bad).then_some((add_oflags, tag))
}

#[cold]
#[inline(never)]
fn demonitor_non_internal_ref(reference: Term) -> Result<(Demonitor, bool), ()> {
    if reference.classify() == arinsal_term::TermKind::Ref
        && crate::dist::ctl_is_this_node(reference)
    {
        Ok((Demonitor::False, false))
    } else {
        Err(())
    }
}

use crate::dist::DemonitorRes as Demonitor;

/// bif.c `demonitor(c_p, ref, multip)`: `Ok((res, multi))` for `am_false`, `am_true` and
/// `am_yield`, `Err` for `am_badarg`.
// Port of erts/emulator/beam/bif.c:437 (demonitor), OTP-29.1.1.
fn erts_demonitor(p: &mut crate::CP<'_>, reference: Term) -> Result<(Demonitor, bool), ()> {
    if !reference.is_internal_ref() {
        return demonitor_non_internal_ref(reference);
    }
    if reference.is_magic_ref() {
        return Ok((Demonitor::False, false));
    }
    let me = p.process().pid();
    let mon = match p.monitors_mut().demonitor_delete(reference, me.into()) {
        Ok(mon) => mon,
        Err(code) if code == Term::atom(atoms::BADARG) => return Err(()),
        Err(_) => return Ok((Demonitor::False, false)),
    };
    let flags = mon.view().flags();
    if flags & crate::monitor_link::node_flag::STATE_ALIAS_MASK
        != crate::monitor_link::node_flag::STATE_ALIAS_UNALIAS
        && flags & crate::monitor_link::node_flag::PRIO_ALIAS != 0
    {
        {
            let (heap, _, psd) = p.rootset_mut();
            Process::prio_item_deleted(
                &mut heap.abi.sig_qs,
                psd,
                crate::receive::PrioItemType::Alias,
            );
        };
    }
    if flags & crate::monitor_link::node_flag::PRIO_ML != 0 {
        {
            let (heap, _, psd) = p.rootset_mut();
            Process::prio_item_deleted(
                &mut heap.abi.sig_qs,
                psd,
                crate::receive::PrioItemType::Monitor,
            );
        };
    }
    match flags & crate::monitor_link::node_flag::TYPE_MASK {
        node_type::MONITOR_TIME_OFFSET => {
            crate::natives::erl_time_sup::erts_demonitor_time_offset(mon);
            return Ok((Demonitor::True, true));
        }
        node_type::MONITOR_PORT => {
            let port = mon.view().other();
            if port.is_port() {
                crate::port::demonitor_port(p, port, mon);
            }
        }
        node_type::MONITOR_DIST_PORT => drop(mon),
        // The origin half itself is the demonitor signal (erts_proc_sig_send_demonitor).
        node_type::MONITOR_PROC => {
            crate::erl_proc_sig_queue::erts_proc_sig_send_demonitor(
                Some(p.process()),
                p.pid().into(),
                false,
                mon,
            );
        }
        node_type::MONITOR_DIST_PROC => {
            return Ok((crate::dist::demonitor_dist_proc(p, mon), false));
        }
        kind => unreachable!("demonitor of an origin of monitor type {kind}"),
    }
    Ok((Demonitor::True, false))
}

/// `BIF_ERROR(c_p, BADARG | EXF_HAS_EXT_INFO)` with `c_p->fvalue = cause`.
// Port of erts/emulator/beam/bif.h (BIF_ERROR), OTP-29.1.1.
pub(crate) fn badarg_ext(p: &mut crate::CP<'_>, cause: Term) -> Term {
    p.heap_mut().abi.exc.fvalue = cause.word();
    p.heap_mut().abi.exc.freason =
        arinsal_term::exc::EXC_BADARG | arinsal_term::exc::EXF_HAS_EXT_INFO;
    Term::NON_VALUE
}

/// `make_fun/3`: `BIF_RET(ep->lambda)` of the export, made a stub when it does not exist.
// Port of erts/emulator/beam/bif.c (make_fun_3), OTP-29.1.1.
pub(crate) extern "C" fn make_fun_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [module, function, arity] = bif_args::<3>(reg);
    let (Some(module), Some(function), Some(arity)) =
        (module.as_atom(), function.as_atom(), arity.as_small())
    else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    // `arity < 0 || arity > MAX_ARG`.
    let Ok(arity) = u32::try_from(arity) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    if arity > u32::from(u8::MAX) {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    // erts_export_get_or_make_stub, then `BIF_RET(ep->lambda)`: the export's shared literal
    // fun, built at its first request.
    crate::native_hooks::from_raw(crate::native_hooks::raw(arinsal_term::export_lambda(
        module, function, arity,
    )))
}

/// `self/0`: `c_p->common.id`, already the tagged pid on the header.
// Port of erts/emulator/beam/bif.c (self_0), OTP-29.1.1.
pub(crate) extern "C" fn self_0(c_p: *mut ProcessHeader, _reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    crate::native_hooks::from_raw(
        p.heap()
            .abi
            .common
            .id
            .load(std::sync::atomic::Ordering::Relaxed),
    )
}

/// `group_leader/0`: `BIF_RET(BIF_P->group_leader)`.
// Port of erts/emulator/beam/bif.c (group_leader_0), OTP-29.1.1.
pub(crate) extern "C" fn group_leader_0(
    c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    crate::native_hooks::from_raw(p.heap().abi.group_leader.word())
}

/// `erts_internal:group_leader/2`: set a local leader or send a distribution signal.
// Port of erts/emulator/beam/bif.c (erts_internal_group_leader_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_group_leader_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [leader, target] = crate::bif_table::bif_args::<2>(reg);
    crate::native_hooks::from_raw(group_leader_2(p, leader, target).word())
}

// Port of erts/emulator/beam/bif.c (erts_internal_group_leader_2), OTP-29.1.1.
fn group_leader_2(p: &mut crate::CP<'_>, leader: Term, target: Term) -> Term {
    if leader.classify() != arinsal_term::TermKind::Pid {
        return Term::atom(atoms::BADARG);
    }
    if let Some(pid) = Pid::from_term(target) {
        use crate::erl_process::process_lock::{
            ERTS_PROC_LOCK_BUSY, ERTS_PROC_LOCK_MAIN, erts_try_lock_sig_free_proc,
        };
        let set = if Some(pid) == p.process().self_pid() {
            erts_set_group_leader(p, leader)
        } else {
            let Some(rp) = erts_try_lock_sig_free_proc(pid, ERTS_PROC_LOCK_MAIN, None) else {
                return Term::atom(atoms::BADARG);
            };
            if rp == ERTS_PROC_LOCK_BUSY {
                return Term::atom(atoms::FALSE);
            }
            let mut main = crate::MainLock::from_held(rp.native_abi());
            erts_set_group_leader(&mut crate::CP::new(&rp, &mut main), leader)
        };
        return Term::atom(if set { atoms::TRUE } else { atoms::BADARG });
    }
    if target.classify() == arinsal_term::TermKind::Pid {
        let dep = crate::node_tables::external_dist_entry(target).expect("external pid node");
        if dep.is_this() {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        }
        use crate::dist::{DsigPrep, DsigSendRes, DspLock, ErtsDSigSendContext};
        let mut ctx = ErtsDSigSendContext::default();
        let (code, _) = crate::dist::erts_dsig_prepare(
            &mut ctx,
            &dep,
            Some(&mut *p),
            DspLock::NoLock,
            false,
            true,
            true,
        );
        match code {
            DsigPrep::NotAlive | DsigPrep::NotConnected => {}
            DsigPrep::Pending | DsigPrep::Connected => {
                // erts_dsig_send_group_leader: {DOP_GROUP_LEADER, Leader, Remote}.
                ctx.set_ctl(7, &[leader, target]);
                if crate::dist::dsig_send_ctl(&mut ctx, Some(&mut *p)) == DsigSendRes::Yield {
                    return erts_bif_prep_yield_return(p, Term::atom(atoms::TRUE));
                }
            }
            DsigPrep::WouldSuspend => unreachable!("group_leader allows suspension"),
        }
        return Term::atom(atoms::TRUE);
    }
    Term::atom(atoms::BADARG)
}

/// Store the leader with MAIN held; the dirty scheduler may still own the young heap.
// Port of erts/emulator/beam/bif.c:4861 (erts_set_group_leader), OTP-29.1.1.
pub(crate) fn erts_set_group_leader(p: &mut crate::CP<'_>, leader: Term) -> bool {
    use crate::psflg;
    let state = p
        .heap_mut()
        .abi
        .state
        .load(std::sync::atomic::Ordering::Relaxed);
    if state & psflg::EXITING != 0 {
        return false;
    }
    let leader = if state & psflg::DIRTY_RUNNING == 0 {
        if leader.is_immed() {
            leader
        } else {
            arinsal_term::copy_struct(
                leader,
                &mut arinsal_term::ProcessHeapHandle(p.heap_mut()),
                arinsal_term::size_object(leader),
            )
        }
    } else {
        let words = arinsal_term::size_object(leader);
        let mut fragment = arinsal_term::message::NodeFragment::new_message_buffer(words);
        let leader = arinsal_term::copy_struct(leader, &mut fragment.fragment_mut(), words);
        p.heap_mut().link_message_buffer(fragment);
        leader
    };
    p.heap_mut().abi.group_leader = leader;
    true
}

/// `process_flag/2`.
// Port of erts/emulator/beam/bif.c (process_flag_2), OTP-29.1.1.
pub(crate) extern "C" fn process_flag_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [flag, value] = crate::bif_table::bif_args::<2>(reg);
    crate::native_hooks::from_raw(process_flag(p, flag, value).word())
}

/// The arms of `process_flag_2`, then `process_flag_aux` (`save_calls`). The scheduling arms
/// change the process struct the scheduler reads (its user priority, run queue binding and
/// signal buffers) through the process itself, as erts changes them on `BIF_P`.
// Port of erts/emulator/beam/bif.c (process_flag_2, process_flag_aux), OTP-29.1.1.
fn process_flag(p: &mut crate::CP<'_>, flag: Term, value: Term) -> Term {
    // Port of erts/emulator/beam/bif.c:2028-2237 (process_flag_2): compare BIF_ARG_1 to
    // each `am_*` in order. `trap_exit` is `BIF_P->flags & F_TRAP_EXIT`, not a string table.
    if flag == Term::atom(atoms::ASYNC_DIST) {
        let old = p.heap().has_flag(arinsal_term::pflags::F_ASYNC_DIST);
        if value == Term::atom(atoms::FALSE) {
            p.heap_mut()
                .set_flag(arinsal_term::pflags::F_ASYNC_DIST, false);
        } else if value == Term::atom(atoms::TRUE) {
            p.heap_mut()
                .set_flag(arinsal_term::pflags::F_ASYNC_DIST, true);
        } else {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        }
        return Term::atom(if old { atoms::TRUE } else { atoms::FALSE });
    }
    if flag == Term::atom(atoms::ERROR_HANDLER) {
        if value.as_atom().is_none() {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        }
        let old = crate::proc_create::raw::erts_psd_set_term(
            p.psd_mut(),
            crate::proc_create::raw::ERTS_PSD_ERROR_HANDLER,
            Some(value),
        );
        return old.unwrap_or(Term::atom(atoms::ERROR_HANDLER));
    }
    if flag == Term::atom(atoms::PRIORITY) {
        use crate::Priority;
        let priority = match value.as_atom() {
            Some(atoms::MAX) => Priority::Max,
            Some(atoms::HIGH) => Priority::High,
            Some(atoms::NORMAL) => Priority::Normal,
            Some(atoms::LOW) => Priority::Low,
            _ => {
                return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
            }
        };
        let old = p.process().set_user_priority(
            priority,
            crate::signals::delayed_gc_qmask(p.process().psd()),
        );
        return crate::natives::proc::priority_term(old);
    }
    if flag == Term::atom(atoms::TRAP_EXIT) {
        let old = p.process().trap_exit();
        if value == Term::atom(atoms::TRUE) {
            p.heap_mut()
                .set_flag(arinsal_term::pflags::F_TRAP_EXIT, true);
        } else if value == Term::atom(atoms::FALSE) {
            p.heap_mut()
                .set_flag(arinsal_term::pflags::F_TRAP_EXIT, false);
        } else {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        }
        return Term::atom(if old { atoms::TRUE } else { atoms::FALSE });
    }
    if flag == Term::atom(atoms::SCHEDULER) {
        let Some(sched) = value.as_small().filter(|&sched| sched >= 0) else {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        };
        let sched = sched as usize;
        let binding = crate::erts_proc_sched_data_ref(p.process(), |esdp| {
            if sched > esdp.scheduler_count() {
                return None;
            }
            Some(p.process().bind_scheduler(esdp, sched))
        })
        .expect("process_flag runs on its scheduler");
        let Some((old, moves)) = binding else {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        };
        let old_value = Term::make_small(old as i64);
        if moves {
            // ERTS_BIF_YIELD_RETURN_X(BIF_P, old_value, am_scheduler).
            crate::bif_traps::vbump_all_reds(p);
            return erts_bif_prep_trap_ret(
                p,
                crate::natives::bif::bif_return_trap_export(),
                &[old_value, flag],
            );
        }
        return old_value;
    }
    if flag == Term::atom(atoms::FULLSWEEP_AFTER) {
        let Some(new) = value.as_small().filter(|&n| n >= 0) else {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        };
        let old = std::mem::replace(&mut p.heap_mut().abi.max_gen_gcs, new as u16);
        return Term::make_small(i64::from(old));
    }
    if flag == Term::atom(atoms::MIN_HEAP_SIZE) {
        let Some(new) = value.as_small().filter(|&n| n >= 0) else {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        };
        let new = crate::erl_gc::process_heap_minimum(
            new,
            crate::erl_init::H_MIN_SIZE.load(std::sync::atomic::Ordering::Relaxed),
        );
        let old = std::mem::replace(&mut p.heap_mut().abi.min_heap_size, new);
        return Term::make_small(old as i64);
    }
    if flag == Term::atom(atoms::MIN_BIN_VHEAP_SIZE) {
        let Some(new) = value.as_small().filter(|&n| n >= 0) else {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        };
        let new = crate::erl_gc::process_heap_minimum(
            new,
            crate::erl_init::BIN_VH_MIN_SIZE.load(std::sync::atomic::Ordering::Relaxed),
        );
        let old = std::mem::replace(&mut p.heap_mut().abi.min_vheap_size, new as u64);
        return Term::make_small(old as i64);
    }
    if flag == Term::atom(atoms::MAX_HEAP_SIZE) {
        return crate::natives::proc::max_heap_flag(p, value);
    }
    if flag == Term::atom(atoms::MESSAGE_QUEUE_DATA) {
        let old = p.erts_change_message_queue_management(value);
        if old.is_non_value() {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        }
        return old;
    }
    if flag == Term::atom(atoms::SENSITIVE) {
        // Port of erts/emulator/beam/bif.c:2173-2197 (am_sensitive): F_SENSITIVE in
        // ERTS_P_ALL_TRACE_FLAGS(BIF_P), written with BIF_P's locks held.
        let on = if value == Term::atom(atoms::TRUE) {
            true
        } else if value == Term::atom(atoms::FALSE) {
            false
        } else {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        };
        let old = p
            .process()
            .erts_set_sensitive(on, crate::trace::F_SENSITIVE);
        let old = Term::atom(if old { atoms::TRUE } else { atoms::FALSE });
        // BIF_RET2(old_value, CONTEXT_REDS): rescheduled at once so the setting takes
        // effect.
        bump_reds(p, CONTEXT_REDS);
        return old;
    }
    if flag == Term::atom(atoms::MONITOR_NODES) {
        return crate::node_tables::erts_monitor_nodes(p, value, Term::NIL);
    }
    // SAFETY: `flag` is a live term of the caller's heap (BIF_ARG_1).
    if let Some(tuple) = unsafe { flag.tuple_ref() }
        && tuple.len() == 2
        && tuple.get(0) == Some(Term::atom(atoms::MONITOR_NODES))
    {
        let options = tuple.get(1).expect("2-tuple");
        return crate::node_tables::erts_monitor_nodes(p, value, options);
    }
    let old = crate::natives::proc::process_flag_aux(p.as_ptr(), None, flag, value);
    if old == Term::atom(atoms::BADARG) {
        return erts_bif_prep_error(
            p,
            arinsal_term::exc::EXC_BADARG | arinsal_term::exc::EXF_HAS_EXT_INFO,
        );
    }
    old
}

/// `CONTEXT_REDS`.
const CONTEXT_REDS: i32 = 4000;

/// `erlang:'!'/2` (`ebif_bang_2`): `erl_send`.
// Port of erts/emulator/beam/bif.c (ebif_bang_2), OTP-29.1.1.
pub(crate) extern "C" fn ebif_bang_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(erl_send(c_p, reg))
}

/// `send/2`: `erl_send`. The `send` instruction calls it through the `send/2` export
/// (`emit_send`).
// Port of erts/emulator/beam/bif.c (send_2) and jit/arm/instr_bif.cpp (emit_send), OTP-29.1.1.
#[unsafe(no_mangle)]
pub(crate) extern "C" fn send_2(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    crate::native_hooks::from_raw(erl_send(c_p, reg))
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::Send2Fn = send_2;

/// `erl_send(c_p, reg, BIF_ARG_1, BIF_ARG_2)`: `do_send`, then `ERTS_VBUMP_REDS(p, 4)` and the
/// message as the value, or `ERTS_BIF_PREP_YIELD_RETURN` when that used up the slice.
// Port of erts/emulator/beam/bif.c (erl_send), OTP-29.1.1.
#[inline(always)]
fn erl_send(c_p: *mut ProcessHeader, reg: *mut Term) -> u64 {
    let [to, msg] = crate::bif_table::bif_args::<2>(reg);
    let mut refp = Term::NIL;
    let mut ctxp = Term::NIL;
    let result = do_send(
        c_p,
        to,
        msg,
        msg,
        SendOptions::default(),
        &mut refp,
        &mut ctxp,
    );
    let p = &mut crate::CP::bif_p(c_p);
    if result >= 0 {
        return send_return(p, msg).word();
    }
    match result {
        SEND_NOCONNECT => msg.word(),
        // The sender is suspended on the busy port; the send is redone through the send/2
        // export once it is resumed.
        SEND_YIELD => bif_yield(p, crate::bif_table::BIF_ERLANG_SEND_2, &[to, msg]),
        SEND_YIELD_RETURN => erts_bif_prep_yield_return(p, msg).word(),
        SEND_AWAIT_RESULT => send_await_result(p, refp, msg, msg).word(),
        SEND_BADARG => bif_badarg(c_p),
        SEND_SYSTEM_LIMIT => bif_system_limit(c_p),
        SEND_USER_ERROR => bif_error(c_p, arinsal_term::exc::EXC_ERROR),
        SEND_INTERNAL_ERROR => bif_error(c_p, arinsal_term::exc::EXC_INTERNAL_ERROR),
        SEND_YIELD_CONTINUE => send_yield_continue(p, ctxp).word(),
        _ => unreachable!("invalid send result code {result}"),
    }
}

/// `SEND_YIELD_CONTINUE`: `BUMP_ALL_REDS`, then `BIF_TRAP1` to `dsend_continue_trap_export`
/// with the send context.
// Port of erts/emulator/beam/bif.c (erl_send, send_3: SEND_YIELD_CONTINUE), OTP-29.1.1.
#[cold]
#[inline(never)]
fn send_yield_continue(p: &mut crate::CP<'_>, ctx: Term) -> Term {
    // Port of erts/emulator/beam/bif.c:2789,2898 (BUMP_ALL_REDS), OTP-29.1.1.
    bump_all_reds(p);
    erts_bif_prep_trap_ret(p, crate::natives::bif::dsend_continue_export(), &[ctx])
}

/// `erts_internal:dsend_continue_trap/1`, the hidden trap export a fragmented distributed send
/// traps to: resume `erts_dsig_send` on the context in the magic binary, and trap again while
/// fragments remain. Collection stays disabled while the send is parked.
// Port of erts/emulator/beam/bif.c:2806-2843 (dsend_continue_trap_1), OTP-29.1.1.
pub(crate) extern "C" fn dsend_continue_trap_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [context] = bif_args::<1>(reg);
    let outcome = context
        .with_magic_payload_mut::<crate::bif_traps::TrapContext<crate::dist::ErtsDSigSendContext>, _>(
            |ctx| {
                let ctx = &mut ctx.0;
                let result = crate::dist::dsend_continue(p, ctx);
                (result, ctx.return_term, ctx.no_suspend)
            },
        );
    let Some((result, return_term, no_suspend)) = outcome else {
        p.set_gc_enabled(true);
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    crate::native_hooks::from_raw(match result {
        crate::dist::DsigSendRes::Ok => {
            p.set_gc_enabled(true);
            return_term.word()
        }
        crate::dist::DsigSendRes::Yield if no_suspend => {
            p.set_gc_enabled(true);
            Term::atom(atoms::NOSUSPEND).word()
        }
        crate::dist::DsigSendRes::Yield => {
            // ERTS_BIF_YIELD_RETURN(BIF_P, ctx->return_term).
            p.set_gc_enabled(true);
            erts_bif_prep_yield_return(p, return_term).word()
        }
        crate::dist::DsigSendRes::TooLarge => {
            // ERTS_DSIG_SEND_TOO_LRG: erts_set_gc_state(BIF_P, 1); BIF_ERROR(SYSTEM_LIMIT).
            p.set_gc_enabled(true);
            bif_system_limit(c_p)
        }
        crate::dist::DsigSendRes::Continue => {
            // Port of erts/emulator/beam/bif.c:2830 (BUMP_ALL_REDS), OTP-29.1.1.
            bump_all_reds(p);
            bif_trap_export(p, crate::natives::bif::dsend_continue_export(), &[context])
        }
    })
}

/// `result >= 0`: `ERTS_VBUMP_REDS(p, 4)`, then the value, or `ERTS_BIF_PREP_YIELD_RETURN`
/// (`bif_return_trap/2`) when the send used up the slice (`ERTS_IS_PROC_OUT_OF_REDS`).
// Port of erts/emulator/beam/bif.c (erl_send, send_3: yield_return) and bif.h
// (ERTS_VBUMP_REDS, ERTS_IS_PROC_OUT_OF_REDS), OTP-29.1.1.
#[inline(always)]
fn send_return(p: &mut crate::CP<'_>, value: Term) -> Term {
    crate::native_helpers::vbump_reds(p, 4);
    if p.heap().abi.fcalls > 0 {
        return value;
    }
    erts_bif_prep_yield_return(p, value)
}

/// `ERTS_BIF_PREP_YIELD_RETURN(retval, p, value)`: `ERTS_VBUMP_ALL_REDS`, then the value
/// through `bif_return_trap/2`.
// Port of erts/emulator/beam/bif.h (ERTS_BIF_PREP_YIELD_RETURN_X), OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn erts_bif_prep_yield_return(p: &mut crate::CP<'_>, value: Term) -> Term {
    crate::bif_traps::vbump_all_reds(p);
    let reg = crate::beam_common::erts_proc_sched_x_reg_array(p.process());
    erts_bif_prep_trap(
        p,
        reg,
        crate::natives::bif::bif_return_trap_export(),
        &[value, Term::atom(atoms::UNDEFINED)],
    );
    Term::NON_VALUE
}

/// Trap to the preloaded `erts_internal:await_port_send_result/3` export with the reference
/// and the BIF-specific busy and success values.
// Port of erts/emulator/beam/bif.c (`erl_send`, `send_3`: SEND_AWAIT_RESULT) and
// erts/preloaded/src/erts_internal.erl (`await_port_send_result/3`), OTP-29.1.1.
#[cold]
#[inline(never)]
fn send_await_result(p: &mut crate::CP<'_>, reference: Term, busy: Term, ok: Term) -> Term {
    erts_bif_prep_trap_ret(
        p,
        trap::await_port_send_result_trap(),
        &[reference, busy, ok],
    )
}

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
    header: *mut ProcessHeader,
    to: Term,
    msg: Term,
    return_term: Term,
    opts: SendOptions,
    refp: &mut Term,
    ctxp: &mut Term,
) -> isize {
    use crate::{node_tables, register::RegId, trace};

    let p = &mut crate::CP::bif_p(header);
    let sender = p.process().pid();
    if let Some(pid) = Pid::from_term(to) {
        if trace::is_c_p_traced_fl(p.process(), trace::SEND) {
            trace::trace_send(p.as_ptr(), to, msg);
        }
        if trace::saves_calls(p.process().psd()) {
            trace::save_call(p, trace::SavedCall::Send);
        }
        if opts.priority {
            p.erts_proc_sig_send_altact_msg(to, msg, true);
        } else {
            crate::erts_proc_sched_data(p, |p, esdp| {
                crate::erts_proc_lookup_raw(esdp, pid, |receiver| {
                    let receiver_locks = if std::ptr::eq(p.process(), &**receiver.proc_ref()) {
                        ERTS_PROC_LOCK_MAIN
                    } else {
                        0
                    };
                    p.erts_send_message(esdp, receiver, receiver_locks, msg);
                });
            });
        }
        return 0;
    }

    let kind = to.classify();
    if kind == TermKind::Ref && (to.local_ref_numbers().is_some() || to.is_magic_ref()) {
        if trace::is_c_p_traced_fl(p.process(), trace::SEND) {
            trace::trace_send(p.as_ptr(), to, msg);
        }
        if trace::saves_calls(p.process().psd()) {
            trace::save_call(p, trace::SavedCall::Send);
        }
        p.erts_proc_sig_send_altact_msg(to, msg, opts.priority);
        return 0;
    }
    if matches!(kind, TermKind::Pid | TermKind::Ref) {
        let dep = node_tables::external_dist_entry(to).expect("external pid or ref has a node");
        if dep.is_this() {
            discard_old_incarnation(p.process(), sender, to, msg);
            return 0;
        }
        return remote_send(p, &dep, to, to, msg, return_term, opts, ctxp);
    }

    // Both registered-name forms use erts_whereis_name_to_id. A local tuple records its
    // send before whereis and succeeds when the name is absent.
    let (port_id, registered) = 'port_common: {
        let (name, local_tuple) = if let Some(name) = to.as_atom() {
            (name, false)
        } else if kind == TermKind::Port {
            if to.is_port() {
                break 'port_common (to, None);
            }
            if node_tables::external_dist_entry(to).is_some_and(|dep| dep.is_this()) {
                discard_old_incarnation(p.process(), sender, to, msg);
                return 0;
            }
            if trace::is_c_p_traced_fl(p.process(), trace::SEND) {
                trace::trace_send(p.as_ptr(), to, msg);
            }
            if trace::saves_calls(p.process().psd()) {
                trace::save_call(p, trace::SavedCall::Send);
            }
            return SEND_BADARG;
        } else if kind == TermKind::Tuple {
            let Some((name, node)) = crate::dist::name_node_tuple(to) else {
                return SEND_BADARG;
            };
            let dep = node_tables::find_dist_entry(node);
            if !dep.as_ref().is_some_and(node_tables::DistEntryRef::is_this) {
                let dep = dep.unwrap_or_else(|| node_tables::find_or_insert_dist_entry(node));
                return remote_send(p, &dep, Term::atom(name), to, msg, return_term, opts, ctxp);
            }
            if trace::is_c_p_traced_fl(p.process(), trace::SEND) {
                trace::trace_send(p.as_ptr(), to, msg);
            }
            if trace::saves_calls(p.process().psd()) {
                trace::save_call(p, trace::SavedCall::Send);
            }
            (name, true)
        } else {
            if trace::is_c_p_traced_fl(p.process(), trace::SEND) {
                trace::trace_send(p.as_ptr(), to, msg);
            }
            if trace::saves_calls(p.process().psd()) {
                trace::save_call(p, trace::SavedCall::Send);
            }
            return SEND_BADARG;
        };

        match crate::register::erts_whereis_name_to_id(Some(p.process()), name) {
            Some(RegId::Proc(pid)) => {
                let found = crate::erts_proc_sched_data(p, |p, esdp| {
                    crate::erts_proc_lookup_raw(esdp, pid, |receiver| {
                        if !local_tuple {
                            if trace::is_c_p_traced_fl(p.process(), trace::SEND) {
                                trace::trace_send(p.as_ptr(), to, msg);
                            }
                            if trace::saves_calls(p.process().psd()) {
                                trace::save_call(p, trace::SavedCall::Send);
                            }
                        }
                        if opts.priority {
                            p.erts_proc_sig_send_altact_msg(
                                pid.to_term().expect("registered internal pid"),
                                msg,
                                true,
                            );
                        } else {
                            let receiver_locks =
                                if std::ptr::eq(p.process(), &**receiver.proc_ref()) {
                                    ERTS_PROC_LOCK_MAIN
                                } else {
                                    0
                                };
                            p.erts_send_message(esdp, receiver, receiver_locks, msg);
                        }
                    })
                })
                .flatten();
                if found.is_some() {
                    return 0;
                }
            }
            Some(RegId::Port(id)) => {
                break 'port_common (id, Some(local_tuple));
            }
            None => {}
        }
        if local_tuple {
            return 0;
        }
        if trace::is_c_p_traced_fl(p.process(), trace::SEND) {
            trace::trace_send(p.as_ptr(), to, msg);
        }
        if trace::saves_calls(p.process().psd()) {
            trace::save_call(p, trace::SavedCall::Send);
        }
        return SEND_BADARG;
    };

    let _delay = crate::erts_thr_progress_unmanaged_delay();
    let sent = crate::port::erts_port()
        .erts_port_lookup(port_id, crate::port::send_invalid_state())
        .map(|port| {
            let mut result = 0;
            // bif.c (do_send, port_common) initializes the reply reference only for a port.
            let mut reply_ref = Term::NIL;
            if trace::is_c_p_traced_fl(p.process(), trace::SEND) {
                trace::trace_send(p.as_ptr(), port_id, msg);
            }
            if crate::seq_trace::has_token(p.process()) {
                crate::seq_trace::on_send(p.as_ptr(), port_id, msg);
            }
            use crate::port::PortOp;
            let command = crate::port::erts_port_command(p, port, msg, opts.nosuspend);
            match command {
                PortOp::Busy => {
                    if !opts.nosuspend {
                        crate::port::erts_suspend_on_port(p, port);
                    }
                    return Err(SEND_YIELD);
                }
                PortOp::BusyScheduled(_) if !opts.nosuspend => {
                    crate::port::erts_suspend_on_port(p, port);
                    result = SEND_YIELD_RETURN;
                }
                PortOp::BusyScheduled(reference) | PortOp::Scheduled(reference) => {
                    if let Some(reference) = reference {
                        reply_ref = Term::local_ref(
                            &mut arinsal_term::ProcessHeapHandle(p.heap_mut()),
                            reference,
                        );
                        result = SEND_AWAIT_RESULT;
                    }
                }
                PortOp::Done | PortOp::Dropped | PortOp::Badarg => {}
            }
            Ok((result, reply_ref))
        });
    let result = match (sent, registered) {
        (Some(Ok((result, reply_ref))), _) => {
            *refp = reply_ref;
            result
        }
        (Some(Err(result)), _) => return result,
        (None, Some(true)) => return 0,
        (None, Some(false)) => {
            if trace::is_c_p_traced_fl(p.process(), trace::SEND) {
                trace::trace_send(p.as_ptr(), to, msg);
            }
            if trace::saves_calls(p.process().psd()) {
                trace::save_call(p, trace::SavedCall::Send);
            }
            return SEND_BADARG;
        }
        (None, None) => 0,
    };
    if trace::saves_calls(p.process().psd()) {
        trace::save_call(p, trace::SavedCall::Send);
    }
    if p.process()
        .proc_state()
        .load(std::sync::atomic::Ordering::Relaxed)
        & crate::psflg::EXITING
        != 0
    {
        p.heap_mut().abi.catches = 0;
        return SEND_USER_ERROR;
    }
    result
}

/// `remote_send`: the distribution entry is the scheduler's (`erts_dsig_prepare` with
/// `esdp`). `SEND_NOCONNECT` and a `nosuspend` busy entry come back as errors `send_3` maps.
// Port of erts/emulator/beam/bif.c (remote_send), OTP-29.1.1.
#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn remote_send(
    p: &mut crate::CP<'_>,
    dep: &crate::node_tables::DistEntryRef,
    remote: Term,
    full_to: Term,
    msg: Term,
    return_term: Term,
    opts: SendOptions,
    ctxp: &mut Term,
) -> isize {
    use crate::dist::{DsigPrep, DsigSendRes, DspLock, ErtsDSigSendContext};
    let mut ctx = ErtsDSigSendContext::default();
    let (code, _) = crate::dist::erts_dsig_prepare(
        &mut ctx,
        dep,
        Some(&mut *p),
        DspLock::NoLock,
        opts.nosuspend,
        false,
        !opts.noconnect,
    );
    ctx.return_term = return_term;
    let res = match code {
        DsigPrep::NotAlive | DsigPrep::NotConnected => SEND_NOCONNECT,
        DsigPrep::WouldSuspend => SEND_YIELD,
        // The receiver does not support alias, so the alias is obviously not present at the
        // receiver: drop it.
        DsigPrep::Connected
            if ctx.dflags & crate::node_tables::DFLAG_ALIAS == 0
                && remote.classify() == TermKind::Ref =>
        {
            0
        }
        DsigPrep::Connected | DsigPrep::Pending => {
            // The reductions have been bumped on the process by erts_dsig_send_msg.
            match crate::dist::erts_dsig_send_msg(&mut ctx, p, remote, full_to, msg, opts.priority)
            {
                DsigSendRes::Yield => SEND_YIELD_RETURN,
                DsigSendRes::Continue => {
                    p.set_gc_enabled(false);
                    *ctxp = crate::dist::erts_dsend_export_trap_context(p, &mut ctx);
                    SEND_YIELD_CONTINUE
                }
                DsigSendRes::TooLarge => SEND_SYSTEM_LIMIT,
                DsigSendRes::Ok => 0,
            }
        }
    };
    if res >= 0 {
        if crate::trace::is_c_p_traced_fl(p.process(), crate::trace::SEND) {
            crate::trace::trace_send(p.as_ptr(), full_to, msg);
        }
        if crate::trace::saves_calls(p.process().psd()) {
            crate::trace::save_call(p, crate::trace::SavedCall::Send);
        }
    }
    res
}

// Port of erts/emulator/beam/bif.c (do_send, old-incarnation logging), OTP-29.1.1.
#[cold]
fn discard_old_incarnation(process: &Process, sender: Pid, to: Term, msg: Term) {
    let creation = match to.identity().expect("external term has a node") {
        arinsal_term::Identity::Pid { creation, .. }
        | arinsal_term::Identity::Ref { creation, .. }
        | arinsal_term::Identity::Port { creation, .. } => creation,
    };
    let mut text = b"Discarding message ".to_vec();
    arinsal_arith::printf_term::erts_printf_t(&mut text, msg, i32::MAX);
    text.extend_from_slice(b" from ");
    arinsal_arith::printf_term::erts_printf_t(&mut text, sender.to_term().unwrap(), i32::MAX);
    text.extend_from_slice(b" to ");
    arinsal_arith::printf_term::erts_printf_t(&mut text, to, i32::MAX);
    text.extend_from_slice(
        format!(
            " in an old incarnation ({creation}) of this node ({})\n",
            arinsal_term::this_node().1
        )
        .as_bytes(),
    );
    crate::utils::send_error_to_logger_str(
        process.heap.abi.group_leader,
        &String::from_utf8_lossy(&text),
    );
}

/// `send/3`: the option list, then `do_send` with its `connect`/`suspend`/`prio` flags.
// Port of erts/emulator/beam/bif.c (send_3), OTP-29.1.1.
pub(crate) extern "C" fn send_3(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let [to, msg, list] = crate::bif_table::bif_args::<3>(reg);
    let Some(opts) = send_options(list) else {
        // `BIF_P->fvalue = am_badopt; BADARG | EXF_HAS_EXT_INFO`.
        return crate::native_hooks::from_raw(bif_badarg_with_cause(
            c_p,
            Term::atom(atoms::BADOPT),
        ));
    };
    let ok = Term::atom(atoms::OK);
    let mut refp = Term::NIL;
    let mut ctxp = Term::NIL;
    let code = do_send(c_p, to, msg, ok, opts, &mut refp, &mut ctxp);
    let p = &mut crate::CP::bif_p(c_p);
    if code >= 0 {
        return crate::native_hooks::from_raw(send_return(p, ok).word());
    }
    crate::native_hooks::from_raw(match code {
        SEND_NOCONNECT => Term::atom(if opts.noconnect {
            atoms::NOCONNECT
        } else {
            atoms::OK
        })
        .word(),
        SEND_YIELD if opts.nosuspend => Term::atom(atoms::NOSUSPEND).word(),
        SEND_YIELD => bif_yield(p, crate::bif_table::BIF_ERLANG_SEND_3, &[to, msg, list]),
        SEND_YIELD_RETURN if opts.nosuspend => Term::atom(atoms::NOSUSPEND).word(),
        SEND_YIELD_RETURN => erts_bif_prep_yield_return(p, ok).word(),
        SEND_AWAIT_RESULT => send_await_result(p, refp, Term::atom(atoms::NOSUSPEND), ok).word(),
        SEND_BADARG => bif_badarg(c_p),
        SEND_SYSTEM_LIMIT => bif_system_limit(c_p),
        SEND_USER_ERROR => bif_error(c_p, arinsal_term::exc::EXC_ERROR),
        SEND_INTERNAL_ERROR => bif_error(c_p, arinsal_term::exc::EXC_INTERNAL_ERROR),
        SEND_YIELD_CONTINUE => send_yield_continue(p, ctxp).word(),
        _ => unreachable!("invalid send result code {code}"),
    })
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

/// `link/1`.
// Port of erts/emulator/beam/bif.c (link_1), OTP-29.1.1.
pub(crate) extern "C" fn link_1(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [other] = crate::bif_table::bif_args::<1>(reg);
    crate::native_hooks::from_raw(link_opt(p, other, Term::NIL).word())
}

/// `link/2`.
// Port of erts/emulator/beam/bif.c (link_2), OTP-29.1.1.
pub(crate) extern "C" fn link_2(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [other, opts] = crate::bif_table::bif_args::<2>(reg);
    crate::native_hooks::from_raw(link_opt(p, other, opts).word())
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
    Remote(crate::node_tables::DistEntryRef),
    /// An id of an old incarnation of this node (`dep == erts_this_dist_entry`).
    ThisNode,
    /// Not an id of this kind.
    No,
}

/// `is_external_pid(id)` (`ref` too when `refs`), or `is_external_port(id)` when `port`, with
/// its dist entry.
fn external(id: Term, refs: bool, port: bool) -> External {
    use arinsal_term::TermKind;
    match id.classify() {
        TermKind::Pid => {}
        TermKind::Ref if refs => {}
        TermKind::Port if port => {}
        _ => return External::No,
    }
    let Some(dep) = crate::node_tables::external_dist_entry(id) else {
        return External::No;
    };
    if dep.is_this() {
        External::ThisNode
    } else {
        External::Remote(dep)
    }
}

/// `link_opt(c_p, other, opts)`.
// Port of erts/emulator/beam/bif.c (link_opt), OTP-29.1.1.
fn link_opt(p: &mut crate::CP<'_>, other: Term, opts: Term) -> Term {
    let Some(me) = p.process().self_pid() else {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    };
    if crate::trace::is_c_p_traced_fl(p.process(), crate::trace::PROCS) {
        trace_procs(p.process(), arinsal_term::atoms::LINK, other);
    }
    let Some(priority) = erts_link_opts(opts) else {
        return badarg_ext(p, Term::atom(atoms::BADOPT));
    };
    let ok = Term::atom(atoms::TRUE);
    if let Some(pid) = Pid::from_term(other) {
        if pid == me {
            return ok;
        }
        return crate::erts_proc_sched_data(p, |p, esdp| {
            if crate::erts_proc_lookup(esdp, pid, |_| ()).is_none() && !p.process().trap_exit() {
                return link_no_proc(p);
            }
            let (send, before) = link_node_create(
                p.links_mut(),
                pid.into(),
                || crate::proc_create::process_link(pid, priority),
                priority,
            );
            if send {
                let c_p = p.proc_ptr();
                let rlnk = crate::proc_create::process_link(me, false);
                let node = crate::proc_create::ProcessMonitorData::link_signal(rlnk);
                if let Err(node) =
                    crate::erts_proc_sig_send_link(Some(c_p.process()), me.into(), pid, node)
                {
                    // erts_proc_sig_send_link_exit(NULL, other, rlnk, am_noproc, NIL).
                    let link =
                        crate::monitor_link::Link::from_signal_header(node.into_raw().cast());
                    crate::process::erts_proc_sig_send_link_exit(
                        None,
                        pid.into(),
                        link,
                        Term::atom(atoms::NOPROC),
                        Term::NIL,
                    );
                }
            }
            link_prio_item_change(p, before, priority);
            ok
        })
        .expect("link runs on a scheduler");
    }
    if other.is_port() {
        // `!prt && !(c_p->flags & F_TRAP_EXIT)`: res_no_proc.
        let live = crate::port::is_live(other);
        if !live && !p.process().trap_exit() {
            return link_no_proc(p);
        }
        // erts_link_internal_tree_lookup_create + link_modify_flags: the link (with its
        // priority flag) is in the caller's tree whatever the port answers. A link that exists
        // and is not unlinking sends nothing; an unlink in progress is cancelled
        // (`ilnk->unlinking = 0`), so its late acknowledgement leaves the link.
        let (send, before) = link_node_create(
            p.links_mut(),
            other,
            || crate::proc_create::port_link(other),
            priority,
        );
        link_prio_item_change(p, before, priority);
        if !send {
            return ok;
        }
        let linked = live && crate::port::link(p, other, me);
        if !linked {
            // ERTS_PORT_OP_BADARG: erts_proc_sig_send_link_exit(NULL, other, rlnk, am_noproc,
            // NIL). `sender` is NULL (no MAYBE_SELF_SIGS); `from` is the port, which hashes
            // the outer-queue buffer slot. Handling the GEN_EXIT removes the link and, when
            // trapping exits, converts it with insert_prepared_prio_msg if the link is
            // ERTS_ML_FLG_PRIO_ML.
            crate::process::erts_proc_sig_send_link_exit_to(
                None,
                other,
                me.into(),
                Term::atom(atoms::NOPROC),
                Term::NIL,
            );
        }
        return ok;
    }
    let Some(dep) = (other.classify() == arinsal_term::TermKind::Pid)
        .then(|| crate::node_tables::external_dist_entry(other))
        .flatten()
    else {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    };
    if dep.is_this() {
        return link_old_local_pid(p, dep.sysname, me, other, priority);
    }
    crate::dist::link_remote(p, &dep, other, priority)
}

// Port of erts/emulator/beam/bif.c (link_opt: dep == erts_this_dist_entry), OTP-29.1.1.
#[cold]
#[inline(never)]
fn link_old_local_pid(
    p: &mut crate::CP<'_>,
    nodename: arinsal_term::Atom,
    me: Pid,
    other: Term,
    priority: bool,
) -> Term {
    if !p.process().trap_exit() {
        return link_no_proc(p);
    }
    let (mut link, dist_half) = p.links_mut().lookup_create_external(
        crate::monitor_link::node_type::LINK_DIST_PROC,
        me.into(),
        other,
    );
    let before = link.view().is_priority();
    link.set_priority(priority);
    link.set_unlinking(0);
    if let Some(dist_half) = dist_half {
        // `elnk->dist` stays NULL. `handle_exit_signal` (or process exit) releases both
        // halves when `erts_link_dist_delete` finds no distribution connection.
        std::mem::forget(dist_half);
    }
    // erts_proc_sig_send_dist_link_exit(erts_this_dist_entry, other, me, ..., am_noproc).
    crate::process::erts_proc_sig_send_dist_link_exit(
        nodename,
        other,
        me.into(),
        None,
        Term::atom(atoms::NOPROC),
        Term::NIL,
    );
    link_prio_item_change(p, before, priority);
    Term::atom(atoms::TRUE)
}

/// `res_no_proc`: `ERTS_BIF_PREP_ERROR(ret_val, c_p, EXC_NOPROC)`.
// Port of erts/emulator/beam/bif.c (link_opt: res_no_proc), OTP-29.1.1.
fn link_no_proc(p: &mut crate::CP<'_>) -> Term {
    erts_bif_prep_error(p, arinsal_term::exc::EXC_NOPROC)
}

/// `erts_link_internal_tree_lookup_create` with `link_modify_flags` and the `unlinking` reset
/// of `link_opt`: whether to send the link and whether it already had priority.
// Port of erts/emulator/beam/bif.c (link_opt: is_internal_pid, is_internal_port, done;
// link_modify_flags), OTP-29.1.1.
fn link_node_create(
    links: &mut crate::proc_create::LinkTree,
    key: Term,
    create: impl FnOnce() -> crate::monitor_link::Link,
    priority: bool,
) -> (bool, bool) {
    let (mut node, created) = links.lookup_create(key, create);
    let before = !created && node.view().is_priority();
    let send = created || node.view().unlinking() != 0;
    if !created && send {
        node.set_unlinking(0);
    }
    node.set_priority(priority);
    (send, before)
}

// Port of erts/emulator/beam/bif.c (link_opt: done), OTP-29.1.1.
#[inline]
fn link_prio_item_change(p: &mut crate::CP<'_>, before: bool, priority: bool) {
    match (before, priority) {
        (false, true) => p.prio_item_added(crate::receive::PrioItemType::Link),
        (true, false) => {
            let (heap, _, psd) = p.rootset_mut();
            Process::prio_item_deleted(
                &mut heap.abi.sig_qs,
                psd,
                crate::receive::PrioItemType::Link,
            );
        }
        _ => {}
    }
}

/// `trace_proc(c_p, ..., am_link | am_unlink, other)` when the caller traces `procs`.
// Port of erts/emulator/beam/bif.c (link_opt, unlink_1: ERTS_IS_P_TRACED_FL(F_TRACE_PROCS)),
// OTP-29.1.1.
#[cold]
#[inline(never)]
fn trace_procs(process: &Process, event: arinsal_term::Atom, other: Term) {
    crate::trace::trace_proc(process, event, &[other]);
}

/// `unlink/1`.
// Port of erts/emulator/beam/bif.c (unlink_1), OTP-29.1.1.
pub(crate) extern "C" fn unlink_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [other] = crate::bif_table::bif_args::<1>(reg);
    let Some(me) = p.process().self_pid() else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    // `unlink_1` traces before testing the identifier type.
    if crate::trace::is_c_p_traced_fl(p.process(), crate::trace::PROCS) {
        trace_procs(p.process(), arinsal_term::atoms::UNLINK, other);
    }
    if let Some(pid) = Pid::from_term(other) {
        return crate::native_hooks::from_raw(unlink_local_pid(p, pid));
    }
    crate::native_hooks::from_raw(unlink(p, other, me).word())
}

/// The arms of `unlink_1`.
// Port of erts/emulator/beam/bif.c (unlink_1), OTP-29.1.1.
fn unlink_local_pid(p: &mut crate::CP<'_>, pid: Pid) -> u64 {
    let probe = p.proc_ptr();
    let sender = probe.process();
    // `erts_link_tree_lookup`; keep its node until the send determines whether to
    // mark it unlinking or pass it to `erts_link_tree_delete`.
    let (links, heap, psd) = p.links_rootset_mut();
    links.delete_if(pid.into(), |mut node| {
        if node.view().unlinking() != 0 {
            return false;
        }
        let id = crate::process::erts_proc_sig_send_unlink(
            Some((sender, &mut heap.abi.uniq)),
            sender.pid().into(),
            pid,
        );
        // `unlink_clear_prio` precedes either update to the link tree.
        if node.view().is_priority() {
            node.set_priority(false);
            Process::prio_item_deleted(
                &mut heap.abi.sig_qs,
                psd,
                crate::receive::PrioItemType::Link,
            );
        }
        if id != 0 {
            node.set_unlinking(id);
        }
        id == 0
    });
    crate::native_hooks::raw(Term::atom(atoms::TRUE))
}

fn unlink(p: &mut crate::CP<'_>, other: Term, me: Pid) -> Term {
    let true_term = Term::atom(atoms::TRUE);
    if other.is_port() {
        if let Some(reference) = crate::port::unlink(p, other, me) {
            return send_await_result(p, reference, true_term, true_term);
        }
        return true_term;
    }
    match external(other, false, false) {
        External::Remote(node) => crate::dist::unlink_remote(p, &node, other),
        External::ThisNode => true_term,
        // is_external_port of this node: the link is released; links to remote ports are not
        // supported.
        External::No => match external(other, false, true) {
            External::ThisNode => true_term,
            _ => erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG),
        },
    }
}

/// `exit/2`.
// Port of erts/emulator/beam/bif.c (exit_2), OTP-29.1.1.
pub(crate) extern "C" fn exit_2(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    crate::native_hooks::from_raw(exit_signal_bif(c_p, reg, 2, true))
}

/// `exit/3`.
// Port of erts/emulator/beam/bif.c (exit_3), OTP-29.1.1.
pub(crate) extern "C" fn exit_3(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    crate::native_hooks::from_raw(exit_signal_bif(c_p, reg, 3, true))
}

/// `exit_signal/2`.
// Port of erts/emulator/beam/bif.c (exit_signal_2), OTP-29.1.1.
pub(crate) extern "C" fn exit_signal_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(exit_signal_bif(c_p, reg, 2, false))
}

/// `exit_signal/3`.
// Port of erts/emulator/beam/bif.c (exit_signal_3), OTP-29.1.1.
pub(crate) extern "C" fn exit_signal_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(exit_signal_bif(c_p, reg, 3, false))
}

#[inline(always)]
fn exit_signal_bif(c_p: *mut ProcessHeader, reg: *mut Term, arity: usize, exit2: bool) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let [id, reason] = crate::bif_table::bif_args::<2>(reg);
    let opts = if arity == 3 {
        crate::bif_table::bif_args::<3>(reg)[2]
    } else {
        Term::NIL
    };
    send_exit_signal_bif(p, id, reason, opts, exit2).word()
}

/// `send_exit_signal_bif(c_p, id, reason, opts, exit2)`.
// Port of erts/emulator/beam/bif.c (send_exit_signal_bif), OTP-29.1.1.
fn send_exit_signal_bif(
    p: &mut crate::CP<'_>,
    id: Term,
    reason: Term,
    opts: Term,
    exit2: bool,
) -> Term {
    let Some(prio) = erts_link_opts(opts) else {
        return badarg_ext(p, Term::atom(atoms::BADOPT));
    };
    let ok = Term::atom(atoms::TRUE);
    let Some(me) = p.process().self_pid() else {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    };
    // is_internal_pid(id) || is_internal_ref(id): an alias names its creator; a non-alias
    // internal ref (ordinary or magic) has no receiver and send_gen_exit_signal drops it.
    if id.is_pid() || id.is_internal_ref() {
        // "Preserve the very old and *very strange* behaviour of erlang:exit/2": the caller
        // terminates itself before exit/2 returns, even for `normal`, unless it traps exits.
        let exit2_suicide = exit2
            && id == Term::from(me)
            && (reason == Term::atom(atoms::KILL) || !p.process().trap_exit());
        crate::process::erts_proc_sig_send_exit(
            Some(p),
            me.into(),
            id,
            reason,
            Term::NIL,
            exit2_suicide,
            prio,
        );
        if exit2_suicide {
            // Port of erts/emulator/beam/bif.c:1763-1771: fetch the self-signal before trapping
            // to the hidden erts_internal:await_exit/0 export.
            crate::proc_create::raw::fetch_signals(p);
            return erts_bif_prep_trap_ret(p, crate::natives::bif::await_exit_trap_export(), &[]);
        }
        return ok;
    }
    if id.is_port() {
        // An exit signal to a port that is gone is dropped.
        if crate::port::is_live(id) && !crate::port::exit_port(p, id, reason) {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        }
        return ok;
    }
    match external(id, true, false) {
        External::Remote(node) => crate::dist::exit2_remote(p, &node, id, reason, prio),
        External::ThisNode => ok,
        // is_external_port: an old incarnation of this node is `true`, another node `badarg`.
        External::No => match external(id, false, true) {
            External::ThisNode => ok,
            _ => erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG),
        },
    }
}

/// `spawn/3`.
// Port of erts/emulator/beam/bif.c (spawn_3), OTP-29.1.1.
pub(crate) extern "C" fn spawn_3(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [module, function, args] = crate::bif_table::bif_args::<3>(reg);
    let mut so = ErlSpawnOpts::new();
    crate::native_hooks::from_raw(
        match erl_create_process(p, module, function, args, &mut so) {
            Ok(pid) => modified_timing_result(p, pid).word(),
            Err(error) => bif_error(c_p, error.into_freason()),
        },
    )
}

/// `spawn_link/3`: `spawn/3` with `SPO_LINK` and `link` in `so.opts`.
// Port of erts/emulator/beam/bif.c (spawn_link_3), OTP-29.1.1.
pub(crate) extern "C" fn spawn_link_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [module, function, args] = crate::bif_table::bif_args::<3>(reg);
    let mut so = ErlSpawnOpts::new();
    so.link = true;
    // `so.opts = CONS(&tmp_heap[0], am_link, so.opts)`: only seq_trace reads it.
    if crate::seq_trace::has_token(p.process()) {
        let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
        so.opts = arinsal_term::TermBuilder::new(&mut heap).cons(Term::atom(atoms::LINK), so.opts);
    }
    crate::native_hooks::from_raw(
        match erl_create_process(p, module, function, args, &mut so) {
            Ok(pid) => modified_timing_result(p, pid).word(),
            Err(error) => bif_error(c_p, error.into_freason()),
        },
    )
}

/// `spawn_opt/4`. Fail order: bad types, then bad options; a bad option list is
/// `badarg` with `cause => badopt` whatever the MFA.
// Port of erts/emulator/beam/bif.c (spawn_opt_4), OTP-29.1.1.
pub(crate) extern "C" fn spawn_opt_4(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [module, function, args, opts] = crate::bif_table::bif_args::<4>(reg);
    crate::native_hooks::from_raw(spawn_opt(p, module, function, args, opts).word())
}

fn spawn_opt(p: &mut crate::CP<'_>, module: Term, function: Term, args: Term, opts: Term) -> Term {
    let mut so = ErlSpawnOpts::new();
    if erts_parse_spawn_opts(&mut so, opts, None, false) != ParseResult::Ok {
        // The arity cannot exceed MAX_SMALL here, so every failure is BADARG with badopt.
        return badarg_ext(p, Term::atom(atoms::BADOPT));
    }
    so.opts = opts;
    so.tag = Term::atom(atoms::SPAWN_REPLY);
    let pid = match erl_create_process(p, module, function, args, &mut so) {
        Ok(pid) => pid,
        Err(error) => {
            return erts_bif_prep_error(p, error.into_freason());
        }
    };
    if so.monitor.is_none() {
        return modified_timing_result(p, pid);
    }
    let result = TermBuilder::new(p.heap_mut()).tuple2(pid, so.mref);
    modified_timing_result(p, result)
}

/// `erts_internal:spawn_request/4`: the reference, or `badarg`/`badopt` as a value. The child
/// runs `erts_internal:spawn_init({M, F, A})` with `{M, F, length(A)}` as its initial call.
// Port of erts/emulator/beam/bif.c (erts_internal_spawn_request_4), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_spawn_request_4(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [module, function, args, opts] = crate::bif_table::bif_args::<4>(reg);
    crate::native_hooks::from_raw(spawn_request(p, module, function, args, opts).word())
}

fn spawn_request(
    p: &mut crate::CP<'_>,
    module: Term,
    function: Term,
    args: Term,
    opts: Term,
) -> Term {
    let badarg_atom = Term::atom(atoms::BADARG);
    let (Some(m), Some(f)) = (module.as_atom(), function.as_atom()) else {
        return badarg_atom;
    };
    let Some(arity) = crate::signals::list_length(args) else {
        return badarg_atom;
    };
    let mut so = ErlSpawnOpts::new();
    let mut tag = Term::NIL;
    let error = match erts_parse_spawn_opts(&mut so, opts, Some(&mut tag), true) {
        ParseResult::NotList => return Term::atom(atoms::BADOPT),
        ParseResult::BadOpt => atoms::BADOPT,
        ParseResult::Ok => {
            // Argument list for erts_internal:spawn_init/1: [{M, F, A}].
            let init_args = {
                let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
                let mut builder = arinsal_term::TermBuilder::new(&mut heap);
                let mfa = builder.tuple3(module, function, args);
                builder.cons(mfa, Term::NIL)
            };
            so.mfa = Some((m, f, arity));
            so.r#async = true;
            so.tag = tag;
            so.opts = opts;
            match erl_create_process(
                p,
                Term::atom(atoms::ERTS_INTERNAL),
                Term::atom(atoms::SPAWN_INIT),
                init_args,
                &mut so,
            ) {
                Ok(_) => return modified_timing_result(p, so.mref),
                Err(CreateError::SystemLimit) => atoms::SYSTEM_LIMIT,
                Err(CreateError::Badarg) => {
                    // bif.c (erts_internal_spawn_request_4): ERTS_INTERNAL_ERROR.
                    arinsal_term::erts_exit(
                        arinsal_term::ExitMode::Abort,
                        "bif.c:erts_internal_spawn_request_4(): Internal error: Unexpected error from erl_create_process()",
                    );
                }
            }
        }
    };
    // send_error: `{Tag, Ref, error, Error}` to the caller unless SPO_NO_EMSG.
    let reference = crate::natives::erl_bif_unique::erts_make_ref(p);
    if !so.no_emsg {
        crate::natives::erl_process::erts_send_local_spawn_reply(
            p,
            None,
            tag,
            reference,
            Term::atom(error),
            Term::NIL,
        );
    }
    reference
}

/// `spawn_request_abandon/1`.
// Port of erts/emulator/beam/bif.c (spawn_request_abandon_1), OTP-29.1.1.
pub(crate) extern "C" fn spawn_request_abandon_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [id] = crate::bif_table::bif_args::<1>(reg);
    if id.local_ref_numbers().is_none() {
        // is_not_internal_ref: `badarg` for a non-reference, otherwise not an outstanding
        // spawn_request of this process.
        if id.classify() != arinsal_term::TermKind::Ref {
            return crate::native_hooks::from_raw(bif_badarg(c_p));
        }
        return crate::native_hooks::from_raw(Term::atom(atoms::FALSE).word());
    }
    // A local request has completed when spawn_request returned; only a distributed one
    // has a spawn-pending monitor in the process monitor tree.
    crate::native_hooks::from_raw(
        Term::atom(if crate::dist::spawn_request_abandon(p, id) {
            atoms::TRUE
        } else {
            atoms::FALSE
        })
        .word(),
    )
}

/// `alias/1`.
// Port of erts/emulator/beam/bif.c (alias_1), OTP-29.1.1.
pub(crate) extern "C" fn alias_1(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [opts] = crate::bif_table::bif_args::<1>(reg);
    crate::native_hooks::from_raw(alias(p, opts).word())
}

fn alias(p: &mut crate::CP<'_>, opts: Term) -> Term {
    use crate::monitor_link::node_flag;
    let mut flags = node_flag::STATE_ALIAS_UNALIAS;
    let mut bad = false;
    let proper = crate::signals::each_list_item(opts, |option| match option.as_atom() {
        Some(atom) if atom == atoms::EXPLICIT_UNALIAS => {
            flags = (flags & !node_flag::STATE_ALIAS_MASK) | node_flag::STATE_ALIAS_UNALIAS;
        }
        Some(atom) if atom == atoms::REPLY => {
            flags = (flags & !node_flag::STATE_ALIAS_MASK) | node_flag::STATE_ALIAS_ONCE;
        }
        Some(atom) if atom == atoms::PRIORITY => flags |= node_flag::PRIO_ALIAS,
        _ => bad = true,
    });
    if proper.is_none() || bad {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    }
    let Some(me) = p.process().self_pid() else {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    };
    let reference = crate::natives::erl_bif_unique::erts_make_pid_ref(p);
    p.monitors_mut()
        .insert(crate::proc_create::ProcessMonitor::create_alias(
            reference,
            flags,
            me.into(),
        ));
    if flags & node_flag::PRIO_ALIAS != 0 {
        p.prio_item_added(crate::receive::PrioItemType::Alias);
    }
    reference
}

/// `unalias/1`.
// Port of erts/emulator/beam/bif.c (unalias_1), OTP-29.1.1.
pub(crate) extern "C" fn unalias_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [reference] = crate::bif_table::bif_args::<1>(reg);
    // erts_get_pid_of_ref: the pid of a pid reference, `undefined` for another reference.
    if reference.classify() != arinsal_term::TermKind::Ref {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    let mine = reference
        .local_pid_ref_pid_data()
        .is_some_and(|pid| Some(pid) == p.process().self_pid().map(Pid::data));
    crate::native_hooks::from_raw(
        Term::atom(if mine && crate::signals::unalias_origin(p, reference) {
            atoms::TRUE
        } else {
            atoms::FALSE
        })
        .word(),
    )
}

/// `hd/1`. The JIT has its own implementation (`get_hd` and the guard BIF); this is the body
/// `apply` and the export entry reach.
// Port of erts/emulator/beam/bif.c (hd_1), OTP-29.1.1.
pub(crate) extern "C" fn hd_1(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let [list] = bif_args::<1>(reg);
    crate::native_hooks::from_raw(match arinsal_term::raw::Cons::try_from(list) {
        Ok(cons) => crate::native_hooks::raw(cons.head()),
        Err(_) => bif_badarg(c_p),
    })
}

/// `tl/1`.
// Port of erts/emulator/beam/bif.c (tl_1), OTP-29.1.1.
pub(crate) extern "C" fn tl_1(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let [list] = bif_args::<1>(reg);
    crate::native_hooks::from_raw(match arinsal_term::raw::Cons::try_from(list) {
        Ok(cons) => crate::native_hooks::raw(cons.tail()),
        Err(_) => bif_badarg(c_p),
    })
}

/// `element/2`.
// Port of erts/emulator/beam/bif.c (element_2), OTP-29.1.1.
pub(crate) extern "C" fn element_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [index, tuple] = bif_args::<2>(reg);
    let element = index
        .as_small()
        .filter(|ix| *ix >= 1)
        .zip(arinsal_term::raw::Tuple::try_from(tuple).ok())
        .and_then(|(ix, tuple)| tuple.get(ix as usize - 1));
    crate::native_hooks::from_raw(match element {
        Some(value) => crate::native_hooks::raw(value),
        None => bif_badarg(c_p),
    })
}

/// `tuple_size/1`.
// Port of erts/emulator/beam/bif.c (tuple_size_1), OTP-29.1.1.
pub(crate) extern "C" fn tuple_size_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [term] = bif_args::<1>(reg);
    crate::native_hooks::from_raw(match arinsal_term::raw::Tuple::try_from(term) {
        // A tuple's arity is below 2^24, a small integer.
        Ok(tuple) => Term::small(tuple.arity() as i64).map_or(0, crate::native_hooks::raw),
        Err(_) => bif_badarg(c_p),
    })
}

/// `setelement/3`: one `HAlloc` of `arity + 1` words, the copy of the tuple, then the replaced
/// element.
// Port of erts/emulator/beam/bif.c:2976-3002 (setelement_3), OTP-29.1.1.
pub(crate) extern "C" fn setelement_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    crate::native_hooks::from_raw(raw::setelement_body(p.heap_mut(), reg, || bif_badarg(c_p)))
}

/// `BIF_P->fvalue = BIF_ARG_1; BIF_ERROR(BIF_P, freason)`.
// Port of erts/emulator/beam/bif.c:1436-1440,1536-1541,4132-4136
// (error_1, exit_1, throw_1), OTP-29.1.1.
#[inline(always)]
fn primary_exception(c_p: *mut ProcessHeader, reg: *mut Term, freason: u64) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let [reason] = bif_args::<1>(reg);
    p.heap_mut().abi.exc.fvalue = reason.word();
    p.heap_mut().abi.exc.freason = freason;
    arinsal_term::THE_NON_VALUE
}

/// `error/1`.
// Port of erts/emulator/beam/bif.c (error_1), OTP-29.1.1.
pub(crate) extern "C" fn error_1(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    crate::native_hooks::from_raw(primary_exception(c_p, reg, arinsal_term::exc::EXC_ERROR))
}

/// `erlang:error/2`: retain the explicit arguments in the BIF error value.
// Port of erts/emulator/beam/bif.c (error_2), OTP-29.1.1.
pub(crate) extern "C" fn error_2(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [reason, arguments] = bif_args::<2>(reg);
    crate::native_hooks::from_raw(error_with_value(
        p,
        &[reason, arguments],
        arinsal_term::exc::EXC_ERROR | arinsal_term::exc::EXF_ARGLIST,
    ))
}

/// `erlang:nif_error/1`: `error/1` for NIF stubs.
// Port of erts/emulator/beam/bif.c:1512-1516 (nif_error_1), OTP-29.1.1.
pub(crate) extern "C" fn nif_error_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(primary_exception(c_p, reg, arinsal_term::exc::EXC_ERROR))
}

/// `erlang:nif_error/2`: `error/2` for NIF stubs.
// Port of erts/emulator/beam/bif.c:1525-1531 (nif_error_2: EXC_ERROR_2), OTP-29.1.1.
pub(crate) extern "C" fn nif_error_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [reason, arguments] = bif_args::<2>(reg);
    crate::native_hooks::from_raw(error_with_value(
        p,
        &[reason, arguments],
        arinsal_term::exc::EXC_ERROR | arinsal_term::exc::EXF_ARGLIST,
    ))
}

/// `erlang:error/3`: use the first valid error-info map, or the error/2 form.
// Port of erts/emulator/beam/bif.c (error_3), OTP-29.1.1.
pub(crate) extern "C" fn error_3(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [reason, arguments, options] = bif_args::<3>(reg);
    crate::native_hooks::from_raw(
        if let Some(info) = crate::exceptions::error_info_term(options) {
            error_with_value(
                p,
                &[reason, arguments, info],
                arinsal_term::exc::EXC_ERROR
                    | arinsal_term::exc::EXF_ARGLIST
                    | arinsal_term::exc::EXF_HAS_EXT_INFO,
            )
        } else {
            error_with_value(
                p,
                &[reason, arguments],
                arinsal_term::exc::EXC_ERROR | arinsal_term::exc::EXF_ARGLIST,
            )
        },
    )
}

fn error_with_value(p: &mut crate::CP<'_>, values: &[Term], freason: u64) -> u64 {
    let value = TermBuilder::new(p.heap_mut()).tuple(values);
    p.heap_mut().abi.exc.freason = freason;
    p.heap_mut().abi.exc.fvalue = value.word();
    p.heap_mut().abi.ftrace = 0;
    arinsal_term::THE_NON_VALUE
}

/// `atom_to_list/1`.
// Port of erts/emulator/beam/bif.c (atom_to_list_1), OTP-29.1.1.
pub(crate) extern "C" fn atom_to_list_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [term] = bif_args::<1>(reg);
    let Some(name) = term.as_atom().and_then(|atom| global_atoms().text(atom)) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    let count = name.chars().count();
    let list = TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(p.heap_mut()))
        .reserve_cons_list(count);
    let values = name
        .chars()
        .rev()
        .map(|character| Term::small(i64::from(character as u32)).expect("Unicode point is small"));
    crate::native_hooks::from_raw(crate::native_hooks::raw(
        list.prepend_exact_with_tail(values, Term::NIL),
    ))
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
pub(crate) extern "C" fn list_to_atom_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(atom_from_list(c_p, reg, false))
}

/// `list_to_existing_atom/1`.
// Port of erts/emulator/beam/bif.c (list_to_existing_atom_1), OTP-29.1.1.
pub(crate) extern "C" fn list_to_existing_atom_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(atom_from_list(c_p, reg, true))
}

fn atom_from_list(c_p: *mut ProcessHeader, reg: *mut Term, existing: bool) -> u64 {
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
pub(crate) extern "C" fn phash_2(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let [term, range_term] = bif_args::<2>(reg);
    let range = if arinsal_arith::big::term_equals_2pow32(range_term) {
        0
    } else {
        let Some(range) = arinsal_arith::big::term_to_uint(range_term) else {
            return crate::native_hooks::from_raw(bif_badarg(c_p));
        };
        if range >> 32 != 0 || range == 0 {
            return crate::native_hooks::from_raw(bif_badarg(c_p));
        }
        range as u32
    };

    let hash = make_hash(term);
    let final_hash = if range != 0 {
        1 + hash % range
    } else {
        let value = hash.wrapping_add(1);
        if value == 0 {
            return crate::native_hooks::from_raw(crate::erl_arith::erts_mixed_plus(
                c_p,
                Term::make_small(i64::from(hash)).tagged_word(),
                Term::make_small(1).tagged_word(),
            ));
        }
        value
    };
    // `erts_make_integer`: the 32-bit result fits the small tag on both supported targets.
    crate::native_hooks::from_raw(Term::make_small(i64::from(final_hash)).tagged_word())
}

/// `erts_internal:cmp_term/2`.
// Port of erts/emulator/beam/bif.c (erts_internal_cmp_term_2), OTP-29.1.1.
pub(crate) extern "C" fn cmp_term_2(
    _c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [left, right] = bif_args::<2>(reg);
    // `erts_internal_cmp_term_2` maps the Sint to -1, 0 or 1.
    let value = cmp_exact(left, right).signum() as i64;
    crate::native_hooks::from_raw(crate::native_hooks::raw(
        Term::small(value).expect("comparison result is small"),
    ))
}

/// `erlang:is_builtin/3`.
// Port of erts/emulator/beam/bif.c (is_builtin_3), OTP-29.1.1.
pub(crate) extern "C" fn is_builtin_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [module, function, arity] = bif_args::<3>(reg);
    let Some(arity) = arity.as_small() else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    if !module.is_atom() || !function.is_atom() {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    crate::native_hooks::from_raw(
        Term::atom(
            if crate::beam_common::erts_is_builtin(module, function, arity as i32) {
                atoms::TRUE
            } else {
                atoms::FALSE
            },
        )
        .tagged_word(),
    )
}

// Port of erts/emulator/beam/bif.c (do_float_to_charbuf), OTP-29.1.1.
fn float_to_charbuf(
    value: Term,
    option_list: Term,
    buffer: &mut arinsal_float::FloatBuffer,
) -> Option<&[u8]> {
    const SYS_DEFAULT_FLOAT_DECIMALS: i32 = 20;
    #[derive(Clone, Copy, Eq, PartialEq)]
    enum FmtType {
        Legacy,
        Short,
        Fixed,
        Scientific,
    }

    let value = crate::natives::raw::float_ref(&value)?;
    let mut decimals = SYS_DEFAULT_FLOAT_DECIMALS;
    let mut compact = false;
    let mut fmt_type = FmtType::Legacy;
    let mut tail = option_list;
    while let Some(cons) = arinsal_term::raw::Cons::list_val(tail) {
        let option = cons.head();
        if option == Term::atom(atoms::COMPACT) {
            compact = true;
        } else if let Ok(tuple) = arinsal_term::raw::Tuple2::try_from(option) {
            let (name, digits) = tuple.pair();
            decimals = digits.as_small()? as i32;
            if name == Term::atom(atoms::DECIMALS) {
                fmt_type = FmtType::Fixed;
            } else if name == Term::atom(atoms::SCIENTIFIC) {
                fmt_type = FmtType::Scientific;
            } else {
                return None;
            }
        } else if option == Term::atom(atoms::SHORT) {
            fmt_type = FmtType::Short;
        } else {
            return None;
        }
        tail = cons.tail();
    }
    if tail != Term::NIL {
        return None;
    }
    if fmt_type == FmtType::Fixed {
        arinsal_float::sys_double_to_chars_fast(value.get(), buffer, decimals, compact)
    } else if fmt_type == FmtType::Short {
        arinsal_float::d2s_buffered(value.get(), buffer)
    } else {
        arinsal_float::sys_double_to_chars_ext(value.get(), buffer, decimals)
    }
}

/// `float_to_list/1` and `/2`.
// Port of erts/emulator/beam/bif.c (do_float_to_charbuf, do_float_to_list), OTP-29.1.1.
pub(crate) extern "C" fn float_to_list_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [value] = bif_args::<1>(reg);
    crate::native_hooks::from_raw(float_to_list_output(c_p, value, Term::NIL))
}

/// `float_to_list/2`.
// Port of erts/emulator/beam/bif.c (float_to_list_2), OTP-29.1.1.
pub(crate) extern "C" fn float_to_list_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [value, options] = bif_args::<2>(reg);
    crate::native_hooks::from_raw(float_to_list_output(c_p, value, options))
}

/// `float_to_binary/1` and `/2`.
// Port of erts/emulator/beam/bif.c (do_float_to_charbuf, do_float_to_binary), OTP-29.1.1.
pub(crate) extern "C" fn float_to_binary_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [value] = bif_args::<1>(reg);
    crate::native_hooks::from_raw(float_to_binary_output(c_p, value, Term::NIL))
}

/// `float_to_binary/2`.
// Port of erts/emulator/beam/bif.c (float_to_binary_2), OTP-29.1.1.
pub(crate) extern "C" fn float_to_binary_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [value, options] = bif_args::<2>(reg);
    crate::native_hooks::from_raw(float_to_binary_output(c_p, value, options))
}

/// `do_float_to_list`.
// Port of erts/emulator/beam/bif.c (do_float_to_list), OTP-29.1.1.
fn float_to_list_output(c_p: *mut ProcessHeader, value: Term, options: Term) -> u64 {
    let mut buffer = arinsal_float::FloatBuffer::uninit();
    let Some(bytes) = float_to_charbuf(value, options, &mut buffer) else {
        return bif_badarg(c_p);
    };
    let p = &mut crate::CP::bif_p(c_p);
    crate::native_hooks::raw(TermBuilder::new(p.heap_mut()).bytes_to_list(bytes))
}

/// `do_float_to_binary`.
// Port of erts/emulator/beam/bif.c (do_float_to_binary), OTP-29.1.1.
fn float_to_binary_output(c_p: *mut ProcessHeader, value: Term, options: Term) -> u64 {
    let mut buffer = arinsal_float::FloatBuffer::uninit();
    let Some(bytes) = float_to_charbuf(value, options, &mut buffer) else {
        return bif_badarg(c_p);
    };
    let p = &mut crate::CP::bif_p(c_p);
    let result = TermBuilder::new(p.heap_mut()).new_binary_from_data(bytes);
    crate::native_hooks::raw(result)
}

/// `list_to_float/1`.
// Port of erts/emulator/beam/bif.c (list_to_float_1), OTP-29.1.1.
pub(crate) extern "C" fn list_to_float(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [list] = bif_args::<1>(reg);
    let mut bytes = Vec::new();
    let mut tail = list;
    while let Ok(cons) = arinsal_term::raw::Cons::try_from(tail) {
        let Some(byte) = cons.head().as_small().and_then(|n| u8::try_from(n).ok()) else {
            return crate::native_hooks::from_raw(bif_badarg(c_p));
        };
        bytes.push(byte);
        tail = cons.tail();
    }
    if tail != Term::NIL {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    crate::native_hooks::from_raw(parse_float(c_p, p, &bytes))
}

/// `string:list_to_float/1`.
// Port of erts/emulator/beam/bif.c:3517 (string_list_to_float_1), OTP-29.1.1.
pub(crate) extern "C" fn string_list_to_float_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [list] = bif_args::<1>(reg);
    crate::native_hooks::from_raw(crate::natives::misc::string_list_to_float(p, list).word())
}

/// `binary_to_float/1`.
// Port of erts/emulator/beam/bif.c (binary_to_float_1), OTP-29.1.1.
pub(crate) extern "C" fn binary_to_float(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [binary] = bif_args::<1>(reg);
    let Some(bytes) = arinsal_term::raw::BinRef::try_from(binary)
        .ok()
        .and_then(|binary| binary.bytes())
    else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    crate::native_hooks::from_raw(parse_float(c_p, p, bytes))
}

fn parse_float(c_p: *mut ProcessHeader, p: &mut crate::CP<'_>, bytes: &[u8]) -> u64 {
    let Ok(value) = arinsal_float::list_to_float(bytes) else {
        return bif_badarg(c_p);
    };
    crate::native_hooks::raw(
        TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(p.heap_mut())).float(value),
    )
}

/// `exit/1`.
// Port of erts/emulator/beam/bif.c (exit_1), OTP-29.1.1.
pub(crate) extern "C" fn exit_1(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    crate::native_hooks::from_raw(primary_exception(c_p, reg, arinsal_term::exc::EXC_EXIT))
}

/// `throw/1`.
// Port of erts/emulator/beam/bif.c (throw_1), OTP-29.1.1.
pub(crate) extern "C" fn throw_1(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    crate::native_hooks::from_raw(primary_exception(c_p, reg, arinsal_term::exc::EXC_THROWN))
}

/// `erlang:raise/3` stores a sanitized `freason` and erts' internal ftrace tuple.
// Port of erts/emulator/beam/bif.c:1549-1696 (raise_3), OTP-29.1.1.
pub(crate) extern "C" fn raise_3(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    use arinsal_term::exc::{EXC_ERROR, EXC_EXIT, EXC_THROWN, EXF_SAVETRACE};
    let p = &mut crate::CP::bif_p(c_p);
    let [class, value, stacktrace] = bif_args::<3>(reg);
    let reason = if class == Term::atom(atoms::ERROR) {
        p.heap_mut().abi.exc.fvalue = value.word();
        EXC_ERROR
    } else if class == Term::atom(atoms::EXIT) {
        p.heap_mut().abi.exc.fvalue = value.word();
        EXC_EXIT
    } else if class == Term::atom(atoms::THROW) {
        p.heap_mut().abi.exc.fvalue = value.word();
        EXC_THROWN
    } else {
        return crate::native_hooks::from_raw(Term::atom(atoms::BADARG).word());
    };
    let reason = reason & !EXF_SAVETRACE;
    if crate::raw::stacktrace::raise_3_store(p.heap_mut(), reason, stacktrace).is_none() {
        return crate::native_hooks::from_raw(Term::atom(atoms::BADARG).word());
    }
    p.heap_mut().abi.exc.freason = reason;
    crate::native_hooks::from_raw(arinsal_term::THE_NON_VALUE)
}

/// `ERTS_MAX_TUPLE_SIZE`.
// Port of erts/emulator/beam/erl_term.h (ERTS_MAX_TUPLE_SIZE), OTP-29.1.1.
const ERTS_MAX_TUPLE_SIZE: usize = arinsal_term::MAX_ARITYVAL;

/// `tuple_to_list/1`: `n` cons cells, filled from the last element to the first.
// Port of erts/emulator/beam/bif.c:3762-3786 (tuple_to_list_1), OTP-29.1.1.
pub(crate) extern "C" fn tuple_to_list_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [term] = bif_args::<1>(reg);
    let Ok(tuple) = arinsal_term::raw::Tuple::try_from(term) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    crate::native_hooks::from_raw(crate::native_hooks::raw(tuple.to_list(p.heap_mut())))
}

/// `list_to_tuple/1`.
// Port of erts/emulator/beam/bif.c:3789-3814 (list_to_tuple_1), OTP-29.1.1.
pub(crate) extern "C" fn list_to_tuple_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [list] = bif_args::<1>(reg);
    crate::native_hooks::from_raw(raw::list_to_tuple_body(p.heap_mut(), list, || {
        bif_badarg(c_p)
    }))
}

/// The arity argument of `make_tuple/2,3`, `None` for `BADARG`.
fn make_tuple_arity(n: Term) -> Option<usize> {
    n.as_small()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| *n <= ERTS_MAX_TUPLE_SIZE)
}

/// `make_tuple/2`.
// Port of erts/emulator/beam/bif.c:3006-3024 (make_tuple_2), OTP-29.1.1.
pub(crate) extern "C" fn make_tuple_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [n, initial] = bif_args::<2>(reg);
    let Some(n) = make_tuple_arity(n) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    crate::native_hooks::from_raw(crate::native_hooks::raw(
        p.heap_mut().make_tuple(n, initial),
    ))
}

/// `make_tuple/3`: the tuple of `BIF_ARG_2`, then each `{Index, Value}` of the list stored.
// Port of erts/emulator/beam/bif.c:3027-3077 (make_tuple_3), OTP-29.1.1.
pub(crate) extern "C" fn make_tuple_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [n, initial, mut list] = bif_args::<3>(reg);
    let Some(limit) = make_tuple_arity(n) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    let mut builder = TermBuilder::new(p.heap_mut());
    let mut tuple = builder.reserve_tuple(limit, initial);
    while let Ok(cons) = arinsal_term::raw::Cons::try_from(list) {
        list = cons.tail();
        let Some(entry) = arinsal_term::raw::Tuple::try_from(cons.head())
            .ok()
            .filter(|entry| entry.arity() == 2)
        else {
            return crate::native_hooks::from_raw(bif_badarg(c_p));
        };
        let Some(index) = entry.get(0).and_then(Term::as_small) else {
            return crate::native_hooks::from_raw(bif_badarg(c_p));
        };
        let index = (index as usize).wrapping_sub(1);
        if index >= limit {
            return crate::native_hooks::from_raw(bif_badarg(c_p));
        }
        tuple.set(
            index,
            entry.get(1).expect("a two-tuple has a second element"),
        );
    }
    if list != Term::NIL {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    crate::native_hooks::from_raw(tuple.finish().word())
}

/// `append_element/2`.
// Port of erts/emulator/beam/bif.c:3083-3108 (append_element_2), OTP-29.1.1.
pub(crate) extern "C" fn append_element_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [tuple, value] = bif_args::<2>(reg);
    let Some(source) = arinsal_term::raw::Tuple::try_from(tuple)
        .ok()
        .filter(|source| source.arity() < ERTS_MAX_TUPLE_SIZE)
    else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    crate::native_hooks::from_raw(crate::native_hooks::raw(
        p.heap_mut().append_element(source, value),
    ))
}

/// `delete_element/2`.
// Port of erts/emulator/beam/bif.c:3144-3180 (delete_element_2), OTP-29.1.1.
pub(crate) extern "C" fn delete_element_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [index, tuple] = bif_args::<2>(reg);
    let Ok(source) = arinsal_term::raw::Tuple::try_from(tuple) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    let Some(ix) = index
        .as_small()
        .filter(|ix| *ix >= 1 && *ix as usize <= source.arity())
    else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    crate::native_hooks::from_raw(crate::native_hooks::raw(
        p.heap_mut().delete_element(source, ix as usize),
    ))
}

/// `insert_element/3`.
// Port of erts/emulator/beam/bif.c:3110-3141 (insert_element_3), OTP-29.1.1.
pub(crate) extern "C" fn insert_element_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [index, tuple, value] = bif_args::<3>(reg);
    let Ok(source) = arinsal_term::raw::Tuple::try_from(tuple) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    let Some(ix) = index
        .as_small()
        .filter(|ix| *ix >= 1 && *ix as usize <= source.arity() + 1)
    else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    crate::native_hooks::from_raw(crate::native_hooks::raw(p.heap_mut().insert_element(
        source,
        ix as usize,
        value,
    )))
}

/// `erlang:function_exported/3`: the export of the active code index, plus `apply/2,3` and
/// `yield/0`, which have none.
// Port of erts/emulator/beam/bif.c (function_exported_3), OTP-29.1.1.
pub(crate) extern "C" fn function_exported_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [module, function, arity] = bif_args::<3>(reg);
    if !module.is_atom() || !function.is_atom() {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    let Some(arity) = arity.as_small() else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    let arity = arity as i32;
    let mfa = arinsal_term::ErtsCodeMfa {
        module: module.tagged_word(),
        function: function.tagged_word(),
        arity: arity as u32 as usize,
    };
    let ix = arinsal_term::code_ix::erts_active_code_ix_nob();
    let exported = crate::export::find_function(&mfa, ix).is_some()
        || crate::beam_common::erts_is_builtin(module, function, arity);
    crate::native_hooks::from_raw(
        Term::atom(if exported { atoms::TRUE } else { atoms::FALSE }).tagged_word(),
    )
}

/// `erlang:pid_to_list/1`.
// Port of erts/emulator/beam/bif.c (pid_to_list_1), OTP-29.1.1.
pub(crate) extern "C" fn pid_to_list_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [pid] = bif_args::<1>(reg);
    if pid.classify() != TermKind::Pid {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    crate::native_hooks::from_raw(crate::natives::proc::term2list_dsprintf(p, pid).word())
}

/// `erlang:ref_to_list/1`.
// Port of erts/emulator/beam/bif.c (ref_to_list_1), OTP-29.1.1.
pub(crate) extern "C" fn ref_to_list_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [reference] = bif_args::<1>(reg);
    if reference.classify() != TermKind::Ref {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    reference.save_magic_ref();
    crate::native_hooks::from_raw(crate::natives::proc::term2list_dsprintf(p, reference).word())
}

/// `erlang:port_to_list/1`.
// Port of erts/emulator/beam/bif.c (port_to_list_1), OTP-29.1.1.
pub(crate) extern "C" fn port_to_list_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [port] = bif_args::<1>(reg);
    if port.classify() != TermKind::Port {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    crate::native_hooks::from_raw(crate::natives::proc::term2list_dsprintf(p, port).word())
}

/// `erlang:fun_to_list/1`.
// Port of erts/emulator/beam/bif.c (fun_to_list_1), OTP-29.1.1.
pub(crate) extern "C" fn fun_to_list_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [fun] = bif_args::<1>(reg);
    if fun.classify() != TermKind::Fun {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    crate::native_hooks::from_raw(crate::natives::proc::term2list_dsprintf(p, fun).word())
}

/// `intlist_to_buf(list, buf, len)` followed by `buf[i] = '\0'`: the bytes of a list of bytes
/// of at most `len` elements, with the terminator the callers store. `None` for `-1` (not a
/// list of bytes) and `-2` (more than `len` elements).
// Port of erts/emulator/beam/utils.c (intlist_to_buf), OTP-29.1.1.
fn intlist_to_buf(list: Term, len: usize) -> Option<Vec<u8>> {
    let mut buf = Vec::with_capacity(len + 1);
    arinsal_term::erl_term::for_each_list_term(list, |byte| {
        if buf.len() >= len {
            return Err(());
        }
        let byte = byte
            .as_small()
            .filter(|n| (0..=255).contains(n))
            .ok_or(())?;
        buf.push(byte as u8);
        Ok(())
    })
    .ok()?;
    buf.push(0);
    Some(buf)
}

/// The cursor of the `*cp` / `*cp++` walks of bif.c over a NUL-terminated buffer: a read past
/// the terminator never happens because every walk stops at the first byte that does not match.
struct CStr<'a> {
    buf: &'a [u8],
    at: usize,
}

impl CStr<'_> {
    /// `*cp`.
    fn peek(&self) -> u8 {
        self.buf[self.at]
    }

    /// `*cp++ == expected`.
    fn eat(&mut self, expected: u8) -> bool {
        let found = self.buf[self.at] == expected;
        self.at += 1;
        found
    }

    /// `*cp >= '0' && *cp <= '9'`.
    fn at_digit(&self) -> bool {
        self.peek().is_ascii_digit()
    }

    /// `while (*cp >= '0' && *cp <= '9') { n = 10*n + (*cp - '0'); cp++; }` in a `Uint`, which
    /// wraps; the caller has checked `at_digit`.
    fn uint(&mut self) -> u64 {
        let mut n = 0u64;
        while self.at_digit() {
            n = n
                .wrapping_mul(10)
                .wrapping_add(u64::from(self.peek() - b'0'));
            self.at += 1;
        }
        n
    }
}

/// `erlang:list_to_port/1`.
// Port of erts/emulator/beam/bif.c (list_to_port_1), OTP-29.1.1.
pub(crate) extern "C" fn list_to_port_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [list] = bif_args::<1>(reg);
    // `char buf[6 /* #Port< */ + 11 /* Node. */ + 21 /* Num> */ + 1 /* \0 */]`.
    let Some(buf) = intlist_to_buf(list, 6 + 11 + 21) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    if !buf.starts_with(b"#Port<") {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    let mut cp = CStr { buf: &buf, at: 6 };
    if !cp.at_digit() {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    // `Uint32 node`: the digits wrap at 32 bits.
    let node = cp.uint() as u32;
    if !cp.eat(b'.') || !cp.at_digit() {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    let num = cp.uint();
    if !cp.eat(b'>') || cp.peek() != 0 {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    let Some(dep) = crate::node_tables::erts_channel_no_to_dist_entry(u64::from(node)) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    if dep.is_this() {
        return crate::native_hooks::from_raw(match Term::port(num) {
            Some(port) => port.word(),
            None => bif_badarg(c_p),
        });
    }
    if dep.cid() == Term::NIL {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    let creation = dep.rlock().rest.creation;
    let node = arinsal_term::Node::new(dep.sysname, creation);
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    crate::native_hooks::from_raw(TermBuilder::new(&mut heap).external_port(node, num).word())
}

/// `erlang:list_to_ref/1`.
// Port of erts/emulator/beam/bif.c (list_to_ref_1), OTP-29.1.1.
pub(crate) extern "C" fn list_to_ref_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const ERTS_REF_NUMBERS: usize = 3;
    const ERTS_PID_REF_NUMBERS: usize = 5;
    const ERTS_MAX_REF_NUMBERS: usize = 5;
    /// `MAX_REFERENCE`: the first reference number of an internal reference has 18 bits.
    const MAX_REFERENCE: u32 = 1 << 18;
    /// `ERTS_REF1_MAGIC_MARKER_BIT__` and `ERTS_REF1_PID_MARKER_BIT__` of `ref[1]`.
    const REF1_MAGIC_MARKER_BIT: u32 = 1 << 17;
    const REF1_PID_MARKER_BIT: u32 = 1 << 16;

    let p = &mut crate::CP::bif_p(c_p);
    let [list] = bif_args::<1>(reg);
    // `char buf[5 /* #Ref< */ + (1 + ERTS_MAX_REF_NUMBERS)*(10 + 1) /* N.X.Y.Z> */ + 1]`.
    let Some(buf) = intlist_to_buf(list, 5 + (1 + ERTS_MAX_REF_NUMBERS) * 11) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    if !buf.starts_with(b"#Ref<") {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    let mut cp = CStr { buf: &buf, at: 5 };
    let mut ints = [0u64; 1 + ERTS_MAX_REF_NUMBERS];
    let mut parsed = 0;
    let mut last = 0;
    for (i, slot) in ints.iter_mut().enumerate() {
        if !cp.at_digit() {
            return crate::native_hooks::from_raw(bif_badarg(c_p));
        }
        *slot = cp.uint();
        parsed += 1;
        last = i;
        if *slot > u64::from(u32::MAX) {
            return crate::native_hooks::from_raw(bif_badarg(c_p));
        }
        if cp.peek() == b'>' {
            break;
        }
        if !cp.eat(b'.') {
            return crate::native_hooks::from_raw(bif_badarg(c_p));
        }
    }
    if !cp.eat(b'>') || cp.peek() != 0 || parsed < 2 {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    // `refn[n++] = ints[i]` for i = last down to 1: the printed order is reversed.
    let mut refn = [0u32; ERTS_MAX_REF_NUMBERS];
    let mut n = 0;
    for i in (1..=last).rev() {
        refn[n] = ints[i] as u32;
        n += 1;
    }
    let Some(dep) = crate::node_tables::erts_channel_no_to_dist_entry(ints[0]) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    if dep.is_this() {
        if refn[0] >= MAX_REFERENCE || (n != ERTS_REF_NUMBERS && n != ERTS_PID_REF_NUMBERS) {
            return crate::native_hooks::from_raw(bif_badarg(c_p));
        }
        let numbers = [refn[0], refn[1], refn[2]];
        if crate::unique::erts_get_ref_numbers_thr_id(numbers)
            > crate::erl_process::erts_no_schedulers()
        {
            return crate::native_hooks::from_raw(bif_badarg(c_p));
        }
        let ordinary = |heap: &mut arinsal_term::ProcessHeapHandle<'_>| {
            TermBuilder::new(heap).local_ref(numbers)
        };
        if numbers[1] & (REF1_MAGIC_MARKER_BIT | REF1_PID_MARKER_BIT) == 0 {
            return crate::native_hooks::from_raw(ordinary(&mut heap).word());
        }
        // `erts_pid_ref_lookup(refn, n)`: only five numbers with the pid marker carry a pid.
        if n == ERTS_PID_REF_NUMBERS && numbers[1] & REF1_PID_MARKER_BIT != 0 {
            let pid = Term::from_immed_word(u64::from(refn[3]) | (u64::from(refn[4]) << 32));
            return crate::native_hooks::from_raw(
                match pid.filter(|pid| pid.classify() == TermKind::Pid) {
                    Some(pid) => TermBuilder::new(&mut heap)
                        .local_pid_ref(numbers, pid)
                        .word(),
                    None => bif_badarg(c_p),
                },
            );
        }
        // `erts_magic_ref_lookup_bin(refn)`.
        let saved = (numbers[1] & REF1_MAGIC_MARKER_BIT != 0)
            .then(|| arinsal_term::MagicBin::lookup_saved_numbers(numbers))
            .flatten();
        return crate::native_hooks::from_raw(match saved {
            Some(owner) => TermBuilder::new(&mut heap).magic_ref(owner).word(),
            None => ordinary(&mut heap).word(),
        });
    }
    if dep.cid() == Term::NIL {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    let creation = dep.rlock().rest.creation;
    let node = arinsal_term::Node::new(dep.sysname, creation);
    crate::native_hooks::from_raw(
        TermBuilder::new(&mut heap)
            .external_ref(node, &refn[..n])
            .word(),
    )
}

/// `erts_internal:process_flag/3`.
// Port of erts/emulator/beam/bif.c (erts_internal_process_flag_3), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_process_flag_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [target, name, value] = crate::bif_table::bif_args::<3>(reg);
    crate::native_hooks::from_raw(
        crate::natives::proc::process_flag_3(c_p.cast(), target, name, value).word(),
    )
}

/// `erts_internal:group_leader/3`.
// Port of erts/emulator/beam/bif.c (erts_internal_group_leader_3), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_group_leader_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [leader, pid, reference] = bif_args::<3>(reg);
    if !crate::dist::ctl_is_pid(leader) {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    let Some(pid) = Pid::from_term(pid) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    if !crate::dist::ctl_is_internal_ref(reference) {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    crate::erts_proc_sched_data(p, |p, esdp| {
        crate::erl_proc_sig_queue::erts_proc_sig_send_group_leader(
            Some((p, esdp)),
            pid,
            leader,
            reference,
        );
    })
    .expect("group_leader runs on a scheduler");
    crate::native_hooks::from_raw(Term::atom(atoms::OK).word())
}

/// `list_to_pid/1`.
// Port of erts/emulator/beam/bif.c (list_to_pid_1), OTP-29.1.1.
pub(crate) extern "C" fn list_to_pid_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [list] = bif_args::<1>(reg);
    // Max 'Uint64' has 20 decimal digits: `<X.Y.Z>` is at most 64 characters.
    let Some(buf) = intlist_to_buf(list, 64) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    let mut cp = CStr { buf: &buf, at: 0 };
    if !cp.eat(b'<') || !cp.at_digit() {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    let a = cp.uint();
    if !cp.eat(b'.') || !cp.at_digit() {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    let b = cp.uint();
    if !cp.eat(b'.') || !cp.at_digit() {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    let c = cp.uint();
    if !cp.eat(b'>') || cp.peek() != 0 {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    // <a.b.c>: a = node, b = process number, c = serial.
    let Some(dep) = crate::node_tables::erts_channel_no_to_dist_entry(a) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    if dep.is_this() {
        // `c > ERTS_MAX_INTERNAL_PID_SERIAL || b > ERTS_MAX_INTERNAL_PID_NUMBER`.
        return crate::native_hooks::from_raw(match (u32::try_from(b), u32::try_from(c)) {
            (Ok(number), Ok(serial)) => match Term::pid(number, serial) {
                Some(pid) => pid.word(),
                None => bif_badarg(c_p),
            },
            _ => bif_badarg(c_p),
        });
    }
    if dep.cid() == Term::NIL {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    let creation = dep.rlock().rest.creation;
    let node = arinsal_term::Node::new(dep.sysname, creation);
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    // `etp->data.pid.num = b; etp->data.pid.ser = c`: 32-bit fields.
    crate::native_hooks::from_raw(
        TermBuilder::new(&mut heap)
            .external_pid(node, b as u32, c as u32)
            .word(),
    )
}

/// `erts_internal:garbage_collect/1`.
// Port of erts/emulator/beam/bif.c:4077 (erts_internal_garbage_collect_1), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_garbage_collect_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [arg] = bif_args::<1>(reg);
    if arg == Term::atom(atoms::MAJOR) {
        p.heap_mut().request_full_sweep();
    } else if arg != Term::atom(atoms::MINOR) {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    // Port of bif.c:4084 (`erts_garbage_collect(BIF_P, 0, NULL, 0)`): the caller spilled
    // live X registers, so this BIF passes no register roots.
    let gc = p.collect_heap_roots_objv(arinsal_term::raw::INVALID_HFRAG_PTR, &mut [], &mut [], 0);
    p.bump_gc_reds(gc.reductions);
    // Port of bif.c:4085-4088: max-heap collection already set EXITING; THE_NON_VALUE with
    // that state, no extra freason.
    if p.process().erts_c_p_state_exiting() {
        return crate::native_hooks::from_raw(arinsal_term::THE_NON_VALUE);
    }
    crate::native_hooks::from_raw(crate::native_hooks::raw(Term::atom(atoms::TRUE)))
}

/// `erlang:dt_put_tag/1`.
// Port of erts/emulator/beam/bif.c:5929 (dt_put_tag_1), OTP-29.1.1: without USE_VM_PROBES
// the argument is not checked and the result is `undefined`.
pub(crate) extern "C" fn dt_put_tag_1(
    _c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(crate::native_hooks::raw(Term::atom(atoms::UNDEFINED)))
}

/// `erlang:dt_get_tag/0`.
// Port of erts/emulator/beam/bif.c:5957 (dt_get_tag_0), OTP-29.1.1: without USE_VM_PROBES
// the result is `undefined`.
pub(crate) extern "C" fn dt_get_tag_0(
    _c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(crate::native_hooks::raw(Term::atom(atoms::UNDEFINED)))
}

/// `erlang:dt_get_tag_data/0`.
// Port of erts/emulator/beam/bif.c:5965 (dt_get_tag_data_0), OTP-29.1.1: without USE_VM_PROBES
// the result is `undefined`.
pub(crate) extern "C" fn dt_get_tag_data_0(
    _c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(crate::native_hooks::raw(Term::atom(atoms::UNDEFINED)))
}

/// `erlang:dt_prepend_vm_tag_data/1`.
// Port of erts/emulator/beam/bif.c:5973 (dt_prepend_vm_tag_data_1), OTP-29.1.1: without
// USE_VM_PROBES the argument is returned as is.
pub(crate) extern "C" fn dt_prepend_vm_tag_data_1(
    _c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(crate::native_hooks::raw(bif_args::<1>(reg)[0]))
}

/// `erlang:dt_append_vm_tag_data/1`.
// Port of erts/emulator/beam/bif.c:6001 (dt_append_vm_tag_data_1), OTP-29.1.1: without
// USE_VM_PROBES the argument is returned as is.
pub(crate) extern "C" fn dt_append_vm_tag_data_1(
    _c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(crate::native_hooks::raw(bif_args::<1>(reg)[0]))
}

/// `erlang:dt_spread_tag/1`.
// Port of erts/emulator/beam/bif.c:6032 (dt_spread_tag_1), OTP-29.1.1: without USE_VM_PROBES
// the BIF only checks the boolean and returns `true`.
pub(crate) extern "C" fn dt_spread_tag_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [flag] = bif_args::<1>(reg);
    if flag != Term::atom(atoms::TRUE) && flag != Term::atom(atoms::FALSE) {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    crate::native_hooks::from_raw(crate::native_hooks::raw(Term::atom(atoms::TRUE)))
}

/// `erlang:dt_restore_tag/1`.
// Port of erts/emulator/beam/bif.c:6066 (dt_restore_tag_1), OTP-29.1.1: without USE_VM_PROBES
// only `true` is accepted.
pub(crate) extern "C" fn dt_restore_tag_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [flag] = bif_args::<1>(reg);
    if flag != Term::atom(atoms::TRUE) {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    crate::native_hooks::from_raw(crate::native_hooks::raw(Term::atom(atoms::TRUE)))
}

// Scheduling of BIFs via ErtsNativeFunc.
// Port of erts/emulator/beam/bif.c:5583-5851 (schedule, dirty_bif_result, dirty_bif_trap,
// dirty_bif_exception, erts_schedule_bif, call_bif, erts_call_dirty_bif), OTP-29.1.1.

/// `ERTS_SCHED_BIF_TRAP_MARKER`: `nep->func` while a scheduled BIF runs; a BIF that reschedules
/// itself overwrites it, an ordinary trap leaves it.
pub(crate) const ERTS_SCHED_BIF_TRAP_MARKER: usize = 1;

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
        (reg.as_mut_ptr(), reg.len()),
        (arinsal_term::OP_CALL_BIF_W, dfunc, ifunc),
        (module, function),
        argv,
    );
}

/// `erts_internal:dirty_bif_result/1`: the value a dirty BIF returned, on the normal scheduler.
// Port of erts/emulator/beam/bif.c:5605 (dirty_bif_result), OTP-29.1.1.
pub(crate) extern "C" fn dirty_bif_result(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [result] = bif_args::<1>(reg);
    let p = &mut crate::CP::bif_p(c_p);
    let mut current = p.heap().abi.current;
    let nep = crate::erl_nfunc_sched::get_nfunc_trap_wrapper(p.psd_mut())
        .expect("dirty_bif_result with a wrapper");
    crate::erl_nfunc_sched::erts_nfunc_restore(&mut current, nep.get_mut());
    p.heap_mut().abi.current = current;
    crate::native_hooks::from_raw(crate::native_hooks::raw(result))
}

/// `erts_internal:dirty_bif_trap/N`: a dirty BIF did an ordinary trap; continue at its `i`.
// Port of erts/emulator/beam/bif.c:5612 (dirty_bif_trap), OTP-29.1.1.
pub(crate) extern "C" fn dirty_bif_trap(
    c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let mut current = p.heap().abi.current;
    let arity = usize::from(p.heap().abi.arity);
    let nep = crate::erl_nfunc_sched::get_nfunc_trap_wrapper(p.psd_mut())
        .expect("dirty_bif_trap with a wrapper");
    // Arity and argument registers already set correct by erts_call_dirty_bif.
    debug_assert_eq!(arity, nep.get().trampoline.info.mfa.arity);
    let func = nep.get().func;
    crate::erl_nfunc_sched::erts_nfunc_restore(&mut current, nep.get_mut());
    p.heap_mut().abi.current = current;
    p.heap_mut().abi.i = arinsal_term::ErtsCodePtr::from_addr(func);
    p.heap_mut().abi.exc.freason = arinsal_term::exc::TRAP;
    crate::native_hooks::from_raw(arinsal_term::THE_NON_VALUE)
}

/// `erts_internal:dirty_bif_exception/2`: raise what a dirty BIF raised, with the original
/// call restored in handle_error.
// Port of erts/emulator/beam/bif.c:5632 (dirty_bif_exception), OTP-29.1.1.
pub(crate) extern "C" fn dirty_bif_exception(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [freason, fvalue] = bif_args::<2>(reg);
    let freason = freason
        .as_small()
        .expect("dirty_bif_exception freason is a small") as u64;
    crate::CP::bif_p(c_p).heap_mut().abi.exc.fvalue = crate::native_hooks::raw(fvalue);
    // Restore orig info for error and clear nif wrapper in handle_error().
    crate::native_hooks::from_raw(bif_error(
        c_p,
        freason | arinsal_term::exc::EXF_RESTORE_NFUNC,
    ))
}

/// Port of erts/emulator/beam/bif.c:5650 (erts_schedule_bif), OTP-29.1.1: schedule `bif` as the
/// process's next call (on a dirty scheduler of `sched_type`, or through [`call_bif`] on a
/// normal one), with the `argc` terms at `argv` as its arguments; `argc < 0` reschedules the
/// original call `mfa`. `proc` is the BIF's `c_p`: the process itself, or a dirty shadow
/// process standing for it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn erts_schedule_bif(
    proc: *mut ProcessHeader,
    argv: *const Term,
    i: ErtsCodePtr,
    mfa: &'static arinsal_term::ErtsCodeMfa,
    bif: crate::bif_table::Bif,
    sched_type: crate::SchedulerType,
    module: Term,
    func: Term,
    argc: i32,
) -> u64 {
    use crate::{SchedulerType, psflg};
    let p = &mut crate::CP::bif_p(proc);
    // dbif - direct bif, ibif - indirect bif.
    let (set, dbif, ibif) = match sched_type {
        SchedulerType::DirtyCpu => (psflg::DIRTY_CPU_PROC, bif as usize, 0),
        SchedulerType::DirtyIo => (psflg::DIRTY_IO_PROC, bif as usize, 0),
        SchedulerType::Normal => (0, crate::bif_table::bif!(call_bif), bif as usize),
    };
    let (module, func, argc) = if argc < 0 {
        // Reschedule original call.
        (
            crate::native_hooks::from_raw(mfa.module),
            crate::native_hooks::from_raw(mfa.function),
            mfa.arity,
        )
    } else {
        (module, func, argc as usize)
    };
    let argv = (argv, argc);
    if let Some(next) = crate::erl_nfunc_sched::shadow_next(p.process()) {
        crate::raw::dirty_shadow::with_main_lock(next, |c_p| {
            if next.is_exiting() {
                return;
            }
            crate::natives::raw::bset_proc_dirty_psflg(c_p, set);
            // erts_nfunc_schedule: `esdp = erts_get_scheduler_data()` (the dirty scheduler),
            // `reg = esdp->registers->x_reg_array.d`.
            let reg = crate::erts_get_scheduler_data(crate::beam_common::erts_sched_x_reg_array)
                .expect("a dirty BIF runs on a dirty scheduler");
            let current = crate::natives::raw::nfunc_current(c_p);
            let nep = crate::erl_nfunc_sched::erts_get_proc_nfunc(
                crate::natives::raw::nfunc_psd(c_p),
                mfa.arity,
            )
            .as_ptr();
            let first = (crate::erl_nfunc_sched::nfunc_at(nep).argc < 0).then(|| {
                (
                    crate::erl_nfunc_sched::nfunc_argv(nep),
                    mfa,
                    i.addr(),
                    current,
                )
            });
            let abi = &mut p.heap_mut().abi;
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
            );
        });
    } else {
        crate::natives::nif::bset_running_dirty_psflg(p, set);
        // Port of erts/emulator/beam/erl_nfunc_sched.c:93 (erts_nfunc_schedule:
        // `ERTS_VBUMP_ALL_REDS(c_p)` on a normal scheduler), OTP-29.1.1.
        crate::bif_traps::vbump_all_reds(p);
        // erts_nfunc_schedule: `esdp = erts_proc_sched_data(c_p)`,
        // `reg = esdp->registers->x_reg_array.d`.
        let reg = crate::beam_common::erts_proc_sched_x_reg_array(p.process());
        let current = p.heap().abi.current.cast::<arinsal_term::ErtsCodeMfa>();
        let nep = crate::erl_nfunc_sched::erts_get_proc_nfunc(p.psd_mut(), mfa.arity).as_ptr();
        let first = (crate::erl_nfunc_sched::nfunc_at(nep).argc < 0).then(|| {
            (
                crate::erl_nfunc_sched::nfunc_argv(nep),
                mfa,
                i.addr(),
                current,
            )
        });
        let abi = &mut p.heap_mut().abi;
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
        );
    }
    arinsal_term::THE_NON_VALUE
}

/// Port of erts/emulator/beam/bif.h:567 (erts_reschedule_bif), OTP-29.1.1: reschedule the
/// original call `mfa` as `dbf` on a dirty scheduler of `sched_type` (`argc = -1`).
pub(crate) fn erts_reschedule_bif(
    proc: *mut ProcessHeader,
    argv: *mut Term,
    i: ErtsCodePtr,
    mfa: &'static arinsal_term::ErtsCodeMfa,
    dbf: crate::bif_table::Bif,
    sched_type: crate::SchedulerType,
) -> u64 {
    erts_schedule_bif(
        proc,
        argv,
        i,
        mfa,
        dbf,
        sched_type,
        Term::NON_VALUE,
        Term::NON_VALUE,
        -1,
    )
}

/// The `dfunc` of a BIF scheduled on a normal scheduler: calls the BIF in `nep->func`.
// Port of erts/emulator/beam/bif.c:5741 (call_bif), OTP-29.1.1.
pub(crate) extern "C" fn call_bif(c_p: *mut ProcessHeader, reg: *mut Term, i: ErtsCodePtr) -> Term {
    let nep = crate::erl_nfunc_sched::i_beam_op_to_nfunc(i.addr());
    let bif = crate::bif_table::bif_at(crate::erl_nfunc_sched::nfunc_at(nep).func);
    crate::erl_nfunc_sched::nfunc_at(nep).func = ERTS_SCHED_BIF_TRAP_MARKER;
    let ret = bif(c_p, reg, i);
    let p = &mut crate::CP::bif_p(c_p);
    let ep = crate::erl_nfunc_sched::nfunc_at(nep);
    if ret != Term::NON_VALUE {
        crate::erl_nfunc_sched::erts_nfunc_restore(&mut p.heap_mut().abi.current, ep);
    } else if p.heap().abi.exc.freason != arinsal_term::exc::TRAP {
        // Restore in handle_error().
        p.heap_mut().abi.exc.freason |= arinsal_term::exc::EXF_RESTORE_NFUNC;
    } else if ep.func == ERTS_SCHED_BIF_TRAP_MARKER {
        // BIF did an ordinary trap...
        crate::erl_nfunc_sched::erts_nfunc_restore(&mut p.heap_mut().abi.current, ep);
    }
    // else: BIF rescheduled itself using erts_schedule_bif().
    ret
}

/// `erts_call_dirty_bif`: the BIF at `I` (its `ErtsNativeFunc` wrapper) called by the dirty
/// scheduler `esdp` for `process`, whose MAIN `main` holds: `nep->func =
/// ERTS_SCHED_BIF_TRAP_MARKER`, `bf = nep->trampoline.dfunc`, the dirty flags cleared and the
/// shadow set up from `c_p`; MAIN is released around `(*bf)(dirty_shadow_proc, reg, I)` and
/// taken again, then the outcome moves to `c_p` unless it is exiting, and the shadow is flushed.
// Port of erts/emulator/beam/bif.c:5760-5850 (erts_call_dirty_bif), OTP-29.1.1.
pub(crate) fn erts_call_dirty_bif<'p>(
    esdp: &crate::process::ErtsSchedulerData,
    process: &'p crate::ProcRef,
    mut main: crate::MainLock<'p>,
    i: usize,
) -> (crate::MainLock<'p>, bool) {
    let sched = crate::erts_sched_registers(esdp);
    let c_p = crate::process::CP::new(process, &mut main);
    let nep = crate::erl_nfunc_sched::i_beam_op_to_nfunc(i);
    let ep = crate::erl_nfunc_sched::nfunc_at(nep);
    ep.func = ERTS_SCHED_BIF_TRAP_MARKER;
    let bf = crate::bif_table::bif_at(ep.trampoline.dfunc);
    // `c_p->arity` / `nep->argc` after erts_nfunc_schedule; `reg` is `esdp->registers`.
    // erts_atomic32_read_band_mb(&c_p->state, ~(DIRTY_CPU_PROC | DIRTY_IO_PROC)).
    c_p.state().fetch_and(
        !(crate::psflg::DIRTY_CPU_PROC | crate::psflg::DIRTY_IO_PROC),
        std::sync::atomic::Ordering::SeqCst,
    );
    let mut shadow = crate::erl_nfunc_sched::erts_make_dirty_shadow_proc(sched, &c_p);
    crate::raw::dirty_shadow::dirty_bif_call_state(&mut shadow.c_p(), &c_p);
    // erts_proc_unlock(c_p, ERTS_PROC_LOCK_MAIN).
    drop(main);
    let header = std::ptr::from_mut(&mut *shadow).cast::<ProcessHeader>();
    let result = crate::process::erts_dirty_sched_x_reg_array(|reg| {
        bf(
            header,
            reg.as_mut_ptr(),
            arinsal_term::ErtsCodePtr::from_addr(i),
        )
    });
    // erts_proc_lock(c_p, ERTS_PROC_LOCK_MAIN).
    let mut main = process.lock_main();
    let mut c_p = crate::process::CP::new(process, &mut main);
    let exiting =
        c_p.state().load(std::sync::atomic::Ordering::Acquire) & crate::psflg::EXITING != 0;
    if !exiting {
        crate::process::erts_dirty_sched_x_reg_array(|reg| {
            let ep = crate::erl_nfunc_sched::nfunc_at(nep);
            let abi = &mut shadow.heap.abi;
            let shadow_i = abi.i.addr();
            let arity = usize::from(abi.arity);
            let freason = abi.exc.freason;
            let used_proc = crate::erl_nfunc_sched::UsedProc {
                i: &mut abi.i,
                arity: &mut abi.arity,
                freason: &mut abi.exc.freason,
            };
            let erts_internal = crate::atom_cache::put("erts_internal");
            if !result.is_non_value() {
                schedule(
                    ep,
                    None,
                    used_proc,
                    reg,
                    (crate::bif_table::bif!(dirty_bif_result), 0),
                    (erts_internal, crate::atom_cache::put("dirty_bif_result")),
                    (&result as *const Term, 1),
                );
            } else if freason != arinsal_term::exc::TRAP {
                let argv = [
                    Term::small(freason as i64).expect("freason <= MAX_SMALL"),
                    crate::native_hooks::from_raw(abi.exc.fvalue),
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
                let argv = (reg.as_ptr(), arity);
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
            let real = &mut c_p.heap_mut().abi;
            real.exc.freason = abi.exc.freason;
            real.exc.fvalue = abi.exc.fvalue;
            real.ftrace = abi.ftrace;
            real.i = abi.i;
            real.arity = abi.arity;
        });
    }
    crate::erl_nfunc_sched::erts_flush_dirty_shadow_proc(sched, shadow, &mut c_p);
    (main, exiting)
}

#[cfg(test)]
mod process_bif_table_tests {
    use super::*;
    use arinsal_difftest::{CallResult, RefErl};
    use arinsal_etf::OwnedTerm;
    use arinsal_term::{ErtsCodePtr, to_owned};
    use similar_asserts::assert_eq;

    type TableBif = crate::bif_table::Bif;

    fn table_ok(p: &mut crate::CP<'_>, f: TableBif, args: &[Term]) -> Term {
        let mut regs = [Term::NON_VALUE; 4];
        regs[..args.len()].copy_from_slice(args);
        let result = f(p.as_ptr().cast(), regs.as_mut_ptr(), ErtsCodePtr::NULL);
        assert_ne!(
            result,
            Term::NON_VALUE,
            "freason={}",
            p.heap().abi.exc.freason
        );
        result
    }

    fn table_badarg(p: &mut crate::CP<'_>, f: TableBif, args: &[Term]) {
        let mut regs = [Term::NON_VALUE; 4];
        regs[..args.len()].copy_from_slice(args);
        let result = f(p.as_ptr().cast(), regs.as_mut_ptr(), ErtsCodePtr::NULL);
        assert_eq!(result, Term::NON_VALUE);
        assert_eq!(p.heap().abi.exc.freason, arinsal_term::exc::EXC_BADARG);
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
        let mut process = crate::boot::test_empty_process();
        let p = &mut process.c_p();
        similar_asserts::assert_eq!(
            to_owned(table_ok(p, dt_get_tag_0, &[])).unwrap(),
            OwnedTerm::atom("undefined")
        );
        similar_asserts::assert_eq!(
            to_owned(table_ok(p, dt_get_tag_data_0, &[])).unwrap(),
            OwnedTerm::atom("undefined")
        );
        similar_asserts::assert_eq!(
            to_owned(table_ok(p, dt_put_tag_1, &[Term::small(42).unwrap()])).unwrap(),
            OwnedTerm::atom("undefined")
        );
        similar_asserts::assert_eq!(
            to_owned(table_ok(p, dt_spread_tag_1, &[Term::atom(atoms::TRUE)])).unwrap(),
            OwnedTerm::atom("true")
        );
        similar_asserts::assert_eq!(
            to_owned(table_ok(p, dt_spread_tag_1, &[Term::atom(atoms::FALSE)])).unwrap(),
            OwnedTerm::atom("true")
        );
        similar_asserts::assert_eq!(
            to_owned(table_ok(p, dt_restore_tag_1, &[Term::atom(atoms::TRUE)])).unwrap(),
            OwnedTerm::atom("true")
        );
        let foo = Term::atom(global_atoms().intern("foo").unwrap());
        similar_asserts::assert_eq!(
            to_owned(table_ok(p, dt_prepend_vm_tag_data_1, &[foo])).unwrap(),
            OwnedTerm::atom("foo")
        );
        similar_asserts::assert_eq!(
            to_owned(table_ok(p, dt_append_vm_tag_data_1, &[foo])).unwrap(),
            OwnedTerm::atom("foo")
        );
        table_badarg(p, dt_spread_tag_1, &[Term::atom(atoms::UNDEFINED)]);
        table_badarg(p, dt_restore_tag_1, &[Term::atom(atoms::FALSE)]);
    }

    #[test]
    fn list_to_pid_matches_erts() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping list_to_pid table differential");
            return;
        };
        let mut process = crate::boot::test_empty_process();
        let p = &mut process.c_p();
        let nope = {
            let mut heap = crate::ProcessHeapHandle(p.heap_mut());
            TermBuilder::new(&mut heap).bytes_to_list(b"nope")
        };
        table_badarg(p, list_to_pid_1, &[nope]);
        let remote = {
            let mut heap = crate::ProcessHeapHandle(p.heap_mut());
            TermBuilder::new(&mut heap).bytes_to_list(b"<1.0.0>")
        };
        table_badarg(p, list_to_pid_1, &[remote]);
        let expected_bad = reference.call("erlang", "list_to_pid", &[OwnedTerm::charlist("nope")]);
        assert!(
            matches!(expected_bad, CallResult::Exception { .. }),
            "{expected_bad:?}"
        );
        let local = {
            let mut heap = crate::ProcessHeapHandle(p.heap_mut());
            TermBuilder::new(&mut heap).bytes_to_list(b"<0.0.0>")
        };
        let actual = to_owned(table_ok(p, list_to_pid_1, &[local])).unwrap();
        let expected = reference.call("erlang", "list_to_pid", &[OwnedTerm::charlist("<0.0.0>")]);
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual));
    }

    /// `list_to_port/1` and `list_to_ref/1` accept and reject the same strings as erts.
    #[test]
    fn list_to_port_and_ref_accept_set_matches_erts() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping list_to_port/list_to_ref differential");
            return;
        };
        let mut process = crate::boot::test_empty_process();
        let p = &mut process.c_p();
        let cases: &[(&str, &[u8])] = &[
            ("list_to_port", b"#Port<0.0>"),
            ("list_to_port", b"#Port<0.12345>"),
            ("list_to_port", b"#Port<1.0>"),
            ("list_to_port", b"#Port<4294967296.0>"),
            ("list_to_port", b"#Port<0.0"),
            ("list_to_port", b"#Port<0.123456789012345678901>"),
            ("list_to_ref", b"#Ref<0.1.2.3>"),
            ("list_to_ref", b"#Ref<0.1.2>"),
            ("list_to_ref", b"#Ref<0.1>"),
            ("list_to_ref", b"#Ref<0.1.2.3.4>"),
            ("list_to_ref", b"#Ref<0.1.2.3.4.5>"),
            ("list_to_ref", b"#Ref<0.1.2.3.4.5.6>"),
            ("list_to_ref", b"#Ref<0.0.0.0>"),
            ("list_to_ref", b"#Ref<0.4294967296.0.0>"),
            ("list_to_ref", b"#Ref<0.1.2.262144>"),
            ("list_to_ref", b"#Ref<0.1.2.262143>"),
            ("list_to_ref", b"#Ref<0.1.3.2>"),
            ("list_to_ref", b"#Ref<1.1.2.3>"),
            ("list_to_ref", b"#Ref<0>"),
        ];
        for &(name, text) in cases {
            let list = {
                let mut heap = crate::ProcessHeapHandle(p.heap_mut());
                TermBuilder::new(&mut heap).bytes_to_list(text)
            };
            let bif = if name == "list_to_port" {
                list_to_port_1
            } else {
                list_to_ref_1
            };
            let mut regs = [list];
            let actual =
                bif(p.as_ptr().cast(), regs.as_mut_ptr(), ErtsCodePtr::NULL) != Term::NON_VALUE;
            let expected = reference.call(
                "erlang",
                name,
                &[OwnedTerm::charlist(std::str::from_utf8(text).unwrap())],
            );
            assert_eq!(
                actual,
                matches!(expected, CallResult::Ok(_)),
                "{name}({}) erl={expected:?}",
                String::from_utf8_lossy(text)
            );
        }
    }
}
