//! Process exception and map helpers called by generated BeamAsm code.
//!
//! Port of erts/emulator/beam/beam_common.c, OTP-29.1.1.

use crate::{Process, Vm};
use arinsal_beamasm::ProcessHeader;
use arinsal_maps::MapError;
use arinsal_term::{Term, TermBuilder, exc};

/// Load the `c_p->arity` saved argument registers into `reg`, the scheduler's register array
/// the slice runs on.
// Port of erts/emulator/beam/beam_common.c:336 (copy_in_registers), OTP-29.1.1.
pub(crate) fn copy_in_registers(c_p: &Process, reg: &mut [Term]) {
    c_p.x.copy_in(reg);
}

/// `erts_proc_sched_data(c_p)->registers->x_reg_array`: the X register array of the scheduler
/// running `c_p`, which `BIF_TRAPn` and `ERTS_BIF_PREP_TRAPn` write while the process runs.
// Port of erts/emulator/beam/bif.h:343-434 (ERTS_BIF_PREP_TRAP1..4, BIF_TRAP1..4: `Eterm* reg =
// erts_proc_sched_data((p))->registers->x_reg_array.d`), OTP-29.1.1.
pub(crate) fn erts_proc_sched_x_reg_array<'a>(c_p: &Process) -> &'a mut [Term] {
    let registers = arinsal_sched::erts_proc_sched_data_ref(c_p, |esdp| {
        arinsal_sched::erts_sched_registers(esdp)
            .registers_addr
            .get()
    })
    .unwrap_or(0);
    &mut crate::native_hooks::registers_at(registers as *mut arinsal_beamasm::SchedulerRegisters)
        .expect("a running process has esdp->registers")
        .x_reg_array[..]
}

/// Save the `c_p->arity` live registers from `reg` (the scheduler's `x_reg_array`) into the
/// process (`arg_reg`, growing it past `def_arg_reg` when needed) and give the array back.
// Port of erts/emulator/beam/beam_common.c:306 (copy_out_registers), OTP-29.1.1.
pub(crate) fn copy_out_registers(c_p: &mut Process, reg: &[Term]) {
    let arity = usize::from(c_p.heap.abi.arity);
    c_p.x.copy_out(reg, arity);
    c_p.publish_arg_reg();
}

/// Copy live X registers into `arg_reg`, fetch, maybe hibernate-GC, maybe clear ACTIVE, set
/// `F_HIBERNATE_SCHED`.
// Port of erts/emulator/beam/beam_common.c:1568-1602 (`erts_hibernate`), OTP-29.1.1.
pub(crate) fn erts_hibernate(c_p: &mut Process, regs: &mut [Term], arity: usize) {
    c_p.heap.abi.arity = arity as u8;
    c_p.gc_live = arity;
    c_p.x.copy_out(regs, arity);
    c_p.publish_arg_reg();

    // `erts_proc_lock(MSGQ|STATUS)`; `if (!erts_proc_sig_fetch(c_p))` collect and maybe
    // clear `ERTS_PSFLG_ACTIVE`. Fetch returns `sig_qs.mq_len`.
    if hibernate_mq_empty_after_fetch(c_p) {
        c_p.heap.abi.exc.fvalue = Term::NIL.word();
        c_p.garbage_collect_hibernate(arity);
        if hibernate_mq_empty_after_fetch(c_p)
            && let Some(probe) = c_p.signal_probe()
        {
            arinsal_sched::erts_wait_clear_active(probe.proc_state());
        }
    }

    // Arinsal `do_schedule` still `copy_out_registers` (erts jumps to `schedule_next`
    // without it). Write the GC'd `arg_reg` back so that extra copy_out keeps the hibernate
    // heap. Harmless once process_main matches erts (x86_slice_out).
    let live = usize::from(c_p.heap.abi.arity)
        .min(c_p.x.len())
        .min(regs.len());
    if live > 0 {
        regs[..live].copy_from_slice(&c_p.x[..live]);
    }
    c_p.set_hibernate_sched(true);
}

