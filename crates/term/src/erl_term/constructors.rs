//! Port of erts/emulator/beam/erl_term.h (in-place constructors) and bif.c (tuples),
//! OTP-29.1.1.
use crate::raw::{Uninit, halloc_uninit};
use crate::record::RecordSnapshot;
use crate::record_table::RecordLayout;
use crate::{ARITY, Atom, ExportEntry, FLOAT, FunEntry, HeapAlloc, ProcessHeap, Term, TermError};
use std::sync::Arc;

mod big;
mod erl_map;
#[allow(unsafe_code)]
mod raw;
use raw::{
    map1_at, map2_at, map3_at, neg_bignum_prefix_at, pos_bignum_prefix_at, tuple2_at, tuple3_at,
    tuple4_at,
};
/// The words [`TermBuilder::native_record_literal`] builds for `num_fields` fields:
/// `parse_record_chunk_data`'s `tmp_size` (the definition up to `keys`, the keys, the value
/// tuple and the order tuple) plus its `tmp_cons`.
// Port of erts/emulator/beam/beam_file.c:1224-1232 (parse_record_chunk_data), OTP-29.1.1.
pub const fn native_record_literal_words(num_fields: usize) -> usize {
    const KEYS_OFFSET: usize = 6;
    KEYS_OFFSET + num_fields + 2 * (num_fields + 1) + 2
}

/// `TUPLEn(hp, ...)` of any arity on caller-owned words (such as `ctx->ctl_heap` of a
/// distribution send context): the arity header, then the elements.
// Port of erts/emulator/beam/erl_term.h (`TUPLE2` .. `TUPLE8`), OTP-29.1.1.
pub fn tuple_in(hp: &mut [u64], elements: &[Term]) -> Term {
    assert!(hp.len() > elements.len(), "TUPLEn overruns its words");
    hp[0] = ((elements.len() as u64) << 6) | ARITY;
    for (slot, element) in hp[1..].iter_mut().zip(elements) {
        *slot = element.bits();
    }
    make_tuple(hp)
}

/// `make_tuple(hp)`: the tuple a [`tuple_in`] built in `hp`.
// Port of erts/emulator/beam/erl_term.h (make_tuple), OTP-29.1.1.
pub fn make_tuple(hp: &[u64]) -> Term {
    Term::from_ptr(hp.as_ptr().cast_mut(), 2)
}

impl Uninit<'_> {
    /// Write `TUPLE2` into this reservation.
    // Port of erts/emulator/beam/erl_term.h (TUPLE2), OTP-29.1.1.
    #[inline(always)]
    pub fn tuple2_at(self, a: Term, b: Term) -> Term {
        tuple2_at(self.into_ptr(3), a, b)
    }

    /// Write `TUPLE3` into this reservation.
    // Port of erts/emulator/beam/erl_term.h (TUPLE3), OTP-29.1.1.
    #[inline(always)]
    pub fn tuple3_at(self, a: Term, b: Term, c: Term) -> Term {
        tuple3_at(self.into_ptr(4), a, b, c)
    }

    /// Write `TUPLE4` into this reservation.
    // Port of erts/emulator/beam/erl_term.h (TUPLE4), OTP-29.1.1.
    #[inline(always)]
    pub fn tuple4_at(self, a: Term, b: Term, c: Term, d: Term) -> Term {
        tuple4_at(self.into_ptr(5), a, b, c, d)
    }

    /// Write `MAP1` with its inline key tuple into this reservation.
    // Port of erts/emulator/beam/erl_term.h (MAP1), OTP-29.1.1.
    #[inline(always)]
    pub fn map1_at(self, key: Term, value: Term) -> Term {
        map1_at(self.into_ptr(6), key, value)
    }

    /// Write `MAP2` with its inline key tuple. The keys must already be in map key order.
    // Port of erts/emulator/beam/erl_term.h (MAP2), OTP-29.1.1.
    #[inline(always)]
    pub fn map2_at(self, k1: Term, v1: Term, k2: Term, v2: Term) -> Term {
        map2_at(self.into_ptr(8), k1, v1, k2, v2)
    }

    /// Write `MAP3` with its inline key tuple. The keys must already be in map key order.
    // Port of erts/emulator/beam/erl_term.h (MAP3), OTP-29.1.1.
    #[inline(always)]
    pub fn map3_at(self, keys: [Term; 3], values: [Term; 3]) -> Term {
        map3_at(self.into_ptr(10), keys, values)
    }

    /// Write a positive bignum header and the supplied prefix of its digit words.
    /// The caller initializes any remaining payload before exposing the term.
    // Port of erts/emulator/beam/beam_common.c (save_stacktrace), OTP-29.1.1.
    #[inline(always)]
    pub fn pos_bignum_prefix_at<const N: usize>(self, digits: usize, prefix: [u64; N]) -> Term {
        assert!(N <= digits);
        let words = digits.checked_add(1).expect("bignum header and digits");
        pos_bignum_prefix_at(self.into_ptr(words), digits, prefix)
    }

    /// Write a negative bignum header and the supplied prefix of its digit words.
    /// The caller initializes any remaining payload before exposing the term.
    // Port of erts/emulator/beam/bif.c (raise_3), OTP-29.1.1.
    #[inline(always)]
    pub fn neg_bignum_prefix_at<const N: usize>(self, digits: usize, prefix: [u64; N]) -> Term {
        assert!(N <= digits);
        let words = digits.checked_add(1).expect("bignum header and digits");
        neg_bignum_prefix_at(self.into_ptr(words), digits, prefix)
    }
}

