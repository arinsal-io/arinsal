//! Port of erts/emulator/beam/erl_db_util.c, OTP-29.1.1.

use super::raw_lockless::RowWord;
use super::{
    BlockHeap, COMPRESSED_BIT, DIR_END, DbTerm, DbTreeStack, EtsError, FLAT_IMMED_BIT,
    OwnedStackSlots, Prefix, STACK_NEED, Slot, StackStorage, StoredTerm, Term, TreeNode,
};
use crate::db::db_alloc::{erts_db_alc_mem_update, erts_db_alloc, erts_db_free};
use crate::db::flxctr::FlxCtr;
use crate::db::hash::HashNode;
use crate::db::tree::TreeRoot;
use crate::db::{DB_BAG, DB_DUPLICATE_BAG, HASH_DBTERM_OFFSET, LockedHeap};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_external::{erts_encode_ext_ets, erts_encode_ext_size_ets};
use arinsal_term::raw::shared_words::{copy_shared_words, store_shared_word};
use arinsal_term::raw::{
    Tuple, cleanup_off_heap, cleanup_off_heap_comp, copy_ets_element_into, copy_struct_at,
};
use arinsal_term::{HeapAlloc, HeapFactory, HeapWithOffHeap, copy_term, exact_eq, size_object};
use std::mem::{ManuallyDrop, MaybeUninit};
use std::ptr::NonNull;
use std::sync::atomic::Ordering;

/// `GETKEY` for a tuple whose arity was checked by the insert BIF.
// Port of erts/emulator/beam/erl_db_util.h (GETKEY), OTP-29.1.1.
#[inline]
pub(in crate::db) fn getkey(object: Term, keypos: usize) -> Term {
    // SAFETY: the insert BIF validated the tuple and its one-based key position.
    unsafe { Term::from_raw_bits(object.raw_ptr().add(keypos).read()) }
}

/// The local node-link and direction stacks of the non-recursive AVL routines.
// Port of erts/emulator/beam/erl_db_tree.c:898 (db_put_tree_common), OTP-29.1.1.
pub(super) struct Path {
    slots: [MaybeUninit<Slot>; STACK_NEED],
    dirs: [MaybeUninit<i32>; STACK_NEED + 1],
    tpos: usize,
    dpos: usize,
}

impl Path {
    #[inline]
    pub(super) fn new() -> Self {
        let mut dirs = [MaybeUninit::uninit(); STACK_NEED + 1];
        dirs[0].write(DIR_END);
        Self {
            slots: [MaybeUninit::uninit(); STACK_NEED],
            dirs,
            tpos: 0,
            dpos: 1,
        }
    }

    #[inline]
    pub(super) fn push(&mut self, slot: Slot, dir: i32) {
        self.dirs[self.dpos].write(dir);
        self.dpos += 1;
        self.slots[self.tpos].write(slot);
        self.tpos += 1;
    }

    #[inline]
    pub(super) fn pop(&mut self) -> Option<(Slot, i32)> {
        let dpos = self.dpos - 1;
        // SAFETY: the direction prefix holds the sentinel followed by the pushed directions.
        let dir = unsafe { self.dirs[dpos].assume_init() };
        if dir == DIR_END {
            return None;
        }
        self.dpos = dpos;
        self.tpos -= 1;
        // SAFETY: every direction above DIR_END has one initialized slot.
        let slot = unsafe { self.slots[self.tpos].assume_init() };
        Some((slot, dir))
    }
}

/// `db_realloc_term(tb, old, old_sz, new_sz, offset)`: resize a term block; with `-r`
/// (`erts_ets_realloc_always_moves`) always to a new block, copying the `offset` header bytes
/// that `db_store_term` does not rewrite. `counters` is `None` for a term no table owns yet.
// Port of erts/emulator/beam/erl_db_util.c:3368 (db_realloc_term), OTP-29.1.1.
pub(in crate::db) fn db_realloc_term(
    counters: Option<&FlxCtr>,
    old: NonNull<u8>,
    old_sz: usize,
    new_sz: usize,
    offset: usize,
) -> NonNull<u8> {
    use crate::db::db_alloc::{erts_db_alloc_nt, erts_db_realloc, erts_db_realloc_nt};
    let ty = ErtsAlcType::DB_TERM;
    if !crate::db::ERTS_ETS_REALLOC_ALWAYS_MOVES.load(Ordering::Relaxed) {
        return match counters {
            Some(counters) => erts_db_realloc(ty, counters, old, old_sz, new_sz),
            None => erts_db_realloc_nt(ty, old, new_sz),
        };
    }
    let ret = match counters {
        Some(counters) => erts_db_alloc(ty, counters, new_sz),
        None => erts_db_alloc_nt(ty, new_sz),
    };
    debug_assert!(offset <= old_sz.min(new_sz));
    // SAFETY: `old` is the live `old_sz`-byte block and `ret` a fresh `new_sz`-byte block; both
    // hold the first `offset` bytes, and distinct live blocks never overlap.
    unsafe { std::ptr::copy_nonoverlapping(old.as_ptr(), ret.as_ptr(), offset) };
    match counters {
        Some(counters) => erts_db_free(ty, counters, old, old_sz),
        None => erts_free(ty, old),
    }
    ret
}

/// `DbTableCommon.heir_data` is an immediate term or a boxed pointer to its owned DbTerm.
#[repr(transparent)]
pub(in crate::db) struct HeirData(Term);

