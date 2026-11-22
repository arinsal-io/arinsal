//! OTP debugger BIFs and debugger event delivery.

use crate::code_ix::{ErtsCodeBarrier, code_tables, erts_active_code_ix};
use crate::process::Runtime;
use crate::{Process, VmError};
use arinsal_etf::OwnedTerm as O;
use arinsal_sched::{Pid, RunCtx};
use arinsal_term::{Term, TermKind, from_owned, global_atoms, size_object, to_owned};
use std::collections::BTreeMap;
use std::sync::Mutex;

use arinsal_beamasm::ProcessHeader;

fn undef_without_debugger(c_p: *mut ProcessHeader) -> Option<u64> {
    (!crate::trace_bp::debugger_supported())
        .then(|| crate::natives::bif::bif_error(c_p, arinsal_term::exc::EXC_UNDEF))
}

/// `erl_debugger:supported/0` reads the debugger build capability.
// Port of erts/emulator/beam/erl_debugger.c:63-67, OTP-29.1.1.
pub(crate) extern "C" fn erl_debugger_supported_0(
    c_p: *mut ProcessHeader,
    _reg: *mut u64,
    i: u64,
) -> u64 {
    let Some(_process) = crate::native_hooks::enter_runtime(c_p) else {
        return 0;
    };
    let result = Ok(Term::atom(if crate::trace_bp::debugger_supported() {
        arinsal_term::atoms::TRUE
    } else {
        arinsal_term::atoms::FALSE
    }));
    crate::natives::bif::bif_ret(c_p, i, result)
}

/// `erl_debugger:instrumentations/0` returns the supported instrumentation flags.
// Port of erts/emulator/beam/erl_debugger.c:69-99, OTP-29.1.1.
pub(crate) extern "C" fn erl_debugger_instrumentations_0(
    c_p: *mut ProcessHeader,
    _reg: *mut u64,
    i: u64,
) -> u64 {
    if let Some(result) = undef_without_debugger(c_p) {
        return result;
    }
    let Some(process) = crate::native_hooks::enter_runtime(c_p) else {
        return 0;
    };
    let result = instrumentation_map(process);
    crate::natives::bif::bif_ret(c_p, i, result)
}

/// `erl_debugger:toggle_instrumentations/1` validates and publishes debugger flags.
// Port of erts/emulator/beam/erl_debugger.c:70-112, OTP-29.1.1.
pub(crate) extern "C" fn erl_debugger_toggle_instrumentations_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    if let Some(result) = undef_without_debugger(c_p) {
        return result;
    }
    let [toggles] = crate::bif_table::bif_args::<1>(reg);
    let Some(process) = crate::native_hooks::enter_runtime(c_p) else {
        return 0;
    };
    let result = toggle_instrumentations(process, toggles);
    crate::natives::bif::bif_ret(c_p, i, result)
}

/// `erl_debugger:register/1` records the debugger process for this node.
// Port of erts/emulator/beam/erl_debugger.c:126-160, OTP-29.1.1.
pub(crate) extern "C" fn erl_debugger_register_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    if let Some(result) = undef_without_debugger(c_p) {
        return result;
    }
    let [pid] = crate::bif_table::bif_args::<1>(reg);
    let Some(process) = crate::native_hooks::enter_runtime(c_p) else {
        return 0;
    };
    let result = register(process, pid);
    crate::natives::bif::bif_ret(c_p, i, result)
}

/// `erl_debugger:unregister/2` clears a matching debugger registration.
// Port of erts/emulator/beam/erl_debugger.c:163-188, OTP-29.1.1.
pub(crate) extern "C" fn erl_debugger_unregister_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    if let Some(result) = undef_without_debugger(c_p) {
        return result;
    }
    let [pid, session] = crate::bif_table::bif_args::<2>(reg);
    let Some(process) = crate::native_hooks::enter_runtime(c_p) else {
        return 0;
    };
    let result = unregister(process, pid, session);
    crate::natives::bif::bif_ret(c_p, i, result)
}

/// `erl_debugger:whereis/0` returns the registered debugger process.
// Port of erts/emulator/beam/erl_debugger.c:191-204, OTP-29.1.1.
pub(crate) extern "C" fn erl_debugger_whereis_0(
    c_p: *mut ProcessHeader,
    _reg: *mut u64,
    i: u64,
) -> u64 {
    if let Some(result) = undef_without_debugger(c_p) {
        return result;
    }
    let Some(process) = crate::native_hooks::enter_runtime(c_p) else {
        return 0;
    };
    let result = whereis(process);
    crate::natives::bif::bif_ret(c_p, i, result)
}

/// `erl_debugger:breakpoint/3` changes one source line's breakpoint state.
// Port of erts/emulator/beam/erl_debugger.c:318-403, OTP-29.1.1.
pub(crate) extern "C" fn erl_debugger_breakpoint_3(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    if let Some(result) = undef_without_debugger(c_p) {
        return result;
    }
    crate::natives::bif::bif_sched::<3>(c_p, reg, i, |_vm, process, ctx, args| {
        breakpoint(process, ctx, args[0], args[1], args[2])
    })
}

/// `erl_debugger:breakpoints/1` reports all source breakpoints in a module.
// Port of erts/emulator/beam/erl_debugger.c:447-555, OTP-29.1.1.
pub(crate) extern "C" fn erl_debugger_breakpoints_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    if let Some(result) = undef_without_debugger(c_p) {
        return result;
    }
    let [module] = crate::bif_table::bif_args::<1>(reg);
    let Some(process) = crate::native_hooks::enter_runtime(c_p) else {
        return 0;
    };
    let result = breakpoints(process, module, None);
    crate::natives::bif::bif_ret(c_p, i, result)
}

