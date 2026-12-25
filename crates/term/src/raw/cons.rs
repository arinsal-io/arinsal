//! Views of lists: the checked `Cons` cell, a `ListIter`, list length and list-to-tuple conversion.
//!
//! Port of erts/emulator/beam/erl_term.h (`is_list`, `list_val`, `CAR`, `CDR`), OTP-29.1.1.

use super::{WrongShape, read_tagged, store, write_tagged};
use crate::{ARITY, HeapAlloc, Term};
use std::marker::PhantomData;

/// Sequential view of a possibly improper list.
// Port of erts/emulator/beam/erl_term.h (is_list, list_val, CAR, CDR), OTP-29.1.1.
pub struct ListIter {
    next: Term,
}

impl ListIter {
    /// Start at the given list term.
    ///
    /// # Safety
    /// Keep the source heap live and unmoved until iteration ends.
    pub unsafe fn new(term: Term) -> Self {
        Self { next: term }
    }

    /// Return the current tail.
    pub fn tail(&self) -> Term {
        self.next
    }
}

impl Iterator for ListIter {
    type Item = Term;

    fn next(&mut self) -> Option<Self::Item> {
        let (head, tail) = Cons::list_val(self.next)?.pair();
        self.next = tail;
        Some(head)
    }
}

/// A list cell: a pointer to two adjacent words, head then tail.
///
/// Port of erts/emulator/beam/erl_term.h (`is_list`, `list_val`, `CAR`, `CDR`), OTP-29.1.1.
#[derive(Clone, Copy)]
pub struct Cons<'h> {
    word: u64,
    heap: PhantomData<&'h ()>,
}

impl TryFrom<Term> for Cons<'_> {
    type Error = WrongShape;

    /// `is_list(term)`; `[]` is not a cell.
    #[inline(always)]
    fn try_from(term: Term) -> Result<Self, WrongShape> {
        if term.0 & 3 == 1 {
            Ok(Cons {
                word: term.0,
                heap: PhantomData,
            })
        } else {
            Err(WrongShape)
        }
    }
}

impl Cons<'_> {
    /// `list_val(term)` after the caller has tested the primary tag.
    // Port of erts/emulator/beam/erl_term.h (list_val), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn from_list(term: Term) -> Self {
        debug_assert_eq!(term.0 & 3, 1);
        Self {
            word: term.0,
            heap: PhantomData,
        }
    }

    /// `is_list(term)` then `list_val(term)`, with erts' one-bit test: a term is never a header
    /// word, so `is_not_list` is `x & (_TAG_PRIMARY_MASK - TAG_PRIMARY_LIST)`.
    ///
    /// Contract: `term` is an Erlang term, not a raw heap word that may be a header.
    // Port of erts/emulator/beam/erl_term.h (is_not_list, list_val), OTP-29.1.1.
    #[inline(always)]
    pub fn list_val(term: Term) -> Option<Self> {
        (term.0 & 2 == 0).then_some(Self {
            word: term.0,
            heap: PhantomData,
        })
    }

    /// The list term of this cell.
    #[inline(always)]
    pub fn term(self) -> Term {
        Term(self.word)
    }

    /// `CAR(list_val(term))`.
    #[inline(always)]
    pub fn head(self) -> Term {
        Term(read_tagged(self.word, -1))
    }

    /// `CDR(list_val(term))`.
    #[inline(always)]
    pub fn tail(self) -> Term {
        Term(read_tagged(self.word, 7))
    }

    /// `CDR(list_val(term)) = value`.
    // Port of erts/emulator/beam/bif.c:1683-1685 (`*tp = CONS`; `tp = &CDR`), OTP-29.1.1.
    #[inline(always)]
    pub fn set_tail(self, value: Term) {
        write_tagged(self.word, 7, value.bits());
    }

    /// Both words.
    #[inline(always)]
    pub fn pair(self) -> (Term, Term) {
        (self.head(), self.tail())
    }
}

/// Count a proper list, returning `-1` for any other tail.
// Port of erts/emulator/beam/utils.c:345-354 (erts_list_length), OTP-29.1.1.
#[inline(never)]
pub fn proper_list_len(mut current: Term) -> isize {
    let mut len = 0isize;
    while current.0 & 2 == 0 {
        len = len.wrapping_add(1);
        current = Term(read_tagged(current.0, 7));
    }
    if current == Term::NIL { len } else { -1 }
}

/// Copy a proper list of validated length into a tuple.
///
/// # Safety
///
/// The caller must pass the exact length of a proper list, within `MAX_ARITYVAL`.
/// The list's heap area must remain live through the allocation and copy.
// Port of erts/emulator/beam/bif.c:3789-3814 (list_to_tuple_1), OTP-29.1.1.
#[inline(always)]
pub unsafe fn list_to_tuple<H: HeapAlloc + ?Sized>(
    mut list: Term,
    len: usize,
    heap: &mut H,
) -> Term {
    if len == 0 {
        return crate::global_empty_tuple();
    }
    let start = heap.alloc_halloc(len + 1);
    let tuple = Term::from_ptr(start, 2);
    store(start as usize, (len as u64) << 6 | ARITY);
    let mut dst = start.wrapping_add(1) as usize;
    while let Some(cons) = Cons::list_val(list) {
        store(dst, cons.head().bits());
        dst = dst.wrapping_add(8);
        list = cons.tail();
    }
    tuple
}
