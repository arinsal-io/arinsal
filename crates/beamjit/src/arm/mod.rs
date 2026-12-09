//! The arm64 module assembler driver: hands each specific instruction of the loader to the
//! AArch64 `BeamModuleAssembler` of `arinsal_beamasm`, the arm side of
//! erts/emulator/beam/jit/beam_jit_main.cpp (`beamasm_emit`, `beamasm_codegen`) and
//! jit/arm/beam_asm_module.cpp (`BeamModuleAssembler::emit`), OTP-29.1.1.
//!
//! The instruction dispatch is `arinsal_beamops::beamasm_emit!`, generated from the arm
//! specific-op table (`beamasm_emit.h`).

use crate::beam_asm::CompileError;
pub use arinsal_a64::exec::{
    CodeMemory, beamasm_flush_icache, beamasm_seal_module, beamasm_unseal_module, write_code,
};
use arinsal_beam::{self as beam, BeamFile};
use arinsal_beamasm::{
    beam_asm_global::BeamGlobalAssembler,
    module::{ArgVal, BeamCodeHeader, BeamModuleAssembler, ModuleError},
};
use arinsal_beamops::CoverageMode;
use arinsal_beamops::{self as beamops, BeamOpArg, erts_tables};
use arinsal_term::Term;

/// `beamasm_new_assembler(mod, num_labels, num_functions, file)`: the module assembler the
/// load emits into, with the module's type and lambda tables and the shared fragments its
/// emitters call.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:508-517 (beamasm_new_assembler) and
// jit/arm/beam_asm_module.cpp:84-104 (BeamModuleAssembler::BeamModuleAssembler), OTP-29.1.1.
pub fn beamasm_new_assembler(
    ga: &BeamGlobalAssembler,
    stp: &beamops::LoaderState,
    logger_file: Option<&str>,
) -> Result<BeamModuleAssembler, CompileError> {
    let beam = &stp.beam;
    let name = module_name(beam);
    let fail = |error: String| CompileError::Assemble(format!("{name}: {error}"));
    let mut assembler = BeamModuleAssembler::with_code_header(
        ga,
        beam.code.function_count as usize,
        crate::raw::stp_beam(stp),
    )
    .map_err(|error| fail(format!("{error:?}")))?;
    if let Some(path) = logger_file {
        assembler.set_logger_file(path);
    }
    for (index, lambda) in beam.lambdas.entries().iter().enumerate() {
        let total_arity = u8::try_from(lambda.arity).map_err(|_| {
            fail(format!(
                "lambda {} has invalid total arity {}",
                lambda.index, lambda.arity
            ))
        })?;
        let num_free = u8::try_from(lambda.num_free).map_err(|_| {
            fail(format!(
                "lambda {} has invalid free variable count {}",
                lambda.index, lambda.num_free
            ))
        })?;
        assembler
            .register_lambda(index as u32, lambda.label as u32, total_arity, num_free)
            .map_err(|error| fail(format!("lambda {index}: {error:?}")))?;
    }
    Ok(assembler)
}

/// `beam_load_prepare_emit(stp)`: `stp->ba = beamasm_new_assembler(...)`, then the code
/// header, the coverage tables, the labels, the lambda literals, the BIF imports and the line
/// tables of `stp`. `line_breakpoints` is `erts_debugger_flags`, `erts_coverage_mode` the
/// node's coverage mode.
// Port of erts/emulator/beam/jit/asm_load.c:47-195 (beam_load_prepare_emit), OTP-29.1.1.
pub fn beam_load_prepare_emit(
    ga: &BeamGlobalAssembler,
    stp: &mut beamops::LoaderState,
    logger_file: Option<&str>,
    line_breakpoints: bool,
    erts_coverage_mode: CoverageMode,
) -> Result<(), CompileError> {
    let ba = beamasm_new_assembler(ga, stp, logger_file)?;
    crate::raw::set_ba(stp, ba);
    stp.prepare_code_tables(line_breakpoints, erts_coverage_mode)?;
    Ok(())
}

