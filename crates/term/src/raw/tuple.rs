//! Views of tuples: the checked `Tuple`, `Tuple2` and `TupleElements`.
//!
//! Port of erts/emulator/beam/erl_term.h (`is_tuple`, `tuple_val`, `arityval`, `make_arityval`), OTP-29.1.1.

use super::boxed::{boxed_word, boxed_words_at};
use super::{WrongShape, cons_at, copy_words, load_at, read_tagged, store, write_tagged};
use crate::{ARITY, Header, ProcessHeap, Term};
use std::marker::PhantomData;

/// A tuple: a boxed term whose header is an arity word.
///
/// Port of erts/emulator/beam/erl_term.h (`is_tuple`, `tuple_val`, `arityval`), OTP-29.1.1.
#[derive(Clone, Copy)]
pub struct Tuple<'h> {
    word: u64,
    arity: usize,
    heap: PhantomData<&'h ()>,
}

impl TryFrom<Term> for Tuple<'_> {
    type Error = WrongShape;

    /// `is_tuple(term)`. Reads the header once; the arity is cached in the view.
    #[inline(always)]
    fn try_from(term: Term) -> Result<Self, WrongShape> {
        if term.0 & 3 != 2 {
            return Err(WrongShape);
        }
        let header = read_tagged(term.0, -2);
        if header & 63 != ARITY {
            return Err(WrongShape);
        }
        Ok(Tuple::from_header(term, Header::from_bits(header)))
    }
}

impl Tuple<'_> {
    /// `tuple_val(term)` with the header already read by the caller.
    // Port of erts/emulator/beam/erl_term.h (tuple_val, arityval), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn from_header(term: Term, header: Header) -> Self {
        debug_assert_eq!(term.0 & 3, 2);
        debug_assert_eq!(header.thing_subtag(), ARITY);
        Self {
            word: term.0,
            arity: header.arityval(),
            heap: PhantomData,
        }
    }

    /// The element array following the arity word.
    #[inline(always)]
    pub(crate) fn words(&self) -> &[u64] {
        boxed_words_at(self.term(), 1, self.arity)
    }

    /// Element at an index already bounded by the arity.
    #[inline(always)]
    pub(crate) fn element(self, index: usize) -> Term {
        debug_assert!(index < self.arity);
        Term(boxed_word(self.term(), index + 1))
    }

    /// `arityval(*tuple_val(term))`.
    #[inline(always)]
    pub fn arity(self) -> usize {
        self.arity
    }

    /// The tuple term.
    #[inline(always)]
    pub fn term(self) -> Term {
        Term(self.word)
    }

    /// Convert the tuple to a list in one process-heap reservation.
    // Port of erts/emulator/beam/bif.c:3762-3786 (tuple_to_list_1), OTP-29.1.1.
    #[inline(always)]
    pub fn to_list(self, heap: &mut ProcessHeap) -> Term {
        let mut n = self.arity;
        let mut hp = heap.halloc(2 * n).into_ptr(2 * n);
        let tupleptr = self.word.wrapping_add(6) as *const u64;
        let mut list = Term::NIL;

        while n != 0 {
            n -= 1;
            list = cons_at(hp, Term(load_at(tupleptr.wrapping_add(n))), list);
            hp = hp.wrapping_add(2);
        }
        list
    }

    /// Copy a temporary tuple to `heap`, replace one element, and release it after the callback.
    // Port of erts/emulator/beam/erl_db_hash.c (db_lookup_dbterm_hash) and
    // erl_db_tree.c (db_lookup_dbterm_tree_common), OTP-29.1.1.
    pub fn with_element_on_heap<H: crate::HeapAlloc, R>(
        self,
        heap: &mut H,
        index: usize,
        value: Term,
        use_tuple: impl FnOnce(Term) -> R,
    ) -> R {
        assert!(index < self.arity);
        let words = self.arity + 1;
        let start = heap.alloc_halloc(words);
        copy_words(
            usize::try_from(self.word & !7).unwrap(),
            start as usize,
            words,
        );
        store(start.wrapping_add(index + 1) as usize, value.tagged_word());
        let result = use_tuple(Term::from_ptr(start, 2));
        heap.hrelease(start.wrapping_add(words), start);
        result
    }

    /// Element `index` (zero based), `None` past the arity.
    #[inline(always)]
    pub fn get(self, index: usize) -> Option<Term> {
        (index < self.arity).then(|| Term(read_tagged(self.word, 6 + 8 * index as i64)))
    }

    /// `*(tuple_val(term) + 1 + index) = value`: overwrite element `index` in place.
    ///
    /// Contract: the tuple lives on a heap the caller may mutate, and a boxed `value` is not
    /// younger than the tuple (erts' `new_seq_trace_token(p, 1)` first moves a token above
    /// `high_water` before it stores a boxed label).
    // Port of erts/emulator/beam/erl_process.h (SEQ_TRACE_TOKEN_FLAGS .. SEQ_TRACE_TOKEN_LASTCNT
    // as lvalues), OTP-29.1.1.
    #[inline(always)]
    pub fn set(self, index: usize, value: Term) {
        assert!(index < self.arity);
        write_tagged(self.word, 6 + 8 * index as i64, value.0);
    }

    /// Address of element `index` for a tuple array task.
    #[inline(always)]
    pub fn element_pointer(self, index: usize) -> Option<u64> {
        (index < self.arity).then(|| self.word.wrapping_add(6 + 8 * index as u64))
    }

    /// `tuple_val(term) + 1`, including the one-past-header address of an empty tuple.
    // Port of erts/emulator/beam/erl_nif.c (enif_get_tuple), OTP-29.1.1.
    #[inline(always)]
    pub fn elements_ptr(self) -> *const Term {
        self.word.wrapping_add(6) as *const Term
    }

    /// Borrow the original tuple's element words.
    // Port of erts/emulator/beam/erl_term.h (tuple_val), OTP-29.1.1.
    #[inline]
    pub fn elements_slice(&self) -> &[Term] {
        // SAFETY: this live tuple contains arity consecutive initialized Eterm words.
        unsafe { std::slice::from_raw_parts(self.elements_ptr(), self.arity) }
    }

    /// Elements in order: one cursor and one end address, no per-element index check.
    #[inline(always)]
    pub fn elements(self) -> TupleElements {
        let at = self.elements_ptr().expose_provenance();
        TupleElements {
            at,
            end: at.wrapping_add(size_of::<Term>() * self.arity),
        }
    }
}