impl HeirData {
    // Port of erts/emulator/beam/erl_db.c (set_heir), OTP-29.1.1.
    pub(in crate::db) fn new(counters: &FlxCtr, term: Term) -> Self {
        if term.is_non_value() || term.is_immed() {
            return Self(term);
        }
        let term_words = size_object(term);
        let size = term_words + 2;
        let bytes = size_of::<StoredTerm>() + size * size_of::<u64>();
        let ptr = erts_db_alloc(ErtsAlcType::DB_HEIR_DATA, counters, bytes).cast::<StoredTerm>();
        // SAFETY: this is a fresh allocation for the DbTerm and one wrapped term.
        let (data, words, boxed) = unsafe {
            ptr.write(StoredTerm {
                first_oh: 0,
                meta: RowWord::new(size as u64),
            });
            let data = &mut *ptr.as_ptr();
            let words = std::slice::from_raw_parts_mut(data.words_mut_ptr().cast(), size);
            let boxed = Term::from_raw_bits(ptr.as_ptr().expose_provenance() as u64 | 2);
            (data, words, boxed)
        };
        let owner = Self(boxed);
        let mut copy = BlockHeap::over_uninit(words);
        copy_ets_tuple(&mut copy, 1, std::iter::once((term, term_words)));
        data.first_oh = copy.into_off_heap();
        owner
    }

    /// `erts_db_free(ERTS_ALC_T_DB_HEIR_DATA, tb, p, ERTS_SIZEOF_DBTERM(p->size))`.
    // Port of erts/emulator/beam/erl_db.c (free_heir_data), OTP-29.1.1.
    pub(in crate::db) fn free(self, counters: &FlxCtr) {
        erts_db_alc_mem_update(counters, self.size_bytes(), 0);
        drop(self);
    }

    fn dbterm(&self) -> Option<NonNull<StoredTerm>> {
        if self.0.is_non_value() || self.0.is_immed() {
            None
        } else {
            NonNull::new(std::ptr::with_exposed_provenance_mut(
                (self.0.tagged_word() & !3) as usize,
            ))
        }
    }

    pub(in crate::db) fn term(&self) -> Term {
        self.dbterm().map_or(self.0, |ptr| {
            // SAFETY: this owner holds the boxed DbTerm and its initialized one-tuple.
            unsafe { ptr.as_ref() }
                .tuple_element(0)
                .expect("wrapped heir data")
        })
    }

    /// `ERTS_SIZEOF_DBTERM(p->size)` of the boxed block, zero for an immediate.
    fn size_bytes(&self) -> usize {
        self.dbterm().map_or(0, |ptr| {
            // SAFETY: the owner holds the header for the life of this borrow.
            size_of::<StoredTerm>() + unsafe { ptr.as_ref() }.term_size_words() * size_of::<u64>()
        })
    }
}

impl Drop for HeirData {
    // Port of erts/emulator/beam/erl_db.c (free_heir_data), OTP-29.1.1.
    fn drop(&mut self) {
        if let Some(mut ptr) = self.dbterm() {
            // SAFETY: the boxed DbTerm is owned uniquely by heir_data.
            unsafe { ptr.as_mut() }.clear_payload();
            erts_free(ErtsAlcType::DB_HEIR_DATA, ptr.cast());
        }
    }
}

impl super::DbUpdateTerm {
    /// `handle->dbterm` and the update state around it.
    #[inline(always)]
    pub(in crate::db) fn record(&mut self) -> (&mut StoredTerm, &mut Self) {
        let mut dbterm = self.dbterm;
        // SAFETY: `db_lookup_dbterm` set `dbterm` to the record it holds under the bucket, base
        // node or table write lock until `db_finalize_dbterm`, which alone replaces or unlinks
        // the record. The record is a separate allocation, so it does not overlap `self`, and
        // `&mut self` is the only path to it while the backend link is not used.
        (unsafe { dbterm.as_mut() }, self)
    }
}

/// A `DbTerm` expanded into the temporary allocator, with a private off-heap chain.
pub(in crate::db) struct TmpDbTerm(NonNull<StoredTerm>);

impl TmpDbTerm {
    // Port of erts/emulator/beam/erl_db_util.c (db_alloc_tmp_uncompressed), OTP-29.1.1.
    pub(in crate::db) fn new(
        row: &StoredTerm,
        keypos: usize,
        offset: usize,
    ) -> Result<Self, EtsError> {
        let size = row.term_size_words();
        let bytes = size_of::<StoredTerm>() + size * size_of::<u64>();
        let ptr = erts_alloc_fnf(ErtsAlcType::TMP, bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::TMP, bytes))
            .cast::<StoredTerm>();
        // SAFETY: the typed allocation holds a DbTerm header followed by size term words.
        unsafe {
            ptr.write(StoredTerm {
                first_oh: 0,
                meta: RowWord::new(size as u64),
            });
        }
        let mut temporary = Self(ptr);
        let dest = temporary.dbterm_mut();
        // SAFETY: the trailing words are fresh and exclusively owned by temporary.
        let words = unsafe {
            std::slice::from_raw_parts_mut(dest.words_mut_ptr().cast::<MaybeUninit<u64>>(), size)
        };
        let mut factory = BlockHeap::over_uninit(words);
        let mut hp = dest.words_mut_ptr();
        row.copy_from_comp(keypos, offset, &mut hp, &mut factory)?;
        dest.first_oh = factory.into_off_heap();
        // `matchPushExpr` copies the row word by word.
        debug_assert!(
            arinsal_term::shallow_copyable(dest.term(), dest.words()),
            "the expanded row is one block"
        );
        Ok(temporary)
    }

    /// Borrow the expanded header and tuple.
    #[inline(always)]
    pub(in crate::db) fn dbterm(&self) -> &StoredTerm {
        // SAFETY: the header belongs to the still-live temporary allocation.
        unsafe { self.0.as_ref() }
    }

    /// Borrow the expanded header and tuple exclusively.
    #[inline(always)]
    pub(in crate::db) fn dbterm_mut(&mut self) -> &mut StoredTerm {
        // SAFETY: the handle owns the allocation and is exclusively borrowed.
        unsafe { self.0.as_mut() }
    }
}

