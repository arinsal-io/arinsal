//! The x86 side of the VM's BeamAsm load: module assembly, patching, and the
//! module instance it produces.
// Port of erts/emulator/beam/jit/asm_load.c (beam_load_finish_emit, beam_load_finalize_code),
// erts/emulator/beam/jit/beam_jit_main.cpp (beamasm_codegen, beamasm_patch_*) and
// erts/emulator/beam/jit/beam_asm.h (erts_asm_bp_set_flag, erts_asm_bp_unset_flag),
// OTP-29.1.1.

use super::*;
use arinsal_beam::BeamFile;
use arinsal_beamasm::beam_asm_module::{BeamCodeHeader, BeamModuleAssembler};
use arinsal_beamasm::common::beam_asm_h::{
    BREAKPOINT_FLAG_OFFSET, ERTS_ASM_BP_FLAG_BP, ErtsCodeInfo,
};
use arinsal_beamjit::CodeMemory;
use arinsal_term::{Term, global_atoms};
use std::sync::Arc;
use std::sync::{Mutex, PoisonError};

#[cfg(test)]
mod tests;

/// `beamasm_get_rodata(stp->ba, label)` of a section `beam_load_finish_emit` embedded.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:598-601 (beamasm_get_rodata), OTP-29.1.1.
fn rodata(ba: &BeamModuleAssembler, label: &str) -> usize {
    ba.get_rodata(label).expect("an embedded section")
}

fn raw_word(term: Term) -> u64 {
    term.tagged_word()
}

/// The loaded module instance (`struct erl_module_instance` with its code header) of x86
/// code: the executable region and the code header in it.
// Port of erts/emulator/beam/module.h (erl_module_instance: code_hdr, code_length,
// executable_region, writable_region, catches), OTP-29.1.1.
pub(crate) struct CompiledVersion {
    /// `executable_region` / `writable_region`.
    memory: Mutex<CodeMemory>,
    code_start: usize,
    code_end: usize,
    /// `beamasm_get_code(ba, entry->label)` of every export.
    export_addresses: Vec<(Mfa, usize)>,
    /// `stp->lambda_literals` until the finalizer fills the entry words.
    lambda_literals: Vec<Option<u64>>,
    /// `inst_p->code_hdr`: executable address of the module's `BeamCodeHeader`.
    code_hdr: usize,
}

/// Sets or clears `ERTS_ASM_BP_FLAG_BP` on the functions with code info `ci` of module
/// `module_id`.
// Port of erts/emulator/beam/beam_bp.c (erts_install_breakpoints, uninstall_breakpoint:
// erts_asm_bp_set_flag / erts_asm_bp_unset_flag with ERTS_ASM_BP_FLAG_BP), OTP-29.1.1.
pub(crate) fn patch_native_breakpoints(version: &CompiledVersion, wanted: &[(usize, bool)]) {
    if wanted.is_empty() {
        return;
    }
    for &(ci, enabled) in wanted {
        if !version.contains_code(ci) {
            continue;
        }
        if enabled {
            version.erts_asm_bp_set_flag(ci, ERTS_ASM_BP_FLAG_BP);
        } else {
            version.erts_asm_bp_unset_flag(ci, ERTS_ASM_BP_FLAG_BP);
        }
    }
}