/// `erl_debugger:breakpoints/3` reports source breakpoints in one function.
// Port of erts/emulator/beam/erl_debugger.c:508-555, OTP-29.1.1.
pub(crate) extern "C" fn erl_debugger_breakpoints_3(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    if let Some(result) = undef_without_debugger(c_p) {
        return result;
    }
    let [module, function, arity] = crate::bif_table::bif_args::<3>(reg);
    let Some(process) = crate::native_hooks::enter_runtime(c_p) else {
        return 0;
    };
    let result = breakpoints(process, module, Some((function, arity)));
    crate::natives::bif::bif_ret(c_p, i, result)
}

/// `erl_debugger:stack_frames/2` inspects a suspended process stack.
// Port of erts/emulator/beam/erl_debugger.c:625-714, OTP-29.1.1.
pub(crate) extern "C" fn erl_debugger_stack_frames_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    if let Some(result) = undef_without_debugger(c_p) {
        return result;
    }
    let [pid, max_size] = crate::bif_table::bif_args::<2>(reg);
    let Some(process) = crate::native_hooks::enter_runtime(c_p) else {
        return 0;
    };
    let result = stack_frames(process, pid, max_size);
    crate::natives::bif::bif_ret(c_p, i, result)
}

/// `erl_debugger:peek_stack_frame_slot/4` reads one slot from a suspended frame.
// Port of erts/emulator/beam/erl_debugger.c:716-804, OTP-29.1.1.
pub(crate) extern "C" fn erl_debugger_peek_stack_frame_slot_4(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    if let Some(result) = undef_without_debugger(c_p) {
        return result;
    }
    let args = crate::bif_table::bif_args::<4>(reg);
    let Some(process) = crate::native_hooks::enter_runtime(c_p) else {
        return 0;
    };
    let result = peek_stack_frame_slot(process, args[0], args[1], args[2], args[3]);
    crate::natives::bif::bif_ret(c_p, i, result)
}

/// `erl_debugger:xregs_count/1` reports the live X register count of a suspended process.
// Port of erts/emulator/beam/erl_debugger.c:807-831, OTP-29.1.1.
pub(crate) extern "C" fn erl_debugger_xregs_count_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    if let Some(result) = undef_without_debugger(c_p) {
        return result;
    }
    let [pid] = crate::bif_table::bif_args::<1>(reg);
    let Some(process) = crate::native_hooks::enter_runtime(c_p) else {
        return 0;
    };
    let result = xregs_count(process, pid);
    crate::natives::bif::bif_ret(c_p, i, result)
}

/// `erl_debugger:peek_xreg/3` reads one X register from a suspended process.
// Port of erts/emulator/beam/erl_debugger.c:833-900, OTP-29.1.1.
pub(crate) extern "C" fn erl_debugger_peek_xreg_3(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    if let Some(result) = undef_without_debugger(c_p) {
        return result;
    }
    let [pid, register, max_size] = crate::bif_table::bif_args::<3>(reg);
    let Some(process) = crate::native_hooks::enter_runtime(c_p) else {
        return 0;
    };
    let result = peek_xreg(process, pid, register, max_size);
    crate::natives::bif::bif_ret(c_p, i, result)
}

/// `erts_internal:notify_breakpoint_hit/3` sends an event to the registered debugger.
// Port of erts/emulator/beam/erl_debugger.c:418-444, OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_notify_breakpoint_hit_3(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    if let Some(result) = undef_without_debugger(c_p) {
        return result;
    }
    crate::natives::bif::bif_sched::<3>(c_p, reg, i, |_vm, process, ctx, args| {
        notify_breakpoint_hit(process, ctx, args[0], args[1], args[2])
    })
}

/// `erts_debug:breakpoint/2` updates debug breakpoints over all loaded functions.
// Port of erts/emulator/beam/beam_debug.c:269-335, OTP-29.1.1.
pub(crate) extern "C" fn erts_debug_breakpoint_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_sched::<2>(c_p, reg, i, |_vm, process, ctx, args| {
        debug_breakpoint(process, ctx, args[0], args[1])
    })
}

fn badarg() -> VmError {
    VmError::Trap(crate::exceptions::Trap::error(Term::atom(
        arinsal_term::atoms::BADARG,
    )))
}

fn undef() -> VmError {
    VmError::Trap(crate::exceptions::Trap::error(Term::atom(
        arinsal_term::atoms::UNDEF,
    )))
}

fn integer(value: usize) -> O {
    if let Ok(value) = i64::try_from(value) {
        O::Int(value)
    } else {
        O::BigInt(num_bigint::BigInt::from(value))
    }
}

fn from_owned_term(process: &mut Process, value: &O) -> Result<Term, VmError> {
    from_owned(
        value,
        &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
    )
    .map_err(|_| {
        VmError::Trap(crate::exceptions::Trap::error(Term::atom(
            arinsal_term::atoms::SYSTEM_LIMIT,
        )))
    })
}

fn bool_term(value: bool) -> O {
    O::Atom(if value { "true" } else { "false" }.into())
}

// Port of erts/emulator/beam/erl_debugger.c:87-99, OTP-29.1.1.
fn instrumentation_map(process: &mut Process) -> Result<Term, VmError> {
    let value = O::Map(vec![(
        O::Atom("line_breakpoint".into()),
        bool_term(crate::trace_bp::line_breakpoints_instrumented()),
    )]);
    from_owned_term(process, &value)
}

