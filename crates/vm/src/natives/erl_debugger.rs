//! Port of erts/emulator/beam/erl_debugger.c, OTP-29.1.1.

use crate::Pid;
use crate::Process;
use crate::code_ix::{ErtsCodeBarrier, erts_active_code_ix};
use crate::module::ModuleInstance;
use crate::natives::bif::{
    bif_error, erts_bif_prep_error, erts_bif_prep_yield_return, erts_bif_yield_ret,
};
use arinsal_term::{ErtsCodePtr, Term, TermBuilder, TermKind, atoms, exc, size_object};
use std::collections::BTreeMap;

use arinsal_beamasm::ProcessHeader;
use arinsal_beamops::{ERTS_DEBUGGER_ENABLED, ERTS_DEBUGGER_LINE_BREAKPOINTS};

#[path = "erl_debugger/raw.rs"]
mod raw;

pub(crate) use raw::erts_init_debugger;

fn undef_without_debugger(c_p: *mut ProcessHeader) -> Option<u64> {
    (!crate::trace_bp::debugger_supported()).then(|| bif_error(c_p, exc::EXC_UNDEF))
}

/// `erl_debugger:supported/0` reads the debugger build capability.
// Port of erts/emulator/beam/erl_debugger.c:63-67, OTP-29.1.1.
pub(crate) extern "C" fn erl_debugger_supported_0(
    _c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(
        Term::atom(if crate::trace_bp::debugger_supported() {
            arinsal_term::atoms::TRUE
        } else {
            arinsal_term::atoms::FALSE
        })
        .word(),
    )
}

/// `erl_debugger:instrumentations/0` returns the supported instrumentation flags.
// Port of erts/emulator/beam/erl_debugger.c:69-99, OTP-29.1.1.
pub(crate) extern "C" fn erl_debugger_instrumentations_0(
    c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    if let Some(result) = undef_without_debugger(c_p) {
        return crate::native_hooks::from_raw(result);
    }
    let p = &mut crate::CP::bif_p(c_p);
    crate::native_hooks::from_raw(instrumentation_map(p).word())
}

/// `erl_debugger:toggle_instrumentations/1` validates and publishes debugger flags.
// Port of erts/emulator/beam/erl_debugger.c:70-112, OTP-29.1.1.
pub(crate) extern "C" fn erl_debugger_toggle_instrumentations_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    if let Some(result) = undef_without_debugger(c_p) {
        return crate::native_hooks::from_raw(result);
    }
    let [toggles] = crate::bif_table::bif_args::<1>(reg);
    let p = &mut crate::CP::bif_p(c_p);
    crate::native_hooks::from_raw(toggle_instrumentations(p, toggles).word())
}

/// `erl_debugger:register/1` records the debugger process for this node.
// Port of erts/emulator/beam/erl_debugger.c:126-160, OTP-29.1.1.
pub(crate) extern "C" fn erl_debugger_register_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    if let Some(result) = undef_without_debugger(c_p) {
        return crate::native_hooks::from_raw(result);
    }
    let [pid] = crate::bif_table::bif_args::<1>(reg);
    let p = &mut crate::CP::bif_p(c_p);
    crate::native_hooks::from_raw(register(p, pid).word())
}

/// `erl_debugger:unregister/2` clears a matching debugger registration.
// Port of erts/emulator/beam/erl_debugger.c:163-188, OTP-29.1.1.
pub(crate) extern "C" fn erl_debugger_unregister_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    if let Some(result) = undef_without_debugger(c_p) {
        return crate::native_hooks::from_raw(result);
    }
    let [pid, session] = crate::bif_table::bif_args::<2>(reg);
    let p = &mut crate::CP::bif_p(c_p);
    crate::native_hooks::from_raw(unregister(p, pid, session).word())
}

/// `erl_debugger:whereis/0` returns the registered debugger process.
// Port of erts/emulator/beam/erl_debugger.c:191-204, OTP-29.1.1.
pub(crate) extern "C" fn erl_debugger_whereis_0(
    c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    if let Some(result) = undef_without_debugger(c_p) {
        return crate::native_hooks::from_raw(result);
    }
    crate::native_hooks::from_raw(whereis().word())
}

/// `erl_debugger:breakpoint/3` changes one source line's breakpoint state.
// Port of erts/emulator/beam/erl_debugger.c:318-403, OTP-29.1.1.
pub(crate) extern "C" fn erl_debugger_breakpoint_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    if let Some(result) = undef_without_debugger(c_p) {
        return crate::native_hooks::from_raw(result);
    }
    let p = &mut crate::CP::bif_p(c_p);
    let [module, line, enable] = crate::bif_table::bif_args::<3>(reg);
    crate::native_hooks::from_raw(breakpoint(p, module, line, enable).word())
}

/// `erl_debugger:breakpoints/1` reports all source breakpoints in a module.
// Port of erts/emulator/beam/erl_debugger.c:447-555, OTP-29.1.1.
pub(crate) extern "C" fn erl_debugger_breakpoints_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    if let Some(result) = undef_without_debugger(c_p) {
        return crate::native_hooks::from_raw(result);
    }
    let [module] = crate::bif_table::bif_args::<1>(reg);
    let p = &mut crate::CP::bif_p(c_p);
    crate::native_hooks::from_raw(breakpoints(p, module, None).word())
}

