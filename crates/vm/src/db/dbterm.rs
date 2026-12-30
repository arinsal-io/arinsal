//! The ETS stored object as one allocation, as erts lays out a `DbTerm`.
//!
//! Port of the layout of erts/emulator/beam/erl_db_util.h (`DbTerm`), erl_db_hash.h
//! (`HashDbTerm`) and erl_db_util.c (`db_store_term`, `db_free_term`), OTP-29.1.1: the table's
//! link fields, the `DbTerm` bookkeeping and the term's heap words are one block that is
//! allocated once and freed once. This module holds the only raw allocation of the crate's
//! stored objects; everything else reaches the words through the safe slice field.

use super::db_alloc::{erts_db_alc_mem_update, erts_db_alloc, erts_db_alloc_nt};
use super::{DbTable, EtsError, NITEMS_COUNTER_ID};
use crate::db::catree::CATreeDbLock;
use crate::db::flxctr::FlxCtr;
use crate::db::match_spec::cmp_partly_bound;
use arinsal_alloc::typed::{ErtsAlcType, erts_free};
use arinsal_term::raw::BlockHeap;
use arinsal_term::{HeapAlloc, Term, cmp, size_object};
use std::marker::{PhantomData, PhantomPinned};
use std::mem::MaybeUninit;
use std::ptr::NonNull;
use std::sync::atomic::Ordering;

mod raw;
use raw::Path;
pub(in crate::db) use raw::{
    DbTreeStackGuard, TmpDbTerm, bucket_term_list, copy_ets_tuple, get_term_list, getkey,
    store_term, store_term_comp,
};
pub(in crate::db) mod raw_lockless;
use raw_lockless::{ChainLink, RowWord};
pub(in crate::db) mod raw_select;

/// The `dbterm`, `new_size`, `flags` and `old_tpl` fields of `DbUpdateHandle`, from
/// `db_lookup_dbterm` to `db_finalize_dbterm`.
// Port of erts/emulator/beam/erl_db_util.h (DbUpdateHandle), OTP-29.1.1.
pub(in crate::db) struct DbUpdateTerm {
    /// `handle->dbterm`: the held record, in its bucket or tree node until
    /// `db_finalize_dbterm`.
    dbterm: NonNull<StoredTerm>,
    new_size: usize,
    temporary: Option<raw::TmpDbTerm>,
    old_tpl: raw::OldTpl,
    old_tpl_dflt: [MaybeUninit<u64>; 8],
    must_resize: bool,
}

impl DbUpdateTerm {
    /// Begin an update of the held row, with its expanded size.
    #[inline(always)]
    pub(in crate::db) fn new(row: &mut StoredTerm) -> Self {
        Self {
            new_size: row.term_size_words(),
            dbterm: NonNull::from(row),
            temporary: None,
            old_tpl: raw::OldTpl::NULL,
            old_tpl_dflt: [MaybeUninit::uninit(); 8],
            must_resize: false,
        }
    }

    // Port of erts/emulator/beam/erl_db_util.c (db_do_read_element), OTP-29.1.1.
    #[inline(always)]
    pub(in crate::db) fn read_element(
        &mut self,
        row: &StoredTerm,
        tb: &DbTable,
        position: usize,
    ) -> Result<Term, EtsError> {
        if let Some(temporary) = &self.temporary {
            return Ok(temporary.dbterm().update_field(position));
        }
        let value = row.update_field(position);
        if tb.is_compressed() && !value.is_immed() {
            self.expand(row, tb)?;
            return Ok(self
                .temporary
                .as_ref()
                .unwrap()
                .dbterm()
                .update_field(position));
        }
        Ok(value)
    }

    // Port of erts/emulator/beam/erl_db_util.c (db_alloc_tmp_uncompressed), OTP-29.1.1.
    #[cold]
    fn expand(&mut self, row: &StoredTerm, tb: &DbTable) -> Result<(), EtsError> {
        self.temporary = Some(raw::TmpDbTerm::new(row, tb.keypos(), tb.dbterm_offset())?);
        self.must_resize = true;
        Ok(())
    }

    // Port of erts/emulator/beam/erl_db_util.c (db_do_update_element), OTP-29.1.1.
    #[inline(always)]
    pub(in crate::db) fn update_element(
        &mut self,
        row: &mut StoredTerm,
        tb: &DbTable,
        position: usize,
        value: Term,
    ) -> Result<(), EtsError> {
        let current = self
            .temporary
            .as_mut()
            .map_or(&mut *row, raw::TmpDbTerm::dbterm_mut);
        let mut old = current.update_field(position);
        if value.is_immed() && old.is_immed() {
            current.write_field(position, value);
            return Ok(());
        }

        let mut new_words = None;
        let mut old_words = None;
        if !self.must_resize {
            if tb.is_compressed() {
                self.expand(row, tb)?;
                old = self
                    .temporary
                    .as_ref()
                    .unwrap()
                    .dbterm()
                    .update_field(position);
            } else if let Some(words) = raw::self_contained_words(value) {
                new_words = Some(words);
                old_words = raw::self_contained_words(old);
                if old_words == new_words {
                    raw::overwrite_self_contained(old, value, words);
                    return Ok(());
                }
            }
        }

        self.new_size = self.new_size - old_words.unwrap_or_else(|| size_object(old))
            + new_words.unwrap_or_else(|| size_object(value));
        if !self.must_resize {
            let len = row.arity() + 1;
            self.old_tpl = raw::OldTpl::save(&mut self.old_tpl_dflt, row.tpl_words(len));
            self.must_resize = true;
        }
        self.temporary
            .as_mut()
            .map_or(row, raw::TmpDbTerm::dbterm_mut)
            .write_field(position, value);
        Ok(())
    }

    /// Free the uncompressed copy and the saved `old_tpl` of an update that ends without
    /// `db_finalize_resize`: the handle slot is never dropped.
    // Port of erts/emulator/beam/erl_db_util.c (db_free_tmp_uncompressed and the `old_tpl`
    // free of db_finalize_resize), OTP-29.1.1.
    #[inline(always)]
    pub(in crate::db) fn free_tmp(&mut self) {
        if self.must_resize {
            drop(self.temporary.take());
            self.old_tpl.free();
        }
    }

    /// `DB_MUST_RESIZE`, checked by the backend while it holds the record lock.
    #[inline(always)]
    pub(in crate::db) fn must_resize(&self) -> bool {
        self.must_resize
    }

    // Port of erts/emulator/beam/erl_db_util.c (db_finalize_resize), OTP-29.1.1.
    #[cold]
    pub(in crate::db) fn finalize_resize<P: Prefix>(
        &mut self,
        row: &mut DbTerm<P>,
        tb: &DbTable,
        counters: &FlxCtr,
    ) -> DbTerm<P> {
        // `erts_db_alloc(ERTS_ALC_T_DB_TERM, tbl, alloc_sz)` charges the replacement; the caller
        // puts it in the place of the row and frees that with `db_free_term`.
        let replacement = if let Some(temporary) = &self.temporary {
            let mut fresh = None;
            store_term_comp(
                None,
                &mut fresh,
                temporary.dbterm().term(),
                tb.keypos(),
                self.new_size,
                Some(counters),
            );
            fresh.expect("the replacement row was built")
        } else {
            let len = row.arity() + 1;
            let original = raw::old_tpl_fields(self.old_tpl.words(&self.old_tpl_dflt, len));
            let mut all_immed = true;
            let mut replacement = build_block::<P>(Some(counters), self.new_size, |heap| {
                let fields = (1..len).zip(original.clone()).map(|(position, previous)| {
                    let value = row.update_field(position);
                    if !value.is_immed() {
                        all_immed = false;
                    }
                    let words = if value.tagged_word() == previous.tagged_word() {
                        super::db_element_size(row, value, original.clone().skip(position))
                    } else {
                        size_object(value)
                    };
                    (value, words)
                });
                copy_ets_tuple(heap, len - 1, fields)
            });
            if all_immed {
                let meta = replacement.data.meta.get() | FLAT_IMMED_BIT;
                replacement.data.meta.set(meta);
            }
            replacement
        };
        drop(self.temporary.take());
        self.old_tpl.free();
        replacement
    }
}

