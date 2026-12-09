//! The x86-64 module assembler driver: the x86 side of erts/emulator/beam/jit/beam_jit_main.cpp
//! (`beamasm_init`, `beamasm_new_assembler`, `beamasm_emit`, `beamasm_emit_coverage`,
//! `beamasm_codegen`, `beamasm_get_*`, `beamasm_patch_*`), which hands each specific
//! instruction of the loader to the x86 module assembler through the dispatch `beam_makeops`
//! generates from `beam/jit/x86/ops.tab` (`beamasm_emit.h`, here
//! `arinsal_beamops::beamasm_emit!`), and the emit half of erts/emulator/beam/jit/asm_load.c
//! (`beam_load_prepare_emit`, `add_line_entry`, the special cases of `beam_load_emit_op`),
//! OTP-29.1.1.
//!
//! An emitter the x86 `BeamModuleAssembler` does not have yet is a compile error naming it:
//! the remaining I-box inventory.

// The `op_*` constants keep the names beam_makeops generates.
#![allow(non_upper_case_globals)]

use crate::beam_asm::{CompileError, beam_load_massage_op};
use arinsal_beam::BeamFile;
use arinsal_beamasm::beam_asm::{AsmError, FrameLayout, set_erts_frame_layout};
use arinsal_beamasm::beam_asm_global::{BeamGlobalAssembler, ProcessOffsets};
use arinsal_beamasm::beam_asm_module::{BeamCodeHeader, BeamModuleAssembler};
use arinsal_beamasm::common::args::ArgVal;
use arinsal_beamasm::common::args::Type;
use arinsal_beamasm::common::types::ArgType;
use arinsal_beamops::beam_opcodes::{
    op_aligned_label_Lt, op_call_bif_mfa_aaI, op_empty_func_line, op_executable_line_II,
    op_func_line_I, op_i_debug_line_IIt, op_i_func_info_IaaI, op_i_test_yield, op_int_code_end,
    op_line_I, op_nif_start, op_send,
};
use arinsal_beamops::{self as beamops, BeamOpArg};
pub use arinsal_x64::exec::{
    CodeMemory, beamasm_flush_icache, beamasm_seal_module, beamasm_unseal_module, pick_allocator,
    write_code,
};

/// erts' process-wide JIT state after `beamasm_init`: the global assembler `bga`, whose
/// fragments live in `global_code`, and the `erts_beamasm` stub module in `stub_code`, both
/// for as long as the emulator runs. The VM owns it; erts keeps it in statics.
pub struct BeamAsm {
    /// `bga`.
    pub bga: BeamGlobalAssembler,
    /// The executable memory of the global fragments.
    pub global_code: CodeMemory,
    /// The executable memory of the `erts_beamasm` module (`bma`'s code).
    pub stub_code: CodeMemory,
    /// The code pointers of the `erts_beamasm` module.
    pub stubs: BeamAsmStubs,
    /// Executable address of the `erts_beamasm` `BeamCodeHeader` (`code_hdr_ro`).
    pub stub_hdr: usize,
    /// `bma->getCode(op_int_code_end)`: exclusive end of the `erts_beamasm` module image.
    pub stub_end: usize,
}

/// The `ErtsCodePtr` globals `beamasm_init` takes from the `erts_beamasm` module
/// (`*op.target = bma->getCode(op.operand)`).
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:256-269 (the `operands` table) and
// beam_common.h:280-289 (the globals), OTP-29.1.1.
#[derive(Clone, Copy, Debug, Default)]
pub struct BeamAsmStubs {
    /// `beam_run_process`.
    pub run_process: usize,
    /// `beam_normal_exit`.
    pub normal_exit: usize,
    /// `beam_continue_exit`.
    pub continue_exit: usize,
    /// `beam_exception_trace`.
    pub exception_trace: usize,
    /// `beam_return_trace`.
    pub return_trace: usize,
    /// `beam_return_to_trace`.
    pub return_to_trace: usize,
    /// `beam_call_trace_return`.
    pub call_trace_return: usize,
}