/// `beamfile_read` and `beam_load_prepare_emit` of a module, then `load_code` and the
/// `beamasm_codegen` of `beam_load_finish_emit` with the module's literals and strings
/// patched: the module prepared outside a node. `stp->ba` stays for `beamasm_get_code` and
/// the other queries; the span holds the code.
// Port of erts/emulator/beam/beam_load.c:125-239 (erts_prepare_loading) and
// jit/asm_load.c:947-1132 (beam_load_finish_emit), OTP-29.1.1.
pub fn compile_module(
    beam_bytes: &[u8],
    ga: &BeamGlobalAssembler,
) -> Result<(Box<beamops::LoaderState>, CodeMemory), CompileError> {
    // `erts_alloc_loader_state`: the state is a block of its own, so `stp->beam` keeps the
    // address the assembler's `beam` holds.
    let mut stp = Box::new(beamops::LoaderState::new());
    beamops::beamfile_read(beam_bytes, &mut stp.beam)
        .map_err(|error| CompileError::Parse(format!("{error:?}")))?;
    beam_load_prepare_emit(ga, &mut stp, None, false, CoverageMode::None)?;
    crate::load_code(&mut stp, beam_bytes)?;
    let name = module_name(&stp.beam);
    let fail = |error: String| CompileError::Assemble(format!("{name}: {error}"));
    let strings = stp.strings(beam_bytes);
    let ba = crate::raw::beamasm_ba_mut(&mut stp).expect("stp->ba of beam_load_prepare_emit");
    ba.embed_rodata("str", strings);
    let in_hdr = *stp.load_hdr().expect("load_hdr of beam_load_prepare_emit");
    let ba = crate::raw::beamasm_ba_mut(&mut stp).expect("stp->ba of beam_load_prepare_emit");
    let (mut memory, _) =
        beamasm_codegen(ba, &in_hdr).map_err(|error| fail(format!("{error:?}")))?;
    let area = beam::beamfile_move_literals(&mut stp.beam);
    let ba = crate::raw::beamasm_ba(&stp).expect("stp->ba of beam_load_prepare_emit");
    let beam = &stp.beam;
    let statics = 0..beam.static_literals.count() as i64;
    let dynamics = (0..beam.dynamic_literals.count() as i64).map(|i| !i);
    for index in statics.chain(dynamics) {
        let literal = beam::beamfile_get_literal(beam, index);
        beamasm_patch_literal(ba, &mut memory, index, literal.tagged_word())
            .map_err(|error| fail(format!("literal {index}: {error:?}")))?;
    }
    if beam.strings.size > 0 {
        let string_table = beamasm_get_rodata(ba, "str").expect("embedded string table");
        beamasm_patch_strings(ba, &mut memory, string_table)
            .map_err(|error| fail(format!("string table: {error:?}")))?;
    }
    stp.set_literal_area(area);
    Ok((stp, memory))
}

/// The text of the module atom of `beam`.
fn module_name(beam: &BeamFile) -> &'static str {
    arinsal_term::global_atoms()
        .text(beam.module_atom())
        .unwrap_or_default()
}

/// `beam_load_emit_op(stp, tmp_op)` into `stp->ba`: the specific instruction
/// `stp->specific_op` with the generic instruction `op` and its `operands`, which the
/// massage rewrites in place into the `ArgVal`s `beamasm_emit` reads.
// Port of erts/emulator/beam/jit/asm_load.c:357-772 (beam_load_emit_op), OTP-29.1.1.
#[inline]
pub(crate) fn beam_load_emit_op(
    state: &mut beamops::LoaderState,
    op: u16,
    operands: &mut [BeamOpArg],
) -> Result<(), String> {
    let specific = state.specific_op as u16;
    let Some((name, sign)) = beamops::specific_op(specific) else {
        return Err(format!("no specific instruction {specific}"));
    };
    let args = crate::beam_load_massage_op(state, sign, operands)
        .map_err(|error| format!("{name}: {error}"))?;
    crate::raw::with_ba(state, |assembler, state| {
        beam_load_emit(assembler, state, op, specific, args)
            .map_err(|error| format!("{name}: {error}; operands {args:?}"))
    })
}