/// Head and open tail slot of a chain built by [`TermBuilder::chain3_push`].
pub struct Tuple3Chain {
    head: Term,
    last: Option<*mut u64>,
}
impl Tuple3Chain {
    /// An empty chain.
    pub const fn new() -> Self {
        Self {
            head: Term::NIL,
            last: None,
        }
    }
}
impl Default for Tuple3Chain {
    fn default() -> Self {
        Self::new()
    }
}

/// An append-only list whose open tail can survive a BIF reduction trap.
///
/// The caller must keep the heap stable while the chain is open. Trapping BIFs
/// do this by disabling collection until the continuation completes.
pub struct ConsHeapChain {
    head: Term,
    result_cdr: Option<usize>,
}

impl ConsHeapChain {
    /// Start an empty chain.
    /// Port of the initial result-cdr setup in `erl_bif_lists.c:697-705` and `:858-867`.
    pub const fn new() -> Self {
        Self {
            head: Term::NIL,
            result_cdr: None,
        }
    }
}

impl Drop for ConsHeapChain {
    // Port of the partial-result termination performed before trapping or BIF errors.
    fn drop(&mut self) {
        self.suspend();
    }
}

impl Default for ConsHeapChain {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessHeap {
    /// Build a two-element tuple with the process-heap `HAlloc(3)` path.
    ///
    /// Port of `HAlloc` in erts/emulator/beam/erl_vm.h and `TUPLE2` in
    /// erts/emulator/beam/erl_term.h, OTP-29.1.1.
    #[inline(always)]
    pub fn halloc_tuple2(&mut self, first: Term, second: Term) -> Term {
        self.halloc(3).tuple2_at(first, second)
    }
    /// Port `append_element_2`'s one allocation and forward element copy.
    // Port of erts/emulator/beam/bif.c:3083-3108 (append_element_2), OTP-29.1.1.
    pub fn append_element(&mut self, source: crate::raw::Tuple<'_>, value: Term) -> Term {
        let arity = source.arity();
        let words = arity + 2;
        let mut block = HeapBlockBuilder::from_words(self.alloc_halloc(words), words);
        block.write_header((((arity + 1) as u64) << 6) | ARITY);
        for element in source.elements() {
            block.write_term(element);
        }
        block.write_term(value);
        block.finish()
    }

    /// Port `delete_element_2`'s one allocation and forward copy around the removed element.
    // Port of erts/emulator/beam/bif.c:3144-3180 (delete_element_2), OTP-29.1.1.
    pub fn delete_element(&mut self, source: crate::raw::Tuple<'_>, index: usize) -> Term {
        let arity = source.arity();
        if arity == 1 {
            return crate::global_empty_tuple();
        }
        let words = arity;
        let mut block = HeapBlockBuilder::from_words(self.alloc_halloc(words), words);
        block.write_header((((arity - 1) as u64) << 6) | ARITY);
        let mut elements = source.elements();
        for _ in 1..index {
            block.write_term(elements.next().unwrap());
        }
        let _removed = elements.next().unwrap();
        for element in elements {
            block.write_term(element);
        }
        block.finish()
    }

    /// Port `insert_element_3`'s one allocation and two forward copy loops.
    // Port of erts/emulator/beam/bif.c:3110-3141 (insert_element_3), OTP-29.1.1.
    pub fn insert_element(
        &mut self,
        source: crate::raw::Tuple<'_>,
        index: usize,
        value: Term,
    ) -> Term {
        let arity = source.arity();
        let words = arity + 2;
        let mut block = HeapBlockBuilder::from_words(self.alloc_halloc(words), words);
        block.write_header((((arity + 1) as u64) << 6) | ARITY);
        let slot = index - 1;
        let mut elements = source.elements();
        for _ in 0..slot {
            block.write_term(elements.next().unwrap());
        }
        block.write_term(value);
        for element in elements {
            block.write_term(element);
        }
        block.finish()
    }

    /// Port `make_tuple_2`'s allocation and initialization loop after size validation.
    // Port of erts/emulator/beam/bif.c:3006-3024 (make_tuple_2), OTP-29.1.1.
    pub fn make_tuple(&mut self, len: usize, initial: Term) -> Term {
        if len == 0 {
            return crate::global_empty_tuple();
        }
        let words = len + 1;
        let mut block = HeapBlockBuilder::from_words(self.alloc_halloc(words), words);
        block.write_header(((len as u64) << 6) | ARITY);
        for _ in 0..len {
            block.write_term(initial);
        }
        block.finish()
    }
}

/// Build terms in any stable heap with HAlloc.
pub struct TermBuilder<'a, H: HeapAlloc + ?Sized> {
    pub(crate) heap: &'a mut H,
}

/// A reserved tuple whose elements can be filled in place before it is returned.
pub struct TupleBuilder<'a> {
    term: Term,
    elements: *mut u64,
    len: usize,
    _heap: std::marker::PhantomData<&'a mut ()>,
}

