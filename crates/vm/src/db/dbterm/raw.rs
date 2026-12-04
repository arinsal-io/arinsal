//! Port of erts/emulator/beam/erl_db_util.c, OTP-29.1.1.

use super::{BlockHeap, COMPRESSED_BIT, DbTerm, EtsError, Prefix, StoredTerm, Term};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_external::{EncodeError, erts_encode_ext_ets, erts_encode_ext_size_ets};
use arinsal_term::raw::{Tuple, cleanup_off_heap, cleanup_off_heap_comp, copy_ets_element_into};
use arinsal_term::{HeapAlloc, HeapReservation, copy_term, size_object};
use std::mem::MaybeUninit;
use std::ptr::NonNull;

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
                meta: size as u64,
            });
        }
        let mut temporary = Self(ptr);
        let dest = temporary.dbterm_mut();
        // SAFETY: the trailing words are fresh and exclusively owned by temporary.
        let words = unsafe {
            std::slice::from_raw_parts_mut(dest.words_mut_ptr().cast::<MaybeUninit<u64>>(), size)
        };
        let mut factory = BlockHeap::over_uninit(words);
        row.copy_from_comp(keypos, offset, &mut factory)?;
        dest.first_oh = factory.into_off_heap();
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

impl StoredTerm {
    /// Read a field at a validated one-based tuple position.
    #[inline(always)]
    pub(in crate::db) fn update_field(&self, position: usize) -> Term {
        let tpl = std::ptr::from_ref(self).wrapping_add(1).cast::<u64>();
        // SAFETY: callers hold the row and have checked position against its tuple header.
        unsafe { Term::from_raw_bits(tpl.add(position).read()) }
    }

    /// Replace the word at a validated one-based tuple position.
    #[inline(always)]
    pub(in crate::db) fn write_field(&mut self, position: usize, value: Term) {
        // SAFETY: the verified field belongs to the exclusively held tuple.
        unsafe {
            self.words_mut_ptr()
                .add(position)
                .write(value.tagged_word())
        };
    }

    /// Snapshot the original tuple before writing pointers into an uncompressed row.
    pub(in crate::db) fn tpl_words(&self, len: usize) -> &[u64] {
        let tpl = std::ptr::from_ref(self).wrapping_add(1).cast::<u64>();
        // SAFETY: len is the tuple header plus its fields, all of which are initialized.
        unsafe { std::slice::from_raw_parts(tpl, len) }
    }
}