// Port of erts/emulator/beam/erl_debugger.c:70-112, OTP-29.1.1.
fn toggle_instrumentations(_process: &mut Process, toggles: Term) -> Result<Term, VmError> {
    let owned = to_owned(toggles).map_err(|_| badarg())?;
    let O::Map(entries) = &owned else {
        return Err(badarg());
    };
    let mut line_breakpoints = crate::trace_bp::line_breakpoints_instrumented();
    for (key, value) in entries {
        let (O::Atom(key), O::Atom(value)) = (key, value) else {
            return Err(badarg());
        };
        if key != "line_breakpoint" || (value != "true" && value != "false") {
            return Err(badarg());
        }
        line_breakpoints = value == "true";
    }
    crate::trace_bp::set_line_breakpoint_instrumentation(line_breakpoints);
    Ok(Term::atom(arinsal_term::atoms::OK))
}

// Port of erts/emulator/beam/erl_debugger.c:126-160, OTP-29.1.1.
fn register(process: &mut Process, term: Term) -> Result<Term, VmError> {
    let pid = Pid::from_term(term).ok_or_else(badarg)?;
    match crate::trace_bp::register_debugger(process, pid) {
        Ok(session) => from_owned_term(
            process,
            &O::Tuple(vec![O::Atom("ok".into()), O::Int(session as i64)]),
        ),
        Err(()) => from_owned_term(
            process,
            &O::Tuple(vec![
                O::Atom("error".into()),
                O::Atom("already_exists".into()),
            ]),
        ),
    }
}

// Port of erts/emulator/beam/erl_debugger.c:163-188, OTP-29.1.1.
fn unregister(process: &Process, term: Term, session: Term) -> Result<Term, VmError> {
    let pid = Pid::from_term(term).ok_or_else(badarg)?;
    let session = session.as_small().ok_or_else(badarg)? as u64;
    crate::trace_bp::unregister_debugger(process, pid, session).map_err(|_| badarg())?;
    Ok(Term::atom(arinsal_term::atoms::OK))
}

// Port of erts/emulator/beam/erl_debugger.c:191-204, OTP-29.1.1.
fn whereis(process: &Process) -> Result<Term, VmError> {
    let Some(registration) = crate::trace_bp::debugger_registration(process) else {
        return Ok(Term::atom(arinsal_term::atoms::UNDEFINED));
    };
    registration.pid.to_term().ok_or_else(badarg)
}

/// Port of erts/emulator/beam/erl_debugger.c:256-274 (`finish_line_bp`).
struct FinishLineBpInner {
    pid: Option<Pid>,
    runtime: Option<&'static Runtime>,
    module_id: usize,
    line: u32,
    enable: bool,
    stage: u32,
}

struct FinishLineBp {
    barrier: ErtsCodeBarrier,
    inner: Mutex<FinishLineBpInner>,
}

static FINISH_LINE_BP: FinishLineBp = FinishLineBp {
    barrier: ErtsCodeBarrier::new(),
    inner: Mutex::new(FinishLineBpInner {
        pid: None,
        runtime: None,
        module_id: 0,
        line: 0,
        enable: false,
        stage: 0,
    }),
};

/// Port of erts/emulator/beam/beam_debug.c:197-204 (`finish_debug_bp`).
struct FinishDebugBpInner {
    pid: Option<Pid>,
    runtime: Option<&'static Runtime>,
    functions: Vec<crate::trace_bp::BpFunction>,
    enabled: bool,
    stage: u32,
}

struct FinishDebugBp {
    barrier: ErtsCodeBarrier,
    inner: Mutex<FinishDebugBpInner>,
}

static FINISH_DEBUG_BP: FinishDebugBp = FinishDebugBp {
    barrier: ErtsCodeBarrier::new(),
    inner: Mutex::new(FinishDebugBpInner {
        pid: None,
        runtime: None,
        functions: Vec::new(),
        enabled: false,
        stage: 0,
    }),
};

fn lock_line_bp() -> std::sync::MutexGuard<'static, FinishLineBpInner> {
    FINISH_LINE_BP
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn lock_debug_bp() -> std::sync::MutexGuard<'static, FinishDebugBpInner> {
    FINISH_DEBUG_BP
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn schedule_barrier(runtime: &'static Runtime, barrier: &ErtsCodeBarrier, finisher: fn(*mut ())) {
    match runtime.scheduler() {
        Ok(scheduler) => crate::code_ix::erts_schedule_code_barrier(
            scheduler,
            barrier,
            finisher,
            std::ptr::null_mut(),
        ),
        Err(_) => finisher(std::ptr::null_mut()),
    }
}

fn yield_return(process: &mut Process, result: Term) -> Result<Term, VmError> {
    Err(crate::natives::code::erts_bif_yield_return(process, result))
}

/// Port of erts/emulator/beam/erl_debugger.c:276-315 (`line_breakpoint_finisher`).
fn line_breakpoint_finisher(_ignored: *mut ()) {
    let mut inner = lock_line_bp();
    if inner.stage == 0 {
        inner.stage = 1;
        crate::beamasm_integration::patch_native_line_breakpoint(
            inner.runtime,
            inner.module_id,
            inner.line,
            inner.enable,
        );
        let runtime = inner.runtime;
        drop(inner);
        if let Some(runtime) = runtime {
            schedule_barrier(runtime, &FINISH_LINE_BP.barrier, line_breakpoint_finisher);
        }
        return;
    }
    let (runtime, pid) = (inner.runtime.take(), inner.pid.take());
    drop(inner);
    if let Some(runtime) = runtime {
        crate::natives::code::release_code_mod_permission(runtime);
        if let Some(pid) = pid {
            crate::natives::code::resume_suspended(runtime, pid);
        }
    }
}