impl TupleBuilder<'_> {
    /// Return the filled tuple.
    pub fn finish(self) -> Term {
        self.term
    }
}

impl<'a, H: HeapAlloc + ?Sized> TermBuilder<'a, H> {
    /// Attach a builder to a heap.
    pub fn new(heap: &'a mut H) -> Self {
        Self { heap }
    }

    /// Borrow the allocator used by this builder for heap operations outside term construction.
    pub fn heap_alloc(&mut self) -> &mut H {
        self.heap
    }

    /// Reserve one contiguous HAlloc block for `len` cons cells.
    ///
    /// Push heads in reverse list order, then call [`ConsListBuilder::finish`] with the final tail.
    ///
    /// Port of erts/emulator/beam/erl_map.c:1222 and :2277, OTP-29.1.1.
    pub fn reserve_cons_list(&mut self, len: usize) -> ConsListBuilder {
        let start = if len == 0 {
            std::ptr::null_mut()
        } else {
            self.words(len * 2)
        };
        ConsListBuilder {
            start: start as usize,
            len,
            written: 0,
            head: Term::NIL,
            first_cdr: None,
            last_cdr: None,
        }
    }
    /// Reserve a boxed heap object and fill its header and terms in allocation order.
    ///
    /// Port of `erts_produce_heap(factory, words, extra)` in
    /// erts/emulator/beam/erl_map.c:857-911, OTP-29.1.1. The reservation can live
    /// across a reduction yield while the object is filled.
    pub fn reserve_boxed_words(&mut self, words: usize, extra: usize) -> HeapBlockBuilder {
        debug_assert!(words > 0);
        let start = self.heap.alloc_halloc_with_extra(words, extra);
        HeapBlockBuilder::from_words(start, words)
    }
    pub(crate) fn words(&mut self, words: usize) -> *mut u64 {
        self.heap.alloc_halloc(words)
    }
    /// Copy one already sized term into this builder's exact destination block.
    ///
    /// Port of erts/emulator/beam/copy.c (`copy_struct_x`), OTP-29.1.1.
    pub fn copy_struct(&mut self, root: Term, words: usize) -> Term {
        crate::copy::copy_struct(root, self.heap, words)
    }
    /// Build a tuple. The caller supplies an arity within `MAX_ARITYVAL`.
    // Port of erts/emulator/beam/erl_term.h (make_arityval, make_tuple), OTP-29.1.1.
    pub fn tuple(&mut self, values: &[Term]) -> Term {
        self.tuple_from_fn(values.len(), |index| values[index])
    }

    /// Build a 2-tuple with the fixed `HAlloc(3)` layout used by map BIF results.
    ///
    /// Port of `maps_find_2` and `maps_take_2` in erts/emulator/beam/erl_map.c:225-267,
    /// OTP-29.1.1.
    #[inline(always)]
    pub fn tuple2(&mut self, first: Term, second: Term) -> Term {
        halloc_uninit(self.heap, 3).tuple2_at(first, second)
    }

    /// Build a one-entry flatmap with the `MAP1_SZ` layout.
    // Port of erts/emulator/beam/erl_term.h (MAP1), OTP-29.1.1.
    pub fn map1(&mut self, key: Term, value: Term) -> Term {
        halloc_uninit(self.heap, 6).map1_at(key, value)
    }

    /// Build a two-entry flatmap whose keys are in map key order.
    // Port of erts/emulator/beam/erl_term.h (MAP2), OTP-29.1.1.
    #[inline(always)]
    pub fn map2(&mut self, first: (Term, Term), second: (Term, Term)) -> Term {
        halloc_uninit(self.heap, 8).map2_at(first.0, first.1, second.0, second.1)
    }

    /// `MAP3(hp, ...)`: the keys are stored in the order given.
    // Port of erts/emulator/beam/erl_term.h (MAP3), OTP-29.1.1.
    pub fn map3(&mut self, keys: [Term; 3], values: [Term; 3]) -> Term {
        halloc_uninit(self.heap, 10).map3_at(keys, values)
    }

    /// Build a 3-tuple with the fixed `HAlloc(4)` layout of `TUPLE3`.
    ///
    /// Port of the `ftrace` tuple of `save_stacktrace` in erts/emulator/beam/beam_common.c:1042,
    /// OTP-29.1.1.
    #[inline(always)]
    pub fn tuple3(&mut self, first: Term, second: Term, third: Term) -> Term {
        halloc_uninit(self.heap, 4).tuple3_at(first, second, third)
    }

    /// Build a 4-tuple with the fixed `HAlloc(5)` layout of `TUPLE4`.
    ///
    /// Port of `TUPLE4` in erts/emulator/beam/erl_term.h, OTP-29.1.1.
    #[inline(always)]
    pub fn tuple4(&mut self, first: Term, second: Term, third: Term, fourth: Term) -> Term {
        halloc_uninit(self.heap, 5).tuple4_at(first, second, third, fourth)
    }

