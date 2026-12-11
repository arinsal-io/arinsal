//! Port of erts/emulator/beam/erl_term.h (in-place constructors) and
//! bif.c (tuple BIFs), OTP-29.1.1.
use super::{
    ConsHeapChain, ConsListBuilder, HeapBlockBuilder, TermBuilder, Tuple3Chain, TupleBuilder,
};
use crate::TemporaryHeap;
use crate::raw::cons_at;
use crate::record_table::RecordLayout;
use crate::{
    ARITY, Atom, BIN_REF, HeapAlloc, HeapReservation, MAP_HEADER_FLATMAP, NEG_BIG, POS_BIG,
    ProcessHeap, RECORD, RefcBinary, Term, TermError,
};

#[inline(always)]
fn store_at(slot: *mut u64, word: u64) {
    // SAFETY: the constructors own their reserved destination words, and chain cursors
    // address live, exclusively owned slots on the same heap.
    unsafe { slot.write(word) }
}

/// `TUPLE2(hp, a, b)`.
// Port of erts/emulator/beam/erl_term.h (TUPLE2), OTP-29.1.1.
#[inline(always)]
pub(super) fn tuple2_at(hp: *mut u64, a: Term, b: Term) -> Term {
    store_at(hp, (2 << 6) | ARITY);
    store_at(hp.wrapping_add(1), a.bits());
    store_at(hp.wrapping_add(2), b.bits());
    Term::from_ptr(hp, 2)
}

/// `TUPLE3(hp, a, b, c)`.
// Port of erts/emulator/beam/erl_term.h (TUPLE3), OTP-29.1.1.
#[inline(always)]
pub(super) fn tuple3_at(hp: *mut u64, a: Term, b: Term, c: Term) -> Term {
    store_at(hp, (3 << 6) | ARITY);
    store_at(hp.wrapping_add(1), a.bits());
    store_at(hp.wrapping_add(2), b.bits());
    store_at(hp.wrapping_add(3), c.bits());
    Term::from_ptr(hp, 2)
}

/// `TUPLE4(hp, a, b, c, d)`.
// Port of erts/emulator/beam/erl_term.h (TUPLE4), OTP-29.1.1.
#[inline(always)]
pub(super) fn tuple4_at(hp: *mut u64, a: Term, b: Term, c: Term, d: Term) -> Term {
    store_at(hp, (4 << 6) | ARITY);
    store_at(hp.wrapping_add(1), a.bits());
    store_at(hp.wrapping_add(2), b.bits());
    store_at(hp.wrapping_add(3), c.bits());
    store_at(hp.wrapping_add(4), d.bits());
    Term::from_ptr(hp, 2)
}

/// `MAP1(hp, key, value)` with its two-word key tuple after the flatmap.
// Port of erts/emulator/beam/erl_term.h (MAP1), OTP-29.1.1.
#[inline(always)]
pub(super) fn map1_at(hp: *mut u64, key: Term, value: Term) -> Term {
    store_at(hp, MAP_HEADER_FLATMAP);
    store_at(hp.wrapping_add(1), 1);
    let keys = hp.wrapping_add(4);
    store_at(keys, (1 << 6) | ARITY);
    store_at(keys.wrapping_add(1), key.bits());
    store_at(hp.wrapping_add(2), Term::from_ptr(keys, 2).bits());
    store_at(hp.wrapping_add(3), value.bits());
    Term::from_ptr(hp, 2)
}

/// `MAP2(hp, k1, v1, k2, v2)` with its three-word key tuple after the flatmap; the keys must
/// already be in map key order.
// Port of erts/emulator/beam/erl_term.h (MAP2), OTP-29.1.1.
#[inline(always)]
pub(super) fn map2_at(hp: *mut u64, k1: Term, v1: Term, k2: Term, v2: Term) -> Term {
    store_at(hp, MAP_HEADER_FLATMAP);
    store_at(hp.wrapping_add(1), 2);
    let keys = tuple2_at(hp.wrapping_add(5), k1, k2);
    store_at(hp.wrapping_add(2), keys.bits());
    store_at(hp.wrapping_add(3), v1.bits());
    store_at(hp.wrapping_add(4), v2.bits());
    Term::from_ptr(hp, 2)
}