/// `beamasm_init()`: the global assembler first, its code generated into executable memory,
/// then the `erts_beamasm` module of stubs (`run_process`, `normal_exit`, `continue_exit`,
/// the trace returns), each a function of its own whose entry label is the stub's address.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:243-381 (beamasm_init), OTP-29.1.1.
///
/// `offsets` are the VM's `offsetof(Process, ...)` values the fragments compile in
/// (`arinsal_vm::PROCESS_STATE_OFFSET`, `PROCESS_SIGQ_SAVE_OFFSET`, `ERTS_MESSAGE_TERM_OFFSET`).
pub fn beamasm_init(
    offsets: ProcessOffsets,
    dump: bool,
    frame_layout: FrameLayout,
) -> Result<BeamAsm, AsmError> {
    use arinsal_beamops::beam_opcodes::{
        op_continue_exit, op_i_apply_only, op_i_call_trace_return, op_i_return_to_trace,
        op_normal_exit, op_return_trace,
    };
    use arinsal_term::{Term, atoms};
    set_erts_frame_layout(frame_layout);
    let mut bga = BeamGlobalAssembler::new_with_logger(offsets, dump)?;
    let global_code = bga.codegen()?;
    let operands = [
        (atoms::RUN_PROCESS, 3, op_i_apply_only),
        (atoms::NORMAL_EXIT, 0, op_normal_exit),
        (atoms::CONTINUE_EXIT, 0, op_continue_exit),
        (atoms::EXCEPTION_TRACE, 0, op_return_trace),
        (atoms::RETURN_TRACE, 0, op_return_trace),
        (atoms::RETURN_TO_TRACE, 0, op_i_return_to_trace),
        (atoms::CALL_TRACE_RETURN, 0, op_i_call_trace_return),
    ];
    // `ERTS_DECL_AM(erts_beamasm)`.
    let mod_name = arinsal_term::global_atoms()
        .intern("erts_beamasm")
        .map_err(|_| AsmError::Operand("erts_beamasm atom"))?;
    let mut bma = BeamModuleAssembler::new_module_with_logger(
        &bga,
        1 + operands.len() as u32 * 2,
        operands.len(),
        vec![ArgType::ANY],
        [],
        Some(mod_name),
        dump.then_some("erts_beamasm.asm"),
        None,
    )?;
    let word = core::mem::size_of::<u64>() as u64;
    let mut label = 1;
    let mut entries = [0_u32; 7];
    for (entry, &(name, arity, op)) in entries.iter_mut().zip(&operands) {
        let func_label = label;
        let entry_label = label + 1;
        label += 2;
        beamasm_emit(
            &mut bma,
            usize::from(op_aligned_label_Lt),
            &[ArgVal::label(func_label), ArgVal::word(word)],
        )?;
        beamasm_emit(
            &mut bma,
            usize::from(op_i_func_info_IaaI),
            &[
                ArgVal::word(u64::from(func_label)),
                ArgVal::immed(Term::atom(mod_name).word()),
                ArgVal::immed(Term::atom(name).word()),
                ArgVal::word(arity),
            ],
        )?;
        beamasm_emit(
            &mut bma,
            usize::from(op_aligned_label_Lt),
            &[ArgVal::label(entry_label), ArgVal::word(word)],
        )?;
        beamasm_emit(&mut bma, usize::from(op), &[])?;
        *entry = entry_label;
    }
    beamasm_emit(&mut bma, usize::from(op_int_code_end), &[])?;
    let load_header = BeamCodeHeader {
        num_functions: operands.len() as u64,
        ..BeamCodeHeader::default()
    };
    let (stub_code, stub_hdr) = bma.codegen(&load_header)?;
    let code = |index: usize| {
        bma.get_code(entries[index])
            .ok_or(AsmError::Operand("erts_beamasm entry label"))
    };
    let stubs = BeamAsmStubs {
        run_process: code(0)?,
        normal_exit: code(1)?,
        continue_exit: code(2)?,
        exception_trace: code(3)?,
        return_trace: code(4)?,
        return_to_trace: code(5)?,
        call_trace_return: code(6)?,
    };
    let stub_end = bma
        .get_code_end()
        .ok_or(AsmError::Operand("erts_beamasm code_end"))?;
    Ok(BeamAsm {
        bga,
        global_code,
        stub_code,
        stubs,
        stub_hdr,
        stub_end,
    })
}