    /// Build a 5-tuple with the fixed `HAlloc(6)` layout of `TUPLE5`.
    ///
    /// Port of `TUPLE5` in erts/emulator/beam/erl_term.h, OTP-29.1.1.
    #[inline(always)]
    pub fn tuple5(
        &mut self,
        first: Term,
        second: Term,
        third: Term,
        fourth: Term,
        fifth: Term,
    ) -> Term {
        let mut block = HeapBlockBuilder::from_words(self.words(6), 6);
        block.write_header((5 << 6) | ARITY);
        block.write_term(first);
        block.write_term(second);
        block.write_term(third);
        block.write_term(fourth);
        block.write_term(fifth);
        block.finish()
    }

    /// Reserve and initialize a tuple of validated arity for indexed updates in place.
    /// Port of the `HAlloc` and element stores in `make_tuple_3`,
    /// erts/emulator/beam/bif.c:3033-3074, OTP-29.1.1.
    pub fn reserve_tuple(&mut self, len: usize, initial: Term) -> TupleBuilder<'_> {
        debug_assert!(len <= crate::MAX_ARITYVAL);
        let (term, elements) = if len == 0 {
            (crate::global_empty_tuple(), std::ptr::null_mut())
        } else {
            let words = len + 1;
            let start = self.words(words);
            let mut block = HeapBlockBuilder::from_words(start, words);
            block.write_header((len as u64) << 6 | ARITY);
            for _ in 0..len {
                block.write_term(initial);
            }
            (block.finish(), start.wrapping_add(1))
        };
        TupleBuilder {
            term,
            elements,
            len,
            _heap: std::marker::PhantomData,
        }
    }

    /// Build a tuple from its elements in index order. The caller validates the arity.
    // Port of erts/emulator/beam/erl_term.h (make_arityval, make_tuple), OTP-29.1.1.
    pub fn tuple_from_fn(&mut self, len: usize, mut value_at: impl FnMut(usize) -> Term) -> Term {
        debug_assert!(len <= crate::MAX_ARITYVAL);
        if len == 0 {
            return crate::global_empty_tuple();
        }
        let words = len + 1;
        let mut block = HeapBlockBuilder::from_words(self.words(words), words);
        block.write_header((len as u64) << 6 | ARITY);
        for i in 0..len {
            block.write_term(value_at(i));
        }
        block.finish()
    }

    /// Append `{first, second, _}` to a destructively patched 3-tuple chain.
    ///
    /// The previous tuple's tail slot is patched to point at the new one, like
    /// `*patch_ptr = make_tuple(hp); patch_ptr = &hp[3];` in erl_map.c.
    // Port of erts/emulator/beam/erl_map.c:3920-3927 (iterator tuple chain), OTP-29.1.1.
    #[inline(always)]
    pub fn chain3_push(&mut self, chain: &mut Tuple3Chain, first: Term, second: Term) {
        let words = self.words(4);
        chain.push(words, first, second);
    }
}

/// File and line of one MFA frame: `[{file, File}, {line, Line}]`.
///
/// `file_atom` and `line_atom` are the predefined `file` and `line` atoms.
/// `file` is the literal filename term (`fi->fname_ptr[file]`).
pub struct MfaLocation {
    /// The atom `file`.
    pub file_atom: Term,
    /// Literal filename.
    pub file: Term,
    /// The atom `line`.
    pub line_atom: Term,
    /// Source line as a small integer.
    pub line: Term,
}

impl<'a, H: HeapAlloc + ?Sized> TermBuilder<'a, H> {
    /// Cons `{Module, Function, ArityOrArgs, Location}` onto `tail`, with `location_tail`
    /// following any file and line entries.
    ///
    /// Without `location`, `location_tail` is the frame location. The frame and list cell are
    /// one allocation.
    // Port of erts/emulator/beam/utils.c:3430 (`erts_build_mfa_item`) and
    // beam_common.c:1280 (`CONS` of that item), OTP-29.1.1.
    pub fn cons_mfa_frame(
        &mut self,
        module: Term,
        function: Term,
        arity_or_args: Term,
        location: Option<MfaLocation>,
        location_tail: Term,
        tail: Term,
    ) -> Term {
        let words = if location.is_some() { 17 } else { 7 };
        let hp = self.words(words);
        let loc = if let Some(MfaLocation {
            file_atom,
            file: file_term,
            line_atom,
            line: line_term,
        }) = location
        {
            let line_tuple = tuple2_at(hp, line_atom, line_term);
            let line_cons = crate::raw::cons_at(hp.wrapping_add(3), line_tuple, location_tail);
            let file_tuple = tuple2_at(hp.wrapping_add(5), file_atom, file_term);
            (
                crate::raw::cons_at(hp.wrapping_add(8), file_tuple, line_cons),
                10,
            )
        } else {
            (location_tail, 0)
        };
        let (loc, at) = loc;
        let frame = tuple4_at(hp.wrapping_add(at), module, function, arity_or_args, loc);
        crate::raw::cons_at(hp.wrapping_add(at + 5), frame, tail)
    }

