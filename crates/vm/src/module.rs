//! Port of erts/emulator/beam/module.c and module.h, OTP-29.1.1.

mod raw;

use arinsal_thr_progress::erts_cache_aligned;
use std::sync::atomic::{AtomicI32, AtomicPtr, AtomicU32, AtomicUsize, Ordering};

use arinsal_term::{Atom, IndexSlot, global_atoms};
use arinsal_thr_progress::InitOnceStatic;

use crate::natives::nif::{ModuleNif, ModuleNifPtr};

use raw::ModuleTables;

// Port of erts/emulator/beam/module.c (module_tables, the_old_code_rwlocks,
// tot_module_bytes, entries_at_start_staging), OTP-29.1.1.
erts_cache_aligned! {
    static MODULE_TABLES: InitOnceStatic<ModuleTables> = InitOnceStatic::new();
}
erts_cache_aligned! {
    static ENTRIES_AT_START_STAGING: AtomicUsize = AtomicUsize::new(0);
}

/// Initializes the module tables and old-code locks before preloading code.
// Port of erts/emulator/beam/module.c (init_module_table), OTP-29.1.1.
pub(crate) fn init_module_table() {
    MODULE_TABLES.init(ModuleTables::new());
}

fn module_tables() -> &'static ModuleTables {
    MODULE_TABLES.get()
}

/// `module_info(to, to_arg)`: `index_info` of the active module table.
// Port of erts/emulator/beam/module.c (module_info), OTP-29.1.1.
pub(crate) fn module_info(to: &mut impl std::io::Write) {
    module_tables().index_info(crate::code_ix::erts_active_code_ix(), to);
}

/// Copy the active module instances into the staging index under staging permission.
// Port of erts/emulator/beam/module.c (module_start_staging), OTP-29.1.1.
pub(crate) fn module_start_staging() {
    let entries = module_tables().start_staging(
        crate::code_ix::erts_active_code_ix(),
        crate::code_ix::erts_staging_code_ix(),
    );
    ENTRIES_AT_START_STAGING.store(entries, Ordering::Relaxed);
}

/// Discard module entries added during an aborted stage.
// Port of erts/emulator/beam/module.c (module_end_staging), OTP-29.1.1.
pub(crate) fn module_end_staging(commit: bool) {
    module_tables().end_staging(
        crate::code_ix::erts_staging_code_ix(),
        ENTRIES_AT_START_STAGING.load(Ordering::Relaxed),
        commit,
    );
}

/// A module atom or the text by which the loader identifies it.
pub(crate) trait ModuleKey {
    fn atom(&self) -> Option<Atom>;
}

impl ModuleKey for Atom {
    fn atom(&self) -> Option<Atom> {
        Some(*self)
    }
}

impl ModuleKey for str {
    fn atom(&self) -> Option<Atom> {
        global_atoms().get(self)
    }
}

impl ModuleKey for String {
    fn atom(&self) -> Option<Atom> {
        self.as_str().atom()
    }
}

/// `Module` in one code index.
// Port of erts/emulator/beam/module.h (`Module`), OTP-29.1.1.
#[repr(C)]
pub(crate) struct Module {
    slot: IndexSlot,
    pub(crate) module: Atom,
    pub(crate) seen: AtomicI32,
    curr: ModuleInstance,
    old: ModuleInstance,
    on_load: AtomicPtr<ModuleInstance>,
}

/// `struct erl_module_instance`: the module's code header and code in the executable region
/// the JIT allocated (and its writable view), the catches, the NIF, the breakpoint counts and
/// the seal state. The staging index copies these fields; purge frees the old instance's code
/// after the code barrier (`beamasm_purge_module`).
// Port of erts/emulator/beam/module.h:29-43 (struct erl_module_instance), OTP-29.1.1.
#[derive(Default)]
pub(crate) struct ModuleInstance {
    /// `code_hdr`: the `BeamCodeHeader` in the executable region.
    code_hdr: AtomicUsize,
    /// Optimizing-tier source with the same lifetime and code-index copies as `code_hdr`.
    tier2_source: AtomicPtr<arinsal_tier2_rt::ImageSource>,
    /// `code_length`.
    code_length: AtomicUsize,
    /// `catches`.
    catches: AtomicU32,
    /// `nif`.
    nif: AtomicPtr<ModuleNif>,
    /// `num_breakpoints`: functions of this code with `ERTS_ASM_BP_FLAG_BP` set.
    num_breakpoints: AtomicI32,
    /// `num_traced_exports`: exports of the module whose trampoline is a breakpoint.
    num_traced_exports: AtomicI32,
    /// `executable_region`.
    executable_region: AtomicUsize,
    /// `writable_region`.
    writable_region: AtomicUsize,
    /// `metadata`: the handle `beamasm_register_metadata` returned (the GDB JIT entry; null
    /// without GDB support, as in this build).
    metadata: AtomicUsize,
    /// `unsealed`: the code is writable through `erts_writable_code_ptr`. Protected by the code
    /// modification permission.
    unsealed: AtomicI32,
}

