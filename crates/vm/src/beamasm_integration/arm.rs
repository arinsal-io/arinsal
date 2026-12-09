//! The arm side of the VM's BeamAsm load: the global assembler and compiled code instances.
//!
//! Port of erts/emulator/beam/jit/arm/instr_bs.cpp and beam_asm_module.cpp, OTP-29.1.1.

use super::*;
use arinsal_beamasm::beam_asm_global::BeamGlobalAssembler;
use arinsal_beamasm::module::{ArgVal, BeamCodeHeader};
use arinsal_term::{Term, global_atoms};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[cfg(test)]
mod tests;

/// The arm `beamasm_init`: the shared fragments and the `erts_beamasm` stub module, whose code pointers
/// are published as erts' `beam_*` globals.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:243-397 (beamasm_init), OTP-29.1.1.
pub(crate) fn beamasm_init() {
    // Port of erts/emulator/beam/jit/beam_jit_main.cpp:198-242,313 (pick_allocator):
    // +JMsingle true, or any +JPperf mode, forces single-mapped RWX memory.
    use crate::beam_jit_main::{BEAMASM_PERF_ENABLED, ERTS_JIT_PERF_SUPPORT, ERTS_JIT_SINGLE_MAP};
    use std::sync::atomic::Ordering;
    let single_map = ERTS_JIT_SINGLE_MAP.load(Ordering::Relaxed)
        || (ERTS_JIT_PERF_SUPPORT.load(Ordering::Relaxed) & BEAMASM_PERF_ENABLED) != 0;
    arinsal_a64::exec::pick_allocator(single_map)
        .unwrap_or_else(|error| panic!("beamasm_init: {error}"));
    // erts_exit(ERTS_ABORT_EXIT, ...) when the global code cannot be generated.
    let fragments = global_assembler().expect("beamasm_init: the arm fragments");
    let stubs = erts_beamasm_module(fragments);
    crate::beam_jit_main::publish(&crate::beam_jit_main::BeamCodePtrs {
        run_process: stubs.run_process,
        normal_exit: stubs.normal_exit,
        continue_exit: stubs.continue_exit,
        export_trampoline: fragments.export_trampoline(),
        save_calls_export: fragments.save_calls_export(),
        save_calls_fun: fragments.save_calls_fun(),
        unloaded_fun: fragments.unloaded_fun(),
        i_line_breakpoint_cleanup: fragments.line_breakpoint_cleanup(),
        // `beam_exit = (ErtsCodePtr)bga->get_process_exit()` (beam_jit_main.cpp:395).
        exit: fragments.get_process_exit(),
        // `beam_bif_export_trap = (ErtsCodePtr)bga->get_bif_export_trap()`
        // (beam_jit_main.cpp:393).
        bif_export_trap: fragments.bif_export_trap(),
        exception_trace: stubs.exception_trace,
        return_trace: stubs.return_trace,
        return_to_trace: stubs.return_to_trace,
        call_trace_return: stubs.call_trace_return,
    });
}

/// The `beam_*` addresses that are entries of the `erts_beamasm` stub module.
struct BeamAsmStubs {
    run_process: usize,
    normal_exit: usize,
    continue_exit: usize,
    exception_trace: usize,
    return_trace: usize,
    return_to_trace: usize,
    call_trace_return: usize,
}