/// `beamasm_new_assembler(mod, num_labels, num_functions, file)`: the module assembler the
/// load emits into, starting with the module's code header.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:508-517 (beamasm_new_assembler), OTP-29.1.1.
pub fn beamasm_new_assembler(
    jit: &BeamAsm,
    beam: &BeamFile,
    logger_file: Option<&str>,
) -> Result<BeamModuleAssembler, AsmError> {
    let module = beam.module_atom();
    let named_labels = logger_file.map(|_| {
        let mut names = std::collections::HashMap::new();
        let atoms = arinsal_term::global_atoms();
        for entry in beam.exports.entries().iter().chain(beam.locals.entries()) {
            if let Some(function) = entry.function.as_atom().and_then(|atom| atoms.text(atom)) {
                names
                    .entry(entry.label as u32)
                    .or_insert_with(|| format!("{function}/{}", entry.arity));
            }
        }
        names
    });
    BeamModuleAssembler::new_module_with_logger(
        &jit.bga,
        beam.code.label_count as u32,
        beam.code.function_count as usize,
        crate::beam_asm::beam_types(beam),
        beam.lambdas
            .entries()
            .iter()
            .enumerate()
            .map(|(index, lambda)| (index as u32, lambda.label as u32, lambda.num_free as u32)),
        Some(module),
        logger_file,
        named_labels.as_ref(),
    )
}

/// `beamasm_emit(instance, specific_op, op)` after the operands are converted to `ArgVal`s:
/// `ba->emit(specific_op, args)`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:519-532 (beamasm_emit) and
// erts/emulator/beam/jit/x86/beam_asm_module.cpp:419-445 (BeamModuleAssembler::emit),
// OTP-29.1.1.
pub fn beamasm_emit(
    ba: &mut BeamModuleAssembler,
    specific_op: usize,
    args: &[ArgVal],
) -> Result<(), AsmError> {
    ba.emit(specific_op, args)
}

/// `beamasm_codegen(instance, &executable, &writable, in_hdr, &out_exec_hdr, &out_rw_hdr)`:
/// the span (both views) and the executable code header.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:620-633 (beamasm_codegen), OTP-29.1.1.
pub fn beamasm_codegen(
    ba: &mut BeamModuleAssembler,
    in_hdr: &BeamCodeHeader,
) -> Result<(CodeMemory, usize), AsmError> {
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
    ba.asm.get_code(ba.lambda_trampoline(index).ok()?)
}

/// `beamasm_get_header(instance, &hdr)`: the executable code header and the code size.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:642-648 (beamasm_get_header), OTP-29.1.1.
pub fn beamasm_get_header(ba: &BeamModuleAssembler) -> Option<(usize, usize)> {
    Some((ba.get_code_header()?, ba.get_code_size()?))
}

/// `beamasm_get_base(instance)`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:650-653 (beamasm_get_base), OTP-29.1.1.
pub fn beamasm_get_base(ba: &BeamModuleAssembler) -> Option<usize> {
    ba.asm.get_base_address()
}

/// `beamasm_get_offset(instance)`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:655-658 (beamasm_get_offset), OTP-29.1.1.
pub fn beamasm_get_offset(ba: &BeamModuleAssembler) -> usize {
    ba.asm.get_offset()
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
) -> Result<u32, AsmError> {
    ba.patch_catches(rw)
}

/// `beamasm_patch_import(instance, rw_base, index, import)`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:670-676 (beamasm_patch_import), OTP-29.1.1.
pub fn beamasm_patch_import(
    ba: &BeamModuleAssembler,
    rw: &mut CodeMemory,
    index: u32,
    import: usize,
) -> Result<(), AsmError> {
    ba.patch_import(rw, index, import)
}

/// `beamasm_patch_literal(instance, rw_base, index, lit)`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:678-684 (beamasm_patch_literal), OTP-29.1.1.
pub fn beamasm_patch_literal(
    ba: &BeamModuleAssembler,
    rw: &mut CodeMemory,
    index: i64,
    lit: u64,
) -> Result<(), AsmError> {
    ba.patch_literal(rw, index, lit)
}

