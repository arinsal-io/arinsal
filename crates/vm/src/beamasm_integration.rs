//! Loading and registration for the incremental BeamAsm compiler: the export entries and
//! dispatch targets every backend shares. The backend's own module environment lives in
//! `arm` (jit/arm); the code pointers of the global code in [`crate::beam_jit_main`].
use arinsal_term::global_atoms;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::{OnceLock, RwLock};

// Port of erts/emulator/beam/export.c:59-72 (export_hash, export_cmp), OTP-29.1.1: exports
// are keyed by their module and function atoms.
type Mfa = (arinsal_term::Atom, arinsal_term::Atom, u32);

/// The export key of `module:function/arity`; `None` when either name is not an atom yet,
/// so no export can have it.
fn existing_mfa(module: &str, function: &str, arity: u32) -> Option<Mfa> {
    let atoms = global_atoms();
    Some((atoms.get(module)?, atoms.get(function)?, arity))
}

/// `code_hdr->functions[index]` of the module in slot `module_id` of the active code index, as
/// the native function entered at its interpreted entry `target`: erts reaches a function's
/// code through the module's loaded code header, with no cache of its own. Only a function
/// entry enters native code; any other target (an export breakpoint stub, a label inside a
/// function) has no native function.
// Port of erts/emulator/beam/module.h (erl_module_instance.code_hdr) and beam_code.h
// (BeamCodeHeader.functions), OTP-29.1.1.
pub(crate) fn erts_code_hdr_function(
    module_id: usize,
    target: usize,
) -> Option<crate::NativeFunction> {
    let tables = crate::code_ix::code_tables(crate::code_ix::erts_active_code_ix());
    let module = tables.modules.get(module_id)?;
    let index = module.function_by_entry(target)?;
    let (_, function, arity) = module.functions.get(index)?;
    let native = crate::load::native_code_version(&tables.code_meta, module_id)?.function(index)?;
    debug_assert!(
        native.function == *function && native.arity == *arity,
        "BeamCodeHeader.functions is in function order"
    );
    Some(native.clone())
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

#[derive(Clone)]
#[repr(C)]
pub(crate) struct DispatchTarget {
    /// The node's export entry; export funs of this MFA hold it too (`Export.lambda`).
    slot: &'static Arc<arinsal_term::ExportEntry>,
    pub module: String,
    pub function: String,
    pub module_atom: arinsal_term::Atom,
    pub function_atom: arinsal_term::Atom,
    pub arity: u32,
    pub class: arinsal_loader::ImportClass,
    pub native_bits: usize,
    /// The MFA is a light (not heap) BIF in the BIF table (erts `Export.bif_number` with the
    /// light-BIF kind), looked up once at intern.
    pub light_kind: bool,
}

/// Whether `module:function/arity` is a light BIF of the BIF table.
fn light_kind(module: &str, function: &str, arity: u32) -> bool {
    u8::try_from(arity)
        .ok()
        .and_then(|arity| arinsal_spec::bif_lookup(module, function, arity))
        .is_some_and(|bif| bif.kind != arinsal_spec::BifKind::Hbif)
}

impl DispatchTarget {
    /// The stable `Export *` passed to erts' `save_calls`.
    // Port of erts/emulator/beam/export.h (`Export` allocation), OTP-29.1.1.
    #[cfg(target_arch = "aarch64")]
    pub(crate) fn export_entry_address(&self) -> usize {
        Arc::as_ptr(self.slot) as usize
    }

    /// `Export.is_bif_traced`: the one decision whether a BIF call enters the export's
    /// breakpoint.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:391 (call_light_bif_shared), OTP-29.1.1.
    #[cfg(target_arch = "aarch64")]
    pub(crate) fn is_bif_traced(&self) -> bool {
        self.slot
            .is_bif_traced
            .load(std::sync::atomic::Ordering::Acquire)
            != 0
    }

    /// `Export.info.mfa` of this export.
    pub(crate) fn mfa(&self) -> &'static arinsal_term::ErtsCodeMfa {
        self.slot.mfa()
    }

    /// The shared owner of this MFA's `Export`, which the code indexes' export tables hold.
    pub(crate) fn export_object(&self) -> &'static Arc<arinsal_term::ExportEntry> {
        self.slot
    }

    /// Whether `bif_table[].f` of this export runs the BIF itself, as `i_bif*` calls it: a body
    /// of its own, or the plain adapter of its `arinsal_bifs` body. Not an entry that parks the
    /// call in the executor.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:110-151 (`bif->f`), OTP-29.1.1.
    #[cfg(target_arch = "aarch64")]
    pub(crate) fn bif_table_runs_bif(&self) -> bool {
        crate::bif_table::is_body(self.bif_table_function())
    }

    /// Whether this export has the `bif.tab` index that call fragments pass to `bif_table`.
    // Port of erts/emulator/beam/jit/beam_jit_main.cpp (`install_bifs`), OTP-29.1.1.
    #[cfg(target_arch = "aarch64")]
    pub(crate) fn is_bif_export(&self) -> bool {
        self.slot.bif_number() >= 0
    }

    /// `bif_table[ep->bif_number].f` of this export, or 0.
    pub(crate) fn bif_table_function(&self) -> usize {
        crate::bif_table::function(self.slot.bif_number())
    }

    /// Trapping BIFs keep continuation state that only the executor's call site handles.
    #[cfg(target_arch = "aarch64")]
    pub(crate) fn runs_in_executor(&self) -> bool {
        matches!(
            self.class,
            arinsal_loader::ImportClass::Native | arinsal_loader::ImportClass::Dynamic
        )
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

/// One node's export state, like an erts code index: import slots, interpreted and native
/// export targets and global call breakpoints.
#[derive(Default)]
struct ExportTable {
    // One slot per MFA, shared by every import and export.
    dispatch: HashMap<Mfa, Arc<DispatchTarget>, ExportHasher>,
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

#[derive(Default)]
struct DispatchRegistry {
    exports: ExportTable,
    // Leaked on first registration: native BIF calls read these on every call, and a shared
    // reference count would bounce between schedulers. Each is a few hundred bytes per import.
    by_identity: HashMap<usize, &'static DispatchTarget>,
}

impl DispatchRegistry {
    fn intern_identity(
        &mut self,
        identity: usize,
        entry: &Arc<DispatchTarget>,
    ) -> &'static DispatchTarget {
        self.by_identity.entry(identity).or_insert_with(|| {
            let target: &'static DispatchTarget = Box::leak(Box::new(DispatchTarget::clone(entry)));
            // Port of erts/emulator/beam/jit/beam_jit_main.cpp:117-153 (install_bifs), OTP-29.1.1:
            // a visible BIF export keeps the trampoline erts_activate_export_trampoline gave it
            // (`op_call_error_handler`); only the hidden trap export (erts_init_trap_export)
            // is `op_call_bif_W`.
            // Port of erts/emulator/beam/jit/beam_jit_main.cpp (install_bifs: `bif_table[i].f`
            // reached through `ep->bif_number = i`), OTP-29.1.1: the call fragments index the
            // table by the export's bif_number. An export outside bif.tab has no entry.
            if let Some(func) = crate::native_helpers::light_entry(target) {
                crate::bif_table::install(target.slot.bif_number(), func);
            }
            target
        })
    }
}

fn dispatch_registry() -> &'static RwLock<DispatchRegistry> {
    static REGISTRY: OnceLock<RwLock<DispatchRegistry>> = OnceLock::new();
    REGISTRY.get_or_init(|| RwLock::new(DispatchRegistry::default()))
}

