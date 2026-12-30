//! The arm side of the VM's BeamAsm load: the global assembler and compiled code instances.
//!
//! Port of erts/emulator/beam/jit/arm/instr_bs.cpp and beam_asm_module.cpp, OTP-29.1.1.

use super::raw::{erts_write_code, erts_write_code_data};
use crate::code_ix::CodeChange;
use arinsal_beamasm::beam_asm_global::BeamGlobalAssembler;
use arinsal_beamasm::module::ArgVal;
use arinsal_term::{Term, global_atoms};
use arinsal_thr_progress::InitOnceStatic;

#[cfg(test)]
mod tests;

// Port of erts/emulator/beam/jit/beam_jit_main.cpp (bga), OTP-29.1.1.
static BGA: InitOnceStatic<BeamGlobalAssembler> = InitOnceStatic::new();

/// The arm `beamasm_init`: the shared fragments and the `erts_beamasm` stub module, whose code pointers
/// are published as erts' `beam_*` globals.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:243-397 (beamasm_init), OTP-29.1.1.
pub(crate) fn beamasm_init() {
    // erts_exit(ERTS_ABORT_EXIT, ...) when the global code cannot be generated.
    let ga = BeamGlobalAssembler::new(arinsal_beamasm::beam_asm_global::ProcessOffsets {
        state: crate::PROCESS_STATE_OFFSET as u32,
        sig_qs_save: crate::PROCESS_SIGQ_SAVE_OFFSET as u32,
        message_term: crate::ERTS_MESSAGE_TERM_OFFSET as u32,
        def_arg_reg5: crate::PROCESS_DEF_ARG_REG5_OFFSET as u32,
    })
    .expect("beamasm_init: the arm fragments");
    // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:85
    // (beamasm_metadata_insert("global", ...)), OTP-29.1.1.
    crate::beam_jit_metadata::beamasm_metadata_insert_global(&ga.metadata_ranges());
    BGA.init(ga);
    let fragments = bga();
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
    let mut bma = BeamModuleAssembler::with_code_header(
        fragments,
        1 + operands.len() as u32 * 2,
        operands.len(),
        Default::default(),
        None,
    );
    let mut label = 1;
    let mut entries = [0_u32; 7];
    for (entry, &(name, arity, op)) in entries.iter_mut().zip(&operands) {
        let func_label = label;
        let entry_label = label + 1;
        label += 2;
        bma.emit_i_func_label(ArgVal::label(func_label).r#as());
        bma.emit_i_func_info(
            ArgVal::word(u64::from(func_label)).r#as(),
            ArgVal::immed(raw_word(Term::atom(mod_name))).r#as(),
            ArgVal::immed(raw_word(Term::atom(name))).r#as(),
            ArgVal::word(arity).r#as(),
        );
        bma.emit_label(ArgVal::label(entry_label).r#as());
        match op {
            Op::IApplyOnly => bma.emit_i_apply_only(),
            Op::NormalExit => bma.emit_normal_exit(),
            Op::ContinueExit => bma.emit_continue_exit(),
            Op::ReturnTrace => bma.emit_return_trace(),
            Op::ReturnToTrace => bma.emit_i_return_to_trace(),
            Op::CallTraceReturn => bma.emit_i_call_trace_return(),
        }
        *entry = entry_label;
    }
    bma.emit_int_code_end();
    let load_header = arinsal_beamasm::module::BeamCodeHeader {
        num_functions: operands.len() as u64,
        ..Default::default()
    };
    let (memory, _) = bma.codegen(&load_header);
    memory
        .flush(0, bma.get_code_size())
        .expect("the generated stub image");
    arinsal_beamjit::beamasm_seal_module(
        memory.as_ptr(),
        memory.as_rw_ptr().cast_mut(),
        bma.get_code_size(),
    );
    // Port of beam_jit_main.cpp:374 (bma->register_metadata(code_hdr_ro)), OTP-29.1.1.
    crate::beam_jit_metadata::beamasm_register_metadata(
        mod_name,
        bma.get_code_header(),
        bma.get_code_size(),
        || arinsal_beamjit::beamasm_get_code_end(&bma),
    );
    // erts never frees `bma` nor its code.
    let bma = Box::leak(Box::new(bma));
    std::mem::forget(memory);
    let code = |index: usize| bma.get_code(entries[index]);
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
    bga().get_process_main()
}

/// `bga`: the global fragments a NIF stub assembler calls (`beamasm_emit_call_nif`).
pub(crate) fn bga() -> &'static BeamGlobalAssembler {
    BGA.get()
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
    /// `erts_is_line_breakpoint_code(p)`: `None` for `IS_NOT_LINE_BP`, else whether the
    /// breakpoint is enabled.
    // Port of erts/emulator/beam/beam_bp.c (erts_is_line_breakpoint_code), OTP-29.1.1.
    pub(crate) fn erts_is_line_breakpoint_code(&self, address: usize) -> Option<bool> {
        let expected_target = bga().line_breakpoint();
        crate::beamasm_integration::raw::line_breakpoint_state(address, expected_target)
    }

    /// Reads and patches each code site, as `line_breakpoint_finisher` does per location.
    // Port of erts/emulator/beam/erl_debugger.c (line_breakpoint_finisher), OTP-29.1.1.
    pub(crate) fn set_line_breakpoint(&self, change: &CodeChange, line: u32, enabled: bool) {
        let expected_target = bga().line_breakpoint();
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
                erts_write_code(change, self, address, &instruction.to_le_bytes());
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
        erts_write_code_data(self, at, value.to_ne_bytes());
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
    pub(crate) fn erts_asm_bp_set_flag(&self, change: &CodeChange, ci: usize, flag: u8) {
        let flags = self.erts_asm_bp_get_flags(ci);
        if flags == 0 {
            erts_write_code(
                change,
                self,
                ci + TRAMPOLINE_BRANCH_OFFSET,
                &BP_BRANCH_ENABLED.to_le_bytes(),
            );
        }
        erts_write_code_data(self, ci + BREAKPOINT_FLAG_OFFSET, [flags | flag]);
    }

    /// `erts_asm_bp_unset_flag(ci_rw, ci_exec, flag)`: clears `flag`; when no flag is left,
    /// the trampoline branch goes back to `disabled`, the branch past the prologue.
    // Port of erts/emulator/beam/jit/beam_asm.h:244-262 (erts_asm_bp_unset_flag) and 199-210
    // (erts_asm_bp_disable), OTP-29.1.1.
    pub(crate) fn erts_asm_bp_unset_flag(&self, change: &CodeChange, ci: usize, flag: u8) {
        let flags = super::raw::read_code_u8(ci + BREAKPOINT_FLAG_OFFSET) & !flag;
        erts_write_code_data(self, ci + BREAKPOINT_FLAG_OFFSET, [flags]);
        if flags == 0 {
            erts_write_code(
                change,
                self,
                ci + TRAMPOLINE_BRANCH_OFFSET,
                &BP_BRANCH_DISABLED.to_le_bytes(),
            );
        }
    }

    /// Beyond erts: links the tier-2 region at `region_entry` to the function whose
    /// `ErtsCodeInfo` is at `ci`, which has no flag: sets `ERTS_ASM_BP_FLAG_TIER2` and replaces
    /// the trampoline branch `b .next` with `b region`, where `erts_asm_bp_enable` stores
    /// `b .enabled`. The caller holds the code modification permission, kept the erts word
    /// ([`Self::erts_asm_bp_prologue`]) for [`Self::erts_asm_bp_unlink_region`], and published
    /// the region's PC span.
    // Port of erts/emulator/beam/jit/beam_asm.h:185-242 (erts_asm_bp_enable,
    // erts_asm_bp_set_flag), OTP-29.1.1.
    pub(crate) fn erts_asm_bp_link_region(
        &self,
        change: &CodeChange,
        ci: usize,
        region_entry: usize,
    ) {
        let branch = ci + TRAMPOLINE_BRANCH_OFFSET;
        debug_assert_eq!(self.erts_asm_bp_get_flags(ci), 0);
        debug_assert_eq!(self.erts_asm_bp_prologue(ci), u64::from(BP_BRANCH_DISABLED));
        let linked = arinsal_beamasm::tier2_exit::tier2_linked_prologue(branch, region_entry)
            .expect("region placed in its module's window");
        erts_write_code_data(
            self,
            ci + BREAKPOINT_FLAG_OFFSET,
            [arinsal_beamasm::common::beam_asm_h::ERTS_ASM_BP_FLAG_TIER2],
        );
        erts_write_code(change, self, branch, &linked.to_le_bytes());
    }

    /// The trampoline branch word of the function whose `ErtsCodeInfo` is at `ci`.
    pub(crate) fn erts_asm_bp_prologue(&self, ci: usize) -> u64 {
        let mut word = [0u8; 4];
        super::raw::read_code(ci + TRAMPOLINE_BRANCH_OFFSET, &mut word);
        u64::from(u32::from_le_bytes(word))
    }

    /// Beyond erts: undoes [`Self::erts_asm_bp_link_region`], storing the erts branch word
    /// back, then clearing `ERTS_ASM_BP_FLAG_TIER2`. The region stays allocated until thread
    /// progress: a process may have stopped in it.
    // Port of erts/emulator/beam/jit/beam_asm.h:199-262 (erts_asm_bp_disable,
    // erts_asm_bp_unset_flag), OTP-29.1.1.
    pub(crate) fn erts_asm_bp_unlink_region(&self, change: &CodeChange, ci: usize, prologue: u64) {
        debug_assert_eq!(
            self.erts_asm_bp_get_flags(ci),
            arinsal_beamasm::common::beam_asm_h::ERTS_ASM_BP_FLAG_TIER2
        );
        let word = u32::try_from(prologue).expect("a 4-byte branch word");
        erts_write_code(
            change,
            self,
            ci + TRAMPOLINE_BRANCH_OFFSET,
            &word.to_le_bytes(),
        );
        erts_write_code_data(self, ci + BREAKPOINT_FLAG_OFFSET, [0]);
    }

    /// Copies `call_nif` code over the function whose `ErtsCodeInfo` is at `ci`, from
    /// `prologue` bytes into its code on.
    // Port of erts/emulator/beam/erl_nif.c:5149-5160 (load_nif_1st_finisher: sys_memcpy behind
    // BEAM_ASM_FUNC_PROLOGUE_SIZE), OTP-29.1.1.
    pub(crate) fn copy_call_nif(
        &self,
        change: &CodeChange,
        ci: usize,
        code: &[u8],
        prologue: usize,
    ) {
        let code_exec = ci + arinsal_beamasm::common::beam_asm_h::FUNC_INFO_BYTES;
        erts_write_code(change, self, code_exec + prologue, &code[prologue..]);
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
        Some((mfa.function.as_atom()?, mfa.arity as u8))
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

fn raw_word(term: Term) -> u64 {
    term.tagged_word()
}