    /// Write `STRING_EXT` bytes as one contiguous run of cons cells.
    /// Port of erts/emulator/beam/external.c:4615 (STRING_EXT), OTP-29.1.1.
    pub fn byte_string_list(&mut self, bytes: &[u8]) -> Term {
        if bytes.is_empty() {
            return Term::NIL;
        }
        let p = self.words(bytes.len() * 2);
        for (i, byte) in bytes.iter().enumerate() {
            let cell = p.wrapping_add(i * 2);
            let tail = if i + 1 == bytes.len() {
                Term::NIL
            } else {
                Term::from_ptr(cell.wrapping_add(2), 1)
            };
            crate::raw::cons_at(cell, Term::make_small(i64::from(*byte)), tail);
        }
        Term::from_ptr(p, 1)
    }

    /// Build a two-word cons cell.
    pub fn cons(&mut self, head: Term, tail: Term) -> Term {
        halloc_uninit(self.heap, 2).cons_at(head, tail)
    }
    /// Build a list in iteration order from one reservation of `2 * n` words.
    /// Port of the single `HAlloc(c_p, 2*n)` followed by `buf_to_intlist`
    /// (erts/emulator/beam/utils.c) that `integer_to_list` in
    /// erts/emulator/beam/bif.c issues: the whole run lands on the heap or in
    /// one heap fragment, never split across both.
    pub fn list_from_iter(&mut self, values: impl IntoIterator<Item = Term>) -> Term {
        let values: Vec<Term> = values.into_iter().collect();
        self.list_from_slice(&values)
    }
    /// Build a list from a reverse-scannable iterator with one heap reservation.
    ///
    /// Port of `erts_make_list_from_utf8_buf` in erts/emulator/beam/erl_unicode.c,
    /// OTP-29.1.1.
    pub fn list_from_reverse_iter(
        &mut self,
        len: usize,
        values: impl DoubleEndedIterator<Item = Term>,
    ) -> Term {
        if len == 0 {
            return Term::NIL;
        }
        let words = len.checked_mul(2).expect("list reservation size");
        halloc_uninit(self.heap, words).prepend_reverse_iter(values)
    }
    /// Build a list from a slice with one reservation of `2 * n` words.
    pub fn list_from_slice(&mut self, values: &[Term]) -> Term {
        self.list_from_slice_with_tail(values, Term::NIL)
    }
    /// Build a list of the characters of `text` ending in `tail`.
    // Port of erts/emulator/beam/atom.c (erts_atom_to_string with a tail), OTP-29.1.1.
    pub fn string_to_list_with_tail(&mut self, text: &str, tail: Term) -> Term {
        let chars: Vec<Term> = text
            .chars()
            .map(|c| Term::small(c as i64).unwrap())
            .collect();
        self.list_from_slice_with_tail(&chars, tail)
    }
    /// Build a list of `values` ending in `end` from one reservation of `2 * n` words.
    pub fn list_from_slice_with_tail(&mut self, values: &[Term], end: Term) -> Term {
        if values.is_empty() {
            return end;
        }
        let run = self.words(values.len() * 2);
        let mut tail = end;
        for (index, value) in values.iter().enumerate().rev() {
            let cell = run.wrapping_add(2 * index);
            tail = crate::raw::cons_at(cell, *value, tail);
        }
        tail
    }
    /// Build a list of the byte values of `bytes` with one reservation of `2 * n` words.
    pub fn bytes_to_list(&mut self, bytes: &[u8]) -> Term {
        self.bytes_to_list_with_tail(bytes, Term::NIL)
    }

    /// Prepend the byte values of `bytes` to `tail` in one heap reservation.
    // Port of erts/emulator/beam/utils.c:3040 (buf_to_intlist), OTP-29.1.1.
    pub fn bytes_to_list_with_tail(&mut self, bytes: &[u8], mut tail: Term) -> Term {
        if bytes.is_empty() {
            return tail;
        }
        let mut hp = self.words(bytes.len() * 2);
        for &byte in bytes.iter().rev() {
            tail = crate::raw::cons_at(hp, Term::make_small(i64::from(byte)), tail);
            hp = hp.wrapping_add(2);
        }
        tail
    }
    /// Build a list of Unicode scalar values.
    pub fn string_to_list(&mut self, text: &str) -> Term {
        self.list_from_iter(text.chars().map(|c| Term::small(c as i64).unwrap()))
    }
    /// Box a 64-bit float, retaining its exact bit pattern.
    pub fn float(&mut self, value: f64) -> Term {
        let mut block = HeapBlockBuilder::from_words(self.words(2), 2);
        block.write_header((1 << 6) | FLOAT);
        block.write_word(value.to_bits());
        block.finish()
    }

