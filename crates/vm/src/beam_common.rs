//! Process exception and map helpers called by generated BeamAsm code.
//!
//! Port of erts/emulator/beam/beam_common.c, OTP-29.1.1.

use crate::Process;
use arinsal_beamasm::ProcessHeader;
use arinsal_maps::MapError;
use arinsal_term::{ErtsCodeMfa, ExportEntry, Term, TermBuilder, atoms, exc};

mod raw;
#[cfg(test)]
use raw::{
    erts_gc_new_map, erts_gc_new_small_map_lit, erts_gc_update_map_assoc,
    erts_gc_update_map_assoc_owned, erts_gc_update_map_exact, erts_gc_update_map_exact_owned,
    erts_maps_put_owned, erts_maps_update_owned,
};

/// `erts_proc_sched_data(c_p)->registers->x_reg_array`: the X register array of the scheduler
/// running `c_p`, which `BIF_TRAPn` and `ERTS_BIF_PREP_TRAPn` write while the process runs.
// Port of erts/emulator/beam/bif.h:343-434 (ERTS_BIF_PREP_TRAP1..4, BIF_TRAP1..4: `Eterm* reg =
// erts_proc_sched_data((p))->registers->x_reg_array.d`), OTP-29.1.1.
pub(crate) fn erts_proc_sched_x_reg_array<'a>(c_p: &Process) -> &'a mut [Term] {
    crate::erts_proc_sched_data_ref(c_p, erts_sched_x_reg_array)
        .expect("a running process has esdp->registers")
}

/// `esdp->registers->x_reg_array.d`: the X register array of scheduler `esdp`, normal or dirty.
// Port of erts/emulator/beam/erl_process.h (ErtsSchedulerData.registers), OTP-29.1.1.
pub(crate) fn erts_sched_x_reg_array<'a>(esdp: &crate::ErtsSchedulerData) -> &'a mut [Term] {
    let (reg, _) = crate::erts_sched_registers(esdp).x_reg_array_ptr();
    &mut crate::proc_create::raw::registers_at(reg.cast()).x_reg_array[..]
}

/// Whether a tail apply (`i` is set) enters a BIF that `apply_bif_error_adjustment` covers.
// Port of erts/emulator/beam/beam_common.c:1384-1390 (apply_bif_error_adjustment), OTP-29.1.1.
#[inline(always)]
fn is_bif_error_tail_apply(export: &ExportEntry, i: u64) -> bool {
    use crate::bif_table::bif_index;
    const BIF_ERROR_1: i32 = bif_index("erlang", "error", 1) as i32;
    const BIF_ERROR_2: i32 = bif_index("erlang", "error", 2) as i32;
    const BIF_ERROR_3: i32 = bif_index("erlang", "error", 3) as i32;
    const BIF_EXIT_1: i32 = bif_index("erlang", "exit", 1) as i32;
    const BIF_THROW_1: i32 = bif_index("erlang", "throw", 1) as i32;

    // `I` is only set when the apply is a tail call.
    i != 0
        && matches!(
            export.bif_number(),
            BIF_ERROR_1 | BIF_ERROR_2 | BIF_ERROR_3 | BIF_EXIT_1 | BIF_THROW_1
        )
}

/// A tail apply of `error`, `exit` or `throw` pushes the calling function's continuation
/// pointer, so that the stacktrace of the BIF's exception starts in the caller.
// Port of erts/emulator/beam/beam_common.c:1344-1431 (apply_bif_error_adjustment), OTP-29.1.1.
#[inline(always)]
fn apply_bif_error_adjustment(
    p: &mut crate::CP<'_>,
    export: &ExportEntry,
    reg: &mut [Term],
    arity: usize,
    i: u64,
    stack_offset: u64,
) {
    use crate::raw::beam_common_ffi::write_word;
    if !is_bif_error_tail_apply(export, i) {
        return;
    }
    let apply_only = stack_offset == 0;
    let mut need = stack_offset as usize / std::mem::size_of::<u64>();
    if need == 0 {
        need = arinsal_term::erts_cp_size();
    }
    if p.heap().heap_words_left() < need {
        p.erts_garbage_collect(need, &mut reg[..arity + 1]);
    }
    // `i_apply_only` pushes the frame. An `i_apply_last_*` instruction discards `stack_offset`
    // bytes after this, so the continuation pointer is written first and a dummy frame added.
    let stop = p.heap().abi.stop;
    let new_stop = stop.wrapping_sub(need);
    let top = if apply_only { new_stop } else { stop };
    match arinsal_term::erts_frame_layout() {
        arinsal_term::ErtsFrameLayout::Ra => {
            write_word(top, i);
        }
        arinsal_term::ErtsFrameLayout::FpRa => {
            write_word(top, p.heap().abi.frame_pointer() as u64);
            write_word(top.wrapping_add(1), i);
            p.heap_mut().abi.set_frame_pointer(top);
        }
    }
    p.heap_mut().abi.stop = new_stop;
}

/// The `error2` exit of `apply` and `fixed_apply`: the exception's arguments are left in
/// `reg[0..3]` and no export is returned.
// Port of erts/emulator/beam/beam_common.c:1449-1458 (`apply`, `error2`), OTP-29.1.1.
fn apply_error(
    p: &mut crate::CP<'_>,
    reg: &mut [Term],
    module: Term,
    function: Term,
    args: Term,
    freason: u64,
) -> Option<&'static ExportEntry> {
    p.heap_mut().abi.exc.freason = freason;
    reg[0] = module;
    reg[1] = function;
    reg[2] = args;
    None
}

/// `erlang:apply/3`: `reg[0..3]` hold the module, function and argument list. Returns the
/// export to call with the arguments in X registers, or null with the exception set.
// Port of erts/emulator/beam/beam_common.c:1433-1526 (apply), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn apply(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
    stack_offset: u64,
) -> Option<&'static ExportEntry> {
    let p = &mut crate::CP::bif_p(c_p);
    let reg = &mut crate::proc_create::raw::registers_at(reg).x_reg_array;
    let (mut module, mut function, mut args) = (reg[0], reg[1], reg[2]);

    if !function.is_atom() {
        return apply_error(p, reg, module, function, args, exc::EXC_BADARG);
    }
    loop {
        if !module.is_atom() {
            return apply_error(p, reg, module, function, args, exc::EXC_BADARG);
        }
        if module != Term::atom(atoms::ERLANG) || function != Term::atom(atoms::APPLY) {
            break;
        }
        // Adjust for multiple apply of apply/3.
        let Some((m, a)) = crate::lists::split(args) else {
            break;
        };
        let Some((f, a)) = crate::lists::split(a) else {
            break;
        };
        let Some((a, Term::NIL)) = crate::lists::split(a) else {
            break;
        };
        (module, function, args) = (m, f, a);
        if !function.is_atom() {
            return apply_error(p, reg, module, function, args, exc::EXC_BADARG);
        }
    }
    let mut tmp = args;
    let mut arity = 0_usize;
    while let Some((head, tail)) = crate::lists::split(tmp) {
        if arity >= crate::proc_create::MAX_REG - 1 {
            return apply_error(p, reg, module, function, args, exc::EXC_SYSTEM_LIMIT);
        }
        reg[arity] = head;
        arity += 1;
        tmp = tail;
    }
    if tmp != Term::NIL {
        return apply_error(p, reg, module, function, args, exc::EXC_BADARG);
    }
    let export = crate::export::applied_export(&ErtsCodeMfa {
        module,
        function,
        arity,
    });
    apply_bif_error_adjustment(p, export, reg, arity, i, stack_offset);
    Some(export)
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ApplyFn = apply;

