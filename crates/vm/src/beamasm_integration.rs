//! Loading and registration for the BeamAsm compiler: the shared helpers every backend uses
//! alongside the global code pointers in [`crate::beam_jit_main`].
//! Port of erts/emulator/beam/jit/asm_load.c, OTP-29.1.1.

use arinsal_beamasm::common::beam_code::BeamCodeHeader;
use arinsal_beamjit as jit;
use arinsal_beamops::{LoadCodeError, LoaderState};
use std::mem::offset_of;

#[cfg(test)]
mod export_entry_tests {
    use arinsal_term::global_atoms;

    #[test]
    fn export_object_has_its_shared_lambda_before_publication() {
        crate::boot::test_init_atoms();
        crate::erl_fun::erts_init_fun_table();
        crate::export::init_export_table();
        arinsal_term::erts_record_init_table();
        crate::beam_jit_main::beamasm_init();
        let module = global_atoms()
            .intern("export_lambda_creation_test")
            .unwrap();
        let function = global_atoms().intern("target").unwrap();
        let export = crate::export::erts_export_get_or_make_stub(module, function, 1);

        let lambda = export.lambda.load(std::sync::atomic::Ordering::Acquire);
        assert!(lambda != 0);
    }
}

/// Export descriptor returned by the native line-breakpoint prepare helper.
// Port of erts/emulator/beam/beam_bp.c:1828-1830
// (erts_line_breakpoint_hit__prepare_call), OTP-29.1.1.
pub(crate) fn line_breakpoint_export() -> Option<&'static arinsal_term::ExportEntry> {
    let mfa = crate::export::export_template((
        arinsal_term::atoms::ERTS_INTERNAL,
        arinsal_term::atoms::BREAKPOINT,
        4,
    ));
    crate::export::find_function(&mfa, crate::code_ix::erts_active_code_ix())
}

/// Inserts or fetches the global `ErlFunEntry` for one lambda during `beam_load_finalize_code`.
// Port of erts/emulator/beam/erl_fun.c:270-296 (erts_fun_entry_put), OTP-29.1.1.
fn put_lambda(
    module: arinsal_term::Atom,
    uniq: [u8; 16],
    index: u32,
    lambda: &arinsal_beam::BeamFileLambdaEntry,
) -> &'static arinsal_term::FunEntry {
    crate::erl_fun::table().upsert(&arinsal_term::FunEntry {
        dispatch_target: Default::default(),
        pend_purge_address: Default::default(),
        module,
        arity: (lambda.arity - lambda.num_free) as u8,
        index: lambda.index as u32,
        uniq,
        old_uniq: lambda.old_uniq as u32,
        old_index: index,
    })
}

mod raw;
pub(crate) use raw::beamasm_purge_module;
pub(crate) use raw::read_code;

impl crate::module::ModuleInstance {
    /// Registers the code range and patches the unsealed code through `stp->writable_region`.
    // Port of erts/emulator/beam/jit/asm_load.c:1172-1244 (beam_load_finalize_code), OTP-29.1.1.
    pub(crate) fn install(
        &self,
        staging: &crate::code_ix::Staging,
        stp: &LoaderState,
        deferred: bool,
    ) {
        let beam = &stp.beam;
        let ba = jit::beamasm_ba(stp).expect("stp->ba of beam_load_finish_emit");
        crate::beam_ranges::erts_update_ranges(staging, self.code_hdr(), self.code_length());
        raw::with_writable_region(stp, self.code_length(), |rw| {
            self.set_catches(jit::beamasm_patch_catches(ba, rw));
            let ix = staging.ix();
            let module = beam.module_atom();
            for entry in beam.exports.entries() {
                let address = jit::beamasm_get_code(ba, entry.label as u32);
                let function = entry
                    .function
                    .as_atom()
                    .expect("beamfile_read checked ExpT");
                let ep = crate::export::erts_export_put((module, function, entry.arity as u32));
                if deferred {
                    // Keep the current exports callable while on_load runs.
                    ep.set_trampoline_address(address);
                } else {
                    ep.set_address(ix, address);
                }
            }
            // A module may remote-call itself, so patch imports after exporting functions.
            for (i, entry) in beam.imports.entries().iter().enumerate() {
                let import = crate::export::erts_export_put((
                    entry.module.as_atom().expect("import module atom"),
                    entry.function.as_atom().expect("import function atom"),
                    entry.arity as u32,
                ));
                jit::beamasm_patch_import(ba, rw, i as u32, std::ptr::from_ref(import) as usize);
            }
            for (index, (lambda, literal)) in beam
                .lambdas
                .entries()
                .iter()
                .zip(stp.lambda_literals())
                .enumerate()
            {
                let index = index as u32;
                let entry = put_lambda(module, beam.checksum, index, lambda);
                if let Some(literal) = literal {
                    let literal = arinsal_beam::beamfile_get_literal(beam, literal);
                    raw::bind_lambda_literal(literal.tagged_word(), entry);
                }
                entry.set_fun_code(ix, jit::beamasm_get_lambda(ba, index));
                jit::beamasm_patch_lambda(ba, rw, index, std::ptr::from_ref(entry) as usize);
            }
        });
    }

