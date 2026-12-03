//! Port of erts/emulator/beam/module.c and module.h, OTP-29.1.1.

mod raw;

use std::sync::atomic::{AtomicI32, AtomicPtr, AtomicU32, AtomicUsize, Ordering};

use arinsal_term::{Atom, IndexSlot, global_atoms};

use crate::load::CodeHeader;
use crate::natives::nif::ModuleNif;

pub(crate) use raw::ModuleTables;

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

/// `erl_module_instance` in module.h. The code header owns the emitted code and its metadata.
/// The staging index copies these fields. Purge frees the old header after the code barrier.
#[derive(Default)]
pub(crate) struct ModuleInstance {
    code_hdr: AtomicPtr<CodeHeader>,
    code_length: AtomicUsize,
    catches: AtomicU32,
    nif: AtomicPtr<ModuleNif>,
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
    pub(crate) fn install(&self, code: CodeHeader, catches: u32, on_load: bool) {
        let instance = ModuleInstance::new(code, catches);
        if on_load {
            self.on_load
                .store(Box::into_raw(Box::new(instance)), Ordering::Relaxed);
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
    ) -> Option<std::sync::Arc<arinsal_term::ErtsLiteralArea>> {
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

    fn new(code: CodeHeader, catches: u32) -> Self {
        let (start, end) = code.native().code_range();
        Self {
            code_hdr: AtomicPtr::new(Box::into_raw(Box::new(code))),
            code_length: AtomicUsize::new(end - start),
            catches: AtomicU32::new(catches),
            nif: AtomicPtr::new(std::ptr::null_mut()),
        }
    }

    fn loaded(&self) -> Option<&Self> {
        (!self.code_hdr.load(Ordering::Relaxed).is_null()).then_some(self)
    }

    fn copy(&self) -> Self {
        let copy = Self::empty();
        copy.copy_from(self);
        copy
    }

    fn copy_from(&self, source: &Self) {
        self.code_hdr
            .store(source.code_hdr.load(Ordering::Relaxed), Ordering::Relaxed);
        self.code_length.store(
            source.code_length.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        self.catches
            .store(source.catches.load(Ordering::Relaxed), Ordering::Relaxed);
        self.nif
            .store(source.nif.load(Ordering::Relaxed), Ordering::Relaxed);
    }

    /// Loaded code header and metadata.
    pub(crate) fn code(&self) -> &CodeHeader {
        raw::code_header(self)
    }

    /// The length of loaded code in bytes.
    pub(crate) fn code_length(&self) -> usize {
        self.code_length.load(Ordering::Relaxed)
    }

    /// The NIF bound to this instance, read under the code permissions or an active-index read.
    pub(crate) fn nif(&self) -> Option<std::sync::Arc<ModuleNif>> {
        raw::nif(self)
    }

    /// Binds the NIF library while the code modification permission is held.
    pub(crate) fn bind_nif(&self, lib: std::sync::Arc<ModuleNif>) {
        debug_assert!(self.nif.load(Ordering::Relaxed).is_null());
        self.nif
            .store(std::sync::Arc::into_raw(lib).cast_mut(), Ordering::Release);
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
    crate::code_ix::global().modules.get(key.atom()?, ix)
}

/// Fetches or allocates a module entry in the staging code index.
pub(crate) fn erts_put_module(atom: Atom) -> &'static Module {
    crate::code_ix::global()
        .modules
        .put(atom, crate::code_ix::erts_staging_code_ix())
}

/// `module_code(i, code_ix)` in module.c.
pub(crate) fn module_code(i: usize, code_ix: usize) -> Option<&'static Module> {
    crate::code_ix::global().modules.lookup(i, code_ix)
}

/// Number of entries of `module_tables[code_ix]`.
pub(crate) fn module_code_size(code_ix: usize) -> usize {
    crate::code_ix::global().modules.len(code_ix)
}

/// Entries in the selected module table, in index order.
pub(crate) fn modules(code_ix: usize) -> impl Iterator<Item = &'static Module> {
    (0..module_code_size(code_ix)).filter_map(move |i| module_code(i, code_ix))
}

/// Total bytes of module entries and index-table growth across all code indexes.
pub(crate) fn module_table_sz() -> usize {
    crate::code_ix::global().modules.bytes()
}

/// `erts_rlock_old_code` / `erts_runlock_old_code` of module.h.
pub(crate) fn erts_rlock_old_code(code_ix: usize) -> std::sync::RwLockReadGuard<'static, ()> {
    crate::code_ix::global().modules.old_code[code_ix]
        .read()
        .unwrap()
}

/// `erts_rwlock_old_code` / `erts_rwunlock_old_code` of module.h.
pub(crate) fn erts_rwlock_old_code(code_ix: usize) -> std::sync::RwLockWriteGuard<'static, ()> {
    crate::code_ix::global().modules.old_code[code_ix]
        .write()
        .unwrap()
}