/// `beam_load_emit_op(stp, tmp_op)` from the massaged operands on, with `stp->ba`: the
/// function context before `beamasm_emit`, the line entries and coverage counters after it.
// Port of erts/emulator/beam/jit/asm_load.c:609-772 (beam_load_emit_op, after the operand
// massaging), OTP-29.1.1.
fn beam_load_emit(
    assembler: &mut BeamModuleAssembler,
    state: &mut beamops::LoaderState,
    op: u16,
    specific: u16,
    args: &[ArgVal],
) -> Result<(), String> {
    let id = i32::from(op);
    if id == erts_tables::GENOP_I_FUNC_INFO_4 {
        state
            .enter_function(args[2].val, args[3].val)
            .map_err(String::from)?;
    } else if id == erts_tables::GENOP_NIF_START_0 {
        state.mark_nif().map_err(String::from)?;
    } else if id == erts_tables::GENOP_FUNC_LINE_1 || id == erts_tables::GENOP_EMPTY_FUNC_LINE_0 {
        // The first line instruction of a function, preceding the func_info instruction.
        state.set_func_line();
    } else if id == erts_tables::GENOP_CALL_BIF_MFA_3 {
        // `emit_call_bif_mfa`: `bif_table[erts_active_export_entry(m, f, a)->bif_number].f`.
        let atom = |arg: ArgVal| {
            Term::from_immed_word(arg.val)
                .and_then(Term::as_atom)
                .map(|atom| atom.0)
                .ok_or_else(|| "call_bif_mfa atom".to_owned())
        };
        let (module, function) = (atom(args[0])?, atom(args[1])?);
        let function = crate::raw::bif_mfa(module, function, args[2].val as u32)?;
        assembler.set_call_bif_mfa_function(function);
    } else if id == erts_tables::GENOP_SEND_0 {
        // `emit_send`: the `send/2` trap export and its BIF.
        let (export, function) = crate::raw::send_target();
        assembler.set_send_target(export, function);
    }

    assembler
        .emit(usize::from(specific), args)
        .map_err(|error| format!("{error:?}"))?;
    // Port of erts/emulator/beam/jit/asm_load.c:663-772 (beam_load_emit_op after
    // `beamasm_emit`): the line entries, the coverage counters and the debug locations.
    let coverage_mode = CoverageMode::from_word(
        state
            .load_hdr()
            .expect("load_hdr of beam_load_prepare_emit")
            .coverage_mode,
    );
    let pos = assembler.code_offset();
    let mut slot = None;
    if id == erts_tables::GENOP_FUNC_LINE_1 {
        // The beginning of a new function: insert the line entry even if it repeats the
        // previous one.
        state.add_line_entry(pos, args[0].val, true)?;
    } else if id == erts_tables::GENOP_LINE_1 {
        state.add_line_entry(pos, args[0].val, false)?;
    } else if id == erts_tables::GENOP_EXECUTABLE_LINE_2 {
        state.add_line_entry(pos, args[0].val, false)?;
        if matches!(
            coverage_mode,
            CoverageMode::Line | CoverageMode::LineCounters
        ) {
            let loc_index = state.current_li - 1;
            state.set_line_coverage(loc_index, args[1].val as u32);
            slot = Some(loc_index as usize);
        }
    } else if id == erts_tables::GENOP_I_DEBUG_LINE_3 {
        let index = args[1].val.wrapping_sub(1) as usize;
        let item_count = state.beam().debug.item_count();
        if index >= item_count {
            return Err(format!(
                "debug_line index {index} out of range (only {item_count} entries)"
            ));
        }
        // Each i_debug_line is a distinct instrumentation point and none may be missed (so
        // they all can be selected): keep duplicates.
        state.add_line_entry(pos, args[0].val, true)?;
        let location_index = state.current_li - 1;
        let item = &mut state.beam_mut().debug.items_mut()[index];
        debug_assert_eq!(item.location_index, u32::MAX);
        item.location_index = location_index;
    } else if id == erts_tables::GENOP_INT_CODE_END_0 {
        state.beam_load_code_end()?;
    } else if id == erts_tables::GENOP_I_TEST_YIELD_0
        && matches!(
            coverage_mode,
            CoverageMode::Function | CoverageMode::FunctionCounters
        )
    {
        slot = Some(state.function_number() - 1);
    }
    if let Some(slot) = slot {
        // `beamasm_emit_coverage(stp->ba, stp->coverage, index, size)`.
        let stores_flags = matches!(coverage_mode, CoverageMode::Function | CoverageMode::Line);
        let size = if stores_flags { 1 } else { 8 };
        assembler
            .emit_coverage(state.coverage() + slot * size, stores_flags)
            .map_err(|error| format!("{error:?}"))?;
    }
    Ok(())
}

