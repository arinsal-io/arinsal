//! The arm64 module assembler driver: hands each specific instruction of the loader to the
//! AArch64 `BeamModuleAssembler` of `arinsal_beamasm`, the arm side of
//! erts/emulator/beam/jit/beam_jit_main.cpp (`beamasm_emit`, `beamasm_codegen`) and
//! jit/arm/beam_asm_module.cpp (`BeamModuleAssembler::emit`), OTP-29.1.1.
//!
//! The instruction dispatch is `arinsal_beamops::beamasm_emit!`, generated from the arm
//! specific-op table (`beamasm_emit.h`).

use crate::beam_asm::{CompileError, debug_line_out_of_range, failed_to_emit};
pub use arinsal_a64::exec::{
    CodeMemory, beamasm_flush_icache, beamasm_seal_module, beamasm_unseal_module, write_code,
};
use arinsal_beam as beam;
use arinsal_beamasm::{
    beam_asm_global::BeamGlobalAssembler,
    module::{ArgVal, BeamCodeHeader, BeamModuleAssembler},
};
use arinsal_beamops::CoverageMode;
use arinsal_beamops::LoadCodeError;
use arinsal_beamops::{self as beamops, BeamOpArg, erts_tables};

/// `beamasm_new_assembler(mod, num_labels, num_functions, file)`: the module assembler the
/// load emits into, with the module's type and lambda tables and the shared fragments its
/// emitters call.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:508-517 (beamasm_new_assembler) and
// jit/arm/beam_asm_module.cpp:84-104 (BeamModuleAssembler::BeamModuleAssembler), OTP-29.1.1.
pub fn beamasm_new_assembler(
    ga: &BeamGlobalAssembler,
    stp: &beamops::LoaderState,
    logger_file: Option<&str>,
) -> BeamModuleAssembler {
    let beam = &stp.beam;
    BeamModuleAssembler::with_code_header(
        ga,
        beam.code.label_count as u32,
        beam.code.function_count as usize,
        crate::raw::stp_beam(stp),
        logger_file.map(std::path::Path::new),
    )
}

/// Runs `f` with a single-function `BeamModuleAssembler` (no `BeamCodeHeader`) borrowing
/// `stp->beam`, dropping the assembler before returning so `BeamFileRef` cannot outlive `stp`.
// Anchor: erts/emulator/beam/jit/beam_jit_main.cpp:542-574 (beamasm_emit_call_nif), OTP-29.1.1.
pub fn with_function_assembler<R>(
    ga: &BeamGlobalAssembler,
    stp: &beamops::LoaderState,
    f: impl FnOnce(&mut BeamModuleAssembler) -> R,
) -> R {
    let beam = &stp.beam;
    let mut ba = BeamModuleAssembler::new_function(
        ga,
        beam.code.label_count as u32,
        crate::raw::stp_beam(stp),
    );
    f(&mut ba)
}

/// Runs `f` with a `BeamModuleAssembler` of `num_labels` labels tied to no module, as the stub
/// assembler of `beamasm_emit_call_nif`.
// Anchor: erts/emulator/beam/jit/beam_jit_main.cpp:542-574 (beamasm_emit_call_nif:
// `BeamModuleAssembler ba(bga, mod, 4)`), OTP-29.1.1.
pub fn with_stub_assembler<R>(
    ga: &BeamGlobalAssembler,
    num_labels: u32,
    f: impl FnOnce(&mut BeamModuleAssembler) -> R,
) -> R {
    f(&mut BeamModuleAssembler::new(ga, num_labels))
}

