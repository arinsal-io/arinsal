//! Module loading and code index management.
//! Port of erts/emulator/beam/beam_load.c, OTP-29.1.1.

use super::*;
use crate::code_ix::erts_active_code_ix;
use crate::module::{erts_get_module, erts_put_module, module_table_sz};
use arinsal_term::global_atoms;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The metadata used while preparing a code header.
pub(crate) struct CodeMeta {
    pub(crate) beam: BeamFile,
    pub(crate) beamasm: Option<Arc<beamasm_integration::CompiledVersion>>,
    /// The `DbgB` chunk decoded at load, one `#{frame_size, vars, calls}` map per item.
    // erts keeps it in the code header (`BeamCodeHeader::debug`) after the file is freed.
    pub(crate) debug_table: Option<Vec<arinsal_etf::OwnedTerm>>,
}

impl CodeMeta {
    /// The metadata of a module that takes over its parsed file.
    /// The bytes themselves are not kept: erts discards the file after `beam_load`.
    fn from_beam_owned(beam: BeamFile) -> Self {
        Self {
            beamasm: None,
            debug_table: beam.debug_table(),
            beam,
        }
    }
}

/// Loaded `BeamCodeHeader` and the metadata retained for the code instance.
// Port of erts/emulator/beam/beam_code.h (BeamCodeHeader), OTP-29.1.1.
pub(crate) struct CodeHeader {
    pub(crate) module: Module,
    pub(crate) attributes: Option<Vec<u8>>,
    pub(crate) compile_info: Option<Vec<u8>>,
    pub(crate) checksum: [u8; 16],
    pub(crate) debug_table: Option<Vec<arinsal_etf::OwnedTerm>>,
    native: Arc<beamasm_integration::CompiledVersion>,
}

impl CodeHeader {
    /// The executable region reached through this header.
    pub(crate) fn native(&self) -> &Arc<beamasm_integration::CompiledVersion> {
        &self.native
    }
}

/// Loader-owned code between `erts_prepare_loading` and `erts_finish_loading`.
// Port of erts/emulator/beam/beam_load.c:125-239 and jit/asm_load.c:47-215,221,
// OTP-29.1.1. Dropping the owner releases its parsed tables and uncommitted native code.
pub(crate) struct PreparedLoading {
    pub(crate) module: Module,
    pub(crate) meta: CodeMeta,
}

impl PreparedLoading {
    /// Whether the emitted code has an `on_load` entry point.
    pub(crate) fn has_on_load(&self) -> bool {
        self.meta
            .beamasm
            .as_ref()
            .and_then(|native| native.on_load_address())
            .is_some()
    }
}

/// Failure while preparing BEAM code before staging.
pub(crate) enum PrepareLoadingError {
    Decode(arinsal_beam::BeamError),
    Module(VmError),
    Compile(arinsal_beamjit::CompileError),
    MissingNative,
}

impl PrepareLoadingError {
    /// Converts a host loader failure to the VM's module-load error.
    pub(crate) fn into_vm_error(self) -> VmError {
        match self {
            Self::Decode(error) => VmError::Load(error.to_string()),
            Self::Module(error) => error,
            Self::Compile(error) => VmError::Load(error.to_string()),
            Self::MissingNative => VmError::Load("native code generation failed".into()),
        }
    }
}

