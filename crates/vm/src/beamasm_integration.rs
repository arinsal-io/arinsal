//! Loading and registration for the incremental BeamAsm compiler: the export entries and
//! dispatch targets every backend shares. The backend's own module environment lives in
//! `arm` (jit/arm); the code pointers of the global code in [`crate::beam_jit_main`].
use arinsal_term::global_atoms;
use std::sync::Arc;

// Port of erts/emulator/beam/export.c:59-72 (export_hash, export_cmp), OTP-29.1.1: exports
// are keyed by their module and function atoms.
type Mfa = (arinsal_term::Atom, arinsal_term::Atom, u32);

/// The export key of `module:function/arity`; `None` when either name is not an atom yet,
/// so no export can have it.
fn existing_mfa(module: &str, function: &str, arity: u32) -> Option<Mfa> {
    let atoms = global_atoms();
    Some((atoms.get(module)?, atoms.get(function)?, arity))
}

/// `code_hdr->functions[index]` of the module in slot `module_id` of the active code index: the
/// `ErtsCodeInfo` of the function entered at its interpreted entry `target`. erts reaches a
/// function's code through the module's loaded code header, with no cache of its own. Only a
/// function entry enters native code; any other target (an export breakpoint stub, a label
/// inside a function) has no native function.
// Port of erts/emulator/beam/module.h (erl_module_instance.code_hdr) and beam_code.h
// (BeamCodeHeader.functions), OTP-29.1.1.
pub(crate) fn erts_code_hdr_function(module_id: usize, target: usize) -> Option<usize> {
    let tables = crate::code_ix::code_tables(crate::code_ix::erts_active_code_ix());
    let module = tables.modules.get(module_id)?;
    let index = module.function_by_entry(target)?;
    let (_, function, arity) = module.functions.get(index)?;
    let ci = crate::load::native_code_version(&tables.code_meta, module_id)?.function(index)?;
    debug_assert!(
        {
            let (_, name, found_arity) =
                crate::native_bridge::mfa_names(&crate::natives::raw::code_info(ci).mfa);
            name == *function && found_arity == usize::from(*arity)
        },
        "BeamCodeHeader.functions is in function order"
    );
    Some(ci)
}

fn native_version(
    runtime: Option<&crate::process::Runtime>,
    module_id: usize,
) -> Option<Arc<CompiledVersion>> {
    let find = |tables: &crate::load::CodeTables| {
        crate::load::native_code_version(&tables.code_meta, module_id).cloned()
    };
    runtime.map_or_else(
        || {
            let tables = crate::code_ix::code_tables(crate::code_ix::erts_active_code_ix());
            find(tables)
        },
        |runtime| runtime.with_active_code(|_, tables| find(tables)),
    )
}

/// Whether the selected code instance contains a source-line breakpoint site.
// Port of erts/emulator/beam/beam_ranges.c (erts_find_next_code_for_line), OTP-29.1.1.
pub(crate) fn native_code_has_line(
    runtime: Option<&crate::process::Runtime>,
    module_id: usize,
    line: u32,
) -> bool {
    native_version(runtime, module_id).is_some_and(|version| version.has_line(line))
}

/// Whether the selected code instance's line site is enabled in its instructions.
// Port of erts/emulator/beam/beam_bp.c (erts_is_line_breakpoint_code), OTP-29.1.1.
pub(crate) fn native_line_breakpoint_enabled(
    runtime: Option<&crate::process::Runtime>,
    module_id: usize,
    line: u32,
) -> bool {
    native_version(runtime, module_id).is_some_and(|version| version.line_breakpoint_enabled(line))
}

/// Patch every site for `line` in the selected code instance.
// Port of erts/emulator/beam/beam_bp.c:1757-1790 (erts_install_line_breakpoint /
// erts_uninstall_line_breakpoint), OTP-29.1.1.
pub(crate) fn patch_native_line_breakpoint(
    runtime: Option<&crate::process::Runtime>,
    module_id: usize,
    line: u32,
    enabled: bool,
) {
    if let Some(version) = native_version(runtime, module_id) {
        version.set_line_breakpoint(line, enabled);
    }
}

