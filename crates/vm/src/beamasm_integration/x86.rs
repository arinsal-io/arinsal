//! The x86 side of the VM's BeamAsm load: module assembly, patching, and the
//! module instance it produces.
// Port of erts/emulator/beam/jit/asm_load.c (beam_load_finish_emit, beam_load_finalize_code),
// erts/emulator/beam/jit/beam_jit_main.cpp (beamasm_codegen, beamasm_patch_*) and
// erts/emulator/beam/jit/beam_asm.h (erts_asm_bp_set_flag, erts_asm_bp_unset_flag),
// OTP-29.1.1.

use super::*;
use arinsal_beamasm::beam_asm_module::{BeamCodeHeader, BeamModuleAssembler};
use arinsal_beamasm::common::beam_asm_h::{BREAKPOINT_FLAG_OFFSET, ErtsCodeInfo};
use arinsal_term::{Term, global_atoms};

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

impl crate::module::ModuleInstance {
    /// `*erts_writable_code_ptr(inst, address) = bytes`.
    fn write_code(&self, address: usize, bytes: &[u8]) {
        super::raw::erts_write_code(self, address, bytes);
    }

    fn read_byte(&self, address: usize) -> u8 {
        debug_assert!(self.contains_code(address));
        super::raw::read_code_u8(address)
    }