const PSEUDO_DELETED_BIT: u64 = 1 << 63;

/// What a debug build fills a freed row with. A word of it is the hash value of a live row and
/// a list at no address, so a lookup that is still in the row follows it and stops there.
#[cfg(debug_assertions)]
const FREE_PATTERN: u8 = 0x59;

const COMPRESSED_BIT: u64 = 1 << 63;

/// Beyond-erts flag (`docs/runtime/ets-flat-copy.md`): every field of this uncompressed
/// tuple is an immediate, so copy-out is a single contiguous word copy.
const FLAT_IMMED_BIT: u64 = 1 << 62;

const META_FLAGS: u64 = COMPRESSED_BIT | FLAT_IMMED_BIT;

/// Beyond-erts version of a hash row for lookups without a lock
/// (`docs/runtime/ets-lock-free-reads.md`), odd while a writer changes the row in place.
const VERSION_ONE: u64 = 1 << 40;
const VERSION_MASK: u64 = (1 << 62) - VERSION_ONE;

/// The two header words of `DbTerm`, followed by the inline tuple and its fields.
// Port of erts/emulator/beam/erl_db_util.h (DbTerm), OTP-29.1.1.
#[repr(C, align(8))]
pub(in crate::db) struct StoredTerm {
    first_oh: usize,
    meta: RowWord,
}

impl StoredTerm {
    #[inline]
    fn words_mut_ptr(&mut self) -> *mut u64 {
        std::ptr::from_mut(self).wrapping_add(1).cast::<u64>()
    }

    #[inline]
    pub(in crate::db) fn term_size_words(&self) -> usize {
        (self.meta.get() & (VERSION_ONE - 1)) as usize
    }

    #[inline]
    pub(in crate::db) fn alloc_words(&self) -> usize {
        self.term_size_words()
    }

    #[inline]
    pub(in crate::db) fn words(&self) -> &[u64] {
        let ptr = std::ptr::from_ref(self).wrapping_add(1).cast::<u64>();
        debug_assert!(!self.is_compressed());
        let len = self.term_size_words();
        // SAFETY: the stored allocation is followed by its initialized row words.
        unsafe { std::slice::from_raw_parts(ptr, len) }
    }

    #[inline]
    pub(in crate::db) fn term(&self) -> Term {
        self.tuple_term()
    }

    #[inline]
    pub(in crate::db) fn is_compressed(&self) -> bool {
        self.meta.get() & COMPRESSED_BIT != 0
    }

    #[inline]
    pub(in crate::db) fn is_flat_immed(&self) -> bool {
        self.meta.get() & FLAT_IMMED_BIT != 0
    }
}

/// A table's block: the table-specific prefix (`HashDbTerm` / `TreeDbTerm` fields before
/// `dbterm`) and the `DbTerm` header, followed immediately in memory by `tpl[]`.
#[repr(C)]
pub(in crate::db) struct Node<P> {
    pub(in crate::db) prefix: P,
    pub(in crate::db) data: StoredTerm,
}

impl<P> Node<P> {
    /// Bytes of the block, the size `erts_db_alloc` charged for it.
    // Port of erts/emulator/beam/erl_db_util.c (db_term_size), OTP-29.1.1.
    #[inline]
    pub(in crate::db) fn db_size_bytes(&self) -> usize {
        if self.data.is_compressed() {
            return self.data.compressed_allocation_bytes();
        }
        std::mem::size_of::<Self>() + self.data.term_size_words() * size_of::<u64>()
    }
}

impl<P> std::ops::Deref for Node<P> {
    type Target = StoredTerm;

    #[inline]
    fn deref(&self) -> &StoredTerm {
        &self.data
    }
}

impl<P> std::ops::DerefMut for Node<P> {
    #[inline]
    fn deref_mut(&mut self) -> &mut StoredTerm {
        &mut self.data
    }
}

/// `HashDbTerm` before the `dbterm` field (`erl_db_hash.h:41-49`), OTP-29.1.1:
/// `next` bucket pointer plus 63-bit `hvalue` and 1-bit `pseudo_deleted` packed in one word.
// Port of erts/emulator/beam/erl_db_hash.h:41-49 (HashDbTerm), OTP-29.1.1.
#[repr(C)]
pub(in crate::db) struct HashPrefix {
    pub(in crate::db) next: ChainLink,
    hvalue_and_flg: RowWord,
}

impl HashPrefix {
    #[inline]
    pub(in crate::db) fn hvalue(&self) -> u64 {
        self.hvalue_and_flg.get() & !PSEUDO_DELETED_BIT
    }

    #[inline]
    pub(in crate::db) fn set_hvalue(&mut self, hvalue: u64) {
        debug_assert!(hvalue & PSEUDO_DELETED_BIT == 0);
        let flag = self.hvalue_and_flg.get() & PSEUDO_DELETED_BIT;
        self.hvalue_and_flg.set(flag | hvalue);
    }

    /// The hash value of an object that is not pseudo-deleted, both read at once.
    #[inline(always)]
    pub(in crate::db) fn live_hvalue(&self) -> Option<u64> {
        let word = self.hvalue_and_flg.atomic().load(Ordering::Relaxed);
        (word & PSEUDO_DELETED_BIT == 0).then_some(word)
    }

    /// The hash value and whether the object is pseudo-deleted, both read at once while a writer
    /// can change the second.
    #[inline(always)]
    pub(in crate::db) fn shared_hvalue(&self) -> (u64, bool) {
        let word = self.hvalue_and_flg.atomic().load(Ordering::Relaxed);
        (word & !PSEUDO_DELETED_BIT, word & PSEUDO_DELETED_BIT != 0)
    }

    #[inline]
    pub(in crate::db) fn pseudo_deleted(&self) -> bool {
        self.hvalue_and_flg.get() & PSEUDO_DELETED_BIT != 0
    }

    #[inline]
    pub(in crate::db) fn set_pseudo_deleted(&mut self, deleted: bool) {
        let flag = if deleted { PSEUDO_DELETED_BIT } else { 0 };
        self.hvalue_and_flg
            .atomic()
            .store(self.hvalue() | flag, Ordering::Release);
    }
}

/// `TreeDbTerm` before the `dbterm` field (`erl_db_tree.h:28-32`), OTP-29.1.1.
// Port of erts/emulator/beam/erl_db_tree.h:28-32 (TreeDbTerm), OTP-29.1.1.
#[repr(C)]
pub(in crate::db) struct TreePrefix {
    pub(in crate::db) left: Option<TreeDbTerm>,
    pub(in crate::db) right: Option<TreeDbTerm>,
    pub(in crate::db) balance: i32,
}

/// A prefix a block can be made with: all fields empty.
pub(in crate::db) trait Prefix: Sized {
    fn empty() -> Self;
}

impl Prefix for () {
    fn empty() -> Self {}
}

impl Prefix for HashPrefix {
    fn empty() -> Self {
        Self {
            next: ChainLink::new(),
            hvalue_and_flg: RowWord::new(0),
        }
    }
}

impl Prefix for TreePrefix {
    fn empty() -> Self {
        Self {
            left: None,
            right: None,
            balance: 0,
        }
    }
}

