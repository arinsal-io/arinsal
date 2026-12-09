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
    erts_gc_new_map, erts_gc_new_small_map_lit, erts_gc_update_map_assoc, erts_gc_update_map_exact,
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
    let registers = crate::erts_sched_registers(esdp).registers_addr.get();
    &mut crate::proc_create::raw::registers_at(arinsal_beamasm::SchedulerRegisters::reg_ptr(
        registers as *mut arinsal_beamasm::SchedulerRegisters,
    ))
    .x_reg_array[..]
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
    use crate::bif_table::bif_index;
    use crate::raw::beam_common_ffi::write_word;
    const BIF_ERROR_1: i32 = bif_index("erlang", "error", 1) as i32;
    const BIF_ERROR_2: i32 = bif_index("erlang", "error", 2) as i32;
    const BIF_ERROR_3: i32 = bif_index("erlang", "error", 3) as i32;
    const BIF_EXIT_1: i32 = bif_index("erlang", "exit", 1) as i32;
    const BIF_THROW_1: i32 = bif_index("erlang", "throw", 1) as i32;

    // `I` is only set when the apply is a tail call.
    if i == 0
        || !matches!(
            export.bif_number(),
            BIF_ERROR_1 | BIF_ERROR_2 | BIF_ERROR_3 | BIF_EXIT_1 | BIF_THROW_1
        )
    {
        return;
    }
    let apply_only = stack_offset == 0;
    let mut need = stack_offset as usize / std::mem::size_of::<u64>();
    if need == 0 {
        need = arinsal_term::erts_cp_size();
    }
    if p.heap().heap_words_left() < need {
        p.ensure_objv(need, &mut reg[..arity + 1]);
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
    let export = crate::export::export_entry_or_stub(&ErtsCodeMfa {
        module: module.tagged_word(),
        function: function.tagged_word(),
        arity,
    });
    apply_bif_error_adjustment(p, export, reg, arity, i, stack_offset);
    Some(export)
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ApplyFn = apply;

/// `Module:Function(Args...)` of a fixed arity: the arguments are in `reg[0..arity]`, followed
/// by the module and the function. Returns as [`apply`].
// Port of erts/emulator/beam/beam_common.c:1528-1566 (fixed_apply), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn fixed_apply(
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
    let export = crate::export::export_entry_or_stub(&ErtsCodeMfa {
        module: module.tagged_word(),
        function: function.tagged_word(),
        arity,
    });
    apply_bif_error_adjustment(p, export, registers, arity, i, stack_offset);
    Some(export)
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::FixedApplyFn = fixed_apply;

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

fn term(raw: u64) -> Term {
    crate::native_hooks::from_raw(raw)
}

fn raw(value: Term) -> u64 {
    crate::native_hooks::raw(value)
}

pub(crate) fn set_map_error(p: &mut crate::CP<'_>, error: MapError) -> u64 {
    match error {
        MapError::Badmap(map) => {
            p.heap_mut().abi.exc.freason = exc::EXC_BADMAP;
            p.heap_mut().abi.exc.fvalue = raw(map);
        }
        MapError::Badkey(key) => {
            p.heap_mut().abi.exc.freason = exc::EXC_BADKEY;
            p.heap_mut().abi.exc.fvalue = raw(key);
        }
        MapError::Badarg(value) => {
            p.heap_mut().abi.exc.freason = exc::EXC_BADARG;
            p.heap_mut().abi.exc.fvalue = raw(value);
        }
    }
    Term::NON_VALUE.tagged_word()
}

fn set_system_limit(p: &mut crate::CP<'_>) -> u64 {
    p.heap_mut().abi.exc.freason = exc::EXC_SYSTEM_LIMIT;
    p.heap_mut().abi.exc.fvalue = raw(Term::atom(arinsal_term::atoms::SYSTEM_LIMIT));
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
    let mut value = term(p.heap().abi.exc.fvalue);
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
                p.heap_mut().abi.exc.fvalue = raw(tuple.get(2).expect("error/3 information"));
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
    p.heap_mut().abi.exc.fvalue = Term::NIL.word();
    if (p.heap().abi.catches > 0 || p.heap().abi.return_trace_frames > 0)
        && p.heap().abi.exc.freason & exc::EXF_PANIC == 0
    {
        // `handle_error` publishes the exception registers before `next_catch` can trace a
        // frame, so every exception event reads the same class and reason as the handler.
        crate::raw::beam_common_ffi::write_error_registers(
            reg,
            value,
            term(p.heap().abi.ftrace),
            p.heap().abi.exc.freason,
        );
        let handler = crate::native_bridge::next_catch(p, reg);
        if handler != 0 {
            if arinsal_term::erts_frame_layout() == arinsal_term::ErtsFrameLayout::FpRa {
                let saved_fp = crate::raw::beam_common_ffi::read_word(p.heap().abi.stop, 0);
                p.heap_mut().abi.set_frame_pointer(saved_fp as *mut u64);
            }
            p.heap_mut().abi.stop = p.heap().abi.stop.wrapping_add(arinsal_term::erts_cp_size());
            p.heap_mut().abi.ftrace = Term::NIL.word();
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
        value = add_stacktrace_term(p, value, term(p.heap().abi.ftrace));
    }
    p.heap_mut().abi.ftrace = Term::NIL.word();

    if freason & exc::EXF_LOG != 0 {
        let pid = p.process().self_pid().expect("terminate_proc has a pid");
        let mut args = arinsal_term::raw::cons_at(p.heap_mut().alloc_halloc(2), value, Term::NIL);
        let format = if crate::node_tables::is_alive() {
            let node = Term::atom(arinsal_term::this_node().0);
            args = arinsal_term::raw::cons_at(p.heap_mut().alloc_halloc(2), node, args);
            "Error in process ~p on node ~p with exit value:~n~p~n"
        } else {
            "Error in process ~p with exit value:~n~p~n"
        };
        args = arinsal_term::raw::cons_at(p.heap_mut().alloc_halloc(2), Term::from(pid), args);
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
    reg: *mut u64,
    func: u64,
) -> usize {
    let mfa_pointer = mfa;
    let Some(mfa) = crate::raw::beam_common_ffi::code_mfa(mfa_pointer as usize as u64) else {
        return 0;
    };
    let p = &mut crate::CP::bif_p(c_p);
    let registers = crate::proc_create::raw::registers_at(reg);
    let Some(function) = term(func).as_atom() else {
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
            p.heap_mut().abi.current = mfa_pointer.cast();
        }
        p.heap_mut().abi.exc.freason = exc::EXC_UNDEF;
        return 0;
    };
    let arity = mfa.2 as usize;
    if registers.x_reg_array.len() < arity {
        set_system_limit(p);
        return 0;
    }
    p.ensure_objv(arity.saturating_mul(2), &mut registers.x_reg_array[..arity]);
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
        module: module.tagged_word(),
        function: function.tagged_word(),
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
pub extern "C" fn add_stacktrace(c_p: *mut ProcessHeader, value: u64, exception: u64) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    raw(add_stacktrace_term(p, term(value), term(exception)))
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::AddStacktraceFn = add_stacktrace;

/// Restores the primary exception bits from a saved stacktrace.
// Port of erts/emulator/beam/beam_common.c:1089-1097 (erts_sanitize_freason), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_sanitize_freason(c_p: *mut ProcessHeader, exception: u64) {
    let exc = crate::raw::beam_common_ffi::exception_fields(c_p);
    exc.freason = crate::stacktrace::raw_freason(term(exception))
        .map(arinsal_term::exc::primary_exception)
        .unwrap_or(arinsal_beamasm::exc::EXC_ERROR);
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsSanitizeFreasonFn =
    erts_sanitize_freason;

/// Generic fallback lookup for non-immediate keys.
// Port of erts/emulator/beam/beam_common.c:1775-1808 (get_map_element), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn get_map_element(map: u64, key: u64) -> u64 {
    match arinsal_maps::get(term(map), term(key)) {
        Ok(Some(value)) => raw(value),
        Ok(None) | Err(MapError::Badmap(_)) => Term::NON_VALUE.tagged_word(),
        Err(_) => Term::NON_VALUE.tagged_word(),
    }
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::GetMapElementFn = get_map_element;

/// Generic fallback lookup using a compiler supplied internal key hash.
// Port of erts/emulator/beam/beam_common.c:1810-1861 (get_map_element_hash), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn get_map_element_hash(map: u64, key: u64, hash: u64) -> u64 {
    match arinsal_maps::get_with_hash(term(map), term(key), hash) {
        Ok(Some(value)) => raw(value),
        Ok(None) | Err(MapError::Badmap(_)) => Term::NON_VALUE.tagged_word(),
        Err(_) => Term::NON_VALUE.tagged_word(),
    }
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::GetMapElementHashFn = get_map_element_hash;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::erl_map::{erts_maps_get, erts_maps_put, erts_maps_update};
    use similar_asserts::assert_eq;

    #[test]
    fn map_runtime_symbol_signatures_match_otp() {
        let _: extern "C" fn(*mut ProcessHeader, *mut u64, u64, u64, *const u64) -> u64 =
            erts_gc_new_map;
        let _: extern "C" fn(*mut ProcessHeader, *mut u64, u64, u64, *const u64) -> u64 =
            erts_gc_new_small_map_lit;
        let _: extern "C" fn(*mut ProcessHeader, *mut u64, u64, u64, *const u64) -> u64 =
            erts_gc_update_map_assoc;
        let _: extern "C" fn(*mut ProcessHeader, *mut u64, u64, u64, *const u64) -> u64 =
            erts_gc_update_map_exact;
        let _: extern "C" fn(u64, u64) -> u64 = get_map_element;
        let _: extern "C" fn(u64, u64, u64) -> u64 = get_map_element_hash;
        let _: extern "C" fn(u64, u64) -> *const u64 = erts_maps_get;
        let _: extern "C" fn(*mut ProcessHeader, u64, u64, u64) -> u64 = erts_maps_put;
        let _: extern "C" fn(*mut ProcessHeader, u64, u64, u64, *mut u64) -> i32 = erts_maps_update;
        let _: extern "C" fn(
            *mut ProcessHeader,
            usize,
            *mut u64,
            *const arinsal_term::ErtsCodeMfa,
        ) -> usize = handle_error;
        let _: extern "C" fn(
            *mut ProcessHeader,
            *const arinsal_term::ErtsCodeMfa,
            *mut u64,
            u64,
        ) -> usize = call_error_handler_abi;
        let _: extern "C" fn(*mut ProcessHeader, u64, u64) -> u64 = add_stacktrace;
        let _: extern "C" fn(*mut ProcessHeader, u64) = erts_sanitize_freason;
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
        let data = [raw(key_a), raw(one), raw(key_b), raw(two)];
        let map = erts_gc_new_map(
            process.native_header(),
            registers.x_reg_array.as_mut_ptr().cast(),
            0,
            data.len() as u64,
            data.as_ptr(),
        );
        let mut actual = vec![own(get_map_element(map, raw(key_b)))];

        let keys = TermBuilder::new(&mut crate::ProcessHeapHandle(&mut process.heap))
            .tuple(&[key_a, key_b])
            .unwrap();
        let values = [raw(one), raw(two)];
        let small_map = erts_gc_new_small_map_lit(
            process.native_header(),
            registers.x_reg_array.as_mut_ptr().cast(),
            raw(keys),
            0,
            values.as_ptr(),
        );
        actual.push(own(get_map_element(small_map, raw(key_b))));
        actual.push(own(get_map_element_hash(
            raw(base_map),
            raw(key_b),
            arinsal_term::internal_hash(key_b),
        )));

        registers.x_reg_array[0] = crate::native_hooks::from_raw(map);
        let update_assoc = [raw(key_a), raw(three)];
        let map = erts_gc_update_map_assoc(
            process.native_header(),
            registers.x_reg_array.as_mut_ptr().cast(),
            0,
            update_assoc.len() as u64,
            update_assoc.as_ptr(),
        );
        actual.push(own(get_map_element(map, raw(key_a))));

        registers.x_reg_array[0] = crate::native_hooks::from_raw(map);
        let update_exact = [raw(key_b), raw(four)];
        let map = erts_gc_update_map_exact(
            process.native_header(),
            registers.x_reg_array.as_mut_ptr().cast(),
            0,
            update_exact.len() as u64,
            update_exact.as_ptr(),
        );
        actual.push(own(get_map_element(map, raw(key_b))));

        let map = erts_maps_put(process.native_header(), raw(key_a), raw(five), map);
        actual.push(own(get_map_element(map, raw(key_a))));
        let mut updated = 0;
        assert_eq!(
            erts_maps_update(
                process.native_header(),
                raw(key_b),
                raw(six),
                map,
                &mut updated,
            ),
            1
        );
        actual.push(own(get_map_element(
            crate::native_hooks::from_raw(updated).tagged_word(),
            raw(key_b),
        )));
        actual.push(own(get_map_element_hash(
            updated,
            raw(key_b),
            arinsal_term::internal_hash(key_b),
        )));
        let value_table = [raw(key_a), 3, arinsal_term::internal_hash(key_a)];
        let mut stack = [0_u64; 8];
        assert_eq!(
            arinsal_maps::beam_jit_get_map_elements(
                updated,
                registers.x_reg_array.as_mut_ptr().cast(),
                stack.as_mut_ptr(),
                1,
                value_table.as_ptr().cast_mut(),
            ),
            1
        );
        actual.push(own(registers.x_reg_array[0].tagged_word()));
        assert_eq!(
            erts_maps_get(raw(key_b), updated),
            arinsal_maps::get_ptr(crate::native_hooks::from_raw(updated), key_b)
                .unwrap()
                .unwrap()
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
        let data = [raw(small(100)), raw(small(0))];
        let map = erts_gc_new_map(process.native_header(), reg, 0, 2, data.as_ptr());
        registers.x_reg_array[0] = term(map);
        assert_eq!(expected.len(), ops.len() + 1);
        for (round, snapshot) in expected.iter().enumerate() {
            if round > 0 {
                let (exact, batch) = &ops[round - 1];
                let data: Vec<_> = batch
                    .iter()
                    .flat_map(|&(key, value)| [raw(small(key)), raw(small(value))])
                    .collect();
                let update = if *exact {
                    erts_gc_update_map_exact
                } else {
                    erts_gc_update_map_assoc
                };
                let result = term(update(
                    process.native_header(),
                    reg,
                    0,
                    data.len() as u64,
                    data.as_ptr(),
                ));
                if result.is_non_value() {
                    assert!(*exact);
                    assert_eq!(process.heap.abi.exc.freason, exc::EXC_BADKEY);
                    let key = term(process.heap.abi.exc.fvalue);
                    assert_eq!(arinsal_maps::get(registers.x_reg_array[0], key), Ok(None));
                } else {
                    registers.x_reg_array[0] = result;
                }
            }
            let map = registers.x_reg_array[0];
            let entries = arinsal_maps::iter(map)
                .unwrap()
                .map(|(key, value)| Owned::tuple(vec![own(raw(key)), own(raw(value))]))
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
        let data = [1, 1, 2, 2, 3, 3].map(|value| raw(small(value)));
        let map = erts_gc_new_map(process.native_header(), reg, 0, 6, data.as_ptr());
        registers.x_reg_array[0] = term(map);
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

        let data = [1, 11, 2, 22, 3, 33].map(|value| raw(small(value)));
        let updated = erts_gc_update_map_exact(process.native_header(), reg, 0, 6, data.as_ptr());
        assert_eq!(process.heap.used_words(), words + 6);
        assert_eq!(
            term(updated).flatmap_keys_tuple(),
            term(map).flatmap_keys_tuple()
        );

        let data = [1, 9, 4, 4].map(|value| raw(small(value)));
        let words = process.heap.used_words();
        let missing = erts_gc_update_map_exact(process.native_header(), reg, 0, 4, data.as_ptr());
        assert_eq!(term(missing), Term::NON_VALUE);
        assert_eq!(process.heap.used_words(), words);
        assert_eq!(process.heap.abi.exc.freason, exc::EXC_BADKEY);
        let badkey = arinsal_etf::OwnedTerm::atom("badkey");
        let missing =
            arinsal_etf::OwnedTerm::tuple(vec![badkey.clone(), own(process.heap.abi.exc.fvalue)]);

        let empty = erts_gc_new_map(process.native_header(), reg, 0, 0, std::ptr::null());
        assert_eq!(process.heap.used_words(), words + 3);
        registers.x_reg_array[0] = term(empty);
        let float = TermBuilder::new(&mut crate::ProcessHeapHandle(&mut process.heap)).float(42.0);
        let data = [small(42), small(2), float, small(1)].map(raw);
        let words = process.heap.used_words();
        let missing_empty = erts_gc_update_map_exact(
            process.native_header(),
            registers.x_reg_array.as_mut_ptr().cast(),
            0,
            4,
            data.as_ptr(),
        );
        assert_eq!(term(missing_empty), Term::NON_VALUE);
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
        let small = |value| raw(Term::small(value).unwrap());
        let data: Vec<_> = (1..=33)
            .flat_map(|i| [small(i), small(i)])
            .chain([small(1), small(99)])
            .collect();
        let padding = process.heap.words_left() - data.len();
        TermBuilder::new(&mut crate::ProcessHeapHandle(&mut process.heap))
            .tuple(&vec![Term::NIL; padding - 1])
            .unwrap();
        let map = erts_gc_new_map(
            process.native_header(),
            reg,
            0,
            data.len() as u64,
            data.as_ptr(),
        );
        assert!(term(map).is_hashmap_head());
        assert_eq!(process.heap.words_left(), 0);
        assert!(process.heap.fragment_words() > 0);
        let actual = arinsal_maps::iter(term(map))
            .unwrap()
            .map(|(key, value)| arinsal_etf::OwnedTerm::tuple(vec![own(raw(key)), own(raw(value))]))
            .collect();
        assert_eq!(arinsal_etf::OwnedTerm::list(actual), expected);
    }

    fn own(bits: u64) -> arinsal_etf::OwnedTerm {
        arinsal_term::to_owned(crate::native_hooks::from_raw(bits)).unwrap()
    }
}