/// `Module:Function(Args...)` of a fixed arity: the arguments are in `reg[0..arity]`, followed
/// by the module and the function. Returns as [`apply`].
///
/// An export this scheduler applied lately is returned at once (docs/runtime/dynamic-apply.md):
/// its MFA proves that both terms are atoms. `erlang:apply/3` is never among them, since
/// `apply` and `find_fixed_apply` unwrap it before they look up an export.
// Port of erts/emulator/beam/beam_common.c:1528-1566 (fixed_apply), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn fixed_apply(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    arity: u64,
    i: u64,
    stack_offset: u64,
) -> Option<&'static ExportEntry> {
    let registers = &crate::proc_create::raw::registers_at(reg).x_reg_array;
    let arity_ix = arity as usize;
    let export = crate::export::remembered_export(&ErtsCodeMfa {
        module: registers[arity_ix],
        function: registers[arity_ix + 1],
        arity: arity_ix,
    });
    match export {
        Some(export) if !is_bif_error_tail_apply(export, i) => Some(export),
        _ => find_fixed_apply(c_p, reg, arity, i, stack_offset),
    }
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::FixedApplyFn = fixed_apply;

/// The checks, the export table lookup and the BIF adjustment of `fixed_apply`.
// Port of erts/emulator/beam/beam_common.c:1528-1566 (fixed_apply), OTP-29.1.1.
#[inline(never)]
extern "C" fn find_fixed_apply(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    arity: u64,
    i: u64,
    stack_offset: u64,
) -> Option<&'static ExportEntry> {
    let p = &mut crate::CP::bif_p(c_p);
    let registers = &mut crate::proc_create::raw::registers_at(reg).x_reg_array;
    let arity = arity as usize;
    let module = registers[arity]; // The THIS pointer already in place.
    let function = registers[arity + 1];

    if !function.is_atom() || !module.is_atom() {
        let bad_args = crate::stacktrace::make_arglist(p, registers.as_ptr().cast(), arity);
        return apply_error(p, registers, module, function, bad_args, exc::EXC_BADARG);
    }
    // Handle apply of apply/3.
    if module == Term::atom(atoms::ERLANG) && function == Term::atom(atoms::APPLY) && arity == 3 {
        return apply(c_p, reg, i, stack_offset);
    }
    let export = crate::export::applied_export(&ErtsCodeMfa {
        module,
        function,
        arity,
    });
    apply_bif_error_adjustment(p, export, registers, arity, i, stack_offset);
    Some(export)
}

/// Copy live X registers into `arg_reg`, fetch, maybe hibernate-GC, maybe clear ACTIVE, set
/// `F_HIBERNATE_SCHED`.
// Port of erts/emulator/beam/beam_common.c:1568-1602 (`erts_hibernate`), OTP-29.1.1.
pub(crate) fn erts_hibernate(p: &mut crate::CP<'_>, regs: &mut [Term], arity: usize) {
    // `if (arity <= max_default_arg_reg && c_p->arg_reg != c_p->def_arg_reg)` free it.
    p.hibernate_shrink_arg_reg(arity);
    p.heap_mut().abi.arity = arity as u8;
    p.copy_out_registers(regs);

    let p = p.as_ptr();
    use crate::proc_create::raw;
    // `erts_proc_lock(MSGQ|STATUS)`; `if (!erts_proc_sig_fetch(c_p))` collect and maybe
    // clear `ERTS_PSFLG_ACTIVE`. Fetch returns `sig_qs.mq_len`.
    if raw::hibernate_mq_empty_after_fetch(p, false) {
        raw::set_process_fvalue(p, Term::NIL);
        raw::erts_garbage_collect_hibernate(p);
        raw::hibernate_mq_empty_after_fetch(p, true);
    }

    raw::set_process_flag(p, arinsal_term::pflags::F_HIBERNATE_SCHED, true);
}

pub(crate) fn set_map_error(p: &mut crate::CP<'_>, error: MapError) -> Term {
    match error {
        MapError::Badmap(map) => {
            p.heap_mut().abi.exc.freason = exc::EXC_BADMAP;
            p.heap_mut().abi.exc.fvalue = map;
        }
        MapError::Badkey(key) => {
            p.heap_mut().abi.exc.freason = exc::EXC_BADKEY;
            p.heap_mut().abi.exc.fvalue = key;
        }
        MapError::Badarg(value) => {
            p.heap_mut().abi.exc.freason = exc::EXC_BADARG;
            p.heap_mut().abi.exc.fvalue = value;
        }
    }
    Term::NON_VALUE
}

fn set_system_limit(p: &mut crate::CP<'_>) -> u64 {
    p.heap_mut().abi.exc.freason = exc::EXC_SYSTEM_LIMIT;
    p.heap_mut().abi.exc.fvalue = Term::atom(arinsal_term::atoms::SYSTEM_LIMIT);
    Term::NON_VALUE.tagged_word()
}