/// `erl_debugger:breakpoints/3` reports source breakpoints in one function.
// Port of erts/emulator/beam/erl_debugger.c:508-555, OTP-29.1.1.
pub(crate) extern "C" fn erl_debugger_breakpoints_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    if let Some(result) = undef_without_debugger(c_p) {
        return crate::native_hooks::from_raw(result);
    }
    let [module, function, arity] = crate::bif_table::bif_args::<3>(reg);
    let p = &mut crate::CP::bif_p(c_p);
    crate::native_hooks::from_raw(breakpoints(p, module, Some((function, arity))).word())
}

/// `erl_debugger:stack_frames/2` inspects a suspended process stack.
// Port of erts/emulator/beam/erl_debugger.c:625-714, OTP-29.1.1.
pub(crate) extern "C" fn erl_debugger_stack_frames_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    if let Some(result) = undef_without_debugger(c_p) {
        return crate::native_hooks::from_raw(result);
    }
    let [pid, max_size] = crate::bif_table::bif_args::<2>(reg);
    let p = &mut crate::CP::bif_p(c_p);
    crate::native_hooks::from_raw(stack_frames(p, pid, max_size).word())
}

/// `erl_debugger:peek_stack_frame_slot/4` reads one slot from a suspended frame.
// Port of erts/emulator/beam/erl_debugger.c:716-804, OTP-29.1.1.
pub(crate) extern "C" fn erl_debugger_peek_stack_frame_slot_4(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    if let Some(result) = undef_without_debugger(c_p) {
        return crate::native_hooks::from_raw(result);
    }
    let [pid, frame, slot, max_size] = crate::bif_table::bif_args::<4>(reg);
    let p = &mut crate::CP::bif_p(c_p);
    crate::native_hooks::from_raw(peek_stack_frame_slot(p, pid, frame, slot, max_size).word())
}

/// `erl_debugger:xregs_count/1` reports the live X register count of a suspended process.
// Port of erts/emulator/beam/erl_debugger.c:807-831, OTP-29.1.1.
pub(crate) extern "C" fn erl_debugger_xregs_count_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    if let Some(result) = undef_without_debugger(c_p) {
        return crate::native_hooks::from_raw(result);
    }
    let [pid] = crate::bif_table::bif_args::<1>(reg);
    let p = &mut crate::CP::bif_p(c_p);
    crate::native_hooks::from_raw(xregs_count(p, pid).word())
}

/// `erl_debugger:peek_xreg/3` reads one X register from a suspended process.
// Port of erts/emulator/beam/erl_debugger.c:833-900, OTP-29.1.1.
pub(crate) extern "C" fn erl_debugger_peek_xreg_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    if let Some(result) = undef_without_debugger(c_p) {
        return crate::native_hooks::from_raw(result);
    }
    let [pid, register, max_size] = crate::bif_table::bif_args::<3>(reg);
    let p = &mut crate::CP::bif_p(c_p);
    crate::native_hooks::from_raw(peek_xreg(p, pid, register, max_size).word())
}

/// `erts_internal:notify_breakpoint_hit/3` sends an event to the registered debugger.
// Port of erts/emulator/beam/erl_debugger.c:418-444, OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_notify_breakpoint_hit_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    if let Some(result) = undef_without_debugger(c_p) {
        return crate::native_hooks::from_raw(result);
    }
    let p = &mut crate::CP::bif_p(c_p);
    let [mfa, line, resume] = crate::bif_table::bif_args::<3>(reg);
    crate::native_hooks::from_raw(notify_breakpoint_hit(p, mfa, line, resume).word())
}

/// `erts_debug:breakpoint/2` updates debug breakpoints over all loaded functions.
// Port of erts/emulator/beam/beam_debug.c:269-335, OTP-29.1.1.
pub(crate) extern "C" fn erts_debug_breakpoint_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [pattern, enable] = crate::bif_table::bif_args::<2>(reg);
    crate::native_hooks::from_raw(debug_breakpoint(p, pattern, enable).word())
}

fn bool_term(value: bool) -> Term {
    Term::atom(if value { atoms::TRUE } else { atoms::FALSE })
}

// Port of erts/emulator/beam/erl_debugger.c:69-79 (erl_debugger_instrumentations_0), OTP-29.1.1.
fn instrumentation_map(p: &mut crate::CP<'_>) -> Term {
    let key = crate::atom_cache::put("line_breakpoint");
    let value = bool_term(crate::trace_bp::line_breakpoints_instrumented());
    TermBuilder::new(p.heap_mut()).map1(key, value)
}