/// `erts_proc_sig_fetch(c_p)` then `mq_len == 0`.
fn hibernate_mq_empty_after_fetch(c_p: &mut Process) -> bool {
    arinsal_sched::erts_proc_sched_data(c_p, |process, esdp| {
        arinsal_sched::RunCtx::with_current(esdp, |ctx| {
            process.fetch_signals(ctx);
            process.inbox.is_empty()
        })
    })
    .flatten()
    .unwrap_or(true)
}

fn term(raw: u64) -> Term {
    crate::native_hooks::from_raw(raw)
}

fn raw(value: Term) -> u64 {
    crate::native_hooks::raw(value)
}

pub(crate) fn set_map_error(process: &mut Process, error: MapError) -> u64 {
    match error {
        MapError::Badmap(map) => {
            process.heap.abi.exc.freason = exc::EXC_BADMAP;
            process.heap.abi.exc.fvalue = raw(map);
        }
        MapError::Badkey(key) => {
            process.heap.abi.exc.freason = exc::EXC_BADKEY;
            process.heap.abi.exc.fvalue = raw(key);
        }
        MapError::Badarg(value) => {
            process.heap.abi.exc.freason = exc::EXC_BADARG;
            process.heap.abi.exc.fvalue = raw(value);
        }
        MapError::Allocation => {
            process.heap.abi.exc.freason = exc::EXC_SYSTEM_LIMIT;
            process.heap.abi.exc.fvalue = raw(Term::atom(arinsal_term::atoms::SYSTEM_LIMIT));
        }
    }
    Term::NON_VALUE.tagged_word()
}

fn set_system_limit(process: &mut Process) -> u64 {
    process.heap.abi.exc.freason = exc::EXC_SYSTEM_LIMIT;
    process.heap.abi.exc.fvalue = raw(Term::atom(arinsal_term::atoms::SYSTEM_LIMIT));
    Term::NON_VALUE.tagged_word()
}