/// Resolves the exception of `c_p` to its catch handler, or returns zero when the scheduler
/// must exit it. The one entry of generated code on both targets (x86 `raise_exception_shared`
/// / `process_exit`, the arm raise fragments).
// Port of erts/emulator/beam/beam_common.c:449-570 (handle_error), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn handle_error(
    c_p: *mut ProcessHeader,
    pc: usize,
    reg: *mut u64,
    bif_mfa: *const arinsal_term::ErtsCodeMfa,
) -> usize {
    let p = &mut crate::CP::bif_p(c_p);
    // Beyond erts (map token): a raise hands the frame's values (arguments,
    // `{badmatch, V}`, a handler's variables) to code no linearity proof covers.
    p.heap_mut().abi.clear_map_callers();
    let mut value = p.heap().abi.exc.fvalue;
    let mut args = Term::atom(atoms::TRUE);
    debug_assert_ne!(p.heap().abi.exc.freason, exc::TRAP);

    let (mut pc, mut bif_info) = (pc, bif_mfa as usize as u64);
    // Port of erts/emulator/beam/beam_common.c:458-459 (handle_error), OTP-29.1.1.
    if p.heap().abi.exc.freason & arinsal_term::exc::EXF_RESTORE_NFUNC != 0 {
        crate::erl_nfunc_sched::erts_nfunc_restore_error(p, &mut pc, reg, &mut bif_info);
    }
    p.heap_mut().abi.i = arinsal_term::ErtsCodePtr::from_addr(pc);
    // Port of erts/emulator/beam/beam_common.c:470-495 (handle_error: an EXF_ARGLIST Value
    // is `{Reason, Args[, ErrorInfo]}`), OTP-29.1.1.
    if p.heap().abi.exc.freason & exc::EXF_ARGLIST != 0 {
        let tuple = arinsal_term::raw::Tuple::try_from(value).expect("EXF_ARGLIST tuple");
        value = tuple.get(0).expect("EXF_ARGLIST reason");
        args = tuple.get(1).expect("EXF_ARGLIST arguments");
        match tuple.arity() {
            2 => {}
            3 => {
                debug_assert_ne!(p.heap().abi.exc.freason & exc::EXF_HAS_EXT_INFO, 0);
                p.heap_mut().abi.exc.fvalue = tuple.get(2).expect("error/3 information");
            }
            arity => unreachable!("EXF_ARGLIST tuple arity {arity}"),
        }
    }
    // Port of erts/emulator/beam/beam_common.c:505-507 (handle_error: save_stacktrace when
    // EXF_SAVETRACE is set), OTP-29.1.1.
    if p.heap().abi.exc.freason & exc::EXF_SAVETRACE != 0 {
        // `save_stacktrace(c_p, pc, reg, bif_mfa, Args)`.
        crate::stacktrace::save_stacktrace(
            p,
            pc,
            reg,
            bif_info as *const arinsal_term::ErtsCodeMfa,
            args,
        );
    }
    // Port of erts/emulator/beam/beam_common.c:509-515 (handle_error: throws that are not
    // caught are turned into 'nocatch' errors), OTP-29.1.1.
    if p.heap().abi.exc.freason & exc::EXF_THROWN != 0 && p.heap().abi.catches == 0 {
        value = p
            .heap_mut()
            .halloc_tuple2(Term::atom(arinsal_term::atoms::NOCATCH), value);
        p.heap_mut().abi.exc.freason = exc::EXC_ERROR;
    }
    // Port of erts/emulator/beam/beam_common.c:517-525 (handle_error: expand the error term,
    // stabilize the flags with PRIMARY_EXCEPTION, clear fvalue), OTP-29.1.1.
    value = crate::native_helpers::expand_error_value(p, p.heap().abi.exc.freason, value);
    p.heap_mut().abi.exc.freason = exc::primary_exception(p.heap().abi.exc.freason);
    p.heap_mut().abi.exc.fvalue = Term::NIL;
    if (p.heap().abi.catches > 0 || p.heap().abi.return_trace_frames > 0)
        && p.heap().abi.exc.freason & exc::EXF_PANIC == 0
    {
        // `handle_error` publishes the exception registers before `next_catch` can trace a
        // frame, so every exception event reads the same class and reason as the handler.
        crate::raw::beam_common_ffi::write_error_registers(
            reg,
            value,
            p.heap().abi.ftrace,
            p.heap().abi.exc.freason,
        );
        let handler = crate::native_bridge::next_catch(p, reg);
        if handler != 0 {
            if arinsal_term::erts_frame_layout() == arinsal_term::ErtsFrameLayout::FpRa {
                let saved_fp = crate::raw::beam_common_ffi::read_word(p.heap().abi.stop, 0);
                p.heap_mut().abi.set_frame_pointer(saved_fp as *mut u64);
            }
            p.heap_mut().abi.stop = p.heap().abi.stop.wrapping_add(arinsal_term::erts_cp_size());
            p.heap_mut().abi.ftrace = Term::NIL;
            return handler;
        }
        if p.heap().abi.catches > 0 {
            crate::natives::node::erts_exit_dump("Catch not found");
        }
    }
    terminate_proc(p, value);
    0
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::HandleErrorFn = handle_error;

/// Terminates `c_p`, whose exception found no catch: an error gets its symbolic stacktrace
/// (`add_stacktrace`), an EXF_LOG exception is logged, then `erts_do_exit_process`. The
/// generated code goes to `do_schedule` once `handle_error` returns NULL.
// Port of erts/emulator/beam/beam_common.c:685-725 (terminate_proc), OTP-29.1.1.
#[inline(never)]
fn terminate_proc(p: &mut crate::CP<'_>, mut value: Term) {
    let freason = p.heap().abi.exc.freason;
    if crate::native_helpers::get_exc_class(freason) == exc::Class::Error {
        value = add_stacktrace_term(p, value, p.heap().abi.ftrace);
    }
    p.heap_mut().abi.ftrace = Term::NIL;

    if freason & exc::EXF_LOG != 0 {
        let pid = p.process().self_pid().expect("terminate_proc has a pid");
        let mut args = p.heap_mut().halloc(2).cons_at(value, Term::NIL);
        let format = if crate::node_tables::is_alive() {
            let node = Term::atom(arinsal_term::this_node().0);
            args = p.heap_mut().halloc(2).cons_at(node, args);
            "Error in process ~p on node ~p with exit value:~n~p~n"
        } else {
            "Error in process ~p with exit value:~n~p~n"
        };
        args = p.heap_mut().halloc(2).cons_at(Term::from(pid), args);
        crate::utils::send_error_term_to_logger(p.heap().abi.group_leader, format, args);
    }
    // No live registers.
    p.heap_mut().abi.arity = 0;
    p.erts_do_exit_process(value);
}

/// Finds the error-handler export and builds its three arguments in the X registers.
// Port of erts/emulator/beam/beam_common.c:1294-1345 (call_error_handler), OTP-29.1.1.
#[unsafe(export_name = "call_error_handler")]
pub extern "C" fn call_error_handler_abi(
    c_p: *mut ProcessHeader,
    mfa: *const arinsal_term::ErtsCodeMfa,
    reg: *mut Term,
    func: Term,
) -> usize {
    let mfa_pointer = mfa;
    let Some(mfa) = crate::raw::beam_common_ffi::code_mfa(mfa_pointer as usize as u64) else {
        return 0;
    };
    let p = &mut crate::CP::bif_p(c_p);
    let registers = crate::proc_create::raw::registers_at(reg.cast());
    let Some(function) = func.as_atom() else {
        return 0;
    };
    call_error_handler_core(p, registers, mfa, mfa_pointer, function)
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::CallErrorHandlerFn = call_error_handler_abi;

/// Implements the lookup and argument setup shared with the current ARM trampoline ABI.
// Port of erts/emulator/beam/beam_common.c:1308-1345 (call_error_handler), OTP-29.1.1.
pub(crate) fn call_error_handler_core(
    p: &mut crate::CP<'_>,
    registers: &mut arinsal_beamasm::SchedulerRegisters,
    mfa: (arinsal_term::Atom, arinsal_term::Atom, u32),
    mfa_pointer: *const arinsal_term::ErtsCodeMfa,
    function: arinsal_term::Atom,
) -> usize {
    let handler = crate::proc_create::raw::erts_psd_get_term(
        p.process().psd(),
        crate::proc_create::raw::ERTS_PSD_ERROR_HANDLER,
    )
    .and_then(Term::as_atom)
    .unwrap_or(arinsal_term::atoms::ERROR_HANDLER);
    let mfa_template = crate::export::export_template((handler, function, 3));
    let Some(handler_export) =
        crate::export::find_function(&mfa_template, crate::code_ix::erts_active_code_ix())
    else {
        if !mfa_pointer.is_null() {
            p.heap_mut().abi.current = mfa_pointer;
        }
        p.heap_mut().abi.exc.freason = exc::EXC_UNDEF;
        return 0;
    };
    let arity = mfa.2 as usize;
    if registers.x_reg_array.len() < arity {
        set_system_limit(p);
        return 0;
    }
    // beam_common.c:1322-1326: `if (HeapWordsLeft(p) < sz) erts_garbage_collect(p, sz, reg, arity)`.
    let sz = arity.saturating_mul(2);
    if p.heap().heap_words_left() < sz {
        p.erts_garbage_collect(sz, &mut registers.x_reg_array[..arity]);
    }
    let args: smallvec::SmallVec<[Term; 8]> =
        smallvec::SmallVec::from_slice(&registers.x_reg_array[..arity]);
    let args = TermBuilder::new(&mut crate::ProcessHeapHandle(p.heap_mut())).list_from_iter(args);
    registers.x_reg_array[0] = Term::atom(mfa.0);
    registers.x_reg_array[1] = Term::atom(mfa.1);
    registers.x_reg_array[2] = args;
    std::ptr::from_ref(handler_export) as usize
}

/// Whether the MFA is a BIF or an instruction exposed as a BIF.
// Port of erts/emulator/beam/beam_common.c:2359 (erts_is_builtin), OTP-29.1.1.
#[inline(never)]
pub(crate) fn erts_is_builtin(module: Term, function: Term, arity: i32) -> bool {
    if module == Term::atom(atoms::ERLANG)
        && ((function == Term::atom(atoms::APPLY) && matches!(arity, 2 | 3))
            || (function == Term::atom(atoms::YIELD) && arity == 0))
    {
        return true;
    }

    let mfa = ErtsCodeMfa {
        module,
        function,
        arity: arity as usize,
    };
    crate::export::find_export_entry(&mfa, arinsal_term::code_ix::erts_active_code_ix_nob())
        .is_some_and(|export| export.bif_number() != -1)
}

// Port of erts/emulator/beam/beam_common.c:731-735 (add_stacktrace), OTP-29.1.1.
fn add_stacktrace_term(p: &mut crate::CP<'_>, value: Term, exception: Term) -> Term {
    let trace = crate::stacktrace::build_stacktrace(p, exception);
    p.heap_mut().halloc_tuple2(value, trace)
}

/// Adds the symbolic stacktrace to an error value.
#[unsafe(no_mangle)]
pub extern "C" fn add_stacktrace(c_p: *mut ProcessHeader, value: Term, exception: Term) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    add_stacktrace_term(p, value, exception)
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::AddStacktraceFn = add_stacktrace;

/// Restores the primary exception bits from a saved stacktrace.
// Port of erts/emulator/beam/beam_common.c:1089-1097 (erts_sanitize_freason), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_sanitize_freason(c_p: *mut ProcessHeader, exception: Term) {
    let exc = crate::raw::beam_common_ffi::exception_fields(c_p);
    exc.freason = crate::stacktrace::raw_freason(exception)
        .map(arinsal_term::exc::primary_exception)
        .unwrap_or(arinsal_beamasm::exc::EXC_ERROR);
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsSanitizeFreasonFn =
    erts_sanitize_freason;

/// Generic fallback lookup for non-immediate keys.
// Port of erts/emulator/beam/beam_common.c:1775-1808 (get_map_element), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn get_map_element(map: Term, key: Term) -> Term {
    match arinsal_maps::get(map, key) {
        Ok(Some(value)) => value,
        Ok(None) | Err(_) => Term::NON_VALUE,
    }
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::GetMapElementFn = get_map_element;

/// Generic fallback lookup using a compiler supplied internal key hash.
// Port of erts/emulator/beam/beam_common.c:1810-1861 (get_map_element_hash), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn get_map_element_hash(map: Term, key: Term, hash: u64) -> Term {
    match arinsal_maps::get_with_hash(map, key, hash) {
        Ok(Some(value)) => value,
        Ok(None) | Err(_) => Term::NON_VALUE,
    }
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::GetMapElementHashFn = get_map_element_hash;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::erl_map::{erts_maps_get, erts_maps_put, erts_maps_update};
    use similar_asserts::assert_eq;

    #[test]
    fn owned_map_stores_follow_the_flatmap_size_limit() {
        crate::boot::init_test_node();
        // Keep the growing maps on the young heap so this measures the size and key rules.
        let mut process =
            crate::EmptyProcess::with_heap(arinsal_term::ProcessHeap::with_words(16384));
        let empty = arinsal_maps::erts_empty_map();
        let addr = (empty.word() & !7) as usize;
        let abi = &process.heap.abi;
        assert!(addr < abi.high_water.addr() || addr >= abi.htop.addr());
        assert!(empty.is_literal());

        let small = |n| Term::small(n).unwrap();
        let mut checkpoints = Vec::new();
        let mut map = empty;
        let mut stores = 0;
        for n in 0..=100 {
            if n > 0 {
                let grown = erts_maps_put_owned(process.native_header(), small(n), small(n), map);
                assert_ne!(grown, map, "inserting key {n} must allocate");
                map = grown;
                assert_eq!(map.is_hashmap(), n > 32, "representation at size {n}");
            }
            assert_eq!(arinsal_maps::size(map), Ok(n as usize));

            let key = small(n);
            let value = small(-n);
            let words = process.heap.used_words();
            let mut result = Term::NON_VALUE;
            let found =
                erts_maps_update_owned(process.native_header(), key, value, map, &mut result);
            assert_eq!(found, i32::from(n > 0));
            if n > 0 {
                // A changed value can return the same term only if the owned update stored it.
                let stored = result == map;
                stores += usize::from(stored);
                assert_eq!(stored, n <= 32, "existing key at size {n}");
                assert_eq!(get_map_element(result, key), value);
                if stored {
                    assert_eq!(process.heap.used_words(), words);
                }
                map = result;
            }
            if matches!(n, 0 | 10 | 32 | 33 | 100) {
                checkpoints.push((n, stores));
                for key in 1..=n {
                    assert_eq!(get_map_element(map, small(key)), small(-key));
                }
            }
        }
        assert_eq!(
            checkpoints,
            [(0, 0), (10, 10), (32, 32), (33, 32), (100, 32)]
        );
        assert_eq!(arinsal_maps::size(empty), Ok(0));
        assert_eq!(arinsal_term::size_object(empty), 3);
    }

    /// The token-checked updates (docs/runtime/maps-in-place-update.md) write a flatmap only when it
    /// is the process's token block and holds every key, store nothing before every key is
    /// found, leave any other source to the stock update, and make the stock update's fresh
    /// flatmap the token.
    #[test]
    fn owned_map_updates_write_only_flatmaps_holding_every_key() {
        let mut process = crate::boot::test_empty_process();
        let mut registers = arinsal_beamasm::SchedulerRegisters::default();
        let reg: *mut Term = registers.x_reg_array.as_mut_ptr().cast();
        let small = |value| Term::small(value).unwrap();
        let data = [1, 1, 2, 2, 3, 3].map(small);
        let built = erts_gc_new_map(process.native_header(), reg, 0, 6, data.as_ptr());
        let values = |map| [1, 2, 3].map(|k| get_map_element(map, small(k)));

        // A source that is not the token is copied, and the copy becomes the token. The vector
        // updates read their source from `X[live]`.
        assert_eq!(process.heap.abi.uniq_map, 0);
        registers.x_reg_array[0] = built;
        let reg: *mut Term = registers.x_reg_array.as_mut_ptr().cast();
        let data = [1, 10, 3, 30].map(small);
        let map = erts_gc_update_map_exact_owned(process.native_header(), reg, 0, 4, data.as_ptr());
        assert_ne!(map, built);
        assert_eq!(values(built), [1, 2, 3].map(small));
        assert_eq!(process.heap.abi.uniq_map, map.word());
        let words = process.heap.used_words();

        registers.x_reg_array[0] = map;
        let reg: *mut Term = registers.x_reg_array.as_mut_ptr().cast();
        let data = [1, 11, 3, 33].map(small);
        let updated =
            erts_gc_update_map_exact_owned(process.native_header(), reg, 0, 4, data.as_ptr());
        assert_eq!(updated, map);
        assert_eq!(values(map), [11, 2, 33].map(small));
        assert_eq!(process.heap.used_words(), words);

        // A missing second key: the first one is not stored, the stock update raises.
        let data = [1, 9, 4, 4].map(small);
        let missing =
            erts_gc_update_map_exact_owned(process.native_header(), reg, 0, 4, data.as_ptr());
        assert_eq!(missing, Term::NON_VALUE);
        assert_eq!(process.heap.abi.exc.freason, exc::EXC_BADKEY);
        assert_eq!(values(map), [11, 2, 33].map(small));

        // A new key: the stock update copies, the source keeps its values.
        let data = [2, 20, 5, 5].map(small);
        let grown =
            erts_gc_update_map_assoc_owned(process.native_header(), reg, 0, 4, data.as_ptr());
        assert_ne!(grown, map);
        assert_eq!(values(map), [11, 2, 33].map(small));
        assert_eq!(values(grown), [11, 20, 33].map(small));
        assert_eq!(get_map_element(grown, small(5)), small(5));
        assert!(process.heap.used_words() > words);
        assert_eq!(process.heap.abi.uniq_map, grown.word());
        // The cases below update `map` as the token block again.
        process.heap.abi.uniq_map = map.word();

        let words = process.heap.used_words();
        let single = erts_maps_put_owned(process.native_header(), small(2), small(22), map);
        assert_eq!(single, map);
        let mut single = Term::NON_VALUE;
        assert_eq!(
            erts_maps_update_owned(
                process.native_header(),
                small(3),
                small(3),
                map,
                &mut single
            ),
            1,
        );
        assert_eq!(single, map);
        assert_eq!(values(map), [11, 22, 3].map(small));
        assert_eq!(process.heap.used_words(), words);
        let mut single = Term::NON_VALUE;
        assert_eq!(
            erts_maps_update_owned(
                process.native_header(),
                small(7),
                small(7),
                map,
                &mut single
            ),
            0,
        );
        assert_eq!(single, Term::NON_VALUE);

        // Below the high-water mark (data a collection kept) an immediate or a literal is
        // still stored (`all_safe`), a heap term never is.
        process.heap.abi.high_water = process.heap.abi.htop;
        let stored = erts_maps_put_owned(process.native_header(), small(1), small(100), map);
        assert_eq!(stored, map);
        let literal = arinsal_maps::erts_empty_map();
        let data = [1, 101, 2, 0].map(small);
        let data = [data[0], data[1], data[2], literal];
        let stored =
            erts_gc_update_map_exact_owned(process.native_header(), reg, 0, 4, data.as_ptr());
        assert_eq!(stored, map);
        assert_eq!(values(map), [small(101), literal, small(3)]);
        let boxed = grown;
        let copied = erts_maps_put_owned(process.native_header(), small(1), boxed, map);
        assert_ne!(copied, map);
        assert_eq!(process.heap.abi.uniq_map, copied.word());
        assert_eq!(values(map), [small(101), literal, small(3)]);
        assert_eq!(get_map_element(copied, small(1)), boxed);
        let data = [small(1), small(1), small(2), boxed];
        let copied =
            erts_gc_update_map_exact_owned(process.native_header(), reg, 0, 4, data.as_ptr());
        assert_ne!(copied, map);
        assert_eq!(values(map), [small(101), literal, small(3)]);
        assert_eq!(values(copied), [small(1), boxed, small(3)]);
    }

    /// An owned associative update of the token that meets a key the map lacks continues
    /// erts' merge where its in-place walk stopped (docs/runtime/maps-in-place-update.md): the
    /// result equals the stock update's, wherever the new key falls, and the source keeps its
    /// values.
    #[test]
    fn owned_assoc_update_continues_the_stock_merge() {
        let mut process = crate::boot::test_empty_process();
        let mut registers = arinsal_beamasm::SchedulerRegisters::default();
        let reg: *mut Term = registers.x_reg_array.as_mut_ptr().cast();
        let small = |value| Term::small(value).unwrap();
        let data = [1, 1, 3, 3, 5, 5].map(small);
        let built = erts_gc_new_map(process.native_header(), reg, 0, 6, data.as_ptr());
        let pairs = |map| {
            let keys = [0, 1, 2, 3, 4, 5, 6, 9];
            keys.map(|k| get_map_element(map, small(k)))
        };
        for update in [
            [0, 7, 3, 30],
            [3, 30, 4, 40],
            [1, 10, 9, 90],
            [2, 20, 6, 60],
        ] {
            registers.x_reg_array[0] = built;
            let reg: *mut Term = registers.x_reg_array.as_mut_ptr().cast();
            let data = update.map(small);
            let stock = erts_gc_update_map_assoc(process.native_header(), reg, 0, 4, data.as_ptr());
            process.heap.abi.uniq_map = built.word();
            let owned =
                erts_gc_update_map_assoc_owned(process.native_header(), reg, 0, 4, data.as_ptr());
            assert_ne!(owned, built, "{update:?}");
            assert_eq!(pairs(owned), pairs(stock), "{update:?}");
            assert_eq!(
                arinsal_term::size_object(owned),
                arinsal_term::size_object(stock)
            );
            assert_eq!(process.heap.abi.uniq_map, owned.word(), "{update:?}");
            assert_eq!(
                [1, 3, 5].map(|k| get_map_element(built, small(k))),
                [1, 3, 5].map(small)
            );
        }

        // Every key is the token's: the values go in its block and nothing is allocated.
        registers.x_reg_array[0] = built;
        let reg: *mut Term = registers.x_reg_array.as_mut_ptr().cast();
        process.heap.abi.uniq_map = built.word();
        let words = process.heap.used_words();
        let data = [1, 10, 5, 50].map(small);
        let owned =
            erts_gc_update_map_assoc_owned(process.native_header(), reg, 0, 4, data.as_ptr());
        assert_eq!(owned, built);
        assert_eq!(
            [1, 3, 5].map(|k| get_map_element(built, small(k))),
            [10, 3, 50].map(small)
        );
        assert_eq!(process.heap.used_words(), words);
        assert_eq!(process.heap.abi.uniq_map, built.word());

        // Below the high-water mark a heap value is never stored: the stock update copies and
        // its copy is the token.
        process.heap.abi.high_water = process.heap.abi.htop;
        let pair = [7, 7].map(small);
        let boxed = erts_gc_new_map(process.native_header(), reg, 0, 2, pair.as_ptr());
        registers.x_reg_array[0] = built;
        let reg: *mut Term = registers.x_reg_array.as_mut_ptr().cast();
        let data = [small(1), boxed, small(3), small(3)];
        let copied =
            erts_gc_update_map_assoc_owned(process.native_header(), reg, 0, 4, data.as_ptr());
        assert_ne!(copied, built);
        assert_eq!(process.heap.abi.uniq_map, copied.word());
        assert_eq!(get_map_element(built, small(1)), small(10));
        assert_eq!(get_map_element(copied, small(1)), boxed);
        assert_eq!(get_map_element(copied, small(5)), small(50));
    }

    #[test]
    fn map_runtime_symbol_signatures_match_otp() {
        let _: extern "C" fn(*mut ProcessHeader, *mut Term, u64, u64, *const Term) -> Term =
            erts_gc_new_map;
        let _: extern "C" fn(*mut ProcessHeader, *mut Term, Term, u64, *const Term) -> Term =
            erts_gc_new_small_map_lit;
        let _: extern "C" fn(*mut ProcessHeader, *mut Term, u64, u64, *const Term) -> Term =
            erts_gc_update_map_assoc;
        let _: extern "C" fn(*mut ProcessHeader, *mut Term, u64, u64, *const Term) -> Term =
            erts_gc_update_map_exact;
        let _: extern "C" fn(Term, Term) -> Term = get_map_element;
        let _: extern "C" fn(Term, Term, u64) -> Term = get_map_element_hash;
        let _: extern "C" fn(Term, Term) -> *const Term = erts_maps_get;
        let _: extern "C" fn(*mut ProcessHeader, Term, Term, Term) -> Term =
            crate::erl_map::erts_maps_put;
        let _: extern "C" fn(*mut ProcessHeader, Term, Term, Term, *mut Term) -> i32 =
            crate::erl_map::erts_maps_update;
        let _: extern "C" fn(*mut ProcessHeader, *mut Term, u64, u64, *const Term) -> Term =
            erts_gc_update_map_assoc_owned;
        let _: extern "C" fn(*mut ProcessHeader, *mut Term, u64, u64, *const Term) -> Term =
            erts_gc_update_map_exact_owned;
        let _: extern "C" fn(*mut ProcessHeader, Term, Term, Term) -> Term = erts_maps_put_owned;
        let _: extern "C" fn(*mut ProcessHeader, Term, Term, Term, *mut Term) -> i32 =
            erts_maps_update_owned;
        let _: extern "C" fn(
            *mut ProcessHeader,
            usize,
            *mut u64,
            *const arinsal_term::ErtsCodeMfa,
        ) -> usize = handle_error;
        let _: extern "C" fn(
            *mut ProcessHeader,
            *const arinsal_term::ErtsCodeMfa,
            *mut Term,
            Term,
        ) -> usize = call_error_handler_abi;
        let _: extern "C" fn(*mut ProcessHeader, Term, Term) -> Term = add_stacktrace;
        let _: extern "C" fn(*mut ProcessHeader, Term) = erts_sanitize_freason;
    }

    #[test]
    fn map_runtime_symbols_match_otp_values() {
        let reference = arinsal_difftest::RefErl::start().expect("OTP 29.1.1 is required");
        let expected = reference
            .eval("[maps:get(rt_b,#{rt_a=>1,rt_b=>2}),maps:get(rt_b,#{rt_a=>1,rt_b=>2}),maps:get(rt_b,#{rt_a=>1,rt_b=>2}),maps:get(rt_a,#{rt_a=>3,rt_b=>2}),maps:get(rt_b,#{rt_a=>3,rt_b=>4}),maps:get(rt_a,#{rt_a=>5,rt_b=>4}),maps:get(rt_b,#{rt_a=>5,rt_b=>6}),maps:get(rt_b,#{rt_a=>5,rt_b=>6}),maps:get(rt_a,#{rt_a=>5,rt_b=>6})]")
            .unwrap();
        let mut process = crate::boot::test_empty_process();
        let atoms = arinsal_term::global_atoms();
        let key_a = Term::atom(atoms.intern("rt_a").unwrap());
        let key_b = Term::atom(atoms.intern("rt_b").unwrap());
        let one = Term::small(1).unwrap();
        let two = Term::small(2).unwrap();
        let three = Term::small(3).unwrap();
        let four = Term::small(4).unwrap();
        let five = Term::small(5).unwrap();
        let six = Term::small(6).unwrap();
        let mut registers = arinsal_beamasm::SchedulerRegisters::default();
        let base_map = arinsal_maps::from_pairs(
            &[(key_a, one), (key_b, two)],
            &mut crate::ProcessHeapHandle(&mut process.heap),
        );
        let data = [key_a, one, key_b, two];
        let map = erts_gc_new_map(
            process.native_header(),
            registers.x_reg_array.as_mut_ptr().cast(),
            0,
            data.len() as u64,
            data.as_ptr(),
        );
        let mut actual = vec![own(get_map_element(map, key_b))];

        let keys =
            TermBuilder::new(&mut crate::ProcessHeapHandle(&mut process.heap)).tuple2(key_a, key_b);
        let values = [one, two];
        let small_map = erts_gc_new_small_map_lit(
            process.native_header(),
            registers.x_reg_array.as_mut_ptr().cast(),
            keys,
            0,
            values.as_ptr(),
        );
        actual.push(own(get_map_element(small_map, key_b)));
        actual.push(own(get_map_element_hash(
            base_map,
            key_b,
            arinsal_term::internal_hash(key_b),
        )));

        registers.x_reg_array[0] = map;
        let update_assoc = [key_a, three];
        let map = erts_gc_update_map_assoc(
            process.native_header(),
            registers.x_reg_array.as_mut_ptr().cast(),
            0,
            update_assoc.len() as u64,
            update_assoc.as_ptr(),
        );
        actual.push(own(get_map_element(map, key_a)));

        registers.x_reg_array[0] = map;
        let update_exact = [key_b, four];
        let map = erts_gc_update_map_exact(
            process.native_header(),
            registers.x_reg_array.as_mut_ptr().cast(),
            0,
            update_exact.len() as u64,
            update_exact.as_ptr(),
        );
        actual.push(own(get_map_element(map, key_b)));

        let map = erts_maps_put(process.native_header(), key_a, five, map);
        actual.push(own(get_map_element(map, key_a)));
        let mut updated = Term::NON_VALUE;
        assert_eq!(
            erts_maps_update(process.native_header(), key_b, six, map, &mut updated,),
            1
        );
        actual.push(own(get_map_element(updated, key_b)));
        actual.push(own(get_map_element_hash(
            updated,
            key_b,
            arinsal_term::internal_hash(key_b),
        )));
        let value_table = [key_a.word(), 3, arinsal_term::internal_hash(key_a)];
        let mut stack = [Term::NON_VALUE; 8];
        assert_eq!(
            arinsal_maps::beam_jit_get_map_elements(
                updated,
                registers.x_reg_array.as_mut_ptr(),
                stack.as_mut_ptr(),
                1,
                value_table.as_ptr().cast_mut(),
            ),
            1
        );
        actual.push(own(registers.x_reg_array[0]));
        assert_eq!(
            erts_maps_get(key_b, updated),
            arinsal_maps::checked_map(updated)
                .unwrap()
                .get_ptr(key_b)
                .unwrap()
                .as_ptr()
                .cast_const()
        );
        let actual = arinsal_etf::OwnedTerm::List {
            elems: actual,
            tail: Box::new(arinsal_etf::OwnedTerm::Nil),
        };
        similar_asserts::assert_eq!(actual, expected);
    }

    #[test]
    fn map_instruction_updates_match_otp() {
        use arinsal_etf::OwnedTerm as Owned;

        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let ops: Vec<_> = (0..300)
            .map(|_| {
                let exact = next() % 3 == 0;
                let mut keys: Vec<i64> =
                    (0..1 + next() % 4).map(|_| (next() % 60) as i64).collect();
                keys.sort_unstable();
                keys.dedup();
                let batch: Vec<_> = keys
                    .into_iter()
                    .map(|key| (key, (next() % 5) as i64))
                    .collect();
                (exact, batch)
            })
            .collect();
        let source = ops
            .iter()
            .map(|(exact, batch)| {
                let pairs = batch
                    .iter()
                    .map(|(key, value)| format!("{{{key},{value}}}"))
                    .collect::<Vec<_>>()
                    .join(",");
                format!("{{{exact},[{pairs}]}}")
            })
            .collect::<Vec<_>>()
            .join(",");
        let reference = arinsal_difftest::RefErl::start().expect("OTP 29.1.1 is required");
        let expected = reference
            .eval(&format!(
                "Ops=[{source}],\
                 F=fun({{true,B}},A)->try lists:foldl(fun({{K,V}},X)->maps:update(K,V,X) end,A,B) catch error:{{badkey,_}}->A end;\
                 ({{false,B}},A)->maps:merge(A,maps:from_list(B)) end,\
                 Ms=lists:foldl(fun(O,[A|_]=Acc)->[F(O,A)|Acc] end,[#{{100=>0}}],Ops),\
                 [{{maps:to_list(M),erts_debug:flat_size(M)}}||M<-lists:reverse(Ms)]"
            ))
            .unwrap();
        let Owned::List {
            elems: expected, ..
        } = &expected
        else {
            panic!("reference returned {expected:?}");
        };

        let mut process = crate::boot::test_empty_process();
        let mut registers = arinsal_beamasm::SchedulerRegisters::default();
        let reg = registers.x_reg_array.as_mut_ptr().cast();
        let small = |value| Term::small(value).unwrap();
        let data = [small(100), small(0)];
        let map = erts_gc_new_map(process.native_header(), reg, 0, 2, data.as_ptr());
        registers.x_reg_array[0] = map;
        assert_eq!(expected.len(), ops.len() + 1);
        for (round, snapshot) in expected.iter().enumerate() {
            if round > 0 {
                let (exact, batch) = &ops[round - 1];
                let data: Vec<_> = batch
                    .iter()
                    .flat_map(|&(key, value)| [small(key), small(value)])
                    .collect();
                let update = if *exact {
                    erts_gc_update_map_exact
                } else {
                    erts_gc_update_map_assoc
                };
                let result = update(
                    process.native_header(),
                    reg,
                    0,
                    data.len() as u64,
                    data.as_ptr(),
                );
                if result.is_non_value() {
                    assert!(*exact);
                    assert_eq!(process.heap.abi.exc.freason, exc::EXC_BADKEY);
                    let key = process.heap.abi.exc.fvalue;
                    assert_eq!(arinsal_maps::get(registers.x_reg_array[0], key), Ok(None));
                } else {
                    registers.x_reg_array[0] = result;
                }
            }
            let map = registers.x_reg_array[0];
            let entries = arinsal_maps::iter(map)
                .unwrap()
                .map(|(key, value)| Owned::tuple(vec![own(key), own(value)]))
                .collect();
            let words = arinsal_term::size_object(map);
            assert_eq!(
                &Owned::tuple(vec![Owned::list(entries), Owned::Int(words as i64)]),
                snapshot,
                "round {round}",
            );
        }
    }

    #[test]
    fn map_instruction_commits_only_the_result() {
        let reference = arinsal_difftest::RefErl::start().expect("OTP 29.1.1 is required");
        let module = "map_instruction_commit_probe";
        let beam = reference
            .compile_named(
                module,
                r#"
                -module(map_instruction_commit_probe).
                -export([run/0]).
                run() ->
                    M = #{1=>1,2=>2,3=>3},
                    [M#{1:=11,2:=22,3:=33}, missing(M,4), empty_keys(#{})].
                missing(Map,K) ->
                    try Map#{1:=9,K:=4} catch error:R -> R end.
                empty_keys(Map) ->
                    try Map#{42.0:=1,42:=2} catch error:R -> R end.
                "#,
                &[],
            )
            .unwrap();
        reference.load(module, &beam).unwrap();
        let expected = reference.call(module, "run", &[]);
        let arinsal_difftest::CallResult::Ok(expected) = expected else {
            panic!("reference returned {expected:?}");
        };
        let mut process = crate::boot::test_empty_process();
        let mut registers = arinsal_beamasm::SchedulerRegisters::default();
        let reg = registers.x_reg_array.as_mut_ptr().cast();
        let small = |value| Term::small(value).unwrap();
        let data = [1, 1, 2, 2, 3, 3].map(small);
        let map = erts_gc_new_map(process.native_header(), reg, 0, 6, data.as_ptr());
        registers.x_reg_array[0] = map;
        let words = process.heap.used_words();
        assert_eq!(
            erts_gc_update_map_assoc(process.native_header(), reg, 0, 6, data.as_ptr()),
            map
        );
        assert_eq!(
            erts_gc_update_map_exact(process.native_header(), reg, 0, 6, data.as_ptr()),
            map
        );
        assert_eq!(process.heap.used_words(), words);

        let data = [1, 11, 2, 22, 3, 33].map(small);
        let updated = erts_gc_update_map_exact(process.native_header(), reg, 0, 6, data.as_ptr());
        assert_eq!(process.heap.used_words(), words + 6);
        assert_eq!(updated.flatmap_keys_tuple(), map.flatmap_keys_tuple());

        let data = [1, 9, 4, 4].map(small);
        let words = process.heap.used_words();
        let missing = erts_gc_update_map_exact(process.native_header(), reg, 0, 4, data.as_ptr());
        assert_eq!(missing, Term::NON_VALUE);
        assert_eq!(process.heap.used_words(), words);
        assert_eq!(process.heap.abi.exc.freason, exc::EXC_BADKEY);
        let badkey = arinsal_etf::OwnedTerm::atom("badkey");
        let missing =
            arinsal_etf::OwnedTerm::tuple(vec![badkey.clone(), own(process.heap.abi.exc.fvalue)]);

        let empty = erts_gc_new_map(process.native_header(), reg, 0, 0, std::ptr::null());
        assert_eq!(empty, arinsal_maps::erts_empty_map());
        assert_eq!(process.heap.used_words(), words);
        registers.x_reg_array[0] = empty;
        let float = TermBuilder::new(&mut crate::ProcessHeapHandle(&mut process.heap)).float(42.0);
        let data = [small(42), small(2), float, small(1)];
        let words = process.heap.used_words();
        let missing_empty = erts_gc_update_map_exact(
            process.native_header(),
            registers.x_reg_array.as_mut_ptr().cast(),
            0,
            4,
            data.as_ptr(),
        );
        assert_eq!(missing_empty, Term::NON_VALUE);
        assert_eq!(process.heap.used_words(), words);
        assert_eq!(process.heap.abi.exc.freason, exc::EXC_BADKEY);
        let missing_empty =
            arinsal_etf::OwnedTerm::tuple(vec![badkey, own(process.heap.abi.exc.fvalue)]);
        assert_eq!(
            arinsal_etf::OwnedTerm::list(vec![own(updated), missing, missing_empty]),
            expected
        );
    }

    #[test]
    fn new_map_builds_a_hashmap_from_committed_leaves() {
        let reference = arinsal_difftest::RefErl::start().expect("OTP 29.1.1 is required");
        let expected = reference
            .eval("maps:to_list(maps:from_list([{I,I}||I<-lists:seq(1,33)]++[{1,99}]))")
            .unwrap();
        let mut process = crate::boot::test_empty_process();
        let mut registers = arinsal_beamasm::SchedulerRegisters::default();
        let reg = registers.x_reg_array.as_mut_ptr().cast();
        let small = |value| Term::small(value).unwrap();
        let data: Vec<_> = (1..=33)
            .flat_map(|i| [small(i), small(i)])
            .chain([small(1), small(99)])
            .collect();
        let padding = process.heap.words_left() - data.len();
        TermBuilder::new(&mut crate::ProcessHeapHandle(&mut process.heap))
            .tuple(&vec![Term::NIL; padding - 1]);
        let map = erts_gc_new_map(
            process.native_header(),
            reg,
            0,
            data.len() as u64,
            data.as_ptr(),
        );
        assert!(map.is_hashmap_head());
        assert_eq!(process.heap.words_left(), 0);
        assert!(process.heap.fragment_words() > 0);
        let actual = arinsal_maps::iter(map)
            .unwrap()
            .map(|(key, value)| arinsal_etf::OwnedTerm::tuple(vec![own(key), own(value)]))
            .collect();
        assert_eq!(arinsal_etf::OwnedTerm::list(actual), expected);
    }

    fn own(term: Term) -> arinsal_etf::OwnedTerm {
        arinsal_term::to_owned(term).unwrap()
    }
}