/// The owner of a stored block, as erts' `DbTerm *` / `HashDbTerm *` / `TreeDbTerm *`: one thin
/// non-null pointer to an `ERTS_ALC_T_DB_TERM` allocation holding the prefix, the `DbTerm` header
/// and the words of the term.
///
/// Lookups without a lock use a row and the link to it while a writer has them borrowed mutably.
/// `PhantomPinned` here and in the row says so: Rust makes no aliasing assumption for `&mut` to a
/// type that is not `Unpin`.
#[repr(transparent)]
pub(in crate::db) struct DbTerm<P> {
    ptr: NonNull<Node<P>>,
    shared: PhantomPinned,
}

impl<P> DbTerm<P> {
    /// The owner of the block at `ptr`, which had none.
    const fn owning(ptr: NonNull<Node<P>>) -> Self {
        Self {
            ptr,
            shared: PhantomPinned,
        }
    }
}

pub(in crate::db) type HashDbTerm = DbTerm<HashPrefix>;
pub(in crate::db) type TreeDbTerm = DbTerm<TreePrefix>;
pub(in crate::db) const HASH_DBTERM_OFFSET: usize = std::mem::offset_of!(Node<HashPrefix>, data);
pub(in crate::db) const TREE_DBTERM_OFFSET: usize = std::mem::offset_of!(Node<TreePrefix>, data);
pub(in crate::db) use raw::HeirData;
/// The block of a tree node as the tree code sees it.
pub(in crate::db) type TreeNode = Node<TreePrefix>;

const _: () = {
    assert!(std::mem::size_of::<StoredTerm>() == 16);
    assert!(std::mem::size_of::<HashPrefix>() == 16);
    assert!(std::mem::size_of::<TreePrefix>() == 24);
    assert!(std::mem::size_of::<Node<HashPrefix>>() == 32);
    assert!(std::mem::size_of::<Node<TreePrefix>>() == 40);
    assert!(std::mem::size_of::<HashDbTerm>() == 8);
    assert!(std::mem::size_of::<Option<HashDbTerm>>() == 8);
    assert!(std::mem::size_of::<TreeDbTerm>() == 8);
    assert!(std::mem::size_of::<Option<TreeDbTerm>>() == 8);
};

// SAFETY: a `DbTerm` owns its block exclusively, like a `Box`, and its contents are `Send + Sync`.
unsafe impl<P: Send> Send for DbTerm<P> {}
// SAFETY: see above.
unsafe impl<P: Sync> Sync for DbTerm<P> {}

impl<P> std::ops::Deref for DbTerm<P> {
    type Target = Node<P>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        // SAFETY: `ptr` addresses the live block this value owns.
        unsafe { self.ptr.as_ref() }
    }
}

impl<P> std::ops::DerefMut for DbTerm<P> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: as above, and `&mut self` is the only access path.
        unsafe { self.ptr.as_mut() }
    }
}

impl<P> Drop for DbTerm<P> {
    /// Frees the block without a table counter update.
    // Port of erts/emulator/beam/erl_db_util.c (db_free_term_no_tab), OTP-29.1.1.
    fn drop(&mut self) {
        let base = self.ptr;
        #[cfg(debug_assertions)]
        let bytes = self.db_size_bytes();
        self.data.clear_payload();
        // SAFETY: the block is live and owned; its fields are dropped once, then its memory is
        // returned to `ets_alloc`. A debug build first fills its `bytes`, so that a lookup
        // without a lock that is still in the row stops there (ets_foreign_info tests).
        // Port of erts/emulator/beam/erl_alloc.c (debug_free: `sys_memset(dptr, free_pattern,
        // size)`), OTP-29.1.1.
        unsafe {
            std::ptr::drop_in_place(base.as_ptr());
            #[cfg(debug_assertions)]
            base.as_ptr().cast::<u8>().write_bytes(FREE_PATTERN, bytes);
        }
        erts_free(ErtsAlcType::DB_TERM, base.cast());
    }
}

impl<P: Prefix> DbTerm<P> {
    /// Publish a resized block at the same link, transferring its hash or tree prefix.
    // Port of erts/emulator/beam/erl_db_util.c (db_finalize_resize), OTP-29.1.1.
    pub(in crate::db) fn replace_row(&mut self, mut replacement: Self) -> Self {
        std::mem::swap(&mut self.prefix, &mut replacement.prefix);
        std::mem::replace(self, replacement)
    }

    const HEAD_WORDS: usize = {
        assert!(
            std::mem::size_of::<Node<P>>()
                == std::mem::offset_of!(Node<P>, data) + std::mem::size_of::<StoredTerm>()
        );
        std::mem::size_of::<Node<P>>() / 8
    };

    fn from_user(user: *mut u64) -> Self {
        Self::owning(NonNull::new(user.cast::<Node<P>>()).expect("ets_alloc returned null"))
    }

    /// The inline `DbTerm.tpl` in the allocation that owns this record.
    #[inline(always)]
    pub(in crate::db) fn tpl_ptr(&mut self) -> *mut u64 {
        self.ptr
            .as_ptr()
            .cast::<u64>()
            .wrapping_add(Self::HEAD_WORDS)
    }

    /// Make the block hold `nwords` words of term data, keeping the header.
    // Port of erts/emulator/beam/erl_db_util.c (db_realloc_term), OTP-29.1.1.
    #[inline(always)]
    fn resize(&mut self, counters: Option<&FlxCtr>, old_nwords: usize, nwords: usize) {
        if old_nwords != nwords {
            self.realloc(counters, old_nwords, nwords);
        }
        // `db_store_term` writes each live tuple word after reuse or realloc, so it never clears
        // the old payload before copying.
        self.data.meta.set(nwords as u64);
    }

    // Port of erts/emulator/beam/erl_db_util.c (db_store_term: db_realloc_term), OTP-29.1.1.
    #[inline(never)]
    fn realloc(&mut self, counters: Option<&FlxCtr>, old_nwords: usize, nwords: usize) {
        let old_size = (Self::HEAD_WORDS + old_nwords) * size_of::<u64>();
        let size = (Self::HEAD_WORDS + nwords) * size_of::<u64>();
        // The whole header: `db_store_term` rewrites only the term size and words after it.
        let offset = Self::HEAD_WORDS * size_of::<u64>();
        self.ptr = raw::db_realloc_term(counters, self.ptr.cast(), old_size, size, offset).cast();
    }
}

/// Allocate a block for `nwords` words of term data: `erts_db_alloc(ERTS_ALC_T_DB_TERM, tb, ...)`,
/// or `erts_db_alloc_nt` for a term not yet owned by a table.
// Port of erts/emulator/beam/erl_db_util.c (db_store_term allocation), OTP-29.1.1.
#[inline]
pub(in crate::db) fn new_block<P: Prefix>(counters: Option<&FlxCtr>, nwords: usize) -> DbTerm<P> {
    debug_assert_eq!((nwords as u64) & (META_FLAGS | VERSION_MASK), 0);
    let head_words = DbTerm::<P>::HEAD_WORDS;
    let size = (head_words + nwords) * size_of::<u64>();
    let user = match counters {
        Some(counters) => erts_db_alloc(ErtsAlcType::DB_TERM, counters, size),
        None => erts_db_alloc_nt(ErtsAlcType::DB_TERM, size),
    };
    // SAFETY: `user` addresses `head_words + nwords` fresh words, 8-aligned, with room for the
    // initialized header. `fill_block` writes every term word before the block becomes visible.
    unsafe {
        user.cast::<Node<P>>().write(Node {
            prefix: P::empty(),
            data: StoredTerm {
                first_oh: 0,
                meta: RowWord::new(nwords as u64),
            },
        });
    }
    DbTerm::from_user(user.as_ptr().cast())
}

/// `db_free_term`: release a row that the table counter owns, `erts_db_free` of its size.
// Port of erts/emulator/beam/erl_db_util.c (db_free_term), OTP-29.1.1.
pub(in crate::db) fn db_free_term<P>(counters: &FlxCtr, term: DbTerm<P>) {
    erts_db_alc_mem_update(counters, term.db_size_bytes(), 0);
    drop(term);
}