fn ensure_x_roots(
    process: &mut Process,
    registers: &mut arinsal_beamasm::SchedulerRegisters,
    need: usize,
    live: usize,
) -> bool {
    if process.heap.words_left() >= need {
        return true;
    }
    let Some(roots) = registers.x_reg_array.get_mut(..live) else {
        return false;
    };
    process.ensure_objv(need, roots);
    true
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
    let process = crate::raw::beam_common_ffi::process_mut(c_p);
    let (mut pc, mut bif_info) = (pc, bif_mfa as usize as u64);
    // Port of erts/emulator/beam/beam_common.c:458-459 (handle_error), OTP-29.1.1.
    if process.heap.abi.exc.freason & arinsal_term::exc::EXF_RESTORE_NFUNC != 0 {
        crate::erl_nfunc_sched::erts_nfunc_restore_error(process, &mut pc, reg, &mut bif_info);
    }
    process.heap.abi.i = pc as *const core::ffi::c_void;
    // Port of erts/emulator/beam/beam_common.c:470-495 (handle_error: an EXF_ARGLIST Value
    // is `{Reason, Args[, ErrorInfo]}`), OTP-29.1.1.
    let mut args = Term::atom(arinsal_term::atoms::TRUE);
    let mut value = if process.heap.abi.exc.freason & arinsal_beamasm::exc::EXF_ARGLIST != 0 {
        let (reason, unpacked) = crate::native_helpers::unpack_error_arglist(process);
        args = unpacked;
        reason
    } else {
        crate::native_hooks::from_raw(process.heap.abi.exc.fvalue)
    };
    // Port of erts/emulator/beam/beam_common.c:505-507 (handle_error: save_stacktrace when
    // EXF_SAVETRACE is set), OTP-29.1.1.
    let freason = process.heap.abi.exc.freason;
    if freason & arinsal_beamasm::exc::EXF_SAVETRACE != 0 {
        // `save_stacktrace(c_p, pc, reg, bif_mfa, Args)`.
        crate::stacktrace::save_stacktrace(
            process,
            pc,
            reg,
            bif_info as *const arinsal_term::ErtsCodeMfa,
            args,
        );
    }
    // Port of erts/emulator/beam/beam_common.c:509-515 (handle_error: throws that are not
    // caught are turned into 'nocatch' errors), OTP-29.1.1.
    if process.heap.abi.exc.freason & exc::EXF_THROWN != 0 && process.heap.abi.catches == 0 {
        value = process
            .heap
            .halloc_tuple2(Term::atom(arinsal_term::atoms::NOCATCH), value);
        process.heap.abi.exc.freason = exc::EXC_ERROR;
    }
    // Port of erts/emulator/beam/beam_common.c:517-525 (handle_error: expand the error term,
    // stabilize the flags with PRIMARY_EXCEPTION, clear fvalue), OTP-29.1.1.
    let reason =
        crate::native_helpers::expand_error_value(process, process.heap.abi.exc.freason, value);
    process.heap.abi.exc.freason = exc::primary_exception(process.heap.abi.exc.freason);
    process.heap.abi.exc.fvalue = Term::NIL.tagged_word();
    let class = crate::native_helpers::get_exc_class(process.heap.abi.exc.freason);
    let trace = crate::native_hooks::from_raw(process.heap.abi.ftrace);
    if (process.heap.abi.catches != 0 || process.return_trace_frames != 0)
        && process.heap.abi.exc.freason & exc::EXF_PANIC == 0
    {
        // `handle_error` publishes the exception registers before `next_catch` can trace a
        // frame, so every exception event reads the same class and reason as the handler.
        crate::raw::beam_common_ffi::write_error_registers(
            reg,
            reason,
            trace,
            crate::native_helpers::exception_tag(class),
        );
        let handler = arinsal_sched::erts_proc_sched_data(process, |process, esdp| {
            arinsal_sched::RunCtx::with_current(esdp, |ctx| {
                crate::native_bridge::next_catch(&mut Vm {}, process, reg, Some(ctx))
            })
        })
        .flatten()
        .expect("next_catch runs in the process's slice")
        .expect("next_catch: exception trace event");
        if handler != 0 {
            process
                .heap
                .set_stack_pointer(process.heap.abi.stop.wrapping_add(arinsal_term::CP_WORDS));
            process.heap.abi.ftrace = 0;
            return handler;
        }
        assert_eq!(process.heap.abi.catches, 0, "Catch not found");
    }
    terminate_proc(process, class, reason);
    0
}

/// Terminates `c_p`, whose exception found no catch: an error gets its symbolic stacktrace
/// (`add_stacktrace`), an EXF_LOG exception is logged, then `erts_do_exit_process`. The
/// generated code goes to `do_schedule` once `handle_error` returns NULL.
// Port of erts/emulator/beam/beam_common.c:685-725 (terminate_proc), OTP-29.1.1.
#[inline(never)]
fn terminate_proc(process: &mut Process, class: arinsal_term::exc::Class, value: Term) {
    process.heap.abi.exc.fvalue = raw(value);
    let stack = if class == arinsal_term::exc::Class::Error {
        let trace = crate::stacktrace::build_stacktrace(
            process,
            crate::native_hooks::from_raw(process.heap.abi.ftrace),
        );
        arinsal_term::to_owned(trace).unwrap_or(arinsal_etf::OwnedTerm::Nil)
    } else {
        arinsal_etf::OwnedTerm::Nil
    };
    let value = crate::native_hooks::from_raw(process.heap.abi.exc.fvalue);
    let reason = arinsal_term::to_owned(value)
        .unwrap_or(arinsal_etf::OwnedTerm::Atom("system_limit".into()));
    let raised = crate::VmError::Raised(Box::new(crate::exceptions::Raised {
        class,
        reason,
        stack,
    }));
    arinsal_sched::erts_proc_sched_data(process, |process, esdp| {
        arinsal_sched::RunCtx::with_current(esdp, |ctx| process.terminate_proc(ctx, raised))
    })
    .flatten()
    .expect("terminate_proc runs in the process's slice");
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
    let Some((process, registers)) = crate::native_hooks::enter_runtime_reg(c_p, reg) else {
        return 0;
    };
    let Some(function) = term(func).as_atom() else {
        return 0;
    };
    call_error_handler_core(process, registers, mfa, mfa_pointer, function)
}