/// What the export table already holds for each import of `imports`: its class,
/// native entry bits and whether its BIF traps. An import to an MFA that some module of the
/// node imported or defined needs no classification again.
// Port of erts/emulator/beam/export.c:154-180 (the export entry of an MFA carries its BIF
// number and trap information), OTP-29.1.1.
pub(crate) fn known_imports(
    imports: &[arinsal_loader::Import],
) -> Vec<Option<(arinsal_loader::ImportClass, usize)>> {
    let Ok(registry) = dispatch_registry().read() else {
        return vec![None; imports.len()];
    };
    let exports = &registry.exports;
    imports
        .iter()
        .map(|import| {
            let mfa = (
                import.module_atom,
                import.function_atom,
                u32::from(import.arity),
            );
            exports
                .dispatch
                .get(&mfa)
                .map(|target| (target.class, target.native_bits))
        })
        .collect()
}

// Port of erts/emulator/beam/export.c:59-98 (MFA-keyed export lookup and initialization), OTP-29.1.1.
fn dispatch_entry(key: Mfa, create: impl FnOnce() -> DispatchTarget) -> &'static DispatchTarget {
    let mut registry = dispatch_registry()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let existing = registry.exports.dispatch.get(&key).cloned();
    let entry = match existing {
        Some(entry) => entry,
        None => {
            let entry = Arc::new(create());
            registry.exports.dispatch.insert(key, Arc::clone(&entry));
            entry
        }
    };
    let identity = Arc::as_ptr(entry.slot) as usize;
    registry.intern_identity(identity, &entry)
}