impl Drop for TmpDbTerm {
    // Port of erts/emulator/beam/erl_db_util.c (db_free_tmp_uncompressed), OTP-29.1.1.
    fn drop(&mut self) {
        self.dbterm_mut().clear_payload();
        erts_free(ErtsAlcType::TMP, self.0.cast());
    }
}

/// Copy the contiguous range starting at the first live matching hash row.
// Port of erts/emulator/beam/erl_db_hash.c (get_term_list), OTP-29.1.1.
#[inline(always)]
pub(in crate::db) fn get_term_list(
    first: &HashNode,
    status: u32,
    keypos: usize,
    key: Term,
    hash: u64,
    dst: LockedHeap<'_>,
) -> Term {
    let next = first.prefix.next.as_deref();
    let mut end = next;
    let mut size = first.alloc_words() + 2;
    if status & (DB_BAG | DB_DUPLICATE_BAG) != 0 {
        while let Some(node) = end {
            if node.prefix.hvalue() != hash || !exact_eq(key, node.key(keypos)) {
                break;
            }
            if !node.prefix.pseudo_deleted() {
                size += node.alloc_words() + 2;
            }
            end = node.prefix.next.as_deref();
        }
    }
    build_term_list(first, next, end, size, keypos, dst)
}

/// The live rows of a bucket as a list.
// Port of erts/emulator/beam/erl_db_hash.c (db_slot_hash: build_term_list with `sz` 0),
// OTP-29.1.1.
pub(in crate::db) fn bucket_term_list(
    bucket: Option<&HashNode>,
    keypos: usize,
    dst: LockedHeap<'_>,
) -> Term {
    let mut live = std::iter::successors(bucket, |node| node.prefix.next.as_deref())
        .filter(|node| !node.prefix.pseudo_deleted());
    let Some(first) = live.next() else {
        return Term::NIL;
    };
    let size = first.alloc_words() + 2 + live.map(|node| node.alloc_words() + 2).sum::<usize>();
    let next = first.prefix.next.as_deref();
    build_term_list(first, next, None, size, keypos, dst)
}

// Port of erts/emulator/beam/erl_db_hash.c (build_term_list), OTP-29.1.1.
#[inline(always)]
fn build_term_list(
    first: &HashNode,
    next: Option<&HashNode>,
    end: Option<&HashNode>,
    size: usize,
    keypos: usize,
    mut dst: LockedHeap<'_>,
) -> Term {
    let objects = std::iter::successors(Some(first), |node| node.prefix.next.as_deref())
        .take_while(|node| !end.is_some_and(|end| std::ptr::eq(*node, end)))
        .filter(|node| !node.prefix.pseudo_deleted())
        .map(|node| &**node);
    let Some(mut hp) = dst.halloc(size, objects) else {
        return Term::NON_VALUE;
    };
    let mut node = first;
    let mut next = next.map_or(std::ptr::null(), std::ptr::from_ref);
    let end = end.map_or(std::ptr::null(), std::ptr::from_ref);
    let dst = &mut dst.heap;
    // SAFETY: HAlloc reserved exactly `size` words starting at hp.
    let hend = unsafe { hp.add(size) };
    let mut list = Term::NIL;
    // The caller supplies the first live row. Advance across tombstones after each copy.
    'copy: loop {
        let (copied, cursor) = node.copy_cons_at(keypos, HASH_DBTERM_OFFSET, hp, dst, list);
        hp = cursor;
        match copied {
            Ok(copied) => list = copied,
            Err(_) => {
                list = Term::NON_VALUE;
                break;
            }
        }
        while next != end {
            // SAFETY: the bucket stays locked and the sizing walk reached end along these links.
            node = unsafe { &*next };
            next = node
                .prefix
                .next
                .as_ref()
                .map_or(std::ptr::null(), |next| next.ptr.as_ptr().cast_const());
            if !node.prefix.pseudo_deleted() {
                continue 'copy;
            }
        }
        break;
    }
    dst.hrelease(hend, hp);
    list
}

impl StoredTerm {
    // Port of erts/emulator/beam/erl_db_util.h:425 (db_copy_object_from_ets), OTP-29.1.1,
    // with the beyond-erts FLAT_IMMED_BIT copy path (docs/runtime/ets-flat-copy.md).
    #[inline(always)]
    pub(in crate::db) fn db_copy_object_from_ets<H: HeapWithOffHeap>(
        &self,
        keypos: usize,
        offset: usize,
        hp: *mut u64,
        dst: &mut H,
    ) -> (Result<Term, EtsError>, *mut u64) {
        if self.is_flat_immed() {
            let src = std::ptr::from_ref(self).wrapping_add(1).cast::<u8>();
            let bytes = self.term_size_words() * std::mem::size_of::<u64>();
            // SAFETY: the row contains only its tuple header and immediate fields. The
            // private heap block has room for all its bytes and is disjoint from the row.
            unsafe {
                std::ptr::copy_nonoverlapping(src, hp.cast::<u8>(), bytes);
                return (Ok(Term::from_raw_bits(hp as u64 | 2)), hp.byte_add(bytes));
            }
        }
        if self.is_compressed() {
            let mut next = hp;
            let copy = self.copy_from_comp(keypos, offset, &mut next, dst);
            return (copy, next);
        }
        let src = std::ptr::from_ref(self).wrapping_add(1).cast::<u64>();
        let len = self.term_size_words();
        let mut next = hp;
        // SAFETY: the uncompressed row consists of `len` contiguous initialized words,
        // and the caller reserved that many words at hp.
        unsafe {
            arinsal_term::raw::copy_shallow_x(
                std::slice::from_raw_parts(src, len),
                &mut next,
                dst.off_heap(),
            );
            (Ok(Term::from_raw_bits(hp as u64 | 2)), next)
        }
    }