/// View the saved original tuple words while its row remains live.
pub(in crate::db) fn saved_old_tpl(words: &[MaybeUninit<u64>]) -> &[u64] {
    // SAFETY: the uncompressed resize path initialized exactly this prefix of old_tpl_dflt.
    unsafe { std::slice::from_raw_parts(words.as_ptr().cast(), words.len()) }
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

/// Copy a self-contained value into a same-sized boxed field of an uncompressed row.
pub(in crate::db) fn overwrite_self_contained(old: Term, new: Term, words: usize) {
    // SAFETY: the old field is exclusively held, both objects are live for words words,
    // and neither owns references or points into the other allocation.
    unsafe { std::ptr::copy_nonoverlapping(new.raw_ptr(), old.raw_ptr().cast_mut(), words) };
}

impl super::DbTreeStack {
    // Port of erts/emulator/beam/erl_db_tree.c (db_free_table_continue_tree,
    // do_free_tree_continue), OTP-29.1.1.
    pub(in crate::db) fn free_table_continue(
        &mut self,
        root: &mut super::Link,
        deletion: &mut bool,
        counters: &crate::db::flxctr::FlxCtr,
        reds: &mut isize,
    ) {
        if !*deletion {
            self.clear();
            *deletion = true;
            if let Some(root) = root.take() {
                self.push_owned(root);
            }
        }
        while let Some(ptr) = self.pop() {
            // SAFETY: during deletion the static stack owns each node pushed by push_owned.
            let mut node = super::TreeDbTerm { ptr };
            loop {
                if let Some(child) = node.prefix.left.take().or_else(|| node.prefix.right.take()) {
                    self.push_owned(node);
                    node = child;
                } else {
                    counters.add(crate::db::MEM_COUNTER_ID, -(node.db_size_words() as isize));
                    drop(node);
                    *reds -= 1;
                    if *reds < 0 {
                        return;
                    }
                    break;
                }
            }
        }
        *self = Self::new();
    }

    fn push_owned(&mut self, node: super::TreeDbTerm) {
        self.push(&node);
        std::mem::forget(node);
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

    pub(in crate::db) fn decode_element<H: HeapAlloc + ?Sized>(
        &self,
        index: usize,
        offset: usize,
        heap: &mut HeapReservation<'_, H>,
    ) -> Result<Term, EtsError> {
        let bytes = self.encoded_element(index, offset).expect("encoded field");
        // SAFETY: the bytes and their internal references come from the live compressed row.
        Ok(unsafe { arinsal_external::external_dec_term::erts_decode_ext_ets(heap, bytes) }?)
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
    pub(in crate::db) fn copy_from_comp<H: HeapAlloc>(
        &self,
        keypos: usize,
        offset: usize,
        dst: &mut H,
    ) -> Result<Term, EtsError> {
        let arity = self.arity();
        let tuple_words = arity + 1;
        let tuple = dst.alloc_halloc(tuple_words);
        let key = self.key(keypos);
        let copied_key = copy_term(key, dst)?;
        let mut factory =
            HeapReservation::new(dst, self.term_size_words() - tuple_words - size_object(key));
        // SAFETY: this fresh tuple has a word for its header and each decoded field.
        unsafe {
            tuple.write((arity as u64) << 6);
            tuple.add(keypos).write(copied_key.word());
            for position in (1..=arity).rev() {
                if position != keypos {
                    let value = self.update_field(position);
                    let value = if value.is_immed() {
                        value
                    } else {
                        self.decode_element(position - 1, offset, &mut factory)?
                    };
                    tuple.add(position).write(value.word());
                }
            }
            Ok(Term::from_raw_bits(tuple as u64 | 2))
        }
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

    // Port of erl_db_util.c (db_foreach_offheap), OTP-29.1.1.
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
) -> Result<(), EtsError> {
    let tuple = Tuple::try_from(term).map_err(|_| EtsError::BadArg)?;
    let arity = tuple.arity();
    let key = tuple.get(keypos - 1).expect("validated key position");
    let key_words = size_object(key);
    let inline_words = arity + 2 + key_words;
    let mut encoded_bytes = 0;
    let encode_error = |error| match error {
        EncodeError::BadArg => EtsError::BadArg,
        EncodeError::SystemLimit => EtsError::Term(arinsal_term::TermError::SystemLimit),
    };
    for position in (1..=arity).rev() {
        let field = tuple.get(position - 1).expect("tuple field");
        if position != keypos && !field.is_immed() {
            encoded_bytes += erts_encode_ext_size_ets(field).map_err(encode_error)?;
        }
    }
    let payload_words = inline_words + encoded_bytes.div_ceil(size_of::<u64>());
    let allocation_bytes = (DbTerm::<P>::HEAD_WORDS + payload_words) * size_of::<u64>();
    let row = if let Some(old) = old {
        let old_payload_words =
            old.compressed_allocation_bytes() / size_of::<u64>() - DbTerm::<P>::HEAD_WORDS;
        old.clear_payload();
        old.resize(old_payload_words, payload_words);
        old
    } else {
        fresh.insert(super::new_block(payload_words))
    };
    let tpl = row.tpl_ptr();
    let mut top = tpl.wrapping_add(inline_words).cast::<u8>();
    // SAFETY: the row is exclusive, with room for its tuple, alloc_size, copied key and
    // all encoded fields. Each source term lives outside the destination allocation.
    unsafe {
        tpl.write(term.raw_ptr().read());
        tpl.add(arity + 1).write(allocation_bytes as u64);
        row.data.meta = expanded_words as u64 | COMPRESSED_BIT;
        let key_start = tpl.add(arity + 2).cast::<MaybeUninit<u64>>();
        let mut key_heap =
            BlockHeap::over_uninit(std::slice::from_raw_parts_mut(key_start, key_words));
        tpl.add(keypos).write(copy_term(key, &mut key_heap)?.word());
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
                let bytes = erts_encode_ext_ets(field, top, &mut row.data.first_oh)
                    .map_err(encode_error)?;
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
    Ok(())
}

/// Store a caller's tuple in the contiguous payload used by shallow row and element copies.
// Port of erts/emulator/beam/erl_db_util.c:3559 (db_store_term), OTP-29.1.1.
pub(in crate::db) fn store_term<P: Prefix>(
    old: Option<&mut DbTerm<P>>,
    fresh: &mut Option<DbTerm<P>>,
    term: Term,
) -> Result<isize, EtsError> {
    let tuple = Tuple::try_from(term).map_err(|_| EtsError::BadArg)?;
    let arity = tuple.arity();
    let source = (tuple.term().tagged_word() & !7) as *const u64;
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
    // SAFETY: the live tuple has arity initialized fields past its header, and
    // sizes holds at least arity slots in either the local array or the TMP block.
    unsafe {
        for i in 0..arity {
            let element = Term::from_raw_bits(source.add(i + 1).read());
            let words = size_object(element);
            sizes.as_ptr().add(i).write(words);
            size += words;
        }
    }

    let (block, old_size) = if let Some(old) = old {
        debug_assert_eq!(old.data.meta & COMPRESSED_BIT, 0);
        let head = std::mem::take(&mut old.data.first_oh);
        // SAFETY: the exclusive table or base-node lock protects the old payload
        // and its owned off-heap chain until this call finishes.
        unsafe { cleanup_off_heap(head) };
        let old_size = old.data.term_size_words();
        old.resize(old_size, size);
        (old, old_size)
    } else {
        (fresh.insert(super::new_block(size)), 0)
    };

    let result = (|| {
        let mut top = block.tpl_ptr();
        // SAFETY: the resized payload has size words, the source is independent of it,
        // and the sizing pass initialized every field size used by the copy.
        unsafe {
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
                let copied = copy_ets_element_into(element, words, &mut hpp, &mut off_heap)?;
                top.write(copied.tagged_word());
                top = top.add(1);
            }
            debug_assert_eq!(hpp, block.tpl_ptr().add(size));
            block.data.first_oh = off_heap.into_off_heap();
        }
        Ok(size as isize - old_size as isize)
    })();

    if sizes != default {
        erts_free(ErtsAlcType::TMP, sizes.cast());
    }
    result
}

// Port of erl_db_util.c (db_store_term), OTP-29.1.1.
#[inline]
pub(super) fn fill_block<P: Prefix>(
    block: &mut DbTerm<P>,
    fill: impl FnOnce(&mut BlockHeap<'_>) -> Result<(), EtsError>,
) -> Result<(), EtsError> {
    let size = block.data.term_size_words();
    let top = block.tpl_ptr();
    // SAFETY: this unpublished or exclusively locked row has size trailing heap words.
    let words = unsafe { std::slice::from_raw_parts_mut(top.cast::<MaybeUninit<u64>>(), size) };
    let mut copy = BlockHeap::over_uninit(words);
    fill(&mut copy)?;
    block.data.first_oh = copy.into_off_heap();
    Ok(())
}

// Port of erl_db_util.c (db_store_term, db_finalize_resize), OTP-29.1.1.
#[inline]
pub(in crate::db) fn copy_ets_tuple(
    heap: &mut BlockHeap<'_>,
    arity: usize,
    fields: impl Iterator<Item = (Term, usize)>,
) -> Result<(), EtsError> {
    // SAFETY: the store and resize paths retain every field and reserve their measured sizes.
    unsafe { heap.copy_ets_tuple(arity, fields) }.map_err(EtsError::from)
}
