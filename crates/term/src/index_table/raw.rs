//! Hash access for the owner-synchronized IndexTable of index.c, OTP-29.1.1.

use super::{Hash, HashFunctions, INDEX_PAGE_MASK, IndexEntry, IndexTable, WORD};
use crate::raw::rwmtx_data::RwMtxData;
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType};
use std::sync::atomic::AtomicUsize;

impl<F: HashFunctions<Entry: IndexEntry>, H> IndexTable<F, H> {
    // Port of erts/emulator/beam/index.h (erts_index_lookup), OTP-29.1.1.
    pub(super) fn seg_word(&self, seg: usize) -> Option<&AtomicUsize> {
        if seg >= self.seg_len {
            return None;
        }
        // SAFETY: the live segment table has seg_len aligned atomic words.
        let slot = unsafe { (self.seg_table as *mut usize).add(seg) };
        // SAFETY: the slot stays live and is accessed atomically while the table is borrowed.
        Some(unsafe { AtomicUsize::from_ptr(slot) })
    }

    // Port of erts/emulator/beam/index.h (erts_index_lookup) and index.c (index_put_entry),
    // OTP-29.1.1.
    pub(super) fn page_slot(&self, page: usize, ix: usize) -> &AtomicUsize {
        // SAFETY: the mask bounds the index to the published page's aligned atomic slots.
        let slot = unsafe { (page as *mut usize).add(ix & INDEX_PAGE_MASK) };
        // SAFETY: the slot stays live and is accessed atomically while the table is borrowed.
        unsafe { AtomicUsize::from_ptr(slot) }
    }
}

/// Allocate an index entry and initialize it before publication.
// Port of erts/emulator/beam/atom.c (atom_alloc) and erl_node_tables.c (node_table_alloc),
// OTP-29.1.1.
pub(crate) fn alloc_entry<T>(ty: ErtsAlcType, init: impl FnOnce() -> T) -> *mut T {
    const { assert!(std::mem::align_of::<T>() <= WORD) };
    let words = std::mem::size_of::<T>().div_ceil(WORD);
    let block = AllocBlock::new(ty, words);
    let value = init();
    let ptr = block.into_raw().as_ptr().cast::<T>();
    // SAFETY: the allocation is sized and aligned for T and has yet to be published.
    unsafe { ptr.write(value) };
    ptr
}

impl<F: HashFunctions<Entry: IndexEntry>> IndexTable<F> {
    pub(super) fn hash(&self) -> &Hash {
        // SAFETY: this table is !Sync. The staged owner synchronizes access to its hash.
        unsafe { &*self.htable.get() }
    }

    /// Port of index.c (index_put_entry) for a staged writer. Index enumeration can run
    /// concurrently because it only uses the independently published segment slots.
    ///
    /// # Safety
    /// The caller excludes structural readers and all other writers of the hash.
    pub(crate) unsafe fn put_entry_shared(&self, tmpl: &F::Template<'_>) -> &F::Entry {
        // SAFETY: the caller holds the lock for this hash and leaves the index shared.
        let obj = unsafe { &mut *self.htable.get() }.put(&self.fun, tmpl);
        self.publish_entry(obj)
    }
}

impl<F: HashFunctions<Entry: IndexEntry>> IndexTable<F, RwMtxData<Hash>> {
    /// The hash without the table lock: `atom_info` skips `atom_read_lock` while crash dumping.
    pub(crate) fn hash_crash_dumping(&self) -> &Hash {
        // SAFETY: the caller is the crash-dumping thread; every other scheduler and thread is
        // suspended (erl_crash_dump.c sys_thr_suspend scheme), so no writer changes the hash
        // while this shared reference lives, as erts reads `erts_atom_table` unlocked then.
        unsafe { &*self.htable.data_ptr() }
    }
}
