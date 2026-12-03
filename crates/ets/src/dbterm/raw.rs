//! Port of erts/emulator/beam/erl_db_util.c, OTP-29.1.1.

use super::{BlockHeap, COMPRESSED_BIT, Compressed, DbTerm, EtsError, Prefix, StoredTerm, Term};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_term::raw::{Tuple, cleanup_off_heap, copy_ets_element_into};
use arinsal_term::size_object;
use std::mem::MaybeUninit;
use std::ptr::NonNull;

impl super::DbTreeStack {
    // Port of erts/emulator/beam/erl_db_tree.c (db_free_table_continue_tree,
    // do_free_tree_continue), OTP-29.1.1.
    pub(crate) fn free_table_continue(
        &mut self,
        root: &mut super::Link,
        deletion: &mut bool,
        counters: &crate::flxctr::FlxCtr,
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
                    counters.add(crate::MEM_COUNTER_ID, -(node.db_size_words() as isize));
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

    fn compressed_offset(&self) -> usize {
        let tuple = self.tuple_term();
        arinsal_term::erl_term::tuple_arity(tuple).expect("compressed DbTerm tuple") + 1
    }

    fn compressed_slot(&self) -> *const *mut Compressed {
        let ptr = std::ptr::from_ref(self).wrapping_add(1).cast::<u64>();
        ptr.wrapping_add(self.compressed_offset()).cast()
    }

    pub(super) fn compressed_data(&self) -> &Compressed {
        // SAFETY: COMPRESSED_BIT means the slot contains the live descriptor this row owns.
        unsafe { &**self.compressed_slot() }
    }

    pub(super) fn write_compressed_data(&mut self, data: Compressed) {
        let offset = self.compressed_offset();
        let slot = self
            .words_mut_ptr()
            .wrapping_add(offset)
            .cast::<*mut Compressed>();
        // SAFETY: copy_to_comp reserved one slot just after the tuple, and the row is exclusive.
        unsafe { slot.write(Box::into_raw(Box::new(data))) };
    }

    // Port of erl_db_util.c (db_free_term, db_store_term), OTP-29.1.1.
    #[inline]
    pub(super) fn clear_payload(&mut self) {
        let head = std::mem::take(&mut self.first_oh);
        // SAFETY: this DbTerm owns its off-heap list, which lies in the still-live payload.
        unsafe { arinsal_term::raw::cleanup_off_heap(head) };
        if self.meta & COMPRESSED_BIT != 0 {
            self.clear_compressed_data();
        }
    }

    #[inline(never)]
    fn clear_compressed_data(&mut self) {
        // SAFETY: this row exclusively owns the Box saved in its initialized slot.
        unsafe { drop(Box::from_raw(*self.compressed_slot())) };
        self.meta &= !COMPRESSED_BIT;
    }

    // Port of erl_db_util.c (db_foreach_offheap), OTP-29.1.1.
    pub(crate) fn for_each_binary(&self, visit: impl FnMut(usize, usize, usize)) {
        // SAFETY: the borrow keeps the row and the chain's binary references live.
        unsafe { arinsal_term::raw::for_each_off_heap_binary(self.first_oh, visit) };
    }
}

/// Store a caller's tuple in the contiguous payload used by shallow row and element copies.
// Port of erts/emulator/beam/erl_db_util.c:3559 (db_store_term), OTP-29.1.1.
pub(crate) fn store_term<P: Prefix>(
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
pub(crate) fn copy_ets_tuple(
    heap: &mut BlockHeap<'_>,
    arity: usize,
    fields: impl Iterator<Item = (Term, usize)>,
) -> Result<(), EtsError> {
    // SAFETY: the store and resize paths retain every field and reserve their measured sizes.
    unsafe { heap.copy_ets_tuple(arity, fields) }.map_err(EtsError::from)
}