/// `beamasm_patch_lambda(instance, rw_base, index, fe)`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:686-692 (beamasm_patch_lambda), OTP-29.1.1.
pub fn beamasm_patch_lambda(
    ba: &BeamModuleAssembler,
    rw: &mut CodeMemory,
    index: u32,
    fe: usize,
) -> Result<(), AsmError> {
    ba.patch_lambda(rw, index, fe)
}

/// `beamasm_patch_strings(instance, rw_base, string_table)`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:694-699 (beamasm_patch_strings), OTP-29.1.1.
pub fn beamasm_patch_strings(
    ba: &BeamModuleAssembler,
    rw: &mut CodeMemory,
    string_table: usize,
) -> Result<(), AsmError> {
    ba.patch_strings(rw, string_table)
}

pub use arinsal_beamops::CoverageMode;

/// `beam_load_prepare_emit(stp)`: `stp->ba = beamasm_new_assembler(...)`, then the code
/// header, the coverage tables, the labels, the lambda literals, the BIF imports and the line
/// tables of `stp`. `line_breakpoints` is `erts_debugger_flags`, `erts_coverage_mode` the
/// node's coverage mode.
// Port of erts/emulator/beam/jit/asm_load.c:47-195 (beam_load_prepare_emit), OTP-29.1.1.
pub fn beam_load_prepare_emit(
    jit: &BeamAsm,
    stp: &mut beamops::LoaderState,
    logger_file: Option<&str>,
    line_breakpoints: bool,
    erts_coverage_mode: CoverageMode,
) -> Result<(), CompileError> {
    let ba = beamasm_new_assembler(jit, &stp.beam, logger_file)
        .map_err(|error| CompileError::Assemble(error.to_string()))?;
    crate::raw::set_ba(stp, ba);
    stp.prepare_code_tables(line_breakpoints, erts_coverage_mode)
        .map_err(|error| CompileError::Assemble(error.to_string()))?;
    Ok(())
}

/// `stp->load_hdr` of a prepared `stp`.
fn load_hdr(stp: &beamops::LoaderState) -> &BeamCodeHeader {
    stp.load_hdr().expect("load_hdr of beam_load_prepare_emit")
}

/// The value of a word or immediate operand (`tmp_op->a[n].val`).
fn arg_value(arg: ArgVal) -> u64 {
    match arg {
        ArgVal {
            ty: Type::Word,
            val: value,
        }
        | ArgVal {
            ty: Type::Immediate,
            val: value,
        } => value,
        _ => 0,
    }
}

#[cold]
#[inline(never)]
fn emit_err(message: String) -> Box<str> {
    message.into_boxed_str()
}

#[cold]
#[inline(never)]
fn format_op_error(name: &str, error: Box<str>) -> String {
    format!("{name}: {error}")
}

#[cold]
#[inline(never)]
fn format_specific_error(name: &str, op: u16, error: Box<str>) -> String {
    format!("{name} ({}): {error}", beamops::generic_op_name(op))
}

/// `beamasm_emit_coverage(stp->ba, stp->coverage, index, size)`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:534-541 (beamasm_emit_coverage),
// OTP-29.1.1.
#[cold]
fn emit_coverage(
    ba: &mut BeamModuleAssembler,
    state: &beamops::LoaderState,
    index: u64,
    size: u64,
) -> Result<(), Box<str>> {
    let coverage = state.coverage();
    if coverage == 0 {
        return Err(emit_err("coverage table missing".into()));
    }
    ba.emit_coverage(coverage, index, size)
        .map_err(|error| emit_err(format!("coverage: {error:?}")))
}