// Port of erts/emulator/beam/erl_debugger.c:81-123 (erl_debugger_toggle_instrumentations_1),
// OTP-29.1.1.
fn toggle_instrumentations(p: &mut crate::CP<'_>, toggles: Term) -> Term {
    let _held = raw::debugger_rwlock();
    let mut line_breakpoints = crate::trace_bp::line_breakpoints_instrumented();
    let Ok(map_size) = arinsal_maps::size(toggles) else {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    };
    let mut count_ok = 0usize;
    let key = crate::atom_cache::put("line_breakpoint");
    if let Ok(Some(value)) = arinsal_maps::get(toggles, key) {
        if value == Term::atom(atoms::TRUE) {
            line_breakpoints = true;
        } else if value == Term::atom(atoms::FALSE) {
            line_breakpoints = false;
        } else {
            return erts_bif_prep_error(p, exc::EXC_BADARG);
        }
        count_ok += 1;
    }
    if count_ok != map_size {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    }
    crate::trace_bp::set_line_breakpoint_instrumentation(line_breakpoints);
    Term::atom(atoms::OK)
}

// Port of erts/emulator/beam/erl_debugger.c:126-160 (erl_debugger_register_1), OTP-29.1.1.
fn register(p: &mut crate::CP<'_>, term: Term) -> Term {
    let Some(pid) = Pid::from_term(term) else {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    };
    let held = raw::debugger_rwlock();
    let (result_tag, result_val) = if raw::debugger_pid().is_some_and(|old_pid| {
        crate::erl_process::erts_scheduler_if_started()
            .is_some_and(|scheduler| scheduler.erts_proc_lookup(old_pid))
    }) {
        (
            Term::atom(atoms::ERROR),
            crate::atom_cache::put("already_exists"),
        )
    } else {
        raw::set_debugger_pid(&held, Some(pid));
        let session = raw::advance_debugger_ref(&held);
        (Term::atom(atoms::OK), Term::make_small(i64::from(session)))
    };
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    TermBuilder::new(&mut heap).tuple2(result_tag, result_val)
}

// Port of erts/emulator/beam/erl_debugger.c:163-188, OTP-29.1.1.
fn unregister(p: &mut crate::CP<'_>, term: Term, session: Term) -> Term {
    let (Some(pid), Some(session)) = (Pid::from_term(term), session.as_small()) else {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    };
    let session = session as u64;
    let held = raw::debugger_rwlock();
    if raw::debugger_pid() == Some(pid) {
        if u64::from(raw::debugger_ref()) != session {
            return erts_bif_prep_error(p, exc::EXC_BADARG);
        }
        raw::set_debugger_pid(&held, None);
    }
    Term::atom(arinsal_term::atoms::OK)
}

// Port of erts/emulator/beam/erl_debugger.c:191-204, OTP-29.1.1.
fn whereis() -> Term {
    if let Some(pid) = raw::debugger_pid()
        && crate::erl_process::erts_scheduler_if_started()
            .is_some_and(|scheduler| scheduler.erts_proc_lookup(pid))
    {
        return Term::from(pid);
    }
    Term::atom(arinsal_term::atoms::UNDEFINED)
}

/// Port of erts/emulator/beam/erl_debugger.c:256-274 (`finish_line_bp`).
struct FinishLineBpInner {
    /// `finish_line_bp.process`.
    process: Option<crate::ProcRef>,
    instance: Option<&'static ModuleInstance>,
    line: u32,
    enable: bool,
    stage: u32,
}

static FINISH_LINE_BP: raw::FinishBpState<FinishLineBpInner> =
    raw::FinishBpState::new(FinishLineBpInner {
        process: None,
        instance: None,
        line: 0,
        enable: false,
        stage: 0,
    });

/// Port of erts/emulator/beam/beam_debug.c:197-204 (`finish_debug_bp`).
struct FinishDebugBpInner {
    /// `finish_debug_bp.process`.
    process: Option<crate::ProcRef>,
    functions: Vec<crate::trace_bp::BpFunction>,
    enabled: bool,
    stage: u32,
}

static FINISH_DEBUG_BP: raw::FinishBpState<FinishDebugBpInner> =
    raw::FinishBpState::new(FinishDebugBpInner {
        process: None,
        functions: Vec::new(),
        enabled: false,
        stage: 0,
    });

fn schedule_barrier(barrier: &ErtsCodeBarrier, finisher: fn(*mut ())) {
    match crate::erl_process::erts_scheduler_if_started() {
        Some(_) => {
            crate::code_ix::erts_schedule_code_barrier(barrier, finisher, std::ptr::null_mut())
        }
        None => finisher(std::ptr::null_mut()),
    }
}

fn yield_return(p: &mut crate::CP<'_>, result: Term) -> Term {
    erts_bif_prep_yield_return(p, result)
}

/// Port of erts/emulator/beam/erl_debugger.c:276-315 (`line_breakpoint_finisher`).
fn line_breakpoint_finisher(_ignored: *mut ()) {
    let (first, kept) = FINISH_LINE_BP.with_pending(|inner| {
        if inner.stage == 0 {
            inner.stage = 1;
            inner
                .instance
                .take()
                .expect("pending line breakpoint module")
                .set_line_breakpoint(inner.line, inner.enable);
            return (true, None);
        }
        (false, inner.process.take())
    });
    if first {
        schedule_barrier(&FINISH_LINE_BP.barrier, line_breakpoint_finisher);
        return;
    }
    crate::code_ix::release_code_mod_permission();
    if let Some(p) = kept {
        crate::suspend::erts_resume_kept(p);
    }
}