/// Allocate a block of `nwords` words and fill its inline tuple and off-heap list.
// Port of erts/emulator/beam/erl_db_util.c (db_store_term), OTP-29.1.1.
pub(in crate::db) fn build_block<P: Prefix>(
    counters: Option<&FlxCtr>,
    nwords: usize,
    fill: impl FnOnce(&mut BlockHeap<'_>),
) -> DbTerm<P> {
    let mut block = new_block(counters, nwords);
    raw::fill_block(&mut block, fill);
    block
}

// ---------------------------------------------------------------------------------------------
// The AVL tree of an ordered_set: nodes are `TreeDbTerm` blocks linked through `left` and
// `right`. The algorithms below keep erts' stacks of `TreeDbTerm **` slots, raw pointers to the
// link fields of the nodes above the one being changed.
// ---------------------------------------------------------------------------------------------

/// A `TreeDbTerm *`.
pub(in crate::db) type Link = Option<TreeDbTerm>;

// Port of erl_db_tree_util.h (STACK_NEED): 90 entries on 64-bit, 50 on 32-bit.
pub(in crate::db) const STACK_NEED: usize = if usize::BITS == 64 { 90 } else { 50 };
const DIR_LEFT: i32 = 0;
const DIR_RIGHT: i32 = 1;
const DIR_END: i32 = 2;

/// Result of one `db_put_dbterm_tree_common` descent.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::db) enum InsertResult {
    Inserted,
    /// An object with the key was replaced.
    Replaced,
    Exists,
}

/// A `TreeDbTerm **`: the address of a link field of a node (or of the root) that an AVL
/// routine keeps on its stack while it changes the nodes below.
#[derive(Clone, Copy)]
struct Slot(*mut Link);

impl Slot {
    const NULL: Self = Self(std::ptr::null_mut());

    fn of(link: &mut Link) -> Self {
        Self(link)
    }

    /// The link the slot addresses. Slots live within an exclusive tree operation.
    /// AVL rotations exchange which block sits in a slot. The update handle holds its slot
    /// only while the tree structure stays fixed.
    fn link<'a>(self) -> &'a mut Link {
        // SAFETY: see above; the pointer is non-null because only `of` makes slots that are used.
        unsafe { &mut *self.0 }
    }
}

fn node(link: &mut Link) -> &mut TreeDbTerm {
    link.as_mut().expect("AVL slot holds a node")
}

/// `DbUpdateHandle.u` from the lookup until the owning table or base unlocks.
// Port of erts/emulator/beam/erl_db_util.h (DbUpdateHandle.u), OTP-29.1.1.
#[must_use]
pub(in crate::db) struct TreeDbHandle<'a, Base = ()> {
    root: Slot,
    bp: Slot,
    new_object: bool,
    static_stack: Option<&'a mut DbTreeStack>,
    counters: &'a FlxCtr,
    /// Taken by `finalize_common`.
    base: Option<Base>,
    _tree: PhantomData<&'a mut Link>,
}

// Port of erts/emulator/beam/erl_db_tree.c (find_node2), OTP-29.1.1.
fn find_node2(mut slot: Slot, key: Term, keypos: usize) -> Option<Slot> {
    while let Some(row) = slot.link() {
        slot = match cmp(key, row.key(keypos)) {
            res if res < 0 => Slot::of(&mut row.prefix.left),
            res if res > 0 => Slot::of(&mut row.prefix.right),
            _ => return Some(slot),
        };
    }
    None
}

impl<'a> TreeDbHandle<'a> {
    // Port of erts/emulator/beam/erl_db_tree.c (db_lookup_dbterm_tree), OTP-29.1.1.
    pub(in crate::db) fn lookup<H: HeapAlloc>(
        root: &'a mut Link,
        key: Term,
        default: Option<Term>,
        tb: &DbTable,
        counters: &'a FlxCtr,
        static_stack: &'a mut DbTreeStack,
        heap: &mut H,
    ) -> Result<Option<Self>, EtsError> {
        match Self::lookup_common(
            (Slot::of(root), ()),
            (key, default),
            tb,
            counters,
            Some(static_stack),
            heap,
        ) {
            Ok(handle) => Ok(Some(handle)),
            Err(((), None)) => Ok(None),
            Err(((), Some(error))) => Err(error),
        }
    }

    // Port of erts/emulator/beam/erl_db_tree.c (db_finalize_dbterm_tree), OTP-29.1.1.
    pub(in crate::db) fn db_finalize_dbterm(
        &mut self,
        update: &mut DbUpdateTerm,
        ok: bool,
        tb: &DbTable,
    ) {
        self.finalize_common(update, ok, tb);
    }
}

impl<'a> TreeDbHandle<'a, CATreeDbLock<'a>> {
    // Port of erts/emulator/beam/erl_db_catree.c (db_lookup_dbterm_catree), OTP-29.1.1.
    pub(in crate::db) fn lookup_base<H: HeapAlloc>(
        mut base: CATreeDbLock<'a>,
        key: Term,
        default: Option<Term>,
        tb: &DbTable,
        counters: &'a FlxCtr,
        heap: &mut H,
    ) -> Result<Self, (CATreeDbLock<'a>, Option<EtsError>)> {
        // The root link is in the base node's lock-protected allocation. Moving the guard
        // into the handle leaves the root link in place and keeps both slots exclusive.
        let root = Slot::of(&mut base.1);
        Self::lookup_common((root, base), (key, default), tb, counters, None, heap)
    }
}

impl<'a, Base> TreeDbHandle<'a, Base> {
    // Port of erts/emulator/beam/erl_db_tree.c (db_lookup_dbterm_tree_common), OTP-29.1.1.
    fn lookup_common<H: HeapAlloc>(
        (root, base): (Slot, Base),
        (key, default): (Term, Option<Term>),
        tb: &DbTable,
        counters: &'a FlxCtr,
        mut static_stack: Option<&'a mut DbTreeStack>,
        heap: &mut H,
    ) -> Result<Self, (Base, Option<EtsError>)> {
        let keypos = tb.keypos();
        let (bp, new_object) = match find_node2(root, key, keypos) {
            Some(bp) => (bp, false),
            None => {
                let Some(default) = default else {
                    return Err((base, None));
                };
                let inserted = super::with_update_default(heap, keypos, key, default, |tuple| {
                    reset_update_stack(&mut static_stack);
                    tree_put(root.link(), key, keypos, true, |_| {
                        Some(StoredTerm::copy_for_table(
                            Some(counters),
                            tuple,
                            tb.is_compressed(),
                            keypos,
                        ))
                    });
                    counters.add(NITEMS_COUNTER_ID, 1);
                    Ok(find_node2(root, key, keypos).expect("the default was just inserted"))
                });
                let bp = match inserted {
                    Ok(bp) => bp,
                    Err(error) => return Err((base, Some(error))),
                };
                (bp, true)
            }
        };
        Ok(Self {
            root,
            bp,
            new_object,
            counters,
            static_stack,
            base: Some(base),
            _tree: PhantomData,
        })
    }

    /// `*handle->bp`: the held node.
    pub(in crate::db) fn dbterm(&mut self) -> &mut TreeDbTerm {
        node(self.bp.link())
    }

    // Port of erts/emulator/beam/erl_db_tree.c (db_finalize_dbterm_tree_common), OTP-29.1.1.
    pub(in crate::db) fn finalize_common(
        &mut self,
        update: &mut DbUpdateTerm,
        ok: bool,
        tb: &DbTable,
    ) -> Base {
        if self.new_object && !ok {
            self.erase_default(tb.keypos());
        } else if update.must_resize() {
            let row = node(self.bp.link());
            let replacement = update.finalize_resize(row, tb, self.counters);
            let old = row.replace_row(replacement);
            reset_update_stack(&mut self.static_stack);
            db_free_term(self.counters, old);
        }
        update.free_tmp();
        self.base.take().expect("the handle is finalized once")
    }