/// Port of erts/emulator/beam/beam_debug.c:206-266 (`debug_bp_finisher`).
fn debug_bp_finisher(_ignored: *mut ()) {
    let (stage, runtime) = {
        let mut inner = lock_debug_bp();
        let stage = inner.stage;
        inner.stage += 1;
        match stage {
            0 if inner.enabled => crate::trace_bp::with_install_view(|| {
                crate::Vm {}.refresh_trace_functions_runtime(
                    inner.runtime.expect("debug breakpoint finisher runtime"),
                    &inner.functions,
                );
            }),
            0 => crate::trace_bp::commit_staged_runtime(
                inner.runtime.expect("debug breakpoint finisher runtime"),
            ),
            1 if inner.enabled => crate::trace_bp::commit_staged_runtime(
                inner.runtime.expect("debug breakpoint finisher runtime"),
            ),
            1 => crate::Vm {}.refresh_trace_functions_runtime(
                inner.runtime.expect("debug breakpoint finisher runtime"),
                &inner.functions,
            ),
            2 => crate::trace_bp::consolidate_staged_runtime(
                inner.runtime.expect("debug breakpoint finisher runtime"),
                &inner.functions,
            ),
            _ => {}
        }
        (stage, inner.runtime)
    };
    match stage {
        0..=2 => {
            if let Some(runtime) = runtime {
                schedule_barrier(runtime, &FINISH_DEBUG_BP.barrier, debug_bp_finisher);
            }
        }
        _ => {
            let (runtime, pid) = {
                let mut inner = lock_debug_bp();
                inner.functions.clear();
                inner.stage = 0;
                inner.enabled = false;
                (inner.runtime.take(), inner.pid.take())
            };
            if let Some(runtime) = runtime {
                crate::natives::code::release_code_mod_permission(runtime);
                if let Some(pid) = pid {
                    crate::natives::code::resume_suspended(runtime, pid);
                }
            }
        }
    }
}

// Port of erts/emulator/beam/erl_debugger.c:318-403, OTP-29.1.1.
fn breakpoint(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    module: Term,
    line: Term,
    enable: Term,
) -> Result<Term, VmError> {
    let trap_args = [module, line, enable];
    let module = atom_text(module).ok_or_else(badarg)?;
    let line_term = line.as_small().ok_or_else(badarg)?;
    let line = line_term as i32;
    if line <= 0 {
        return Err(badarg());
    }
    let line = line as u32;
    if enable != Term::atom(arinsal_term::atoms::TRUE)
        && enable != Term::atom(arinsal_term::atoms::FALSE)
    {
        return Err(badarg());
    }
    let enable = enable == Term::atom(arinsal_term::atoms::TRUE);
    let pid = ctx.pid();
    let runtime = process.runtime;
    if let Some(runtime) = runtime
        && !crate::natives::code::try_seize_code_mod_permission(runtime, process, pid)
    {
        return Err(crate::natives::bif::erts_bif_yield(
            process,
            crate::bif_table::bif_index("erl_debugger", "breakpoint", 3),
            &trap_args,
        ));
    }
    let release_on_error = || {
        if let Some(runtime) = runtime {
            crate::natives::code::release_code_mod_permission(runtime);
        }
    };
    let Some(&id) = code_tables(erts_active_code_ix()).loaded.get(&module) else {
        release_on_error();
        return result_error(
            process,
            O::Tuple(vec![O::Atom("badkey".into()), O::Atom(module)]),
        );
    };
    let Some(code) = code_tables(erts_active_code_ix()).modules.get(id) else {
        release_on_error();
        return result_error(
            process,
            O::Tuple(vec![O::Atom("badkey".into()), O::Atom(module)]),
        );
    };
    if !code.line_breakpoints_supported {
        release_on_error();
        return result_error(
            process,
            O::Tuple(vec![O::Atom("unsupported".into()), O::Atom(module)]),
        );
    }
    if !code
        .debug_line_points
        .iter()
        .any(|(_, candidate, _)| *candidate == line)
    {
        let appears_in_source = crate::beamasm_integration::native_code_has_line(runtime, id, line);
        release_on_error();
        return result_error(
            process,
            O::Tuple(vec![
                O::Atom(
                    if appears_in_source {
                        "unsupported"
                    } else {
                        "badkey"
                    }
                    .into(),
                ),
                O::Int(line_term),
            ]),
        );
    }
    let Some(runtime) = runtime else {
        crate::beamasm_integration::patch_native_line_breakpoint(None, id, line, enable);
        return Ok(Term::atom(arinsal_term::atoms::OK));
    };
    {
        let mut inner = lock_line_bp();
        inner.pid = Some(pid);
        inner.runtime = Some(runtime);
        inner.module_id = id;
        inner.line = line;
        inner.enable = enable;
        inner.stage = 0;
    }
    crate::code_ix::erts_schedule_code_barrier_from_ctx(
        ctx,
        &FINISH_LINE_BP.barrier,
        line_breakpoint_finisher,
        std::ptr::null_mut(),
    );
    crate::suspend::suspend_self(process);
    yield_return(process, Term::atom(arinsal_term::atoms::OK))
}

