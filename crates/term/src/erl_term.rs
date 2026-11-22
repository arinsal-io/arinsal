//! Tuple and list accessors of `erl_term.h`.

use crate::Term;
use crate::raw::{Cons, Tuple, Tuple2};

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
        let improper = TermBuilder::new(&mut heap).cons(first, second).unwrap();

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
