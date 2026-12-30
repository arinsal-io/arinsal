//! The x86 side of the VM's BeamAsm load: module assembly, patching, and the
//! module instance it produces.
// Port of erts/emulator/beam/jit/asm_load.c (beam_load_finish_emit, beam_load_finalize_code),
// erts/emulator/beam/jit/beam_jit_main.cpp (beamasm_codegen, beamasm_patch_*) and
// erts/emulator/beam/jit/beam_asm.h (erts_asm_bp_set_flag, erts_asm_bp_unset_flag),
// OTP-29.1.1.

use super::raw::{erts_write_code, erts_write_code_data};
use super::*;
use crate::code_ix::CodeChange;
use arinsal_beamasm::common::beam_asm_h::{
    BREAKPOINT_FLAG_OFFSET, ERTS_ASM_BP_FLAG_TIER2, ErtsCodeInfo,
};
use arinsal_term::Term;

#[cfg(test)]
mod tests;

impl crate::module::ModuleInstance {
    fn read_byte(&self, address: usize) -> u8 {
        debug_assert!(self.contains_code(address));
        super::raw::read_code_u8(address)
    }

    /// Reads and patches each code site, as `line_breakpoint_finisher` does per location.
    // Port of erts/emulator/beam/erl_debugger.c (line_breakpoint_finisher), OTP-29.1.1.
    pub(crate) fn set_line_breakpoint(&self, change: &CodeChange, line: u32, enabled: bool) {
        let mut index = 0;
        while let Some(address) =
            crate::beam_ranges::erts_find_next_code_for_line(self.code_hdr(), line, &mut index)
        {
            if self.is_line_breakpoint_site(address)
                && (self.read_byte(address + 1) == 0x01) != enabled
            {
                // erts_install_line_breakpoint / erts_uninstall_line_breakpoint.
                self.erts_unseal_module();
                self.erts_asm_bp_toggle(change, address, enabled);
                self.erts_seal_module();
            }
        }
    }

    /// `erts_is_line_breakpoint_code(p)`: `None` for `IS_NOT_LINE_BP`, else whether the
    /// breakpoint is enabled.
    // Port of erts/emulator/beam/beam_bp.c (erts_is_line_breakpoint_code), OTP-29.1.1.
    pub(crate) fn erts_is_line_breakpoint_code(&self, address: usize) -> Option<bool> {
        self.is_line_breakpoint_site(address)
            .then(|| self.read_byte(address + 1) == 0x01)
    }

    fn is_line_breakpoint_site(&self, address: usize) -> bool {
        self.contains_code(address + 7) && is_line_breakpoint_trampoline(self, address)
    }

    /// `erts_asm_bp_enable` / `erts_asm_bp_disable`: retargets the short jump at `address`
    /// (`jmp short .next; nop; .enabled: call breakpoint_handler; .next:`).
    // Port of erts/emulator/beam/jit/beam_asm.h:185-225 (x86_64 branch), OTP-29.1.1.
    fn erts_asm_bp_toggle(&self, change: &CodeChange, address: usize, enable: bool) {
        let (from, to) = if enable { (0x06, 0x01) } else { (0x01, 0x06) };
        debug_assert_eq!(self.read_byte(address), 0xEB);
        debug_assert_eq!(self.read_byte(address + 1), from);
        erts_write_code(change, self, address + 1, &[to]);
    }

    /// `erts_asm_bp_get_flags(ci_exec)`: the `breakpoint_flag` of the `ErtsCodeInfo` at `ci`.
    // Port of erts/emulator/beam/jit/beam_asm.h:178-183 (erts_asm_bp_get_flags), OTP-29.1.1.
    pub(crate) fn erts_asm_bp_get_flags(&self, ci: usize) -> u8 {
        self.read_byte(ci + BREAKPOINT_FLAG_OFFSET)
    }

    // Port of erts/emulator/beam/jit/beam_asm.h:227-242 (erts_asm_bp_set_flag), OTP-29.1.1.
    pub(crate) fn erts_asm_bp_set_flag(&self, change: &CodeChange, ci: usize, flag: u8) {
        let at = ci + BREAKPOINT_FLAG_OFFSET;
        let current = self.read_byte(at);
        if current == 0 {
            self.erts_asm_bp_toggle(change, ci + std::mem::size_of::<ErtsCodeInfo>(), true);
        }
        erts_write_code_data(self, at, [current | flag]);
    }

