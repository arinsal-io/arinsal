//! Hash table lookups without the table lock (docs/runtime/ets-lock-free-reads.md).
//!
//! erts/emulator/beam/erl_db_hash.c (db_get_hash, db_get_element_hash, db_member_hash) reads a
//! bucket under `RLOCK_HASH`. Here a reader takes no lock. Writers keep every lock of erts and,
//! when a reader can run beside them, change the table so that a reader sees either the old or
//! the new state, or finds out that it has to take the lock:
//! - a link of a bucket chain changes with one release store;
//! - a row is written in place only inside [`HashWriter::begin_update`] and
//!   [`HashWriter::end_update`], which make its version odd and even again;
//! - a change of several links runs inside a [`Sections`] section;
//! - unlinked rows and segments are freed after thread progress ([`RetireList`]).

use super::super::hash::HashNode;
use super::super::raw::hash_table::free_segment_nt;
use super::super::{DbTableCommon, EtsError};
use super::{
    FLAT_IMMED_BIT, HASH_DBTERM_OFFSET, HashDbTerm, StoredTerm, VERSION_MASK, VERSION_ONE,
};
use crate::db::db_alloc::erts_db_alc_mem_update;
use crate::db::flxctr::FlxCtr;
use crate::db::hash::HashBucket;
use crate::erl_process::erts_schedule_thr_prgr_later_cleanup_op;
use crate::erl_process::sched_data_key::erts_get_scheduler_data_ref;
use arinsal_term::raw::shared_words::{copy_shared_words, load_shared_word, store_shared_word};
use arinsal_term::raw::{copy_ets_element_shared, finish_shallow_copy};
use arinsal_term::{HeapAlloc, HeapWithOffHeap, ProcessHeapHandle, Term, TermBuilder};
use arinsal_thr_progress::ErtsThrPrgrLaterOp;
use std::cell::{OnceCell, UnsafeCell};
use std::marker::PhantomPinned;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering, fence};

/// `tb->hash.is_resizing` in bit 0, the number of open sections in the 11 bits above it and the
/// number of sections ever opened in the rest.
///
/// A section covers a change of the bucket array or of several links. A reader that found
/// nothing, or that collected the rows of a bag, trusts that only if no section was open or
/// opened meanwhile.
pub(in crate::db) struct Sections(AtomicU64);

const RESIZING: u64 = 1;
const OPEN_ONE: u64 = 1 << 1;
const OPEN_MASK: u64 = ((1 << 11) - 1) << 1;
const OPENED_ONE: u64 = 1 << 12;

/// Holds `is_resizing` until dropped (erts `done_resizing`).
pub(in crate::db) struct ResizeGuard<'a>(&'a Sections);

impl Drop for ResizeGuard<'_> {
    fn drop(&mut self) {
        self.0.0.fetch_and(!RESIZING, Ordering::Release);
    }
}

impl Sections {
    pub(in crate::db) const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    /// Try to become the one resizing thread.
    // Port of erts/emulator/beam/erl_db_hash.c (begin_resizing), OTP-29.1.1.
    pub(in crate::db) fn begin_resizing(&self) -> Option<ResizeGuard<'_>> {
        (self.0.load(Ordering::Acquire) & RESIZING == 0
            && self.0.fetch_or(RESIZING, Ordering::Acquire) & RESIZING == 0)
            .then(|| ResizeGuard(self))
    }

    /// Open a section before the first of its stores.
    #[inline]
    pub(in crate::db) fn open(&self) {
        self.0.fetch_add(OPEN_ONE + OPENED_ONE, Ordering::Relaxed);
        fence(Ordering::Release);
    }

    /// Close a section after the last of its stores.
    #[inline]
    pub(in crate::db) fn close(&self) {
        self.0.fetch_sub(OPEN_ONE, Ordering::Release);
    }

    /// Whether a section is open; exact under the table write lock.
    pub(in crate::db) fn is_open(&self) -> bool {
        self.0.load(Ordering::Relaxed) & OPEN_MASK != 0
    }

    /// The state a reader starts from, unless a section is open. The load is ordered after the
    /// release operation of any earlier unlock by this thread, as the lock of erts would be.
    #[inline(always)]
    pub(in crate::db) fn begin_read(&self) -> Option<u64> {
        let state = self.0.load(Ordering::SeqCst);
        (state & OPEN_MASK == 0).then_some(state | RESIZING)
    }

    /// Whether no section was opened since `begin_read` returned `state`.
    #[inline(always)]
    pub(in crate::db) fn unchanged(&self, state: u64) -> bool {
        fence(Ordering::Acquire);
        self.0.load(Ordering::Relaxed) | RESIZING == state
    }
}

/// The time in which several changes are made that are one for lookups, if any lookup can run
/// beside them. It must be dropped before the lock over the changes is released.
#[must_use]
pub(in crate::db) struct Section<'a>(Option<&'a Sections>);

impl<'a> Section<'a> {
    #[inline(always)]
    fn open_if(needed: bool, sections: &'a Sections) -> Self {
        Self(needed.then(|| {
            sections.open();
            sections
        }))
    }
}