/// `beam_load_emit_op` from the massaged operands on: the function count and context, the
/// first line of each function and `-nifs()` before the emit; the line entries and coverage
/// counters after it, and the function count check at the end of the code.
// Port of erts/emulator/beam/jit/asm_load.c:609-772 (beam_load_emit_op, after the operand
// massaging), OTP-29.1.1.
fn emit_specific(
    ba: &mut BeamModuleAssembler,
    state: &mut beamops::LoaderState,
    specific: u16,
    args: &[ArgVal],
) -> Result<(), Box<str>> {
    match specific {
        op_i_func_info_IaaI => {
            state.enter_function(args[2].val, args[3].val)?;
        }
        // The first line instruction of a function, preceding the func_info instruction.
        op_empty_func_line | op_func_line_I => state.set_func_line(),
        op_nif_start => {
            state.mark_nif()?;
        }
        op_call_bif_mfa_aaI => {
            let atom = |arg: ArgVal| {
                arinsal_term::Term::from_immed_word(arg.val)
                    .and_then(arinsal_term::Term::as_atom)
                    .map(|atom| atom.0)
                    .ok_or_else(|| emit_err("call_bif_mfa atom".into()))
            };
            let (module, function) = (atom(args[0])?, atom(args[1])?);
            let arity =
                u8::try_from(args[2].val).map_err(|_| emit_err("call_bif_mfa arity".into()))?;
            let function =
                crate::raw::bif_mfa(module, function, u32::from(arity)).map_err(emit_err)?;
            ba.set_call_bif_mfa_function(function);
        }
        op_send => {
            let (export, function) = crate::raw::send_target();
            ba.set_send_target(export, function);
        }
        _ => {}
    }

    crate::raw::emit_with_file(ba, state.beam(), |ba| {
        beamasm_emit(ba, usize::from(specific), args)
    })
    .map_err(|error| emit_err(format!("failed to emit asm for {specific}: {error:?}")))?;

    match specific {
        // The beginning of a new function: insert the line entry even if it repeats the
        // previous one.
        op_func_line_I => state.add_line_entry(beamasm_get_offset(ba), arg_value(args[0]), true)?,
        op_line_I => state.add_line_entry(beamasm_get_offset(ba), arg_value(args[0]), false)?,
        op_executable_line_II => {
            state.add_line_entry(beamasm_get_offset(ba), arg_value(args[0]), false)?;
            let coverage_mode = load_hdr(state).coverage_mode;
            let coverage_size = if coverage_mode == CoverageMode::Line as u64 {
                1
            } else if coverage_mode == CoverageMode::LineCounters as u64 {
                8
            } else {
                0
            };
            if coverage_size != 0 {
                let loc_index = state.current_li - 1;
                state.set_line_coverage(loc_index, arg_value(args[1]) as u32);
                emit_coverage(ba, state, u64::from(loc_index), coverage_size)?;
            }
        }
        op_i_debug_line_IIt => {
            let index = arg_value(args[1]).wrapping_sub(1) as usize;
            let item_count = state.beam().debug.item_count();
            if index >= item_count {
                return Err(emit_err(format!(
                    "debug_line index {index} out of range (only {item_count} entries)"
                )));
            }
            // Each i_debug_line is a distinct instrumentation point and none may be missed (so
            // they all can be selected): keep duplicates.
            state.add_line_entry(beamasm_get_offset(ba), arg_value(args[0]), true)?;
            let location_index = state.current_li - 1;
            let item = &mut state.beam_mut().debug.items_mut()[index];
            debug_assert_eq!(item.location_index, u32::MAX);
            item.location_index = location_index;
        }
        op_int_code_end => state.beam_load_code_end()?,
        op_i_test_yield => {
            let coverage_mode = load_hdr(state).coverage_mode;
            if coverage_mode == CoverageMode::Function as u64 {
                let index = state.function_number().saturating_sub(1) as u64;
                emit_coverage(ba, state, index, 1)?;
            } else if coverage_mode == CoverageMode::FunctionCounters as u64 {
                let index = state.function_number().saturating_sub(1) as u64;
                emit_coverage(ba, state, index, 8)?;
            }
        }
        _ => {}
    }
    Ok(())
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
    let args = match beam_load_massage_op(state, sign, operands) {
        Ok(args) => args,
        Err(error) => return Err(format_op_error(name, error)),
    };
    if let Err(error) =
        crate::raw::with_ba(state, |ba, state| emit_specific(ba, state, specific, args))
    {
        return Err(format_specific_error(name, op, error));
    }
    Ok(())
}
