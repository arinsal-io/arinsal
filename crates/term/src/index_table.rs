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
//! Deviation from the C structure: erts keeps the table lock (`atom_table_lock`) beside the
//! table. Rust cannot hand out `&mut Hash` without a guard type, so the lock owns the `Hash` and
//! `IndexTable` returns its read and write guards; the lock itself is the same frequent-read
//! rwmtx.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};

pub use arinsal_alloc::hash::{Hash, HashBucket, HashEntry, HashFunctions, HashValue};
use arinsal_alloc::hash::{alloc_zeroed, entry_ref, free_words};
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType};

use crate::raw::rwmtx_data::{RwMtxData, RwMtxReadGuard, RwMtxWriteGuard};

mod raw;

/// `INDEX_PAGE_SHIFT` (index.h).
pub(crate) const INDEX_PAGE_SHIFT: usize = 10;
/// `INDEX_PAGE_SIZE` (index.h).
pub(crate) const INDEX_PAGE_SIZE: usize = 1 << INDEX_PAGE_SHIFT;
const INDEX_PAGE_MASK: usize = INDEX_PAGE_SIZE - 1;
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

/// `IndexTable` (index.h). `seg_table` is the address of `ceil(limit / INDEX_PAGE_SIZE)` words,
/// each the address of a page of `INDEX_PAGE_SIZE` entry addresses.
pub struct IndexTable<F: HashFunctions, H = UnsafeCell<Hash>> {
    fun: F,
    ty: ErtsAlcType,
    name: &'static str,
    htable: H,
    size: AtomicI32,
    limit: i32,
    entries: AtomicI32,
    seg_table: usize,
    seg_len: usize,
}

impl<F: HashFunctions<Entry: IndexEntry>> IndexTable<F> {
    /// Port of index.c:52 (erts_index_init) for a table whose owner provides synchronization.
    pub fn new(ty: ErtsAlcType, name: &'static str, size: i32, limit: i32, fun: F) -> Self {
        Self::init(
            ty,
            name,
            limit,
            fun,
            UnsafeCell::new(Hash::init(ty, name, 3 * size / 4)),
        )
    }

    /// Port of index.c:116 (index_get).
    pub fn get(&self, tmpl: &F::Template<'_>) -> Option<&F::Entry> {
        self.hash().get(&self.fun, tmpl)
    }

    /// Port of index.c:78 (index_put_entry).
    pub fn put_entry(&mut self, tmpl: &F::Template<'_>) -> &F::Entry {
        let addr = self.htable.get_mut().put(&self.fun, tmpl);
        self.publish_entry(addr)
    }

    /// Port of index.c:119 (index_erase_latest_from).
    pub fn erase_latest_from(&mut self, from_ix: usize) {
        let entries = self.num_entries() as usize;
        debug_assert!(from_ix <= entries);
        for ix in from_ix..entries {
            let addr = self.lookup(ix).expect("index entry") as *const F::Entry as usize;
            self.htable.get_mut().erase(&self.fun, addr);
        }
        self.entries.store(from_ix as i32, Ordering::Release);
    }

    /// `index_info(to, arg, t)`: `=hash_table:<name>` then `=index_table:<name>`.
    // Port of erts/emulator/beam/index.c (index_info), OTP-29.1.1.
    pub fn index_info(&self, to: &mut impl std::io::Write) {
        self.print_index_info(self.hash(), to);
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
            + self.name.len()
            + 1
    }
}

impl<F: HashFunctions<Entry: IndexEntry>> IndexTable<F, RwMtxData<Hash>> {
    /// Port of index.c:52 (erts_index_init). `size` is the expected number of entries.
    pub(crate) fn new_locked(
        ty: ErtsAlcType,
        name: &'static str,
        size: i32,
        limit: i32,
        fun: F,
    ) -> Self {
        Self::init(
            ty,
            name,
            limit,
            fun,
            RwMtxData::new(Hash::init(ty, name, 3 * size / 4)),
        )
    }

    /// `index_put_entry` before the table is shared: `init_atom_table` puts the predefined atoms
    /// without `atom_write_lock`.
    // Port of erts/emulator/beam/atom.c (init_atom_table), OTP-29.1.1.
    pub(crate) fn put_entry_unshared(&mut self, tmpl: &F::Template<'_>) -> &F::Entry {
        let addr = self.htable.get_mut().put(&self.fun, tmpl);
        self.publish_entry(addr)
    }