impl Drop for Section<'_> {
    #[inline(always)]
    fn drop(&mut self) {
        if let Some(sections) = self.0 {
            sections.close();
        }
    }
}

/// A [`Section`] that opens before the first of the changes, if there is one.
pub(in crate::db) struct LazySection<'a> {
    sections: &'a Sections,
    counters: HashWriter<'a>,
    section: OnceCell<Section<'a>>,
}

impl<'a> LazySection<'a> {
    pub(in crate::db) fn new(sections: &'a Sections, counters: HashWriter<'a>) -> Self {
        Self {
            sections,
            counters,
            section: OnceCell::new(),
        }
    }

    /// The next store belongs to the section.
    #[inline(always)]
    pub(in crate::db) fn enter(&self) {
        self.section
            .get_or_init(|| self.counters.section(self.sections));
    }
}

/// The table counters of a hash table operation that changes objects, and whether lookups can
/// run beside it. The answer holds as long as the table lock is held.
#[derive(Clone, Copy)]
pub(in crate::db) struct HashWriter<'a> {
    counters: &'a FlxCtr,
    beside: Beside,
}

/// The lookups that can run beside a writer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Beside {
    Nothing,
    SetLookups,
    BagLookups,
}

impl std::ops::Deref for HashWriter<'_> {
    type Target = FlxCtr;

    #[inline(always)]
    fn deref(&self) -> &FlxCtr {
        self.counters
    }
}

/// `HashDbTerm.next` of a row. A caller that holds the lock of the bucket, or whose row is not in a
/// table, uses it as the `Option` it is; lookups load it with [`RowCursor`] alone.
#[repr(transparent)]
pub(in crate::db) struct ChainLink(UnsafeCell<Option<HashDbTerm>>);

// SAFETY: threads share the link through `link_word`; `deref` reads beside other loads only.
unsafe impl Sync for ChainLink {}

impl ChainLink {
    pub(in crate::db) const fn new() -> Self {
        Self(UnsafeCell::new(None))
    }
}

impl std::ops::Deref for ChainLink {
    type Target = Option<HashDbTerm>;

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        // SAFETY: all stores are made under the write lock of the bucket.
        unsafe { &*self.0.get() }
    }
}

impl std::ops::DerefMut for ChainLink {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.get_mut()
    }
}

/// A chain link as readers load it and writers store it.
#[inline(always)]
fn link_word<'a>(link: *const Option<HashDbTerm>) -> &'a AtomicPtr<HashNode> {
    // SAFETY: `Option<HashDbTerm>` is a nullable aligned pointer, in a table or a row that stays
    // allocated. While readers can run, every store to a link in a table goes through this word,
    // under the bucket's write lock.
    unsafe { AtomicPtr::from_ptr(link.cast_mut().cast()) }
}

/// A header word of a row that writers change while lookups without a lock load it.
#[repr(transparent)]
pub(in crate::db) struct RowWord(UnsafeCell<u64>, PhantomPinned);

// SAFETY: threads share the word through `atomic`; `get` is a load beside other loads only.
unsafe impl Sync for RowWord {}

impl RowWord {
    pub(in crate::db) const fn new(word: u64) -> Self {
        Self(UnsafeCell::new(word), PhantomPinned)
    }

    /// The word for a caller that holds the lock of the row, for reading or writing, or whose
    /// row is not in a table.
    #[inline(always)]
    pub(in crate::db) fn get(&self) -> u64 {
        // SAFETY: all stores are made under the write lock of the row.
        unsafe { *self.0.get() }
    }

    /// The word as lookups load it, and as it is stored while they can run.
    #[inline(always)]
    pub(in crate::db) fn atomic(&self) -> &AtomicU64 {
        // SAFETY: an aligned live word. No plain store is made while lookups can run.
        unsafe { AtomicU64::from_ptr(self.0.get()) }
    }

    /// Set the word of a row that no lookup can reach.
    #[inline(always)]
    pub(in crate::db) fn set(&mut self, word: u64) {
        *self.0.get_mut() = word;
    }
}

/// `*link = node`, visible to readers with all that was written to the node before.
#[inline(always)]
fn publish(link: &mut Option<HashDbTerm>, node: *mut HashNode) {
    link_word(ptr::from_mut(link)).store(node, Ordering::Release);
}

/// `*link = rest` inside a [`Sections`] section, whose opening orders all that was written to the
/// rows before. The caller owns what `link` named.
#[inline(always)]
pub(in crate::db) fn relink(link: &mut Option<HashDbTerm>, rest: Option<HashDbTerm>) {
    link_word(ptr::from_mut(link)).store(node_ptr(&rest), Ordering::Relaxed);
    std::mem::forget(rest);
}

/// `*link = NULL` as [`relink`]; the chain that was there belongs to the caller.
#[inline(always)]
pub(in crate::db) fn take_chain(link: &mut Option<HashDbTerm>) -> Option<HashDbTerm> {
    let head = link_word(ptr::from_mut(link)).load(Ordering::Relaxed);
    relink(link, None);
    NonNull::new(head).map(HashDbTerm::owning)
}

#[inline(always)]
fn node_ptr(link: &Option<HashDbTerm>) -> *mut HashNode {
    link.as_ref()
        .map_or(ptr::null_mut(), |row| row.ptr.as_ptr())
}