/// Implements the lookup and argument setup shared with the current ARM trampoline ABI.
// Port of erts/emulator/beam/beam_common.c:1308-1345 (call_error_handler), OTP-29.1.1.
pub(crate) fn call_error_handler_core(
    process: &mut Process,
    registers: &mut arinsal_beamasm::SchedulerRegisters,
    mfa: (arinsal_term::Atom, arinsal_term::Atom, u32),
    mfa_pointer: *const arinsal_term::ErtsCodeMfa,
    function: arinsal_term::Atom,
) -> usize {
    let Some(runtime) = process.runtime.as_ref() else {
        return 0;
    };
    let handler = crate::proc_create::raw::erts_psd_get_term(
        &process.psd,
        crate::proc_create::raw::ERTS_PSD_ERROR_HANDLER,
    )
    .and_then(Term::as_atom)
    .unwrap_or(arinsal_term::atoms::ERROR_HANDLER);
    let code_ix = registers.active_code_ix as usize;
    let Some(handler_export) = runtime
        .export_entry((handler, function, 3), code_ix)
        .filter(|ep| {
            !crate::export::is_export_trampoline_active(ep, code_ix)
                || crate::export::has_export_breakpoint(ep)
        })
    else {
        if !mfa_pointer.is_null() {
            process.heap.abi.current = mfa_pointer.cast();
        }
        process.heap.abi.exc.freason = exc::EXC_UNDEF;
        return 0;
    };
    let arity = mfa.2 as usize;
    if registers.x_reg_array.len() < arity {
        set_system_limit(process);
        return 0;
    }
    process.ensure_objv(arity.saturating_mul(2), &mut registers.x_reg_array[..arity]);
    let args: smallvec::SmallVec<[Term; 8]> =
        smallvec::SmallVec::from_slice(&registers.x_reg_array[..arity]);
    let Ok(args) =
        TermBuilder::new(&mut crate::ProcessHeapHandle(&mut process.heap)).list_from_iter(args)
    else {
        set_system_limit(process);
        return 0;
    };
    registers.x_reg_array[0] = Term::atom(mfa.0);
    registers.x_reg_array[1] = Term::atom(mfa.1);
    registers.x_reg_array[2] = args;
    std::ptr::from_ref(handler_export) as usize
}

/// Adds the symbolic stacktrace to an error value.
// Port of erts/emulator/beam/beam_common.c:731-735 (add_stacktrace), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn add_stacktrace(c_p: *mut ProcessHeader, value: u64, exception: u64) -> u64 {
    let Some(process) = crate::native_hooks::enter_runtime(c_p) else {
        return Term::NON_VALUE.tagged_word();
    };
    let value = term(value);
    let exception = term(exception);
    let trace = crate::stacktrace::build_stacktrace(process, exception);
    raw(process.heap.halloc_tuple2(value, trace))
}

/// Restores the primary exception bits from a saved stacktrace.
// Port of erts/emulator/beam/beam_common.c:1089-1097 (erts_sanitize_freason), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_sanitize_freason(c_p: *mut ProcessHeader, exception: u64) {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return;
    };
    process.heap.abi.exc.freason = crate::stacktrace::raw_freason(term(exception))
        .map(arinsal_term::exc::primary_exception)
        .unwrap_or(arinsal_beamasm::exc::EXC_ERROR);
}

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

