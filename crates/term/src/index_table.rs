//! Chained hash and index table. Port of `erts/emulator/beam/hash.c`, `hash.h`, `index.c`
//! and `index.h`, OTP-29.1.1.
//!
//! `Hash` is `hash.c`, which lives in `arinsal_alloc::hash` (the magic reference table that
//! `erts_bin_free` maintains is a hash.c table). `IndexTable` is `index.c`: that hash plus `seg_table`, a two-level array that
//! maps an index back to its entry, so readers reach entry `i` without a lock.
//!
//! Entries start with an `IndexSlot` (`HashBucket` + `index`), are allocated by the table's
//! `HashFunctions` through `erts_alloc`, and are linked by address, exactly as the C objects are
//! linked by pointer. All raw-address access of the atom table lives in this module.
//!
//! As in index.c, the table has no lock of its own: its owner keeps one beside it
//! (`atom_table_lock` in atom.c, the staging lock in erl_code_staged.h) and holds it around
//! every hash access.

use std::cell::UnsafeCell;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicI32, Ordering};

use arinsal_alloc::hash::entry_ref;
pub use arinsal_alloc::hash::{Hash, HashBucket, HashEntry, HashFunctions, HashValue};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc, erts_free};

#[allow(unsafe_code)]
mod raw;
pub(crate) use raw::alloc_entry;

/// `INDEX_PAGE_SHIFT` (index.h).
pub(crate) const INDEX_PAGE_SHIFT: usize = 10;
/// `INDEX_PAGE_SIZE` (index.h).
pub(crate) const INDEX_PAGE_SIZE: usize = 1 << INDEX_PAGE_SHIFT;
/// `INDEX_PAGE_MASK` (index.h).
pub(crate) const INDEX_PAGE_MASK: usize = INDEX_PAGE_SIZE - 1;
const WORD: usize = std::mem::size_of::<u64>();

/// `IndexSlot` (index.h): the first member of every entry of an index table.
#[repr(C)]
pub struct IndexSlot {
    bucket: HashBucket,
    index: AtomicI32,
}

impl IndexSlot {
    /// A slot with `index == -1`, the state of an entry that `index_put_entry` has not published.
    pub const fn new() -> Self {
        Self {
            bucket: HashBucket::new(),
            index: AtomicI32::new(-1),
        }
    }

    /// The stored hash value (`slot.bucket.hvalue`).
    #[inline(always)]
    pub(crate) fn hvalue(&self) -> HashValue {
        self.bucket.hvalue()
    }

    /// The published index, -1 before `index_put_entry` assigned one.
    #[inline(always)]
    pub fn index(&self) -> i32 {
        self.index.load(Ordering::Relaxed)
    }

    /// Return an erased slot to the pool of unused slots in its staged object.
    pub(crate) fn reset(&self) {
        self.index.store(-1, Ordering::Relaxed);
    }
}

impl Default for IndexSlot {
    fn default() -> Self {
        Self::new()
    }
}

/// An object stored in an [`IndexTable`]: `#[repr(C)]` with an [`IndexSlot`] as its first field.
pub trait IndexEntry: HashEntry {
    /// The leading slot.
    fn slot(&self) -> &IndexSlot;
}

/// `IndexTable` (index.h). `seg_table` is the vector of `ceil(limit / INDEX_PAGE_SIZE)` page
/// pointers, each page `INDEX_PAGE_SIZE` `IndexSlot *`. Lock-free readers load both levels
/// atomically; `index_put_entry` stores them atomically before it publishes `entries`.
pub struct IndexTable<F: HashFunctions> {
    /// `t->htable`, which holds the table's `fun` and `name`; reached under the owner's lock.
    htable: UnsafeCell<Hash<F>>,
    ty: ErtsAlcType,
    size: AtomicI32,
    limit: i32,
    entries: AtomicI32,
    /// `IndexSlot ***seg_table`.
    seg_table: *mut *mut *mut IndexSlot,
}

impl<F: HashFunctions<Entry: IndexEntry>> IndexTable<F> {
    /// Port of index.c:52 (erts_index_init) for a table whose owner provides synchronization.
    pub fn new(ty: ErtsAlcType, name: &'static str, size: i32, limit: i32, fun: F) -> Self {
        Self::init(
            ty,
            limit,
            UnsafeCell::new(Hash::init(ty, name, 3 * size / 4, fun)),
        )
    }

    /// Port of index.c:116 (index_get).
    pub fn get(&self, tmpl: &F::Template<'_>) -> Option<&F::Entry> {
        self.hash().get(tmpl)
    }

    /// Port of index.c:78 (index_put_entry).
    pub fn put_entry(&mut self, tmpl: &F::Template<'_>) -> &F::Entry {
        let htable = self.htable.get_mut();
        let obj = htable.put(tmpl);
        let name = htable.name();
        self.publish_entry(name, obj)
    }

    /// `index_info(to, arg, t)`: `=hash_table:<name>` then `=index_table:<name>`.
    // Port of erts/emulator/beam/index.c (index_info), OTP-29.1.1.
    pub fn index_info(&self, to: &mut impl std::io::Write) {
        let hash = self.hash();
        hash.hash_info(to);
        drop(writeln!(to, "=index_table:{}", hash.name()));
        drop(writeln!(to, "size: {}", self.size.load(Ordering::Relaxed)));
        drop(writeln!(to, "limit: {}", self.limit));
        drop(writeln!(
            to,
            "entries: {}",
            self.entries.load(Ordering::Relaxed)
        ));
    }