/// The rest of the chain at `link` becomes that of the new `object`, which `publish` then stores
/// to the link that owned it.
#[inline(always)]
fn adopt_chain(object: &mut HashDbTerm, link: &Option<HashDbTerm>) {
    // SAFETY: a second copy of the owner that `publish` replaces, or a retired row forgets,
    // without dropping it.
    unsafe { object.prefix.next.0.get().write(ptr::read(link)) };
}

impl<'a> HashWriter<'a> {
    #[inline(always)]
    pub(in crate::db) fn new(common: &'a DbTableCommon) -> Self {
        let concurrent = common.lookups_run_beside();
        Self {
            counters: &common.counters,
            beside: match concurrent {
                false => Beside::Nothing,
                true if common.is_bag() => Beside::BagLookups,
                true => Beside::SetLookups,
            },
        }
    }

    /// The writer of a table that no other thread knows.
    #[cfg(test)]
    pub(in crate::db) fn exclusive(counters: &'a FlxCtr) -> Self {
        Self {
            counters,
            beside: Beside::Nothing,
        }
    }

    #[inline(always)]
    pub(in crate::db) fn concurrent(self) -> bool {
        self.beside != Beside::Nothing
    }

    /// The changes made until the result is dropped are one for lookups.
    #[inline(always)]
    pub(in crate::db) fn section(self, sections: &Sections) -> Section<'_> {
        Section::open_if(self.concurrent(), sections)
    }

    /// [`Self::section`] for the removal of the objects of one key: only in a bag are there
    /// several.
    #[inline(always)]
    pub(in crate::db) fn removal_section(self, sections: &Sections) -> Section<'_> {
        Section::open_if(self.beside == Beside::BagLookups, sections)
    }

    /// `object->next = *link; *link = object`.
    #[inline(always)]
    pub(in crate::db) fn link_in(link: &mut Option<HashDbTerm>, mut object: HashDbTerm) {
        adopt_chain(&mut object, link);
        let node = object.ptr.as_ptr();
        std::mem::forget(object);
        publish(link, node);
    }

    /// Take the row out of its chain: `*link = row->next`, then `free_us` keeps it for
    /// `free_term_list`. Beside readers the row keeps its own link and is retired.
    // Port of erts/emulator/beam/erl_db_hash.c (db_erase_hash: the `*bp = b->next` step),
    // OTP-29.1.1.
    #[inline(always)]
    pub(in crate::db) fn unlink(
        self,
        link: &mut Option<HashDbTerm>,
        free_us: &mut Option<HashDbTerm>,
    ) {
        if self.concurrent() {
            self.unlink_beside_readers(link);
            return;
        }
        let mut node = link.take().expect("current hash link");
        *link = node.prefix.next.take();
        *node.prefix.next = free_us.take();
        *free_us = Some(node);
    }

    #[inline(never)]
    fn unlink_beside_readers(self, link: &mut Option<HashDbTerm>) {
        // The row's own copy of the pointer to its successor is only followed by readers.
        let row = link.as_ref().expect("current hash link");
        let (node, size) = (row.ptr, row.db_size_bytes());
        publish(link, node_ptr(&row.prefix.next));
        self.retire_row(node, size);
    }

    /// Put `object` in the place of the row at `link` and free that row.
    // Port of erts/emulator/beam/erl_db_hash.c (db_put_dbterm_hash, replace_dbterm), OTP-29.1.1.
    #[inline(always)]
    pub(in crate::db) fn replace(self, link: &mut Option<HashDbTerm>, mut object: HashDbTerm) {
        if self.concurrent() {
            let row = link.as_ref().expect("current hash link");
            let (node, size) = (row.ptr, row.db_size_bytes());
            adopt_chain(&mut object, &row.prefix.next);
            let new = object.ptr.as_ptr();
            std::mem::forget(object);
            publish(link, new);
            self.retire_row(node, size);
            return;
        }
        let mut node = link.take().expect("current hash link");
        *object.prefix.next = node.prefix.next.take();
        super::db_free_term(self.counters, node);
        *link = Some(object);
    }

    /// `db_free_term` of a row that was taken out of its chain.
    #[inline]
    pub(in crate::db) fn free_unlinked(self, row: HashDbTerm) {
        if self.concurrent() {
            let (node, size) = (row.ptr, row.db_size_bytes());
            std::mem::forget(row);
            self.retire_row(node, size);
        } else {
            super::db_free_term(self.counters, row);
        }
    }

    /// The table memory update of `db_free_term`; the block itself waits for thread progress.
    fn retire_row(self, node: NonNull<HashNode>, size: usize) {
        erts_db_alc_mem_update(self.counters, size, 0);
        RetireList::of_scheduler().retire_row(node);
    }

    /// `erts_db_free` of an unlinked segment, once no reader can be in it.
    pub(in crate::db) fn retire_segment(
        self,
        segment: *mut UnsafeCell<HashBucket>,
        slots: usize,
        bytes: usize,
    ) {
        erts_db_alc_mem_update(self.counters, bytes, 0);
        let segment = NonNull::new(segment).expect("a segment");
        RetireList::of_scheduler().retire_segment((segment, slots));
    }

    /// Hold the row at `link` against readers until [`Self::end_update`].
    #[inline(always)]
    pub(in crate::db) fn begin_update(self, link: &mut Option<HashDbTerm>, keypos: usize) {
        let row = link.as_mut().expect("the held row");
        if row.data.meta.get() & VERSION_MASK == VERSION_MASK - VERSION_ONE {
            self.renew(link, keypos);
        }
        Self::hold(link.as_mut().expect("the held row"));
    }

    /// Move a row whose version is used up to a new block, so that no reader can see a version
    /// twice.
    #[cold]
    #[inline(never)]
    fn renew(self, link: &mut Option<HashDbTerm>, keypos: usize) {
        let row = link.as_ref().expect("the held row");
        let hvalue = row.prefix.hvalue();
        let mut fresh: HashDbTerm =
            StoredTerm::copy_for_table(Some(self.counters), row.data.term(), false, keypos);
        fresh.prefix.set_hvalue(hvalue);
        self.replace(link, fresh);
    }

    /// Make the version of an even row odd.
    #[inline(always)]
    pub(in crate::db) fn hold(row: &mut HashDbTerm) {
        let version = row.data.meta.get() + VERSION_ONE;
        row.data.meta.atomic().store(version, Ordering::Relaxed);
        fence(Ordering::Release);
    }

    /// Let readers see a row again if it is held.
    #[inline(always)]
    pub(in crate::db) fn end_update(row: &mut StoredTerm) {
        let version = row.meta.get();
        if version & VERSION_ONE != 0 {
            row.meta
                .atomic()
                .store(version + VERSION_ONE, Ordering::Release);
        }
    }

    /// `replace_dbterm` beside readers: in place while the version is odd if the row keeps its
    /// size, with a new block otherwise.
    // Port of erts/emulator/beam/erl_db_hash.c (replace_dbterm), OTP-29.1.1.
    #[inline(never)]
    pub(in crate::db) fn overwrite(
        self,
        link: &mut Option<HashDbTerm>,
        term: Term,
        hvalue: u64,
        keypos: usize,
    ) {
        debug_assert!(self.concurrent());
        if store_in_place(link.as_mut().expect("the row to replace"), term, keypos) {
            return;
        }
        let mut object: HashDbTerm =
            StoredTerm::copy_for_table(Some(self.counters), term, false, keypos);
        object.prefix.set_hvalue(hvalue);
        self.replace(link, object);
    }
}