/// Port of erts/emulator/beam/beam_debug.c:206-266 (`debug_bp_finisher`).
fn debug_bp_finisher(_ignored: *mut ()) {
    let stage = FINISH_DEBUG_BP.with_pending(|inner| {
        let stage = inner.stage;
        inner.stage += 1;
        match stage {
            0 if inner.enabled => crate::trace_bp::erts_install_breakpoints(&inner.functions),
            0 => crate::trace_bp::erts_commit_staged_bp(),
            1 if inner.enabled => crate::trace_bp::erts_commit_staged_bp(),
            1 => crate::trace_bp::erts_uninstall_breakpoints(&inner.functions),
            2 => crate::trace_bp::erts_consolidate_all_bp_data(&inner.functions, &[]),
            3 => crate::trace_bp::erts_free_breakpoints(),
            _ => {}
        }
        stage
    });
    match stage {
        0..=2 => {
            schedule_barrier(&FINISH_DEBUG_BP.barrier, debug_bp_finisher);
        }
        _ => {
            let kept = FINISH_DEBUG_BP.with_pending(|inner| {
                inner.functions.clear();
                inner.stage = 0;
                inner.enabled = false;
                inner.process.take()
            });
            crate::code_ix::release_code_mod_permission();
            if let Some(p) = kept {
                crate::suspend::erts_resume_kept(p);
            }
        }
    }
}

// Port of erts/emulator/beam/erl_debugger.c:318-403 (erl_debugger_breakpoint_3), OTP-29.1.1.
fn breakpoint(p: &mut crate::CP<'_>, module: Term, line_term: Term, enable: Term) -> Term {
    let trap_args = [module, line_term, enable];
    let Some(module_atom) = module.as_atom() else {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    };
    let Some(line_val) = line_term.as_small() else {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    };
    let line = line_val as i32;
    if line <= 0 {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    }
    let line = line as u32;
    if enable != Term::atom(atoms::TRUE) && enable != Term::atom(atoms::FALSE) {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    }
    let enable = enable == Term::atom(atoms::TRUE);
    if !crate::code_ix::try_seize_code_mod_permission(p.proc_ptr()) {
        return erts_bif_yield_ret(
            p,
            crate::bif_table::BIF_ERL_DEBUGGER_BREAKPOINT_3,
            &trap_args,
        );
    }
    let release_on_error = crate::code_ix::release_code_mod_permission;
    let Some(instance) = crate::module::erts_get_module(&module_atom, erts_active_code_ix())
        .and_then(crate::module::Module::curr)
    else {
        release_on_error();
        return result_error_pair(p, crate::atom_cache::put("badkey"), module);
    };
    let native = instance;
    let code_hdr = native.code_hdr();
    let wanted = ERTS_DEBUGGER_ENABLED | ERTS_DEBUGGER_LINE_BREAKPOINTS;
    if crate::code_ix::raw::code_header_debugger_flags(code_hdr) & wanted != wanted {
        release_on_error();
        return result_error_pair(p, crate::atom_cache::put("unsupported"), module);
    }
    let mut search_next_from = 0;
    let mut found_at_least_once = false;
    let first_target = loop {
        let target =
            crate::beam_ranges::erts_find_next_code_for_line(code_hdr, line, &mut search_next_from);
        found_at_least_once |= target.is_some();
        match target {
            Some(target) if native.erts_is_line_breakpoint_code(target).is_none() => {}
            target => break target,
        }
    };
    if first_target.is_none() {
        release_on_error();
        let error_type = crate::atom_cache::put(if found_at_least_once {
            "unsupported"
        } else {
            "badkey"
        });
        return result_error_pair(p, error_type, line_term);
    }
    FINISH_LINE_BP.with_pending(|inner| {
        inner.process = Some(p.proc_ptr().erts_proc_inc_refc());
        inner.instance = Some(instance);
        inner.line = line;
        inner.enable = enable;
        inner.stage = 0;
    });
    crate::code_ix::erts_schedule_code_barrier(
        &FINISH_LINE_BP.barrier,
        line_breakpoint_finisher,
        std::ptr::null_mut(),
    );
    crate::suspend::suspend_self(p);
    yield_return(p, Term::atom(atoms::OK))
}

