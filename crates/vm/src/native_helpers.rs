//! Runtime helper bodies called by BeamAsm generated code.
//!
//! Port of erts/emulator/beam/jit/x86/instr_bif.cpp:1136 (`get_on_load_address`).

use arinsal_beamasm::ProcessHeader;
use arinsal_term::Term;

/// Resolves the on-load function in the process-visible active code tables.
// Port of erts/emulator/beam/jit/x86/instr_bif.cpp:1136 (get_on_load_address), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn get_on_load_address(header: *mut ProcessHeader, module_raw: u64) -> usize {
    let Some(process) = crate::native_hooks::process_from_header(header) else {
        return 0;
    };
    let runtime = process.runtime;
    let address = crate::native_hooks::from_raw(module_raw)
        .as_atom()
        .and_then(|module| arinsal_term::global_atoms().text(module))
        .and_then(|module| {
            runtime?.with_active_code(|_, tables| {
                let id = tables.loaded.on_load(module)?;
                let meta = tables.code_meta.get(id)?.as_ref()?;
                meta.beamasm.as_ref()?.on_load_address()
            })
        });
    match address {
        Some(address) => address,
        None => {
            process.heap.abi.exc.freason = arinsal_term::exc::EXC_BADARG;
            0
        }
    }
}

/// `call_error_handler` of the export trampoline: the export of
/// `error_handler:undefined_function/3` (the process's error handler module), with X0..X2 set
/// to the stub's module, function and argument list; zero when there is no such function.
// Port of erts/emulator/beam/beam_common.c:1294-1345 (call_error_handler), OTP-29.1.1.
#[cfg(target_arch = "aarch64")]
pub(crate) extern "C" fn arinsal_beamasm_call_error_handler(
    header: *mut ProcessHeader,
    ep: u64,
    reg: *mut u64,
) -> usize {
    let stub = crate::raw::jit_ffi::export_entry(ep as usize);
    let Some((process, registers)) = crate::native_hooks::enter_runtime_reg(header, reg) else {
        return 0;
    };
    let Ok(undefined_function) = arinsal_term::global_atoms().intern("undefined_function") else {
        return 0;
    };
    let mfa_pointer = std::ptr::from_ref(stub.mfa());
    crate::beam_common::call_error_handler_core(
        process,
        registers,
        (stub.module(), stub.function(), stub.arity()),
        mfa_pointer,
        undefined_function,
    )
}

/// Records the remote call of a process saving calls (the export entry is `identity`) and
/// returns the address the call continues with.
// Port of erts/emulator/beam/jit/arm/instr_call.cpp:123-148 (emit_dispatch_save_calls_export),
// OTP-29.1.1.
#[cfg(target_arch = "aarch64")]
pub(crate) extern "C" fn arinsal_beamasm_save_calls_export(
    header: *mut ProcessHeader,
    _identity: u64,
    ep: u64,
) -> u64 {
    let export = crate::raw::jit_ffi::export_entry(ep as usize);
    crate::trace::save_calls(header, export as *const arinsal_term::ExportEntry as usize);
    crate::beamasm_integration::save_calls_continuation(export) as u64
}

/// Returns through the trace frame of kind `kind` (passed by its return stub), sends its
/// trace event, and resumes at the caller's return address.
// Port of erts/emulator/beam/jit/arm/instr_trace.cpp (emit_return_trace,
// emit_i_return_to_trace, emit_i_call_trace_return), OTP-29.1.1.
#[cfg(target_arch = "aarch64")]
pub extern "C" fn arinsal_beamasm_native_trace_return(
    header: *mut ProcessHeader,
    kind: u64,
    reg: *mut u64,
) -> u64 {
    let Some((process, registers)) = crate::native_hooks::enter_runtime_reg(header, reg) else {
        return 0;
    };
    let Some(kind) = crate::trace::TraceFrameKind::from_index(kind) else {
        return 0;
    };
    let Some((event, caller)) = crate::trace::return_through_trace_frame(
        process,
        registers.x_reg_array[0],
        kind,
        |p, words| {
            p.heap
                .set_stack_pointer(p.heap.abi.stop.wrapping_add(words));
        },
    ) else {
        return 0;
    };
    if let Some(event) = event {
        // Port of erts/emulator/beam/jit/beam_jit_common.cpp (beam_jit_return_to_trace) and
        // beam_bp.c (erts_trace_return): the runtime call sends the event itself, with
        // `c_p`, and the stub returns to the caller.
        arinsal_sched::erts_proc_sched_data(process, |process, esdp| {
            arinsal_sched::RunCtx::with_current(esdp, |ctx| {
                crate::process::trace_native_return_event(process, ctx, event)
            })
        })
        .flatten()
        .expect("native code runs inside an executor slice, which publishes its scheduler data")
        .expect("a trace event of a native return cannot fail");
    }
    caller.tagged_word()
}