/// `db_store_term(tb, old, ..)` of an object that fits the block exactly, seen by readers as one
/// change. The words of the key stay as they are, since a reader compares the key before it
/// looks at the version. No row with off-heap things is rewritten and none becomes one: a reader
/// may take references to them.
// Port of erts/emulator/beam/erl_db_util.c (db_store_term), OTP-29.1.1.
fn store_in_place(row: &mut HashDbTerm, term: Term, keypos: usize) -> bool {
    let source = (term.tagged_word() & !7) as *const u64;
    let tpl = row.tpl_ptr();
    let size = row.term_size_words();
    // SAFETY: both are live tuples of the same arity: the arity word and the fields.
    let (fields, old_key) = unsafe {
        if source.read() != tpl.read() {
            return false;
        }
        let arity = (source.read() >> 6) as usize;
        (
            std::slice::from_raw_parts(source.add(1).cast::<Term>(), arity),
            Term::from_raw_bits(tpl.add(keypos).read()),
        )
    };
    if row.prefix.pseudo_deleted()
        || row.data.first_oh != 0
        || row.data.meta.get() & VERSION_MASK == VERSION_MASK - VERSION_ONE
    {
        return false;
    }
    let immed = |fields: &[Term]| fields.iter().all(|field| field.is_immed());
    if !immed(&fields[..keypos - 1]) || !immed(&fields[keypos..]) {
        return store_boxed_in_place(row, fields, old_key, keypos);
    }
    if size != fields.len() + 1 + term_words(old_key) {
        return false;
    }
    // The write lock excludes other writers, and the odd version makes readers discard what they
    // copy meanwhile.
    HashWriter::hold(row);
    for (start, end) in [(1, keypos), (keypos + 1, fields.len() + 1)] {
        copy_shared_words(
            source.wrapping_add(start),
            tpl.wrapping_add(start),
            end - start,
        );
    }
    HashWriter::end_update(&mut row.data);
    true
}

#[inline(always)]
fn term_words(key: Term) -> usize {
    if key.is_immed() {
        0
    } else {
        arinsal_term::size_object(key)
    }
}

/// A tuple with a boxed or list field and more fields than this always gets a new block.
const IN_PLACE_FIELDS: usize = 16;