/// The `erts_beamasm` module of `beamasm_init`: per stub a function of its own
/// (`aligned_label` + `i_func_info(erts_beamasm, Name, Arity)` + entry label + the stub
/// instruction), whose entry label is the stub's address. The module lives as long as the
/// emulator (erts never frees `bma`).
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:256-381 (beamasm_init: `operands`,
// `bma->emit(...)`, `bma->codegen`, `*op.target = bma->getCode(op.operand)`), OTP-29.1.1.
fn erts_beamasm_module(fragments: &BeamGlobalAssembler) -> BeamAsmStubs {
    use arinsal_beamasm::module::BeamModuleAssembler;
    use arinsal_term::atoms;
    #[derive(Clone, Copy)]
    enum Op {
        IApplyOnly,
        NormalExit,
        ContinueExit,
        ReturnTrace,
        ReturnToTrace,
        CallTraceReturn,
    }
    let operands = [
        (atoms::RUN_PROCESS, 3_u64, Op::IApplyOnly),
        (atoms::NORMAL_EXIT, 0, Op::NormalExit),
        (atoms::CONTINUE_EXIT, 0, Op::ContinueExit),
        (atoms::EXCEPTION_TRACE, 0, Op::ReturnTrace),
        (atoms::RETURN_TRACE, 0, Op::ReturnTrace),
        (atoms::RETURN_TO_TRACE, 0, Op::ReturnToTrace),
        (atoms::CALL_TRACE_RETURN, 0, Op::CallTraceReturn),
    ];
    // `ERTS_DECL_AM(erts_beamasm)`.
    let mod_name = global_atoms()
        .intern("erts_beamasm")
        .expect("beamasm_init: the erts_beamasm atom");
    let mut bma =
        BeamModuleAssembler::with_code_header(fragments, operands.len(), Default::default())
            .unwrap_or_else(|error| panic!("beamasm_init: erts_beamasm assembler: {error:?}"));
    let mut label = 1;
    let mut entries = [0_u32; 7];
    for (entry, &(name, arity, op)) in entries.iter_mut().zip(&operands) {
        let func_label = label;
        let entry_label = label + 1;
        label += 2;
        let emitted = bma
            .emit_i_func_label(ArgVal::label(func_label))
            .and_then(|()| {
                bma.emit_i_func_info(
                    ArgVal::word(u64::from(func_label)),
                    ArgVal::immed(raw_word(Term::atom(mod_name))),
                    ArgVal::immed(raw_word(Term::atom(name))),
                    ArgVal::word(arity),
                )
            })
            .and_then(|()| bma.emit_i_entry_label(entry_label))
            .and_then(|()| match op {
                Op::IApplyOnly => bma.emit_i_apply_only(),
                Op::NormalExit => bma.emit_normal_exit(),
                Op::ContinueExit => bma.emit_continue_exit(),
                Op::ReturnTrace => bma.emit_return_trace(),
                Op::ReturnToTrace => bma.emit_i_return_to_trace(),
                Op::CallTraceReturn => bma.emit_i_call_trace_return(),
            });
        // erts_exit(ERTS_ABORT_EXIT, ...) when the stubs cannot be generated.
        emitted.unwrap_or_else(|error| panic!("beamasm_init: erts_beamasm stub: {error:?}"));
        *entry = entry_label;
    }
    bma.emit_int_code_end()
        .unwrap_or_else(|error| panic!("beamasm_init: erts_beamasm int_code_end: {error:?}"));
    let load_header = arinsal_beamasm::module::BeamCodeHeader {
        num_functions: operands.len() as u64,
        ..Default::default()
    };
    let (memory, _) = bma
        .codegen(&load_header)
        .unwrap_or_else(|error| panic!("beamasm_init: erts_beamasm codegen: {error:?}"));
    // erts never frees `bma` nor its code.
    let bma = Box::leak(Box::new(bma));
    std::mem::forget(memory);
    let code = |index: usize| {
        bma.get_code(entries[index])
            .expect("erts_beamasm entry label")
    };
    BeamAsmStubs {
        run_process: code(0),
        normal_exit: code(1),
        continue_exit: code(2),
        exception_trace: code(3),
        return_trace: code(4),
        return_to_trace: code(5),
        call_trace_return: code(6),
    }
}

/// `bga->get_process_main()`: the generated loop called by the normal scheduler thread.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:413-418 (process_main), OTP-29.1.1.
pub(crate) fn process_main_ptr() -> usize {
    global_assembler()
        .expect("beamasm_init emits process_main")
        .get_process_main()
}

/// `bga`: the global fragments a NIF stub assembler calls (`beamasm_emit_call_nif`).
pub(crate) fn bga() -> Option<&'static BeamGlobalAssembler> {
    global_assembler()
}

/// The one `BeamGlobalAssembler`: every global fragment (yield, raise, receive, arithmetic,
/// dispatch, map).
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:243-290 (`bga = new BeamGlobalAssembler`),
// OTP-29.1.1.
fn global_assembler() -> Option<&'static arinsal_beamasm::beam_asm_global::BeamGlobalAssembler> {
    static GLOBAL: OnceLock<Option<arinsal_beamasm::beam_asm_global::BeamGlobalAssembler>> =
        OnceLock::new();
    GLOBAL
        .get_or_init(|| {
            let ga = arinsal_beamasm::beam_asm_global::BeamGlobalAssembler::new(
                arinsal_beamasm::beam_asm_global::ProcessOffsets {
                    state: crate::PROCESS_STATE_OFFSET as u32,
                    sig_qs_save: crate::PROCESS_SIGQ_SAVE_OFFSET as u32,
                    message_term: crate::ERTS_MESSAGE_TERM_OFFSET as u32,
                    def_arg_reg5: crate::PROCESS_DEF_ARG_REG5_OFFSET as u32,
                },
            )
            .ok()?;
            // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:85
            // (beamasm_metadata_insert("global", ...)), OTP-29.1.1.
            let ranges = ga.metadata_ranges();
            crate::native_bridge::beamasm_metadata_insert_global(&ranges);
            Some(ga)
        })
        .as_ref()
}