    // Port of erts/emulator/beam/erl_db_tree.c (db_erase_tree_common), OTP-29.1.1.
    fn erase_default(&mut self, keypos: usize) {
        let key = self.dbterm().key(keypos);
        reset_update_stack(&mut self.static_stack);
        let removed = tree_linkout(self.root.link(), key, keypos, &mut |_| true)
            .expect("the handle still holds the inserted record's lock");
        self.counters.add(NITEMS_COUNTER_ID, -1);
        db_free_term(self.counters, removed);
    }
}

// Port of erts/emulator/beam/erl_db_tree.c (reset_static_stack), OTP-29.1.1.
fn reset_update_stack(static_stack: &mut Option<&mut DbTreeStack>) {
    if let Some(stack) = static_stack {
        stack.reset();
    }
}

/// Port of erts/emulator/beam/erl_db_tree.c (tree_balance_left), OTP-29.1.1. Returns whether
/// the height of the subtree decreased.
pub(in crate::db) fn tree_balance_left(this: &mut Link) -> bool {
    match node(this).prefix.balance {
        -1 => {
            node(this).prefix.balance = 0;
            true
        }
        0 => {
            node(this).prefix.balance = 1;
            false
        }
        _ => {
            let mut p = this.take().expect("AVL slot holds a node");
            let mut p1 = p
                .prefix
                .right
                .take()
                .expect("right-heavy node has a right child");
            let b1 = p1.prefix.balance;
            let mut h = true;
            if b1 >= 0 {
                // Single RR rotation
                p.prefix.right = p1.prefix.left.take();
                if b1 == 0 {
                    p.prefix.balance = 1;
                    p1.prefix.balance = -1;
                    h = false;
                } else {
                    p.prefix.balance = 0;
                    p1.prefix.balance = 0;
                }
                p1.prefix.left = Some(p);
                *this = Some(p1);
            } else {
                // Double RL rotation
                let mut p2 = p1
                    .prefix
                    .left
                    .take()
                    .expect("RL rotation needs a grandchild");
                let b2 = p2.prefix.balance;
                p1.prefix.left = p2.prefix.right.take();
                p.prefix.right = p2.prefix.left.take();
                p.prefix.balance = if b2 == 1 { -1 } else { 0 };
                p1.prefix.balance = if b2 == -1 { 1 } else { 0 };
                p2.prefix.balance = 0;
                p2.prefix.right = Some(p1);
                p2.prefix.left = Some(p);
                *this = Some(p2);
            }
            h
        }
    }
}

/// Port of erts/emulator/beam/erl_db_tree.c (tree_balance_right), OTP-29.1.1.
pub(in crate::db) fn tree_balance_right(this: &mut Link) -> bool {
    match node(this).prefix.balance {
        1 => {
            node(this).prefix.balance = 0;
            true
        }
        0 => {
            node(this).prefix.balance = -1;
            false
        }
        _ => {
            let mut p = this.take().expect("AVL slot holds a node");
            let mut p1 = p
                .prefix
                .left
                .take()
                .expect("left-heavy node has a left child");
            let b1 = p1.prefix.balance;
            let mut h = true;
            if b1 <= 0 {
                // Single LL rotation
                p.prefix.left = p1.prefix.right.take();
                if b1 == 0 {
                    p.prefix.balance = -1;
                    p1.prefix.balance = 1;
                    h = false;
                } else {
                    p.prefix.balance = 0;
                    p1.prefix.balance = 0;
                }
                p1.prefix.right = Some(p);
                *this = Some(p1);
            } else {
                // Double LR rotation
                let mut p2 = p1
                    .prefix
                    .right
                    .take()
                    .expect("LR rotation needs a grandchild");
                let b2 = p2.prefix.balance;
                p1.prefix.right = p2.prefix.left.take();
                p.prefix.left = p2.prefix.right.take();
                p.prefix.balance = if b2 == -1 { 1 } else { 0 };
                p1.prefix.balance = if b2 == 1 { -1 } else { 0 };
                p2.prefix.balance = 0;
                p2.prefix.left = Some(p1);
                p2.prefix.right = Some(p);
                *this = Some(p2);
            }
            h
        }
    }
}

/// The rebalancing loop of `db_put_dbterm_tree_common` after a node was linked in, which
/// `join_trees` also runs "as if this was during the insert".
// Port of erts/emulator/beam/erl_db_tree.c (db_put_dbterm_tree_common), OTP-29.1.1.
fn rebalance_after_insert(path: &mut Path) {
    while let Some((this, dir)) = path.pop() {
        let this = this.link();
        let balance = node(this).prefix.balance;
        if dir == DIR_LEFT {
            match balance {
                1 => {
                    node(this).prefix.balance = 0;
                    return;
                }
                0 => node(this).prefix.balance = -1,
                _ => {
                    let mut p = this.take().expect("AVL slot holds a node");
                    let mut p1 = p
                        .prefix
                        .left
                        .take()
                        .expect("left-heavy node has a left child");
                    if p1.prefix.balance == -1 {
                        // Single LL rotation
                        p.prefix.left = p1.prefix.right.take();
                        p.prefix.balance = 0;
                        p1.prefix.right = Some(p);
                        *this = Some(p1);
                    } else {
                        // Double RR rotation
                        let mut p2 = p1
                            .prefix
                            .right
                            .take()
                            .expect("RR rotation needs a grandchild");
                        p1.prefix.right = p2.prefix.left.take();
                        p.prefix.left = p2.prefix.right.take();
                        p.prefix.balance = if p2.prefix.balance == -1 { 1 } else { 0 };
                        p1.prefix.balance = if p2.prefix.balance == 1 { -1 } else { 0 };
                        p2.prefix.left = Some(p1);
                        p2.prefix.right = Some(p);
                        *this = Some(p2);
                    }
                    node(this).prefix.balance = 0;
                    return;
                }
            }
        } else {
            match balance {
                -1 => {
                    node(this).prefix.balance = 0;
                    return;
                }
                0 => node(this).prefix.balance = 1,
                _ => {
                    let mut p = this.take().expect("AVL slot holds a node");
                    let mut p1 = p
                        .prefix
                        .right
                        .take()
                        .expect("right-heavy node has a right child");
                    if p1.prefix.balance == 1 {
                        // Single RR rotation
                        p.prefix.right = p1.prefix.left.take();
                        p.prefix.balance = 0;
                        p1.prefix.left = Some(p);
                        *this = Some(p1);
                    } else {
                        // Double RL rotation
                        let mut p2 = p1
                            .prefix
                            .left
                            .take()
                            .expect("RL rotation needs a grandchild");
                        p1.prefix.left = p2.prefix.right.take();
                        p.prefix.right = p2.prefix.left.take();
                        p.prefix.balance = if p2.prefix.balance == 1 { -1 } else { 0 };
                        p1.prefix.balance = if p2.prefix.balance == -1 { 1 } else { 0 };
                        p2.prefix.right = Some(p1);
                        p2.prefix.left = Some(p);
                        *this = Some(p2);
                    }
                    node(this).prefix.balance = 0;
                    return;
                }
            }
        }
    }
}

/// The rebalancing loop shared by the `linkout` routines: `state` says the subtree under the
/// slot popped next got shorter.
fn rebalance_after_delete(path: &mut Path, mut state: bool) {
    while state {
        let Some((this, dir)) = path.pop() else { break };
        let this = this.link();
        state = if dir == DIR_LEFT {
            tree_balance_left(this)
        } else {
            tree_balance_right(this)
        };
    }
}