/// `store_in_place` with a boxed or list field beside the key. When an off-heap thing is found
/// among the fields, the row stays held and only waits for its replacement.
#[inline(never)]
fn store_boxed_in_place(
    row: &mut HashDbTerm,
    fields: &[Term],
    old_key: Term,
    keypos: usize,
) -> bool {
    if fields.len() > IN_PLACE_FIELDS {
        return false;
    }
    let tpl = row.tpl_ptr();
    let mut sizes = [0; IN_PLACE_FIELDS];
    let mut end = fields.len() + 1;
    let mut key_start = 0;
    for (index, (&element, words)) in fields.iter().zip(&mut sizes).enumerate() {
        if index + 1 == keypos {
            key_start = end;
        }
        *words = term_words(element);
        end += *words;
    }
    let key_size = sizes[keypos - 1];
    if end != row.term_size_words()
        || key_size != 0
            && (old_key.tagged_word() & !7 != tpl.wrapping_add(key_start) as u64
                || arinsal_term::size_object(old_key) != key_size)
    {
        return false;
    }
    HashWriter::hold(row);
    let mut hpp = tpl.wrapping_add(fields.len() + 1);
    for (index, (&element, &words)) in fields.iter().zip(&sizes).enumerate() {
        if index + 1 == keypos {
            hpp = hpp.wrapping_add(words);
            continue;
        }
        // SAFETY: the block has the words of all fields after its header, as measured above.
        let copied = unsafe { copy_ets_element_shared(element, words, &mut hpp) };
        if copied.is_non_value() {
            return false;
        }
        store_shared_word(tpl.wrapping_add(index + 1), copied.tagged_word());
    }
    let version = (row.data.meta.get() & !FLAT_IMMED_BIT) + VERSION_ONE;
    row.data.meta.atomic().store(version, Ordering::Release);
    true
}

/// A chain being read without a lock. The caller stays on a normal scheduler, so every row it
/// reaches stays allocated until it returns.
#[derive(Clone, Copy)]
pub(in crate::db) struct RowCursor(*const HashNode);

impl RowCursor {
    /// The first row of a bucket, whose segment was in the table at some time during this read.
    #[inline(always)]
    pub(in crate::db) fn first(bucket: *const Option<HashDbTerm>) -> Self {
        Self(link_word(bucket).load(Ordering::Acquire))
    }

    /// The row here, or `None` at the end of the chain.
    #[inline(always)]
    pub(in crate::db) fn row<'r>(self) -> Option<&'r HashNode> {
        // SAFETY: a row that was linked during this read is freed only after thread progress.
        // Its key, hash value and size never change; what changes is read again under the
        // row's version or as one word.
        unsafe { self.0.as_ref() }
    }

    /// The row after the current one.
    #[inline(always)]
    pub(in crate::db) fn next(self) -> Self {
        self.row()
            .map_or(self, |row| Self::first(row.prefix.next.0.get()))
    }
}

/// The version of `row`, unless a writer holds it.
#[inline(always)]
fn version(row: &HashNode) -> Option<u64> {
    let version = row.data.meta.atomic().load(Ordering::Acquire);
    (version & VERSION_ONE == 0).then_some(version)
}

/// Whether a writer holds `row`.
#[inline(always)]
pub(in crate::db) fn held(row: &HashNode) -> bool {
    row.data.meta.atomic().load(Ordering::Relaxed) & VERSION_ONE != 0
}

/// The words of `row`, whose number is a part of `version`.
#[inline(always)]
fn row_words(row: &HashNode, version: u64) -> *const [u64] {
    let words = ptr::from_ref(&row.data).wrapping_add(1).cast::<u64>();
    ptr::slice_from_raw_parts(words, (version & (VERSION_ONE - 1)) as usize)
}

/// Whether what was read from `row` since `version` belongs to one state of the row.
#[inline(always)]
fn unchanged(row: &HashNode, version: u64) -> bool {
    fence(Ordering::Acquire);
    row.data.meta.atomic().load(Ordering::Relaxed) == version
}

/// Copy `part` of the words of `row` to the start `hp` of the block that was just
/// allocated up to `hend`. False when they do not all belong to `version`; the block is then
/// given back.
#[inline(always)]
fn copy_part(
    row: &HashNode,
    version: u64,
    part: *const [u64],
    (hp, hend): (*mut u64, *mut u64),
    dst: &mut ProcessHeapHandle<'_>,
) -> bool {
    // A writer can change any word under this copy, so it is checked before a word of it is used.
    copy_shared_words(part.cast(), hp, part.len());
    if !unchanged(row, version) {
        dst.hrelease(hend, hp);
        return false;
    }
    if version & FLAT_IMMED_BIT == 0 {
        // The off-heap things of the copy are those of the row, which stays allocated and is not
        // rewritten while it has any.
        let offset = (hp as u64).wrapping_sub(part.cast::<u64>() as u64);
        finish_shallow_copy(hp, part.len(), offset, dst.off_heap());
    }
    true
}

/// `[Object]` of a set row; `None` when a writer changed it meanwhile.
// Port of erts/emulator/beam/erl_db_hash.c (build_term_list), OTP-29.1.1.
#[inline(always)]
pub(in crate::db) fn copy_set_row(row: &HashNode, dst: &mut ProcessHeapHandle<'_>) -> Option<Term> {
    let version = version(row)?;
    let part = row_words(row, version);
    let words = part.len();
    let hp = dst.alloc_halloc(words + 2);
    let block = (hp, hp.wrapping_add(words + 2));
    if !copy_part(row, version, part, block, dst) {
        return None;
    }
    // SAFETY: the allocation has two more words after the copied tuple.
    unsafe {
        let cell = hp.add(words);
        cell.write(hp as u64 | 2);
        cell.add(1).write(Term::NIL.tagged_word());
        Some(arinsal_term::raw::make_list(cell))
    }
}