    /// `code_hdr_rw->on_load = NULL` through the writable view of the unsealed instance, once
    /// its on_load function has run.
    // Port of erts/emulator/beam/beam_bif_load.c:902-911 (erts_internal_finish_after_on_load_2),
    // OTP-29.1.1.
    pub(crate) fn clear_on_load(&self) {
        let at = self.code_hdr()
            + std::mem::offset_of!(arinsal_beamasm::common::beam_code::BeamCodeHeader, on_load);
        raw::erts_write_code_data(self, at, 0usize.to_ne_bytes());
    }
}

pub(crate) mod tier2;

#[cfg(target_arch = "x86_64")]
mod x86;

#[cfg(target_arch = "aarch64")]
mod arm;
#[cfg(target_arch = "aarch64")]
pub(crate) use arm::*;

/// Emit the loaded module with the baseline assembler.
// Port of erts/emulator/beam/beam_load.c (load_code) and jit/asm_load.c
// (beam_load_prepare_emit, beam_load_finish_emit), OTP-29.1.1.
pub(crate) fn compile(
    state: &mut LoaderState,
    input: &[u8],
    line_breakpoints: bool,
    coverage_mode: arinsal_beamops::CoverageMode,
) -> Result<(), LoadCodeError> {
    #[cfg(target_arch = "x86_64")]
    let ga = crate::beam_jit_main::bga();
    #[cfg(target_arch = "aarch64")]
    let ga = bga();
    let asm_dump = arinsal_beamops::ERTS_JIT_ASM_DUMP.load(std::sync::atomic::Ordering::Relaxed);
    let asm_path = asm_dump.then(|| {
        let atoms = arinsal_term::global_atoms();
        format!("{}.asm", atoms.text(state.beam.module_atom()))
    });
    jit::beam_load_prepare_emit(
        ga,
        state,
        asm_path.as_deref(),
        line_breakpoints,
        coverage_mode,
    )?;
    jit::load_code(state, input)?;
    beam_load_finish_emit(state, input)
}

/// The module's map site table pointer after its flattened code and data.
pub(crate) const LINEAR_SITES_TRAILER_BYTES: usize = size_of::<u64>();

