//! Module loading and code index management.
//! Port of erts/emulator/beam/beam_load.c, OTP-29.1.1.

use crate::Vm;
use crate::code_ix::erts_active_code_ix;
use crate::module::{erts_put_module, module_table_sz};
use arinsal_beam::BeamFile;
use arinsal_beamops::PLEASE_RECOMPILE;
use arinsal_term::{Term, atoms};
use arinsal_thr_progress::erts_cache_aligned;
use std::sync::atomic::{AtomicUsize, Ordering};

mod raw;
pub(crate) use raw::LoaderState;

/// `erts_alloc_loader_state`: a magic binary holding a zeroed `LoaderState`.
// Port of erts/emulator/beam/beam_load.c:77-96 (erts_alloc_loader_state) and erl_binary.h:416
// (erts_create_magic_binary_x -> erts_make_magic_ref_in_array), OTP-29.1.1.
pub(crate) fn erts_alloc_loader_state() -> arinsal_term::MagicBin {
    let mut refn = [0; 3];
    crate::unique::erts_make_magic_ref_in_array(&mut refn);
    arinsal_term::MagicBin::with_erts_payload_size_and_refn(
        LoaderState::new(),
        std::mem::size_of::<LoaderState>(),
        refn,
    )
}

/// Failure while preparing BEAM code before staging.
pub(crate) enum PrepareLoadingError {
    /// `am_badfile` after the loader reports the cause.
    BadFile,
}

impl PrepareLoadingError {
    /// The reason atom returned by `erts_prepare_loading`.
    pub(crate) fn reason(self) -> Term {
        match self {
            Self::BadFile => Term::atom(atoms::BADFILE),
        }
    }
}

// Port of beam_load.c (erts_total_code_size), OTP-29.1.1.
erts_cache_aligned! {
    static ERTS_TOTAL_CODE_SIZE: AtomicUsize = AtomicUsize::new(0);
}

/// Subtracts the old instance's code length when purge frees it.
pub(crate) fn remove_code_size(length: usize) {
    let total = ERTS_TOTAL_CODE_SIZE.fetch_sub(length, Ordering::Relaxed);
    debug_assert!(total >= length);
}

/// Memory of the code tables as the `allocated_areas` entries report it.
#[derive(Clone, Copy, Default)]
pub(crate) struct CodeTableBytes {
    pub(crate) module_table: u64,
    pub(crate) export_table: u64,
    pub(crate) export_list: u64,
    pub(crate) fun_table: u64,
    pub(crate) fun_list: u64,
    pub(crate) module_refs: u64,
    /// The code of the loaded modules (`erts_total_code_size`).
    pub(crate) loaded_code: u64,
}

/// Sizes reported by the runtime's code tables and loader.
// Port of module.c (module_table_sz), export.c (export_table_sz, export_entries_sz),
// erl_fun.c (erts_fun_table_sz, erts_fun_entries_sz) and beam_load.c (erts_total_code_size).
pub(crate) fn code_table_bytes() -> CodeTableBytes {
    CodeTableBytes {
        module_table: module_table_sz() as u64,
        export_table: crate::export::table().table_bytes() as u64,
        export_list: crate::export::export_entries_sz() as u64,
        fun_table: crate::erl_fun::table().table_bytes() as u64,
        fun_list: crate::erl_fun::erts_fun_entries_sz() as u64,
        module_refs: crate::beam_ranges::erts_ranges_sz() as u64,
        loaded_code: erts_total_code_size(),
    }
}

/// `erts_total_code_size`: the JIT code of the loaded modules and, beyond erts, of the tier-2
/// regions. Both are executable memory the JIT allocates on its own (W^X), outside every
/// allocator, so `erts_memory` adds them to `code` and to `total` (hence `system`) alike.
// Port of erts/emulator/beam/erl_alloc.c (erts_memory: `size.code += erts_total_code_size`,
// `size.total += erts_total_code_size` under BEAMASM), OTP-29.1.1.
fn erts_total_code_size() -> u64 {
    ERTS_TOTAL_CODE_SIZE.load(Ordering::Relaxed) as u64
        + crate::beamasm_integration::tier2::erts_tier2()
            .regions
            .bytes()
}

/// The record definitions of the module: `erts_record_put` of each record of the `Recs`
/// chunk, its definition a literal of the module.
// Port of erts/emulator/beam/jit/asm_load.c:1246-1259 (beam_load_finalize_code), OTP-29.1.1.
fn install_record_definitions(beam: &BeamFile) {
    let module = beam.module_atom();
    for record in beam.record.entries() {
        let name = record
            .name
            .as_atom()
            .expect("record name atom of beamfile_read");
        let def = arinsal_beam::beamfile_get_literal(beam, record.def_literal);
        arinsal_term::put_record_definition(module, name, def);
    }
}