static MODULES: AtomicU64 = AtomicU64::new(0);
static NATIVE: AtomicU64 = AtomicU64::new(0);
static PRINTED: AtomicBool = AtomicBool::new(false);
fn lifetime_trace_enabled() -> bool {
    crate::native_bridge::lifetime_trace_enabled()
}

use arinsal_beamasm::common::beam_asm_h::BREAKPOINT_FLAG_OFFSET;
/// Bytes from a function's `ErtsCodeInfo` to the branch of its breakpoint trampoline: the
/// `ErtsCodeInfo` itself, then the `str x30` of emit_enter_erlang_frame.
// Port of erts/emulator/beam/jit/beam_asm.h:234-238 (`(Uint32 *)rw_p + 1` on AArch64),
// OTP-29.1.1.
const TRAMPOLINE_BRANCH_OFFSET: usize = arinsal_beamasm::common::beam_asm_h::FUNC_INFO_BYTES + 4;
/// `B .enabled`: the trampoline branch rerouted to the `bl` of the shared breakpoint fragment.
// Port of erts/emulator/beam/jit/beam_asm.h:186-197 (erts_asm_bp_enable), OTP-29.1.1.
const BP_BRANCH_ENABLED: u32 = 0x1400_0001;
/// `B .next`, restored when the final breakpoint flag is cleared.
// Port of erts/emulator/beam/jit/beam_asm.h:199-210 (erts_asm_bp_disable), OTP-29.1.1.
const BP_BRANCH_DISABLED: u32 = 0x1400_0002;

impl crate::module::ModuleInstance {
    /// `*erts_writable_code_ptr(inst, address) = bytes`.
    fn write_code(&self, address: usize, bytes: &[u8]) {
        super::raw::erts_write_code(self, address, bytes);
    }

    /// `erts_is_line_breakpoint_code(p)`: `None` for `IS_NOT_LINE_BP`, else whether the
    /// breakpoint is enabled.
    // Port of erts/emulator/beam/beam_bp.c (erts_is_line_breakpoint_code), OTP-29.1.1.
    pub(crate) fn erts_is_line_breakpoint_code(&self, address: usize) -> Option<bool> {
        let expected_target = global_assembler()?.line_breakpoint();
        crate::beamasm_integration::raw::line_breakpoint_state(address, expected_target)
    }

    /// Reads and patches each code site, as `line_breakpoint_finisher` does per location.
    // Port of erts/emulator/beam/erl_debugger.c (line_breakpoint_finisher), OTP-29.1.1.
    pub(crate) fn set_line_breakpoint(&self, line: u32, enabled: bool) {
        let Some(expected_target) = global_assembler().map(|fragments| fragments.line_breakpoint())
        else {
            return;
        };
        let mut index = 0;
        while let Some(address) =
            crate::beam_ranges::erts_find_next_code_for_line(self.code_hdr(), line, &mut index)
        {
            if let Some(current_enabled) =
                crate::beamasm_integration::raw::line_breakpoint_state(address, expected_target)
                && current_enabled != enabled
            {
                let instruction = if enabled {
                    BP_BRANCH_ENABLED
                } else {
                    BP_BRANCH_DISABLED
                };
                // erts_install_line_breakpoint / erts_uninstall_line_breakpoint.
                self.erts_unseal_module();
                self.write_code(address, &instruction.to_le_bytes());
                self.erts_seal_module();
            }
        }
    }

    /// Address of the code entry for this version's `-on_load` function.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:994 (get_on_load_address), OTP-29.1.1.
    pub(crate) fn on_load_address(&self) -> Option<usize> {
        // `erts_codeinfo_to_code(code_hdr->on_load)`.
        let ci = crate::code_ix::raw::code_header_on_load(self.code_hdr());
        (ci != 0).then(|| ci + arinsal_beamasm::common::beam_asm_h::FUNC_INFO_BYTES)
    }