/// The `Export` object of `mfa`, allocated (entering the export trampoline) when the
/// node has none. It is not entered in any code index's export table: [`crate::export`] does
/// that, as `export_staged_put` / `export_staged_upsert` insert the blob erts allocates here.
// Port of erts/emulator/beam/export.c:73-98 (export_init) and erl_code_staged.h (the blob
// allocation of put/upsert), OTP-29.1.1.
pub(crate) fn make_export(mfa: Mfa) -> &'static Arc<arinsal_term::ExportEntry> {
    if let Ok(registry) = dispatch_registry().read()
        && let Some(entry) = registry.exports.dispatch.get(&mfa)
    {
        return entry.slot;
    }
    let trampoline = crate::beam_jit_main::beam_export_trampoline();
    let save_calls = crate::beam_jit_main::beam_save_calls_export();
    let atom_text = |atom| {
        global_atoms()
            .text(atom)
            .expect("an Atom names an atom-table entry")
            .to_string()
    };
    let module = atom_text(mfa.0);
    let function = atom_text(mfa.1);
    let entry = dispatch_entry(mfa, || {
        let (class, bits) = if let Ok(arity) = u8::try_from(mfa.2) {
            crate::natives::classify(&module, &function, arity)
        } else {
            (arinsal_loader::ImportClass::Remote, 0)
        };
        DispatchTarget {
            // Port of erts/emulator/beam/export.c:73-98 (export_init), OTP-29.1.1.
            slot: new_export_slot(mfa, trampoline, save_calls),
            light_kind: light_kind(&module, &function, mfa.2),
            module: module.clone(),
            function: function.clone(),
            module_atom: mfa.0,
            function_atom: mfa.1,
            arity: mfa.2,
            class,
            native_bits: bits,
        }
    });
    entry.export_object()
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