/// `ERTS_VBUMP_REDS`: take `reds` from the slice without counting them in the process's own
/// reductions; the part beyond what is left ends the slice.
// Port of erts/emulator/beam/bif.h:85 (ERTS_VBUMP_REDS), OTP-29.1.1.
#[inline(always)]
pub(crate) fn vbump_reds(process: &mut crate::Process, reds: i32) {
    if process.heap.abi.fcalls >= reds {
        process.heap.abi.fcalls -= reds;
        process.add_sched_virtual_reds(reds as u32);
    } else {
        if process.heap.abi.fcalls > 0 {
            process.add_sched_virtual_reds(process.heap.abi.fcalls as u32);
        }
        process.heap.abi.fcalls = 0;
    }
}

/// A process BIF's exception, or a value after which a collection is desired.
// Port of erts/emulator/beam/erl_gc.c:418-478 (erts_gc_after_bif_call_lhf), OTP-29.1.1: the
// argument registers stay live across the collection.
#[cold]
#[inline(never)]
fn process_bif_result(
    process: &mut crate::Process,
    export: &'static arinsal_term::ExportEntry,
    result: Result<Term, crate::exceptions::Trap>,
) -> u64 {
    // The collection after the BIF is the caller's (erts_gc_after_bif_call_lhf in the call
    // fragment, beam_jit_call_bif, or the executor's call site), not this epilogue's.
    match result {
        // The call fragment stores the value in x0.
        Ok(value) => crate::native_hooks::raw(value),
        Err(trap) => process_bif_error(process, export, trap),
    }
}

/// The shared BIF epilogue for a BIF body that reports its result as `Result<Term, VmError>`:
/// a value, `BIF_ERROR`, or `BIF_TRAP*` complete here, in native code, as erts'
/// `call_light_bif_shared` / `call_bif_shared` complete them; GC after the BIF is the call
/// site's (`erts_gc_after_bif_call_lhf` with `reg`). A body that yields is `ERTS_BIF_YIELD`:
/// a trap to its own export.
// Port of erts/emulator/beam/jit/arm/instr_bif.cpp:378-536 (call_light_bif_shared,
// emit_bif_nif_epilogue) and bif.h (BIF_ERROR, BIF_TRAP*, ERTS_BIF_YIELD*), OTP-29.1.1.
pub(crate) fn bif_return(
    process: &mut crate::Process,
    export: &'static arinsal_term::ExportEntry,
    result: Result<Term, crate::VmError>,
) -> u64 {
    let result = match result {
        Ok(value) => Ok(value),
        Err(crate::VmError::Trap(trap)) => Err(trap),
        Err(crate::VmError::Freason(freason)) => {
            // `call_bif_shared` stores the BIF's MFA in `c_p->current`; `BIF_ERROR` only
            // `freason`.
            process.heap.abi.current = std::ptr::from_ref(export.mfa()).cast();
            process.heap.abi.exc.freason = freason;
            return arinsal_term::THE_NON_VALUE;
        }
        // Port of erts/emulator/beam/bif.h:316-388 (ERTS_BIF_PREP_TRAP) and
        // jit/{x86,arm}/instr_bif.cpp (emit_bif_nif_epilogue: THE_NON_VALUE with TRAP goes to
        // context_switch_simplified at `c_p->i`), OTP-29.1.1.
        Err(crate::VmError::TrapExport(trap)) => {
            let reg = crate::beam_common::erts_proc_sched_x_reg_array(process);
            crate::natives::bif::erts_bif_prep_trap(process, reg, &trap);
            return arinsal_term::THE_NON_VALUE;
        }
        Err(crate::VmError::Exception { reason, frame }) => {
            let reg: &[Term] = (crate::Vm {}).x_regs().ok().map_or(&[], |reg| &*reg);
            match crate::process::legacy_exception_trap(process, reg, &reason, &frame) {
                Ok(trap) => Err(trap),
                Err(error) => return bif_scheduler_outcome(process, export, error),
            }
        }
        Err(error) => return bif_scheduler_outcome(process, export, error),
    };
    process_bif_result(process, export, result)
}