// Port of erts/emulator/beam/erl_debugger.c:447-555, OTP-29.1.1.
fn breakpoints(
    process: &mut Process,
    module_term: Term,
    function: Option<(Term, Term)>,
) -> Result<Term, VmError> {
    let module_name = atom_text(module_term).ok_or_else(badarg)?;
    let function = function
        .map(|(function, arity)| {
            Ok((
                atom_text(function).ok_or_else(badarg)?,
                arity.as_small().ok_or_else(badarg)?,
            ))
        })
        .transpose()?;
    let Some(&id) = code_tables(erts_active_code_ix()).loaded.get(&module_name) else {
        return if function.is_some() {
            result_error(
                process,
                O::Tuple(vec![O::Atom("badkey".into()), O::Atom(module_name)]),
            )
        } else {
            result_error(process, O::Atom("badkey".into()))
        };
    };
    let code = code_tables(erts_active_code_ix())
        .modules
        .get(id)
        .ok_or_else(badarg)?;
    if let Some((function, arity)) = function {
        let Some((start, _, _)) = code
            .functions
            .iter()
            .find(|(_, name, a)| name == &function && i64::from(*a) == arity)
        else {
            return result_error(
                process,
                O::Tuple(vec![
                    O::Atom("badkey".into()),
                    O::Tuple(vec![O::Atom(function), O::Int(arity)]),
                ]),
            );
        };
        let lines = line_map(process, id, code, *start);
        return from_owned_term(process, &O::Tuple(vec![O::Atom("ok".into()), lines]));
    }
    let mut functions = Vec::new();
    for (index, (start, name, arity)) in code.functions.iter().enumerate() {
        let end = code
            .functions
            .get(index + 1)
            .map_or(code_end(code), |next| next.0);
        let lines = code
            .debug_line_points
            .iter()
            .filter(|(ip, _, _)| *ip >= *start && *ip < end)
            .map(|(_, line, _)| {
                (
                    *line,
                    bool_term(crate::trace_bp::line_breakpoint_enabled(process, id, *line)),
                )
            })
            .collect::<BTreeMap<_, _>>()
            .into_iter()
            .map(|(line, enabled)| (O::Int(i64::from(line)), enabled))
            .collect();
        functions.push((
            O::Tuple(vec![O::Atom((*name).to_owned()), O::Int(i64::from(*arity))]),
            O::Map(lines),
        ));
    }
    from_owned_term(
        process,
        &O::Tuple(vec![O::Atom("ok".into()), O::Map(functions)]),
    )
}

/// End of the last function's range: the slot numbering of `Module::finish_native` (two per
/// function).
fn code_end(code: &arinsal_loader::Module) -> usize {
    2 * code.functions.len()
}

fn line_map(process: &Process, module_id: usize, code: &arinsal_loader::Module, start: usize) -> O {
    let end = code
        .functions
        .iter()
        .find(|(candidate, _, _)| *candidate > start)
        .map_or(code_end(code), |next| next.0);
    let lines = code
        .debug_line_points
        .iter()
        .filter(|(ip, _, _)| *ip >= start && *ip < end)
        .map(|(_, line, _)| {
            (
                *line,
                bool_term(crate::trace_bp::line_breakpoint_enabled(
                    process, module_id, *line,
                )),
            )
        })
        .collect::<BTreeMap<_, _>>()
        .into_iter()
        .map(|(line, enabled)| (O::Int(i64::from(line)), enabled))
        .collect();
    O::Map(lines)
}

fn result_error(process: &mut Process, reason: O) -> Result<Term, VmError> {
    from_owned_term(process, &O::Tuple(vec![O::Atom("error".into()), reason]))
}

// Port of erts/emulator/beam/erl_debugger.c:625-714, OTP-29.1.1.
fn stack_frames(process: &mut Process, pid_term: Term, max_size: Term) -> Result<Term, VmError> {
    let pid = inspect_pid(process, pid_term)?;
    let max_size = nonnegative(max_size)?;
    let runtime = process.runtime.ok_or_else(badarg)?;
    let Some(frames) = runtime.inspect_suspended(pid, |target, _| {
        inspect_frames(target, max_size, hibernation_arity(target))
    }) else {
        return Ok(Term::atom(arinsal_term::atoms::RUNNING));
    };
    from_owned_term(
        process,
        &O::List {
            elems: frames,
            tail: Box::new(O::Nil),
        },
    )
}

// Port of erts/emulator/beam/erl_debugger.c:716-804, OTP-29.1.1.
fn peek_stack_frame_slot(
    process: &mut Process,
    pid_term: Term,
    frame_term: Term,
    slot_term: Term,
    max_size_term: Term,
) -> Result<Term, VmError> {
    let pid = inspect_pid(process, pid_term)?;
    let frame = nonnegative(frame_term)?;
    let slot = nonnegative(slot_term)?;
    let max_size = nonnegative(max_size_term)?;
    let runtime = process.runtime.ok_or_else(badarg)?;
    let Some(value) = runtime.inspect_suspended(pid, |target, _| {
        inspect_frames(target, max_size, hibernation_arity(target))
            .iter()
            .find(|frame_info| frame_number(frame_info) == Some(frame))
            .and_then(|frame| frame_slots(frame).get(slot).cloned())
    }) else {
        return Ok(Term::atom(arinsal_term::atoms::RUNNING));
    };
    match value {
        Some(value) => from_owned_term(process, &value),
        None => Ok(Term::atom(arinsal_term::atoms::UNDEFINED)),
    }
}