// Port of erts/emulator/beam/erl_debugger.c:447-616 (erl_debugger_breakpoints_1,
// erl_debugger_breakpoints_3, build_breakpoints_info_for_fun), OTP-29.1.1.
fn breakpoints(p: &mut crate::CP<'_>, module_term: Term, function: Option<(Term, Term)>) -> Term {
    let Some(module_atom) = module_term.as_atom() else {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    };
    let function = match function {
        Some((func_term, arity_term)) => match (func_term.as_atom(), arity_term.as_small()) {
            (Some(func_atom), Some(arity)) => Some((func_term, func_atom, arity_term, arity)),
            _ => return erts_bif_prep_error(p, exc::EXC_BADARG),
        },
        None => None,
    };
    let Some(instance) = crate::module::erts_get_module(&module_atom, erts_active_code_ix())
        .and_then(crate::module::Module::curr)
    else {
        return if function.is_some() {
            result_error_pair(p, crate::atom_cache::put("badkey"), module_term)
        } else {
            result_error(p, crate::atom_cache::put("badkey"))
        };
    };
    let native = instance;
    let code_hdr = native.code_hdr();
    let num_functions = crate::code_ix::raw::code_header_num_functions(code_hdr);
    let function_of = |fun_idx: usize| {
        let mfa = crate::code_ix::raw::code_header_function_mfa(code_hdr, fun_idx);
        (Term::from_immed_word(mfa.function), mfa.arity as i64)
    };
    if let Some((func_term, _, arity_term, arity)) = function {
        let Some(fun_idx) =
            (0..num_functions).find(|&fun_idx| function_of(fun_idx) == (Some(func_term), arity))
        else {
            let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
            let mut builder = TermBuilder::new(&mut heap);
            let badkey_source = builder.tuple2(func_term, arity_term);
            let reason = builder.tuple2(crate::atom_cache::put("badkey"), badkey_source);
            return builder.tuple2(Term::atom(atoms::ERROR), reason);
        };
        let lines = build_breakpoints_info_for_fun(p, native, fun_idx);
        let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
        return TermBuilder::new(&mut heap).tuple2(Term::atom(atoms::OK), lines);
    }
    let mut functions = Vec::with_capacity(num_functions);
    for fun_idx in 0..num_functions {
        let (name, arity) = function_of(fun_idx);
        let lines = build_breakpoints_info_for_fun(p, native, fun_idx);
        let fun_key = {
            let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
            TermBuilder::new(&mut heap).tuple2(
                name.expect("code header MFA function is an atom"),
                Term::make_small(arity),
            )
        };
        functions.push((fun_key, lines));
    }
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    let mut builder = TermBuilder::new(&mut heap);
    let result = builder
        .flatmap_from_pairs(&functions)
        .expect("breakpoints map fits on process heap");
    builder.tuple2(Term::atom(atoms::OK), result)
}

/// The lines of function `fun_idx` with a line breakpoint site, each with whether it is
/// enabled.
// Port of erts/emulator/beam/erl_debugger.c:570-616 (build_breakpoints_info_for_fun),
// OTP-29.1.1.
fn build_breakpoints_info_for_fun(
    p: &mut crate::CP<'_>,
    native: &crate::module::ModuleInstance,
    fun_idx: usize,
) -> Term {
    let mut fun_lines = BTreeMap::new();
    let lt = crate::code_ix::raw::code_header_line_table(native.code_hdr());
    if lt != 0 {
        let (fun_line_starts, loc_tab_idx) =
            crate::code_ix::raw::line_tab_function_items(lt, fun_idx);
        let next_fun_start = fun_line_starts[fun_line_starts.len() - 1];
        for (fun_line, &start) in fun_line_starts.iter().enumerate() {
            if start >= next_fun_start {
                break;
            }
            let loc = crate::code_ix::raw::line_tab_loc(lt, loc_tab_idx + fun_line);
            if loc == crate::beam_ranges::LINE_INVALID_LOCATION {
                continue;
            }
            let line = crate::beam_ranges::loc_line(loc);
            let Some(enabled) = native.erts_is_line_breakpoint_code(start) else {
                continue;
            };
            let previous = fun_lines.insert(line, enabled);
            debug_assert!(previous.is_none_or(|previous| previous == enabled));
        }
    }
    let pairs: Vec<(Term, Term)> = fun_lines
        .into_iter()
        .map(|(line, enabled)| (Term::make_small(i64::from(line)), bool_term(enabled)))
        .collect();
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    TermBuilder::new(&mut heap)
        .flatmap_from_pairs(&pairs)
        .expect("line breakpoints map fits on process heap")
}

fn result_error(p: &mut crate::CP<'_>, reason: Term) -> Term {
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    TermBuilder::new(&mut heap).tuple2(Term::atom(atoms::ERROR), reason)
}

fn result_error_pair(p: &mut crate::CP<'_>, error_type: Term, error_source: Term) -> Term {
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    let mut builder = TermBuilder::new(&mut heap);
    let inner = builder.tuple2(error_type, error_source);
    builder.tuple2(Term::atom(atoms::ERROR), inner)
}

struct StackFrameSpan {
    address: usize,
    is_return: bool,
    slot_start: usize,
    slot_end: usize,
}