/// [`bif_return`] of a `bif_table[].f` body's `BIF_TRAP*` or of an outcome the scheduler
/// completes. The export is the one the call fragment named in `c_p->current`. `BIF_ERROR`
/// does not come here: it is [`bif_error_trap`], which needs no export.
// Port of erts/emulator/beam/jit/arm/instr_bif.cpp:378-536 (call_light_bif_shared: the
// THE_NON_VALUE arm with TRAP, `c_p->current` = `&exp->info.mfa`), OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn bif_return_current(header: *mut ProcessHeader, error: crate::VmError) -> u64 {
    let identity = crate::bif_table::current_export(header);
    let Some(process) = crate::native_hooks::process_from_header(header) else {
        return 0;
    };
    if identity == 0 {
        return 0;
    }
    let export = crate::raw::jit_ffi::export_entry(identity as usize);
    bif_return(process, export, Err(error))
}

/// `BIF_ERROR` of a `bif_table[].f` body: writes `freason` / `fvalue` / `ftrace` and returns
/// THE_NON_VALUE. The raise path names the BIF: the call fragment's export MFA
/// (`raise_exception_shared`), `ubif2mfa` for a guard BIF, or `c_p->current` for
/// `call_bif_shared`. Nothing here reads `c_p->current`, so a guard BIF in a fresh process
/// (no `current` yet) raises as in erts. A continuation's error that names the original BIF is
/// `ERTS_BIF_PREP_ERROR_TRAPPED*`: `c_p->current` is that BIF and its arguments go to X0...
// Port of erts/emulator/beam/bif.h (BIF_ERROR, ERTS_BIF_PREP_ERROR_TRAPPED1/2/3), OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn bif_error_trap(header: *mut ProcessHeader, trap: crate::exceptions::Trap) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(header) else {
        return 0;
    };
    let current = crate::raw::beam_common_ffi::code_mfa(process.heap.abi.current as usize as u64)
        .map(|(module, function, arity)| (module, function, arity as usize));
    if let Some(bif) = error_trapped_bif(&trap, current) {
        process.heap.abi.current = std::ptr::from_ref(bif.mfa()).cast();
    }
    bif_error(process, trap)
}

/// An outcome of a BIF body that is neither a value, `BIF_ERROR` nor `BIF_TRAP*`. A body that
/// yields (`VmError::Yield`) is `ERTS_BIF_YIELDn(BIF_TRAP_EXPORT(bif), p, args..)`:
/// `ERTS_VBUMP_ALL_REDS`, then a trap to the BIF's own export with the argument registers, so
/// the next slice calls it again. The other variants belong to the scheduler and the loader,
/// layers a BIF body of erts never reports through.
// Port of erts/emulator/beam/bif.h (ERTS_BIF_YIELD1..4), OTP-29.1.1.
#[cold]
#[inline(never)]
fn bif_scheduler_outcome(
    process: &mut crate::Process,
    export: &'static arinsal_term::ExportEntry,
    error: crate::VmError,
) -> u64 {
    let crate::VmError::Yield = error else {
        let atoms = arinsal_term::global_atoms();
        panic!(
            "{}:{}/{} reported {error:?}, which a BIF body has no erts outcome for",
            atoms.text(export.module()).unwrap_or("?"),
            atoms.text(export.function()).unwrap_or("?"),
            export.arity()
        );
    };
    // A trap export (`bif_number` -1) is its own `BIF_TRAP_EXPORT`.
    let target = usize::try_from(export.bif_number()).map_or(export, crate::bif_table::trap_export);
    crate::bif_traps::vbump_all_reds(process);
    let reg = crate::beam_common::erts_proc_sched_x_reg_array(process);
    let args = reg[..export.arity() as usize].to_vec();
    crate::natives::bif::erts_bif_prep_trap(process, reg, &crate::ExportTrap::new(target, args));
    arinsal_term::THE_NON_VALUE
}

/// `BIF_ERROR` of a process BIF: `bif_mfa` is the BIF; its arguments stay in the X registers.
// Port of erts/emulator/beam/jit/arm/instr_bif.cpp:729-745 (call_bif_shared stores the MFA in
// `c_p->current`), OTP-29.1.1.
fn process_bif_error(
    process: &mut crate::Process,
    export: &'static arinsal_term::ExportEntry,
    trap: crate::exceptions::Trap,
) -> u64 {
    let export = error_trapped_bif(
        &trap,
        Some((export.module(), export.function(), export.arity() as usize)),
    )
    .unwrap_or(export);
    process.heap.abi.current = std::ptr::from_ref(export.mfa()).cast();
    bif_error(process, trap)
}

