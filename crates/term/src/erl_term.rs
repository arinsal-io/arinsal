//! Tuple and list accessors of `erl_term.h`.

use crate::Term;
use crate::raw::{Cons, Tuple, Tuple2, boxed_header};

/// `BIG_ARITY_MAX`. Defined next to the external format, which this crate builds on.
pub use arinsal_etf::BIG_ARITY_MAX;

/// The type of a valid term, `tag_val_def`.
// Port of the *_DEF numbers in erts/emulator/beam/erl_term.h, OTP-29.1.1.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TagValDef {
    /// `LIST_DEF`.
    List,
    /// `TUPLE_DEF`.
    Tuple,
    /// `RECORD_DEF`.
    Record,
    /// `BIG_DEF`.
    Big,
    /// `REF_DEF`.
    Ref,
    /// `FLOAT_DEF`.
    Float,
    /// `FUN_DEF`.
    Fun,
    /// `EXTERNAL_PID_DEF`.
    ExternalPid,
    /// `EXTERNAL_PORT_DEF`.
    ExternalPort,
    /// `EXTERNAL_REF_DEF`.
    ExternalRef,
    /// `MAP_DEF`.
    Map,
    /// `BIN_REF_DEF`.
    BinRef,
    /// `BITSTRING_DEF`.
    Bitstring,
    /// `PID_DEF`.
    Pid,
    /// `PORT_DEF`.
    Port,
    /// `ATOM_DEF`.
    Atom,
    /// `NIL_DEF`.
    Nil,
    /// `SMALL_DEF`.
    Small,
    /// No valid term has this tag (`erl_assert_error("tag_val_def error")`).
    Invalid,
}

/// `tag_val_def(x)`.
// Port of erts/emulator/beam/erl_term.h (tag_val_def), OTP-29.1.1.
#[inline(always)]
pub fn tag_val_def(x: Term) -> TagValDef {
    let word = x.bits();
    if word & 3 == 1 {
        return TagValDef::List;
    }
    if let Some(header) = boxed_header(x) {
        return match header & 63 {
            crate::ARITY => TagValDef::Tuple,
            crate::RECORD => TagValDef::Record,
            crate::POS_BIG | crate::NEG_BIG => TagValDef::Big,
            crate::REF => TagValDef::Ref,
            crate::FLOAT => TagValDef::Float,
            crate::FUN => TagValDef::Fun,
            crate::EXTERNAL_PID => TagValDef::ExternalPid,
            crate::EXTERNAL_PORT => TagValDef::ExternalPort,
            crate::EXTERNAL_REF => TagValDef::ExternalRef,
            crate::MAP => TagValDef::Map,
            crate::BIN_REF => TagValDef::BinRef,
            crate::HEAP_BITS | crate::SUB_BITS => TagValDef::Bitstring,
            _ => TagValDef::Invalid,
        };
    }
    match word & 15 {
        15 => TagValDef::Small,
        3 => TagValDef::Pid,
        7 => TagValDef::Port,
        _ => match word & 63 {
            0x0b => TagValDef::Atom,
            0x3b => TagValDef::Nil,
            _ => TagValDef::Invalid,
        },
    }
}

/// A list walk stopped at an improper tail or because its visitor returned an error.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ListWalkError<E> {
    /// The final tail was neither a cons cell nor `[]`.
    Improper,
    /// The visitor stopped the walk.
    Visit(E),
}

/// Return a tuple's arity, or `None` for a non-tuple.
// Port of erts/emulator/beam/erl_term.h (`arityval`, `tuple_val`, `is_tuple_arity`), OTP-29.1.1.
#[inline]
pub fn tuple_arity(term: Term) -> Option<usize> {
    Tuple::try_from(term).ok().map(|tuple| tuple.arity())
}

/// Return a tuple element, or `None` when the term or index is invalid.
// Port of erts/emulator/beam/erl_term.h (`tuple_val`, `arityval`), OTP-29.1.1.
#[inline]
pub fn tuple_element(term: Term, index: usize) -> Option<Term> {
    Tuple::try_from(term).ok()?.get(index)
}

/// Return the elements of a two-tuple, or `None` for another shape.
// Port of erts/emulator/beam/erl_term.h (`is_tuple_arity`, `tuple_val`), OTP-29.1.1.
#[inline]
pub fn tuple_pair(term: Term) -> Option<(Term, Term)> {
    Tuple2::try_from(term).ok().map(Tuple2::pair)
}

/// Copy a tuple's elements in order, or return `None` for a non-tuple.
// Port of erts/emulator/beam/erl_term.h (`arityval`, `tuple_val`), OTP-29.1.1.
pub fn tuple_terms(term: Term) -> Option<Vec<Term>> {
    Some(Tuple::try_from(term).ok()?.elements().collect())
}

/// Visit every element of a proper list in order; return `None` for an improper list.
// Port of erts/emulator/beam/erl_term.h (`CAR`, `CDR`), OTP-29.1.1.
pub fn for_each_list_term<E>(
    mut term: Term,
    mut visit: impl FnMut(Term) -> Result<(), E>,
) -> Result<(), ListWalkError<E>> {
    while let Ok(cons) = Cons::try_from(term) {
        visit(cons.head()).map_err(ListWalkError::Visit)?;
        term = cons.tail();
    }
    if term == Term::NIL {
        Ok(())
    } else {
        Err(ListWalkError::Improper)
    }
}

/// Copy a proper list's elements in order; return `None` for any other term.
pub fn proper_list_terms(term: Term) -> Option<Vec<Term>> {
    let mut terms = Vec::new();
    for_each_list_term(term, |item| {
        terms.push(item);
        Ok::<(), ()>(())
    })
    .ok()?;
    Some(terms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{TermBuilder, VecHeap};
    use similar_asserts::assert_eq;

    #[test]
    fn tuple_accessors_read_tuple_words_and_reject_other_shapes() {
        let mut heap = VecHeap::new();
        let first = Term::small(17).unwrap();
        let second = Term::small(29).unwrap();
        let tuple = TermBuilder::new(&mut heap).tuple(&[first, second]).unwrap();

        assert_eq!(tuple_arity(tuple), Some(2));
        assert_eq!(tuple_element(tuple, 1), Some(second));
        assert_eq!(tuple_pair(tuple), Some((first, second)));
        assert_eq!(tuple_terms(tuple), Some(vec![first, second]));
        assert_eq!(tuple_element(tuple, 2), None);
        assert_eq!(tuple_arity(Term::NIL), None);
    }

    #[test]
    fn list_accessors_reject_improper_tails_after_visiting_cells() {
        let mut heap = VecHeap::new();
        let first = Term::small(17).unwrap();
        let second = Term::small(29).unwrap();
        let proper = TermBuilder::new(&mut heap)
            .list_from_iter([first, second])
            .unwrap();
        let improper = TermBuilder::new(&mut heap).cons(first, second);

        assert_eq!(proper_list_terms(proper), Some(vec![first, second]));
        let mut visited = Vec::new();
        assert_eq!(
            for_each_list_term(improper, |item| {
                visited.push(item);
                Ok::<(), ()>(())
            }),
            Err(ListWalkError::Improper)
        );
        assert_eq!(visited, [first]);
    }
}