impl Module {
    // Port of module.c (module_alloc, erts_module_instance_init), OTP-29.1.1.
    fn new(module: Atom) -> Self {
        Self {
            slot: IndexSlot::new(),
            module,
            seen: AtomicI32::new(0),
            curr: ModuleInstance::empty(),
            old: ModuleInstance::empty(),
            on_load: AtomicPtr::new(std::ptr::null_mut()),
        }
    }

    // Port of module.c (copy_module), OTP-29.1.1.
    fn copy_code_from(&self, source: &Self) {
        self.curr.copy_from(&source.curr);
        self.old.copy_from(&source.old);
        self.on_load
            .store(source.on_load.load(Ordering::Relaxed), Ordering::Relaxed);
    }

    /// The current code instance.
    pub(crate) fn curr(&self) -> Option<&ModuleInstance> {
        self.curr.loaded()
    }

    /// `&modp->curr`, also while no code is loaded (its breakpoint counts are then zero).
    pub(crate) fn curr_instance(&self) -> &ModuleInstance {
        &self.curr
    }

    /// `modp->curr.num_breakpoints > 0 || modp->curr.num_traced_exports > 0`: tracing needs
    /// thread blocking before this module's current code changes.
    // Port of erts/emulator/beam/beam_bif_load.c:463-464,710-711 (finish_loading,
    // delete_module), OTP-29.1.1.
    pub(crate) fn has_breakpoints(&self) -> bool {
        self.curr.num_breakpoints() > 0 || self.curr.num_traced_exports() > 0
    }

    /// The old code instance, protected by this index's old-code lock when active.
    pub(crate) fn old(&self) -> Option<&ModuleInstance> {
        self.old.loaded()
    }

    /// The pending on_load code instance.
    pub(crate) fn on_load(&self) -> Option<&ModuleInstance> {
        raw::on_load(self)
    }

    /// Move the staging entry's current instance to old code (`delete_code`).
    pub(crate) fn make_current_old(&self) {
        self.old.copy_from(&self.curr);
        self.curr.copy_from(&ModuleInstance::empty());
    }

    /// Installs the finalized code into the staging instance selected by the loader.
    // Port of jit/asm_load.c (beam_load_finalize_code), OTP-29.1.1.
    pub(crate) fn install(&self, instance: ModuleInstance, on_load: bool) {
        if on_load {
            self.on_load
                .store(raw::alloc_on_load(instance), Ordering::Relaxed);
        } else {
            debug_assert!(self.curr().is_none());
            self.curr.copy_from(&instance);
        }
    }

    /// Moves a successful pending on_load instance into current code.
    // Port of beam_bif_load.c (erts_internal_finish_after_on_load_2), OTP-29.1.1.
    pub(crate) fn finish_on_load(&self) {
        let pending = raw::take_on_load(self).expect("pending on_load instance");
        if self.curr().is_some() {
            self.make_current_old();
        }
        self.curr.copy_from(&pending);
    }

    /// Temporarily moves a failed on_load instance to the old slot for purge.
    // Port of beam_bif_load.c (erts_internal_purge_module_2, prepare_on_load), OTP-29.1.1.
    pub(crate) fn prepare_on_load_purge(&self) -> Option<ModuleInstance> {
        let pending = raw::take_on_load(self).expect("pending on_load instance");
        let saved = self.old().map(ModuleInstance::copy);
        self.old.copy_from(&pending);
        saved
    }

    /// Releases the active old instance and restores the saved old slot after an on_load purge.
    // Port of beam_bif_load.c (erts_internal_purge_module_2, complete), OTP-29.1.1.
    pub(crate) fn purge_old(
        &self,
        saved_old: Option<ModuleInstance>,
        code_ix: usize,
    ) -> Option<arinsal_term::LiteralAreaOwner> {
        let literals = self.old().and_then(|old| raw::purge(old, code_ix));
        self.old
            .copy_from(&saved_old.unwrap_or_else(ModuleInstance::empty));
        literals
    }
}

impl ModuleInstance {
    fn empty() -> Self {
        Self {
            catches: AtomicU32::new(crate::beam_catches::BEAM_CATCHES_NIL),
            ..Self::default()
        }
    }