/// A validated two-tuple whose pair can be loaded without another header or arity test.
///
/// Port of `tuple_val`/`arityval` followed by tuple element reads in
/// erts/emulator/beam/erl_map.c:367-472, OTP-29.1.1.
#[derive(Clone, Copy)]
pub struct Tuple2<'h> {
    word: u64,
    heap: PhantomData<&'h ()>,
}

/// One position to be read in many tuples.
#[derive(Clone, Copy)]
pub struct TuplePosition(u64);

impl TuplePosition {
    /// The most a header has room for, far above `MAX_ARITYVAL`.
    const LAST: u64 = u64::MAX >> 6;

    /// `position` counts from one; `None` if it is less.
    #[inline(always)]
    pub fn new(position: i64) -> Option<Self> {
        (position >= 1).then(|| Self(position.cast_unsigned().min(Self::LAST)))
    }

    /// `tuple_val(term)[pos]` if `is_tuple(term) && pos <= arityval(*tuple_val(term))`.
    // Port of the test in erts/emulator/beam/erl_bif_lists.c (keyfind), OTP-29.1.1.
    #[inline(always)]
    pub fn element(self, term: Term) -> Option<Term> {
        if !term.is_boxed() {
            return None;
        }
        // The arity, below the subtag: a header that is no tuple's gives more than any arity.
        const { assert!(ARITY == 0) };
        let arity = read_tagged(term.0, -2).rotate_right(6);
        let above = arity.wrapping_sub(self.0);
        (above <= Self::LAST - self.0)
            .then(|| Term(read_tagged(term.0, self.0.cast_signed() * 8 - 2)))
    }
}

impl TryFrom<Term> for Tuple2<'_> {
    type Error = WrongShape;

    /// Checks the boxed tuple header and arity once.
    #[inline(always)]
    fn try_from(term: Term) -> Result<Self, WrongShape> {
        // Port of `*tuple_val(res) != make_arityval(2)` in erl_map.c:341, OTP-29.1.1.
        if term.0 & 3 != 2 || read_tagged(term.0, -2) != ((2 << 6) | ARITY) {
            return Err(WrongShape);
        }
        Ok(Tuple2 {
            word: term.0,
            heap: PhantomData,
        })
    }
}

impl Tuple2<'_> {
    /// Loads the first two tuple elements without further tag, header, or arity checks.
    #[inline(always)]
    pub fn pair(self) -> (Term, Term) {
        (
            Term(read_tagged(self.word, 6)),
            Term(read_tagged(self.word, 14)),
        )
    }

    /// Creates a tuple view after the caller validated its exact arity.
    ///
    /// Port of the unchecked `tuple_val` reads in `maps_from_list_1_helper`,
    /// erts/emulator/beam/erl_map.c:321-366, OTP-29.1.1.
    ///
    /// # Safety
    /// `term` must still point to the same live two-tuple validated earlier, and its heap must
    /// not have moved since that validation.
    #[inline(always)]
    pub unsafe fn from_validated(term: Term) -> Self {
        Self {
            word: term.0,
            heap: PhantomData,
        }
    }
}

/// Reads a tuple element at an address produced by [`Tuple::element_pointer`].
///
/// The pointer must still refer to the same live tuple element. ETF encode walks retain
/// source terms and do not run GC while their WSTACK tasks are saved or restored.
#[inline(always)]
pub fn term_at_pointer(pointer: u64) -> Term {
    Term(load_at(pointer as *const u64))
}

/// Element cursor of a [`Tuple`].
#[derive(Clone, Copy)]
pub struct TupleElements {
    at: usize,
    end: usize,
}

impl Iterator for TupleElements {
    type Item = Term;

    #[inline(always)]
    fn next(&mut self) -> Option<Term> {
        if self.at == self.end {
            return None;
        }
        // SAFETY: `at` walks the element words of a tuple proven by `Tuple::try_from`, below
        // `end`; the view's heap contract keeps them live.
        let word = unsafe { *(self.at as *const u64) };
        self.at = self.at.wrapping_add(size_of::<Term>());
        Some(Term(word))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.len();
        (remaining, Some(remaining))
    }
}

impl ExactSizeIterator for TupleElements {
    #[inline]
    fn len(&self) -> usize {
        self.end.wrapping_sub(self.at) / size_of::<Term>()
    }
}