impl CompiledVersion {
    fn with_memory<R>(&self, f: impl FnOnce(&mut CodeMemory) -> R) -> R {
        f(&mut self.memory.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn read_byte(&self, address: usize) -> u8 {
        let mut byte = [0];
        self.with_memory(|memory| memory.read(address - self.code_start, &mut byte))
            .expect("address inside the module's code");
        byte[0]
    }

    /// Reads and patches each code site, as `line_breakpoint_finisher` does per location.
    // Port of erts/emulator/beam/erl_debugger.c (line_breakpoint_finisher), OTP-29.1.1.
    pub(crate) fn set_line_breakpoint(&self, line: u32, enabled: bool) {
        let mut index = 0;
        while let Some(address) =
            crate::beam_ranges::erts_find_next_code_for_line(self.code_hdr, line, &mut index)
        {
            if self.is_line_breakpoint_site(address)
                && (self.read_byte(address + 1) == 0x01) != enabled
            {
                self.erts_asm_bp_toggle(address, enabled);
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
        self.with_memory(|memory| is_line_breakpoint_trampoline(memory, address - self.code_start))
    }

    /// `erts_asm_bp_enable` / `erts_asm_bp_disable`: retargets the short jump at `address`
    /// (`jmp short .next; nop; .enabled: call breakpoint_handler; .next:`).
    // Port of erts/emulator/beam/jit/beam_asm.h:185-225 (x86_64 branch), OTP-29.1.1.
    fn erts_asm_bp_toggle(&self, address: usize, enable: bool) {
        let (from, to) = if enable { (0x06, 0x01) } else { (0x01, 0x06) };
        debug_assert_eq!(self.read_byte(address), 0xEB);
        debug_assert_eq!(self.read_byte(address + 1), from);
        self.with_memory(|memory| memory.write(address + 1 - self.code_start, &[to]))
            .expect("breakpoint site inside the module's code");
    }

    // Port of erts/emulator/beam/jit/beam_asm.h:227-242 (erts_asm_bp_set_flag), OTP-29.1.1.
    pub(crate) fn erts_asm_bp_set_flag(&self, ci: usize, flag: u8) {
        let at = ci + BREAKPOINT_FLAG_OFFSET;
        let current = self.read_byte(at);
        if current == 0 {
            self.erts_asm_bp_toggle(ci + std::mem::size_of::<ErtsCodeInfo>(), true);
        }
        self.with_memory(|memory| memory.write(at - self.code_start, &[current | flag]))
            .expect("code info inside the module's code");
    }

    // Port of erts/emulator/beam/jit/beam_asm.h:244-262 (erts_asm_bp_unset_flag), OTP-29.1.1.
    pub(crate) fn erts_asm_bp_unset_flag(&self, ci: usize, flag: u8) {
        let at = ci + BREAKPOINT_FLAG_OFFSET;
        let current = self.read_byte(at);
        if current == 0 {
            return;
        }
        let next = current & !flag;
        self.with_memory(|memory| memory.write(at - self.code_start, &[next]))
            .expect("code info inside the module's code");
        if next == 0 {
            self.erts_asm_bp_toggle(ci + std::mem::size_of::<ErtsCodeInfo>(), false);
        }
    }

    /// Address of the code entry for this version's `-on_load` function.
    // Port of erts/emulator/beam/jit/x86/instr_bif.cpp:1136 (get_on_load_address), OTP-29.1.1.
    pub(crate) fn on_load_address(&self) -> Option<usize> {
        // `erts_codeinfo_to_code(code_hdr->on_load)`.
        let ci = crate::code_ix::raw::code_header_on_load(self.code_hdr);
        (ci != 0).then(|| ci + std::mem::size_of::<ErtsCodeInfo>())
    }

    /// Copies `call_nif` code over the function whose `ErtsCodeInfo` is at `ci`, from
    /// `prologue` bytes into its code on.
    // Port of erts/emulator/beam/erl_nif.c:5149-5160 (load_nif_1st_finisher: sys_memcpy behind
    // BEAM_ASM_FUNC_PROLOGUE_SIZE), OTP-29.1.1.
    pub(crate) fn copy_call_nif(&self, ci: usize, code: &[u8], prologue: usize) {
        let code_rw = ci + std::mem::size_of::<ErtsCodeInfo>() - self.code_start;
        self.with_memory(|memory| memory.write(code_rw + prologue, &code[prologue..]))
            .expect("function body inside the module's code");
    }

    /// `ci_rw->gen_bp = value` through the writable alias of the code.
    // Port of erts/emulator/beam/beam_bp.c (erts_writable_code_ptr + `ci_rw->gen_bp`),
    // OTP-29.1.1.
    pub(crate) fn write_gen_bp(&self, ci: usize, value: usize) {
        let at = ci + std::mem::offset_of!(ErtsCodeInfo, gen_bp);
        self.with_memory(|memory| memory.write(at - self.code_start, &value.to_ne_bytes()))
            .expect("code info inside the module's code");
    }

    /// Whether `address` lies in this version's code.
    pub(crate) fn contains_code(&self, address: usize) -> bool {
        (self.code_start..self.code_end).contains(&address)
    }

    /// `code_hdr->functions[index]`: the `ErtsCodeInfo` of the function with number `index`.
    // Port of erts/emulator/beam/beam_code.h (BeamCodeHeader.functions), OTP-29.1.1.
    pub(crate) fn function(&self, index: usize) -> Option<usize> {
        let functions = crate::code_ix::raw::code_header_functions(self.code_hdr);
        functions[..functions.len() - 1].get(index).copied()
    }

    /// `inst_p->code_hdr`, used by callers that search `code_hdr->functions`.
    // Port of erts/emulator/beam/module.h (erl_module_instance.code_hdr), OTP-29.1.1.
    pub(crate) fn code_header(&self) -> usize {
        self.code_hdr
    }

    /// `beam_load_finalize_code`: ranges, catches, exports, imports and lambdas, patched
    /// through `stp->ba`.
    // Port of erts/emulator/beam/jit/asm_load.c:1135-1235 (beam_load_finalize_code), OTP-29.1.1.
    pub(crate) fn install(
        &mut self,
        staging: &crate::code_ix::Staging,
        beam: &BeamFile,
        ba: &BeamModuleAssembler,
        deferred: bool,
    ) -> u32 {
        // erts_update_ranges.
        crate::native_bridge::register_native_module(staging, self.code_hdr, self.code_end);
        let catches = self
            .with_memory(|rw| arinsal_beamjit::beamasm_patch_catches(ba, rw))
            .expect("catch sites are in the prepared code");
        crate::export::finish_loading(staging, beam, &self.export_addresses, deferred, |imports| {
            self.with_memory(|rw| {
                for (index, import) in imports.iter().enumerate() {
                    let import = std::ptr::from_ref(*import) as usize;
                    arinsal_beamjit::beamasm_patch_import(ba, rw, index as u32, import)
                        .expect("import slot is inside the module's code");
                }
            });
        });
        let literals = std::mem::take(&mut self.lambda_literals);
        let code_ix = staging.ix();
        self.with_memory(|rw| {
            for (index, (lambda, literal)) in
                beam.lambdas.entries().iter().zip(literals).enumerate()
            {
                let index = index as u32;
                let entry = put_lambda(beam.module_atom(), beam.checksum, index, lambda);
                if let Some(literal) = literal {
                    raw::bind_lambda_literal(literal, entry);
                }
                let target = arinsal_beamjit::beamasm_get_lambda(ba, index)
                    .expect("prepared lambda trampoline");
                entry.set_fun_code(code_ix, target);
                arinsal_beamjit::beamasm_patch_lambda(
                    ba,
                    rw,
                    index,
                    std::ptr::from_ref(entry) as usize,
                )
                .expect("lambda patch sites are in the prepared code");
            }
        });
        catches
    }

    /// Removes the version's code range.
    // Port of erts/emulator/beam/beam_bif_load.c:2269-2341 (purge complete:
    // beam_catches_delmod, erts_queue_release_literals), OTP-29.1.1.
    pub(crate) fn unpublish(&self) {
        crate::native_bridge::unregister_native_module(self.code_hdr);
    }

    /// The half-open address range of this version's code.
    pub(crate) fn code_range(&self) -> (usize, usize) {
        (self.code_start, self.code_end)
    }

    /// `modp->curr.code_hdr != NULL`.
    pub(crate) fn has_code_hdr(&self) -> bool {
        self.code_hdr != 0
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
        let functions = self.code_hdr + core::mem::offset_of!(BeamCodeHeader, functions);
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
        crate::code_ix::raw::code_header_coverage_byte(self.code_hdr, index)
    }

    /// `hdr->coverage` as a word table (`ERTS_COV_FUNCTION_COUNTERS` / `ERTS_COV_LINE_COUNTERS`).
    pub(crate) fn coverage_word(&self, index: usize) -> u64 {
        crate::code_ix::raw::code_header_coverage_word(self.code_hdr, index)
    }

    /// `hdr->line_coverage_valid[index]`.
    pub(crate) fn line_coverage_valid(&self, index: usize) -> bool {
        crate::code_ix::raw::code_header_line_coverage_valid(self.code_hdr, index)
    }

    /// `lt->loc_tab[index]` (`MAKE_LOCATION`).
    pub(crate) fn line_location(&self, index: usize) -> u32 {
        let line_table = crate::code_ix::raw::code_header_line_table(self.code_hdr);
        crate::code_ix::raw::line_tab_loc(line_table, index)
    }

    /// `hdr->loc_index_to_cover_id[index]`.
    pub(crate) fn loc_index_to_cover_id(&self, index: usize) -> u32 {
        crate::code_ix::raw::code_header_loc_index_to_cover_id(self.code_hdr, index)
    }

    /// Line-instruction index range of function `index` (`func_tab[i] - func_tab[0]`).
    // Port of erts/emulator/beam/erl_bif_coverage.c:238-239, OTP-29.1.1.
    pub(crate) fn coverage_func_range(&self, index: usize) -> (usize, usize) {
        let line_table = crate::code_ix::raw::code_header_line_table(self.code_hdr);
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
            crate::code_ix::raw::code_header_coverage(self.code_hdr),
            bytes,
        );
        true
    }

    fn read_hdr_u64(&self, field_offset: usize) -> u64 {
        self.read_u64(self.code_hdr + field_offset)
    }

    fn read_usize(&self, address: usize) -> usize {
        self.read_u64(address) as usize
    }

    fn read_u64(&self, address: usize) -> u64 {
        let mut bytes = [0u8; 8];
        self.with_memory(|memory| memory.read(address - self.code_start, &mut bytes))
            .expect("address inside the module's code");
        u64::from_le_bytes(bytes)
    }
}

/// `beamasm_is_line_breakpoint_trampoline`: the code at `offset` is a disabled or enabled
/// line-breakpoint trampoline.
// Port of erts/emulator/beam/jit/x86/beam_asm_module.cpp:343-398
// (is_line_breakpoint_trampoline), OTP-29.1.1.
fn is_line_breakpoint_trampoline(memory: &CodeMemory, offset: usize) -> bool {
    use arinsal_beamasm::beam_asm_global::GlobalLabels;
    let mut code = [0u8; 8];
    if memory.read(offset, &mut code).is_err()
        || code[0] != 0xEB
        || !matches!(code[1], 0x01 | 0x06)
        || code[2] != 0x90
        || code[3] != 0xE8
    {
        return false;
    }
    let call_offset = i32::from_le_bytes([code[4], code[5], code[6], code[7]]) as isize;
    let code_start = memory.as_ptr() as usize;
    let target = (code_start + offset + 8).wrapping_add_signed(call_offset);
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
    let Some(thunk_offset) = target.checked_sub(code_start) else {
        return false;
    };
    let mut thunk = [0u8; 6];
    if memory.read(thunk_offset, &mut thunk).is_err() || thunk[..2] != [0x40, 0xE9] {
        return false;
    }
    let jump_offset = i32::from_le_bytes([thunk[2], thunk[3], thunk[4], thunk[5]]) as isize;
    target.wrapping_add_signed(6 + jump_offset) == expected_target
}

/// Loads `beam` with the x86 module assembler: `load_code` with `stp->ba`, then
/// `beam_load_finish_emit` (`beamasm_codegen`, the literal and string patches). The
/// rest of the patches wait for `beam_load_finalize_code` ([`CompiledVersion::install`]).
// Port of erts/emulator/beam/beam_load.c (erts_prepare_loading, load_code) and
// erts/emulator/beam/jit/asm_load.c:972-1132 (beam_load_finish_emit), OTP-29.1.1.
pub(crate) fn compile(
    state: &mut arinsal_beamops::LoaderState,
    input: &[u8],
    line_breakpoints: bool,
) -> Result<Arc<CompiledVersion>, arinsal_beamjit::CompileError> {
    let module_name = global_atoms()
        .text(state.beam.module_atom())
        .unwrap_or_default();
    let fail =
        |error: String| arinsal_beamjit::CompileError::Assemble(format!("{module_name}: {error}"));
    let bif_imports = arinsal_beamjit::bif_imports(&state.beam);
    if let Err(error) = state.beam_load_prepare_emit(
        &bif_imports,
        line_breakpoints,
        crate::erl_init::erts_coverage_mode(),
    ) {
        return Err(fail(error.to_string()));
    }
    let asm_dump = arinsal_beamops::ERTS_JIT_ASM_DUMP.load(std::sync::atomic::Ordering::Relaxed);
    let asm_path = asm_dump.then(|| format!("{module_name}.asm"));
    if let Err(error) = arinsal_beamjit::beam_load_prepare_emit(
        crate::beam_jit_main::bga(),
        state,
        asm_path.as_deref(),
    ) {
        return Err(fail(error.to_string()));
    }
    arinsal_beamjit::load_code(state, input)?;
    let lambda_literals: Vec<Option<i64>> = state.lambda_literals().collect();
    let beam = &state.beam;
    // Port of erts/emulator/beam/jit/asm_load.c:947-973 (beamasm_embed_bss "line"): before the
    // string table and chunks, so the table of pointers starts on a word boundary.
    // `stp->line_instr` is allocated for a module with line items.
    let has_line_table = !beam.lines.items().is_empty();
    let line_size = has_line_table.then(|| super::line_table_size(state));
    // Port of erts/emulator/beam/jit/asm_load.c:975-984: the room of the debug table.
    let debug_size = (beam.debug.item_count() > 0).then(|| super::debug_table_size(state));
    let (strings, attributes, compile_info, checksum) = (
        beam.strings.slice(input),
        beam.attributes.slice(input),
        beam.compile_info.slice(input),
        beam.checksum,
    );
    let ba = arinsal_beamjit::beamasm_ba_mut(state).expect("stp->ba of beam_load_prepare_emit");
    for (label, size) in [("line", line_size), ("debug", debug_size)] {
        if let Some(size) = size
            && let Err(error) = ba.embed_bss(label, size)
        {
            return Err(fail(error.to_string()));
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
        if let Err(error) = ba.embed_rodata(label, bytes) {
            return Err(fail(error.to_string()));
        }
    }
    // Transfer ownership of the coverage tables to the prepared code.
    state.transfer_coverage();
    let load_hdr = *state
        .load_hdr()
        .expect("load_hdr of beam_load_prepare_emit");
    // Move the code to its final location.
    let ba = arinsal_beamjit::beamasm_ba_mut(state).expect("stp->ba of beam_load_prepare_emit");
    let (mut memory, code_hdr) = match arinsal_beamjit::beamasm_codegen(ba, &load_hdr) {
        Ok(generated) => generated,
        Err(error) => {
            return Err(fail(error.to_string()));
        }
    };
    let code_start = arinsal_beamjit::beamasm_get_base(ba).expect("codegen placed the module");
    let code_end = code_start + arinsal_beamjit::beamasm_get_offset(ba);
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
    let lambda_literals = lambda_literals
        .into_iter()
        .map(|index| index.map(|index| raw_word(arinsal_beam::beamfile_get_literal(beam, index))))
        .collect();
    // The writable view `beamasm_codegen` hands back with the executable one.
    let span = memory.capacity();
    let mut rw = super::raw::ModuleRw::new(
        memory.writable(0, span).expect("the span itself"),
        code_start,
    );
    // Port of erts/emulator/beam/jit/asm_load.c:1072-1074
    // (`code_hdr_rw->line_table = finish_line_table`).
    let line_table = if has_line_table {
        let line_tab_ro = rodata(ba, "line");
        super::finish_line_table(
            &mut rw,
            line_tab_ro,
            state,
            code_start,
            code_end - code_start,
        )
    } else {
        0
    };
    // Port of erts/emulator/beam/jit/asm_load.c:1076-1078
    // (`code_hdr_rw->debug = finish_debug_table`).
    let debug = if debug_size.is_some() {
        let debug_tab_ro = rodata(ba, "debug");
        super::finish_debug_table(&mut rw, debug_tab_ro, state)
    } else {
        0
    };
    // Port of erts/emulator/beam/jit/asm_load.c:1081-1117: the chunk pointers and sizes of the
    // code header after codegen.
    let mut header_words = vec![
        (
            core::mem::offset_of!(BeamCodeHeader, literal_area),
            literal_area_ptr as u64,
        ),
        (
            core::mem::offset_of!(BeamCodeHeader, line_table),
            line_table as u64,
        ),
        (core::mem::offset_of!(BeamCodeHeader, debug), debug as u64),
    ];
    if !attributes.is_empty() {
        let Ok(size_on_heap) = arinsal_etf::decode_ext_size(attributes) else {
            return Err(fail(
                "bad external term representation of module attributes".to_owned(),
            ));
        };
        header_words.extend([
            (
                core::mem::offset_of!(BeamCodeHeader, attr_ptr),
                rodata(ba, "attr") as u64,
            ),
            (
                core::mem::offset_of!(BeamCodeHeader, attr_size),
                attributes.len() as u64,
            ),
            (
                core::mem::offset_of!(BeamCodeHeader, attr_size_on_heap),
                size_on_heap as u64,
            ),
        ]);
    }
    if !compile_info.is_empty() {
        let Ok(size_on_heap) = arinsal_etf::decode_ext_size(compile_info) else {
            return Err(fail(
                "bad external term representation of compilation information".to_owned(),
            ));
        };
        header_words.extend([
            (
                core::mem::offset_of!(BeamCodeHeader, compile_ptr),
                rodata(ba, "compile") as u64,
            ),
            (
                core::mem::offset_of!(BeamCodeHeader, compile_size),
                compile_info.len() as u64,
            ),
            (
                core::mem::offset_of!(BeamCodeHeader, compile_size_on_heap),
                size_on_heap as u64,
            ),
        ]);
    }
    header_words.push((
        core::mem::offset_of!(BeamCodeHeader, md5_ptr),
        rodata(ba, "md5") as u64,
    ));
    for (field_offset, word) in header_words {
        rw.put(code_hdr + field_offset, word);
    }
    // Patch all instructions that refer to the string table.
    if beam.strings.size > 0 {
        let string_table = rodata(ba, "str");
        arinsal_beamjit::beamasm_patch_strings(ba, &mut memory, string_table)
            .map_err(|error| fail(format!("string table: {error:?}")))?;
    }
    // Port of erts/emulator/beam/jit/asm_load.c:1177-1195 (exports: beamasm_get_code of each
    // export label). A BIF export is no exception: its body is `call_bif_mfa` (ops.tab
    // is_mfa_bif), so the export enters the module code like any other.
    let mut export_addresses = Vec::with_capacity(beam.exports.count());
    for export in beam.exports.entries() {
        let atom = export
            .function
            .as_atom()
            .expect("beamfile_read checked ExpT");
        export_addresses.push((
            (beam.module_atom(), atom, export.arity as u32),
            arinsal_beamjit::beamasm_get_code(ba, export.label as u32)
                .expect("an export label is defined"),
        ));
    }
    let version = Arc::new(CompiledVersion {
        memory: Mutex::new(memory),
        code_start,
        code_end,
        export_addresses,
        lambda_literals,
        code_hdr,
    });
    Ok(version)
}
