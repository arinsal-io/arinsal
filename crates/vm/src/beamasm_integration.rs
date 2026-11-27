//! Loading and registration for the incremental BeamAsm compiler: the export entries and
//! dispatch targets every backend shares. The backend's own module environment lives in
//! `arm` (jit/arm); the code pointers of the global code in [`crate::beam_jit_main`].
//! Port of erts/emulator/beam/jit/asm_load.c, OTP-29.1.1.
use arinsal_term::global_atoms;
use std::sync::Arc;

// Port of erts/emulator/beam/export.c:59-72 (export_hash, export_cmp), OTP-29.1.1: exports
// are keyed by their module and function atoms.
type Mfa = (arinsal_term::Atom, arinsal_term::Atom, u32);

/// The export key of `module:function/arity`; `None` when either name is not an atom yet,
/// so no export can have it.
/// `ci_rw->gen_bp = value` where `ci` is the `ErtsCodeInfo` of a function of loaded code, which is
/// written through the module's writable alias; `false` for any other `ErtsCodeInfo` (an
/// `Export.info`, which is always writable).
// Port of erts/emulator/beam/beam_bp.c (erts_writable_code_ptr), OTP-29.1.1.
pub(crate) fn write_gen_bp(ci: usize, value: usize) -> bool {
    let tables = crate::code_ix::code_tables(crate::code_ix::erts_active_code_ix());
    for module_id in 0..tables.modules.len() {
        let Some(module) = tables.loaded.module_code(module_id) else {
            continue;
        };
        for id in [module.curr, module.old].into_iter().flatten() {
            if let Some(version) = crate::load::native_code_version(&tables.code_meta, id)
                && version.contains_code(ci)
            {
                version.write_gen_bp(ci, value);
                return true;
            }
        }
    }
    false
}

pub(crate) fn existing_mfa(module: &str, function: &str, arity: u32) -> Option<Mfa> {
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
    runtime: &crate::process::Runtime,
    module_id: usize,
    line: u32,
) -> bool {
    native_version(Some(runtime), module_id)
        .is_some_and(|version| version.line_breakpoint_enabled(line))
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
    // `export_init` installs the shared lambda while the stable export object is created.
    export.initialize_shared_lambda();
    // Port of erts/emulator/beam/jit/beam_jit_main.cpp (install_bifs: `ep->bif_number = i`
    // for every BIF table entry), OTP-29.1.1.
    if let (Some(module), Some(function)) = (global_atoms().text(mfa.0), global_atoms().text(mfa.1))
        && let Ok(arity) = u8::try_from(mfa.2)
        && let Some(bif) = arinsal_spec::bif_lookup(module, function, arity)
    {
        export.set_bif_number(i32::from(bif.index));
    }
    export
}

#[cfg(test)]
mod export_entry_tests {
    use super::new_export_slot;
    use arinsal_term::global_atoms;

    #[test]
    fn export_object_has_its_shared_lambda_before_publication() {
        let module = global_atoms()
            .intern("export_lambda_creation_test")
            .unwrap();
        let function = global_atoms().intern("target").unwrap();
        let export = new_export_slot((module, function, 1), 0, 0);

        let lambda = export.lambda.load(std::sync::atomic::Ordering::Acquire);
        assert!(lambda != 0);
    }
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

/// `bif_table[bif_number].f`; the index is the number installed on the export for this BIF.
// Port of erts/emulator/beam/jit/arm/instr_bif.cpp:820-838 and
// erts/emulator/beam/jit/x86/instr_bif.cpp:912, OTP-29.1.1.
pub(crate) fn bif_function(bif_number: i32) -> Result<u64, String> {
    let function = crate::bif_table::function(bif_number);
    (function != 0)
        .then_some(function as u64)
        .ok_or_else(|| format!("no BIF function at index {bif_number}"))
}

/// `Export.bif_number` from the active export for the MFA used by `call_bif_mfa`.
// Port of erts/emulator/beam/jit/arm/instr_bif.cpp:820-838 and
// erts/emulator/beam/jit/x86/instr_bif.cpp:912-927 (`emit_call_bif_mfa`), OTP-29.1.1.
pub(crate) fn bif_export_number(module: u32, function: u32, arity: u32) -> Result<i32, String> {
    let mfa = (
        arinsal_term::Atom(module),
        arinsal_term::Atom(function),
        arity,
    );
    let export = crate::export::active_export_entry(mfa)
        .ok_or_else(|| format!("no active export for {module}:{function}/{arity}"))?;
    let bif_number = export.bif_number();
    if bif_number == -1 {
        return Err(format!(
            "active export for {module}:{function}/{arity} has no BIF number"
        ));
    }
    Ok(bif_number)
}

// Port of erts/emulator/beam/erl_fun.c:270-296 (erts_fun_entry_put), OTP-29.1.1.
fn put_lambda(
    tables: &mut crate::load::CodeTables,
    module: arinsal_term::Atom,
    uniq: [u8; 16],
    index: u32,
    lambda: &arinsal_beam::Lambda,
) -> Arc<arinsal_term::FunEntry> {
    tables.put_fun_entry(arinsal_term::FunEntry {
        dispatch_target: Default::default(),
        pend_purge_address: Default::default(),
        module,
        arity: (lambda.arity - lambda.num_free) as u8,
        index: lambda.index,
        uniq,
        old_uniq: lambda.old_uniq,
        old_index: index,
        pid: arinsal_term::Term::pid(0, 0).expect("initial process pid fits"),
        dispatch: Default::default(),
        dispatch_epoch: Default::default(),
    })
}

// Port of erts/emulator/beam/generators.tab (MakeLiteralFun), OTP-29.1.1.
fn lambda_literal<'a>(
    literals: &'a mut [Option<u64>],
    beam: &arinsal_beam::BeamFile,
    index: u32,
) -> Result<(&'a mut Option<u64>, u8), String> {
    let index = index as usize;
    let lambda = beam
        .lambdas
        .get(index)
        .filter(|lambda| lambda.num_free == 0)
        .ok_or_else(|| format!("lambda {index} has no fun without free variables"))?;
    let arity = u8::try_from(lambda.arity).map_err(|_| format!("lambda {index} arity"))?;
    Ok((&mut literals[index], arity))
}

/// The address a process saving calls continues with after recording the call of the export
/// with `identity`: the export's address in its node's active code index.
// Port of erts/emulator/beam/jit/arm/instr_call.cpp:141-147 (emit_dispatch_save_calls_export:
// "Keep going with the actual code index"), OTP-29.1.1.
#[cfg(target_arch = "aarch64")]
pub(crate) fn save_calls_continuation(export: &'static arinsal_term::ExportEntry) -> usize {
    let active = crate::code_ix::global().active();
    export.address(active)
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

mod raw;

#[cfg(target_arch = "x86_64")]
mod x86;
#[cfg(target_arch = "x86_64")]
pub(crate) use x86::*;

#[cfg(target_arch = "aarch64")]
mod arm;
#[cfg(target_arch = "aarch64")]
pub(crate) use arm::*;