/// Builds a map from the key/value operands embedded by the loader.
// Port of erts/emulator/beam/beam_common.c:1864-1923 (erts_gc_new_map), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_gc_new_map(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    live: u64,
    n: u64,
    data: *const u64,
) -> u64 {
    let Some((process, registers)) = crate::native_hooks::enter_runtime_reg(c_p, reg) else {
        return Term::NON_VALUE.tagged_word();
    };
    let (Ok(live), Ok(n)) = (usize::try_from(live), usize::try_from(n)) else {
        return set_system_limit(process);
    };
    if n % 2 != 0 {
        return set_system_limit(process);
    }
    let need = arinsal_maps::new_map_need(n);
    if !ensure_x_roots(process, registers, need, live) {
        return set_system_limit(process);
    }
    let stack = process.heap.abi.stop.cast_const();
    raw(arinsal_maps::gc_new_map(
        n,
        |index| {
            term(
                raw::read_operand(data, index, reg, stack).unwrap_or(Term::NON_VALUE.tagged_word()),
            )
        },
        &mut crate::ProcessHeapHandle(&mut process.heap),
    ))
}

/// Builds a compiler-literal-key flatmap from embedded values.
// Port of erts/emulator/beam/beam_common.c:1925-1957 (erts_gc_new_small_map_lit), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_gc_new_small_map_lit(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    keys_literal: u64,
    live: u64,
    data: *const u64,
) -> u64 {
    let Some((process, registers)) = crate::native_hooks::enter_runtime_reg(c_p, reg) else {
        return Term::NON_VALUE.tagged_word();
    };
    let Ok(live) = usize::try_from(live) else {
        return set_system_limit(process);
    };
    let keys_literal = term(keys_literal);
    let Some(tuple) = arinsal_term::raw::Tuple::try_from(keys_literal).ok() else {
        return set_system_limit(process);
    };
    let n = tuple.arity();
    let need = n.saturating_add(4);
    if !ensure_x_roots(process, registers, need, live) {
        return set_system_limit(process);
    }
    let stack = process.heap.abi.stop.cast_const();
    let mut values = [Term::NIL; 32];
    if n > values.len() {
        return set_system_limit(process);
    }
    for (index, value) in values[..n].iter_mut().enumerate() {
        let Some(bits) = raw::read_operand(data, index, reg, stack) else {
            return set_system_limit(process);
        };
        *value = term(bits);
    }
    let result = TermBuilder::new(&mut crate::ProcessHeapHandle(&mut process.heap))
        .flatmap_with_key_tuple(keys_literal, &values[..n]);
    match result {
        Ok(map) => raw(map),
        Err(_) => set_system_limit(process),
    }
}

/// Applies an associative map update from an embedded key/value vector.
// Port of erts/emulator/beam/beam_common.c:1960-2192 (erts_gc_update_map_assoc), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_gc_update_map_assoc(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    live: u64,
    n: u64,
    data: *const u64,
) -> u64 {
    let Some((process, registers)) = crate::native_hooks::enter_runtime_reg(c_p, reg) else {
        return Term::NON_VALUE.tagged_word();
    };
    let (Ok(live), Ok(n)) = (usize::try_from(live), usize::try_from(n)) else {
        return set_system_limit(process);
    };
    if n % 2 != 0 || live >= registers.x_reg_array.len() {
        return set_system_limit(process);
    }
    let source = registers.x_reg_array[live];
    let need = arinsal_maps::update_map_assoc_need(source, n);
    if !ensure_x_roots(process, registers, need, live.saturating_add(1)) {
        return set_system_limit(process);
    }
    let source = registers.x_reg_array[live];
    let stack = process.heap.abi.stop.cast_const();
    match arinsal_maps::gc_update_map_assoc(
        source,
        n,
        |index| {
            term(
                raw::read_operand(data, index, reg, stack).unwrap_or(Term::NON_VALUE.tagged_word()),
            )
        },
        &mut crate::ProcessHeapHandle(&mut process.heap),
    ) {
        Ok(map) => raw(map),
        Err(error) => set_map_error(process, error),
    }
}