/// The `BeamLoadError0` `erts_prepare_loading` makes of a `beamfile_read` failure.
// Port of erts/emulator/beam/beam_load.c:143-179 (erts_prepare_loading), OTP-29.1.1.
fn beamfile_read_error(
    stp: &arinsal_beamops::LoaderState,
    error: arinsal_beamops::BeamFileReadError,
) -> PrepareLoadingError {
    use arinsal_beamops::BeamFileReadError as E;
    let (line, text) = match error {
        E::CorruptFileHeader => (146, "corrupt file header"),
        E::MissingAtomTable => (148, "missing atom table"),
        E::ObsoleteAtomTable => (150, PLEASE_RECOMPILE),
        E::CorruptAtomTable => (152, "corrupt atom table"),
        E::MissingCodeChunk => (154, "missing code chunk"),
        E::CorruptCodeChunk => (156, "corrupt code chunk"),
        E::MissingExportTable => (158, "missing export table"),
        E::CorruptExportTable => (160, "corrupt export table"),
        E::MissingImportTable => (162, "missing import table"),
        E::CorruptImportTable => (164, "corrupt import table"),
        E::CorruptLambdaTable => (166, "corrupt lambda table"),
        E::CorruptLineTable => (168, "corrupt line table"),
        E::CorruptLiteralTable => (170, "corrupt literal table"),
        E::CorruptLocalsTable => (172, "corrupt locals table"),
        E::CorruptTypeTable => (174, "corrupt type table"),
        E::CorruptDebugTable => (176, "corrupt BEAM debug information table"),
        E::CorruptRecordTable => (178, "corrupt record table"),
    };
    stp.beam_load_report_error(line, text);
    PrepareLoadingError::BadFile
}

// VM load implementation.

impl Vm {
    /// The node's code-loading handle, built once by `erl_init` (erl_init.c) after the global
    /// literals exist: the boot code path is `paths`, the current directory and the release's
    /// `lib/*/ebin`.
    pub(crate) fn erl_init_code() -> Self {
        // erts_code_ix_init runs before the first module is loaded.
        crate::code_ix::erts_code_ix_init();
        // Port of erts/emulator/beam/external.c (erts_late_init_external), OTP-29.1.1.
        arinsal_external::erts_late_init_external(
            crate::erl_time_sup::erts_get_time_offset(),
            crate::erl_time_sup::erts_get_monotonic_time_opt(None) as u32,
        );
        Self {}
    }

    /// Live module instances at the active code index.
    pub fn module_storage_count(&self) -> usize {
        let ix = erts_active_code_ix();
        let _old_code = crate::module::erts_rlock_old_code(ix);
        crate::module::modules(ix)
            .flat_map(|module| [module.curr(), module.old(), module.on_load()])
            .flatten()
            .count()
    }

    /// Module-table length, including entries whose code has been purged.
    pub fn module_table_len(&self) -> usize {
        crate::module::module_code_size(erts_active_code_ix())
    }
}

