//! Loading and registration for the BeamAsm compiler: the shared helpers every backend uses
//! alongside the global code pointers in [`crate::beam_jit_main`].
//! Port of erts/emulator/beam/jit/asm_load.c, OTP-29.1.1.

#[cfg(test)]
mod export_entry_tests {
    use arinsal_term::global_atoms;

    #[test]
    fn export_object_has_its_shared_lambda_before_publication() {
        crate::boot::test_init_atoms();
        crate::export::init_export_table();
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
        pid: arinsal_term::Term::pid(0, 0).expect("initial process pid fits"),
        dispatch: Default::default(),
        dispatch_epoch: Default::default(),
    })
}

mod raw;
pub(crate) use raw::beamasm_purge_module;

impl crate::module::ModuleInstance {
    /// `code_hdr_rw->on_load = NULL` through the writable view of the unsealed instance, once
    /// its on_load function has run.
    // Port of erts/emulator/beam/beam_bif_load.c:902-911 (erts_internal_finish_after_on_load_2),
    // OTP-29.1.1.
    pub(crate) fn clear_on_load(&self) {
        let at = self.code_hdr()
            + std::mem::offset_of!(arinsal_beamasm::common::beam_code::BeamCodeHeader, on_load);
        raw::erts_write_code(self, at, &0usize.to_ne_bytes());
    }
}

#[cfg(target_arch = "x86_64")]
mod x86;
#[cfg(target_arch = "x86_64")]
pub(crate) use x86::*;

#[cfg(target_arch = "aarch64")]
mod arm;
#[cfg(target_arch = "aarch64")]
pub(crate) use arm::*;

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