/// `beam_load_prepare_emit(stp)`: `stp->ba = beamasm_new_assembler(...)`, then the code
/// header, the coverage tables, the labels, the lambda literals, the BIF imports and the line
/// tables of `stp`. `line_breakpoints` is `erts_debugger_flags`, `erts_coverage_mode` the
/// node's coverage mode.
// Port of erts/emulator/beam/jit/asm_load.c:47-195 (beam_load_prepare_emit), OTP-29.1.1.
// Inlined into each module load (the load and the optimizing tier's replay), as with a
// single caller.
#[inline(always)]
pub fn beam_load_prepare_emit(
    ga: &BeamGlobalAssembler,
    stp: &mut beamops::LoaderState,
    logger_file: Option<&str>,
    line_breakpoints: bool,
    erts_coverage_mode: CoverageMode,
) -> Result<(), LoadCodeError> {
    let ba = beamasm_new_assembler(ga, stp, logger_file);
    crate::raw::set_ba(stp, ba);
    stp.prepare_code_tables(line_breakpoints, erts_coverage_mode)?;
    let may_load_nif = stp.may_load_nif();
    let ba = crate::raw::beamasm_ba_mut(stp).expect("stp->ba set above");
    ba.may_load_nif = may_load_nif;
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
    beamops::beamfile_read(beam_bytes, &mut stp.beam).map_err(CompileError::Parse)?;
    beam_load_prepare_emit(ga, &mut stp, None, false, CoverageMode::None)?;
    crate::load_code(&mut stp, beam_bytes)?;
    let strings = stp.strings(beam_bytes);
    let ba = crate::raw::beamasm_ba_mut(&mut stp).expect("stp->ba of beam_load_prepare_emit");
    ba.embed_rodata("str", strings);
    let in_hdr = *stp.load_hdr().expect("load_hdr of beam_load_prepare_emit");
    let ba = crate::raw::beamasm_ba_mut(&mut stp).expect("stp->ba of beam_load_prepare_emit");
    let (mut memory, _) = ba.codegen(&in_hdr);
    let area = beam::beamfile_move_literals(&mut stp.beam);
    let ba = crate::raw::beamasm_ba(&stp).expect("stp->ba of beam_load_prepare_emit");
    let beam = &stp.beam;
    let statics = 0..beam.static_literals.count() as i64;
    let dynamics = (0..beam.dynamic_literals.count() as i64).map(|i| !i);
    let span = memory.capacity();
    // One writable view of the span for all the patches, one icache flush after them.
    memory
        .write(0, span, |rw| {
            for index in statics.chain(dynamics) {
                let literal = beam::beamfile_get_literal(beam, index);
                beamasm_patch_literal(ba, rw, index, literal.tagged_word());
            }
            if beam.strings.size > 0 {
                let string_table = beamasm_get_rodata(ba, "str");
                beamasm_patch_strings(ba, rw, string_table);
            }
        })
        .expect("the span itself");
    stp.set_literal_area(area);
    Ok((stp, memory))
}

/// `beam_load_emit_op(stp, tmp_op)` into `stp->ba`: the specific instruction
/// `stp->specific_op` with the generic instruction `op` and its `operands`, which the
/// massage rewrites in place into the `ArgVal`s `beamasm_emit` reads. A failure is reported
/// at its site.
// Port of erts/emulator/beam/jit/asm_load.c:357-772 (beam_load_emit_op), OTP-29.1.1.
// Inlined into each `load_code` loop (the load and the optimizing tier's replay), so the
// load compiles to one loop with the emitter in it, as with a single caller.
#[inline(always)]
pub(crate) fn beam_load_emit_op<'a>(
    state: &mut beamops::LoaderState,
    op: u16,
    operands: &'a mut [BeamOpArg],
) -> Result<&'a [ArgVal], LoadCodeError> {
    let specific = state.specific_op as u16;
    let (_, sign) = beamops::specific_op(specific).expect("opc[stp->specific_op]");
    let args = crate::beam_load_massage_op(state, sign, operands)?;
    crate::raw::with_ba(state, |assembler, state| {
        beam_load_emit(assembler, state, op, specific, args)
    })?;
    Ok(args)
}

/// `beam_load_emit_op(stp, tmp_op)` from the massaged operands on, with `stp->ba`: the
/// function context before `beamasm_emit`, the line entries and coverage counters after it.
// Port of erts/emulator/beam/jit/asm_load.c:609-772 (beam_load_emit_op, after the operand
// massaging), OTP-29.1.1.
// Inlined into each `load_code` loop (the load and the optimizing tier's replay), so the
// load compiles to one loop with the emitter in it, as with a single caller.
#[inline(always)]
fn beam_load_emit(
    assembler: &mut BeamModuleAssembler,
    state: &mut beamops::LoaderState,
    op: u16,
    specific: u16,
    args: &[ArgVal],
) -> Result<(), LoadCodeError> {
    let id = i32::from(op);
    if id == erts_tables::GENOP_I_FUNC_INFO_4 {
        state.enter_function(args[2].val, args[3].val)?;
    } else if id == erts_tables::GENOP_NIF_START_0 {
        state.mark_nif();
    } else if id == erts_tables::GENOP_FUNC_LINE_1 || id == erts_tables::GENOP_EMPTY_FUNC_LINE_0 {
        // The first line instruction of a function, preceding the func_info instruction.
        state.set_func_line();
    }

    if !assembler.emit(usize::from(specific), args) {
        return Err(failed_to_emit(state));
    }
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
            return Err(debug_line_out_of_range(state, index, item_count));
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
        assembler.emit_coverage(state.coverage() + slot * size, stores_flags);
    }
    Ok(())
}