/// Moves the code into its final region and finishes the prepared code header.
// Port of erts/emulator/beam/jit/asm_load.c:947-1138 (beam_load_finish_emit), OTP-29.1.1.
fn beam_load_finish_emit(stp: &mut LoaderState, input: &[u8]) -> Result<(), LoadCodeError> {
    let beam = &stp.beam;
    let line_size = (!beam.lines.items().is_empty()).then(|| line_table_size(stp));
    let debug_size = (beam.debug.item_count() > 0).then(|| debug_table_size(stp));
    let strings = beam.strings.slice(input);
    let attributes = beam.attributes.slice(input);
    let compile_info = beam.compile_info.slice(input);
    let checksum = beam.checksum;
    let ba = jit::beamasm_ba_mut(stp).expect("stp->ba of beam_load_prepare_emit");
    // Beyond erts: the threading-site table, its count and a pair of words per site, first,
    // where the section starts word-aligned.
    let sites = jit::beamasm_linear_site_count(ba);
    let sites_size = (sites > 0).then_some(8 + 16 * sites);
    for (label, size) in [
        ("linear", sites_size),
        ("line", line_size),
        ("debug", debug_size),
    ] {
        if let Some(size) = size {
            ba.embed_bss(label, size);
        }
    }
    for (label, bytes) in [
        ("str", strings),
        ("attr", attributes),
        ("compile", compile_info),
        ("md5", checksum.as_slice()),
    ] {
        ba.embed_rodata(label, bytes);
    }
    stp.transfer_coverage();
    let load_hdr = *stp.load_hdr().expect("load_hdr of beam_load_prepare_emit");
    let ba = jit::beamasm_ba_mut(stp).expect("stp->ba of beam_load_prepare_emit");
    let (executable, writable, code_hdr) = jit::beamasm_codegen(ba, &load_hdr);
    stp.executable_region = executable.cast();
    stp.writable_region = writable;
    stp.code_hdr = code_hdr as *const u8;
    let ba = jit::beamasm_ba(stp).expect("stp->ba of beam_load_prepare_emit");
    let on_load = jit::beamasm_get_on_load(ba);
    let module_base = jit::beamasm_get_base(ba);
    let module_size = jit::beamasm_get_offset(ba);
    let (_, code_size) = jit::beamasm_get_header(ba);
    stp.on_load = on_load.map_or(std::ptr::null(), |ci| ci as *const u8);
    stp.loaded_size = module_size as u32;

    let area = arinsal_beam::beamfile_move_literals(&mut stp.beam);
    let area_ptr = area.as_ptr();
    stp.set_literal_area(area);
    let ba = jit::beamasm_ba(stp).expect("stp->ba of beam_load_prepare_emit");
    let beam = &stp.beam;
    let statics = 0..beam.static_literals.count() as i64;
    let dynamics = (0..beam.dynamic_literals.count() as i64).map(|i| !i);
    let rodata = |label| jit::beamasm_get_rodata(ba, label);
    // Both code generators allocate code_size + 16 in BeamAssemblerCommon::codegen.
    // Use its first extra word for the map site pointer and keep the standard code header.
    let result = raw::with_writable_region(stp, code_size + LINEAR_SITES_TRAILER_BYTES, |rw| {
        for index in statics.chain(dynamics) {
            let literal = arinsal_beam::beamfile_get_literal(beam, index);
            jit::beamasm_patch_literal(ba, rw, index, literal.tagged_word());
        }
        let mut header_rw = raw::ModuleRw::new(rw, module_base);
        header_rw.put(
            code_hdr + offset_of!(BeamCodeHeader, literal_area),
            area_ptr as u64,
        );
        let line = if line_size.is_some() {
            finish_line_table(
                &mut header_rw,
                rodata("line"),
                stp,
                module_base,
                module_size,
            )
        } else {
            0
        };
        header_rw.put(
            code_hdr + offset_of!(BeamCodeHeader, line_table),
            line as u64,
        );
        let debug = if debug_size.is_some() {
            finish_debug_table(&mut header_rw, rodata("debug"), stp)
        } else {
            0
        };
        header_rw.put(code_hdr + offset_of!(BeamCodeHeader, debug), debug as u64);
        let linear = if sites_size.is_some() {
            finish_linear_sites(
                &mut header_rw,
                rodata("linear"),
                jit::beamasm_linear_sites(ba),
            )
        } else {
            0
        };
        header_rw.put(module_base + code_size, linear as u64);
        if !attributes.is_empty() {
            header_rw.put(
                code_hdr + offset_of!(BeamCodeHeader, attr_ptr),
                rodata("attr") as u64,
            );
            header_rw.put(
                code_hdr + offset_of!(BeamCodeHeader, attr_size),
                attributes.len() as u64,
            );
            let (size, _) = arinsal_external::external_dec_size::erts_decode_ext_size(attributes)
                .ok_or_else(|| {
                stp.beam_load_error(
                    1088,
                    "bad external term representation of module attributes",
                )
            })?;
            header_rw.put(
                code_hdr + offset_of!(BeamCodeHeader, attr_size_on_heap),
                size as u64,
            );
        }
        if !compile_info.is_empty() {
            header_rw.put(
                code_hdr + offset_of!(BeamCodeHeader, compile_ptr),
                rodata("compile") as u64,
            );
            header_rw.put(
                code_hdr + offset_of!(BeamCodeHeader, compile_size),
                compile_info.len() as u64,
            );
            let (size, _) = arinsal_external::external_dec_size::erts_decode_ext_size(compile_info)
                .ok_or_else(|| {
                    stp.beam_load_error(
                        1105,
                        "bad external term representation of compilation information",
                    )
                })?;
            header_rw.put(
                code_hdr + offset_of!(BeamCodeHeader, compile_size_on_heap),
                size as u64,
            );
        }
        header_rw.put(
            code_hdr + offset_of!(BeamCodeHeader, md5_ptr),
            rodata("md5") as u64,
        );
        if !strings.is_empty() {
            jit::beamasm_patch_strings(ba, rw, rodata("str"));
        }
        Ok(())
    });
    // Restore execution permissions even when an external term in the module was bad.
    jit::beamasm_seal_module(
        stp.executable_region.cast(),
        stp.writable_region,
        module_size,
    );
    result
}