    /// Port of erts/emulator/beam/beam_file.c:1100-1310 (parse_record_chunk), OTP-29.1.1.
    /// Build the literal `[Definition | DefaultValues]` cons of one compiler-emitted record:
    /// the definition tuple and a tuple of default values in atom-index order, where
    /// `None` (a field without default) is stored as `catch(0)`.
    pub fn native_record_literal(
        &mut self,
        module: Atom,
        name: Atom,
        exported: bool,
        fields: &[(Atom, Option<Term>)],
    ) -> Result<Term, TermError> {
        let layout = RecordLayout::new(module, name, exported, fields.iter().map(|(k, _)| *k))?;
        let definition = self.record_definition_tuple(&layout);
        let defaults: Vec<_> = layout
            .sorted
            .iter()
            .map(|(original_index, _)| fields[*original_index].1.unwrap_or(Term::catch(0)))
            .collect();
        let defaults = self.tuple(&defaults);
        Ok(self.cons(definition, defaults))
    }
    /// Copy a native record with selected field replacements.
    pub fn update_native_record(
        &mut self,
        snapshot: &RecordSnapshot,
        changes: &[(Atom, Term)],
    ) -> Result<Term, TermError> {
        if changes.is_empty() {
            return Ok(snapshot.instance);
        }
        let mut values = snapshot.values.clone();
        for (key, value) in changes {
            let Some(original_index) = snapshot.fields.iter().position(|field| field == key) else {
                return Err(TermError::BadArg);
            };
            let sorted_index = snapshot.fields[..original_index]
                .iter()
                .filter(|field| field.0 < key.0)
                .count()
                + snapshot.fields[original_index + 1..]
                    .iter()
                    .filter(|field| field.0 < key.0)
                    .count();
            let slot = values.get_mut(sorted_index).ok_or(TermError::BadArg)?;
            *slot = *value;
        }
        Ok(self.native_record_instance(snapshot.definition, &values))
    }
    /// Build an instance of `definition` from field values in atom-index order.
    // Port of erts/emulator/beam/erl_record.c (erl_create_local_native_record), OTP-29.1.1.
    pub fn native_record_instance(&mut self, definition: Term, values: &[Term]) -> Term {
        halloc_uninit(self.heap, 2 + values.len()).record_instance(definition, values)
    }
    /// Construct a local fun, with a two-word head and captured environment.
    /// The runtime fun table owns the entry after this builder returns.
    // Port of erts/emulator/beam/erl_term.h (MAKE_FUN_HEADER), OTP-29.1.1.
    pub fn local_fun(&mut self, entry: &FunEntry, free: &[Term]) -> Term {
        debug_assert!(u8::try_from(free.len()).is_ok());
        let entry = crate::fun::fun_entry_get_or_make_stub(entry);
        halloc_uninit(self.heap, 2 + free.len()).local_fun(entry, free)
    }
    /// Construct an export fun with no environment.
    pub fn export_fun(&mut self, entry: Arc<ExportEntry>) -> Term {
        let entry =
            crate::fun::export_get_or_make_stub(entry.module(), entry.function(), entry.arity());
        // The fun is `entry`'s shared lambda; decoders pass the entry
        // `erts_export_get_or_make_stub` found.
        // Port of erts/emulator/beam/export.c:44-56 (create_shared_lambda), OTP-29.1.1.
        crate::fun::export_lambda_entry(entry)
    }

    /// Build the heap object referenced by a global `Export.lambda` literal.
    pub(crate) fn export_fun_in_heap(&mut self, entry: &ExportEntry) -> Term {
        let mut block = HeapBlockBuilder::from_words(self.words(2), 2);
        block.write_header(crate::fun::export_header(entry.arity()));
        block.write_word(std::ptr::from_ref(entry) as u64);
        block.finish()
    }
    /// Construct an ordinary local reference (three 32-bit components).
    #[inline]
    pub fn local_ref(&mut self, ids: [u32; 3]) -> Term {
        Term::local_ref(self.heap, ids)
    }

    /// Construct a local PID reference with its creator PID term.
    pub fn local_pid_ref(&mut self, ids: [u32; 3], pid: Term) -> Term {
        Term::local_pid_ref(self.heap, ids, pid)
    }

    /// Construct a local PID reference from its serialized creator PID words.
    pub fn local_pid_ref_from_words(&mut self, ids: [u32; 3], pid_low: u32, pid_high: u32) -> Term {
        Term::local_pid_ref_from_words(self.heap, ids, pid_low, pid_high)
    }
}

/// A boxed heap object filled in order after one contiguous allocation.
pub struct HeapBlockBuilder {
    start: usize,
    words: usize,
    written: usize,
}

impl HeapBlockBuilder {
    // Port of erts/emulator/beam/erl_vm.h (HAlloc), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn from_words(start: *mut u64, words: usize) -> Self {
        Self {
            start: start as usize,
            words,
            written: 0,
        }
    }

    /// Append a non-term header word to the reserved object.
    #[inline(always)]
    pub fn write_header(&mut self, value: u64) {
        self.write_word(value)
    }

    /// Append an Erlang term to the reserved object.
    #[inline(always)]
    pub fn write_term(&mut self, value: Term) {
        self.write_word(value.bits())
    }

    /// Append a previously saved term word, such as one popped from a HAMT build stack.
    #[inline(always)]
    pub fn write_term_bits(&mut self, value: u64) {
        self.write_word(value)
    }

    /// A boxed term at a previously initialized word offset in the reservation.
    pub fn term_at(&self, word_offset: usize) -> Term {
        debug_assert!(word_offset < self.written);
        Term::from_ptr((self.start as *mut u64).wrapping_add(word_offset), 2)
    }

    /// Finish after every reserved word has been initialized.
    #[inline(always)]
    pub fn finish(self) -> Term {
        self.finish_at(0)
    }

    /// Finish and return a boxed term whose header starts at `word_offset`.
    pub fn finish_at(self, word_offset: usize) -> Term {
        debug_assert!(self.written == self.words && word_offset < self.words);
        Term::from_ptr((self.start as *mut u64).wrapping_add(word_offset), 2)
    }
}

