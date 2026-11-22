use super::*;

/// What the exit of a native call asks of the entry loop.
// Port of erts/emulator/beam/jit/arm/process_main.cpp (the labels `process_main` jumps to
// after a native call returns to the scheduler), OTP-29.1.1.
// The arms are the entry loop's own, moved as they were; their exits are explicit returns.
#[allow(clippy::needless_return)]
pub(super) fn context_switch(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    reg: &mut SchedulerRegisters,
    outcome: arinsal_beamasm::ExitReason,
    code_ptr: usize,
) -> Result<Flow, VmError> {
    match outcome {
        arinsal_beamasm::ExitReason::Yield => {
            #[cfg(target_arch = "aarch64")]
            crate::beamasm_integration::count_native_yield();
            // do_schedule: a receive's wait cleared ERTS_PSFLG_ACTIVE (beam_jit_wait_locked).
            if ctx.proc_state().load(std::sync::atomic::Ordering::Acquire)
                & arinsal_sched::psflg::ACTIVE
                == 0
            {
                return Ok(Flow::Break(Ok(RunState::Wait)));
            }
            return Ok(Flow::Break(Ok(RunState::Yield)));
        }
        #[cfg(target_arch = "aarch64")]
        arinsal_beamasm::ExitReason::CallUnported {
            target_pc,
            resume_pc,
        } => {
            crate::beamasm_integration::count_call_unported(
                target_pc,
                crate::bif_traps::pending_export_trap(process)
                    .map(|export| (export.module(), export.function(), export.arity() as usize)),
                reg.x_reg_array[0],
            );
            // The native call site names the caller only if the called BIF
            // raises; any other continuation must not inherit it.
            let call_site_pc = std::mem::take(&mut process.native_error_pc);
            process.set_native_retry_site(Some((resume_pc, call_site_pc)));
            if target_pc == arinsal_beamasm::dispatch::RETURN_TO_DISPATCH_IDENTITY {
                // A traced native return: its return_from events are out
                // and its frame is gone; resume_pc is the caller.
                if let Some(event) = process
                    .cold_mut()
                    .native_return_events
                    .take()
                    .map(|boxed| *boxed)
                {
                    trace_native_return_event(process, ctx, event)?;
                }
                let bridge = arinsal_beamasm::rt::arinsal_enter_native_return as *const () as usize;
                if resume_pc == bridge {
                    if !resume_after_native_return(process) {
                        return Ok(Flow::Break(Ok(RunState::Done(reg.x_reg_array[0]))));
                    }
                } else {
                    process.native_continuation_resume = true;
                    process.set_native_resume_arity(1);
                    process.set_native_pc(Some(resume_pc));
                }
                return Ok(Flow::Continue);
            }
            // Port of erts/emulator/beam/erl_process.c (erts_schedule:
            // `ERTS_PSFLG_DIRTY_CPU_PROC` / `ERTS_PSFLG_DIRTY_IO_PROC` enqueue) and
            // beam_common.c (erts_dirty_process_main: `op_call_bif_W`). A dirty BIF wrap
            // traps with `c_p->i` at the `ErtsNativeFunc` trampoline (not an export).
            // erts_nfunc_schedule already wrote `c_p->arity = argc`. slice_end uses
            // `gc_live` when `native_pc` is unset; do not point `native_pc` at the
            // trampoline (it is `op_call_bif_W`, not ARM).
            if !ctx.scheduler_type().is_dirty() {
                use arinsal_sched::psflg;
                let state = ctx.proc_state().load(std::sync::atomic::Ordering::Acquire);
                let kind = if state & psflg::DIRTY_CPU_PROC != 0 {
                    Some(arinsal_sched::DirtyKind::Cpu)
                } else if state & psflg::DIRTY_IO_PROC != 0 {
                    Some(arinsal_sched::DirtyKind::Io)
                } else {
                    None
                };
                if let Some(kind) = kind {
                    if let Some(nep) = crate::erl_nfunc_sched::get_nfunc_trap_wrapper(process) {
                        let argc = nep.get().argc;
                        if argc >= 0 {
                            process.heap.abi.arity = argc as u8;
                            process.gc_live = argc as usize;
                        }
                    }
                    process.set_native_pc(None);
                    return Ok(Flow::Break(Err(VmError::Dirty(kind))));
                }
            }
            if let Some((line, live)) =
                arinsal_beamasm::dispatch::decode_line_breakpoint_identity(target_pc)
            {
                // Port of erts/emulator/beam/beam_bp.c:1821-1865
                // (erts_line_breakpoint_hit__prepare_call), OTP-29.1.1:
                // spill the live X registers, then call
                // erts_internal:breakpoint/4; the native code at
                // `resume_pc` restores them when it returns.
                let function = crate::native_function_at(resume_pc).ok_or_else(|| {
                    VmError::Unsupported(format!(
                        "native line breakpoint resume address is unregistered: {resume_pc:#x}"
                    ))
                })?;
                if process
                    .heap
                    .stack_get(0)
                    .is_some_and(|word| word.tagged_word() as usize == resume_pc)
                {
                    process.heap.release_stack(1);
                }
                let live = usize::from(live);
                let handler = crate::code_ix::code_tables(crate::code_ix::erts_active_code_ix())
                    .loaded
                    .get("erts_internal")
                    .is_some_and(|id| {
                        crate::code_ix::code_tables(crate::code_ix::erts_active_code_ix()).modules
                            [*id]
                            .functions
                            .iter()
                            .any(|(_, name, arity)| *name == "breakpoint" && *arity == 4)
                    });
                // The handler's own breakpoints are not reported.
                let cycle = function.module == "erts_internal"
                    && function.function == "breakpoint"
                    && function.arity == 4;
                // Port of erts/emulator/beam/emu/instrs.tab:1269-1286
                // (i_enabled_line_breakpoint), OTP-29.1.1: the frame's own
                // return address, then the spilled registers above it.
                let site = crate::beamasm_integration::line_breakpoint_site(resume_pc).ok_or_else(
                    || {
                        VmError::Unsupported(format!(
                            "native line breakpoint site is unregistered: {resume_pc:#x}"
                        ))
                    },
                )?;
                // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:276-292
                // (emit_i_line_breakpoint_trampoline_shared), OTP-29.1.1:
                // collect when the spilled registers and S_RESERVED do not fit.
                process.ensure_objv(
                    live + 2 + arinsal_term::S_RESERVED,
                    &mut reg.x_reg_array[..live],
                );
                if !process.heap.reserve_stack(1)
                    || !process
                        .heap
                        .stack_set(0, crate::proc_create::native_continuation_term(site))
                    || !process.heap.reserve_stack(live)
                {
                    return Ok(Flow::Break(Err(VmError::Unsupported(
                        "line breakpoint stack is full".into(),
                    ))));
                }
                for index in 0..live {
                    let value = reg.x_reg_array[index];
                    if !process.heap.stack_set(index, value) {
                        break;
                    }
                }
                if !handler || cycle {
                    process.native_continuation_resume = true;
                    process.set_native_resume_arity(1);
                    process.set_native_pc(Some(resume_pc));
                    return Ok(Flow::Continue);
                }
                if !process.heap.reserve_stack(1)
                    || !process
                        .heap
                        .stack_set(0, crate::proc_create::native_continuation_term(resume_pc))
                {
                    return Ok(Flow::Break(Err(VmError::Unsupported(
                        "line breakpoint stack is full".into(),
                    ))));
                }
                let module_atom = arinsal_term::global_atoms()
                    .intern(function.module)
                    .map_err(|_| VmError::Unsupported("atom table".into()))?;
                let function_atom = arinsal_term::global_atoms()
                    .intern(function.function)
                    .map_err(|_| VmError::Unsupported("atom table".into()))?;
                let handler_module = arinsal_term::global_atoms()
                    .intern("erts_internal")
                    .map_err(|_| VmError::Unsupported("atom table".into()))?;
                let handler_function = arinsal_term::global_atoms()
                    .intern("breakpoint")
                    .map_err(|_| VmError::Unsupported("atom table".into()))?;
                reg.x_reg_array[0] = Term::atom(module_atom);
                reg.x_reg_array[1] = Term::atom(function_atom);
                reg.x_reg_array[2] =
                    Term::small(i64::from(function.arity)).expect("arity is a small integer");
                reg.x_reg_array[3] = Term::small(i64::from(line)).expect("line is a small integer");
                reg.x_reg_array[4] = Term::atom(handler_module);
                reg.x_reg_array[5] = Term::atom(handler_function);
                process.gc_live = 4;
                process.native_apply = true;
                let result = crate::beam_common::fixed_apply(
                    process,
                    &mut reg.x_reg_array,
                    4,
                    &mut Vm {},
                    Some(ctx),
                );
                process.native_apply = false;
                match result? {
                    crate::ImportOutcome::Dispatch => {}
                    crate::ImportOutcome::Yield => {
                        if process.native_pc().is_some() && native_transfer_continues(process) {
                            return Ok(Flow::Continue);
                        }
                        return Ok(Flow::Break(Ok(RunState::Yield)));
                    }
                    crate::ImportOutcome::Returned(value) => {
                        reg.x_reg_array[0] = value;
                        if process.native_pc().is_none() {
                            return Ok(Flow::Break(Ok(RunState::Done(value))));
                        }
                    }
                }
                return Ok(Flow::Continue);
            }
            if target_pc == crate::bif_traps::bif_export_trap_pc() {
                // A BIF called from native code returned THE_NON_VALUE with TRAP: the call
                // fragment pushed the caller's CP and context-switches with `c_p->i` =
                // beam_bif_export_trap. The export runs only after the schedule-in, which
                // charges its reductions to the next slice.
                // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:525-536
                // (the light BIF fragment's trap path: emit_enter_erlang_frame, then
                // context_switch_simplified with ARG3 = c_p->i), OTP-29.1.1.
                process.set_native_retry_site(None);
                crate::native_bridge::resume_at_i(process);
                return Ok(Flow::Break(Ok(RunState::Yield)));
            }
            let Some(export) = crate::beamasm_integration::export_dispatch(target_pc) else {
                return Err(VmError::Unsupported(format!(
                    "unknown native export entry {target_pc:#x}"
                )));
            };
            let atoms = arinsal_term::global_atoms();
            let module_atom = export.module();
            let function_atom = export.function();
            let module = atoms.text(module_atom).expect("export module is an atom");
            let function = atoms
                .text(function_atom)
                .expect("export function is an atom");
            let arity = export.arity() as usize;
            let bif_number = export.bif_number();
            let trap_export = export.trampoline_op() == arinsal_term::OP_CALL_BIF_W;
            let resolved = crate::natives::bif_classification(bif_number).unwrap_or({
                if trap_export {
                    (arinsal_loader::ImportClass::Native, 0)
                } else {
                    (arinsal_loader::ImportClass::Remote, 0)
                }
            });
            if trace_boot_enabled() && module == "prim_file" {
                eprintln!(
                    "arinsal boot: export dispatch {module}:{function}/{arity} class={:?}",
                    resolved.0
                );
            }
            process.gc_live = arity;
            if bif_number >= 0 || trap_export {
                // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:388-397
                // (call_light_bif_shared), OTP-29.1.1: the call was routed here by
                // `Export.is_bif_traced`; a BIF is never re-decided, the breakpoint
                // matching below records what its flags select.
                let saved_arguments: smallvec::SmallVec<[Term; 8]> =
                    smallvec::SmallVec::from_slice(&reg.x_reg_array[..arity]);
                let collections_before = process.stats.gc.collections;
                // These exports use the same C-file ports as the interpreter call path.
                // A BIF native code already called left an outcome only the scheduler
                // completes: finish the call with it, without calling the BIF again.
                let outcome = process
                    .cold
                    .as_mut()
                    .and_then(|cold| cold.bif_outcome.take());
                let result = if let Some(outcome) = outcome {
                    Some(Err(*outcome))
                } else {
                    // The BIF runs at the native call site (erts c_p->i).
                    let position_before = process.position_marker();
                    process.native_call_pc = call_site_pc;
                    let traced = if export
                        .is_bif_traced
                        .load(std::sync::atomic::Ordering::Acquire)
                        != 0
                    {
                        (Vm {}).trace_native_call_named(
                            process,
                            ctx,
                            module,
                            function,
                            arity,
                            (usize::MAX, call_site_pc),
                            // The trampoline pushed the CP: a tail apply's is a trace
                            // frame of its caller (fixup_cp_before_trace).
                            crate::trace::StackScan::Top,
                        )
                    } else {
                        None
                    };
                    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp
                    // (call_light_bif_shared), OTP-29.1.1: a light BIF
                    // runs with E at the caller's frame; the return
                    // address is pushed only when it traps. A heavy BIF
                    // is entered through its export entry, whose frame
                    // holds the return address.
                    let light =
                        process.native_light_bif_call && crate::bif_table::is_light_bif(bif_number);
                    let hidden = usize::from(
                        light
                            && process
                                .heap
                                .stack_get(0)
                                .is_some_and(|word| word.tagged_word() as usize == resume_pc),
                    );
                    process.heap.set_bif_hidden_words(hidden);
                    let result =
                        (Vm {}).dispatch_native(process, ctx, module, function, arity, resolved);
                    process.heap.set_bif_hidden_words(0);
                    process.native_call_pc = 0;
                    // A BIF that traps to an Erlang export (erts BIF_TRAP*)
                    // context-switches to beam_bif_export_trap, which runs
                    // the export on schedule-in. Port of erts/emulator/beam/
                    // jit/arm/instr_bif.cpp (trap to the export), OTP-29.1.1.
                    let result = match result {
                        Some(Err(VmError::TrapExport(trap))) => {
                            // The yield below is the trap's context switch.
                            crate::natives::bif::erts_bif_prep_trap(
                                process,
                                &mut reg.x_reg_array,
                                &trap,
                            );
                            // call_light_bif_shared pushes the return address only when the
                            // BIF traps (emit_enter_erlang_frame before the context switch);
                            // a heavy BIF's export frame already holds it.
                            // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:525-536,
                            // OTP-29.1.1.
                            if light && hidden == 0 {
                                process
                                    .push_native_continuation(resume_pc)
                                    .map_err(|error| VmError::Unsupported(error.into()))?;
                            }
                            process.set_native_retry_site(None);
                            crate::native_bridge::resume_at_i(process);
                            return Ok(Flow::Break(Ok(RunState::Yield)));
                        }
                        other => other,
                    };
                    if let (Some((module, function, args)), Some(result)) = (&traced, &result) {
                        (Vm {}).trace_native_return(process, ctx, module, function, args, result);
                    }
                    // Port of erts/emulator/beam/beam_bif_load.c:793
                    // (call_on_load_function_1), OTP-29.1.1: the BIF traps
                    // into the on_load function like a call; the native
                    // continuation the trampoline pushed is its CP.
                    if module == "erlang"
                        && function == "call_on_load_function"
                        && matches!(result, Some(Ok(_)))
                        && process.position_marker() != position_before
                    {
                        process.tick();
                        return Ok(Flow::Continue);
                    }
                    result
                };
                // Interpreter-style BIF errors raise like traps, as in
                // the interpreter's own call_ext path.
                let result = match result {
                    Some(Err(VmError::Exception { reason, frame })) => Some(Err(VmError::Trap(
                        legacy_exception_trap(process, &reg.x_reg_array, &reason, &frame)?,
                    ))),
                    other => other,
                };
                if let Some(result) = result {
                    let value = match result {
                        Ok(value) => value,
                        Err(VmError::Trap(mut trap)) => {
                            // Port of erts/emulator/beam/beam_common.c
                            // (save_stacktrace: a failing BIF is the top
                            // frame, the calling function the next one),
                            // OTP-29.1.1.
                            // erts omits erlang:error/1,2,3 from the trace
                            // (beam_common.c save_stacktrace).
                            if trap.class == arinsal_term::exc::Class::Error
                                && trap.top.is_none()
                                && trap.trace.is_none()
                                && !(module == "erlang" && function == "error")
                            {
                                trap.top = Some(crate::stacktrace::TopFrame::Bif {
                                    module: module_atom,
                                    function: function_atom,
                                    // The X registers still hold the arguments, moved
                                    // by any collection the call ran; the copies taken
                                    // before it are stale.
                                    args: crate::stacktrace::BifArgs::from_terms(
                                        &reg.x_reg_array[..saved_arguments.len()],
                                    )?,
                                    info: crate::stacktrace::BifErrorInfo::Plain,
                                });
                            }
                            process.native_error_pc = call_site_pc;
                            // The BIF does not return: drop the native
                            // continuation the trap pushed as its CP, which
                            // erts never creates for a BIF call.
                            if process
                                .heap
                                .stack_get(0)
                                .is_some_and(|word| word.tagged_word() as usize == resume_pc)
                            {
                                process.heap.release_stack(1);
                            }
                            if let Some(error) =
                                crate::exceptions::resume(&mut Vm {}, process, Some(ctx), trap)?
                            {
                                return Ok(Flow::Break(Err(error)));
                            }
                            process.heap.abi.exc.freason = 0;
                            process.heap.abi.exc.fvalue = 0;
                            process.heap.abi.ftrace = 0;
                            return Ok(Flow::Continue);
                        }
                        // ERTS_BIF_YIELD (e.g. a persistent_term updater
                        // waiting for thread progress): the native call is
                        // redone when the process is scheduled again.
                        Err(VmError::Yield) => {
                            // A collection the call ran (the epilogue of a
                            // yielding BIF that allocated) moved the
                            // registers; the copies taken before it are stale.
                            if process.stats.gc.collections == collections_before {
                                for (register, value) in
                                    reg.x_reg_array.iter_mut().zip(&saved_arguments)
                                {
                                    *register = *value;
                                }
                            }
                            process.set_native_retry(Some(target_pc));
                            process.set_native_pc(Some(code_ptr));
                            return Ok(Flow::Break(Ok(RunState::Yield)));
                        }
                        // A dirty BIF called on a normal scheduler is redone
                        // on a dirty one (erts_schedule_bif), OTP-29.1.1.
                        Err(VmError::Dirty(kind)) => {
                            // A collection after the dirty schedule trap
                            // (erts_gc_after_bif_call_lhf) moved the registers; the
                            // copies taken before it are stale.
                            if process.stats.gc.collections == collections_before {
                                for (register, value) in
                                    reg.x_reg_array.iter_mut().zip(&saved_arguments)
                                {
                                    *register = *value;
                                }
                            }
                            process.set_native_retry(Some(target_pc));
                            process.set_native_pc(Some(code_ptr));
                            return Ok(Flow::Break(Err(VmError::Dirty(kind))));
                        }
                        // Port of erts/emulator/beam/beam_common.c:1568
                        // (erts_hibernate), OTP-29.1.1: hibernate/3 discarded
                        // the stack, so the native caller is gone; the process
                        // resumes through apply/3 like the interpreter's path.
                        Err(VmError::Unsupported(_)) if hibernate_stopped(process) => {
                            // hibernate/0 keeps its stack: after the wakeup the
                            // native call is retried and returns `ok` in place.
                            if hibernate_resumes_in_place(process) {
                                hibernate_fetch_collect(process, ctx)?;
                                process.set_native_retry(Some(target_pc));
                                process.set_native_pc(Some(code_ptr));
                                return Ok(Flow::Break(Ok(RunState::Wait)));
                            }
                            process.set_native_pc(None);
                            process.native_continuation_resume = false;
                            if hibernate_fetch_collect(process, ctx)? {
                                if process.runtime.is_some() {
                                    // Port of erts `F_HIBERNATE_SCHED` in `p->flags`: the process tests its own flag.
                                    process.set_hibernate_sched(true);
                                }
                                return Ok(Flow::Break(Ok(RunState::Wait)));
                            }
                            hibernate_wakeup(process, reg)?;
                            return Ok(Flow::Continue);
                        }
                        Err(error) => return Err(error),
                    };
                    reg.x_reg_array[0] = value;
                    if !resume_after_native_return(process) {
                        return Ok(Flow::Break(Ok(RunState::Done(value))));
                    }
                    // Port of erts/emulator/beam/erl_process.c:10190: a
                    // finished dirty job continues on a normal scheduler.
                    if ctx.scheduler_type().is_dirty() {
                        return Ok(Flow::Break(Ok(RunState::Yield)));
                    }
                    return Ok(Flow::Continue);
                }
            }
            let loaded = crate::code_ix::code_tables(crate::code_ix::erts_active_code_ix())
                .loaded
                .get(module)
                .copied();
            let module_id = match loaded {
                Some(module_id) => module_id,
                // Port of erts/emulator/beam/beam_common.c:1294 (call_error_handler), OTP-29.1.1:
                // unresolved exports delegate module loading to Erlang code.
                None => {
                    let saved = reg.x_reg_array[..arity].to_vec();
                    let called = crate::beam_common::call_error_handler(
                        process,
                        (module, function, arity),
                        &mut reg.x_reg_array,
                        "undefined_function",
                        &mut Vm {},
                        None,
                    );
                    let outcome = match called {
                        Ok(outcome) => outcome,
                        Err(error) => {
                            if let Some(error) =
                                raise_undefined_call(&mut Vm {}, process, ctx, &saved, error)?
                            {
                                return Ok(Flow::Break(Err(error)));
                            }
                            return Ok(Flow::Continue);
                        }
                    };
                    match outcome {
                        crate::ImportOutcome::Dispatch => {}
                        crate::ImportOutcome::Yield => {
                            if process.native_pc().is_some() && native_transfer_continues(process) {
                                return Ok(Flow::Continue);
                            }
                            return Ok(Flow::Break(Ok(RunState::Yield)));
                        }
                        crate::ImportOutcome::Returned(value) => {
                            reg.x_reg_array[0] = value;
                            if process.native_pc().is_none() {
                                return Ok(Flow::Break(Ok(RunState::Done(value))));
                            }
                            if ctx.scheduler_type().is_dirty() {
                                return Ok(Flow::Break(Ok(RunState::Yield)));
                            }
                        }
                    }
                    return Ok(Flow::Continue);
                }
            };
            // Port of erts/emulator/beam/beam_bp.c (erts_generic_breakpoint
            // through the export's breakpoint trampoline), OTP-29.1.1: a
            // call through an export with a global call breakpoint reports
            // the call, then enters the function's code; a traced return
            // leaves through the native trace stub.
            if crate::export::has_export_breakpoint(export) {
                let module = Arc::clone(
                    &crate::code_ix::code_tables(crate::code_ix::erts_active_code_ix()).modules
                        [module_id],
                );
                let function = module
                    .exports
                    .iter()
                    .position(|slot| slot.function == function && usize::from(slot.arity) == arity)
                    .and_then(|index| module.export_entry_targets.get(index))
                    .and_then(|&entry| {
                        crate::beamasm_integration::erts_code_hdr_function(module_id, entry)
                    });
                if let Some(function) = function {
                    let actions = crate::trace::executor_native_call_event(
                        &mut Vm {},
                        process,
                        ctx,
                        &function,
                        false,
                    )?;
                    crate::trace::push_native_trace_frame(
                        process,
                        function.start,
                        &actions,
                        &mut reg.x_reg_array[..usize::from(function.arity)],
                    )?;
                    process.gc_live = arity;
                    process.set_native_pc(Some(function.start));
                    // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp
                    // (emit_export_trampoline), OTP-29.1.1: the call's reduction is the
                    // function's own `i_test_yield` at `function.start`.
                    return Ok(Flow::Continue);
                }
            }
            let target_ip = crate::code_ix::code_tables(crate::code_ix::erts_active_code_ix())
                .modules[module_id]
                .export_slot(function, arity as u32)
                .map(arinsal_loader::ExportSlot::target);
            if let Some(target_ip) = target_ip {
                process.gc_live = arity;
                (Vm {}).set_position(process, module_id, target_ip)?;
                // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp
                // (emit_export_trampoline), OTP-29.1.1: the call's reduction is the
                // callee's own `i_test_yield` at its native entry.
            } else {
                let saved = reg.x_reg_array[..arity].to_vec();
                let called = crate::beam_common::call_error_handler(
                    process,
                    (module, function, arity),
                    &mut reg.x_reg_array,
                    "undefined_function",
                    &mut Vm {},
                    None,
                );
                let outcome = match called {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        if let Some(error) =
                            raise_undefined_call(&mut Vm {}, process, ctx, &saved, error)?
                        {
                            return Ok(Flow::Break(Err(error)));
                        }
                        return Ok(Flow::Continue);
                    }
                };
                match outcome {
                    crate::ImportOutcome::Dispatch => {}
                    crate::ImportOutcome::Yield => {
                        if process.native_pc().is_some() && native_transfer_continues(process) {
                            return Ok(Flow::Continue);
                        }
                        return Ok(Flow::Break(Ok(RunState::Yield)));
                    }
                    crate::ImportOutcome::Returned(value) => {
                        reg.x_reg_array[0] = value;
                        if process.native_pc().is_none() {
                            return Ok(Flow::Break(Ok(RunState::Done(value))));
                        }
                        if ctx.scheduler_type().is_dirty() {
                            return Ok(Flow::Break(Ok(RunState::Yield)));
                        }
                    }
                }
            }
            return Ok(Flow::Continue);
        }
        // The arm exit protocol: a native call site hands its call to the scheduler.
        // x86 call sites call the runtime symbols directly, as erts' jit/x86 does, and
        // nothing on x86 leaves native code with this kind.
        #[cfg(not(target_arch = "aarch64"))]
        arinsal_beamasm::ExitReason::CallUnported { target_pc, .. } => {
            let _ = code_ptr;
            return Err(VmError::Unsupported(format!(
                "x86 native code left with the arm call exit: {target_pc:#x}"
            )));
        }
        arinsal_beamasm::ExitReason::Returned => {
            if !resume_after_native_return(process) {
                return Ok(Flow::Break(Ok(RunState::Done(reg.x_reg_array[0]))));
            }
            return Ok(Flow::Continue);
        }
        arinsal_beamasm::ExitReason::Unsupported => {
            return Err(VmError::Unsupported("native execution unavailable".into()));
        }
    }
}