// Port of erts/emulator/beam/erl_debugger.c:754-855 (erl_debugger_stack_frames_2), OTP-29.1.1.
fn stack_frames(p: &mut crate::CP<'_>, pid_term: Term, max_size: Term) -> Term {
    let (Some(pid), Some(max_size)) = (inspect_pid(p.process(), pid_term), nonnegative(max_size))
    else {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    };
    let Some(result) = crate::process::inspect_suspended(pid, |target| {
        let (frames, reached_exit) = collect_stack_frames(target);
        let am_code = crate::atom_cache::put("code");
        let am_slots = crate::atom_cache::put("slots");
        let mut result = Term::NIL;
        let mut frame_no = 0i64;
        if !reached_exit {
            let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
            let mut builder = TermBuilder::new(&mut heap);
            let frame_info_map = builder
                .flatmap_from_pairs(&[(am_code, Term::make_small(1)), (am_slots, Term::NIL)])
                .expect("frame info map fits on process heap");
            let this_frame = builder.tuple3(
                Term::make_small(frame_no),
                crate::atom_cache::put("<terminate process normally>"),
                frame_info_map,
            );
            result = builder.cons(this_frame, result);
            frame_no += 1;
        }
        for frame in frames.iter().rev() {
            let mut slots = Term::NIL;
            for slot_index in (frame.slot_start..frame.slot_end).rev() {
                let word = target
                    .stack_get(slot_index)
                    .expect("stack slot index within frame span");
                let slot_term = build_stack_slot(p, word, max_size);
                let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
                slots = TermBuilder::new(&mut heap).cons(slot_term, slots);
            }
            let info = stack_frame_fun_info(p, frame.address, Some(target), frame.is_return);
            let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
            let mut builder = TermBuilder::new(&mut heap);
            let code_term = builder.int_from_u64(frame.address as u64);
            let frame_info_map = builder
                .flatmap_from_pairs(&[(am_code, code_term), (am_slots, slots)])
                .expect("frame info map fits on process heap");
            let this_frame = builder.tuple3(Term::make_small(frame_no), info, frame_info_map);
            result = builder.cons(this_frame, result);
            frame_no += 1;
        }
        result
    }) else {
        return Term::atom(atoms::RUNNING);
    };
    result
}

// Port of erts/emulator/beam/erl_debugger.c:858-949 (erl_debugger_peek_stack_frame_slot_4),
// OTP-29.1.1.
fn peek_stack_frame_slot(
    p: &mut crate::CP<'_>,
    pid_term: Term,
    frame_term: Term,
    slot_term: Term,
    max_size_term: Term,
) -> Term {
    let (Some(pid), Some(frame), Some(slot), Some(max_size)) = (
        inspect_pid(p.process(), pid_term),
        nonnegative(frame_term),
        nonnegative(slot_term),
        nonnegative(max_size_term),
    ) else {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    };
    let Some(result) = crate::process::inspect_suspended(pid, |target| {
        let (frames, reached_exit) = collect_stack_frames(target);
        let total = frames.len() + usize::from(!reached_exit);
        if frame >= total || (!reached_exit && frame == 0) {
            return Term::atom(atoms::UNDEFINED);
        }
        let span = &frames[total - 1 - frame];
        if slot >= span.slot_end - span.slot_start {
            return Term::atom(atoms::UNDEFINED);
        }
        let word = target
            .stack_get(span.slot_start + slot)
            .expect("stack slot index within frame span");
        build_stack_slot(p, word, max_size)
    }) else {
        return Term::atom(atoms::RUNNING);
    };
    result
}

// Port of erts/emulator/beam/erl_debugger.c:951-973 (erl_debugger_xregs_count_1), OTP-29.1.1.
fn xregs_count(p: &mut crate::CP<'_>, pid_term: Term) -> Term {
    let Some(pid) = inspect_pid(p.process(), pid_term) else {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    };
    let Some(count) = crate::process::inspect_suspended(pid, crate::process::switched_out_live)
    else {
        return Term::atom(atoms::RUNNING);
    };
    Term::small(count as i64).unwrap_or_else(|| erts_bif_prep_error(p, exc::EXC_BADARG))
}

// Port of erts/emulator/beam/erl_debugger.c:975-1023 (erl_debugger_peek_xreg_3), OTP-29.1.1.
fn peek_xreg(
    p: &mut crate::CP<'_>,
    pid_term: Term,
    register_term: Term,
    max_size_term: Term,
) -> Term {
    let (Some(pid), Some(register), Some(max_size)) = (
        inspect_pid(p.process(), pid_term),
        nonnegative(register_term),
        nonnegative(max_size_term),
    ) else {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    };
    let Some(result) = crate::process::inspect_suspended(pid, |target| {
        if register >= crate::process::switched_out_live(target) {
            Term::atom(atoms::UNDEFINED)
        } else {
            make_value_or_too_large_tuple(p, target.arg_reg()[register], max_size)
        }
    }) else {
        return Term::atom(atoms::RUNNING);
    };
    result
}

fn inspect_pid(process: &Process, term: Term) -> Option<Pid> {
    let pid = Pid::from_term(term)?;
    let self_pid = process
        .heap
        .abi
        .common
        .id
        .load(std::sync::atomic::Ordering::Relaxed);
    if term.tagged_word() == self_pid {
        return None;
    }
    Some(pid)
}

fn nonnegative(term: Term) -> Option<usize> {
    let value = term.as_small()? as i32;
    usize::try_from(value).ok()
}