/// `[Object]` of the rows of one key in a bag, first row last. Rows of a bag never change.
// Port of erts/emulator/beam/erl_db_hash.c (get_term_list, build_term_list), OTP-29.1.1.
pub(in crate::db) fn copy_bag_rows(
    rows: &[&HashNode],
    keypos: usize,
    dst: &mut ProcessHeapHandle<'_>,
) -> Term {
    let size = rows.iter().map(|row| row.term_size_words() + 2).sum();
    let start = dst.alloc_halloc(size);
    let mut hp = start;
    let mut list = Term::NIL;
    for row in rows {
        let (copied, next) = row.copy_cons_at(keypos, HASH_DBTERM_OFFSET, hp, dst, list);
        list = copied.expect("an uncompressed row");
        hp = next;
    }
    debug_assert_eq!(hp, start.wrapping_add(size));
    list
}

/// Field `index` (from 0) of the row whose tuple starts at `words`. A writer may be replacing it, so
/// it is only used after the version of the row was compared.
#[inline(always)]
fn shared_field(words: *const u64, index: usize) -> Term {
    // SAFETY: the word is a term, now or before.
    unsafe { Term::from_raw_bits(load_shared_word(words.wrapping_add(index + 1))) }
}

/// Element `index` (from 0) of a row; `None` when a writer changed the row meanwhile.
// Port of erts/emulator/beam/erl_db_util.c (db_copy_element_from_ets), OTP-29.1.1.
#[inline(always)]
pub(in crate::db) fn copy_row_element(
    row: &HashNode,
    index: usize,
    dst: &mut ProcessHeapHandle<'_>,
) -> Option<Result<Term, EtsError>> {
    let version = version(row)?;
    let block = row_words(row, version);
    let words = block.cast::<u64>();
    // The arity word is never written again.
    let arity = (load_shared_word(words) >> 6) as usize;
    if index >= arity {
        return Some(Err(EtsError::BadArg));
    }
    let element = shared_field(words, index);
    if !element.is_pointer() || element.is_literal() {
        return unchanged(row, version).then_some(Ok(element));
    }
    copy_row_part(row, version, (element, index, arity), dst).map(Ok)
}

/// The element `index` of a row, which is a pointer into its words: these are contiguous, up to
/// those of the next field that has any.
// Port of erts/emulator/beam/erl_db_util.c (db_copy_element_from_ets), OTP-29.1.1.
#[inline(never)]
fn copy_row_part(
    row: &HashNode,
    version: u64,
    (element, index, arity): (Term, usize, usize),
    dst: &mut ProcessHeapHandle<'_>,
) -> Option<Term> {
    let block = row_words(row, version);
    let words = block.cast::<u64>();
    let word_index =
        |term: Term| ((term.tagged_word() & !7) as usize).wrapping_sub(words as usize) / 8;
    let end = (index + 1..arity)
        .map(|at| shared_field(words, at))
        .find(|next| next.is_pointer() && !next.is_literal())
        .map_or(block.len(), word_index);
    if !unchanged(row, version) {
        return None;
    }
    let start = word_index(element);
    let part = ptr::slice_from_raw_parts(words.wrapping_add(start), end - start);
    let hp = dst.alloc_halloc(part.len());
    let block = (hp, hp.wrapping_add(part.len()));
    copy_part(row, version, part, block, dst).then(|| {
        if element.is_list() {
            arinsal_term::raw::make_list(hp)
        } else {
            arinsal_term::raw::make_boxed(hp)
        }
    })
}

/// The element `index` of every row of a key in a bag, consed as erts does.
// Port of erts/emulator/beam/erl_db_hash.c (db_get_element_hash), OTP-29.1.1.
pub(in crate::db) fn copy_bag_elements(
    rows: &[&HashNode],
    index: usize,
    dst: &mut ProcessHeapHandle<'_>,
) -> Option<Result<Term, EtsError>> {
    let mut list = Term::NIL;
    for row in rows {
        match copy_row_element(row, index, dst)? {
            Ok(element) => list = TermBuilder::new(dst).cons(element, list),
            Err(error) => return Some(Err(error)),
        }
    }
    Some(Ok(list))
}

/// Freed at most by one thread progress callback, on a scheduler that has stopped to retire.
const FREE_PER_CALLBACK: usize = 1024;
/// So many rows can wait beyond what the current rate of writes explains.
const BACKLOG: usize = 64;
/// An empty list keeps room for this many rows.
const KEEP_ROWS: usize = 4096;

type RetiredRow = NonNull<HashNode>;
/// A segment and its number of slots.
type RetiredSegment = (NonNull<UnsafeCell<HashBucket>>, usize);

/// The rows and segments that this scheduler unlinked and could not free at once, because a
/// reader may still use them.
pub(in crate::db) struct RetireList(UnsafeCell<RetireLists>);