/// `ERTS_BIF_PREP_ERROR_TRAPPED1/2/3(p, reason, bif, args...)`: a continuation's error names
/// the original BIF, whose arguments go back to X0... The export of that BIF when the error's
/// frame names a BIF other than `current`.
// Port of erts/emulator/beam/bif.h (ERTS_BIF_PREP_ERROR_TRAPPED1/2/3), OTP-29.1.1.
fn error_trapped_bif(
    trap: &crate::exceptions::Trap,
    current: Option<(arinsal_term::Atom, arinsal_term::Atom, usize)>,
) -> Option<&'static arinsal_term::ExportEntry> {
    let Some(crate::stacktrace::TopFrame::Bif {
        module,
        function,
        args,
        ..
    }) = &trap.top
    else {
        return None;
    };
    let terms = args.inline_terms()?;
    if current == Some((*module, *function, terms.len())) {
        return None;
    }
    let atoms = arinsal_term::global_atoms();
    let bif = arinsal_spec::bif_lookup(
        atoms.text(*module)?,
        atoms.text(*function)?,
        u8::try_from(terms.len()).ok()?,
    )?;
    if let Ok(reg) = (crate::Vm {}).x_regs() {
        reg[..terms.len()].copy_from_slice(terms);
    }
    Some(crate::bif_table::trap_export(usize::from(bif.index)))
}

/// `BIF_ERROR` from a native BIF body: writes only `freason`, `fvalue` and `ftrace` and
/// returns THE_NON_VALUE. `handle_error` → `save_stacktrace` builds the top frame from
/// `bif_mfa` (`c_p->current`) and the argument registers; an `error_info` cause travels in
/// `fvalue` with `EXF_HAS_EXT_INFO`. An exception the process cannot catch (an exit signal
/// to itself) kills its catches first.
// Port of erts/emulator/beam/bif.h (BIF_ERROR, ERTS_BIF_EXITED: KILL_CATCHES), bif.c
// (raise_3: `c_p->ftrace`) and beam_common.c (save_stacktrace, EXF_HAS_EXT_INFO), OTP-29.1.1.
pub(crate) fn bif_error(process: &mut crate::Process, trap: crate::exceptions::Trap) -> u64 {
    use crate::stacktrace::{BifErrorInfo, TopFrame};
    if trap.untrappable {
        // `KILL_CATCHES(p)`: `handle_error` finds no catch, on either resolver.
        process.heap.abi.catches = 0;
    }
    let (freason, fvalue, ftrace) = match (&trap.top, trap.trace) {
        (
            Some(
                TopFrame::Bif {
                    info: BifErrorInfo::Cause(cause),
                    ..
                }
                | TopFrame::BifRegisters {
                    info: BifErrorInfo::Cause(cause),
                    ..
                },
            ),
            _,
        ) => (
            arinsal_beamasm::exc::EXC_BADARG | arinsal_beamasm::exc::EXF_HAS_EXT_INFO,
            *cause,
            0,
        ),
        (_, Some(trace)) => (
            crate::stacktrace::class_to_freason(Some(trap.class)),
            trap.reason,
            crate::native_hooks::raw(trace),
        ),
        (_, None) => (
            crate::stacktrace::class_to_freason(Some(trap.class)),
            trap.reason,
            0,
        ),
    };
    process.heap.abi.exc.freason = freason;
    process.heap.abi.exc.fvalue = crate::native_hooks::raw(fvalue);
    process.heap.abi.ftrace = ftrace;
    0
}

/// Store a bit-syntax error and its extended map in the process failure words.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:911-1010 (`beam_jit_bs_construct_fail_info`), OTP-29.1.1.
pub(crate) fn set_native_error_info(
    process: &mut crate::Process,
    reason: &str,
    info: Option<Box<arinsal_etf::OwnedTerm>>,
) {
    process.heap.abi.exc.freason = match reason {
        "badarg" => arinsal_beamasm::exc::EXC_BADARG,
        "system_limit" => arinsal_beamasm::exc::EXC_SYSTEM_LIMIT,
        _ => arinsal_beamasm::exc::EXC_ERROR,
    };
    let Some(info) = info else {
        process.heap.abi.exc.fvalue = crate::native_hooks::raw(crate::atom_cache::put(reason));
        return;
    };
    let Ok(info) = arinsal_term::from_owned(
        &info,
        &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
    ) else {
        crate::native_hooks::set_error(process, "system_limit");
        return;
    };
    process.heap.abi.exc.freason |= arinsal_beamasm::exc::EXF_HAS_EXT_INFO;
    process.heap.abi.exc.fvalue = crate::native_hooks::raw(info);
}