// Port of erts/emulator/beam/erl_debugger.c:807-831, OTP-29.1.1.
fn xregs_count(process: &Process, pid_term: Term) -> Result<Term, VmError> {
    let pid = inspect_pid(process, pid_term)?;
    let runtime = process.runtime.as_ref().ok_or_else(badarg)?;
    let Some(count) =
        runtime.inspect_suspended(pid, |target, _| crate::process::switched_out_live(target))
    else {
        return Ok(Term::atom(arinsal_term::atoms::RUNNING));
    };
    Term::small(count as i64).ok_or_else(badarg)
}

// Port of erts/emulator/beam/erl_debugger.c:833-900, OTP-29.1.1.
fn peek_xreg(
    process: &mut Process,
    pid_term: Term,
    register_term: Term,
    max_size_term: Term,
) -> Result<Term, VmError> {
    let pid = inspect_pid(process, pid_term)?;
    let register = nonnegative(register_term)?;
    let max_size = nonnegative(max_size_term)?;
    let runtime = process.runtime.ok_or_else(badarg)?;
    let Some(value) = runtime.inspect_suspended(pid, |target, _| {
        (register < crate::process::switched_out_live(target))
            .then(|| target.x[register])
            .map(|term| limit_term(term, max_size))
    }) else {
        return Ok(Term::atom(arinsal_term::atoms::RUNNING));
    };
    match value {
        Some(value) => from_owned_term(process, &value),
        None => Ok(Term::atom(arinsal_term::atoms::UNDEFINED)),
    }
}

fn inspect_pid(process: &Process, term: Term) -> Result<Pid, VmError> {
    let pid = Pid::from_term(term).ok_or_else(badarg)?;
    let self_pid = process.heap.abi.self_pid;
    if term.tagged_word() == self_pid {
        return Err(badarg());
    }
    Ok(pid)
}

fn nonnegative(term: Term) -> Result<usize, VmError> {
    let value = term.as_small().ok_or_else(badarg)? as i32;
    usize::try_from(value).map_err(|_| badarg())
}

/// Arity of the `erlang:hibernate` call a hibernating process is parked in (read from the
/// suspended target itself, as erl_debugger.c reads `p`).
fn hibernation_arity(target: &Process) -> Option<u8> {
    target
        .cold
        .as_ref()
        .and_then(|cold| cold.hibernate.as_ref())
        .map(|cont| if cont.resume_in_place { 0 } else { 3 })
}

// Port of erts/emulator/beam/erl_debugger.c:754-855 (erl_debugger_stack_frames_2), OTP-29.1.1.
fn inspect_frames(process: &Process, max_size: usize, hibernation: Option<u8>) -> Vec<O> {
    let mut frames = Vec::new();
    if let Some(arity) = hibernation {
        // erts: the process waits at beam_run_process, whose function is `rp->current`
        // (erlang:hibernate) and whose stack has been discarded.
        frames.push(O::Tuple(vec![
            O::Int(1),
            O::Map(vec![
                (
                    O::Atom("function".into()),
                    O::Tuple(vec![
                        O::Atom("erlang".into()),
                        O::Atom("hibernate".into()),
                        O::Int(i64::from(arity)),
                    ]),
                ),
                (O::Atom("line".into()), O::Atom("undefined".into())),
            ]),
            O::Map(vec![
                (O::Atom("code".into()), integer(1)),
                (
                    O::Atom("slots".into()),
                    O::List {
                        elems: Vec::new(),
                        tail: Box::new(O::Nil),
                    },
                ),
            ]),
        ]));
        frames.push(O::Tuple(vec![
            O::Int(0),
            O::Atom("<terminate process normally>".into()),
            O::Map(vec![
                (O::Atom("code".into()), integer(1)),
                (
                    O::Atom("slots".into()),
                    O::List {
                        elems: Vec::new(),
                        tail: Box::new(O::Nil),
                    },
                ),
            ]),
        ]));
        return frames;
    }
    // erts `c_p->i`.
    let mut current = process
        .native_pc()
        .or_else(|| Some(process.heap.abi.i as usize).filter(|&pc| pc != 0))
        .unwrap_or(0);
    // Only the top frame, the current pc, is not a return address.
    let mut current_is_return = false;
    let mut slots = Vec::new();
    let mut stack_index = 0;
    // The bottom frame's return address is the exit bridge (erts' `beam_normal_exit`) once the
    // process runs; a process that has not run yet has an empty stack.
    let mut reached_exit = false;
    while let Some(word) = process.heap.stack_get(stack_index) {
        stack_index += 1;
        let raw = word.tagged_word() as usize;
        let normal_exit = raw == crate::native_bridge::bridge_return_address();
        reached_exit |= normal_exit;
        let breakpoint_cleanup = raw == crate::beam_jit_main::beam_i_line_breakpoint_cleanup();
        // A trace frame's return address is a CP like any other (erts `is_CP`), of no
        // function (erts_internal_fun_description_from_pc); its data words are its slots.
        let trace_frame = crate::trace::TraceFrameKind::of(raw).is_some();
        if normal_exit
            || breakpoint_cleanup
            || trace_frame
            || crate::native_bridge::is_native_function_at(raw)
        {
            push_frame(&mut frames, current, &slots, current_is_return);
            slots.clear();
            current = raw;
            current_is_return = true;
            continue;
        }
        if let Some(handler) = crate::stacktrace::native_catch_address(word) {
            slots.push(O::Tuple(vec![
                O::Atom("catch".into()),
                function_info_native(handler, false),
            ]));
            continue;
        }
        slots.push(limit_term(word, max_size));
    }
    push_frame(&mut frames, current, &slots, current_is_return);
    if reached_exit {
        renumber_frames(&mut frames);
        return frames;
    }
    frames.push(O::Tuple(vec![
        O::Int(-1),
        O::Atom("<terminate process normally>".into()),
        O::Map(vec![
            (O::Atom("code".into()), integer(1)),
            (
                O::Atom("slots".into()),
                O::List {
                    elems: Vec::new(),
                    tail: Box::new(O::Nil),
                },
            ),
        ]),
    ]));
    renumber_frames(&mut frames);
    frames
}