    /// `ci_rw->gen_bp = value` through the writable alias of the code.
    // Port of erts/emulator/beam/beam_bp.c (erts_writable_code_ptr + `ci_rw->gen_bp`),
    // OTP-29.1.1.
    pub(crate) fn write_gen_bp(&self, ci: usize, value: usize) {
        let at = ci + std::mem::offset_of!(arinsal_term::ErtsCodeInfo, gen_bp);
        self.write_code(at, &value.to_ne_bytes());
    }

    /// `code_hdr->functions[index]`: the `ErtsCodeInfo` of the function with number `index`.
    // Port of erts/emulator/beam/beam_code.h (BeamCodeHeader.functions), OTP-29.1.1.
    pub(crate) fn function(&self, index: usize) -> Option<usize> {
        let functions = crate::code_ix::raw::code_header_functions(self.code_hdr());
        functions[..functions.len() - 1].get(index).copied()
    }

    /// `erts_asm_bp_get_flags(ci_exec)`: the `breakpoint_flag` of the `ErtsCodeInfo` at `ci`.
    // Port of erts/emulator/beam/jit/beam_asm.h:178-183 (erts_asm_bp_get_flags), OTP-29.1.1.
    pub(crate) fn erts_asm_bp_get_flags(&self, ci: usize) -> u8 {
        super::raw::read_code_u8(ci + BREAKPOINT_FLAG_OFFSET)
    }

    /// `erts_asm_bp_set_flag(ci_rw, ci_exec, flag)`: sets `flag` in the `breakpoint_flag`
    /// of the `ErtsCodeInfo` at `ci`; the first flag reroutes the trampoline branch to the
    /// shared breakpoint fragment.
    // Port of erts/emulator/beam/jit/beam_asm.h:227-242 (erts_asm_bp_set_flag) and 186-197
    // (erts_asm_bp_enable), OTP-29.1.1.
    pub(crate) fn erts_asm_bp_set_flag(&self, ci: usize, flag: u8) {
        let flags = self.erts_asm_bp_get_flags(ci);
        if flags == 0 {
            self.write_code(
                ci + TRAMPOLINE_BRANCH_OFFSET,
                &BP_BRANCH_ENABLED.to_le_bytes(),
            );
        }
        self.write_code(ci + BREAKPOINT_FLAG_OFFSET, &[flags | flag]);
    }

    /// `erts_asm_bp_unset_flag(ci_rw, ci_exec, flag)`: clears `flag`; when no flag is left,
    /// the trampoline branch goes back to `disabled`, the branch past the prologue.
    // Port of erts/emulator/beam/jit/beam_asm.h:244-262 (erts_asm_bp_unset_flag) and 199-210
    // (erts_asm_bp_disable), OTP-29.1.1.
    pub(crate) fn erts_asm_bp_unset_flag(&self, ci: usize, flag: u8) {
        let flags = super::raw::read_code_u8(ci + BREAKPOINT_FLAG_OFFSET) & !flag;
        self.write_code(ci + BREAKPOINT_FLAG_OFFSET, &[flags]);
        if flags == 0 {
            self.write_code(
                ci + TRAMPOLINE_BRANCH_OFFSET,
                &BP_BRANCH_DISABLED.to_le_bytes(),
            );
        }
    }

    /// Copies `call_nif` code over the function whose `ErtsCodeInfo` is at `ci`, from
    /// `prologue` bytes into its code on.
    // Port of erts/emulator/beam/erl_nif.c:5149-5160 (load_nif_1st_finisher: sys_memcpy behind
    // BEAM_ASM_FUNC_PROLOGUE_SIZE), OTP-29.1.1.
    pub(crate) fn copy_call_nif(&self, ci: usize, code: &[u8], prologue: usize) {
        let code_exec = ci + arinsal_beamasm::common::beam_asm_h::FUNC_INFO_BYTES;
        self.write_code(code_exec + prologue, &code[prologue..]);
    }