    /// `hash_info(to, arg, &t->htable)`.
    pub fn hash_info(&self, to: &mut impl std::io::Write) {
        self.hash().hash_info(to);
    }

    /// Port of index.c:44 (index_table_sz) and hash.c:101 (hash_table_sz), excluding stored objects.
    pub fn table_bytes(&self) -> usize {
        size_of::<Self>()
            + self.size.load(Ordering::Relaxed) as usize * size_of::<usize>()
            + self.hash().bucket_bytes()
            + self.hash().name().len()
            + 1
    }
}

impl<F: HashFunctions<Entry: IndexEntry>> IndexTable<F> {
    // Port of erts/emulator/beam/index.c (erts_index_init), OTP-29.1.1.
    fn init(ty: ErtsAlcType, limit: i32, htable: UnsafeCell<Hash<F>>) -> Self {
        let base_size = (limit as usize).div_ceil(INDEX_PAGE_SIZE) * size_of::<*mut IndexSlot>();
        Self {
            htable,
            ty,
            size: AtomicI32::new(0),
            limit,
            entries: AtomicI32::new(0),
            seg_table: erts_alloc(ty, base_size).as_ptr().cast(),
        }
    }

    /// `erts_index_lookup(t, ix)` for an index below `erts_index_num_entries(t)`, without any
    /// lock; `None` for an index not published.
    ///
    /// `entries` is advanced only after `index_put_entry` publishes both pointers.
    // Port of erts/emulator/beam/index.h:79 (erts_index_lookup, erts_index_num_entries),
    // OTP-29.1.1.
    #[inline(always)]
    pub fn lookup_published(&self, ix: usize) -> Option<&F::Entry> {
        if ix >= self.entries.load(Ordering::Acquire) as usize {
            return None;
        }
        Some(crate::raw::index_lookup_published(self.seg_table, ix))
    }

    /// `erts_index_lookup(t, ix)` for an index the caller holds (an atom of a term): no
    /// bound check, as erts.
    // Port of erts/emulator/beam/index.h:79 (erts_index_lookup), OTP-29.1.1.
    #[inline(always)]
    pub fn erts_index_lookup(&self, ix: usize) -> &F::Entry {
        debug_assert!(ix < self.entries.load(Ordering::Acquire) as usize);
        crate::raw::index_lookup_published(self.seg_table, ix)
    }

    /// Port of index.h:90 (erts_index_num_entries).
    pub fn num_entries(&self) -> i32 {
        self.entries.load(Ordering::Acquire)
    }

    /// Port of index.c:32 (`index_info`) counters: `size`, `limit`, `entries`.
    pub(crate) fn info(&self) -> (i32, i32, i32) {
        (
            self.size.load(Ordering::Relaxed),
            self.limit,
            self.entries.load(Ordering::Relaxed),
        )
    }

    /// The rest of `index_put_entry` after `hash_put(&t->htable, tmpl)`; `name` is
    /// `t->htable.name`.
    fn publish_entry(&self, name: &str, obj: *mut F::Entry) -> &F::Entry {
        let p = entry_ref::<F::Entry>(obj.cast::<HashBucket>());
        if p.slot().index() >= 0 {
            return p;
        }
        let ix = self.entries.load(Ordering::Relaxed);
        if ix >= self.size.load(Ordering::Relaxed) {
            if ix >= self.limit {
                index_exhausted(name, self.limit);
            }
            let sz = INDEX_PAGE_SIZE * size_of::<*mut IndexSlot>();
            let page = erts_alloc(self.ty, sz).as_ptr().cast::<*mut IndexSlot>();
            self.seg_slot((ix as usize) >> INDEX_PAGE_SHIFT)
                .store(page, Ordering::Release);
            self.size
                .fetch_add(1_i32 << INDEX_PAGE_SHIFT, Ordering::Relaxed);
        }
        p.slot().index.store(ix, Ordering::Relaxed);
        let page = self
            .seg_slot((ix as usize) >> INDEX_PAGE_SHIFT)
            .load(Ordering::Relaxed);
        self.page_slot(page, ix as usize)
            .store(obj.cast::<IndexSlot>(), Ordering::Release);
        self.entries.store(ix + 1, Ordering::Release);
        p
    }
}

fn index_exhausted(name: &str, limit: i32) -> ! {
    // Port of index.c:89 (`erts_exit(ERTS_DUMP_EXIT, ...)`).
    crate::erl_init::erts_exit(
        crate::erl_init::ExitMode::Dump,
        &format!("no more index entries in {name} (max={limit})"),
    )
}

/// `erts_free` of an entry [`alloc_entry`] returned, from `HashFunctions::free` inside
/// `hash_erase`. The entry has no drop glue to run.
pub(crate) fn free_entry<T>(ptr: *mut T, ty: ErtsAlcType) {
    const { assert!(!std::mem::needs_drop::<T>()) };
    erts_free(ty, NonNull::new(ptr.cast()).expect("a linked entry"));
}