/// `MAP3(hp, k1, v1, k2, v2, k3, v3)` with its four-word key tuple after the flatmap; the keys
/// must already be in map key order.
// Port of erts/emulator/beam/erl_term.h (MAP3), OTP-29.1.1.
#[inline(always)]
pub(super) fn map3_at(hp: *mut u64, keys: [Term; 3], values: [Term; 3]) -> Term {
    store_at(hp, MAP_HEADER_FLATMAP);
    store_at(hp.wrapping_add(1), 3);
    let [k1, k2, k3] = keys;
    let key_tuple = tuple3_at(hp.wrapping_add(6), k1, k2, k3);
    store_at(hp.wrapping_add(2), key_tuple.bits());
    for (index, value) in values.into_iter().enumerate() {
        store_at(hp.wrapping_add(3 + index), value.bits());
    }
    Term::from_ptr(hp, 2)
}

/// Allocate and fill a positive bignum at an `HAlloc` destination.
// Port of erts/emulator/beam/erl_term.h (make_pos_bignum_header) and
// beam_common.c (save_stacktrace), OTP-29.1.1.
#[inline(always)]
pub(super) fn pos_bignum_prefix_at<const N: usize>(
    hp: *mut u64,
    digits: usize,
    prefix: [u64; N],
) -> Term {
    store_at(hp, ((digits as u64) << 6) | POS_BIG);
    for (index, value) in prefix.into_iter().enumerate() {
        store_at(hp.wrapping_add(index + 1), value);
    }
    Term::from_ptr(hp, 2)
}

/// Allocate and fill a negative bignum at an `HAlloc` destination.
// Port of erts/emulator/beam/erl_term.h (make_neg_bignum_header) and bif.c (raise_3),
// OTP-29.1.1.
#[inline(always)]
pub(super) fn neg_bignum_prefix_at<const N: usize>(
    hp: *mut u64,
    digits: usize,
    prefix: [u64; N],
) -> Term {
    store_at(hp, ((digits as u64) << 6) | NEG_BIG);
    for (index, value) in prefix.into_iter().enumerate() {
        store_at(hp.wrapping_add(index + 1), value);
    }
    Term::from_ptr(hp, 2)
}

impl ProcessHeap {
    /// Write one allocated word for the `erts_debug:inconsistent_heap` test hook.
    // Port of erts/emulator/beam/erl_gc.c (erts_dbg_check_heap_terms), OTP-29.1.1.
    pub fn debug_write_heap_word(&mut self, index: usize, word: u64) -> bool {
        if index >= self.htop_index() {
            return false;
        }
        store_at(self.abi.heap.wrapping_add(index), word);
        true
    }
}

impl TupleBuilder<'_> {
    /// Replace one zero-based tuple element. The index must be in bounds.
    // Port of erts/emulator/beam/bif.c (make_tuple_3), OTP-29.1.1.
    #[inline]
    pub fn set(&mut self, index: usize, value: Term) {
        assert!(index < self.len);
        store_at(self.elements.wrapping_add(index), value.bits());
    }
}

impl Tuple3Chain {
    // Port of erts/emulator/beam/erl_map.c (iterator tuple chain), OTP-29.1.1.
    #[inline(always)]
    pub(super) fn push(&mut self, words: *mut u64, first: Term, second: Term) {
        let tuple = tuple3_at(words, first, second, Term::NIL);
        match self.last {
            Some(last) => store_at(last.wrapping_add(3), tuple.bits()),
            None => self.head = tuple,
        }
        self.last = Some(words);
    }

    /// Close the chain with `tail`; an empty chain is just `tail`.
    // Port of erts/emulator/beam/erl_map.c (iterator tuple chain), OTP-29.1.1.
    pub fn finish(self, tail: Term) -> Term {
        match self.last {
            Some(last) => {
                store_at(last.wrapping_add(3), tail.bits());
                self.head
            }
            None => tail,
        }
    }
}

impl ConsListBuilder {
    /// Append one decoded list head in input order, linking it after the previous cell.
    // Port of erts/emulator/beam/external.c (dec_term, LIST_EXT), OTP-29.1.1.
    #[inline(always)]
    pub fn append(&mut self, value: Term) {
        assert!(self.written < self.len);
        let cell = (self.start as *mut u64).wrapping_add(2 * self.written);
        let term = cons_at(cell, value, Term::NIL);
        if let Some(last_cdr) = self.last_cdr {
            store_at(last_cdr as *mut u64, term.bits());
        } else {
            self.head = term;
            self.first_cdr = Some(cell.wrapping_add(1) as usize);
        }
        self.last_cdr = Some(cell.wrapping_add(1) as usize);
        self.written += 1;
    }

