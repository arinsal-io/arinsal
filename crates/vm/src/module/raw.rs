//! Port of erts/emulator/beam/module.c, OTP-29.1.1.

use std::cell::UnsafeCell;
use std::mem::size_of;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};

use arinsal_alloc::ethread::ErtsRwMtx;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_term::{Atom, HashEntry, HashFunctions, HashValue, IndexEntry, IndexSlot, IndexTable};

use super::{Module, ModuleInstance};
use crate::code_ix::ERTS_NUM_CODE_IX;

const MODULE_SIZE: i32 = 50;
const MODULE_LIMIT: i32 = 64 * 1024;

impl ModuleInstance {
    /// Pin the optimizing-tier source of this instance under the old-code lock or code
    /// modification permission that keeps its executable region loaded.
    pub(crate) fn tier2_source(&self) -> std::sync::Arc<arinsal_tier2_rt::ImageSource> {
        let pointer = NonNull::new(self.tier2_source.load(Ordering::Relaxed))
            .expect("installed module's replay source");
        // SAFETY: this live instance owns a strong reference, and the caller excludes purge.
        // Return a second reference for the compiler request.
        unsafe {
            std::sync::Arc::increment_strong_count(pointer.as_ptr());
            std::sync::Arc::from_raw(pointer.as_ptr())
        }
    }

    /// Seals a previously unsealed module after flushing its instruction cache.
    /// The caller sets up the code barrier.
    // Port of erts/emulator/beam/module.c:229-247 (erts_seal_module), OTP-29.1.1.
    pub(crate) fn erts_seal_module(&self) {
        debug_assert_eq!(self.unsealed.load(Ordering::Relaxed), 1);
        let address = self.executable_region() as *const u8;
        let size = self.code_length();
        #[cfg(target_arch = "aarch64")]
        // SAFETY: the module's executable region is live. The caller arranges the code barrier.
        unsafe {
            arinsal_beamjit::beamasm_flush_icache(address, size);
        }
        #[cfg(target_arch = "x86_64")]
        arinsal_beamjit::beamasm_flush_icache(address, size);
        arinsal_beamjit::beamasm_seal_module(address, self.writable_region() as *mut u8, size);
        self.unsealed.store(0, Ordering::Relaxed);
    }
}

impl HashEntry for Module {}

impl IndexEntry for Module {
    fn slot(&self) -> &IndexSlot {
        &self.slot
    }
}

struct ModuleFunctions;

impl HashFunctions for ModuleFunctions {
    type Entry = Module;
    type Template<'a> = Atom;

    // Port of module.c (module_hash), OTP-29.1.1.
    fn hash(&self, atom: &Atom) -> HashValue {
        u64::from(atom.0)
    }

    // Port of module.c (module_cmp), OTP-29.1.1.
    fn cmp(&self, atom: &Atom, module: &Module) -> bool {
        *atom == module.module
    }

    // Port of module.c (module_alloc), OTP-29.1.1.
    fn alloc(&self, atom: &Atom) -> *mut Module {
        let size = size_of::<Module>();
        let ptr = erts_alloc_fnf(ErtsAlcType::MODULE, size)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::MODULE, size))
            .as_ptr()
            .cast::<Module>();
        // SAFETY: this is a fresh, word-aligned allocation large enough for Module.
        unsafe { ptr.write(Module::new(*atom)) };
        ptr
    }

    // Port of module.c (module_free), OTP-29.1.1.
    fn free(&self, obj: *mut Module) {
        erts_free(ErtsAlcType::MODULE, NonNull::new(obj.cast::<u8>()).unwrap());
    }
}

pub(super) fn on_load(module: &Module) -> Option<&ModuleInstance> {
    let pending = module.on_load.load(Ordering::Relaxed);
    // SAFETY: the pending instance remains live while its on_load runs. Moving it to current
    // or to purge is serialized by the code permissions and the old-code lock.
    unsafe { pending.as_ref() }
}