    /// Copy an ordered-set result and its singleton list into one heap allocation.
    // Port of erts/emulator/beam/erl_db_tree.c:1019 (db_get_tree_common), OTP-29.1.1.
    #[inline(always)]
    pub(in crate::db) fn copy_cons<H: HeapWithOffHeap>(
        &self,
        keypos: usize,
        offset: usize,
        dst: &mut H,
    ) -> Term {
        let size = self.alloc_words() + 2;
        let hp = dst.alloc_halloc(size);
        self.copy_cons_to(keypos, offset, (hp, size), dst)
    }

    /// The singleton list of the row in the block of `size` words that was just allocated.
    #[inline(always)]
    fn copy_cons_to<H: HeapWithOffHeap>(
        &self,
        keypos: usize,
        offset: usize,
        (hp, size): (*mut u64, usize),
        dst: &mut H,
    ) -> Term {
        let (list, next) = self.copy_cons_at(keypos, offset, hp, dst, Term::NIL);
        dst.hrelease(hp.wrapping_add(size), next);
        list.unwrap_or(Term::NON_VALUE)
    }

    /// [`Self::copy_cons`] for a lookup, which may have no room.
    // Port of erts/emulator/beam/erl_db_tree.c:1019 (db_get_tree_common), OTP-29.1.1.
    #[inline(always)]
    pub(in crate::db) fn look_up(
        &self,
        keypos: usize,
        offset: usize,
        mut dst: LockedHeap<'_>,
    ) -> Term {
        let size = self.alloc_words() + 2;
        let Some(hp) = dst.halloc(size, std::iter::once(self)) else {
            return Term::NON_VALUE;
        };
        self.copy_cons_to(keypos, offset, (hp, size), &mut dst.heap)
    }

    /// Copy the row and cons it onto `tail` in the caller's reserved heap block.
    // Port of erts/emulator/beam/erl_db_hash.c (build_term_list), OTP-29.1.1.
    #[inline(always)]
    pub(super) fn copy_cons_at<H: HeapWithOffHeap>(
        &self,
        keypos: usize,
        offset: usize,
        hp: *mut u64,
        dst: &mut H,
        tail: Term,
    ) -> (Result<Term, EtsError>, *mut u64) {
        let (copy, hp) = self.db_copy_object_from_ets(keypos, offset, hp, dst);
        let Ok(copy) = copy else {
            return (copy, hp);
        };
        // SAFETY: the allocation reserves two additional words after the copied row.
        unsafe {
            hp.write(copy.tagged_word());
            hp.add(1).write(tail.tagged_word());
            (Ok(arinsal_term::raw::make_list(hp)), hp.add(2))
        }
    }

    /// Read a field at a validated one-based tuple position.
    #[inline(always)]
    pub(in crate::db) fn update_field(&self, position: usize) -> Term {
        let tpl = std::ptr::from_ref(self).wrapping_add(1).cast::<u64>();
        // SAFETY: callers hold the row and have checked position against its tuple header.
        unsafe { Term::from_raw_bits(tpl.add(position).read()) }
    }

    /// Replace the word at a validated one-based tuple position. A lookup without a lock may load
    /// it at the same time.
    #[inline(always)]
    pub(in crate::db) fn write_field(&mut self, position: usize, value: Term) {
        let field = self.words_mut_ptr().wrapping_add(position);
        store_shared_word(field, value.tagged_word());
    }

    /// Snapshot the original tuple before writing pointers into an uncompressed row.
    pub(in crate::db) fn tpl_words(&self, len: usize) -> &[u64] {
        let tpl = std::ptr::from_ref(self).wrapping_add(1).cast::<u64>();
        // SAFETY: len is the tuple header plus its fields, all of which are initialized.
        unsafe { std::slice::from_raw_parts(tpl, len) }
    }
}

/// `DbUpdateHandle.old_tpl`: the original tuple words `db_do_update_element` saves before the
/// first resizing change of an uncompressed row. NULL stands for `old_tpl_dflt`, the
/// handle's inline array, so the handle may move; any other value is the `ERTS_ALC_T_TMP` copy
/// of a tuple too large for it.
// Port of erts/emulator/beam/erl_db_util.h (DbUpdateHandle.old_tpl, old_tpl_dflt), OTP-29.1.1.
pub(in crate::db) struct OldTpl(*mut u64);

impl OldTpl {
    /// No saved tuple.
    pub(in crate::db) const NULL: Self = Self(std::ptr::null_mut());

    /// Copy `original` into `old_tpl_dflt`, or into a new `ERTS_ALC_T_TMP` block.
    // Port of erts/emulator/beam/erl_db_util.c (db_do_update_element), OTP-29.1.1.
    #[inline]
    pub(in crate::db) fn save(dflt: &mut [MaybeUninit<u64>; 8], original: &[u64]) -> Self {
        if original.len() <= dflt.len() {
            dflt[..original.len()].write_copy_of_slice(original);
            return Self::NULL;
        }
        let bytes = size_of_val(original);
        let block = erts_alloc_fnf(ErtsAlcType::TMP, bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::TMP, bytes))
            .cast::<u64>()
            .as_ptr();
        // SAFETY: the fresh, word-aligned block holds `original.len()` words and does not overlap
        // the row the words are copied from.
        unsafe { block.copy_from_nonoverlapping(original.as_ptr(), original.len()) };
        Self(block)
    }

    /// The `len` saved words: `old_tpl_dflt` or the TMP block.
    #[inline]
    pub(in crate::db) fn words<'a>(
        &'a self,
        dflt: &'a [MaybeUninit<u64>; 8],
        len: usize,
    ) -> &'a [u64] {
        let words = if self.0.is_null() {
            dflt[..len].as_ptr().cast::<u64>()
        } else {
            self.0.cast_const()
        };
        // SAFETY: `save` initialized `len` words (the tuple header and its fields) in the
        // inline array or in the TMP block, which lives until `free`.
        unsafe { std::slice::from_raw_parts(words, len) }
    }

    /// `if (handle->old_tpl != handle->old_tpl_dflt) erts_free(ERTS_ALC_T_TMP, ..)`.
    // Port of erts/emulator/beam/erl_db_util.c (db_finalize_resize), OTP-29.1.1.
    #[inline]
    pub(in crate::db) fn free(&mut self) {
        if let Some(block) = NonNull::new(std::mem::replace(&mut self.0, std::ptr::null_mut())) {
            erts_free(ErtsAlcType::TMP, block.cast());
        }
    }
}