    /// Reads and patches each code site, as `line_breakpoint_finisher` does per location.
    // Port of erts/emulator/beam/erl_debugger.c (line_breakpoint_finisher), OTP-29.1.1.
    pub(crate) fn set_line_breakpoint(&self, line: u32, enabled: bool) {
        let mut index = 0;
        while let Some(address) =
            crate::beam_ranges::erts_find_next_code_for_line(self.code_hdr(), line, &mut index)
        {
            if self.is_line_breakpoint_site(address)
                && (self.read_byte(address + 1) == 0x01) != enabled
            {
                // erts_install_line_breakpoint / erts_uninstall_line_breakpoint.
                self.erts_unseal_module();
                self.erts_asm_bp_toggle(address, enabled);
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
    fn erts_asm_bp_toggle(&self, address: usize, enable: bool) {
        let (from, to) = if enable { (0x06, 0x01) } else { (0x01, 0x06) };
        debug_assert_eq!(self.read_byte(address), 0xEB);
        debug_assert_eq!(self.read_byte(address + 1), from);
        self.write_code(address + 1, &[to]);
    }

    /// `erts_asm_bp_get_flags(ci_exec)`: the `breakpoint_flag` of the `ErtsCodeInfo` at `ci`.
    // Port of erts/emulator/beam/jit/beam_asm.h:178-183 (erts_asm_bp_get_flags), OTP-29.1.1.
    pub(crate) fn erts_asm_bp_get_flags(&self, ci: usize) -> u8 {
        self.read_byte(ci + BREAKPOINT_FLAG_OFFSET)
    }

    // Port of erts/emulator/beam/jit/beam_asm.h:227-242 (erts_asm_bp_set_flag), OTP-29.1.1.
    pub(crate) fn erts_asm_bp_set_flag(&self, ci: usize, flag: u8) {
        let at = ci + BREAKPOINT_FLAG_OFFSET;
        let current = self.read_byte(at);
        if current == 0 {
            self.erts_asm_bp_toggle(ci + std::mem::size_of::<ErtsCodeInfo>(), true);
        }
        self.write_code(at, &[current | flag]);
    }

    // Port of erts/emulator/beam/jit/beam_asm.h:244-262 (erts_asm_bp_unset_flag), OTP-29.1.1.
    pub(crate) fn erts_asm_bp_unset_flag(&self, ci: usize, flag: u8) {
        let at = ci + BREAKPOINT_FLAG_OFFSET;
        let current = self.read_byte(at);
        if current == 0 {
            return;
        }
        let next = current & !flag;
        self.write_code(at, &[next]);
        if next == 0 {
            self.erts_asm_bp_toggle(ci + std::mem::size_of::<ErtsCodeInfo>(), false);
        }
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
    pub(crate) fn copy_call_nif(&self, ci: usize, code: &[u8], prologue: usize) {
        let code_exec = ci + std::mem::size_of::<ErtsCodeInfo>();
        self.write_code(code_exec + prologue, &code[prologue..]);
    }

    /// `ci_rw->gen_bp = value` through the writable alias of the code.
    // Port of erts/emulator/beam/beam_bp.c (erts_writable_code_ptr + `ci_rw->gen_bp`),
    // OTP-29.1.1.
    pub(crate) fn write_gen_bp(&self, ci: usize, value: usize) {
        let at = ci + std::mem::offset_of!(ErtsCodeInfo, gen_bp);
        self.write_code(at, &value.to_ne_bytes());
    }

    /// `code_hdr->functions[index]`: the `ErtsCodeInfo` of the function with number `index`.
    // Port of erts/emulator/beam/beam_code.h (BeamCodeHeader.functions), OTP-29.1.1.
    pub(crate) fn function(&self, index: usize) -> Option<usize> {
        let functions = crate::code_ix::raw::code_header_functions(self.code_hdr());
        functions[..functions.len() - 1].get(index).copied()
    }

    /// `beam_load_finalize_code`: ranges, catches, exports, imports and lambdas, patched
    /// through `stp->ba`.
    // Port of erts/emulator/beam/jit/asm_load.c:1135-1235 (beam_load_finalize_code), OTP-29.1.1.
    pub(crate) fn install(
        &self,
        staging: &crate::code_ix::Staging,
        stp: &arinsal_beamops::LoaderState,
        deferred: bool,
    ) {
        let beam = &stp.beam;
        let ba = arinsal_beamjit::beamasm_ba(stp).expect("stp->ba of beam_load_finish_emit");
        // erts_update_ranges.
        crate::native_bridge::register_native_module(staging, self.code_hdr(), self.code_range().1);
        // `stp->writable_region`: the span taken back by its executable address to patch it
        // through `beamasm_patch_*`, and given up again below.
        let mut memory = super::raw::code_memory_from_region(self.executable_region());
        let rw = &mut memory;
        let catches = arinsal_beamjit::beamasm_patch_catches(ba, rw)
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
            arinsal_beamjit::beamasm_patch_import(ba, rw, i as u32, import)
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
                rw,
                index,
                std::ptr::from_ref(entry) as usize,
            )
            .expect("lambda patch sites are in the prepared code");
        }
        let _ = memory.into_raw();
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

/// Loads `beam` with the x86 module assembler: `load_code` with `stp->ba`, then
/// `beam_load_finish_emit` (`beamasm_codegen`, the literal and string patches). The
/// rest of the patches wait for `beam_load_finalize_code` ([`ModuleInstance::install`](crate::module::ModuleInstance::install)).
// Port of erts/emulator/beam/beam_load.c (erts_prepare_loading, load_code) and
// erts/emulator/beam/jit/asm_load.c:972-1132 (beam_load_finish_emit), OTP-29.1.1.
pub(crate) fn compile(
    state: &mut arinsal_beamops::LoaderState,
    input: &[u8],
    line_breakpoints: bool,
) -> Result<(), arinsal_beamjit::CompileError> {
    let module_name = global_atoms()
        .text(state.beam.module_atom())
        .unwrap_or_default();
    let fail =
        |error: String| arinsal_beamjit::CompileError::Assemble(format!("{module_name}: {error}"));
    let asm_dump = arinsal_beamops::ERTS_JIT_ASM_DUMP.load(std::sync::atomic::Ordering::Relaxed);
    let asm_path = asm_dump.then(|| format!("{module_name}.asm"));
    arinsal_beamjit::beam_load_prepare_emit(
        crate::beam_jit_main::bga(),
        state,
        asm_path.as_deref(),
        line_breakpoints,
        crate::erl_init::erts_coverage_mode(),
    )
    .map_err(|error| fail(error.to_string()))?;
    arinsal_beamjit::load_code(state, input)?;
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
    let module_size = arinsal_beamjit::beamasm_get_offset(ba);
    let code_end = code_start + module_size;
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
        let Some((size_on_heap, _)) =
            arinsal_external::external_dec_size::erts_decode_ext_size(attributes)
        else {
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
        let Some((size_on_heap, _)) =
            arinsal_external::external_dec_size::erts_decode_ext_size(compile_info)
        else {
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
    // `stp->executable_region` and `stp->writable_region` of `beamasm_codegen`: the loader
    // state owns the span until `beam_load_finalize_code` gives it to the module instance.
    debug_assert_eq!(code_start, memory.as_ptr() as usize);
    let (executable_region, writable_region) = memory.into_raw();
    state.executable_region = executable_region.cast();
    state.writable_region = writable_region;
    Ok(())
}