/// `beamasm_codegen(instance, &executable, &writable, in_hdr, &out_exec_hdr, &out_rw_hdr)`:
/// the span (both views) and the executable code header.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:620-633 (beamasm_codegen), OTP-29.1.1.
pub fn beamasm_codegen(
    ba: &mut BeamModuleAssembler,
    in_hdr: &BeamCodeHeader,
) -> Result<(CodeMemory, usize), ModuleError> {
    ba.emit_missing_lambda_trampolines()?;
    ba.codegen(in_hdr)
}

/// `beamasm_get_code(instance, label)`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:588-591 (beamasm_get_code), OTP-29.1.1.
pub fn beamasm_get_code(ba: &BeamModuleAssembler, label: u32) -> Option<usize> {
    ba.get_code(label)
}

/// `beamasm_get_lambda(instance, index)`: the code of the lambda `index` (its trampoline).
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:593-596 (beamasm_get_lambda), OTP-29.1.1.
pub fn beamasm_get_lambda(ba: &BeamModuleAssembler, index: u32) -> Option<usize> {
    ba.get_lambda(index)
}

/// `beamasm_get_rodata(instance, label)`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:598-601 (beamasm_get_rodata), OTP-29.1.1.
pub fn beamasm_get_rodata(ba: &BeamModuleAssembler, label: &str) -> Option<usize> {
    ba.get_rodata(label)
}

/// `beamasm_get_base(instance)`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:650-653 (beamasm_get_base), OTP-29.1.1.
pub fn beamasm_get_base(ba: &BeamModuleAssembler) -> Option<usize> {
    ba.get_base_address()
}

/// `beamasm_get_offset(instance)`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:655-658 (beamasm_get_offset), OTP-29.1.1.
pub fn beamasm_get_offset(ba: &BeamModuleAssembler) -> usize {
    ba.get_offset()
}

/// `beamasm_get_on_load(instance)`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:660-663 (beamasm_get_on_load), OTP-29.1.1.
pub fn beamasm_get_on_load(ba: &BeamModuleAssembler) -> Option<usize> {
    ba.get_on_load()
}

/// `beamasm_patch_catches(instance, rw_base)`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:665-668 (beamasm_patch_catches), OTP-29.1.1.
pub fn beamasm_patch_catches(
    ba: &BeamModuleAssembler,
    rw: &mut CodeMemory,
) -> Result<u32, ModuleError> {
    ba.patch_catches(rw)
}

/// `beamasm_patch_import(instance, rw_base, index, import)`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:670-676 (beamasm_patch_import), OTP-29.1.1.
pub fn beamasm_patch_import(
    ba: &BeamModuleAssembler,
    rw: &mut CodeMemory,
    index: u32,
    import: usize,
) -> Result<(), ModuleError> {
    ba.patch_import(rw, index, import)
}

/// `beamasm_patch_literal(instance, rw_base, index, lit)`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:678-684 (beamasm_patch_literal), OTP-29.1.1.
pub fn beamasm_patch_literal(
    ba: &BeamModuleAssembler,
    rw: &mut CodeMemory,
    index: i64,
    lit: u64,
) -> Result<(), ModuleError> {
    ba.patch_literal(rw, index, lit)
}

/// `beamasm_patch_lambda(instance, rw_base, index, fe)`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:686-692 (beamasm_patch_lambda), OTP-29.1.1.
pub fn beamasm_patch_lambda(
    ba: &BeamModuleAssembler,
    rw: &mut CodeMemory,
    index: u32,
    fe: usize,
) -> Result<(), ModuleError> {
    ba.patch_lambda(rw, index, fe)
}

/// `beamasm_patch_strings(instance, rw_base, string_table)`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:694-699 (beamasm_patch_strings), OTP-29.1.1.
pub fn beamasm_patch_strings(
    ba: &BeamModuleAssembler,
    rw: &mut CodeMemory,
    string_table: usize,
) -> Result<(), ModuleError> {
    ba.patch_strings(rw, string_table)
}