/// Iterate the saved original tuple fields while its row remains live.
pub(in crate::db) fn old_tpl_fields(words: &[u64]) -> impl Iterator<Item = Term> + Clone + '_ {
    words[1..].iter().map(|&word| {
        // SAFETY: these words were copied from the original tuple's live fields.
        unsafe { Term::from_raw_bits(word) }
    })
}

/// The size of an inline boxed object with no pointers or off-heap references.
// Port of erts/emulator/beam/erl_db_util.c (db_do_update_element) and
// erl_term.h (_TAG_HEADER_MASK, header_arity), OTP-29.1.1.
pub(in crate::db) fn self_contained_words(term: Term) -> Option<usize> {
    if term.word() & 3 != 2 {
        return None;
    }
    // SAFETY: the boxed term's owner keeps its initialized header live.
    let header = unsafe { term.raw_ptr().read() };
    matches!(header & 63, 0x08 | 0x0c | 0x18 | 0x20).then_some((header >> 6) as usize + 1)
}

/// Copy a self-contained value into a same-sized boxed field of an uncompressed row, which a lookup
/// without a lock may copy at the same time.
pub(in crate::db) fn overwrite_self_contained(old: Term, new: Term, words: usize) {
    // SAFETY: the old field is exclusively held but for such lookups, both objects are live for
    // `words` words, and neither owns references or points into the other allocation.
    unsafe { copy_shared_words(new.raw_ptr(), old.raw_ptr().cast_mut(), words) };
}

const STACK_ARRAY_BYTES: usize = STACK_NEED * size_of::<NonNull<TreeNode>>();
const DYNAMIC_STACK_BYTES: usize = size_of::<DbTreeStack>() + STACK_ARRAY_BYTES;

// SAFETY: the array owns unshared storage; the tree lock and its stack flag protect all uses.
unsafe impl Send for OwnedStackSlots {}

impl StackStorage for OwnedStackSlots {
    fn push(&mut self, pos: usize, node: NonNull<TreeNode>) {
        assert!(pos < STACK_NEED);
        let array = self.0.expect("allocated tree stack");
        // SAFETY: pos is within the allocated array, which is held exclusively by this stack.
        unsafe { array.as_ptr().add(pos).write(node) };
    }

    fn get(&self, index: usize) -> NonNull<TreeNode> {
        let array = self.0.expect("allocated tree stack");
        // SAFETY: DbTreeStack reads only entries below its current position; push initialized
        // those entries and the stack holds exclusive access to the array.
        unsafe { array.as_ptr().add(index).read() }
    }
}

impl DbTreeStack {
    // Port of erts/emulator/beam/erl_db_tree.c (db_create_tree), OTP-29.1.1.
    pub(in crate::db) fn create_static(counters: &FlxCtr) -> Self {
        let array = erts_db_alloc(ErtsAlcType::DB_STK, counters, STACK_ARRAY_BYTES).cast();
        Self {
            pos: 0,
            slot: 0,
            entries: OwnedStackSlots(Some(array)),
        }
    }

    // Port of erts/emulator/beam/erl_db_tree.c (db_free_table_continue_tree), OTP-29.1.1.
    pub(in crate::db) fn free_static(&mut self, counters: &FlxCtr) {
        let array = self.entries.0.take().expect("allocated static stack");
        erts_db_free(
            ErtsAlcType::DB_STK,
            counters,
            array.cast(),
            STACK_ARRAY_BYTES,
        );
    }

    // Port of erts/emulator/beam/erl_db_tree.c (db_free_table_continue_tree,
    // do_free_tree_continue), OTP-29.1.1.
    pub(in crate::db) fn free_table_continue(
        &mut self,
        root: &mut super::Link,
        deletion: &mut usize,
        counters: &FlxCtr,
        reds: &mut isize,
    ) {
        if *deletion == 0 {
            self.clear();
            *deletion = 1;
            if let Some(root) = root.take() {
                self.push_owned(root);
            }
        }
        while let Some(ptr) = self.pop() {
            // SAFETY: during deletion the static stack owns each node pushed by push_owned.
            let mut node = super::TreeDbTerm::owning(ptr);
            loop {
                if let Some(child) = node.prefix.left.take().or_else(|| node.prefix.right.take()) {
                    self.push_owned(node);
                    node = child;
                } else {
                    super::db_free_term(counters, node);
                    *reds -= 1;
                    if *reds < 0 {
                        return;
                    }
                    break;
                }
            }
        }
        self.reset();
    }

    fn push_owned(&mut self, node: super::TreeDbTerm) {
        self.push(&node);
        std::mem::forget(node);
    }
}

/// One acquisition of the static stack, or an owned dynamic stack when the static stack is busy.
pub(in crate::db) struct DbTreeStackGuard<'a> {
    /// The table whose static stack this may be; `None` for a CA tree, which has none.
    table: Option<&'a TreeRoot>,
    /// `tb->common.counters`, charged for a dynamic stack.
    counters: &'a crate::db::flxctr::FlxCtr,
    stack: NonNull<DbTreeStack>,
}

// SAFETY: the table lock excludes mutation, and the busy word grants a unique stack acquisition.
unsafe impl Sync for TreeRoot {}