/// erts numbers frames from the bottom of the stack.
fn renumber_frames(frames: &mut [O]) {
    let frame_count = frames.len();
    for (position, frame) in frames.iter_mut().enumerate() {
        if let O::Tuple(fields) = frame {
            fields[0] = O::Int((frame_count - position - 1) as i64);
        }
    }
}

/// Function info of a native pc; a return address is moved back into its call instruction.
// Port of erts/emulator/beam/erl_debugger.c:660-716 (stack_frame_fun_info), OTP-29.1.1.
fn function_info_native(address: usize, is_return_address: bool) -> O {
    if address == crate::native_bridge::bridge_return_address() {
        // Port of erts/emulator/beam/erl_process.c:14938-14953
        // (erts_internal_fun_description_from_pc), OTP-29.1.1.
        return O::Atom("<terminate process normally>".into());
    }
    if is_return_address && address == crate::beam_jit_main::beam_i_line_breakpoint_cleanup() {
        // Port of erts/emulator/beam/erl_process.c:14945-14946, OTP-29.1.1.
        return O::Atom("<breakpoint>".into());
    }
    let lookup = if is_return_address {
        address.wrapping_sub(1)
    } else {
        address
    };
    let Some(frame) = crate::native_bridge::native_stack_frame_at(lookup) else {
        return O::Atom("unknown function".into());
    };
    let atoms = arinsal_term::global_atoms();
    let text = |atom| atoms.text(atom).unwrap_or("?").to_owned();
    let wrapper = text(frame.module_atom) == "erts_internal"
        && text(frame.function_atom) == "breakpoint"
        && frame.arity == 4;
    O::Map(vec![
        (
            O::Atom("function".into()),
            O::Tuple(vec![
                O::Atom(text(frame.module_atom)),
                O::Atom(text(frame.function_atom)),
                O::Int(i64::from(frame.arity)),
            ]),
        ),
        (
            O::Atom("line".into()),
            frame
                .line
                .filter(|_| !wrapper)
                .map_or(O::Atom("undefined".into()), |line| O::Int(i64::from(line))),
        ),
    ])
}

/// erts leaves the unwritten stack slots of `erts_internal:breakpoint/4` holding -1.
fn uninitialized_slots_as_erts(slots: &[O]) -> Vec<O> {
    slots
        .iter()
        .map(|slot| match slot {
            O::Tuple(fields)
                if fields.len() == 2
                    && fields[0] == O::Atom("value".into())
                    && fields[1] == O::Nil =>
            {
                O::Tuple(vec![O::Atom("value".into()), O::Int(-1)])
            }
            slot => slot.clone(),
        })
        .collect()
}

fn push_frame(frames: &mut Vec<O>, address: usize, slots: &[O], return_address: bool) {
    let wrapper = crate::native_bridge::native_stack_frame_at(address).is_some_and(|f| {
        let atoms = arinsal_term::global_atoms();
        atoms.text(f.module_atom) == Some("erts_internal")
            && atoms.text(f.function_atom) == Some("breakpoint")
            && f.arity == 4
    });
    let slots = if wrapper {
        uninitialized_slots_as_erts(slots)
    } else {
        slots.to_vec()
    };
    frames.push(O::Tuple(vec![
        O::Int(-1),
        function_info_native(address, return_address),
        O::Map(vec![
            (O::Atom("code".into()), integer(address)),
            (
                O::Atom("slots".into()),
                O::List {
                    elems: slots,
                    tail: Box::new(O::Nil),
                },
            ),
        ]),
    ]));
}

fn frame_slots(frame: &O) -> Vec<O> {
    let O::Tuple(fields) = frame else {
        return Vec::new();
    };
    let Some(O::Map(fields)) = fields.get(2) else {
        return Vec::new();
    };
    let Some((_, O::List { elems, .. })) = fields
        .iter()
        .find(|(key, _)| *key == O::Atom("slots".into()))
    else {
        return Vec::new();
    };
    elems.clone()
}

fn frame_number(frame: &O) -> Option<usize> {
    let O::Tuple(fields) = frame else {
        return None;
    };
    match fields.first()? {
        O::Int(value) => usize::try_from(*value).ok(),
        _ => None,
    }
}

fn limit_term(term: Term, max_size: usize) -> O {
    let size = size_object(term);
    if size > max_size {
        O::Tuple(vec![O::Atom("too_large".into()), integer(size)])
    } else {
        O::Tuple(vec![
            O::Atom("value".into()),
            to_owned(term).unwrap_or(O::Atom("undefined".into())),
        ])
    }
}