fn collect_stack_frames(process: &Process) -> (Vec<StackFrameSpan>, bool) {
    let mut frames = Vec::new();
    // erts `c_p->i`.
    let mut current = process.native_pc().unwrap_or(0);
    // Only the top frame, the current pc, is not a return address.
    let mut current_is_return = false;
    let mut slot_start = 0usize;
    let mut slot_end = 0usize;
    let mut stack_index = 0usize;
    // The bottom frame's return address is `beam_normal_exit` (erl_create_process).
    let mut reached_exit = false;
    while let Some(word) = process.stack_get(stack_index) {
        stack_index += 1;
        let mut raw = word.tagged_word() as usize;
        if arinsal_term::is_cp(raw as u64) {
            // Under FP_RA, the first CP word is the saved frame pointer and the return address
            // follows immediately at `stack_index`.
            if arinsal_term::erts_frame_layout() == arinsal_term::ErtsFrameLayout::FpRa {
                let Some(ra) = process.stack_get(stack_index) else {
                    break;
                };
                stack_index += 1;
                raw = ra.tagged_word() as usize;
            }
            let normal_exit = raw == crate::beam_jit_main::beam_normal_exit().addr();
            reached_exit |= normal_exit;
            frames.push(StackFrameSpan {
                address: current,
                is_return: current_is_return,
                slot_start,
                slot_end,
            });
            slot_start = stack_index;
            slot_end = stack_index;
            current = raw;
            current_is_return = true;
            continue;
        }
        slot_end = stack_index;
    }
    frames.push(StackFrameSpan {
        address: current,
        is_return: current_is_return,
        slot_start,
        slot_end,
    });
    (frames, reached_exit)
}

fn build_stack_slot(p: &mut crate::CP<'_>, word: Term, max_size: usize) -> Term {
    if let Some(handler) = crate::stacktrace::native_catch_address(word) {
        make_catch_tuple(p, handler)
    } else {
        make_value_or_too_large_tuple(p, word, max_size)
    }
}

/// Function info of a native pc; a return address is moved back into its call instruction.
// Port of erts/emulator/beam/erl_debugger.c:660-716 (stack_frame_fun_info), OTP-29.1.1.
fn stack_frame_fun_info(
    p: &mut crate::CP<'_>,
    address: usize,
    rp: Option<&Process>,
    is_return_address: bool,
) -> Term {
    if !is_return_address
        && address == crate::beam_jit_main::beam_run_process().addr()
        && let Some(target) = rp
    {
        let mut fi = std::mem::MaybeUninit::uninit();
        let current = target.heap.abi.current.cast::<arinsal_term::ErtsCodeMfa>();
        return fun_info_term(
            p,
            crate::beam_ranges::erts_set_current_function(&mut fi, current),
        );
    }
    if address == crate::beam_jit_main::beam_normal_exit().addr() {
        // Port of erts/emulator/beam/erl_process.c:14938-14953
        // (erts_internal_fun_description_from_pc), OTP-29.1.1.
        return crate::atom_cache::put("<terminate process normally>");
    }
    if is_return_address && address == crate::beam_jit_main::beam_i_line_breakpoint_cleanup().addr()
    {
        // Port of erts/emulator/beam/erl_process.c:14945-14946, OTP-29.1.1.
        return crate::atom_cache::put("<breakpoint>");
    }
    let lookup = if is_return_address {
        address.wrapping_sub(1)
    } else {
        address
    };
    let mut fi = std::mem::MaybeUninit::uninit();
    fun_info_term(
        p,
        crate::beam_ranges::erts_lookup_function_info(&mut fi, lookup, true),
    )
}

/// The `function`/`line` map of `fi`, or the description of a pc of no function.
// Port of erts/emulator/beam/erl_debugger.c:697-716 (stack_frame_fun_info), OTP-29.1.1.
fn fun_info_term(p: &mut crate::CP<'_>, fi: &crate::beam_ranges::FunctionInfo) -> Term {
    if !fi.present() {
        return crate::atom_cache::put("unknown function");
    }
    let mfa = fi.mfa();
    let module = Term::from_immed_word(mfa.module).expect("mfa module atom");
    let function = Term::from_immed_word(mfa.function).expect("mfa function atom");
    let arity = Term::make_small(mfa.arity as i64);
    let line = if fi.loc() == crate::beam_ranges::LINE_INVALID_LOCATION {
        Term::atom(atoms::UNDEFINED)
    } else {
        Term::make_small(i64::from(crate::beam_ranges::loc_line(fi.loc())))
    };
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    let mut builder = TermBuilder::new(&mut heap);
    let mfa_tuple = builder.tuple3(module, function, arity);
    builder
        .flatmap_from_pairs(&[
            (crate::atom_cache::put("function"), mfa_tuple),
            (crate::atom_cache::put("line"), line),
        ])
        .expect("fun_info map fits on process heap")
}

// Port of erts/emulator/beam/erl_debugger.c:718-731 (make_value_or_too_large_tuple), OTP-29.1.1.
fn make_value_or_too_large_tuple(p: &mut crate::CP<'_>, val: Term, max_size: usize) -> Term {
    let size = size_object(val);
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    let mut builder = TermBuilder::new(&mut heap);
    if size <= max_size {
        let copy = if size == 0 {
            val
        } else {
            builder.copy_struct(val, size)
        };
        builder.tuple2(crate::atom_cache::put("value"), copy)
    } else {
        let size_term = builder.int_from_u64(size as u64);
        builder.tuple2(crate::atom_cache::put("too_large"), size_term)
    }
}