/// Raises `{badfun,Fun}` or `{badarity,{Fun,Args}}` for a native fun call.
// Port of erts/emulator/beam/beam_common.c:750-770 (expand_error_value) and
// erts/emulator/beam/jit/arm/instr_fun.cpp:84-100, OTP-29.1.1.
#[cfg(target_arch = "aarch64")]
fn set_call_fun_error(
    process: &mut crate::Process,
    registers: &mut arinsal_beamasm::SchedulerRegisters,
    fun: Term,
    arity: u32,
) {
    let arity = arity as usize;
    if arity >= crate::proc_create::MAX_REG {
        crate::native_hooks::set_error(process, "system_limit");
        return;
    }
    // `apply/2` may pass more arguments than the module's registers (erts raises badarity with
    // all of them): the scheduler array holds them.
    registers.x_reg_array[arity] = fun;
    match crate::funs::call_error_reason(
        process,
        &mut registers.x_reg_array,
        fun,
        arity,
        Term::NON_VALUE,
    ) {
        Ok(reason) => {
            process.heap.abi.exc.freason = arinsal_beamasm::exc::EXC_ERROR;
            process.heap.abi.exc.fvalue = crate::native_hooks::raw(reason);
        }
        Err(_) => crate::native_hooks::set_error(process, "system_limit"),
    }
}

/// `exception_tag[GET_EXC_CLASS(freason)]`: the class of any raised `freason`.
// Port of erts/emulator/beam/error.h (GET_EXC_CLASS) and beam_common.c (handle_error:
// `exception_tag[GET_EXC_CLASS(c_p->freason)]`), OTP-29.1.1.
#[inline]
pub(crate) fn get_exc_class(freason: u64) -> arinsal_term::exc::Class {
    match arinsal_term::exc::exc_class(freason) {
        arinsal_beamasm::exc::EXTAG_EXIT => arinsal_term::exc::Class::Exit,
        arinsal_beamasm::exc::EXTAG_THROWN => arinsal_term::exc::Class::Throw,
        _ => arinsal_term::exc::Class::Error,
    }
}

/// The `exception_tag` entry stored in X3 before `next_catch` inspects the stack.
// Port of erts/emulator/beam/beam_common.c:541-544 (`handle_error`), OTP-29.1.1.
pub(crate) fn exception_tag(class: arinsal_term::exc::Class) -> Term {
    let atom = match class {
        arinsal_term::exc::Class::Error => arinsal_term::atoms::ERROR,
        arinsal_term::exc::Class::Exit => arinsal_term::atoms::EXIT,
        arinsal_term::exc::Class::Throw => arinsal_term::atoms::THROW,
    };
    Term::atom(atom)
}

/// Unpacks the `Value = {Reason, Args[, ErrorInfo]}` used by `erlang:error/2,3`; an
/// `ErrorInfo` replaces `c_p->fvalue`.
// Port of erts/emulator/beam/beam_common.c (handle_error, `c_p->freason & EXF_ARGLIST`),
// OTP-29.1.1.
pub(crate) fn unpack_error_arglist(process: &mut crate::Process) -> (Term, Term) {
    use arinsal_term::raw::Tuple;
    let value = crate::native_hooks::from_raw(process.heap.abi.exc.fvalue);
    // erts: `tp = tuple_val(Value)`; only error/2,3 set EXF_ARGLIST, always with a tuple.
    let Ok(tuple) = Tuple::try_from(value) else {
        unreachable!("EXF_ARGLIST without an argument tuple: {value:?}");
    };
    let (Some(reason), Some(args)) = (tuple.get(0), tuple.get(1)) else {
        unreachable!("EXF_ARGLIST tuple arity {}", tuple.arity());
    };
    if tuple.arity() == 3
        && let Some(error_info) = tuple.get(2)
    {
        process.heap.abi.exc.fvalue = crate::native_hooks::raw(error_info);
    }
    (reason, args)
}