    /// Finish the list with `tail`; every reserved cell must have been filled.
    // Port of erts/emulator/beam/external.c (dec_term, LIST_EXT), OTP-29.1.1.
    #[inline(always)]
    pub fn finish(self, tail: Term) -> Term {
        assert_eq!(self.written, self.len);
        if self.len == 0 {
            return tail;
        }
        let cdr = self
            .last_cdr
            .or(self.first_cdr)
            .expect("nonempty list has a cdr slot");
        store_at(cdr as *mut u64, tail.bits());
        self.head
    }
}

impl TemporaryHeap {
    /// Copy a tuple into this block, copying its key first and other elements in reverse order.
    ///
    /// Port of `db_copy_from_comp` in `erts/emulator/beam/erl_db_util.c`, OTP-29.1.1.
    pub fn tuple_from_fn<E: From<TermError>>(
        &mut self,
        arity: usize,
        keypos: usize,
        mut copy_element: impl FnMut(usize, &mut Self) -> Result<Term, E>,
    ) -> Result<Term, E> {
        let key_index = keypos
            .checked_sub(1)
            .filter(|&index| index < arity)
            .ok_or_else(|| E::from(TermError::BadArg))?;
        let words = arity
            .checked_add(1)
            .ok_or_else(|| E::from(TermError::SystemLimit))?;
        let start = self.alloc_halloc(words);
        store_at(start, ((arity as u64) << 6) | ARITY);
        for index in
            std::iter::once(key_index).chain((0..arity).rev().filter(|&index| index != key_index))
        {
            let value = copy_element(index, self)?;
            store_at(start.wrapping_add(index + 1), value.bits());
        }
        Ok(Term::from_ptr(start, 2))
    }
}

impl<H: HeapAlloc + ?Sized> TermBuilder<'_, H> {
    /// Create a native record with its canonical definition and fields in atom-index order.
    // Port of erts/emulator/beam/erl_record.c (records_create_4), OTP-29.1.1.
    pub fn native_record(
        &mut self,
        module: Atom,
        name: Atom,
        exported: bool,
        fields: &[(Atom, Term)],
    ) -> Result<Term, TermError> {
        let layout = RecordLayout::new(module, name, exported, fields.iter().map(|(k, _)| *k))?;
        let count = fields.len();
        let order_words = count + usize::from(count != 0);
        let definition_words = 6 + count;
        let mut block = HeapReservation::new(self.heap, order_words + definition_words + 2 + count);
        let mut builder = TermBuilder::new(&mut block);
        let definition = builder.record_definition_tuple(&layout);
        let instance = builder.words(2 + count);
        store_at(instance, ((1 + count) as u64) << 6 | RECORD);
        for (index, (original, _)) in layout.sorted.iter().enumerate() {
            store_at(instance.wrapping_add(2 + index), fields[*original].1.bits());
        }
        let canonical = crate::record_table::canonical_definition(&layout).unwrap_or(definition);
        store_at(instance.wrapping_add(1), canonical.bits());
        Ok(Term::from_ptr(instance, 2))
    }

    // Port of erts/emulator/beam/erl_record.c (records_create_4), OTP-29.1.1.
    pub(super) fn record_definition_tuple(&mut self, layout: &RecordLayout) -> Term {
        let count = layout.sorted.len();
        let order = if count == 0 {
            crate::global_empty_tuple()
        } else {
            let order = self.words(count + 1);
            store_at(order, (count as u64) << 6 | ARITY);
            for (index, sorted_index) in layout.order.iter().enumerate() {
                store_at(
                    order.wrapping_add(1 + index),
                    Term::make_small(*sorted_index as i64).bits(),
                );
            }
            Term::from_ptr(order, 2)
        };
        let def = self.words(6 + count);
        store_at(def, ((5 + count) as u64) << 6 | ARITY);
        store_at(def.wrapping_add(1), order.bits());
        store_at(
            def.wrapping_add(2),
            Term::make_small(i64::from(layout.hash)).bits(),
        );
        store_at(def.wrapping_add(3), Term::atom(layout.module).bits());
        store_at(def.wrapping_add(4), Term::atom(layout.name).bits());
        store_at(def.wrapping_add(5), layout.exported_term().bits());
        for (index, (_, key)) in layout.sorted.iter().enumerate() {
            store_at(def.wrapping_add(6 + index), Term::atom(*key).bits());
        }
        Term::from_ptr(def, 2)
    }

    /// Reserve the BinRef that owns the common copy buffer for an iovec.
    // Port of erts/emulator/beam/erl_iolist.c (iolist_to_iovec_engine), OTP-29.1.1.
    pub fn iolist_iovec_bin_ref(&mut self, size: usize) -> (Term, usize) {
        let hp = self.heap.alloc_halloc(3);
        store_at(hp, (2 << 6) | BIN_REF);
        let binary = RefcBinary::new_uninit(size);
        let address = binary.as_ptr() as usize;
        let owner = binary.into_reference();
        store_at(hp.wrapping_add(1), owner.header_ptr() as u64);
        self.heap
            .link_bin_ref(hp, false, (size / 8) as u64, Some(owner));
        (Term::from_ptr(hp, 2), address)
    }

    /// Box a reference to an opaque owner for NIF resources and future native handles.
    // Port of erts/emulator/beam/erl_term.h (write_magic_ref_thing) and
    // erl_bif_unique.h (erts_mk_magic_ref), OTP-29.1.1.
    pub fn magic_ref(&mut self, owner: crate::MagicBin) -> Term {
        let p = self.words(3);
        store_at(p, crate::REF_THING_HEADER);
        store_at(p.wrapping_add(1), crate::MagicBin::as_ptr(&owner) as u64);
        store_at(p.wrapping_add(2), 0);
        let words = (owner.orig_size() / 8) as u64;
        self.heap.link_magic_ref(p, owner);
        self.heap.add_bin_vheap(words);
        Term::from_ptr(p, 2)
    }
}