// Port of erts/emulator/beam/export.c:73-98 (export_init), OTP-29.1.1.
// The entry is never freed: it lives as long as the export table, like erts' export entries.
fn new_export_slot(
    mfa: Mfa,
    address: usize,
    save_calls: usize,
) -> &'static Arc<arinsal_term::ExportEntry> {
    let export = Box::leak(Box::new(Arc::new(
        arinsal_term::ExportEntry::with_addresses(mfa.0, mfa.1, mfa.2, address, save_calls),
    )));
    // Port of erts/emulator/beam/jit/beam_jit_main.cpp (install_bifs: `ep->bif_number = i`
    // for every BIF table entry), OTP-29.1.1.
    if let (Some(module), Some(function)) = (global_atoms().text(mfa.0), global_atoms().text(mfa.1))
        && let Ok(arity) = u8::try_from(mfa.2)
        && let Some(bif) = arinsal_spec::bif_lookup(module, function, arity)
    {
        export.set_bif_number(i32::from(bif.index));
        // Port of erts/emulator/beam/jit/beam_jit_main.cpp (`install_bifs`):
        // `bif_table[i].f` is selected when the BIF's export receives its index.
        crate::bif_table::install(
            i32::from(bif.index),
            crate::bif_table::special(module, function, arity).unwrap_or(0),
        );
    }
    // Port of erts/emulator/beam/bif.c (erts_init_trap_export: `bif_number = -1`,
    // `trampoline.common.op = op_call_bif_W`, `trampoline.bif.address = bif`), OTP-29.1.1.
    if let (Some(module), Some(function)) = (global_atoms().text(mfa.0), global_atoms().text(mfa.1))
        && let Ok(arity) = u8::try_from(mfa.2)
        && let Some(function) = crate::bif_table::trap_function(module, function, arity)
    {
        export.set_trampoline_op(arinsal_term::OP_CALL_BIF_W);
        export.set_trampoline_address(function);
    }
    export
}

/// Hashes an export key like erts' export table.
#[derive(Default, Clone, Copy)]
pub(crate) struct ExportHasher;

impl std::hash::BuildHasher for ExportHasher {
    type Hasher = ExportHashState;
    fn build_hasher(&self) -> ExportHashState {
        ExportHashState::default()
    }
}

/// Folds the module atom, function atom and arity of an [`Mfa`] in the order it hashes them.
#[derive(Default)]
pub(crate) struct ExportHashState {
    words: [u64; 3],
    count: usize,
}

impl ExportHashState {
    fn push(&mut self, value: u64) {
        if let Some(word) = self.words.get_mut(self.count) {
            *word = value;
        } else {
            self.words[2] = self.words[2].rotate_left(8) ^ value;
        }
        self.count += 1;
    }
}

impl std::hash::Hasher for ExportHashState {
    // Port of erts/emulator/beam/export.c:59-64 (export_hash), OTP-29.1.1:
    // atom_val(module) * atom_val(function) ^ arity. The product is small, so it is spread
    // over the high bits the hash table's control bytes are taken from.
    fn finish(&self) -> u64 {
        (self.words[0].wrapping_mul(self.words[1]) ^ self.words[2])
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
    }
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.push(u64::from(byte));
        }
    }
    fn write_u8(&mut self, value: u8) {
        self.push(u64::from(value));
    }
    fn write_u32(&mut self, value: u32) {
        self.push(u64::from(value));
    }
}

/// Import classification already represented by an export in the active code index.
// Port of erts/emulator/beam/export.c (`erts_active_export_entry`): the entry's
// `bif_number` selects its row in the BIF table.
pub(crate) fn known_imports(
    imports: &[arinsal_loader::Import],
) -> Vec<Option<(arinsal_loader::ImportClass, usize)>> {
    imports
        .iter()
        .map(|import| {
            let mfa = (
                import.module_atom,
                import.function_atom,
                u32::from(import.arity),
            );
            crate::export::active_export_entry(mfa)
                .and_then(|export| crate::natives::bif_classification(export.bif_number()))
        })
        .collect()
}

/// Allocates a fresh export object for the code-index export table.
// Port of erts/emulator/beam/export.c:73-98 (export_init), OTP-29.1.1.
pub(crate) fn new_export(mfa: Mfa) -> &'static Arc<arinsal_term::ExportEntry> {
    let trampoline = crate::beam_jit_main::beam_export_trampoline();
    let save_calls = crate::beam_jit_main::beam_save_calls_export();
    new_export_slot(mfa, trampoline, save_calls)
}

/// Export descriptor returned by the native line-breakpoint prepare helper.
// Port of erts/emulator/beam/beam_bp.c:1828-1830
// (erts_line_breakpoint_hit__prepare_call), OTP-29.1.1.
pub(crate) fn line_breakpoint_export(code_ix: usize) -> Option<&'static arinsal_term::ExportEntry> {
    let mfa = (
        arinsal_term::atoms::ERTS_INTERNAL,
        arinsal_term::atoms::BREAKPOINT,
        4,
    );
    crate::export::find_export_entry(crate::code_ix::global(), mfa, code_ix)
}

/// `stp->bif_imports[i]->f` of every import of the module being prepared: the BIF function of
/// the import's export in the active export table, zero when it has no BIF number. The
/// prepare only reads the table; the imports' exports are made by the finalize
/// (`erts_export_put` of [`publish_module`]).
// Port of erts/emulator/beam/jit/asm_load.c:168-193 (beam_load_prepare_emit: `bif_imports`
// from `erts_active_export_entry(...)->bif_number`), OTP-29.1.1.
fn bif_imports(module: &arinsal_loader::Module) -> Vec<usize> {
    module
        .imports
        .iter()
        .map(|import| {
            let mfa = (
                import.module_atom,
                import.function_atom,
                u32::from(import.arity),
            );
            crate::export::active_export_entry(mfa)
                .map_or(0, |export| crate::bif_table::function(export.bif_number()))
        })
        .collect()
}