/// Applies an exact map update from an embedded key/value vector.
// Port of erts/emulator/beam/beam_common.c:2203-2344 (erts_gc_update_map_exact), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_gc_update_map_exact(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    live: u64,
    n: u64,
    data: *const u64,
) -> u64 {
    let Some((process, registers)) = crate::native_hooks::enter_runtime_reg(c_p, reg) else {
        return Term::NON_VALUE.tagged_word();
    };
    let (Ok(live), Ok(n)) = (usize::try_from(live), usize::try_from(n)) else {
        return set_system_limit(process);
    };
    if n % 2 != 0 || live >= registers.x_reg_array.len() {
        return set_system_limit(process);
    }
    let source = registers.x_reg_array[live];
    let need = arinsal_maps::update_map_exact_need(source);
    if !ensure_x_roots(process, registers, need, live.saturating_add(1)) {
        return set_system_limit(process);
    }
    let source = registers.x_reg_array[live];
    let stack = process.heap.abi.stop.cast_const();
    match arinsal_maps::gc_update_map_exact(
        source,
        n,
        |index| {
            term(
                raw::read_operand(data, index, reg, stack).unwrap_or(Term::NON_VALUE.tagged_word()),
            )
        },
        &mut crate::ProcessHeapHandle(&mut process.heap),
    ) {
        Ok(map) => raw(map),
        Err(error) => set_map_error(process, error),
    }
}

mod raw {
    //! Loader-table reads and `Eterm *` result stores for `beam_common.c`.
    // Port of erts/emulator/beam/beam_common.c (GET_TERM/PUT_TERM_REG), OTP-29.1.1.

    const LOADER_TAG_MASK: u64 = 0x0f;
    const LOADER_TAG_SIZE: u32 = 4;
    const LOADER_X_REG: u64 = 0x3;
    const LOADER_Y_REG: u64 = 0x7;

    /// Reads one operand from the immutable vararg table, resolving loader-tagged registers.
    pub(super) fn read_operand(
        data: *const u64,
        index: usize,
        reg: *mut u64,
        stack: *const u64,
    ) -> Option<u64> {
        let descriptor = crate::raw::beam_common_ffi::read_optional_word(data, index)?;
        match descriptor & LOADER_TAG_MASK {
            LOADER_X_REG => crate::raw::beam_common_ffi::read_optional_word(
                reg.cast_const(),
                (descriptor >> LOADER_TAG_SIZE) as usize,
            ),
            LOADER_Y_REG => crate::raw::beam_common_ffi::read_optional_word(
                stack,
                (descriptor >> LOADER_TAG_SIZE) as usize,
            ),
            _ => Some(descriptor),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::erl_map::{erts_maps_get, erts_maps_put, erts_maps_update};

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
        let atoms = arinsal_term::global_atoms();
        let key_a = Term::atom(atoms.intern("rt_a").unwrap());
        let key_b = Term::atom(atoms.intern("rt_b").unwrap());
        let one = Term::small(1).unwrap();
        let two = Term::small(2).unwrap();
        let three = Term::small(3).unwrap();
        let four = Term::small(4).unwrap();
        let five = Term::small(5).unwrap();
        let six = Term::small(6).unwrap();
        let mut process = crate::Process::new();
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
            crate::beam_jit_common::beam_jit_get_map_elements(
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

    fn own(bits: u64) -> arinsal_etf::OwnedTerm {
        arinsal_term::to_owned(crate::native_hooks::from_raw(bits)).unwrap()
    }
}