/// States of `TreeRoot::is_stack_busy`: empty (no cached path to check in `find_node`),
/// busy (acquired by a reader), or cached (released with `pos > 0`).
const STACK_EMPTY: usize = 0;
const STACK_BUSY: usize = 1;
const STACK_CACHED: usize = 2;

impl TreeRoot {
    /// True when the static stack was released with a non-empty cached path.
    #[inline]
    pub(in crate::db) fn has_cached_stack(&self) -> bool {
        self.is_stack_busy.load(Ordering::Relaxed) == STACK_CACHED
    }

    // Port of erts/emulator/beam/erl_db_tree.c (get_static_stack), OTP-29.1.1.
    #[inline]
    pub(in crate::db) fn get_static_stack<'a>(
        &'a self,
        counters: &'a crate::db::flxctr::FlxCtr,
    ) -> Option<DbTreeStackGuard<'a>> {
        if self.is_stack_busy.swap(STACK_BUSY, Ordering::Acquire) == STACK_BUSY {
            return None;
        }
        Some(DbTreeStackGuard {
            table: Some(self),
            counters,
            stack: NonNull::new(self.static_stack.get()).expect("inline tree stack"),
        })
    }

    // Port of erts/emulator/beam/erl_db_tree.c (get_any_stack), OTP-29.1.1.
    pub(in crate::db) fn get_any_stack<'a>(
        &'a self,
        counters: &'a crate::db::flxctr::FlxCtr,
    ) -> DbTreeStackGuard<'a> {
        if let Some(stack) = self.get_static_stack(counters) {
            return stack;
        }
        DbTreeStackGuard::dynamic(counters)
    }
}

impl<'a> DbTreeStackGuard<'a> {
    /// `get_any_stack` without a static stack to take (`stack_container == NULL`, a CA tree, or
    /// a busy one): a `DB_STK` block from `ets_alloc` for this call.
    // Port of erts/emulator/beam/erl_db_tree.c:97-111 (get_any_stack), OTP-29.1.1.
    pub(in crate::db) fn dynamic(counters: &'a crate::db::flxctr::FlxCtr) -> Self {
        let stack =
            erts_db_alloc(ErtsAlcType::DB_STK, counters, DYNAMIC_STACK_BYTES).cast::<DbTreeStack>();
        let array = stack.as_ptr().wrapping_add(1).cast();
        // SAFETY: the unpublished allocation has a word-aligned stack header and array.
        unsafe {
            stack.write(DbTreeStack {
                pos: 0,
                slot: 0,
                entries: OwnedStackSlots(NonNull::new(array)),
            });
        }
        DbTreeStackGuard {
            table: None,
            counters,
            stack,
        }
    }
}

impl std::ops::Deref for DbTreeStackGuard<'_> {
    type Target = DbTreeStack;

    fn deref(&self) -> &DbTreeStack {
        // SAFETY: this guard owns the acquisition or the dynamic allocation.
        unsafe { self.stack.as_ref() }
    }
}

impl std::ops::DerefMut for DbTreeStackGuard<'_> {
    fn deref_mut(&mut self) -> &mut DbTreeStack {
        // SAFETY: this guard has exclusive access until release.
        unsafe { self.stack.as_mut() }
    }
}

impl DbTreeStackGuard<'_> {
    /// Release the stack at the end of `find_node`.
    #[inline(always)]
    pub(in crate::db) fn release(self) {
        ManuallyDrop::new(self).release_stack();
    }

    // Port of erts/emulator/beam/erl_db_tree.c (release_stack), OTP-29.1.1.
    #[inline(always)]
    fn release_stack(&self) {
        if let Some(table) = self.table
            && self.stack.as_ptr() == table.static_stack.get()
        {
            let next = if self.is_empty() {
                STACK_EMPTY
            } else {
                STACK_CACHED
            };
            table.is_stack_busy.store(next, Ordering::Release);
        } else {
            erts_db_free(
                ErtsAlcType::DB_STK,
                self.counters,
                self.stack.cast(),
                DYNAMIC_STACK_BYTES,
            );
        }
    }
}

impl Drop for DbTreeStackGuard<'_> {
    fn drop(&mut self) {
        self.release_stack();
    }
}

impl StoredTerm {
    #[inline]
    pub(super) fn tuple_term(&self) -> Term {
        let ptr = std::ptr::from_ref(self).wrapping_add(1).cast::<u64>();
        // SAFETY: the tuple header begins the trailing words of every published DbTerm.
        unsafe { Term::from_raw_bits((ptr as u64) | 2) }
    }

    // Port of erts/emulator/beam/erl_db_util.h (db_alloced_size_comp), OTP-29.1.1.
    pub(super) fn compressed_allocation_bytes(&self) -> usize {
        let tpl = std::ptr::from_ref(self).wrapping_add(1).cast::<u64>();
        // SAFETY: each compressed row stores its allocation size just after the inline tuple.
        unsafe { tpl.add(self.arity() + 1).read() as usize }
    }

    // Port of erts/emulator/beam/erl_db_util.c (elem2ext), OTP-29.1.1.
    fn encoded_element(&self, index: usize, offset: usize) -> Option<&[u8]> {
        let field = self.update_field(index + 1).word() as usize;
        if field & 3 != 0 {
            return None;
        }
        let tpl = std::ptr::from_ref(self).wrapping_add(1).cast::<u8>();
        let start = field >> 2;
        let end = self.compressed_allocation_bytes() - offset - size_of::<StoredTerm>();
        // SAFETY: the stored offset addresses initialized external bytes in this row. The
        // allocation includes initialized padding, and the row stays borrowed by the slice.
        Some(unsafe { std::slice::from_raw_parts(tpl.add(start), end - start) })
    }