struct RetireLists {
    /// Unlinked since the last callback was scheduled.
    unlinked: Vec<RetiredRow>,
    /// Unlinked before the scheduled callback; ready when it runs.
    waiting: Vec<RetiredRow>,
    ready: Vec<RetiredRow>,
    unlinked_segments: Vec<RetiredSegment>,
    waiting_segments: Vec<RetiredSegment>,
    scheduled: bool,
    later_op: ErtsThrPrgrLaterOp,
}

impl RetireList {
    pub(in crate::db) fn new() -> Self {
        Self(UnsafeCell::new(RetireLists {
            unlinked: Vec::new(),
            waiting: Vec::new(),
            ready: Vec::new(),
            unlinked_segments: Vec::new(),
            waiting_segments: Vec::new(),
            scheduled: false,
            later_op: ErtsThrPrgrLaterOp::new(),
        }))
    }

    fn of_scheduler() -> &'static Self {
        let esdp = erts_get_scheduler_data_ref().expect("an ETS write on a normal scheduler");
        &crate::erts_sched_registers(esdp).ets_tables.retired
    }

    /// Use the list. `f` calls nothing that can free a row, whose off-heap data can run a
    /// destructor.
    #[inline(always)]
    fn with<R>(&self, f: impl FnOnce(&mut RetireLists) -> R) -> R {
        // SAFETY: only this scheduler's thread uses the list, or a thread that blocks all
        // others, and no caller of `with` runs inside another one.
        f(unsafe { &mut *self.0.get() })
    }

    /// `func(first_oh)` of every row in the list. The caller blocks thread progress, so the
    /// list's scheduler does not use it.
    pub(in crate::db) fn foreach_offheap(&self, func: &mut impl FnMut(usize)) {
        self.with(|lists| {
            [&lists.unlinked, &lists.waiting, &lists.ready]
                .into_iter()
                .flatten()
                .filter_map(|row| RowCursor(row.as_ptr()).row())
                .for_each(|row| func(row.data.first_oh()));
        });
    }

    #[inline]
    fn retire_row(&self, row: RetiredRow) {
        let (scheduled, ready, backlog) = self.with(|lists| {
            lists.unlinked.push(row);
            let ready = lists.ready.pop();
            let pending = lists.waiting.len() + lists.unlinked.len();
            let backlog = lists.ready.len() > 2 * pending + BACKLOG;
            (lists.scheduled, ready, backlog)
        });
        // One block goes back for each one taken, so that the allocator hands out warm memory;
        // two while a burst of retired blocks is waiting.
        if let Some(row) = ready {
            Self::free_row(row);
        }
        if backlog {
            self.free_ready(1);
        }
        if !scheduled {
            self.schedule();
        }
    }

    #[cold]
    fn retire_segment(&self, segment: RetiredSegment) {
        self.with(|lists| lists.unlinked_segments.push(segment));
        self.schedule();
    }

    /// Free a row that came from `ready`, which `progress` fills with rows that no reader can
    /// hold.
    #[inline(always)]
    fn free_row(mut row: RetiredRow) {
        // SAFETY: the row was given up by its chain. The successor it still names belongs to
        // the chain, so it is forgotten first.
        unsafe {
            (&raw mut row.as_mut().prefix.next).write(ChainLink::new());
            drop(HashDbTerm::owning(row));
        }
    }

    #[cold]
    fn free_ready(&self, count: usize) {
        for _ in 0..count {
            match self.with(|lists| lists.ready.pop()) {
                Some(row) => Self::free_row(row),
                None => break,
            }
        }
    }

    /// Ask for a callback after thread progress while anything is left to free.
    #[cold]
    fn schedule(&self) {
        let later = self.with(|lists| {
            if lists.scheduled
                || lists.unlinked.is_empty()
                    && lists.ready.is_empty()
                    && lists.unlinked_segments.is_empty()
            {
                return None;
            }
            lists.scheduled = true;
            std::mem::swap(&mut lists.unlinked, &mut lists.waiting);
            std::mem::swap(&mut lists.unlinked_segments, &mut lists.waiting_segments);
            Some((&raw mut lists.later_op, lists.waiting.len()))
        });
        // The operation is queued once at a time, and the list lives in place as long as its
        // scheduler.
        if let Some((later_op, waiting)) = later {
            erts_schedule_thr_prgr_later_cleanup_op(
                Self::progress,
                ptr::from_ref(self).cast_mut().cast(),
                later_op,
                waiting * size_of::<HashNode>(),
            );
        }
    }

    /// Thread progress was made since `waiting` was closed.
    fn progress(data: *mut ()) {
        // SAFETY: `schedule` passed the list of the scheduler that runs this callback.
        let list = unsafe { &*data.cast::<Self>() };
        let (idle, segments) = list.with(|lists| {
            lists.scheduled = false;
            if lists.ready.is_empty() {
                if lists.ready.capacity() > KEEP_ROWS {
                    lists.ready = Vec::new();
                }
                std::mem::swap(&mut lists.ready, &mut lists.waiting);
            } else {
                lists.ready.append(&mut lists.waiting);
            }
            (
                lists.unlinked.is_empty(),
                std::mem::take(&mut lists.waiting_segments),
            )
        });
        for (segment, slots) in segments {
            free_segment_nt(segment.as_ptr(), slots);
        }
        if idle {
            list.free_ready(FREE_PER_CALLBACK);
        }
        list.schedule();
    }
}