// Port of erts/emulator/beam/erl_debugger.c:733-743 (make_catch_tuple), OTP-29.1.1.
fn make_catch_tuple(p: &mut crate::CP<'_>, catch_addr: usize) -> Term {
    let info = stack_frame_fun_info(p, catch_addr, None, false);
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    TermBuilder::new(&mut heap).tuple2(crate::atom_cache::put("catch"), info)
}

// Port of erts/emulator/beam/erl_debugger.c:418-444 (erts_internal_notify_breakpoint_hit_3),
// OTP-29.1.1.
fn notify_breakpoint_hit(p: &mut crate::CP<'_>, mfa: Term, line: Term, resume: Term) -> Term {
    if !crate::trace_bp::debugger_supported() {
        return erts_bif_prep_error(p, exc::EXC_UNDEF);
    }
    if arinsal_term::erl_term::tuple_arity(mfa) != Some(3) {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    }
    let (Some(m), Some(f), Some(a)) = (
        arinsal_term::erl_term::tuple_element(mfa, 0),
        arinsal_term::erl_term::tuple_element(mfa, 1),
        arinsal_term::erl_term::tuple_element(mfa, 2),
    ) else {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    };
    if m.as_atom().is_none() || f.as_atom().is_none() || a.as_small().is_none() {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    }
    if !matches!(resume.classify(), TermKind::Fun)
        || crate::raw::beam_common_ffi::fun_ref(resume)
            .is_none_or(|_| resume.fun_arity() != Some(0))
        || line.as_small().is_none()
    {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    }
    let caller = p
        .process()
        .self_pid()
        .expect("a debugger BIF runs on a process");
    if raw::debugger_pid() == Some(caller) {
        return Term::atom(atoms::ABORT);
    }
    let Some(pid) = caller.to_term() else {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    };
    let bp_event = {
        let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
        TermBuilder::new(&mut heap).tuple5(
            crate::atom_cache::put("breakpoint"),
            pid,
            mfa,
            line,
            resume,
        )
    };
    if !erts_send_debugger_event(p, bp_event) {
        return Term::atom(atoms::NOPROC);
    }
    Term::atom(atoms::OK)
}

// Port of erts/emulator/beam/erl_debugger.c:210-255 (erts_send_debugger_event), OTP-29.1.1.
fn erts_send_debugger_event(p: &mut crate::CP<'_>, event: Term) -> bool {
    let _held = raw::debugger_rlock();
    let Some(debugger) = raw::debugger_pid() else {
        return false;
    };
    let scheduler = crate::erl_process::erts_scheduler();
    let Some(debugger_proc) = scheduler.erts_proc_lookup_ref(debugger) else {
        return false;
    };
    let debugger_term = Term::from(debugger);
    let current = (p.process().self_pid() == Some(debugger)).then(|| p.as_non_null().as_ptr());
    let event_sz = size_object(event);
    let debugger_ref = Term::make_small(i64::from(raw::debugger_ref()));
    let am_debugger_event = crate::atom_cache::put("debugger_event");
    crate::process::Message::alloc_message_heap(
        &debugger_proc,
        current,
        debugger_term,
        4 + event_sz,
        |hp| {
            let mut builder = TermBuilder::new(hp);
            let event_copy = if event_sz == 0 {
                event
            } else {
                builder.copy_struct(event, event_sz)
            };
            builder.tuple3(am_debugger_event, debugger_ref, event_copy)
        },
        |mut node, locks| {
            // erts_send_debugger_event sets ERL_MESSAGE_TOKEN(mp) = am_undefined.
            node.message_words_mut()
                .set_token(Term::atom(atoms::UNDEFINED));
            scheduler.erts_queue_message(&debugger_proc, locks, node);
        },
    );
    true
}

// Port of erts/emulator/beam/beam_debug.c:269-335, OTP-29.1.1.
fn debug_breakpoint(p: &mut crate::CP<'_>, pattern: Term, enable: Term) -> Term {
    let trap_args = [pattern, enable];
    if enable != Term::atom(atoms::TRUE) && enable != Term::atom(atoms::FALSE) {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    }
    let Some((mfa, specified)) = crate::trace_bp::get_bp_mfa(pattern) else {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    };
    if !crate::code_ix::try_seize_code_mod_permission(p.proc_ptr()) {
        return erts_bif_yield_ret(p, crate::bif_table::BIF_ERTS_DEBUG_BREAKPOINT_2, &trap_args);
    }
    let functions = crate::trace_bp::erts_bp_match_functions(&mfa, specified, true);
    let matches = functions.len();
    let enabled = enable == Term::atom(atoms::TRUE);
    crate::trace_bp::stage_debug_breakpoints(&functions, enabled);
    let Some(result) = Term::small(matches as i64) else {
        crate::code_ix::release_code_mod_permission();
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    };
    FINISH_DEBUG_BP.with_pending(|inner| {
        inner.process = Some(p.proc_ptr().erts_proc_inc_refc());
        inner.functions = functions;
        inner.enabled = enabled;
        inner.stage = 0;
    });
    crate::code_ix::erts_schedule_code_barrier(
        &FINISH_DEBUG_BP.barrier,
        debug_bp_finisher,
        std::ptr::null_mut(),
    );
    crate::suspend::suspend_self(p);
    yield_return(p, result)
}