/// Beyond erts (docs/runtime/maps-in-place-update.md): fills the threading-site table at
/// `table`: the number of sites, then their `(return address,
/// Y slot)` pairs sorted by return address, which [`crate::beam_ranges::erts_linear_site`]
/// searches as `erts_lookup_function_info` searches the function table.
fn finish_linear_sites(
    header_rw: &mut raw::ModuleRw<'_>,
    table: usize,
    mut sites: Vec<(usize, u16)>,
) -> usize {
    debug_assert!(table.is_multiple_of(8), "a word-aligned site table");
    sites.sort_unstable_by_key(|&(ra, _)| ra);
    header_rw.put(table, sites.len() as u64);
    for (index, (ra, slot)) in sites.into_iter().enumerate() {
        header_rw.put(table + 8 + 16 * index, ra as u64);
        header_rw.put(table + 16 + 16 * index, u64::from(slot));
    }
    table
}

/// The size of the `line` BSS `beam_load_finish_emit` embeds: the `BeamCodeLineTab` with its
/// `func_tab`, the location items, the file names and `loc_tab`.
// Port of erts/emulator/beam/jit/asm_load.c:947-973 (beam_load_finish_emit), OTP-29.1.1.
fn line_table_size(stp: &arinsal_beamops::LoaderState) -> usize {
    let beam = &stp.beam;
    let ftab_size = beam.code.function_count as usize;
    let num_instrs = stp.current_li as usize;
    let name_count = beam.lines.names().len();
    let loc_size = beam.lines.location_size as usize;
    arinsal_beamasm::common::beam_code::BEAM_CODE_LINE_TAB_HEADER_BYTES
        + (ftab_size + 1) * 8
        + (num_instrs + 1) * 8
        + name_count * 8
        + (num_instrs + 1) * loc_size
}

/// `MAKE_LOCATION(File, Line)`.
// Port of erts/emulator/beam/beam_code.h:32-39, OTP-29.1.1.
fn make_location(file: u64, line: u64) -> u32 {
    if file < 255 && line < (1 << 24) - 1 {
        ((file << 24) | line) as u32
    } else {
        crate::beam_ranges::LINE_INVALID_LOCATION
    }
}