    /// `beam_load_finalize_code`: ranges, catches, exports, imports and lambdas, patched
    /// through `stp->ba`. `deferred` is set for code with an on_load function: its exports are
    /// written into `trampoline.not_loaded.deferred` until erlang:finish_after_on_load/2.
    // Port of erts/emulator/beam/jit/asm_load.c:1135-1235 (beam_load_finalize_code), OTP-29.1.1.
    pub(crate) fn install(
        &self,
        staging: &crate::code_ix::Staging,
        stp: &arinsal_beamops::LoaderState,
        deferred: bool,
    ) {
        let beam = &stp.beam;
        let ba = arinsal_beamjit::beamasm_ba(stp).expect("stp->ba of beam_load_finish_emit");
        // `stp->writable_region`: the span taken back by its executable address to patch it
        // through `beamasm_patch_*`, and given up again below.
        let mut span = super::raw::code_memory_from_region(self.executable_region());
        let memory = &mut span;
        // erts_update_ranges.
        crate::native_bridge::register_native_module(staging, self.code_hdr(), self.code_range().1);
        let catches = arinsal_beamjit::beamasm_patch_catches(ba, memory)
            .expect("catch sites are in the prepared code");
        self.set_catches(catches);
        let ix = staging.ix();
        // Exported functions. A BIF export is no exception: its body is `call_bif_mfa` (ops.tab
        // is_mfa_bif), so the export enters the module code like any other.
        let module = beam.module_atom();
        for entry in beam.exports.entries() {
            let address = arinsal_beamjit::beamasm_get_code(ba, entry.label as u32)
                .expect("an export label is defined");
            let function = entry
                .function
                .as_atom()
                .expect("beamfile_read checked ExpT");
            let ep = crate::export::erts_export_put((module, function, entry.arity as u32));
            if deferred {
                // on_load: don't make any of the exported functions callable yet. Keep any
                // function in the current code callable.
                ep.set_trampoline_address(address);
            } else {
                ep.set_address(ix, address);
            }
        }
        // Patch external function calls, after exporting the functions as the module may
        // remote-call itself.
        for (i, entry) in beam.imports.entries().iter().enumerate() {
            let atom = |term: Term| term.as_atom().expect("import atom of beamfile_read");
            let import = crate::export::erts_export_put((
                atom(entry.module),
                atom(entry.function),
                entry.arity as u32,
            ));
            let import = std::ptr::from_ref(import) as usize;
            arinsal_beamjit::beamasm_patch_import(ba, memory, i as u32, import)
                .expect("import slot is inside the module's code");
        }
        for (index, (lambda, literal)) in beam
            .lambdas
            .entries()
            .iter()
            .zip(stp.lambda_literals())
            .enumerate()
        {
            let index = index as u32;
            let entry = put_lambda(beam.module_atom(), beam.checksum, index, lambda);
            if let Some(literal) = literal {
                let literal = raw_word(arinsal_beam::beamfile_get_literal(beam, literal));
                raw::bind_lambda_literal(literal, entry);
            }
            let target =
                arinsal_beamjit::beamasm_get_lambda(ba, index).expect("prepared lambda trampoline");
            entry.set_fun_code(ix, target);
            arinsal_beamjit::beamasm_patch_lambda(
                ba,
                memory,
                index,
                std::ptr::from_ref(entry) as usize,
            )
            .expect("lambda patch sites are in the prepared code");
        }
        let _ = span.into_raw();
    }

    /// `hdr->coverage_mode`.
    // Port of erts/emulator/beam/erl_bif_coverage.c (coverage_mode), OTP-29.1.1.
    pub(crate) fn coverage_mode(&self) -> u64 {
        crate::code_ix::raw::code_header_coverage_mode(self.code_hdr())
    }

    /// `hdr->num_functions`.
    // Port of erts/emulator/beam/erl_bif_coverage.c (get_function_coverage), OTP-29.1.1.
    pub(crate) fn coverage_num_functions(&self) -> usize {
        crate::code_ix::raw::code_header_functions(self.code_hdr()).len() - 1
    }

    /// `hdr->line_coverage_len`.
    // Port of erts/emulator/beam/erl_bif_coverage.c (get_line_coverage), OTP-29.1.1.
    pub(crate) fn line_coverage_len(&self) -> usize {
        crate::code_ix::raw::code_header_line_coverage_len(self.code_hdr())
    }

    /// `hdr->functions[index]->mfa.{function,arity}`.
    pub(crate) fn coverage_function_mfa(&self, index: usize) -> Option<(arinsal_term::Atom, u8)> {
        let mfa = crate::natives::raw::code_info(self.function(index)?).mfa;
        Some((
            crate::native_hooks::from_raw(mfa.function).as_atom()?,
            mfa.arity as u8,
        ))
    }