/// `BIF_TRAP_EXPORT(BIF_m_f_a)`: the export-table entry `export_init` made for this MFA.
///
/// Port of erts/emulator/beam/erl_bif_table.h (`BIF_TRAP_EXPORT`), OTP-29.1.1. Distinct from
/// [`bif_mfa_export`], which is the stub export `call_bif_mfa` uses.
pub(crate) fn bif_trap_export(module: &str, function: &str, arity: u32) -> Option<ExportDispatch> {
    let atoms = global_atoms();
    let module_atom = atoms.get(module).or_else(|| atoms.intern(module).ok())?;
    let function_atom = atoms
        .get(function)
        .or_else(|| atoms.intern(function).ok())?;
    Some(&**crate::export::export_entry_or_stub((
        module_atom,
        function_atom,
        arity,
    )))
}

/// The export the BIF `module:function/arity` runs under when its export entry is called
/// (`call_bif_mfa`): `c_p->current` while its `bif_table[].f` runs. `None` for an MFA whose
/// atoms do not exist (no module ever named it).
// Port of erts/emulator/beam/export.h (erts_active_export_entry) and
// erts/emulator/beam/jit/beam_jit_main.cpp:117-153 (install_bifs: every bif.tab MFA has its
// Export from boot), OTP-29.1.1: the one export of the MFA, as every other caller sees it.
pub(crate) fn bif_mfa_export(module: &str, function: &str, arity: u32) -> Option<ExportDispatch> {
    let mfa = (
        global_atoms().get(module)?,
        global_atoms().get(function)?,
        arity,
    );
    crate::export::active_export_entry(mfa).map(|export| &**export)
}

/// `bif_table[erts_active_export_entry(M,F,A)->bif_number].f`, the function `call_bif_mfa`
/// calls.
// Port of erts/emulator/beam/jit/arm/instr_bif.cpp:819-838 and
// erts/emulator/beam/jit/x86/instr_bif.cpp:912 (emit_call_bif_mfa), OTP-29.1.1.
pub(crate) fn call_bif_mfa_function(
    module: &str,
    function: &str,
    arity: u8,
) -> Result<u64, String> {
    let bif = bif_mfa_export(module, function, u32::from(arity))
        .map_or(0, |export| crate::bif_table::function(export.bif_number()));
    (bif != 0)
        .then_some(bif as u64)
        .ok_or_else(|| format!("no BIF function for {module}:{function}/{arity}"))
}

/// The export part of `beam_load_finalize_code`; `patch_imports` gets the `Export` of each
/// import, in import-table order, for `beamasm_patch_import`.
// Port of erts/emulator/beam/jit/asm_load.c:1177-1206 (beam_load_finalize_code: exports then
// imports through erts_export_put into the staging export table; each export's code address
// is written into `addresses[staging_ix]`), OTP-29.1.1.
fn publish_module(
    module: &arinsal_loader::Module,
    native: &[(Mfa, usize)],
    deferred: bool,
    patch_imports: impl FnOnce(&[&'static Arc<arinsal_term::ExportEntry>]),
) {
    crate::export::finish_loading(module, native, deferred, patch_imports);
}

/// The address a process saving calls continues with after recording the call of the export
/// with `identity`: the export's address in its node's active code index.
// Port of erts/emulator/beam/jit/arm/instr_call.cpp:141-147 (emit_dispatch_save_calls_export:
// "Keep going with the actual code index"), OTP-29.1.1.
#[cfg(target_arch = "aarch64")]
pub(crate) fn save_calls_continuation(export: Option<ExportDispatch>) -> usize {
    export.map_or_else(crate::beam_jit_main::beam_export_trampoline, |target| {
        let active = crate::code_ix::global().active();
        target.address(active)
    })
}

/// Publishes `Export.is_bif_traced` on every slot of `module:function/arity`.
// Port of erts/emulator/beam/beam_bp.c:360-375 (consolidate_export_bp_data), OTP-29.1.1.
pub(crate) fn set_bif_traced(module: &str, function: &str, arity: u32, traced: bool) {
    let Some(mfa) = existing_mfa(module, function, arity) else {
        return;
    };
    if let Some(target) = crate::export::active_export_entry(mfa) {
        target.set_bif_traced(traced);
    }
}

/// `Export *` passed by the native call fragment.
pub(crate) type ExportDispatch = &'static arinsal_term::ExportEntry;

/// The export object passed by generated code; its own `info`, `bif_number` and `dispatch`
/// carry the data the call sites consume.
// Port of erts/emulator/beam/export.h (`Export`), OTP-29.1.1.
pub(crate) fn export_dispatch(identity: usize) -> Option<ExportDispatch> {
    (identity != 0).then(|| crate::raw::jit_ffi::export_entry(identity))
}

mod raw;

#[cfg(target_arch = "x86_64")]
mod x86;
#[cfg(target_arch = "x86_64")]
pub(crate) use x86::*;

#[cfg(target_arch = "aarch64")]
mod arm;
#[cfg(target_arch = "aarch64")]
pub(crate) use arm::*;