/// The error term for `freason`'s exit code. Does not update `c_p->fvalue` or
/// `c_p->freason`.
// Port of erts/emulator/beam/beam_common.c:742-777 (expand_error_value) and :382 (error_atom),
// OTP-29.1.1.
pub(crate) fn expand_error_value(process: &mut crate::Process, freason: u64, value: Term) -> Term {
    use arinsal_term::atoms;
    const ERROR_ATOM: [arinsal_term::Atom; 23] = [
        atoms::INTERNAL_ERROR,
        atoms::NORMAL,
        atoms::INTERNAL_ERROR,
        atoms::BADARG,
        atoms::BADARITH,
        atoms::BADMATCH,
        atoms::FUNCTION_CLAUSE,
        atoms::CASE_CLAUSE,
        atoms::IF_CLAUSE,
        atoms::UNDEF,
        atoms::BADFUN,
        atoms::BADARITY,
        atoms::TIMEOUT_VALUE,
        atoms::NOPROC,
        atoms::NOTALIVE,
        atoms::SYSTEM_LIMIT,
        atoms::TRY_CLAUSE,
        atoms::NOTSUP,
        atoms::BADMAP,
        atoms::BADKEY,
        atoms::BADRECORD,
        atoms::BADFIELD,
        atoms::NOVALUE,
    ];
    // GET_EXC_INDEX: `(x & EXC_INDEXBITS) >> 10`; erts ASSERTs `r < NUMBER_EXIT_CODES`.
    let r = ((freason & arinsal_beamasm::exc::EXC_INDEXBITS) >> 10) as usize;
    match r {
        // Primary exceptions use fvalue as it is.
        0 => value,
        // Some common exceptions: value -> {atom, value}.
        5 | 7 | 10 | 11 | 16 | 18 | 19 | 20 | 21 | 22 => {
            halloc_tuple2(process, Term::atom(ERROR_ATOM[r]), value)
        }
        // Other exceptions just use an atom as descriptor.
        _ => Term::atom(ERROR_ATOM[r]),
    }
}

/// `hp = HAlloc(c_p, 3); TUPLE2(hp, a, b)`: the young heap, else a heap fragment
/// (erts_heap_alloc, utils.c); never fails.
// Port of erts/emulator/beam/erl_vm.h (HAlloc) and erl_term.h (TUPLE2), OTP-29.1.1.
pub(crate) fn halloc_tuple2(process: &mut crate::Process, a: Term, b: Term) -> Term {
    let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
    match arinsal_term::TermBuilder::new(&mut heap).tuple(&[a, b]) {
        Ok(tuple) => tuple,
        Err(error) => unreachable!("HAlloc falls back to a heap fragment: {error:?}"),
    }
}

/// Resolves a fun call that missed the local-dispatch fast path.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:1307-1365
// (beam_jit_handle_unloaded_fun) and instr_fun.cpp:77-140, OTP-29.1.1.
#[cfg(target_arch = "aarch64")]
pub extern "C" fn arinsal_beamasm_fun_resolver(
    header: *mut ProcessHeader,
    fun_raw: u64,
    arity: u32,
    reg: *mut u64,
) -> usize {
    let Some((process, registers)) = crate::native_hooks::enter_runtime_reg(header, reg) else {
        return 0;
    };
    let fun = crate::native_hooks::from_raw(fun_raw);
    let view = crate::native_hooks::fun_view(fun);
    match view {
        Some(arinsal_term::FunRef::Local { entry, .. }) => {
            if u32::from(entry.arity) != arity {
                set_call_fun_error(process, registers, fun, arity);
                return 0;
            }
            let code_ix =
                (registers.active_code_ix as usize).min(arinsal_term::ERTS_NUM_CODE_IX - 1);
            // erts tests `fe->pend_purge_address` first: during a purge the entry's address is
            // `beam_unloaded_fun` even though the old code still exists.
            if entry
                .pend_purge_address
                .load(std::sync::atomic::Ordering::Acquire)
                == 0
                && let Some(target) = entry.fun_code(code_ix)
            {
                return target;
            }
            let export = crate::beam_jit_common::beam_jit_handle_unloaded_fun(
                header,
                reg,
                arity as i32,
                fun_raw,
                code_ix as u32,
            );
            if export == 0 {
                return 0;
            }
            crate::raw::jit_ffi::export_entry(export).address(code_ix)
        }
        Some(arinsal_term::FunRef::Export { entry }) => {
            if fun.fun_arity().map(u32::from) != Some(arity) {
                set_call_fun_error(process, registers, fun, arity);
                return 0;
            }
            // Port of erts/emulator/beam/jit/arm/instr_fun.cpp (emit_i_call_fun: the export's
            // `addresses[code_ix]`), OTP-29.1.1: a stub's address is the export trampoline,
            // which calls the error handler; a process saving calls enters
            // `beam_save_calls_export`. The fragment passes the Export* in ARG1.
            let code_ix = registers.active_code_ix as usize;
            let export = process.runtime.as_ref().and_then(|runtime| {
                runtime
                    .export_entry((entry.module(), entry.function(), entry.arity()), code_ix)
                    .or_else(|| {
                        Some(&**crate::export::export_entry_or_stub((
                            entry.module(),
                            entry.function(),
                            entry.arity(),
                        )))
                    })
            });
            match export {
                Some(export) if std::ptr::eq(export, entry) => export.address(code_ix),
                _ => {
                    // A fun of another node's (or no node's) export entry: the fragment's ARG1
                    // is that entry, not this node's, so it cannot be dispatched through.
                    crate::native_hooks::set_error(process, "undef");
                    0
                }
            }
        }
        None => {
            set_call_fun_error(process, registers, fun, arity);
            0
        }
    }
}