    /// `atom_read_lock`.
    pub(crate) fn read(&self) -> IndexReadGuard<'_, F> {
        IndexReadGuard {
            table: self,
            hash: self.htable.read(),
        }
    }

    /// `atom_write_lock`.
    pub(crate) fn write(&self) -> IndexWriteGuard<'_, F> {
        IndexWriteGuard {
            table: self,
            hash: self.htable.write(),
        }
    }
}

impl<F: HashFunctions<Entry: IndexEntry>, H> IndexTable<F, H> {
    fn init(ty: ErtsAlcType, name: &'static str, limit: i32, fun: F, htable: H) -> Self {
        let seg_len = (limit as usize).div_ceil(INDEX_PAGE_SIZE);
        Self {
            fun,
            ty,
            name,
            htable,
            size: AtomicI32::new(0),
            limit,
            entries: AtomicI32::new(0),
            seg_table: alloc_zeroed(ty, seg_len),
            seg_len,
        }
    }

    /// The table's callbacks.
    pub fn fun(&self) -> &F {
        &self.fun
    }

    /// The table name (`t->htable.name`).
    pub(crate) fn name(&self) -> &'static str {
        self.name
    }

    /// Base pointer of the two-level index segment array (`t->seg_table`).
    // Port of erts/emulator/beam/index.h:48 (`IndexTable.seg_table`), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn seg_table_ptr(&self) -> *const AtomicUsize {
        self.seg_table as *const AtomicUsize
    }

    fn seg_word(&self, seg: usize) -> Option<&AtomicUsize> {
        if seg >= self.seg_len {
            return None;
        }
        // SAFETY: `seg_table` is a live, never freed array of `seg_len` aligned words and `seg` is
        // in range; every access to its words is atomic.
        Some(unsafe { AtomicUsize::from_ptr((self.seg_table as *mut usize).add(seg)) })
    }

    /// Port of index.h:81 (erts_index_lookup): the entry published at `ix`, without any lock. The
    /// writer publishes the entry address before it advances `entries`, and pages are zero until
    /// then, so an index that was never assigned is `None`.
    #[inline(always)]
    pub(crate) fn lookup(&self, ix: usize) -> Option<&F::Entry> {
        let page = self
            .seg_word(ix >> INDEX_PAGE_SHIFT)?
            .load(Ordering::Acquire);
        if page == 0 {
            return None;
        }
        // SAFETY: a nonzero page word is a page of `INDEX_PAGE_SIZE` words that is never freed;
        // the mask keeps the offset inside it; its words are atomics.
        let slot = unsafe { AtomicUsize::from_ptr((page as *mut usize).add(ix & INDEX_PAGE_MASK)) };
        let addr = slot.load(Ordering::Acquire);
        if addr == 0 {
            None
        } else {
            Some(entry_ref::<F::Entry>(addr))
        }
    }

    /// Look up an already-published entry without checking the segment and slot pointers.
    ///
    /// `entries` is advanced only after `index_put_entry` publishes both pointers, matching
    /// `erts_index_lookup` for an index carried by a valid atom term.
    #[inline(always)]
    pub fn lookup_published(&self, ix: usize) -> Option<&F::Entry> {
        if ix >= self.entries.load(Ordering::Acquire) as usize {
            return None;
        }
        Some(crate::raw::index_lookup_published(
            self.seg_table as *const AtomicUsize,
            ix,
            INDEX_PAGE_SHIFT,
        ))
    }

    /// Port of index.h:90 (erts_index_num_entries).
    pub fn num_entries(&self) -> i32 {
        self.entries.load(Ordering::Acquire)
    }

    /// `index_info` over the table's hash `hash`, read under the caller's lock or while crash
    /// dumping.
    // Port of erts/emulator/beam/index.c (index_info), OTP-29.1.1.
    pub(crate) fn print_index_info(&self, hash: &Hash, to: &mut impl std::io::Write) {
        hash.hash_info(to);
        let _ = writeln!(to, "=index_table:{}", hash.name());
        let _ = writeln!(to, "size: {}", self.size.load(Ordering::Relaxed));
        let _ = writeln!(to, "limit: {}", self.limit);
        let _ = writeln!(to, "entries: {}", self.entries.load(Ordering::Relaxed));
    }

    /// Port of index.c:32 (`index_info`) counters: `size`, `limit`, `entries`.
    pub(crate) fn info(&self) -> (i32, i32, i32) {
        (
            self.size.load(Ordering::Relaxed),
            self.limit,
            self.entries.load(Ordering::Relaxed),
        )
    }

    fn publish_entry(&self, addr: usize) -> &F::Entry {
        let p = entry_ref::<F::Entry>(addr);
        if p.slot().index() >= 0 {
            return p;
        }
        let ix = self.entries.load(Ordering::Relaxed);
        if ix >= self.size.load(Ordering::Relaxed) {
            if ix >= self.limit {
                index_exhausted(self.name, self.limit);
            }
            let page = alloc_zeroed(self.ty, INDEX_PAGE_SIZE);
            self.seg_word((ix as usize) >> INDEX_PAGE_SHIFT)
                .expect("segment table covers the limit")
                .store(page, Ordering::Release);
            self.size
                .fetch_add(INDEX_PAGE_SIZE as i32, Ordering::Relaxed);
        }
        p.slot().index.store(ix, Ordering::Relaxed);
        let page = self
            .seg_word((ix as usize) >> INDEX_PAGE_SHIFT)
            .expect("segment table covers the limit")
            .load(Ordering::Relaxed);
        // SAFETY: the single table writer owns the slot of the live page allocated above.
        unsafe { AtomicUsize::from_ptr((page as *mut usize).add((ix as usize) & INDEX_PAGE_MASK)) }
            .store(addr, Ordering::Release);
        self.entries.store(ix + 1, Ordering::Release);
        p
    }
}