/// Link `value` (a block with no links yet), replacing an object with an equal key unless
/// `key_clash_fail`. Returns the block that is not in the tree after the call: the replaced one
/// or, when the insert fails, `value` itself.
// Port of erts/emulator/beam/erl_db_tree.c (insert_TreeDbTerm), OTP-29.1.1.
pub(in crate::db) fn tree_insert(
    root: &mut Link,
    value: TreeDbTerm,
    key: Term,
    keypos: usize,
    key_clash_fail: bool,
) -> (InsertResult, Option<TreeDbTerm>) {
    let mut value = Some(value);
    let mut displaced = None;
    let result = tree_put(root, key, keypos, key_clash_fail, |old| match old {
        Some(old) => {
            // Equal key: the new block takes the old one's place and links.
            let mut value = value.take().expect("value is consumed once");
            value.prefix.balance = old.prefix.balance;
            value.prefix.left = old.prefix.left.take();
            value.prefix.right = old.prefix.right.take();
            displaced = Some(std::mem::replace(old, value));
            None
        }
        None => value.take(),
    });
    (result, displaced.or(value))
}

/// `tree_insert` of a prepared object with the table counter: charged for `value` first and
/// credited for the block the insert frees.
// Port of erts/emulator/beam/erl_db_tree.c (db_put_dbterm_tree_common), OTP-29.1.1.
pub(in crate::db) fn put_dbterm_tree(
    counters: &FlxCtr,
    root: &mut Link,
    value: TreeDbTerm,
    key: Term,
    keypos: usize,
    key_clash_fail: bool,
) -> InsertResult {
    erts_db_alc_mem_update(counters, 0, value.db_size_bytes());
    let (result, freed) = tree_insert(root, value, key, keypos, key_clash_fail);
    if let Some(freed) = freed {
        db_free_term(counters, freed);
    }
    result
}

/// Find the place of `key` and let `make` store the object there: with the old block of an
/// equal key (rewritten in place, `None` returned) or without one (the new block is returned and
/// linked in). Returns what happened.
// Port of erts/emulator/beam/erl_db_tree.c (db_put_tree_common: new_dbterm / replace_dbterm),
// OTP-29.1.1.
pub(in crate::db) fn tree_put(
    root: &mut Link,
    key: Term,
    keypos: usize,
    key_clash_fail: bool,
    make: impl FnOnce(Option<&mut TreeDbTerm>) -> Option<TreeDbTerm>,
) -> InsertResult {
    let mut path = Path::new();
    let mut this = Slot::of(root);
    loop {
        let slot = this.link();
        let order = match slot.as_ref() {
            None => {
                let mut new = make(None).expect("a new block is made without an old one");
                new.prefix.balance = 0;
                new.prefix.left = None;
                new.prefix.right = None;
                *slot = Some(new);
                rebalance_after_insert(&mut path);
                return InsertResult::Inserted;
            }
            Some(current) => cmp(key, current.key(keypos)),
        };
        match order {
            res if res < 0 => {
                path.push(this, DIR_LEFT);
                this = Slot::of(&mut node(slot).prefix.left);
            }
            res if res > 0 => {
                path.push(this, DIR_RIGHT);
                this = Slot::of(&mut node(slot).prefix.right);
            }
            0 if !key_clash_fail => {
                make(Some(node(slot)));
                return InsertResult::Replaced;
            }
            _ => return InsertResult::Exists,
        }
    }
}

/// Port of erts/emulator/beam/erl_db_tree.c (delsub), OTP-29.1.1: replace the node in `this`,
/// which has two children, by its in-order predecessor; returns the removed node and whether
/// the left subtree got shorter.
fn delsub(this: &mut Link) -> (TreeDbTerm, bool) {
    let mut q = this.take().expect("AVL slot holds a node");
    let mut slots = [Slot::NULL; STACK_NEED];
    let mut tpos = 0;
    let mut r = Slot::of(&mut q.prefix.left);
    // Walk down to the right looking for a void right child.
    while r.link().as_ref().is_some_and(|n| n.prefix.right.is_some()) {
        slots[tpos] = r;
        tpos += 1;
        r = Slot::of(&mut node(r.link()).prefix.right);
    }
    let mut pred = r.link().take().expect("predecessor exists");
    *r.link() = pred.prefix.left.take();
    pred.prefix.left = q.prefix.left.take();
    pred.prefix.right = q.prefix.right.take();
    pred.prefix.balance = q.prefix.balance;
    *this = Some(pred);
    slots[0] = Slot::of(&mut node(this).prefix.left);
    let mut h = true;
    while tpos > 0 && h {
        tpos -= 1;
        h = tree_balance_right(slots[tpos].link());
    }
    (q, h)
}

/// Unlink the object with `key` for which `matches` holds and return its block.
// Port of erts/emulator/beam/erl_db_tree.c (linkout_tree, linkout_object_tree), OTP-29.1.1.
pub(in crate::db) fn tree_linkout(
    root: &mut Link,
    key: Term,
    keypos: usize,
    matches: &mut dyn FnMut(&StoredTerm) -> bool,
) -> Option<TreeDbTerm> {
    let mut path = Path::new();
    let mut this = Slot::of(root);
    let removed;
    let state;
    loop {
        let slot = this.link();
        let order = cmp(key, slot.as_ref()?.key(keypos));
        match order {
            res if res < 0 => {
                path.push(this, DIR_LEFT);
                this = Slot::of(&mut node(slot).prefix.left);
            }
            res if res > 0 => {
                path.push(this, DIR_RIGHT);
                this = Slot::of(&mut node(slot).prefix.right);
            }
            _ => {
                if !matches(slot.as_ref().expect("slot checked above")) {
                    return None;
                }
                let q = node(slot);
                if q.prefix.right.is_none() {
                    let mut q = slot.take().expect("slot checked above");
                    *slot = q.prefix.left.take();
                    removed = q;
                    state = true;
                } else if q.prefix.left.is_none() {
                    let mut q = slot.take().expect("slot checked above");
                    *slot = q.prefix.right.take();
                    removed = q;
                    state = true;
                } else {
                    path.push(this, DIR_LEFT);
                    (removed, state) = delsub(slot);
                }
                break;
            }
        }
    }
    rebalance_after_delete(&mut path, state);
    Some(removed)
}

/// Port of erts/emulator/beam/erl_db_catree.c (linkout_min_or_max_tree_node), OTP-29.1.1.
fn linkout_min_or_max(root: &mut Link, is_min: bool) -> Option<TreeDbTerm> {
    let mut path = Path::new();
    let mut this = Slot::of(root);
    let removed;
    let state;
    loop {
        let slot = this.link();
        let current = slot.as_mut()?;
        if is_min && current.prefix.left.is_some() {
            path.push(this, DIR_LEFT);
            this = Slot::of(&mut current.prefix.left);
        } else if !is_min && current.prefix.right.is_some() {
            path.push(this, DIR_RIGHT);
            this = Slot::of(&mut current.prefix.right);
        } else {
            let mut q = slot.take().expect("slot checked above");
            if q.prefix.right.is_none() {
                *slot = q.prefix.left.take();
            } else {
                *slot = q.prefix.right.take();
            }
            removed = q;
            state = true;
            break;
        }
    }
    rebalance_after_delete(&mut path, state);
    Some(removed)
}

/// Port of erts/emulator/beam/erl_db_catree.c (compute_tree_hight), OTP-29.1.1.
pub(in crate::db) fn compute_tree_height(root: &Link) -> usize {
    let Some(mut current) = root.as_deref() else {
        return 0;
    };
    let mut height = 1;
    while current.prefix.left.is_some() || current.prefix.right.is_some() {
        current = if current.prefix.balance == -1 {
            current
                .prefix
                .left
                .as_deref()
                .expect("left-heavy node has a left child")
        } else {
            current
                .prefix
                .right
                .as_deref()
                .expect("node has a right child")
        };
        height += 1;
    }
    height
}

