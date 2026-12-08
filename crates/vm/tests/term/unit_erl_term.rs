//! Unit tests of `arinsal_term` (`crates/term/src/erl_term.rs`), on the runtime of the one VM image.

use arinsal_term::erl_term::*;
use arinsal_term::*;
use arinsal_term::{TermBuilder, VecHeap};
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
    let proper = TermBuilder::new(&mut heap).list_from_iter([first, second]);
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