/// Parses and emits a BEAM module into `stp` before a code index is staged.
// Port of erts/emulator/beam/beam_load.c:125-239 (erts_prepare_loading/load_code) and
// jit/asm_load.c:47-215 (beam_load_prepare_emit/beam_load_finish_emit), OTP-29.1.1.
pub(crate) fn erts_prepare_loading(
    stp: &LoaderState,
    group_leader: Term,
    module: arinsal_term::Atom,
    bytes: &[u8],
) -> Result<(), PrepareLoadingError> {
    stp.set_module(module, group_leader);
    let state = stp.stp_mut();
    let chunks = arinsal_beamops::beamfile_read(bytes, &mut state.beam)
        .map_err(|error| beamfile_read_error(state, error))?;
    let beam = &state.beam;
    if beam.module != Term::atom(module) {
        let mut text = b"module name in object code is ".to_vec();
        text.extend(crate::erl_printf::printf_t(beam.module, -1));
        let text = String::from_utf8_lossy(&text).into_owned();
        state.beam_load_report_error(186, &text);
        return Err(PrepareLoadingError::BadFile);
    }
    let max_opcode = beam.code.max_opcode;
    if max_opcode as usize > arinsal_beamops::MAX_GENERIC_OPCODE {
        let text = format!(
            "This BEAM file was compiled for a later version of the runtime system than the \
             current (Erlang/OTP {}).\n  To fix this, {PLEASE_RECOMPILE}.\n  (Use of opcode \
             {max_opcode}; this emulator supports only up to {}.)",
            env!("ARINSAL_OTP_RELEASE"),
            arinsal_beamops::MAX_GENERIC_OPCODE
        );
        state.beam_load_report_error(190, &text);
        return Err(PrepareLoadingError::BadFile);
    } else if max_opcode < arinsal_beamops::erts_tables::GENOP_SWAP_2 {
        // A file of OTP 22 or earlier: OTP 23 to 29 set the highest opcode to at least `swap`.
        state.beam_load_report_error(
            220,
            "This BEAM file was compiled for an old version of the runtime system.\n  To fix \
             this, please re-compile this module with Erlang/OTP 25 or later.\n",
        );
        return Err(PrepareLoadingError::BadFile);
    }
    let line_breakpoints = crate::trace_bp::line_breakpoints_instrumented();
    let coverage_mode = crate::erl_init::erts_coverage_mode();
    crate::beam_load::load_code(state, bytes, line_breakpoints, coverage_mode)
        .map_err(|_| PrepareLoadingError::BadFile)?;
    // Beyond erts: the optimizing tier keeps the loader's inputs for a replay at tier-up.
    let area = crate::code_ix::raw::code_header_literal_area_range(state.code_hdr as usize);
    let source = arinsal_beamops::capture_tier2_source(&state.beam, &chunks, area);
    state.set_tier2_source(source);
    Ok(())
}

/// Installs the code prepared in `stp` into the open staging code index, then frees what the
/// loader still owns (`beam_load_prepared_free`).
// Port of erts/emulator/beam/beam_load.c:243-332 (erts_finish_loading) and
// jit/asm_load.c:1141-1242 (beam_load_finalize_code), OTP-29.1.1.
pub(crate) fn erts_finish_loading(staging: &crate::code_ix::Staging, stp: &LoaderState) {
    let module_name = stp.module();
    let on_load = stp.has_on_load();
    let ix = staging.ix();
    let module_entry = erts_put_module(module_name);
    if on_load {
        for export in crate::export::exports_of(module_name, ix) {
            crate::export::clear_export_break(export, ix);
            export.set_bif_traced(false);
        }
    } else if module_entry.curr().is_some() {
        crate::export::delete_code(module_name, ix);
        arinsal_term::delete_module_record_definitions(module_name);
        // Beyond erts: the old instance keeps its tier-2 regions until its purge. A region
        // calls other code through exports as the baseline does, so the load unlinks none.
        module_entry.make_current_old();
    }
    beam_load_finalize_code(stp, staging, module_entry, on_load);
    stp.beam_load_prepared_dtor();
}

// Port of erts/emulator/beam/jit/asm_load.c:1135-1275 (beam_load_finalize_code), OTP-29.1.1.
fn beam_load_finalize_code(
    stp: &LoaderState,
    staging: &crate::code_ix::Staging,
    module_entry: &'static crate::module::Module,
    on_load: bool,
) {
    let prepared = stp.stp();
    let ba = arinsal_beamjit::beamasm_ba(prepared).expect("stp->ba of beam_load_finish_emit");
    let (code_hdr, code_size) = arinsal_beamjit::beamasm_get_header(ba);
    let code_size = code_size + crate::beamasm_integration::LINEAR_SITES_TRAILER_BYTES;
    ERTS_TOTAL_CODE_SIZE.fetch_add(code_size, Ordering::Relaxed);
    let inst_p = crate::module::ModuleInstance::new(
        prepared.executable_region as usize,
        prepared.writable_region as usize,
        code_hdr,
        code_size,
    );
    inst_p.erts_unseal_module();
    inst_p.install(staging, prepared, on_load);
    install_record_definitions(&prepared.beam);
    crate::beam_jit_metadata::beamasm_register_metadata(stp.module(), code_hdr, code_size, || {
        arinsal_beamjit::beamasm_get_code_end(ba)
    });
    inst_p.erts_seal_module();
    // Beyond erts: the load wrote every page of the writable alias, a later change writes a few
    // words (docs/runtime/resident-memory.md).
    arinsal_asmjit::discard_writable_alias(
        prepared.executable_region.cast(),
        prepared.writable_region,
        code_size,
    );
    inst_p.set_tier2_source(stp.release_code());
    module_entry.install(inst_p, on_load);
}

#[cfg(test)]
mod purge_free_tests {
    use crate::code_ix::erts_active_code_ix;
    use crate::module::erts_get_module;
    use arinsal_test_child::CommandExt as _;
    use std::process::Command;

