//! Module loading and code index management.
//! Port of erts/emulator/beam/beam_load.c, OTP-29.1.1.

use super::*;
use crate::code_ix::erts_active_code_ix;
use crate::module::{erts_put_module, module_table_sz};
use arinsal_term::global_atoms;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The executable region of a module instance (`inst_p->executable_region`), whose image
/// starts with the module's `BeamCodeHeader` (`inst_p->code_hdr`).
// Port of erts/emulator/beam/module.h (erl_module_instance: code_hdr, executable_region),
// OTP-29.1.1.
pub(crate) struct CodeHeader {
    native: Arc<beamasm_integration::CompiledVersion>,
}

impl CodeHeader {
    /// The executable region reached through this header.
    pub(crate) fn native(&self) -> &Arc<beamasm_integration::CompiledVersion> {
        &self.native
    }
}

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
    /// `BeamLoadError` of `erts_prepare_loading`: the `beam_load.c` line and the message.
    Load {
        line: u16,
        text: String,
    },
    Compile(arinsal_beamjit::CompileError),
}

impl PrepareLoadingError {
    /// Converts a host loader failure to the VM's module-load error.
    pub(crate) fn into_vm_error(self) -> VmError {
        match self {
            Self::Load { text, .. } => VmError::Load(text),
            Self::Compile(error) => VmError::Load(error.to_string()),
        }
    }
}

// Port of beam_load.c (erts_total_code_size), OTP-29.1.1.
static ERTS_TOTAL_CODE_SIZE: AtomicUsize = AtomicUsize::new(0);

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
        loaded_code: ERTS_TOTAL_CODE_SIZE.load(Ordering::Relaxed) as u64,
    }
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

/// `PLEASE_RECOMPILE`.
const PLEASE_RECOMPILE: &str = concat!(
    "please re-compile this module with an Erlang/OTP ",
    env!("ARINSAL_OTP_RELEASE"),
    " compiler or update your Erlang/OTP version"
);

/// The `BeamLoadError0` `erts_prepare_loading` makes of a `beamfile_read` failure.
// Port of erts/emulator/beam/beam_load.c:143-179 (erts_prepare_loading), OTP-29.1.1.
fn beamfile_read_error(error: arinsal_beamops::BeamFileReadError) -> PrepareLoadingError {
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
    PrepareLoadingError::Load {
        line,
        text: text.to_owned(),
    }
}

// VM load implementation.

impl Vm {
    /// The node's code-loading handle, built once by `erl_init` (erl_init.c) after the global
    /// literals exist: the boot code path is `paths`, the current directory and the release's
    /// `lib/*/ebin`.
    pub(crate) fn new_with_otp_root(otp: PathBuf) -> Self {
        Self::for_node(otp)
    }

    fn for_node(otp_root: PathBuf) -> Self {
        // erts_code_ix_init runs before the first module is loaded.
        crate::code_ix::erts_code_ix_init();
        // Port of erts/emulator/beam/external.c (erts_late_init_external), OTP-29.1.1.
        arinsal_external::erts_late_init_external(
            arinsal_erts_process::erl_time_sup::erts_get_time_offset(),
            arinsal_erts_process::erl_time_sup::erts_get_monotonic_time_opt(None) as u32,
        );
        crate::erl_init::erts_set_root_dir(otp_root);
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
    arinsal_beamops::beamfile_read(bytes, &mut state.beam).map_err(beamfile_read_error)?;
    let beam = &state.beam;
    if beam.module != Term::atom(module) {
        let name = global_atoms().text(beam.module_atom()).unwrap_or_default();
        return Err(PrepareLoadingError::Load {
            line: 186,
            text: format!("module name in object code is {name}"),
        });
    }
    let max_opcode = beam.code.max_opcode;
    if max_opcode as usize > arinsal_beamops::MAX_GENERIC_OPCODE {
        return Err(PrepareLoadingError::Load {
            line: 190,
            text: format!(
                "This BEAM file was compiled for a later version of the runtime system than the \
                 current (Erlang/OTP {}).\n  To fix this, {PLEASE_RECOMPILE}.\n  (Use of opcode \
                 {max_opcode}; this emulator supports only up to {}.)",
                env!("ARINSAL_OTP_RELEASE"),
                arinsal_beamops::MAX_GENERIC_OPCODE
            ),
        });
    } else if max_opcode < arinsal_beamops::erts_tables::GENOP_SWAP_2 {
        // A file of OTP 22 or earlier: OTP 23 to 29 set the highest opcode to at least `swap`.
        return Err(PrepareLoadingError::Load {
            line: 220,
            text: "This BEAM file was compiled for an old version of the runtime system.\n  To \
                   fix this, please re-compile this module with Erlang/OTP 25 or later.\n"
                .to_owned(),
        });
    }
    let native = crate::beam_load::load_code(state, bytes)?;
    stp.finish_emit(native);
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
    let mut native = stp.finalize_code();
    let beam = stp.beam();
    let version = Arc::get_mut(&mut native).expect("loader owns uncommitted code");
    let (start, end) = version.code_range();
    ERTS_TOTAL_CODE_SIZE.fetch_add(end - start, Ordering::Relaxed);
    #[cfg(target_arch = "x86_64")]
    let catches = version.install(
        staging,
        beam,
        arinsal_beamjit::beamasm_ba(stp.stp()).expect("stp->ba of beam_load_finish_emit"),
        on_load,
    );
    #[cfg(target_arch = "aarch64")]
    let catches = version.install(staging, beam, on_load);
    install_record_definitions(beam);
    module_entry.install(CodeHeader { native }, catches, on_load);
}

#[cfg(test)]
mod purge_free_tests {
    use crate::code_ix::erts_active_code_ix;
    use crate::module::erts_get_module;
    use std::process::Command;