#[cfg(test)]
mod tests {
    use super::super::raw::overwrite_self_contained;
    use super::*;
    use arinsal_term::raw::{Cons, Tuple};
    use arinsal_term::{ProcessHeap, VecHeap, exact_eq};
    use std::sync::atomic::AtomicBool;

    #[derive(Clone, Copy, PartialEq)]
    enum Fields {
        Immediates,
        Numbers,
        Nested,
    }

    /// An object of which every field but the key tells `n`.
    fn object(heap: &mut VecHeap, n: i64, kind: Fields) -> Term {
        let small = Term::small(n).unwrap();
        let mut fields = [small; 12];
        fields[0] = Term::small(777).unwrap();
        let mut build = TermBuilder::new(heap);
        if kind != Fields::Immediates {
            fields[2] = build.float(n as f64);
            fields[7] = build.float(n as f64);
        }
        if kind == Fields::Nested {
            fields[5] = build.list_from_slice(&[fields[2], small, small]);
            fields[9] = build.tuple(&[fields[5], small]);
        }
        build.tuple(&fields)
    }

    /// `ets:update_element/3` of all fields of the row but the key.
    fn update_fields(row: &mut HashDbTerm, object: Term) {
        HashWriter::hold(row);
        let object = Tuple::try_from(object).unwrap();
        for (position, new) in (1..).zip(object.elements()).skip(1) {
            let old = row.data.update_field(position);
            if new.is_immed() {
                row.data.write_field(position, new);
            } else {
                overwrite_self_contained(old, new, 2);
            }
        }
        HashWriter::end_update(&mut row.data);
    }

    /// Lookups beside a writer of the same row on plain threads, so that a sanitizer can watch the
    /// words of the row.
    fn copies_beside_a_writer(kind: Fields) {
        crate::nif_test_support::start_nif_test_scheduler();
        let mut source = VecHeap::new();
        let first = object(&mut source, 1, kind);
        let mut row: HashDbTerm = StoredTerm::copy_for_table(None, first, false, 1);
        let node = row.ptr.as_ptr() as usize;
        let done = AtomicBool::new(false);
        let read = || {
            let row = RowCursor(node as *const HashNode).row().unwrap();
            let mut copies = 0;
            while copies == 0 || !done.load(Ordering::Relaxed) {
                let mut heap = ProcessHeap::new();
                let mut heap = ProcessHeapHandle(&mut heap);
                if let Some(list) = copy_set_row(row, &mut heap) {
                    let copy = Cons::try_from(list).unwrap().head();
                    let n = Tuple::try_from(copy).unwrap().get(1).unwrap();
                    let mut expected = VecHeap::new();
                    let expected = object(&mut expected, n.as_small().unwrap(), kind);
                    assert!(exact_eq(copy, expected), "a torn row for {n:?}");
                    copies += 1;
                }
                // The last field with words of its own, and one without.
                for index in [9, 11] {
                    if let Some(element) = copy_row_element(row, index, &mut heap) {
                        assert!(arinsal_term::to_owned(element.unwrap()).is_ok());
                    }
                }
            }
        };
        std::thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(read);
            }
            for n in 2..30_000 {
                let mut source = VecHeap::new();
                let next = object(&mut source, n, kind);
                if n % 2 == 0 && kind != Fields::Nested {
                    update_fields(&mut row, next);
                } else {
                    assert!(store_in_place(&mut row, next, 1));
                }
            }
            done.store(true, Ordering::Relaxed);
        });
    }

    #[test]
    fn a_copy_of_immediates_beside_a_writer_is_one_state_of_the_row() {
        copies_beside_a_writer(Fields::Immediates);
    }

    #[test]
    fn a_copy_of_numbers_beside_a_writer_is_one_state_of_the_row() {
        copies_beside_a_writer(Fields::Numbers);
    }

    #[test]
    fn a_copy_of_nested_terms_beside_a_writer_is_one_state_of_the_row() {
        copies_beside_a_writer(Fields::Nested);
    }

    /// An object with an off-heap thing never gets into a row that a lookup may be copying.
    #[test]
    fn off_heap_things_are_not_stored_in_place() {
        crate::nif_test_support::start_nif_test_scheduler();
        let mut source = VecHeap::new();
        let key = Term::small(1).unwrap();
        let mut build = TermBuilder::new(&mut source);
        let binary = build.binary(&[7; 200]);
        let words = arinsal_term::size_object(binary);
        let plain = build.tuple(&vec![key; words - 1]);
        let [old, new] = [plain, binary].map(|field| build.tuple(&[key, field]));
        let mut row: HashDbTerm = StoredTerm::copy_for_table(None, old, false, 1);
        assert_eq!(row.term_size_words(), arinsal_term::size_object(new));
        assert!(!store_in_place(&mut row, new, 1));
        assert!(held(&row), "no lookup copies what is left of the row");
        assert_eq!(row.data.first_oh(), 0);
    }
}
