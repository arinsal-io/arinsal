//! Hash access for the owner-synchronized IndexTable of index.c, OTP-29.1.1.

use super::{Hash, HashFunctions, INDEX_PAGE_MASK, IndexEntry, IndexSlot, IndexTable, WORD};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc};
use std::sync::atomic::AtomicPtr;

// SAFETY: the table owns its `seg_table` vector and pages, as index.c's `IndexTable` does. They
// are written only by `index_put_entry` under the owner's write lock and read atomically.
unsafe impl<F: HashFunctions + Send> Send for IndexTable<F> {}

impl<F: HashFunctions<Entry: IndexEntry>> IndexTable<F> {
    /// `t->seg_table[seg]` of a writer below `limit`.
    // Port of erts/emulator/beam/index.c (index_put_entry), OTP-29.1.1.
    pub(super) fn seg_slot(&self, seg: usize) -> &AtomicPtr<*mut IndexSlot> {
        debug_assert!(seg < (self.limit as usize).div_ceil(super::INDEX_PAGE_SIZE));
        // SAFETY: `index_put_entry` exits before `entries` reaches `limit`, so `seg` lies in the
        // live `seg_table` vector; every access to the slot is atomic.
        unsafe { AtomicPtr::from_ptr(self.seg_table.wrapping_add(seg)) }
    }

    /// `page[ix & INDEX_PAGE_MASK]` of a page `index_put_entry` allocated.
    // Port of erts/emulator/beam/index.c (index_put_entry), OTP-29.1.1.
    pub(super) fn page_slot(&self, page: *mut *mut IndexSlot, ix: usize) -> &AtomicPtr<IndexSlot> {
        // SAFETY: the mask bounds the index to the page's `INDEX_PAGE_SIZE` slots; every access
        // to the slot is atomic.
        unsafe { AtomicPtr::from_ptr(page.wrapping_add(ix & INDEX_PAGE_MASK)) }
    }
}

/// `erts_alloc(type, sizeof(T))`, then the entry initialized before publication.
// Port of erts/emulator/beam/atom.c (atom_alloc) and erl_node_tables.c (node_table_alloc),
// OTP-29.1.1.
pub(crate) fn alloc_entry<T>(ty: ErtsAlcType, init: impl FnOnce() -> T) -> *mut T {
    const { assert!(std::mem::align_of::<T>() <= WORD) };
    let ptr = erts_alloc(ty, std::mem::size_of::<T>())
        .cast::<T>()
        .as_ptr();
    let value = init();
    // SAFETY: the allocator's blocks are word aligned and this one is sized for T; it has yet
    // to be published.
    unsafe { ptr.write(value) };
    ptr
}

impl<F: HashFunctions<Entry: IndexEntry>> IndexTable<F> {
    /// `&t->htable` for a reader.
    pub(crate) fn hash(&self) -> &Hash<F> {
        // SAFETY: this table is !Sync. Its owner shares it only with the lock it keeps beside
        // the table held around hash access (`atom_table_lock`, the staging lock), or with
        // every other thread suspended (crash dump), so no writer runs while this lives.
        unsafe { &*self.htable.get() }
    }

    /// Port of index.c (index_put_entry) for a staged writer. Index enumeration can run
    /// concurrently because it only uses the independently published segment slots.
    ///
    /// # Safety
    /// The caller excludes structural readers and all other writers of the hash.
    pub(crate) unsafe fn put_entry_shared(&self, tmpl: &F::Template<'_>) -> &F::Entry {
        // SAFETY: the caller holds the lock for this hash and leaves the index shared.
        let htable = unsafe { &mut *self.htable.get() };
        let obj = htable.put(tmpl);
        self.publish_entry(htable.name(), obj)
    }
}

impl<F: HashFunctions<Entry: IndexEntry>> IndexTable<F> {
    /// Port of index.c (index_erase_latest_from) for a writer of a shared table.
    ///
    /// # Safety
    /// The caller holds the owner's write lock, which excludes every other reader and writer
    /// of the hash.
    pub(crate) unsafe fn erase_latest_from_shared(&self, from_ix: usize) {
        // SAFETY: the caller holds the owner's write lock.
        let htable = unsafe { &mut *self.htable.get() };
        let entries = self.num_entries() as usize;
        if from_ix < entries {
            for ix in from_ix..entries {
                let obj =
                    std::ptr::from_ref(self.lookup_published(ix).expect("index entry")).cast_mut();
                htable.erase(obj);
            }
            let from_ix = i32::try_from(from_ix).expect("index below entries");
            self.entries
                .store(from_ix, std::sync::atomic::Ordering::Release);
        } else {
            debug_assert_eq!(from_ix, entries);
        }
    }

    /// Port of index.c:119 (index_erase_latest_from) for the table's only user.
    pub fn erase_latest_from(&mut self, from_ix: usize) {
        // SAFETY: `&mut self` excludes every other reader and writer of the hash.
        unsafe { self.erase_latest_from_shared(from_ix) }
    }
}