    /// `hdr->coverage` as a byte table.
    // Port of erts/emulator/beam/erl_bif_coverage.c (get_function_coverage, get_line_coverage), OTP-29.1.1.
    pub(crate) fn coverage_byte(&self, index: usize) -> u8 {
        crate::code_ix::raw::code_header_coverage_byte(self.code_hdr(), index)
    }

    /// `hdr->coverage` as a word table.
    // Port of erts/emulator/beam/erl_bif_coverage.c (get_function_coverage, get_line_coverage), OTP-29.1.1.
    pub(crate) fn coverage_word(&self, index: usize) -> u64 {
        crate::code_ix::raw::code_header_coverage_word(self.code_hdr(), index)
    }

    /// `hdr->line_coverage_valid[index]`.
    // Port of erts/emulator/beam/erl_bif_coverage.c (get_line_coverage), OTP-29.1.1.
    pub(crate) fn line_coverage_valid(&self, index: usize) -> bool {
        crate::code_ix::raw::code_header_line_coverage_valid(self.code_hdr(), index)
    }

    /// `lt->loc_tab[index]`.
    // Port of erts/emulator/beam/erl_bif_coverage.c (get_line_coverage), OTP-29.1.1.
    pub(crate) fn line_location(&self, index: usize) -> u32 {
        let line_table = crate::code_ix::raw::code_header_line_table(self.code_hdr());
        crate::code_ix::raw::line_tab_loc(line_table, index)
    }

    /// `hdr->loc_index_to_cover_id[index]`.
    // Port of erts/emulator/beam/erl_bif_coverage.c (get_cover_id_line), OTP-29.1.1.
    pub(crate) fn loc_index_to_cover_id(&self, index: usize) -> u32 {
        crate::code_ix::raw::code_header_loc_index_to_cover_id(self.code_hdr(), index)
    }

    /// Line-instruction index range of function `index`.
    // Port of erts/emulator/beam/erl_bif_coverage.c:238-239, OTP-29.1.1.
    pub(crate) fn coverage_func_range(&self, index: usize) -> (usize, usize) {
        let line_table = crate::code_ix::raw::code_header_line_table(self.code_hdr());
        (
            crate::code_ix::raw::line_tab_func_index(line_table, index),
            crate::code_ix::raw::line_tab_func_index(line_table, index + 1),
        )
    }

    /// `sys_memset(hdr->coverage, 0, …)`.
    // Port of erts/emulator/beam/erl_bif_coverage.c:466-478, OTP-29.1.1.
    pub(crate) fn reset_coverage(&self) -> bool {
        let bytes = match self.coverage_mode() {
            1 => self.coverage_num_functions(),
            2 => self.coverage_num_functions() * 8,
            3 => self.line_coverage_len(),
            4 => self.line_coverage_len() * 8,
            _ => return false,
        };
        crate::beamasm_integration::raw::memset(
            crate::code_ix::raw::code_header_coverage(self.code_hdr()),
            bytes,
        );
        true
    }
}