pub(crate) fn parse_bif_mfa(line: &str) -> Option<(String, String, u8)> {
    let line = line.split('#').next()?.trim();
    let mut parts = line.split_whitespace();
    let kind = parts.next()?;
    if !matches!(kind, "bif" | "ubif" | "hbif") {
        return None;
    }
    let mfa = parts.next()?;
    let (module, rest) = mfa.split_once(':')?;
    let (name, arity) = rest.rsplit_once('/')?;
    let name = name.trim_matches('\'');
    Some((module.to_owned(), name.to_owned(), arity.parse().ok()?))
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

// Port of erts/emulator/beam/jit/asm_load.c (beam_load_finalize_code), OTP-29.1.1.
fn install_record_definitions(module: &Module) {
    let atoms = global_atoms();
    for (record, &cons) in module.records.iter().zip(&module.record_defs) {
        let name = atoms.get(&record.name).expect("prepared record atom");
        arinsal_term::put_record_definition(module.name_atom, name, cons);
    }
}

// VM load implementation.

impl Vm {
    /// The node's code-loading handle, built once by `erl_init` (erl_init.c) after the global
    /// literals exist: the boot code path is `paths`, the current directory and the release's
    /// `lib/*/ebin`.
    pub(crate) fn new_with_otp_root(otp: PathBuf) -> Self {
        #[cfg(target_os = "linux")]
        arinsal_sched::sys_time::initialize();
        Self::for_node(otp)
    }

    fn for_node(otp_root: PathBuf) -> Self {
        // erts_code_ix_init runs before the first module is loaded.
        crate::code_ix::global();
        crate::natives::sys::initialize_statistics_origins();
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

    /// The coverage mode modules loaded now get (`code:get_coverage_mode/0`).
    pub(crate) fn coverage_mode(&self) -> arinsal_loader::CoverageMode {
        crate::code_ix::global().coverage_mode()
    }

    /// Whether the coverage table or the debugger line metadata need the instructions
    /// decoded: erts sizes them in beam_load_prepare_emit and fills them while emitting.
    pub(crate) fn native_tables_need_instructions(&self, beam: &BeamFile) -> bool {
        arinsal_loader::coverage_enabled_for(beam, self.coverage_mode())
            || crate::trace_bp::line_breakpoints_instrumented()
    }

    /// Decodes the instructions of `beam` when the coverage table or the debugger lines are
    /// laid out from them. Nothing else needs them: the emitter reads the code chunk itself.
    pub(crate) fn decode_for_native_tables(
        &self,
        beam: &mut BeamFile,
    ) -> Result<(), arinsal_beam::BeamError> {
        if self.native_tables_need_instructions(beam) {
            beam.decode_code()?;
        }
        Ok(())
    }

    /// Parses and emits a BEAM module before a code index is staged.
    // Port of erts/emulator/beam/beam_load.c:125-239 (erts_prepare_loading/load_code) and
    // jit/asm_load.c:47-215 (beam_load_prepare_emit/beam_load_finish_emit), OTP-29.1.1.
    pub(crate) fn prepare_loading(
        &self,
        beam: BeamFile,
    ) -> Result<PreparedLoading, PrepareLoadingError> {
        let mut meta = CodeMeta::from_beam_owned(beam);
        self.decode_for_native_tables(&mut meta.beam)
            .map_err(PrepareLoadingError::Decode)?;
        let beam = &meta.beam;
        let mut module = arinsal_loader::load_native(beam)
            .map_err(|error| PrepareLoadingError::Module(VmError::Load(error.to_string())))?;
        // Port of erts/emulator/beam/jit/asm_load.c:73-135, OTP-29.1.1: on ARM the emitter
        // writes the loader coverage table; on x86 `beam_load_prepare_emit` allocates
        // `hdr->coverage` and `code:get_coverage/2` reads that.
        #[cfg(target_arch = "aarch64")]
        {
            let coverage = arinsal_loader::native_coverage(beam, self.coverage_mode())
                .map_err(|error| PrepareLoadingError::Module(VmError::Load(error.to_string())))?;
            if let Some((coverage, load_state)) = coverage {
                module.coverage = Some(coverage);
                module.coverage_load_state = Some(load_state);
            }
        }
        if crate::trace_bp::line_breakpoints_instrumented() {
            arinsal_loader::set_native_debug_lines(&mut module, beam);
        }
        if let Some(error) = crate::beam_load::load_code(&mut module, &mut meta) {
            return Err(PrepareLoadingError::Compile(error));
        }
        if meta.beamasm.is_none() {
            return Err(PrepareLoadingError::MissingNative);
        }
        // Port of erts/emulator/beam/jit/asm_load.c:1084-1105, OTP-29.1.1.
        for (chunk, name) in [
            (&meta.beam.attributes, "attributes"),
            (&meta.beam.compile_info, "compilation information"),
        ] {
            if let Some(chunk) = chunk.as_ref().filter(|chunk| !chunk.is_empty())
                && arinsal_etf::decode_ext_size(chunk).is_err()
            {
                return Err(PrepareLoadingError::Module(VmError::Load(format!(
                    "bad external term representation of {name}"
                ))));
            }
        }
        Ok(PreparedLoading { module, meta })
    }

    /// Installs prepared code into the open staging code index.
    // Port of erts/emulator/beam/beam_load.c:243-332 (erts_finish_loading) and
    // jit/asm_load.c:1141-1242 (beam_load_finalize_code), OTP-29.1.1.
    pub(crate) fn finish_loading(
        staging: &crate::code_ix::Staging,
        prepared: PreparedLoading,
        on_load: bool,
    ) {
        let PreparedLoading { module, meta } = prepared;
        let CodeMeta {
            beam,
            beamasm,
            debug_table,
        } = meta;
        let ix = staging.ix();
        let module_entry = erts_put_module(module.name_atom);
        if on_load {
            for export in crate::export::exports_of(module.name_atom, ix) {
                crate::export::clear_export_break(export, ix);
                export.set_bif_traced(false);
            }
        } else if module_entry.curr().is_some() {
            crate::export::delete_code(module.name_atom, ix);
            arinsal_term::delete_module_record_definitions(module.name_atom);
            module_entry.make_current_old();
        }
        let mut native = beamasm.expect("prepared native code");
        let version = Arc::get_mut(&mut native).expect("loader owns uncommitted code");
        let (start, end) = version.code_range();
        ERTS_TOTAL_CODE_SIZE.fetch_add(end - start, Ordering::Relaxed);
        let catches = version.install(staging, &module, &beam, on_load);
        install_record_definitions(&module);
        module_entry.install(
            CodeHeader {
                module,
                attributes: beam.attributes,
                compile_info: beam.compile_info,
                checksum: beam.checksum,
                debug_table,
                native,
            },
            catches,
            on_load,
        );
    }

    /// Loads `bytes` as `erlang:load_module/2` run by a process of the node, so the code is
    /// committed after a code barrier, without running its on_load code. A module that is
    /// already loaded, or pending on_load, is left as it is. Returns the native code header address.
    pub fn load_bytes(&mut self, bytes: &[u8]) -> Result<usize, VmError> {
        let name = arinsal_beam::read(bytes)
            .map_err(|e| VmError::Load(e.to_string()))?
            .module;
        let instance = || {
            let module = erts_get_module(&name, erts_active_code_ix())?;
            let instance = module.curr().or_else(|| module.on_load())?;
            Some(instance.code().native().code_header())
        };
        if let Some(id) = instance() {
            return Ok(id);
        }
        let mut process = Process::new(
            crate::erl_init::erts_runtime().expect("erl_init built the runtime before eval"),
        );
        let binary = arinsal_term::from_owned(
            &arinsal_etf::OwnedTerm::Binary(bytes.to_vec()),
            &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
        )
        .map_err(|error| VmError::Load(format!("{name}: {error:?}")))?;
        let result = self.eval_scheduled(
            "erlang",
            "load_module",
            &[crate::atom_cache::put(&name), binary],
            1,
        )?;
        instance().ok_or_else(|| VmError::Load(format!("{name}: {}", result.text())))
    }

    /// Patch the code and export entries of exactly these functions after their breakpoint data
    /// changed: `erts_install_breakpoints` / `install_exp_breakpoints` with `staged` (the new
    /// breakpoints are still disabled in the active data), `erts_uninstall_breakpoints` /
    /// `uninstall_exp_breakpoints` otherwise. The functions of one module are patched together,
    /// publishing the module once: a per-function publication made `return_to` (which touches
    /// every loaded function) take minutes.
    // Port of erts/emulator/beam/beam_bp.c:585-760 (erts_install_breakpoints,
    // erts_uninstall_breakpoints) and erts/emulator/beam/erl_bif_trace.c:2942-2990
    // (install_exp_breakpoints, uninstall_exp_breakpoints), OTP-29.1.1.
    pub(crate) fn refresh_trace_functions(
        &mut self,
        node: &crate::trace_bp::BpNode,
        functions: &[crate::trace_bp::BpFunction],
        staged: bool,
    ) {
        let ix = erts_active_code_ix();
        let mut by_module: HashMap<&str, Vec<&crate::trace_bp::BpFunction>> = HashMap::new();
        for function in functions {
            if function.entry == 0 {
                continue;
            }
            by_module
                .entry(&function.module)
                .or_default()
                .push(function);
        }
        for (module, functions) in by_module {
            let Some(instance) = erts_get_module(module, ix).and_then(crate::module::Module::curr)
            else {
                continue;
            };
            Self::patch_trace_functions(node, instance.code(), &functions, staged);
        }
    }

    fn patch_trace_functions(
        node: &crate::trace_bp::BpNode,
        code: &CodeHeader,
        functions: &[&crate::trace_bp::BpFunction],
        staged: bool,
    ) {
        let mut native_patches = Vec::new();
        for function in functions {
            let (local, global) = crate::trace_bp::breakpoint_kinds(node, function, staged);
            if function.local_ci != 0 {
                native_patches.push((function.local_ci, local));
            }
            if function.export_ci != 0 {
                let export = crate::natives::raw::export_of_info(function.export_ci);
                if staged {
                    if global {
                        crate::export::install_exp_breakpoint(export);
                    }
                } else {
                    crate::export::uninstall_exp_breakpoint(export, global);
                }
            }
        }
        crate::beamasm_integration::patch_native_breakpoints(code.native(), &native_patches);
        if staged {
            for function in functions {
                crate::trace_bp::install_additional_session_bp(function);
            }
        }
    }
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
        vm.load_bytes(&beam).unwrap();
        let native = delete(&mut vm);
        purge(&mut vm);
        let staging = crate::code_ix::global().start_staging(0);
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
        vm.load_bytes(&beam).unwrap();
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
        vm.load_bytes(&beam).unwrap();
        let native = delete(&mut vm);
        let ix = erts_active_code_ix();
        let entry = erts_get_module("purge_free_mod", ix).unwrap();
        let code = &entry.old().unwrap().code().module;
        assert!(!code.functions.is_empty());
        assert!(!code.exports.is_empty());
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