/// A tail apply of error/exit/throw restores the calling function's native CP, so the
/// stacktrace shows the caller. False when the stack could not grow (`system_limit` set).
// Port of erts/emulator/beam/beam_common.c:1345-1427 (apply_bif_error_adjustment), OTP-29.1.1.
fn apply_bif_error_adjustment(
    process: &mut crate::Process,
    registers: &mut arinsal_beamasm::SchedulerRegisters,
    mfa: (arinsal_term::Atom, arinsal_term::Atom, u32),
    return_ip: u64,
    stack_offset: u64,
) -> bool {
    let needs_error_cp = matches!(
        mfa,
        (
            arinsal_term::atoms::ERLANG,
            arinsal_term::atoms::ERROR,
            1..=3
        ) | (arinsal_term::atoms::ERLANG, arinsal_term::atoms::EXIT, 1)
            | (arinsal_term::atoms::ERLANG, arinsal_term::atoms::THROW, 1)
    );
    if return_ip == 0 || !needs_error_cp {
        return true;
    }
    let apply_only = stack_offset == 0;
    let need = (stack_offset as usize / std::mem::size_of::<u64>()).max(1);
    process.ensure_objv(need, &mut registers.x_reg_array[..mfa.2 as usize + 2]);
    let continuation = crate::proc_create::native_continuation_term(return_ip as usize);
    // `apply_only` has no frame of its own: the CP goes into a new slot. Otherwise the frame's
    // CP slot is overwritten before the stack grows.
    let stored = if apply_only {
        let reserved = process.heap.reserve_stack(need);
        reserved && process.heap.stack_set(0, continuation)
    } else {
        let set = process.heap.stack_set(0, continuation);
        set && process.heap.reserve_stack(need)
    };
    if !stored {
        crate::native_hooks::set_error(process, "system_limit");
    }
    stored
}

#[derive(Clone, Copy)]
pub(crate) struct ApplyTarget {
    pub export: *const arinsal_term::ExportEntry,
}

#[derive(Clone, Copy)]
pub(crate) enum ApplyFailure {
    Raise,
    Adjustment,
}

fn apply_error(
    process: &mut crate::Process,
    registers: &mut arinsal_beamasm::SchedulerRegisters,
    module: Term,
    function: Term,
    args: Term,
    freason: u64,
) -> Result<ApplyTarget, ApplyFailure> {
    process.heap.abi.exc.freason = freason;
    registers.x_reg_array[0] = module;
    registers.x_reg_array[1] = function;
    registers.x_reg_array[2] = args;
    Err(ApplyFailure::Raise)
}

fn lookup_apply_export(
    process: &crate::Process,
    mfa: (arinsal_term::Atom, arinsal_term::Atom, u32),
    code_ix: usize,
) -> Option<ApplyTarget> {
    process
        .runtime
        .as_ref()
        .and_then(|runtime| runtime.export_entry(mfa, code_ix))
        .map(|export| ApplyTarget {
            export: std::ptr::from_ref(export),
        })
        .or_else(|| {
            let export = crate::export::export_entry_or_stub(mfa);
            Some(ApplyTarget {
                export: std::ptr::from_ref(&**export),
            })
        })
}