/// The dispatch entry of every import: its identity for the emitter, and its binding for the
/// export table of the code index, which the install makes.
type ImportEntries = (
    Vec<usize>,
    Vec<(Mfa, &'static Arc<arinsal_term::ExportEntry>)>,
);

fn import_entries(module: &arinsal_loader::Module) -> Option<ImportEntries> {
    let trampoline = crate::beam_jit_main::beam_export_trampoline();
    let save_calls = crate::beam_jit_main::beam_save_calls_export();
    let mut identities = Vec::with_capacity(module.imports.len());
    let mut bindings = Vec::with_capacity(module.imports.len());
    for import in &module.imports {
        let mfa = (
            import.module_atom,
            import.function_atom,
            u32::from(import.arity),
        );
        let entry = dispatch_entry(mfa, || {
            // A module can be compiled before the VM classified its imports.
            let (class, bits) = if import.class() == arinsal_loader::ImportClass::Fresh {
                crate::natives::classify(import.module, import.function, import.arity)
            } else {
                (import.class(), import.native_bits())
            };
            DispatchTarget {
                // Port of erts/emulator/beam/export.c:73-98 (export_init), OTP-29.1.1.
                slot: new_export_slot(mfa, trampoline, save_calls),
                light_kind: light_kind(import.module, import.function, u32::from(import.arity)),
                module: import.module.to_owned(),
                function: import.function.to_owned(),
                module_atom: import.module_atom,
                function_atom: import.function_atom,
                arity: u32::from(import.arity),
                class,
                native_bits: bits,
            }
        });
        bindings.push((mfa, entry.export_object()));
        identities.push(Arc::as_ptr(entry.slot) as usize);
    }
    Some((identities, bindings))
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
    export_dispatch(Arc::as_ptr(make_export((module_atom, function_atom, arity))) as usize)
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
    export_dispatch(Arc::as_ptr(make_export(mfa)) as usize)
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
        .map_or(0, |export| export.bif_table_function());
    (bif != 0)
        .then_some(bif as u64)
        .ok_or_else(|| format!("no BIF function for {module}:{function}/{arity}"))
}

// Port of erts/emulator/beam/export.c:154-180 (find an export) and erts_export_put, OTP-29.1.1.
fn publish_module(
    module: &arinsal_loader::Module,
    native: &[(Mfa, usize)],
    imports: &[(Mfa, &'static Arc<arinsal_term::ExportEntry>)],
    deferred: bool,
) {
    let trampoline = crate::beam_jit_main::beam_export_trampoline();
    let save_calls = crate::beam_jit_main::beam_save_calls_export();
    let mut dispatch_entries = Vec::with_capacity(module.exports.len());
    for export in &module.exports {
        let function_atom = export.function_atom;
        let mfa = (module.name_atom, function_atom, u32::from(export.arity));
        let (class, bits) = crate::natives::classify(&module.name, export.function, export.arity);
        let target = dispatch_entry(mfa, || {
            DispatchTarget {
                // Port of erts/emulator/beam/export.c:73-98 (export_init), OTP-29.1.1.
                slot: new_export_slot(mfa, trampoline, save_calls),
                light_kind: light_kind(&module.name, export.function, u32::from(export.arity)),
                module: module.name.clone(),
                function: export.function.to_owned(),
                module_atom: module.name_atom,
                function_atom,
                arity: u32::from(export.arity),
                class,
                native_bits: bits,
            }
        });
        dispatch_entries.push((mfa, target));
    }
    // Port of erts/emulator/beam/jit/asm_load.c:1177-1206 (beam_load_finalize_code: exports
    // then imports through erts_export_put; each export's code address is written into
    // `addresses[staging_ix]`), OTP-29.1.1.
    let exports: Vec<_> = dispatch_entries
        .iter()
        .map(|(mfa, target)| (*mfa, target.export_object()))
        .collect();
    crate::export::finish_loading(module, &exports, imports, native, deferred);
}

/// The address a process saving calls continues with after recording the call of the export
/// with `identity`: the export's address in its node's active code index.
// Port of erts/emulator/beam/jit/arm/instr_call.cpp:141-147 (emit_dispatch_save_calls_export:
// "Keep going with the actual code index"), OTP-29.1.1.
#[cfg(target_arch = "aarch64")]
pub(crate) fn save_calls_continuation(export: Option<ExportDispatch>) -> usize {
    export.map_or_else(crate::beam_jit_main::beam_export_trampoline, |target| {
        let active = crate::code_ix::global().active();
        target.slot.address(active)
    })
}

/// Publishes `Export.is_bif_traced` on every slot of `module:function/arity`.
// Port of erts/emulator/beam/beam_bp.c:360-375 (consolidate_export_bp_data), OTP-29.1.1.
pub(crate) fn set_bif_traced(module: &str, function: &str, arity: u32, traced: bool) {
    let Some(mfa) = existing_mfa(module, function, arity) else {
        return;
    };
    let Ok(registry) = dispatch_registry().read() else {
        return;
    };
    if let Some(target) = registry.exports.dispatch.get(&mfa) {
        target.slot.set_bif_traced(traced);
    }
}

/// Descriptor addressed directly by the native export slot.
pub(crate) type ExportDispatch = &'static DispatchTarget;

thread_local! {
    /// Per-scheduler copy of `by_identity`: an identity is the address of a slot the cached
    /// target keeps alive, so a stale entry can only be a target nothing calls any more. It
    /// keeps native BIF calls off the shared registry lock and its hash map.
    static TARGET_CACHE: std::cell::RefCell<HashMap<usize, &'static DispatchTarget, IdentityHasher>> =
        const { std::cell::RefCell::new(HashMap::with_hasher(IdentityHasher)) };
}

/// Hasher for keys that are already well-spread addresses.
#[derive(Default, Clone, Copy)]
pub(crate) struct IdentityHasher;

impl std::hash::BuildHasher for IdentityHasher {
    type Hasher = IdentityState;
    fn build_hasher(&self) -> IdentityState {
        IdentityState(0)
    }
}

pub(crate) struct IdentityState(u64);

impl std::hash::Hasher for IdentityState {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 << 8) ^ u64::from(byte);
        }
    }
    fn write_usize(&mut self, value: usize) {
        // Slot addresses are 8-aligned; fold the high bits down so buckets differ.
        self.0 = (value as u64) ^ ((value as u64) >> 12);
    }
}

fn target_for_identity(identity: usize) -> Option<&'static DispatchTarget> {
    if let Some(found) = TARGET_CACHE.with(|cache| cache.borrow().get(&identity).copied()) {
        return Some(found);
    }
    let registry = dispatch_registry().read().ok()?;
    let target = *registry.by_identity.get(&identity)?;
    drop(registry);
    TARGET_CACHE.with(|cache| cache.borrow_mut().insert(identity, target));
    Some(target)
}

pub(crate) fn export_dispatch(identity: usize) -> Option<ExportDispatch> {
    target_for_identity(identity)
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