    fn beam(source: &str) -> Option<Vec<u8>> {
        let dir = std::env::temp_dir().join(format!("arinsal-purge-free-{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok()?;
        std::fs::write(dir.join("purge_free_mod.erl"), source).ok()?;
        let status = Command::new("erlc")
            .arg("-o")
            .arg(&dir)
            .arg(dir.join("purge_free_mod.erl"))
            .status()
            .ok()?;
        let bytes = status
            .success()
            .then(|| std::fs::read(dir.join("purge_free_mod.beam")).ok())
            .flatten();
        let _ = std::fs::remove_dir_all(&dir);
        bytes
    }

    fn delete(vm: &mut crate::Vm) -> std::sync::Arc<crate::beamasm_integration::CompiledVersion> {
        let name = crate::atom_cache::put("purge_free_mod");
        let result = vm
            .eval_scheduled("erlang", "delete_module", &[name], 1)
            .unwrap();
        similar_asserts::assert_eq!(result.term, arinsal_etf::OwnedTerm::atom("true"));
        let entry = erts_get_module("purge_free_mod", erts_active_code_ix()).unwrap();
        let old = entry.old().expect("deleted code is old");
        std::sync::Arc::clone(old.code().native())
    }

    fn purge(vm: &mut crate::Vm) {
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

    // Freeing old code is explicit (purge `complete`): dropping the last reference to a
    // version never stages, so it cannot wait for the permission a prepared purge holds.
    #[test]
    fn dropping_freed_native_code_does_not_wait_for_the_purge_permission() {
        let Some(beam) = beam("-module(purge_free_mod).\n-export([f/0]).\nf() -> ok.\n") else {
            eprintln!("erlc unavailable; skipping purge free test");
            return;
        };
        let mut vm = crate::boot::test_node();
        crate::fixture_code::load(&mut vm, &beam).unwrap();
        let native = delete(&mut vm);
        purge(&mut vm);
        let staging = crate::code_ix::erts_start_staging_code_ix(0);
        drop(native);
        staging.abort();
    }

    // erts_internal:purge_module/2 `complete` queues the old code's literals for release when
    // it frees the code, even while another user still holds its compiled version.
    #[test]
    fn explicit_free_of_native_code_queues_its_literals_while_the_version_is_shared() {
        let Some(beam) = beam("-module(purge_free_mod).\n-export([f/0]).\nf() -> ok.\n") else {
            eprintln!("erlc unavailable; skipping purge free test");
            return;
        };
        let mut vm = crate::boot::test_node();
        crate::fixture_code::load(&mut vm, &beam).unwrap();
        let native = delete(&mut vm);
        let store = arinsal_pterm::global_store();
        let before = store.retired_generation();
        purge(&mut vm);
        similar_asserts::assert_eq!(store.retired_generation(), before + 1);
        drop(native);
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
        let native = delete(&mut vm);
        let ix = erts_active_code_ix();
        let entry = erts_get_module("purge_free_mod", ix).unwrap();
        let hdr = entry.old().unwrap().code().native().code_header();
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
        assert!(
            crate::beam_ranges::erts_find_function_from_pc(native.function(0).unwrap()).is_none()
        );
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