/// `finish_line_table(stp, module_base, module_size)`: fills the `BeamCodeLineTab` at
/// `line_tab_ro` (the `line` BSS) from `stp->line_instr` and `stp->func_line` through the
/// module's RW view, and returns `line_tab_ro`.
// Port of erts/emulator/beam/jit/asm_load.c:795-889 (finish_line_table), OTP-29.1.1.
fn finish_line_table(
    rw: &mut raw::ModuleRw<'_>,
    line_tab_ro: usize,
    stp: &arinsal_beamops::LoaderState,
    module_base: usize,
    module_size: usize,
) -> usize {
    use arinsal_beamasm::common::beam_code::BEAM_CODE_LINE_TAB_HEADER_BYTES;
    let beam = &stp.beam;
    let ftab_size = beam.code.function_count as usize;
    let num_instrs = stp.current_li as usize;
    let num_names = beam.lines.names().len();
    let loc_size = beam.lines.location_size as usize;
    let func_tab_ro = line_tab_ro + BEAM_CODE_LINE_TAB_HEADER_BYTES;
    let line_items_ro = func_tab_ro + (ftab_size + 1) * 8;
    let fname_base_ro = line_items_ro + (num_instrs + 1) * 8;
    let locp_base_ro = fname_base_ro + num_names * 8;
    // `fname_ptr`, `loc_size` and `loc_tab`, words 0, 1 and 2 of the table.
    rw.put(line_tab_ro, fname_base_ro as u64);
    rw.put(line_tab_ro + 8, loc_size as i32);
    rw.put(line_tab_ro + 16, locp_base_ro as u64);
    debug_assert_eq!(stp.func_line().len(), ftab_size);
    for (i, &li) in stp.func_line().iter().enumerate() {
        let item = line_items_ro + li as usize * 8;
        rw.put(func_tab_ro + i * 8, item as u64);
    }
    let end = line_items_ro + num_instrs * 8;
    rw.put(func_tab_ro + ftab_size * 8, end as u64);
    let line_instr = stp.line_instr();
    for (i, instr) in line_instr.iter().enumerate() {
        let address = module_base + instr.pos as usize;
        rw.put(line_items_ro + i * 8, address as u64);
    }
    let end = module_base + module_size;
    rw.put(line_items_ro + num_instrs * 8, end as u64);
    for (i, &name) in beam.lines.names().iter().enumerate() {
        let fname = arinsal_beam::beamfile_get_literal(beam, name).tagged_word();
        rw.put(fname_base_ro + i * 8, fname);
    }
    let items = beam.lines.items();
    let locations = line_instr
        .iter()
        .map(|instr| {
            let entry = &items[instr.loc as usize];
            make_location(entry.name_index as u64, entry.location as u64)
        })
        .chain([crate::beam_ranges::LINE_INVALID_LOCATION]);
    for (i, location) in locations.enumerate() {
        if loc_size == 2 {
            rw.put(locp_base_ro + i * 2, location as u16);
        } else {
            rw.put(locp_base_ro + i * 4, location);
        }
    }
    line_tab_ro
}

/// The size of the `debug` BSS `beam_load_finish_emit` embeds: the `BeamDebugTab`, its terms
/// and its items.
// Port of erts/emulator/beam/jit/asm_load.c:975-984 (beam_load_finish_emit), OTP-29.1.1.
fn debug_table_size(stp: &arinsal_beamops::LoaderState) -> usize {
    let debug = &stp.beam.debug;
    std::mem::size_of::<arinsal_beamops::BeamDebugTab>()
        + debug.item_count() * std::mem::size_of::<arinsal_beamops::BeamDebugItem>()
        + debug.term_count() * 8
}

/// `finish_debug_table(stp, module_base, module_size)`: fills the `BeamDebugTab` at
/// `debug_tab_ro` (the `debug` BSS) from `stp->beam.debug`, the literals resolved, through the
/// module's RW view, and returns `debug_tab_ro`.
// Port of erts/emulator/beam/jit/asm_load.c:892-944 (finish_debug_table), OTP-29.1.1.
fn finish_debug_table(
    rw: &mut raw::ModuleRw<'_>,
    debug_tab_ro: usize,
    stp: &arinsal_beamops::LoaderState,
) -> usize {
    let beam = &stp.beam;
    let debug = &beam.debug;
    let (item_count, term_count) = (debug.item_count(), debug.term_count());
    let debug_tab_terms = debug_tab_ro + std::mem::size_of::<arinsal_beamops::BeamDebugTab>();
    let debug_tab_items = debug_tab_terms + term_count * 8;
    rw.put(debug_tab_ro, item_count as u32);
    rw.put(debug_tab_ro + 8, debug_tab_items as u64);
    let (terms, is_literal) = debug.terms();
    for (i, (&term, &literal)) in terms.iter().zip(is_literal).enumerate() {
        let term = if literal != 0 {
            arinsal_beam::beamfile_get_literal(beam, term as i64).tagged_word()
        } else {
            term
        };
        rw.put(debug_tab_terms + i * 8, term);
    }
    for (i, item) in debug.items().iter().enumerate() {
        let first = debug_tab_terms + debug.first_index(item) * 8;
        let at = debug_tab_items + i * std::mem::size_of::<arinsal_beamops::BeamDebugItem>();
        rw.put(at, item.location_index);
        rw.put(at + 4, item.frame_size as i16);
        rw.put(at + 6, item.num_vars as u16);
        rw.put(at + 8, item.num_calls_terms as u32);
        rw.put(at + 16, first as u64);
    }
    debug_tab_ro
}