    // Port of erts/emulator/beam/jit/beam_asm.h:244-262 (erts_asm_bp_unset_flag), OTP-29.1.1.
    pub(crate) fn erts_asm_bp_unset_flag(&self, change: &CodeChange, ci: usize, flag: u8) {
        let at = ci + BREAKPOINT_FLAG_OFFSET;
        let current = self.read_byte(at);
        if current == 0 {
            return;
        }
        let next = current & !flag;
        erts_write_code_data(self, at, [next]);
        if next == 0 {
            self.erts_asm_bp_toggle(change, ci + std::mem::size_of::<ErtsCodeInfo>(), false);
        }
    }

    /// Beyond erts: links the tier-2 region at `region_entry` to the function whose
    /// `ErtsCodeInfo` is at `ci`, which has no flag: sets `ERTS_ASM_BP_FLAG_TIER2` and replaces
    /// the prologue word `EB 06 90 E8 <trampoline>` (`jmp short .next; nop; call
    /// i_breakpoint_trampoline`) with `EB 01 90 E9 <region>` (`jmp short .enabled; nop; jmp
    /// region`), where `erts_asm_bp_enable` stores the one displacement byte. The caller holds
    /// the code modification permission, kept the erts word ([`Self::erts_asm_bp_prologue`]) for
    /// [`Self::erts_asm_bp_unlink_region`], and published the region's PC span.
    // Port of erts/emulator/beam/jit/beam_asm.h:185-242 (erts_asm_bp_enable,
    // erts_asm_bp_set_flag) and erts/emulator/beam/jit/x86/beam_asm_module.cpp:207-231
    // (emit_i_breakpoint_trampoline: the prologue bytes), OTP-29.1.1.
    pub(crate) fn erts_asm_bp_link_region(
        &self,
        change: &CodeChange,
        ci: usize,
        region_entry: usize,
    ) {
        let code = ci + std::mem::size_of::<ErtsCodeInfo>();
        debug_assert_eq!(self.erts_asm_bp_get_flags(ci), 0);
        assert!(code.is_multiple_of(8), "an aligned prologue word");
        debug_assert_eq!(
            self.erts_asm_bp_prologue(ci).to_le_bytes()[..4],
            [0xEB, 0x06, 0x90, 0xE8]
        );
        let linked = arinsal_beamasm::tier2_exit::tier2_linked_prologue(code, region_entry)
            .expect("region placed in its module's window");
        erts_write_code_data(self, ci + BREAKPOINT_FLAG_OFFSET, [ERTS_ASM_BP_FLAG_TIER2]);
        erts_write_code(change, self, code, &linked);
    }

    /// The 8-byte prologue word of the function whose `ErtsCodeInfo` is at `ci`.
    pub(crate) fn erts_asm_bp_prologue(&self, ci: usize) -> u64 {
        self.read_u64(ci + std::mem::size_of::<ErtsCodeInfo>())
    }

    /// Beyond erts: undoes [`Self::erts_asm_bp_link_region`], storing the erts prologue word
    /// back, then clearing `ERTS_ASM_BP_FLAG_TIER2`. The region stays allocated until thread
    /// progress: a process may have stopped in it.
    // Port of erts/emulator/beam/jit/beam_asm.h:203-262 (erts_asm_bp_disable,
    // erts_asm_bp_unset_flag), OTP-29.1.1.
    pub(crate) fn erts_asm_bp_unlink_region(&self, change: &CodeChange, ci: usize, prologue: u64) {
        let code = ci + std::mem::size_of::<ErtsCodeInfo>();
        debug_assert_eq!(self.erts_asm_bp_get_flags(ci), ERTS_ASM_BP_FLAG_TIER2);
        debug_assert_eq!(self.read_byte(code + 3), 0xE9);
        erts_write_code(change, self, code, &prologue.to_le_bytes());
        erts_write_code_data(self, ci + BREAKPOINT_FLAG_OFFSET, [0]);
    }