impl ConsHeapChain {
    /// Append one input-order cell with the same heap-fragment slack as `HAllocX`.
    ///
    /// Port of `erl_bif_lists.c:740-756` and `:881-899`, OTP-29.1.1.
    pub fn push<H: HeapAlloc + ?Sized>(
        &mut self,
        heap: &mut H,
        value: Term,
        remaining_cells: usize,
    ) -> Result<(), TermError> {
        let extra_words = remaining_cells
            .checked_mul(2)
            .ok_or(TermError::SystemLimit)?;
        let cell = heap
            .alloc_with_extra(2, extra_words)
            .ok_or(TermError::SystemLimit)?;
        let term = Term::from_ptr(cell, 1);
        if let Some(result_cdr) = self.result_cdr {
            store_at(result_cdr as *mut u64, term.bits());
        } else {
            self.head = term;
        }
        store_at(cell, value.bits());
        self.result_cdr = Some(cell.wrapping_add(1) as usize);
        Ok(())
    }

    /// Terminate the chain before yielding so the partial result is valid.
    /// Port of `*context->result_cdr = NIL` in `erl_bif_lists.c:786` and `:919`.
    pub fn suspend(&self) {
        if let Some(result_cdr) = self.result_cdr {
            store_at(result_cdr as *mut u64, Term::NIL.bits());
        }
    }

    /// Close the chain with `tail` and return its head.
    /// Port of the result-cdr tail stores in `erl_bif_lists.c:767-771` and `:900-906`.
    pub fn finish(mut self, tail: Term) -> Term {
        if let Some(result_cdr) = self.result_cdr {
            store_at(result_cdr as *mut u64, tail.bits());
            self.result_cdr = None;
            self.head
        } else {
            tail
        }
    }
}

impl HeapBlockBuilder {
    /// Append consecutive header and term words after one reservation.
    // Port of erts/emulator/beam/erl_vm.h (HAlloc), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn write_words(&mut self, values: &[u64]) {
        debug_assert!(self.written + values.len() <= self.words);
        for (offset, value) in values.iter().copied().enumerate() {
            store_at(
                (self.start as *mut u64).wrapping_add(self.written + offset),
                value,
            );
        }
        self.written += values.len();
    }

    /// Append reserved words from last to first, as the HAMT builder's stack pop loop does.
    // Port of erts/emulator/beam/erl_map.c (hashmap_from_chunked_array), OTP-29.1.1.
    #[inline(always)]
    pub fn write_term_bits_reversed(&mut self, values: &[u64]) {
        debug_assert!(self.written + values.len() <= self.words);
        for (offset, value) in values.iter().rev().enumerate() {
            store_at(
                (self.start as *mut u64).wrapping_add(self.written + offset),
                *value,
            );
        }
        self.written += values.len();
    }

    // Port of erts/emulator/beam/erl_vm.h (HAlloc), OTP-29.1.1.
    #[inline(always)]
    pub(super) fn write_word(&mut self, value: u64) {
        debug_assert!(self.written < self.words);
        let slot = (self.start as *mut u64).wrapping_add(self.written);
        store_at(slot, value);
        self.written += 1;
    }
}