// Port of erts/emulator/beam/beam_load.c:309 (erts_finish_loading), OTP-29.1.1.
pub(super) fn alloc_on_load(instance: ModuleInstance) -> *mut ModuleInstance {
    let size = size_of::<ModuleInstance>();
    let ptr = erts_alloc_fnf(ErtsAlcType::PREPARED_CODE, size)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::PREPARED_CODE, size))
        .as_ptr()
        .cast::<ModuleInstance>();
    // SAFETY: this is a fresh, word-aligned allocation large enough for ModuleInstance.
    unsafe { ptr.write(instance) };
    ptr
}

pub(super) fn take_on_load(module: &Module) -> Option<ModuleInstance> {
    let pending = module.on_load.swap(std::ptr::null_mut(), Ordering::Relaxed);
    let ptr = NonNull::new(pending)?;
    // SAFETY: only the permission holder moves the pending instance out of the selected
    // entry. Other code indexes cannot read this instance after the code barrier.
    let instance = unsafe { ptr.as_ptr().read() };
    erts_free(ErtsAlcType::PREPARED_CODE, ptr.cast());
    Some(instance)
}

pub(super) fn unload_nif(instance: &ModuleInstance) {
    if let Some(lib) = instance.nif() {
        crate::natives::nif::unload_nif(lib);
        instance.nif.store(std::ptr::null_mut(), Ordering::Relaxed);
    }
}

// Port of beam_bif_load.c (erts_internal_purge_module_2, complete), OTP-29.1.1.
pub(super) fn purge(
    instance: &ModuleInstance,
    code_ix: usize,
) -> Option<arinsal_term::LiteralAreaOwner> {
    let length = instance.code_length();
    // SAFETY: the purger holds code modification permission and the active old-code write lock.
    // Its preceding process-code checks and barrier exclude uses of this code. The live header
    // owns the area and `are_nifs` until this purge: this is the only transfer out of it.
    let literal_area = unsafe {
        let header =
            &*(instance.code_hdr() as *const arinsal_beamasm::common::beam_code::BeamCodeHeader);
        // `beam_load_finalize_code` moved `are_nifs` and the coverage tables to the header.
        if let Some(are_nifs) = NonNull::new(header.are_nifs as *mut u8) {
            arinsal_alloc::typed::erts_free(
                arinsal_alloc::typed::ErtsAlcType::PREPARED_CODE,
                are_nifs,
            );
        }
        arinsal_beamops::beam_load_purge_aux(header);
        NonNull::new(header.literal_area)
            .map(|address| arinsal_term::raw::take_literal_area(address))
    };
    crate::beam_catches::beam_catches_delmod(
        instance.catches.load(Ordering::Relaxed),
        instance.executable_region(),
        length,
        code_ix,
    );
    crate::native_bridge::unregister_native_module(instance.code_hdr());
    // Beyond erts: the optimizing tier forgets the instance with its code.
    let tier2 = crate::beamasm_integration::tier2::erts_tier2();
    crate::beamasm_integration::tier2::erts_tier2_purge(instance);
    let source = instance.tier2_source.load(Ordering::Relaxed);
    // SAFETY: purge uniquely releases the code allocation and its source reference.
    // Copies of this instance in staging indices borrow that same reference.
    let source = unsafe { std::sync::Arc::from_raw(source) };
    tier2
        .image_bytes
        .fetch_sub(source.retained_bytes() as u64, Ordering::Relaxed);
    crate::beamasm_integration::beamasm_purge_module(
        instance.executable_region(),
        instance.writable_region(),
        length,
    );
    literal_area
}

/// `module_tables`, `the_old_code_rwlocks` and `tot_module_bytes` of module.c.
pub(crate) struct ModuleTables {
    tables: [UnsafeCell<IndexTable<ModuleFunctions>>; ERTS_NUM_CODE_IX],
    pub(crate) old_code: [ErtsRwMtx; ERTS_NUM_CODE_IX],
    bytes: AtomicUsize,
}