    /// Address of the code entry for this version's `-on_load` function.
    // Port of erts/emulator/beam/jit/x86/instr_bif.cpp:1136 (get_on_load_address), OTP-29.1.1.
    pub(crate) fn on_load_address(&self) -> Option<usize> {
        // `erts_codeinfo_to_code(code_hdr->on_load)`.
        let ci = crate::code_ix::raw::code_header_on_load(self.code_hdr());
        (ci != 0).then(|| ci + std::mem::size_of::<ErtsCodeInfo>())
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
        let code_exec = ci + std::mem::size_of::<ErtsCodeInfo>();
        erts_write_code(change, self, code_exec + prologue, &code[prologue..]);
    }

    /// `ci_rw->gen_bp = value` through the writable alias of the code.
    // Port of erts/emulator/beam/beam_bp.c (erts_writable_code_ptr + `ci_rw->gen_bp`),
    // OTP-29.1.1.
    pub(crate) fn write_gen_bp(&self, ci: usize, value: usize) {
        let at = ci + std::mem::offset_of!(ErtsCodeInfo, gen_bp);
        erts_write_code_data(self, at, value.to_ne_bytes());
    }

    /// `code_hdr->functions[index]`: the `ErtsCodeInfo` of the function with number `index`.
    // Port of erts/emulator/beam/beam_code.h (BeamCodeHeader.functions), OTP-29.1.1.
    pub(crate) fn function(&self, index: usize) -> Option<usize> {
        let functions = crate::code_ix::raw::code_header_functions(self.code_hdr());
        functions[..functions.len() - 1].get(index).copied()
    }

    /// `hdr->coverage_mode`.
    // Port of erts/emulator/beam/erl_bif_coverage.c (hdr->coverage_mode), OTP-29.1.1.
    pub(crate) fn coverage_mode(&self) -> u64 {
        self.read_hdr_u64(core::mem::offset_of!(BeamCodeHeader, coverage_mode))
    }

    /// `hdr->num_functions`.
    pub(crate) fn coverage_num_functions(&self) -> usize {
        self.read_hdr_u64(core::mem::offset_of!(BeamCodeHeader, num_functions)) as usize
    }

    /// `hdr->line_coverage_len`.
    pub(crate) fn line_coverage_len(&self) -> usize {
        self.read_hdr_u64(core::mem::offset_of!(BeamCodeHeader, line_coverage_len)) as usize
    }

    /// `hdr->functions[index]->mfa.{function,arity}`.
    // Port of erts/emulator/beam/erl_bif_coverage.c (hdr->functions[i]->mfa), OTP-29.1.1.
    pub(crate) fn coverage_function_mfa(&self, index: usize) -> Option<(arinsal_term::Atom, u8)> {
        let functions = self.code_hdr() + core::mem::offset_of!(BeamCodeHeader, functions);
        let ci = self.read_usize(functions + index * 8);
        let function = Term::from_immed_word(self.read_u64(
            ci + core::mem::offset_of!(ErtsCodeInfo, mfa)
                + core::mem::offset_of!(arinsal_term::ErtsCodeMfa, function),
        ))?
        .as_atom()?;
        let arity = self.read_usize(
            ci + core::mem::offset_of!(ErtsCodeInfo, mfa)
                + core::mem::offset_of!(arinsal_term::ErtsCodeMfa, arity),
        );
        u8::try_from(arity).ok().map(|arity| (function, arity))
    }

    /// `hdr->coverage` as a byte table (`ERTS_COV_FUNCTION` / `ERTS_COV_LINE`).
    pub(crate) fn coverage_byte(&self, index: usize) -> u8 {
        crate::code_ix::raw::code_header_coverage_byte(self.code_hdr(), index)
    }

    /// `hdr->coverage` as a word table (`ERTS_COV_FUNCTION_COUNTERS` / `ERTS_COV_LINE_COUNTERS`).
    pub(crate) fn coverage_word(&self, index: usize) -> u64 {
        crate::code_ix::raw::code_header_coverage_word(self.code_hdr(), index)
    }

    /// `hdr->line_coverage_valid[index]`.
    pub(crate) fn line_coverage_valid(&self, index: usize) -> bool {
        crate::code_ix::raw::code_header_line_coverage_valid(self.code_hdr(), index)
    }

