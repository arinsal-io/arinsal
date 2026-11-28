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
            runtime.with_active_code(|_, tables| {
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
    if let Some(bif) = error_trapped_bif(&trap) {
        process.heap.abi.current = std::ptr::from_ref(bif.mfa()).cast();
    }
    bif_error(process, trap)
}

/// `ERTS_BIF_PREP_ERROR_TRAPPED1/2/3(p, reason, bif, args...)`: a continuation's error names
/// the original BIF, whose arguments go back to X0... The export of that BIF when the error's
/// frame names one; the caller points `c_p->current` at it, as the macro does.
// Port of erts/emulator/beam/bif.h (ERTS_BIF_PREP_ERROR_TRAPPED1/2/3), OTP-29.1.1.
fn error_trapped_bif(trap: &crate::exceptions::Trap) -> Option<&'static arinsal_term::ExportEntry> {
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
            process.heap.halloc_tuple2(Term::atom(ERROR_ATOM[r]), value)
        }
        // Other exceptions just use an atom as descriptor.
        _ => Term::atom(ERROR_ATOM[r]),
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
        .export_entry(mfa, code_ix)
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