/// Loads `beam` with the arm module assembler: `beam_load_prepare_emit` and `load_code` with
/// `stp->ba`, then `beam_load_finish_emit` (`beamasm_codegen`, the literal and string patches,
/// the code header's tables). The rest of the patches wait for `beam_load_finalize_code`
/// ([`ModuleInstance::install`](crate::module::ModuleInstance::install)).
// Port of erts/emulator/beam/beam_load.c (erts_prepare_loading, load_code) and
// erts/emulator/beam/jit/asm_load.c:947-1132 (beam_load_finish_emit), OTP-29.1.1.
pub(crate) fn compile(
    state: &mut arinsal_beamops::LoaderState,
    input: &[u8],
    line_breakpoints: bool,
) -> Result<(), arinsal_beamjit::CompileError> {
    let ga = global_assembler().expect("beamasm_init built the global assembler");
    let module_name = global_atoms()
        .text(state.beam.module_atom())
        .unwrap_or_default();
    let fail =
        |error: String| arinsal_beamjit::CompileError::Assemble(format!("{module_name}: {error}"));
    let trace = crate::calls::trace_boot_enabled();
    if trace {
        eprintln!("arinsal boot: beamasm compiling {module_name}");
    }
    // Port of erts/emulator/beam/jit/asm_load.c:50-53 (beam_load_prepare_emit:
    // `erts_jit_asm_dump` names the listing `<module>.asm`), OTP-29.1.1.
    let asm_dump = arinsal_beamops::ERTS_JIT_ASM_DUMP.load(std::sync::atomic::Ordering::Relaxed);
    let asm_path = asm_dump.then(|| format!("{module_name}.asm"));
    arinsal_beamjit::beam_load_prepare_emit(
        ga,
        state,
        asm_path.as_deref(),
        line_breakpoints,
        crate::erl_init::erts_coverage_mode(),
    )?;
    arinsal_beamjit::load_code(state, input)?;
    let beam = &state.beam;
    // Port of erts/emulator/beam/jit/asm_load.c:947-984 (beam_load_finish_emit): the room of
    // the line and debug tables.
    let has_line_table = !beam.lines.items().is_empty();
    let line_size = has_line_table.then(|| super::line_table_size(state));
    let debug_size = (beam.debug.item_count() > 0).then(|| super::debug_table_size(state));
    let (strings, attributes, compile_info, checksum) = (
        beam.strings.slice(input),
        beam.attributes.slice(input),
        beam.compile_info.slice(input),
        beam.checksum,
    );
    let ba = arinsal_beamjit::beamasm_ba_mut(state).expect("stp->ba of beam_load_prepare_emit");
    for (label, size) in [("line", line_size), ("debug", debug_size)] {
        if let Some(size) = size {
            ba.embed_bss(label, size);
        }
    }
    // Port of erts/emulator/beam/jit/asm_load.c:987-1000: copy the string table, optional
    // ETF chunks, and module checksum into the assembler's read-only data section.
    for (label, bytes) in [
        ("str", strings),
        ("attr", attributes),
        ("compile", compile_info),
        ("md5", checksum.as_slice()),
    ] {
        ba.embed_rodata(label, bytes);
    }
    // Transfer ownership of the coverage tables to the prepared code.
    state.transfer_coverage();
    let load_hdr = *state
        .load_hdr()
        .expect("load_hdr of beam_load_prepare_emit");
    // Move the code to its final location.
    let ba = arinsal_beamjit::beamasm_ba_mut(state).expect("stp->ba of beam_load_prepare_emit");
    let (mut memory, code_hdr) = arinsal_beamjit::beamasm_codegen(ba, &load_hdr)
        .map_err(|error| fail(format!("{error:?}")))?;
    let code_base = arinsal_beamjit::beamasm_get_base(ba).expect("codegen placed the module");
    let module_size = arinsal_beamjit::beamasm_get_offset(ba);
    let code_start = memory.as_ptr() as usize;
    let code_end = code_base + module_size;
    state.on_load =
        arinsal_beamjit::beamasm_get_on_load(ba).map_or(std::ptr::null(), |ci| ci as *const u8);
    // Save the updated code pointer and code size.
    state.code_hdr = code_hdr as *const u8;
    state.loaded_size = module_size as u32;
    // Port of erts/emulator/beam/jit/asm_load.c:1030-1067 (beam_load_finish_emit), OTP-29.1.1.
    let literal_area = arinsal_beam::beamfile_move_literals(&mut state.beam);
    let literal_area_ptr = literal_area.as_ptr();
    // Ensure deallocation of the literals in case the prepared code is deallocated.
    state.set_literal_area(literal_area);
    let ba = arinsal_beamjit::beamasm_ba(state).expect("stp->ba of beam_load_prepare_emit");
    let beam = &state.beam;
    let statics = 0..beam.static_literals.count() as i64;
    let dynamics = (0..beam.dynamic_literals.count() as i64).map(|i| !i);
    for index in statics.chain(dynamics) {
        let literal = arinsal_beam::beamfile_get_literal(beam, index);
        arinsal_beamjit::beamasm_patch_literal(ba, &mut memory, index, raw_word(literal))
            .map_err(|error| fail(format!("literal {index}: {error:?}")))?;
    }
    let rodata = |label| arinsal_beamjit::beamasm_get_rodata(ba, label).expect("embedded section");
    // Port of erts/emulator/beam/jit/asm_load.c:1081-1117: the chunks and their decoded sizes.
    let decoded_size = |chunk: &[u8], name: &str| {
        if chunk.is_empty() {
            Ok(0)
        } else {
            arinsal_external::external_dec_size::erts_decode_ext_size(chunk)
                .map(|(size, _)| size as u64)
                .ok_or_else(|| {
                    arinsal_beamjit::CompileError::Assemble(format!(
                        "bad external term representation of {name}"
                    ))
                })
        }
    };
    let attr_size_on_heap = decoded_size(attributes, "module attributes")?;
    let compile_size_on_heap = decoded_size(compile_info, "compilation information")?;
    let mut header_words = vec![
        (
            core::mem::offset_of!(BeamCodeHeader, literal_area),
            literal_area_ptr as u64,
        ),
        (
            core::mem::offset_of!(BeamCodeHeader, md5_ptr),
            rodata("md5") as u64,
        ),
    ];
    if !attributes.is_empty() {
        header_words.extend([
            (
                core::mem::offset_of!(BeamCodeHeader, attr_ptr),
                rodata("attr") as u64,
            ),
            (
                core::mem::offset_of!(BeamCodeHeader, attr_size),
                attributes.len() as u64,
            ),
            (
                core::mem::offset_of!(BeamCodeHeader, attr_size_on_heap),
                attr_size_on_heap,
            ),
        ]);
    }
    if !compile_info.is_empty() {
        header_words.extend([
            (
                core::mem::offset_of!(BeamCodeHeader, compile_ptr),
                rodata("compile") as u64,
            ),
            (
                core::mem::offset_of!(BeamCodeHeader, compile_size),
                compile_info.len() as u64,
            ),
            (
                core::mem::offset_of!(BeamCodeHeader, compile_size_on_heap),
                compile_size_on_heap,
            ),
        ]);
    }
    let line_table = if has_line_table { rodata("line") } else { 0 };
    let debug = if debug_size.is_some() {
        rodata("debug")
    } else {
        0
    };
    header_words.extend([
        (
            core::mem::offset_of!(BeamCodeHeader, line_table),
            line_table as u64,
        ),
        (core::mem::offset_of!(BeamCodeHeader, debug), debug as u64),
    ]);
    // The header's chunk pointers, then (asm_load.c:1072-1078)
    // `code_hdr_rw->line_table = finish_line_table` and `code_hdr_rw->debug =
    // finish_debug_table`, through the writable view.
    let span = memory.capacity();
    memory
        .write(0, span, |rw| {
            let mut rw = super::raw::ModuleRw::new(rw, code_start);
            for (field_offset, word) in header_words {
                rw.put(code_hdr + field_offset, word);
            }
            if has_line_table {
                super::finish_line_table(&mut rw, line_table, state, code_base, module_size);
            }
            if debug_size.is_some() {
                super::finish_debug_table(&mut rw, debug, state);
            }
        })
        .expect("the span itself");
    // Patch all instructions that refer to the string table.
    if beam.strings.size > 0 {
        arinsal_beamjit::beamasm_patch_strings(ba, &mut memory, rodata("str"))
            .map_err(|error| fail(format!("string table: {error:?}")))?;
    }
    if let Some(directory) = crate::debug_env::beamasm_dump()
        && let Err(error) = arinsal_beamasm::write_global_note(std::path::Path::new(directory))
    {
        eprintln!("arinsal beamasm dump: could not write global.asm: {error}");
    }
    let num_functions = beam.code.function_count as u64;
    if trace {
        eprintln!("arinsal boot: beamasm compiled {module_name} native={num_functions}");
    }
    MODULES.fetch_add(1, Ordering::Relaxed);
    NATIVE.fetch_add(num_functions, Ordering::Relaxed);
    if lifetime_trace_enabled() {
        eprintln!(
            "[beamasm-lifetime] compiled module={module_name} range={code_start:#x}..{code_end:#x} native={num_functions}"
        );
    }
    // `stp->executable_region` and `stp->writable_region` of `beamasm_codegen`: the loader
    // state owns the span until `beam_load_finalize_code` gives it to the module instance.
    let (executable_region, writable_region) = memory.into_raw();
    state.executable_region = executable_region.cast();
    state.writable_region = writable_region;
    Ok(())
}

fn raw_word(term: Term) -> u64 {
    term.tagged_word()
}

pub(crate) fn print_stats() {
    if !crate::debug_env::beamasm_stats() || PRINTED.swap(true, Ordering::Relaxed) {
        return;
    }
    eprintln!(
        "ARINSAL_BEAMASM_STATS modules={} native_functions={}",
        MODULES.load(Ordering::Relaxed),
        NATIVE.load(Ordering::Relaxed),
    );
}