// Port of erts/emulator/beam/erl_debugger.c:418-444, OTP-29.1.1.
fn notify_breakpoint_hit(
    process: &mut Process,
    ctx: &RunCtx<'_, crate::Process>,
    mfa: Term,
    line: Term,
    resume: Term,
) -> Result<Term, VmError> {
    if !crate::trace_bp::debugger_supported() {
        return Err(undef());
    }
    let owned_mfa = to_owned(mfa).map_err(|_| badarg())?;
    let O::Tuple(fields) = &owned_mfa else {
        return Err(badarg());
    };
    let [O::Atom(module), O::Atom(function), O::Int(arity)] = fields.as_slice() else {
        return Err(badarg());
    };
    if !matches!(resume.classify(), TermKind::Fun)
        || crate::raw::beam_common_ffi::fun_ref(resume)
            .is_none_or(|_| resume.fun_arity() != Some(0))
        || line.as_small().is_none()
    {
        return Err(badarg());
    }
    let Some(registration) = crate::trace_bp::debugger_registration(process) else {
        return Ok(Term::atom(arinsal_term::atoms::NOPROC));
    };
    let caller = ctx.pid();
    if registration.pid == caller {
        return Ok(Term::atom(arinsal_term::atoms::ABORT));
    }
    let pid = caller.to_term().ok_or_else(badarg)?;
    let event = O::Tuple(vec![
        O::Atom("breakpoint".into()),
        to_owned(pid).map_err(|_| badarg())?,
        O::Tuple(vec![
            O::Atom(module.clone()),
            O::Atom(function.clone()),
            O::Int(*arity),
        ]),
        O::Int(line.as_small().unwrap()),
        to_owned(resume).map_err(|_| badarg())?,
    ]);
    let envelope = O::Tuple(vec![
        O::Atom("debugger_event".into()),
        O::Int(registration.session as i64),
        event,
    ]);
    let message = from_owned_term(process, &envelope)?;
    process.send_message(registration.pid.to_term().ok_or_else(badarg)?, message)?;
    Ok(Term::atom(arinsal_term::atoms::OK))
}

// Port of erts/emulator/beam/beam_debug.c:269-335, OTP-29.1.1.
fn debug_breakpoint(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    pattern: Term,
    enable: Term,
) -> Result<Term, VmError> {
    let trap_args = [pattern, enable];
    if enable != Term::atom(arinsal_term::atoms::TRUE)
        && enable != Term::atom(arinsal_term::atoms::FALSE)
    {
        return Err(badarg());
    }
    let owned_pattern = to_owned(pattern).map_err(|_| badarg())?;
    let O::Tuple(fields) = &owned_pattern else {
        return Err(badarg());
    };
    if fields.len() != 3 {
        return Err(badarg());
    }
    let Some(O::Atom(module)) = fields.first() else {
        return Err(badarg());
    };
    let Some(O::Atom(function)) = fields.get(1) else {
        return Err(badarg());
    };
    let arity = match fields.get(2) {
        Some(O::Int(value)) => Some(*value),
        Some(O::Atom(value)) if value == "_" => None,
        _ => return Err(badarg()),
    };
    let mut wildcard_seen = false;
    for wildcard in [module == "_", function == "_", arity.is_none()] {
        if wildcard {
            wildcard_seen = true;
        } else if wildcard_seen {
            return Err(badarg());
        }
    }
    let pid = ctx.pid();
    let runtime = process.runtime;
    if let Some(runtime) = runtime
        && !crate::natives::code::try_seize_code_mod_permission(runtime, process, pid)
    {
        return Err(crate::natives::bif::erts_bif_yield(
            process,
            crate::bif_table::bif_index("erts_debug", "breakpoint", 2),
            &trap_args,
        ));
    }
    let mut functions = match arity {
        Some(arity) => u8::try_from(arity)
            .ok()
            .map(|arity| crate::natives::proc::bp_functions(module, function, Some(arity)))
            .unwrap_or_default(),
        None => crate::natives::proc::bp_functions(module, function, None),
    };
    functions.retain(|candidate| {
        arinsal_spec::bif_lookup(&candidate.module, &candidate.function, candidate.arity).is_none()
    });
    let matches = functions.len();
    let enabled = enable == Term::atom(arinsal_term::atoms::TRUE);
    crate::trace_bp::stage_debug_breakpoints(process, &functions, enabled);
    let result = Term::small(matches as i64).ok_or_else(badarg)?;
    let Some(runtime) = runtime else {
        if enabled {
            crate::trace_bp::with_install_view(|| {
                crate::Vm {}.refresh_trace_functions(process, &functions)
            });
            crate::trace_bp::commit_staged(process);
        } else {
            crate::trace_bp::commit_staged(process);
            crate::Vm {}.refresh_trace_functions(process, &functions);
        }
        crate::trace_bp::consolidate_staged(process, &functions);
        return Ok(result);
    };
    {
        let mut inner = lock_debug_bp();
        inner.pid = Some(pid);
        inner.runtime = Some(runtime);
        inner.functions = functions;
        inner.enabled = enabled;
        inner.stage = 0;
    }
    crate::code_ix::erts_schedule_code_barrier_from_ctx(
        ctx,
        &FINISH_DEBUG_BP.barrier,
        debug_bp_finisher,
        std::ptr::null_mut(),
    );
    crate::suspend::suspend_self(process);
    yield_return(process, result)
}

fn atom_text(term: Term) -> Option<String> {
    global_atoms()
        .text(term.as_atom()?)
        .map(|text| text.to_string())
}