    /// `lt->loc_tab[index]` (`MAKE_LOCATION`).
    pub(crate) fn line_location(&self, index: usize) -> u32 {
        let line_table = crate::code_ix::raw::code_header_line_table(self.code_hdr());
        crate::code_ix::raw::line_tab_loc(line_table, index)
    }

    /// `hdr->loc_index_to_cover_id[index]`.
    pub(crate) fn loc_index_to_cover_id(&self, index: usize) -> u32 {
        crate::code_ix::raw::code_header_loc_index_to_cover_id(self.code_hdr(), index)
    }

    /// Line-instruction index range of function `index` (`func_tab[i] - func_tab[0]`).
    // Port of erts/emulator/beam/erl_bif_coverage.c:238-239, OTP-29.1.1.
    pub(crate) fn coverage_func_range(&self, index: usize) -> (usize, usize) {
        let line_table = crate::code_ix::raw::code_header_line_table(self.code_hdr());
        (
            crate::code_ix::raw::line_tab_func_index(line_table, index),
            crate::code_ix::raw::line_tab_func_index(line_table, index + 1),
        )
    }

    /// `sys_memset(hdr->coverage, 0, …)` for `code_reset_coverage_1`.
    // Port of erts/emulator/beam/erl_bif_coverage.c:466-478, OTP-29.1.1.
    pub(crate) fn reset_coverage(&self) -> bool {
        let mode = self.coverage_mode();
        let bytes = match mode {
            1 => self.coverage_num_functions(),
            2 => self.coverage_num_functions() * 8,
            3 => self.line_coverage_len(),
            4 => self.line_coverage_len() * 8,
            _ => return false,
        };
        super::raw::memset(
            crate::code_ix::raw::code_header_coverage(self.code_hdr()),
            bytes,
        );
        true
    }

    fn read_hdr_u64(&self, field_offset: usize) -> u64 {
        self.read_u64(self.code_hdr() + field_offset)
    }

    fn read_usize(&self, address: usize) -> usize {
        self.read_u64(address) as usize
    }

    fn read_u64(&self, address: usize) -> u64 {
        debug_assert!(self.contains_code(address));
        let mut bytes = [0u8; 8];
        super::raw::read_code(address, &mut bytes);
        u64::from_le_bytes(bytes)
    }
}

/// `beamasm_is_line_breakpoint_trampoline`: the code at `offset` is a disabled or enabled
/// line-breakpoint trampoline.
// Port of erts/emulator/beam/jit/x86/beam_asm_module.cpp:343-398
// (is_line_breakpoint_trampoline), OTP-29.1.1.
fn is_line_breakpoint_trampoline(instance: &crate::module::ModuleInstance, address: usize) -> bool {
    use arinsal_beamasm::beam_asm_global::GlobalLabels;
    let mut code = [0u8; 8];
    super::raw::read_code(address, &mut code);
    if code[0] != 0xEB || !matches!(code[1], 0x01 | 0x06) || code[2] != 0x90 || code[3] != 0xE8 {
        return false;
    }
    let call_offset = i32::from_le_bytes([code[4], code[5], code[6], code[7]]) as isize;
    let target = (address + 8).wrapping_add_signed(call_offset);
    let Some(expected_target) = crate::beam_jit_main::bga()
        .bga
        .get_ptr(GlobalLabels::ILineBreakpointTrampolineShared)
    else {
        return false;
    };
    if target == expected_target {
        return true;
    }

    // The module dispatch table contains an indirect JMP thunk to the shared trampoline.
    // Port of erts/emulator/beam/jit/x86/beam_asm_module.cpp:377-398.
    if !instance.contains_code(target) || !instance.contains_code(target + 5) {
        return false;
    }
    let mut thunk = [0u8; 6];
    super::raw::read_code(target, &mut thunk);
    if thunk[..2] != [0x40, 0xE9] {
        return false;
    }
    let jump_offset = i32::from_le_bytes([thunk[2], thunk[3], thunk[4], thunk[5]]) as isize;
    target.wrapping_add_signed(6 + jump_offset) == expected_target
}