/// Join two trees where every key of `left` is smaller than every key of `right`.
// Port of erts/emulator/beam/erl_db_catree.c (join_trees), OTP-29.1.1, after Knuth, TAOCP vol.
// 3, p. 474.
pub(in crate::db) fn join_trees(mut left: Link, mut right: Link) -> Link {
    if left.is_none() {
        return right;
    }
    if right.is_none() {
        return left;
    }
    let left_height = compute_tree_height(&left);
    let right_height = compute_tree_height(&right);
    let mut path = Path::new();
    if left_height >= right_height {
        let mut new_root = linkout_min_or_max(&mut right, true).expect("right tree is not empty");
        let new_right_height = compute_tree_height(&right);
        let mut this = Slot::of(&mut left);
        let mut current_height = left_height;
        while current_height > new_right_height + 1 {
            let slot = this.link();
            if node(slot).prefix.balance == -1 {
                current_height -= 2;
            } else {
                current_height -= 1;
            }
            path.push(this, DIR_RIGHT);
            this = Slot::of(&mut node(slot).prefix.right);
        }
        let slot = this.link();
        new_root.prefix.left = slot.take();
        new_root.prefix.right = right;
        new_root.prefix.balance = new_right_height as i32 - current_height as i32;
        *slot = Some(new_root);
        rebalance_after_insert(&mut path);
        left
    } else {
        // Symmetric to the previous case.
        let mut new_root = linkout_min_or_max(&mut left, false).expect("left tree is not empty");
        let new_left_height = compute_tree_height(&left);
        let mut this = Slot::of(&mut right);
        let mut current_height = right_height;
        while current_height > new_left_height + 1 {
            let slot = this.link();
            if node(slot).prefix.balance == 1 {
                current_height -= 2;
            } else {
                current_height -= 1;
            }
            path.push(this, DIR_LEFT);
            this = Slot::of(&mut node(slot).prefix.left);
        }
        let slot = this.link();
        new_root.prefix.right = slot.take();
        new_root.prefix.left = left;
        new_root.prefix.balance = current_height as i32 - new_left_height as i32;
        *slot = Some(new_root);
        rebalance_after_insert(&mut path);
        right
    }
}

/// Split a tree into the objects below the split node, the split node's key and the rest.
// Port of erts/emulator/beam/erl_db_catree.c (split_tree), OTP-29.1.1.
pub(in crate::db) fn split_tree(mut root: TreeDbTerm, keypos: usize) -> (Link, Link, Term) {
    if root.prefix.left.is_none() {
        // To get a non-empty split.
        let right = root.prefix.right.take();
        let split_key = right
            .as_ref()
            .expect("a splittable CA-tree base has at least two objects")
            .key(keypos);
        root.prefix.balance = 0;
        return (Some(root), right, split_key);
    }
    let split_key = root.key(keypos);
    let left = root.prefix.left.take();
    let mut right = root.prefix.right.take();
    // insert_TreeDbTerm: the old root goes into the right tree.
    let (_, freed) = tree_insert(&mut right, root, split_key, keypos, false);
    debug_assert!(freed.is_none(), "the split key is not in the right tree");
    (left, right, split_key)
}

/// Storage operations shared by the table stack and the CA-tree call-local stack.
pub(in crate::db) trait StackStorage {
    fn push(&mut self, pos: usize, node: NonNull<TreeNode>);
    fn get(&self, index: usize) -> NonNull<TreeNode>;
}

#[repr(transparent)]
pub(in crate::db) struct OwnedStackSlots(Option<NonNull<NonNull<TreeNode>>>);

pub(in crate::db) struct InlineStackSlots<'a>(&'a mut [Option<NonNull<TreeNode>>]);

impl StackStorage for InlineStackSlots<'_> {
    fn push(&mut self, pos: usize, node: NonNull<TreeNode>) {
        self.0[pos] = Some(node);
    }

    fn get(&self, index: usize) -> NonNull<TreeNode> {
        self.0[index].expect("the tree stack holds an initialized path")
    }
}

/// The root-to-slot path of `slot_search`, or the call-local path used by CA-tree next/prev.
///
/// Node pointers are dereferenced only while their tree is unchanged. The owner resets the
/// table stack after mutation; CA-tree next/prev resets the local stack at each base.
// Port of erts/emulator/beam/erl_db_tree.h (DbTreeStack), OTP-29.1.1.
#[repr(C)]
pub(in crate::db) struct DbTreeStack<S = OwnedStackSlots> {
    pos: usize,
    slot: usize,
    entries: S,
}

const _: () = assert!(size_of::<DbTreeStack>() == 3 * size_of::<usize>());

/// What `slot_search` found.
pub(in crate::db) enum SlotSearch<'a> {
    Found(&'a TreeNode),
    /// The slot is one past the last object (`is_EOT`).
    EndOfTable,
    /// The slot is further out.
    Out,
}

impl DbTreeStack<OwnedStackSlots> {
    /// Port of erts/emulator/beam/erl_db_catree.c:1615 (`db_next_catree_common`) and :1679
    /// (`db_prev_catree_common`), OTP-29.1.1: each call owns a `stack_array[STACK_NEED]`.
    pub(in crate::db) fn inline_storage() -> [Option<NonNull<TreeNode>>; STACK_NEED] {
        [None; STACK_NEED]
    }

    /// Bind this stack to the `stack_array` for one CA-tree next/prev call.
    // Port of erts/emulator/beam/erl_db_catree.c:1205 (init_tree_stack), OTP-29.1.1.
    pub(in crate::db) fn with_inline<'storage>(
        storage: &'storage mut [Option<NonNull<TreeNode>>],
    ) -> DbTreeStack<InlineStackSlots<'storage>> {
        DbTreeStack {
            entries: InlineStackSlots(storage),
            pos: 0,
            slot: 0,
        }
    }
}

impl<S: StackStorage> DbTreeStack<S> {
    /// `reset_stack`.
    pub(in crate::db) fn reset(&mut self) {
        self.clear();
        self.slot = 0;
    }

    fn clear(&mut self) {
        self.pos = 0;
    }

    fn push(&mut self, node: &TreeDbTerm) {
        self.entries.push(self.pos, node.ptr);
        self.pos += 1;
    }

    fn pop(&mut self) -> Option<NonNull<TreeNode>> {
        if self.pos == 0 {
            return None;
        }
        self.pos -= 1;
        Some(self.entries.get(self.pos))
    }

    // Port of erts/emulator/beam/erl_db_tree.c (TOPN_NODE), OTP-29.1.1.
    fn top_ptr(&self, depth: usize) -> Option<NonNull<TreeNode>> {
        Some(self.entries.get(self.pos.checked_sub(depth + 1)?))
    }

    pub(in crate::db) fn top<'tree>(&self, _tree: &'tree Link) -> Option<&'tree TreeNode> {
        let node = self.top_ptr(0)?;
        // SAFETY: entries point into the tree borrowed by `_tree` and that has not been
        // changed since they were pushed (see the type's contract).
        Some(unsafe { node.as_ref() })
    }
}

impl<S: StackStorage> DbTreeStack<S> {
    /// The `slot` the stack top stands for.
    pub(in crate::db) fn slot(&self) -> usize {
        self.slot
    }

    pub(in crate::db) fn set_slot(&mut self, slot: usize) {
        self.slot = slot;
    }

    pub(in crate::db) fn is_empty(&self) -> bool {
        self.pos == 0
    }

    /// Push the path from `root` down to its first object (`db_first_tree_common`'s walk);
    /// false for an empty tree.
    pub(in crate::db) fn push_left_spine(&mut self, root: &Link) -> bool {
        let Some(mut this) = root.as_ref() else {
            return false;
        };
        while let Some(left) = this.prefix.left.as_ref() {
            self.push(this);
            this = left;
        }
        self.push(this);
        true
    }