    /// The instance `beam_load_finalize_code` fills in: `inst_p->executable_region`,
    /// `writable_region`, `code_hdr` and `code_length` from the loader state, catches unset.
    // Port of erts/emulator/beam/jit/asm_load.c:1141-1160 (beam_load_finalize_code),
    // OTP-29.1.1.
    pub(crate) fn new(
        executable_region: usize,
        writable_region: usize,
        code_hdr: usize,
        code_length: usize,
    ) -> Self {
        let instance = Self::empty();
        instance
            .executable_region
            .store(executable_region, Ordering::Relaxed);
        instance
            .writable_region
            .store(writable_region, Ordering::Relaxed);
        instance.code_hdr.store(code_hdr, Ordering::Relaxed);
        instance.code_length.store(code_length, Ordering::Relaxed);
        instance
    }

    fn loaded(&self) -> Option<&Self> {
        (self.code_hdr() != 0).then_some(self)
    }

    /// A copy of the instance's fields (`*inst_p`), as `erl_nif.c` keeps `lib->mi_copy`, for a job that
    /// writes the code after an on_load may have moved the instance.
    pub(crate) fn copy(&self) -> Self {
        let copy = Self::empty();
        copy.copy_from(self);
        copy
    }

    fn copy_from(&self, source: &Self) {
        self.code_hdr
            .store(source.code_hdr.load(Ordering::Relaxed), Ordering::Relaxed);
        self.tier2_source.store(
            source.tier2_source.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        self.code_length.store(
            source.code_length.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        self.catches
            .store(source.catches.load(Ordering::Relaxed), Ordering::Relaxed);
        self.nif
            .store(source.nif.load(Ordering::Relaxed), Ordering::Relaxed);
        self.executable_region.store(
            source.executable_region.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        self.writable_region.store(
            source.writable_region.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        self.num_breakpoints.store(
            source.num_breakpoints.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        self.num_traced_exports.store(
            source.num_traced_exports.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        self.metadata
            .store(source.metadata.load(Ordering::Relaxed), Ordering::Relaxed);
        self.unsealed
            .store(source.unsealed.load(Ordering::Relaxed), Ordering::Relaxed);
    }

    /// `modi->num_breakpoints`.
    pub(crate) fn num_breakpoints(&self) -> i32 {
        self.num_breakpoints.load(Ordering::Relaxed)
    }

    /// `modi->num_traced_exports`.
    pub(crate) fn num_traced_exports(&self) -> i32 {
        self.num_traced_exports.load(Ordering::Relaxed)
    }

    /// `mi->num_breakpoints += delta` under the code modification permission.
    // Port of erts/emulator/beam/beam_bp.c:474,631 (consolidate_bp_data,
    // erts_install_breakpoints), OTP-29.1.1.
    pub(crate) fn add_num_breakpoints(&self, delta: i32) {
        let count = self.num_breakpoints.load(Ordering::Relaxed) + delta;
        debug_assert!(count >= 0);
        self.num_breakpoints.store(count, Ordering::Relaxed);
    }

    /// `mi->num_traced_exports += delta` under the code modification permission.
    // Port of erts/emulator/beam/beam_bp.c:476 (consolidate_bp_data) and
    // erl_bif_trace.c:2695 (erts_set_trace_pattern), OTP-29.1.1.
    pub(crate) fn add_num_traced_exports(&self, delta: i32) {
        let count = self.num_traced_exports.load(Ordering::Relaxed) + delta;
        debug_assert!(count >= 0);
        self.num_traced_exports.store(count, Ordering::Relaxed);
    }

    /// Opens the module's code for modification; one module at a time, sealed again before
    /// Erlang code runs or another module is unsealed.
    // Port of erts/emulator/beam/module.c:211-227 (erts_unseal_module), OTP-29.1.1.
    pub(crate) fn erts_unseal_module(&self) {
        debug_assert_eq!(self.unsealed.load(Ordering::Relaxed), 0);
        arinsal_beamjit::beamasm_unseal_module(
            self.executable_region() as *const u8,
            self.writable_region() as *mut u8,
            self.code_length(),
        );
        self.unsealed.store(1, Ordering::Relaxed);
    }

    /// `erts_writable_code_ptr(modi, ptr)`: the writable view of the executable address `ptr`
    /// of this unsealed module's code.
    // Port of erts/emulator/beam/module.c:177-201 (erts_writable_code_ptr), OTP-29.1.1.
    pub(crate) fn erts_writable_code_ptr(&self, ptr: usize) -> usize {
        debug_assert_eq!(self.unsealed.load(Ordering::Relaxed), 1);
        debug_assert!(
            self.contains_code(ptr),
            "a pointer inside the module's code"
        );
        self.writable_region() + (ptr - self.executable_region())
    }

    /// `inst_p->code_hdr`: the address of the module's `BeamCodeHeader`.
    pub(crate) fn code_hdr(&self) -> usize {
        self.code_hdr.load(Ordering::Relaxed)
    }

    /// Transfer the record with the code when finalizing a module load.
    pub(crate) fn set_tier2_source(&self, source: std::sync::Arc<arinsal_tier2_rt::ImageSource>) {
        crate::beamasm_integration::tier2::erts_tier2()
            .image_bytes
            .fetch_add(source.retained_bytes() as u64, Ordering::Relaxed);
        self.tier2_source.store(
            std::sync::Arc::into_raw(source).cast_mut(),
            Ordering::Relaxed,
        );
    }

    /// Test the identity recorded by a request for this instance.
    pub(crate) fn has_tier2_source(
        &self,
        source: &std::sync::Arc<arinsal_tier2_rt::ImageSource>,
    ) -> bool {
        std::ptr::eq(
            self.tier2_source.load(Ordering::Relaxed),
            std::sync::Arc::as_ptr(source),
        )
    }

    /// `inst_p->executable_region`.
    pub(crate) fn executable_region(&self) -> usize {
        self.executable_region.load(Ordering::Relaxed)
    }

    /// `inst_p->writable_region`.
    pub(crate) fn writable_region(&self) -> usize {
        self.writable_region.load(Ordering::Relaxed)
    }

    /// `inst_p->catches`, the head of the instance's catch chain.
    pub(crate) fn catches(&self) -> u32 {
        self.catches.load(Ordering::Relaxed)
    }

    /// `inst_p->catches`, set once the catches are patched in.
    pub(crate) fn set_catches(&self, catches: u32) {
        self.catches.store(catches, Ordering::Relaxed);
    }

    /// The half-open address range of the instance's code:
    /// `[executable_region, executable_region + code_length)`.
    pub(crate) fn code_range(&self) -> (usize, usize) {
        let start = self.executable_region();
        (start, start + self.code_length())
    }

    /// Whether `address` lies in the instance's code.
    pub(crate) fn contains_code(&self, address: usize) -> bool {
        let (start, end) = self.code_range();
        (start..end).contains(&address)
    }

    /// The length of loaded code in bytes.
    pub(crate) fn code_length(&self) -> usize {
        self.code_length.load(Ordering::Relaxed)
    }

    /// The NIF bound to this instance, read under the code permissions or an active-index read.
    pub(crate) fn nif(&self) -> Option<ModuleNifPtr> {
        ModuleNifPtr::from_ptr(self.nif.load(Ordering::Acquire))
    }

    /// Binds the NIF library while the code modification permission is held.
    pub(crate) fn bind_nif(&self, lib: ModuleNifPtr) {
        debug_assert!(self.nif.load(Ordering::Relaxed).is_null());
        self.nif.store(lib.as_ptr(), Ordering::Release);
    }

    /// Releases the library bound to the old instance under the old-code write lock.
    pub(crate) fn unload_nif(&self) {
        raw::unload_nif(self);
    }
}

/// Returns the module entry at the given code index (`erts_get_module`).
#[inline]
pub(crate) fn erts_get_module(
    key: &(impl ModuleKey + ?Sized),
    code_ix: usize,
) -> Option<&'static Module> {
    let ix = if code_ix == crate::code_ix::ERTS_SAVE_CALLS_CODE_IX {
        crate::code_ix::erts_active_code_ix()
    } else {
        code_ix
    };
    module_tables().get(key.atom()?, ix)
}

/// Fetches or allocates a module entry in the staging code index.
pub(crate) fn erts_put_module(atom: Atom) -> &'static Module {
    module_tables().put(atom, crate::code_ix::erts_staging_code_ix())
}

/// `module_code(i, code_ix)` in module.c.
pub(crate) fn module_code(i: usize, code_ix: usize) -> Option<&'static Module> {
    module_tables().lookup(i, code_ix)
}

/// Number of entries of `module_tables[code_ix]`.
pub(crate) fn module_code_size(code_ix: usize) -> usize {
    module_tables().len(code_ix)
}

/// Entries in the selected module table, in index order.
pub(crate) fn modules(code_ix: usize) -> impl Iterator<Item = &'static Module> {
    (0..module_code_size(code_ix)).filter_map(move |i| module_code(i, code_ix))
}

/// Total bytes of module entries and index-table growth across all code indexes.
pub(crate) fn module_table_sz() -> usize {
    module_tables().bytes()
}

/// `erts_rlock_old_code` / `erts_runlock_old_code` of module.h.
pub(crate) fn erts_rlock_old_code(
    code_ix: usize,
) -> arinsal_alloc::ethread::EthrRwMutexReadGuard<'static> {
    std::pin::Pin::static_ref(&module_tables().old_code[code_ix]).read()
}

/// `erts_rwlock_old_code` / `erts_rwunlock_old_code` of module.h.
pub(crate) fn erts_rwlock_old_code(
    code_ix: usize,
) -> arinsal_alloc::ethread::EthrRwMutexWriteGuard<'static> {
    std::pin::Pin::static_ref(&module_tables().old_code[code_ix]).write()
}