    pub(in crate::db) fn is_encoded_element(&self, index: usize) -> bool {
        self.is_compressed() && self.update_field(index + 1).word() & 3 == 0
    }

    pub(in crate::db) fn decode_element(
        &self,
        index: usize,
        offset: usize,
        factory: &mut HeapFactory,
    ) -> Result<Term, EtsError> {
        let bytes = self.encoded_element(index, offset).expect("encoded field");
        // SAFETY: the bytes and their internal references come from the live compressed row.
        Ok(unsafe { arinsal_external::external_dec_term::erts_decode_ext_ets(factory, bytes) }?)
    }

    pub(in crate::db) fn decoded_element_words(
        &self,
        index: usize,
        offset: usize,
    ) -> Result<usize, EtsError> {
        let bytes = self.encoded_element(index, offset).expect("encoded field");
        Ok(arinsal_external::external_dec_size::erts_decode_ext_size_ets(bytes)?)
    }

    // Port of erts/emulator/beam/erl_db_util.c (db_copy_from_comp), OTP-29.1.1.
    #[cold]
    #[inline(never)]
    pub(in crate::db) fn copy_from_comp<H: HeapWithOffHeap>(
        &self,
        keypos: usize,
        offset: usize,
        hpp: &mut *mut u64,
        dst: &mut H,
    ) -> Result<Term, EtsError> {
        let arity = self.arity();
        let hp = *hpp;
        // SAFETY: the caller's block holds this row's decoded size; `hp[0]` is the tuple header.
        unsafe {
            hp.write((arity as u64) << 6);
        }
        *hpp = hp.wrapping_add(arity + 1);
        let key = self.key(keypos);
        // SAFETY: the block has `size_object(key)` words after the tuple fields.
        let copied_key = unsafe { copy_struct_at(key, size_object(key), hpp, dst) };
        // SAFETY: the key slot lies inside the tuple.
        unsafe { hp.add(keypos).write(copied_key.word()) };
        let mut factory =
            HeapFactory::static_init(*hpp, self.term_size_words() - (arity + 1), dst.off_heap());
        for position in (1..=arity).rev() {
            if position != keypos {
                let value = self.update_field(position);
                let value = if value.is_immed() {
                    value
                } else {
                    self.decode_element(position - 1, offset, &mut factory)?
                };
                // SAFETY: each non-key field has its slot in the tuple.
                unsafe { hp.add(position).write(value.word()) };
            }
        }
        *hpp = factory.cursor();
        factory.erts_factory_close();
        // SAFETY: `hp` is the tuple header just written.
        Ok(unsafe { Term::from_raw_bits(hp as u64 | 2) })
    }

    // Port of erl_db_util.c (db_free_term, db_store_term), OTP-29.1.1.
    #[inline]
    pub(super) fn clear_payload(&mut self) {
        let head = std::mem::take(&mut self.first_oh);
        // SAFETY: the row owns the live entries, which may be unaligned in a compressed row.
        unsafe {
            if self.is_compressed() {
                cleanup_off_heap_comp(head);
            } else {
                cleanup_off_heap(head);
            }
        }
    }

    /// The off-heap chain retained by this row while thread progress is blocked.
    // Port of erts/emulator/beam/erl_db_util.h (DbTerm.first_oh), OTP-29.1.1.
    pub(in crate::db) fn first_oh(&self) -> usize {
        self.first_oh
    }

    // Port of erts/emulator/beam/erl_bif_info.c (erts_bld_bin_list), OTP-29.1.1.
    pub(in crate::db) fn for_each_binary(&self, visit: impl FnMut(usize, usize, usize)) {
        // SAFETY: the borrow keeps the row and the chain's binary references live.
        unsafe {
            if self.is_compressed() {
                arinsal_term::raw::for_each_off_heap_binary_comp(self.first_oh, visit);
            } else {
                arinsal_term::raw::for_each_off_heap_binary(self.first_oh, visit);
            }
        }
    }
}

// Port of erts/emulator/beam/erl_db_util.c (db_size_dbterm_comp, db_store_term_comp,
// copy_to_comp), OTP-29.1.1.
pub(in crate::db) fn store_term_comp<P: Prefix>(
    old: Option<&mut DbTerm<P>>,
    fresh: &mut Option<DbTerm<P>>,
    term: Term,
    keypos: usize,
    expanded_words: usize,
    counters: Option<&FlxCtr>,
) {
    // `tuple_val(obj)`: every caller stores a validated tuple.
    let tuple = Tuple::try_from(term).expect("db_store_term_comp of a tuple");
    let arity = tuple.arity();
    let key = tuple.get(keypos - 1).expect("validated key position");
    let key_words = size_object(key);
    let inline_words = arity + 2 + key_words;
    let mut encoded_bytes = 0;
    for position in (1..=arity).rev() {
        let field = tuple.get(position - 1).expect("tuple field");
        if position != keypos && !field.is_immed() {
            encoded_bytes += erts_encode_ext_size_ets(field);
        }
    }
    let payload_words = inline_words + encoded_bytes.div_ceil(size_of::<u64>());
    let allocation_bytes = (DbTerm::<P>::HEAD_WORDS + payload_words) * size_of::<u64>();
    let row = if let Some(old) = old {
        let old_payload_words =
            old.compressed_allocation_bytes() / size_of::<u64>() - DbTerm::<P>::HEAD_WORDS;
        old.clear_payload();
        old.resize(counters, old_payload_words, payload_words);
        old
    } else {
        fresh.insert(super::new_block(counters, payload_words))
    };
    let tpl = row.tpl_ptr();
    let mut top = tpl.wrapping_add(inline_words).cast::<u8>();
    // SAFETY: the row is exclusive, with room for its tuple, alloc_size, copied key and
    // all encoded fields. Each source term lives outside the destination allocation.
    unsafe {
        tpl.write(term.raw_ptr().read());
        tpl.add(arity + 1).write(allocation_bytes as u64);
        row.data.meta.set(expanded_words as u64 | COMPRESSED_BIT);
        let key_start = tpl.add(arity + 2).cast::<MaybeUninit<u64>>();
        let mut key_heap =
            BlockHeap::over_uninit(std::slice::from_raw_parts_mut(key_start, key_words));
        tpl.add(keypos).write(copy_term(key, &mut key_heap).word());
        row.data.first_oh = key_heap.into_off_heap();
        for (index, field) in tuple.elements().enumerate() {
            if index + 1 == keypos {
                continue;
            }
            let slot = tpl.add(index + 1);
            if field.is_immed() {
                slot.write(field.word());
            } else {
                slot.write((top.offset_from(tpl.cast()) as u64) << 2);
                let bytes = erts_encode_ext_ets(field, top, &mut row.data.first_oh);
                top = top.add(bytes);
            }
        }
        debug_assert_eq!(top, tpl.add(inline_words).cast::<u8>().add(encoded_bytes));
        top.write_bytes(
            0,
            allocation_bytes
                - DbTerm::<P>::HEAD_WORDS * size_of::<u64>()
                - inline_words * size_of::<u64>()
                - encoded_bytes,
        );
    }
}