// SAFETY: the module table is structurally changed only at the staging index under load
// permission. The code barrier lets every reader finish before an old index can be staged.
unsafe impl Sync for ModuleTables {}

impl ModuleTables {
    /// Initializes each index table and old-code lock (`init_module_table`).
    pub(crate) fn new() -> Self {
        Self {
            tables: std::array::from_fn(|_| {
                UnsafeCell::new(IndexTable::new(
                    ErtsAlcType::MODULE_TABLE,
                    "module_code",
                    MODULE_SIZE,
                    MODULE_LIMIT,
                    ModuleFunctions,
                ))
            }),
            old_code: std::array::from_fn(|_| ErtsRwMtx::new()),
            bytes: AtomicUsize::new(0),
        }
    }

    /// Atom lookup in the caller's current or exclusively held staging index.
    pub(crate) fn get(&self, atom: Atom, ix: usize) -> Option<&Module> {
        // SAFETY: the caller uses its running index until thread progress or owns staging.
        unsafe { &*self.tables[ix].get() }.get(&atom)
    }

    /// Looks up a module by creation order at the active code index.
    pub(super) fn lookup(&self, slot: usize, ix: usize) -> Option<&Module> {
        // SAFETY: the same index lifetime as get holds for sequential lookup.
        unsafe { &*self.tables[ix].get() }.lookup_published(slot)
    }

    /// `index_info(to, to_arg, &module_tables[ix])`, without a lock as `module_info`.
    pub(super) fn index_info(&self, ix: usize, to: &mut impl std::io::Write) {
        // SAFETY: as `len`: the table at `ix` is changed only while it is the staging index
        // under load permission, and `module_info` reads it as erts does, without a lock.
        unsafe { &*self.tables[ix].get() }.index_info(to);
    }

    /// Number of modules in an active or exclusively held staging index.
    pub(super) fn len(&self, ix: usize) -> usize {
        // SAFETY: the same index lifetime as get holds for the entry count.
        unsafe { &*self.tables[ix].get() }.num_entries() as usize
    }

    /// Inserts at the staging index under the code load permission (`put_module`).
    pub(crate) fn put(&self, atom: Atom, ix: usize) -> &Module {
        // SAFETY: the code load permission exclusively owns the staging table's structure.
        let table = unsafe { &mut *self.tables[ix].get() };
        let old_bytes = table.table_bytes() + table.num_entries() as usize * size_of::<Module>();
        let ix = table.put_entry(&atom).slot.index() as usize;
        let new_bytes = table.table_bytes() + table.num_entries() as usize * size_of::<Module>();
        self.bytes
            .fetch_add(new_bytes - old_bytes, Ordering::Relaxed);
        table.lookup_published(ix).expect("new or existing module")
    }

    /// Copies live instances into persistent slots and appends modules missing from staging.
    // Port of module.c (module_start_staging), OTP-29.1.1.
    pub(crate) fn start_staging(&self, active: usize, staging: usize) -> usize {
        let existing = self.len(staging);
        let entries = self.len(active);
        debug_assert!(existing <= entries);
        for i in 0..existing {
            let source = self.lookup(i, active).expect("active module");
            let target = self.lookup(i, staging).expect("staging module");
            debug_assert_eq!(source.module, target.module);
            target.copy_code_from(source);
        }
        for i in existing..entries {
            let source = self.lookup(i, active).expect("active module");
            self.put(source.module, staging).copy_code_from(source);
        }
        entries
    }

    /// Frees module entries allocated after `module_start_staging` on abort.
    // Port of module.c (module_end_staging), OTP-29.1.1.
    pub(crate) fn end_staging(&self, ix: usize, entries_at_start: usize, commit: bool) {
        if !commit {
            // SAFETY: the abort runs under load permission before staging is ever published.
            let table = unsafe { &mut *self.tables[ix].get() };
            let old_bytes =
                table.table_bytes() + table.num_entries() as usize * size_of::<Module>();
            table.erase_latest_from(entries_at_start);
            let new_bytes =
                table.table_bytes() + table.num_entries() as usize * size_of::<Module>();
            self.bytes
                .fetch_sub(old_bytes - new_bytes, Ordering::Relaxed);
        }
    }