    /// Push the path from `root` down to its last object (`db_last_tree_common`'s walk).
    pub(in crate::db) fn push_right_spine(&mut self, root: &Link) -> bool {
        let Some(mut this) = root.as_ref() else {
            return false;
        };
        while let Some(right) = this.prefix.right.as_ref() {
            self.push(this);
            this = right;
        }
        self.push(this);
        true
    }

    /// Position the stack at the strict successor or predecessor of a partly bound key.
    // Port of erts/emulator/beam/erl_db_tree.c (`find_next_from_pb_key`,
    // `find_prev_from_pb_key`), OTP-29.1.1.
    pub(in crate::db) fn find_from_partly_bound(
        &mut self,
        root: &Link,
        bound: Term,
        reverse: bool,
        keypos: usize,
    ) -> Option<Term> {
        self.clear();
        self.slot = 0;
        let mut this = root.as_ref();
        let mut candidate = 0;
        while let Some(node) = this {
            self.push(node);
            let key = node.key(keypos);
            let order = cmp_partly_bound(bound, key);
            let accepted = if reverse { order > 0 } else { order < 0 };
            let next = if accepted == reverse {
                node.prefix.right.as_ref()
            } else {
                node.prefix.left.as_ref()
            };
            if accepted {
                if next.is_none() {
                    return Some(key);
                }
                candidate = self.pos;
            }
            this = next;
        }
        while self.pos > candidate {
            self.pop();
        }
        self.top(root).map(|node| node.key(keypos))
    }

    /// Move the stack top to `slot`, forward or back, inside the tree whose nodes the stack
    /// holds. On exhaustion return the last row visited and leave the stack empty.
    // Port of erts/emulator/beam/erl_db_tree.c (slot_search, the `while (stack->slot != slot)`
    // loop), OTP-29.1.1.
    pub(in crate::db) fn walk_to<'a>(
        &mut self,
        slot: usize,
        tree: &'a Link,
    ) -> Result<&'a TreeNode, Option<&'a TreeNode>> {
        let mut this = self.top(tree).ok_or(None)?;
        while self.slot != slot {
            let last = this;
            if slot > self.slot {
                if let Some(mut child) = this.prefix.right.as_ref() {
                    while let Some(left) = child.prefix.left.as_ref() {
                        self.push(child);
                        child = left;
                    }
                    self.push(child);
                    this = child;
                } else {
                    loop {
                        let tmp = self.pop().expect("stack is not empty here");
                        this = self.top(tree).ok_or(Some(last))?;
                        if this
                            .prefix
                            .left
                            .as_deref()
                            .is_some_and(|left| std::ptr::eq(left, tmp.as_ptr()))
                        {
                            break;
                        }
                    }
                }
                self.slot += 1;
            } else {
                if let Some(mut child) = this.prefix.left.as_ref() {
                    while let Some(right) = child.prefix.right.as_ref() {
                        self.push(child);
                        child = right;
                    }
                    self.push(child);
                    this = child;
                } else {
                    loop {
                        let tmp = self.pop().expect("stack is not empty here");
                        this = self.top(tree).ok_or(Some(last))?;
                        if this
                            .prefix
                            .right
                            .as_deref()
                            .is_some_and(|right| std::ptr::eq(right, tmp.as_ptr()))
                        {
                            break;
                        }
                    }
                }
                self.slot -= 1;
            }
        }
        Ok(this)
    }

    /// Find the strict successor, reusing the path when its top is the supplied key.
    // Port of erts/emulator/beam/erl_db_tree.c:3167 (find_next), OTP-29.1.1.
    pub(in crate::db) fn find_next<'a>(
        &mut self,
        root: &'a Link,
        key: Term,
        keypos: usize,
    ) -> Option<&'a TreeNode> {
        if self
            .top(root)
            .is_some_and(|node| cmp(key, node.key(keypos)) != 0)
        {
            self.clear();
            self.slot = 0;
        }
        let mut found_next = false;
        if self.is_empty() {
            let mut this = root.as_ref()?;
            loop {
                self.push(this);
                match cmp(key, this.key(keypos)) {
                    res if res < 0 => match this.prefix.left.as_ref() {
                        Some(left) => this = left,
                        None => {
                            found_next = true;
                            break;
                        }
                    },
                    res if res > 0 => match this.prefix.right.as_ref() {
                        Some(right) => this = right,
                        None => break,
                    },
                    _ => break,
                }
            }
        }

        let mut this = self.top(root)?;
        if !found_next {
            if let Some(mut child) = this.prefix.right.as_ref() {
                self.push(child);
                while let Some(left) = child.prefix.left.as_ref() {
                    child = left;
                    self.push(child);
                }
                this = child;
            } else {
                let mut child = self.pop()?;
                loop {
                    let Some(parent) = self.top(root) else {
                        self.slot = 0;
                        return None;
                    };
                    if !parent
                        .prefix
                        .right
                        .as_deref()
                        .is_some_and(|right| std::ptr::eq(right, child.as_ptr()))
                    {
                        this = parent;
                        break;
                    }
                    child = self.pop()?;
                }
            }
        }

        if self.slot > 0 {
            self.slot += 1;
        }
        Some(this)
    }

    /// Find the strict predecessor, reusing the path when its top is the supplied key.
    // Port of erts/emulator/beam/erl_db_tree.c:3225 (find_prev), OTP-29.1.1.
    pub(in crate::db) fn find_prev<'a>(
        &mut self,
        root: &'a Link,
        key: Term,
        keypos: usize,
    ) -> Option<&'a TreeNode> {
        if self
            .top(root)
            .is_some_and(|node| cmp(key, node.key(keypos)) != 0)
        {
            self.clear();
            self.slot = 0;
        }
        let mut found_prev = false;
        if self.is_empty() {
            let mut this = root.as_ref()?;
            loop {
                self.push(this);
                match cmp(key, this.key(keypos)) {
                    res if res < 0 => match this.prefix.left.as_ref() {
                        Some(left) => this = left,
                        None => break,
                    },
                    res if res > 0 => match this.prefix.right.as_ref() {
                        Some(right) => this = right,
                        None => {
                            found_prev = true;
                            break;
                        }
                    },
                    _ => break,
                }
            }
        }

        let mut this = self.top(root)?;
        if !found_prev {
            if let Some(mut child) = this.prefix.left.as_ref() {
                self.push(child);
                while let Some(right) = child.prefix.right.as_ref() {
                    child = right;
                    self.push(child);
                }
                this = child;
            } else {
                let mut child = self.pop()?;
                loop {
                    let Some(parent) = self.top(root) else {
                        self.slot = 0;
                        return None;
                    };
                    if !parent
                        .prefix
                        .left
                        .as_deref()
                        .is_some_and(|left| std::ptr::eq(left, child.as_ptr()))
                    {
                        this = parent;
                        break;
                    }
                    child = self.pop()?;
                }
            }
        }

        if self.slot > 0 {
            self.slot -= 1;
        }
        Some(this)
    }
}

/// Port of erts/emulator/beam/erl_db_tree.c (slot_search, without a CA-tree iterator),
/// OTP-29.1.1. `slot` counts from 1.
pub(in crate::db) fn slot_search<'a, S: StackStorage>(
    root: &'a Link,
    slot: usize,
    stack: &mut DbTreeStack<S>,
) -> SlotSearch<'a> {
    let end = |stack: &DbTreeStack<S>| {
        if stack.slot == slot - 1 {
            SlotSearch::EndOfTable
        } else {
            SlotSearch::Out
        }
    };
    if slot == 1 {
        // Don't search from where we are if we are looking for the first slot.
        stack.slot = 0;
    }
    if stack.slot == 0 {
        stack.clear();
    }
    if stack.is_empty() {
        if !stack.push_left_spine(root) {
            return end(stack);
        }
        stack.slot += 1;
    }
    match stack.walk_to(slot, root) {
        Ok(found) => SlotSearch::Found(found),
        Err(_) => end(stack),
    }
}