/// Store a caller's tuple in the contiguous payload used by shallow row and element copies.
// Port of erts/emulator/beam/erl_db_util.c:3559 (db_store_term), OTP-29.1.1.
pub(in crate::db) fn store_term<P: Prefix>(
    old: Option<&mut DbTerm<P>>,
    fresh: &mut Option<DbTerm<P>>,
    term: Term,
    counters: Option<&FlxCtr>,
) {
    // `tuple_val(obj)`, `arityval(*tup)`: every caller stores a validated tuple.
    let source = (term.tagged_word() & !7) as *const u64;
    // SAFETY: the caller's live tuple starts with its arity header.
    let arity = (unsafe { source.read() } >> 6) as usize;
    let mut inline_sizes = [MaybeUninit::<usize>::uninit(); 8];
    let default = NonNull::from(&mut inline_sizes).cast::<usize>();
    let sizes = if arity > inline_sizes.len() {
        let bytes = arity * size_of::<usize>();
        erts_alloc_fnf(ErtsAlcType::TMP, bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::TMP, bytes))
            .cast::<usize>()
    } else {
        default
    };

    let mut size = arity + 1;
    let mut all_immed = true;
    // SAFETY: the live tuple has arity initialized fields past its header, and
    // sizes holds at least arity slots in either the local array or the TMP block.
    unsafe {
        for i in 0..arity {
            let element = Term::from_raw_bits(source.add(i + 1).read());
            if element.is_immed() {
                sizes.as_ptr().add(i).write(0);
            } else {
                all_immed = false;
                let words = size_object(element);
                sizes.as_ptr().add(i).write(words);
                size += words;
            }
        }
    }

    let block = if let Some(old) = old {
        debug_assert_eq!(old.data.meta.get() & COMPRESSED_BIT, 0);
        let head = std::mem::take(&mut old.data.first_oh);
        // SAFETY: the exclusive table or base-node lock protects the old payload
        // and its owned off-heap chain until this call finishes.
        unsafe { cleanup_off_heap(head) };
        let old_size = old.data.term_size_words();
        old.resize(counters, old_size, size);
        old
    } else {
        fresh.insert(super::new_block(counters, size))
    };

    {
        let mut top = block.tpl_ptr();
        // SAFETY: the resized payload has size words, the source is independent of it,
        // and the sizing pass initialized every field size used by the copy.
        unsafe {
            if all_immed {
                std::ptr::copy_nonoverlapping(source, top, size);
                block.data.first_oh = 0;
                block.data.meta.set((size as u64) | FLAT_IMMED_BIT);
            } else {
                let mut off_heap = BlockHeap::over_uninit(std::slice::from_raw_parts_mut(
                    top.cast::<MaybeUninit<u64>>(),
                    size,
                ));
                top.write(source.read());
                top = top.add(1);
                let mut hpp = top.add(arity);
                for i in 0..arity {
                    let element = Term::from_raw_bits(source.add(i + 1).read());
                    let words = sizes.as_ptr().add(i).read();
                    let copied = copy_ets_element_into(element, words, &mut hpp, &mut off_heap);
                    top.write(copied.tagged_word());
                    top = top.add(1);
                }
                debug_assert_eq!(hpp, block.tpl_ptr().add(size));
                block.data.first_oh = off_heap.into_off_heap();
            }
        }
    }

    if sizes != default {
        erts_free(ErtsAlcType::TMP, sizes.cast());
    }
}

// Port of erl_db_util.c (db_store_term), OTP-29.1.1.
#[inline]
pub(super) fn fill_block<P: Prefix>(block: &mut DbTerm<P>, fill: impl FnOnce(&mut BlockHeap<'_>)) {
    let size = block.data.term_size_words();
    let top = block.tpl_ptr();
    // SAFETY: this unpublished or exclusively locked row has size trailing heap words.
    let words = unsafe { std::slice::from_raw_parts_mut(top.cast::<MaybeUninit<u64>>(), size) };
    let mut copy = BlockHeap::over_uninit(words);
    fill(&mut copy);
    block.data.first_oh = copy.into_off_heap();
}

// Port of erl_db_util.c (db_store_term, db_finalize_resize), OTP-29.1.1.
#[inline]
pub(in crate::db) fn copy_ets_tuple(
    heap: &mut BlockHeap<'_>,
    arity: usize,
    fields: impl Iterator<Item = (Term, usize)>,
) {
    // SAFETY: the store and resize paths retain every field and reserve their measured sizes.
    unsafe { heap.copy_ets_tuple(arity, fields) }
}