/// A contiguous list reservation returned by [`TermBuilder::reserve_cons_list`].
pub struct ConsListBuilder {
    start: usize,
    len: usize,
    written: usize,
    head: Term,
    first_cdr: Option<usize>,
    last_cdr: Option<usize>,
}

impl ConsListBuilder {
    /// Build the reservation by prepending an exact reverse-order sequence to `tail`.
    /// The size check is outside the loop so each cell follows the HAlloc/CONS sequence directly.
    /// Port of `while(n--) { res = CONS(hp, value, res); hp += 2; }` in
    /// `erts/emulator/beam/erl_map.c:1222-1225` and :2277-2280, OTP-29.1.1.
    #[inline]
    pub fn prepend_exact_with_tail(
        self,
        mut values: impl Iterator<Item = Term>,
        tail: Term,
    ) -> Term {
        assert_eq!(self.written, 0, "an exact reservation is filled at once");
        let mut head = tail;
        let mut cell = self.start as *mut u64;
        let mut valid = true;
        for _ in 0..self.len {
            let value = values.next().unwrap_or_else(|| {
                valid = false;
                Term::NIL
            });
            head = crate::raw::cons_at(cell, value, head);
            cell = cell.wrapping_add(2);
        }
        valid &= values.next().is_none();
        assert!(valid, "the iterator yields exactly the reserved length");
        head
    }

    /// Build a list directly from a flatmap's stored tagged-word array.
    ///
    /// Port of the indexed `while(n--) { CONS(hp, ks[n], res); hp += 2; }`
    /// loops in erts/emulator/beam/erl_map.c:1222-1225 and :2277-2280,
    /// OTP-29.1.1.
    #[inline]
    pub fn prepend_exact_words_with_tail(self, values: &[u64], tail: Term) -> Term {
        assert_eq!(self.written, 0);
        assert_eq!(values.len(), self.len);
        let mut head = tail;
        let mut cell = self.start as *mut u64;
        for &value in values.iter().rev() {
            head = crate::raw::cons_at(cell, Term(value), head);
            cell = cell.wrapping_add(2);
        }
        head
    }

    /// Build a tuple's list from element pairs, in the same order as `tuple_to_list_1`.
    ///
    /// OTP's optimized `while (n--)` copy handles two tuple elements per loop branch.
    // Port of erts/emulator/beam/bif.c:3762-3777 (tuple_to_list_1), OTP-29.1.1.
    #[inline(always)]
    pub fn prepend_tuple_words_with_tail(self, values: &[u64], tail: Term) -> Term {
        assert_eq!(self.written, 0);
        assert_eq!(values.len(), self.len);
        let mut head = tail;
        let mut cell = self.start as *mut u64;
        let (pairs, remainder) = values.as_chunks::<2>();
        if let Some(&value) = remainder.first() {
            head = crate::raw::cons_at(cell, Term(value), head);
            cell = cell.wrapping_add(2);
        }
        for pair in pairs.iter().rev() {
            head = crate::raw::cons_at(cell, Term(pair[1]), head);
            cell = cell.wrapping_add(2);

            head = crate::raw::cons_at(cell, Term(pair[0]), head);
            cell = cell.wrapping_add(2);
        }
        head
    }

    /// Fill the next reserved cons cell as an independent pair and return its term.
    /// Port of `CONS(hp, key, value)` in `erts/emulator/beam/erl_map.c:521`, OTP-29.1.1.
    #[inline(always)]
    pub fn cons_cell(&mut self, head: Term, tail: Term) -> Term {
        assert!(self.written < self.len);
        let cell = (self.start as *mut u64).wrapping_add(2 * self.written);
        self.written += 1;
        Uninit::from_allocation(self, cell, 2).cons_at(head, tail)
    }

    /// Fill a bounded run of independent cons cells and report each leaf term.
    ///
    /// The output range is checked once before the loop, then the pointer advances like
    /// `hp += 2` in the bulk HAMT constructors. This keeps the per-entry loop free of a
    /// repeated destination-capacity check while remaining bounded by the reservation.
    /// Port of leaf construction in erts/emulator/beam/erl_map.c:513-531 and :732-739,
    /// OTP-29.1.1.
    #[inline(always)]
    pub fn fill_cons_cells_with(
        &mut self,
        count: usize,
        mut pairs: impl Iterator<Item = (Term, Term)>,
        mut on_cell: impl FnMut(usize, Term, Term, Term),
    ) -> Result<(), TermError> {
        let end = self
            .written
            .checked_add(count)
            .ok_or(TermError::SystemLimit)?;
        if end > self.len {
            return Err(TermError::BadArg);
        }
        let mut cell = (self.start as *mut u64).wrapping_add(2 * self.written);
        for index in self.written..end {
            let (head, tail) = pairs.next().ok_or(TermError::BadArg)?;
            let term = crate::raw::cons_at(cell, head, tail);
            on_cell(index, head, tail, term);
            cell = cell.wrapping_add(2);
            self.written = index + 1;
        }
        Ok(())
    }