/// Resolves OTP's `fixed_apply` operation for both the x86 C ABI and arm BeamAsm.
// Port of erts/emulator/beam/beam_common.c:1529-1566 (`fixed_apply`), OTP-29.1.1.
pub(crate) fn resolve_fixed_apply(
    process: &mut crate::Process,
    registers: &mut arinsal_beamasm::SchedulerRegisters,
    arity: usize,
    return_ip: u64,
    stack_offset: u64,
) -> Result<ApplyTarget, ApplyFailure> {
    if arity + 1 >= registers.x_reg_array.len() {
        return apply_error(
            process,
            registers,
            Term::NIL,
            Term::NIL,
            Term::NIL,
            arinsal_term::exc::EXC_SYSTEM_LIMIT,
        );
    }
    let module = registers.x_reg_array[arity];
    let function = registers.x_reg_array[arity + 1];
    let (Some(module_atom), Some(function_atom)) = (module.as_atom(), function.as_atom()) else {
        // Port of erts/emulator/beam/beam_common.c:1540-1552 (`fixed_apply` error path).
        process.ensure_objv(arity * 2, &mut registers.x_reg_array[..arity + 2]);
        let (module, function) = (
            registers.x_reg_array[arity],
            registers.x_reg_array[arity + 1],
        );
        let args: smallvec::SmallVec<[Term; 8]> =
            smallvec::SmallVec::from_slice(&registers.x_reg_array[..arity]);
        let Ok(list) =
            arinsal_term::TermBuilder::new(&mut crate::ProcessHeapHandle(&mut process.heap))
                .list_from_iter(args)
        else {
            return apply_error(
                process,
                registers,
                module,
                function,
                Term::NIL,
                arinsal_term::exc::EXC_SYSTEM_LIMIT,
            );
        };
        return apply_error(
            process,
            registers,
            module,
            function,
            list,
            arinsal_term::exc::EXC_BADARG,
        );
    };
    if arity == 3
        && module_atom == arinsal_term::atoms::ERLANG
        && function_atom == arinsal_term::atoms::APPLY
    {
        return resolve_apply(process, registers, return_ip, stack_offset);
    }
    let mfa = (module_atom, function_atom, arity as u32);
    let code_ix = registers.active_code_ix as usize;
    let Some(target) = lookup_apply_export(process, mfa, code_ix) else {
        return apply_error(
            process,
            registers,
            module,
            function,
            Term::NIL,
            arinsal_term::exc::EXC_BADARG,
        );
    };
    if !apply_bif_error_adjustment(process, registers, mfa, return_ip, stack_offset) {
        return Err(ApplyFailure::Adjustment);
    }
    Ok(target)
}

/// Resolves OTP's variable `apply` operation and copies its proper-list arguments to X registers.
// Port of erts/emulator/beam/beam_common.c:1434-1527 (`apply`), OTP-29.1.1.
pub(crate) fn resolve_apply(
    process: &mut crate::Process,
    registers: &mut arinsal_beamasm::SchedulerRegisters,
    return_ip: u64,
    stack_offset: u64,
) -> Result<ApplyTarget, ApplyFailure> {
    let (mut module, mut function, mut args) = (
        registers.x_reg_array[0],
        registers.x_reg_array[1],
        registers.x_reg_array[2],
    );
    // Port of erts/emulator/beam/beam_common.c:1462-1495 (nested apply loop).
    while module.as_atom() == Some(arinsal_term::atoms::ERLANG)
        && function.as_atom() == Some(arinsal_term::atoms::APPLY)
    {
        let Some((nested_module, rest)) = crate::lists::split(args) else {
            break;
        };
        let Some((nested_function, rest)) = crate::lists::split(rest) else {
            break;
        };
        let Some((nested_args, rest)) = crate::lists::split(rest) else {
            break;
        };
        if rest != Term::NIL {
            break;
        }
        (module, function, args) = (nested_module, nested_function, nested_args);
    }
    let (Some(module_atom), Some(function_atom)) = (module.as_atom(), function.as_atom()) else {
        return apply_error(
            process,
            registers,
            module,
            function,
            args,
            arinsal_term::exc::EXC_BADARG,
        );
    };
    let mut arity = 0_usize;
    let mut list = args;
    while let Some((head, tail)) = crate::lists::split(list) {
        // `arity < (MAX_REG - 1)`: the three extra scheduler slots are not argument registers.
        if arity >= crate::proc_create::MAX_REG - 1 {
            return apply_error(
                process,
                registers,
                module,
                function,
                args,
                arinsal_term::exc::EXC_SYSTEM_LIMIT,
            );
        }
        registers.x_reg_array[arity] = head;
        arity += 1;
        list = tail;
    }
    if list != Term::NIL {
        return apply_error(
            process,
            registers,
            module,
            function,
            args,
            arinsal_term::exc::EXC_BADARG,
        );
    }
    let mfa = (module_atom, function_atom, arity as u32);
    let code_ix = registers.active_code_ix as usize;
    let Some(target) = lookup_apply_export(process, mfa, code_ix) else {
        return apply_error(
            process,
            registers,
            Term::atom(module_atom),
            Term::atom(function_atom),
            args,
            arinsal_term::exc::EXC_BADARG,
        );
    };
    if !apply_bif_error_adjustment(process, registers, mfa, return_ip, stack_offset) {
        return Err(ApplyFailure::Adjustment);
    }
    Ok(target)
}