    /// Bytes added by module entries and table growth (`module_table_sz`).
    pub(super) fn bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;

    #[test]
    fn module_staging_preserves_existing_entries_and_truncates_only_new_entries() {
        let _vm = crate::boot::test_node();
        let ix = crate::code_ix::erts_active_code_ix();
        let erlang = super::super::erts_get_module("erlang", ix).unwrap();
        let erts_internal = super::super::erts_get_module("erts_internal", ix).unwrap();
        let erlang_code = erlang.curr().unwrap().code_hdr();
        let internal_code = erts_internal.curr().unwrap().code_hdr();
        let tables = ModuleTables::new();
        let module = erlang.module;
        let active = tables.put(module, 0);
        active.old.copy_from(erts_internal.curr().unwrap());
        active.curr.copy_from(erlang.curr().unwrap());
        let preexisting = tables.put(module, 1);
        for i in 1..300 {
            let entry = tables.put(Atom(module.0 + i), 0);
            assert_eq!(entry.slot.index(), i as i32);
        }

        let start = tables.start_staging(0, 1);
        assert_eq!(start, 300);
        let staged = tables.get(module, 1).unwrap();
        assert!(std::ptr::eq(staged, preexisting));
        assert!(!std::ptr::eq(staged, active));
        assert_eq!(staged.curr().unwrap().code_hdr(), erlang_code);
        assert_eq!(staged.old().unwrap().code_hdr(), internal_code);
        for i in 0..start {
            assert_eq!(
                tables.lookup(i, 1).unwrap().module,
                Atom(module.0 + i as u32)
            );
        }

        staged.make_current_old();
        assert!(staged.curr().is_none());
        assert_eq!(staged.old().unwrap().code_hdr(), erlang_code);
        assert_eq!(active.curr().unwrap().code_hdr(), erlang_code);
        assert_eq!(active.old().unwrap().code_hdr(), internal_code);
        let new = Atom(2000);
        tables.put(new, 1);
        tables.end_staging(1, start, false);
        assert!(tables.get(new, 1).is_none());
        assert_eq!(tables.len(1), start);

        tables.start_staging(0, 1);
        assert!(std::ptr::eq(tables.get(module, 1).unwrap(), preexisting));
        assert_eq!(staged.curr().unwrap().code_hdr(), erlang_code);
        assert_eq!(staged.old().unwrap().code_hdr(), internal_code);
        assert_eq!(tables.put(new, 1).slot.index(), start as i32);
    }

    #[test]
    fn module_tables_allocate_from_ll_alloc() {
        crate::boot::test_init_atoms();
        let ll_before = arinsal_alloc::typed::allocator_blocks_bytes("ll_alloc").unwrap();
        let tables = ModuleTables::new();
        let ll_after_init = arinsal_alloc::typed::allocator_blocks_bytes("ll_alloc").unwrap();
        assert!(
            ll_after_init > ll_before,
            "ModuleTables::new should allocate MODULE_TABLE blocks in ll_alloc"
        );
        assert_eq!(tables.bytes(), 0);

        for i in 1..=200u32 {
            tables.put(Atom(i), 0);
        }
        let ll_after_put = arinsal_alloc::typed::allocator_blocks_bytes("ll_alloc").unwrap();
        let delta_ll = ll_after_put - ll_after_init;
        let reported = tables.bytes() as u64;
        assert!(
            delta_ll >= reported,
            "ll_alloc delta ({delta_ll}) must cover reported module_table_sz ({reported})"
        );
        // Header overhead is ~8 bytes per block, well below a second copy of the table bytes.
        assert!(
            delta_ll < reported + reported / 4,
            "ll_alloc delta ({delta_ll}) should not double-count module_table_sz ({reported})"
        );
    }
}