/// `beamasm_codegen(instance, &executable, &writable, in_hdr, &out_exec_hdr, &out_rw_hdr)`:
/// hands the loader both addresses of the allocation and the executable code header.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:620-633 (beamasm_codegen), OTP-29.1.1.
pub fn beamasm_codegen(
    ba: &mut BeamModuleAssembler,
    in_hdr: &BeamCodeHeader,
) -> (*const u8, *mut u8, usize) {
    let (memory, code_hdr) = ba.codegen(in_hdr);
    let (executable, writable) = memory.into_raw();
    (executable, writable, code_hdr)
}

/// `beamasm_get_code(instance, label)`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:588-591 (beamasm_get_code), OTP-29.1.1.
pub fn beamasm_get_code(ba: &BeamModuleAssembler, label: u32) -> usize {
    ba.get_code(label)
}

/// `beamasm_get_lambda(instance, index)`: the code of the lambda `index` (its trampoline).
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:593-596 (beamasm_get_lambda), OTP-29.1.1.
pub fn beamasm_get_lambda(ba: &BeamModuleAssembler, index: u32) -> usize {
    ba.get_lambda(index)
        .expect("a bound lambda trampoline after codegen")
}

/// Beyond erts: the number of threading sites of the module, before codegen, for the size of
/// its site table.
pub fn beamasm_linear_site_count(ba: &BeamModuleAssembler) -> usize {
    ba.linear_site_count()
}

/// Beyond erts: the return address and fun Y slot of every threading site of the module, after
/// codegen, for its site table.
pub fn beamasm_linear_sites(ba: &BeamModuleAssembler) -> Vec<(usize, u16)> {
    ba.linear_sites()
}

/// `getCode(code_end)` of the module after codegen: the end of its last function.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:417 (register_metadata), OTP-29.1.1.
pub fn beamasm_get_code_end(ba: &BeamModuleAssembler) -> usize {
    ba.get_code_end()
        .expect("a module's code_end after codegen")
}

/// `beamasm_get_rodata(instance, label)`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:598-601 (beamasm_get_rodata), OTP-29.1.1.
pub fn beamasm_get_rodata(ba: &BeamModuleAssembler, label: &str) -> usize {
    ba.get_rodata(label).expect("an embedded section")
}

/// `beamasm_get_header(instance, &hdr)`: the executable code header and the code size.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:642-648 (beamasm_get_header), OTP-29.1.1.
pub fn beamasm_get_header(ba: &BeamModuleAssembler) -> (usize, usize) {
    (ba.get_code_header(), ba.get_code_size())
}

/// `beamasm_get_base(instance)`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:650-653 (beamasm_get_base), OTP-29.1.1.
pub fn beamasm_get_base(ba: &BeamModuleAssembler) -> usize {
    ba.get_base_address()
        .expect("a placed module after codegen")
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
pub fn beamasm_patch_catches(ba: &BeamModuleAssembler, rw: &mut [u8]) -> u32 {
    ba.patch_catches(rw)
}

/// `beamasm_patch_import(instance, rw_base, index, import)`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:670-676 (beamasm_patch_import), OTP-29.1.1.
pub fn beamasm_patch_import(ba: &BeamModuleAssembler, rw: &mut [u8], index: u32, import: usize) {
    ba.patch_import(rw, index, import)
}

/// `beamasm_patch_literal(instance, rw_base, index, lit)`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:678-684 (beamasm_patch_literal), OTP-29.1.1.
pub fn beamasm_patch_literal(ba: &BeamModuleAssembler, rw: &mut [u8], index: i64, lit: u64) {
    ba.patch_literal(rw, index, lit)
}

/// `beamasm_patch_lambda(instance, rw_base, index, fe)`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:686-692 (beamasm_patch_lambda), OTP-29.1.1.
pub fn beamasm_patch_lambda(ba: &BeamModuleAssembler, rw: &mut [u8], index: u32, fe: usize) {
    ba.patch_lambda(rw, index, fe)
}

/// `beamasm_patch_strings(instance, rw_base, string_table)`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:694-699 (beamasm_patch_strings), OTP-29.1.1.
pub fn beamasm_patch_strings(ba: &BeamModuleAssembler, rw: &mut [u8], string_table: usize) {
    ba.patch_strings(rw, string_table)
}