    fn beam(source: &str) -> Option<Vec<u8>> {
        let dir = std::env::temp_dir().join(format!("arinsal-purge-free-{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok()?;
        std::fs::write(dir.join("purge_free_mod.erl"), source).ok()?;
        let status = Command::new("erlc")
            .arg("-o")
            .arg(&dir)
            .arg(dir.join("purge_free_mod.erl"))
            .status_polled()
            .ok()?;
        let bytes = status
            .success()
            .then(|| std::fs::read(dir.join("purge_free_mod.beam")).ok())
            .flatten();
        drop(std::fs::remove_dir_all(&dir));
        bytes
    }

    /// `erlang:delete_module/1`; the old instance's first function (`code_hdr->functions[0]`).
    fn delete(vm: &mut crate::eval_carrier::Vm) -> usize {
        let name = crate::atom_cache::put("purge_free_mod");
        let result = vm
            .eval_scheduled("erlang", "delete_module", &[name], 1)
            .unwrap();
        similar_asserts::assert_eq!(result.term, arinsal_etf::OwnedTerm::atom("true"));
        let entry = erts_get_module("purge_free_mod", erts_active_code_ix()).unwrap();
        let old = entry.old().expect("deleted code is old");
        old.function(0).expect("a function")
    }

    fn purge(vm: &mut crate::eval_carrier::Vm) {
        let name = crate::atom_cache::put("purge_free_mod");
        let ix = erts_active_code_ix();
        let result = vm
            .eval_scheduled("erts_code_purger", "purge", &[name], 1)
            .unwrap();
        similar_asserts::assert_eq!(
            result.term,
            arinsal_etf::OwnedTerm::Tuple(vec![
                arinsal_etf::OwnedTerm::atom("true"),
                arinsal_etf::OwnedTerm::atom("false"),
            ]),
        );
        similar_asserts::assert_eq!(erts_active_code_ix(), ix);
        assert!(
            erts_get_module("purge_free_mod", ix)
                .unwrap()
                .old()
                .is_none()
        );
    }

    // erts_internal:purge_module/2 `complete` queues the old code's literals for release when
    // it frees the code (`beamasm_purge_module`).
    #[test]
    fn purge_of_native_code_queues_its_literals() {
        let Some(beam) = beam("-module(purge_free_mod).\n-export([f/0]).\nf() -> ok.\n") else {
            eprintln!("erlc unavailable; skipping purge free test");
            return;
        };
        let mut vm = crate::boot::test_node();
        crate::fixture_code::load(&mut vm, &beam).unwrap();
        delete(&mut vm);
        let store = arinsal_pterm::global_store();
        let before = store.retired_generation();
        purge(&mut vm);
        similar_asserts::assert_eq!(store.retired_generation(), before + 1);
    }

    #[test]
    fn purge_release_drops_module_code_and_keeps_permanent_entries() {
        let Some(beam) =
            beam("-module(purge_free_mod).\n-export([f/0]).\nf() -> fun() -> ok end.\n")
        else {
            eprintln!("erlc unavailable; skipping purge free test");
            return;
        };
        let mut vm = crate::boot::test_node();
        crate::fixture_code::load(&mut vm, &beam).unwrap();
        let first_function = delete(&mut vm);
        let ix = erts_active_code_ix();
        let entry = erts_get_module("purge_free_mod", ix).unwrap();
        let hdr = entry.old().unwrap().code_hdr();
        assert!(crate::code_ix::raw::code_header_num_functions(hdr) > 0);
        assert!(crate::export::exports_of(entry.module, ix).next().is_some());
        let module = entry.module;
        let fun_entry = crate::erl_fun::table()
            .objects(erts_active_code_ix())
            .find(|entry| entry.module == module)
            .expect("finalized lambda entry in the fun table");
        let export_count = crate::export::table().len(erts_active_code_ix());
        let fun_count = crate::erl_fun::table().len(erts_active_code_ix());

        purge(&mut vm);
        assert!(crate::export::exports_of(module, ix).next().is_some());
        assert!(crate::beam_ranges::erts_find_function_from_pc(first_function).is_none());
        assert!(
            crate::erl_fun::table()
                .objects(erts_active_code_ix())
                .any(|entry| std::ptr::eq(entry, fun_entry))
        );
        similar_asserts::assert_eq!(
            crate::export::table().len(erts_active_code_ix()),
            export_count
        );
        similar_asserts::assert_eq!(
            crate::erl_fun::table().len(erts_active_code_ix()),
            fun_count
        );
    }
}