/// Holder of the read side of the table lock.
pub(crate) struct IndexReadGuard<'a, F: HashFunctions> {
    table: &'a IndexTable<F, RwMtxData<Hash>>,
    hash: RwMtxReadGuard<'a, Hash>,
}

impl<F: HashFunctions<Entry: IndexEntry>> IndexReadGuard<'_, F> {
    /// Port of index.c:116 (index_get): the index of the matching entry, or -1.
    #[inline]
    pub(crate) fn get(&self, tmpl: &F::Template<'_>) -> i32 {
        match self.hash.get(&self.table.fun, tmpl) {
            Some(p) => p.slot().index(),
            None => -1,
        }
    }

    /// The hash under the lock.
    pub(crate) fn hash(&self) -> &Hash {
        &self.hash
    }
}

/// Holder of the write side of the table lock.
pub(crate) struct IndexWriteGuard<'a, F: HashFunctions> {
    table: &'a IndexTable<F, RwMtxData<Hash>>,
    hash: RwMtxWriteGuard<'a, Hash>,
}

impl<F: HashFunctions<Entry: IndexEntry>> IndexWriteGuard<'_, F> {
    /// Port of index.c:78 (index_put_entry).
    pub(crate) fn put_entry(&mut self, tmpl: &F::Template<'_>) -> &F::Entry {
        let t = self.table;
        let addr = self.hash.put(&t.fun, tmpl);
        t.publish_entry(addr)
    }

    /// Port of index.c:119 (index_erase_latest_from).
    pub(crate) fn erase_latest_from(&mut self, from_ix: usize) {
        let t = self.table;
        let entries = t.entries.load(Ordering::Relaxed);
        if from_ix < entries as usize {
            for ix in from_ix..entries as usize {
                let addr = t.lookup(ix).map(|obj| obj as *const F::Entry as usize);
                if let Some(addr) = addr {
                    self.hash.erase(&t.fun, addr);
                }
            }
            t.entries.store(from_ix as i32, Ordering::Release);
        }
    }
}

fn index_exhausted(name: &str, limit: i32) -> ! {
    // Port of index.c:89 (`erts_exit(ERTS_DUMP_EXIT, ...)`).
    crate::erl_init::erts_exit(
        crate::erl_init::ExitMode::Dump,
        &format!("no more index entries in {name} (max={limit})"),
    )
}

/// Allocate one entry of `T` from `ty`; the caller initialises it with `write`.
pub(crate) fn alloc_entry<T>(ty: ErtsAlcType) -> *mut T {
    let words = std::mem::size_of::<T>().div_ceil(WORD);
    let block = AllocBlock::new(ty, words).expect("erts_alloc: out of memory");
    block.into_raw().as_ptr().cast()
}

/// Initialise the entry returned by [`alloc_entry`].
pub(crate) fn init_entry<T>(ptr: *mut T, value: T) {
    // SAFETY: `ptr` is a fresh, word aligned allocation of at least `size_of::<T>()` bytes from
    // `alloc_entry` that no one else can see yet.
    unsafe { ptr.write(value) }
}

/// `erts_free` of an entry [`alloc_entry`] returned, from `HashFunctions::free` inside
/// `hash_erase`. The entry has no drop glue to run.
pub(crate) fn free_entry<T>(ptr: *mut T, ty: ErtsAlcType) {
    const { assert!(!std::mem::needs_drop::<T>()) };
    free_words(ty, ptr as usize, std::mem::size_of::<T>().div_ceil(WORD));
}