    /// Allocate the next cell and link it to the list built so far.
    ///
    /// Push values in reverse output order to match `res = CONS(hp, value, res); hp += 2`.
    /// Port of `CONS(hp, key, res)` in `erts/emulator/beam/erl_map.c:1225` and :2280.
    #[inline(always)]
    pub fn prepend(&mut self, value: Term) -> Result<(), TermError> {
        if self.written == self.len {
            return Err(TermError::BadArg);
        }
        let index = self.written;
        let cell = (self.start as *mut u64).wrapping_add(2 * index);
        let head = crate::raw::cons_at(cell, value, self.head);
        if index == 0 {
            self.first_cdr = Some(cell.wrapping_add(1) as usize);
        }
        self.head = head;
        self.written += 1;
        Ok(())
    }

    /// Prepend a bounded run using the caller's exact count, checking capacity once per chunk.
    ///
    /// This keeps a resumable map projection's inner loop to the `CONS` stores and pointer
    /// advance used by `hashmap_keys`/`hashmap_values` in erl_map.c:2827-2879.
    #[inline]
    pub fn prepend_chunk(
        &mut self,
        count: usize,
        mut values: impl Iterator<Item = Term>,
    ) -> Result<(), TermError> {
        let end = self
            .written
            .checked_add(count)
            .ok_or(TermError::SystemLimit)?;
        if end > self.len {
            return Err(TermError::BadArg);
        }
        if count == 0 {
            return Ok(());
        }

        let mut cell = (self.start as *mut u64).wrapping_add(2 * self.written);
        if self.written == 0 {
            self.first_cdr = Some(cell.wrapping_add(1) as usize);
        }
        let mut head = self.head;
        for _ in 0..count {
            let value = values.next().ok_or(TermError::BadArg)?;
            head = crate::raw::cons_at(cell, value, head);
            cell = cell.wrapping_add(2);
        }
        self.head = head;
        self.written = end;
        Ok(())
    }

    /// Finish a reservation filled with independent cons cells.
    pub fn finish_cells(self) -> Result<(), TermError> {
        if self.written == self.len {
            Ok(())
        } else {
            Err(TermError::BadArg)
        }
    }
}

impl Term {
    /// Construct an ordinary local reference (three 32-bit components) directly on any heap.
    #[inline]
    pub fn local_ref(heap: &mut (impl HeapAlloc + ?Sized), ids: [u32; 3]) -> Self {
        Self::local_ref_with_pid(heap, ids, None)
    }

    /// Allocate an ordinary local reference before obtaining its scheduler counter values.
    // Port of erts/emulator/beam/erl_bif_unique.c (`make_ref_0`), OTP-29.1.1.
    #[inline]
    pub fn local_ref_with_ids(
        heap: &mut (impl HeapAlloc + ?Sized),
        ids: impl FnOnce() -> [u32; 3],
    ) -> Option<Self> {
        crate::raw::local_ref_with_ids(heap, ids)
    }

    /// Allocate an ordinary local reference with process `HAlloc` and heap-fragment fallback.
    // Port of erts/emulator/beam/erl_bif_unique.c (`make_ref_0`), OTP-29.1.1.
    #[inline]
    pub fn local_ref_with_process_heap(
        heap: &mut ProcessHeap,
        ids: impl FnOnce(&ProcessHeap) -> [u32; 3],
    ) -> Self {
        crate::raw::local_ref_with_process_heap(heap, ids)
    }

    /// Construct a local PID reference with its three reference numbers and creator PID.
    ///
    /// Port of erts/emulator/beam/erl_term.h:905-919 (`write_pid_ref_thing`), OTP-29.1.1.
    pub fn local_pid_ref(heap: &mut (impl HeapAlloc + ?Sized), ids: [u32; 3], pid: Term) -> Self {
        debug_assert!(pid.as_pid_data().is_some());
        Self::local_ref_with_pid(heap, ids, Some(pid.tagged_word()))
    }

    /// Construct a local PID reference from the serialized creator PID words.
    pub fn local_pid_ref_from_words(
        heap: &mut (impl HeapAlloc + ?Sized),
        ids: [u32; 3],
        pid_low: u32,
        pid_high: u32,
    ) -> Self {
        let pid = Term(u64::from(pid_low) | (u64::from(pid_high) << 32));
        Self::local_pid_ref(heap, ids, pid)
    }

    // Port of erts/emulator/beam/erl_term.h:844-919 (`write_ref_thing` / `write_pid_ref_thing`), OTP-29.1.1.
    fn local_ref_with_pid(
        heap: &mut (impl HeapAlloc + ?Sized),
        mut ids: [u32; 3],
        pid_data: Option<u64>,
    ) -> Self {
        if pid_data.is_some() {
            // Port of erts/emulator/beam/erl_bif_unique.h:108 (`ERTS_REF1_PID_MARKER_BIT__`),
            // OTP-29.1.1.
            ids[1] |= 1 << 16;
        }
        let words = if pid_data.is_some() { 4 } else { 3 };
        let p = heap.alloc_halloc(words);
        crate::raw::write_ref_thing(p, ids, pid_data);
        Term::from_ptr(p, 2)
    }
}
