//! Sharing-preserving copy (`copy_shared_calculate`, `copy_shared_perform`) and `size_shared`.

#[path = "../src/test_support.rs"]
mod test_support;

#[path = "support/mod.rs"]
mod support;

use arinsal_term::erl_term::tuple_element;
use arinsal_term::{
    LiteralAreas, Term, TermBuilder, VecHeap, build_hamt_from_unique, copy_shared, exact_eq,
    size_object, size_shared, to_owned,
};

fn small(n: i64) -> Term {
    Term::small(n).unwrap()
}

fn setup() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
}

/// Copy `root` preserving sharing and check the copy and what is left of the source.
fn copy_checked(root: Term, destination: &mut VecHeap) -> Term {
    copy_checked_with(root, destination, true)
}

/// `size_shared` counts a HAMT node's words twice (copy.c:607), so with HAMT maps in `root` it
/// is above the words the copy takes.
fn copy_checked_with(root: Term, destination: &mut VecHeap, size_shared_is_exact: bool) -> Term {
    let before = to_owned(root).unwrap();
    let words = size_shared(root);
    let copy = copy_shared(root, destination, false, &LiteralAreas::empty());
    assert!(exact_eq(root, copy), "the copy equals the source");
    if size_shared_is_exact {
        similar_asserts::assert_eq!(destination.used_words(), words, "copied words");
    } else {
        assert!(destination.used_words() < words, "copied words");
    }
    similar_asserts::assert_eq!(size_shared(copy), words, "sharing of the copy");
    // The marks of the traversal are gone from the source.
    similar_asserts::assert_eq!(to_owned(root).unwrap(), before);
    similar_asserts::assert_eq!(size_shared(root), words);
    copy
}

fn element(tuple: Term, index: usize) -> Term {
    tuple_element(tuple, index).unwrap()
}

#[test]
fn a_shared_subterm_is_copied_once() {
    setup();
    let mut heap = VecHeap::new();
    let mut builder = TermBuilder::new(&mut heap);
    let list = builder.list_from_slice(&[small(1), small(2), small(3)]);
    let inner = builder.tuple(&[list, list]).unwrap();
    let root = builder.tuple(&[list, list, inner]).unwrap();
    // Outer tuple 4, inner tuple 3, the list 6 words once.
    similar_asserts::assert_eq!(size_shared(root), 13);
    similar_asserts::assert_eq!(size_object(root), 4 + 6 + 6 + 3 + 6 + 6);
    let mut destination = VecHeap::new();
    let copy = copy_checked(root, &mut destination);
    let copied_list = element(copy, 0);
    assert_ne!(copied_list, list);
    similar_asserts::assert_eq!(element(copy, 1), copied_list);
    similar_asserts::assert_eq!(element(element(copy, 2), 0), copied_list);
    similar_asserts::assert_eq!(element(element(copy, 2), 1), copied_list);
}

#[test]
fn cons_cells_with_every_kind_of_head_and_tail() {
    setup();
    let mut heap = VecHeap::new();
    let mut builder = TermBuilder::new(&mut heap);
    let boxed = builder.tuple(&[Term::NIL]).unwrap();
    let one = builder.list_from_slice(&[small(1)]);
    // Tail boxed with an immediate, boxed and list head; immediate tail; list tail.
    let immediate_boxed = builder.cons(small(1), boxed);
    let boxed_boxed = builder.cons(boxed, boxed);
    let list_boxed = builder.cons(one, boxed);
    let boxed_immediate = builder.cons(boxed, small(2));
    let boxed_list = builder.list_from_slice(&[boxed, boxed]);
    let root = builder
        .tuple(&[
            immediate_boxed,
            boxed_boxed,
            list_boxed,
            boxed_immediate,
            boxed_list,
            immediate_boxed,
            boxed_boxed,
            list_boxed,
        ])
        .unwrap();
    let mut destination = VecHeap::new();
    let copy = copy_checked(root, &mut destination);
    for (first, second) in [(0, 5), (1, 6), (2, 7)] {
        similar_asserts::assert_eq!(element(copy, first), element(copy, second));
    }
}

/// More queued objects, shared objects and cons cells with boxed tails than the default
/// arrays of the queue, the sharing table and the bit store hold.
#[test]
fn large_terms_grow_the_work_arrays() {
    setup();
    let mut heap = VecHeap::new();
    let mut builder = TermBuilder::new(&mut heap);
    let tuples: Vec<Term> = (0..300)
        .map(|n| builder.tuple(&[small(n)]).unwrap())
        .collect();
    let pairs: Vec<Term> = tuples
        .iter()
        .map(|tuple| builder.cons(*tuple, *tuple))
        .collect();
    let mut cells = Vec::new();
    for (index, tuple) in tuples.iter().enumerate() {
        cells.push(builder.cons(small(index as i64), *tuple));
    }
    for (index, tuple) in tuples.iter().enumerate() {
        cells.push(builder.cons(*tuple, small(index as i64)));
    }
    let pair_list = builder.list_from_slice(&pairs);
    let cell_list = builder.list_from_slice(&cells);
    let tuple_list = builder.list_from_slice(&tuples);
    let root = builder
        .tuple(&[pair_list, cell_list, tuple_list, pair_list])
        .unwrap();
    let mut destination = VecHeap::new();
    let copy = copy_checked(root, &mut destination);
    similar_asserts::assert_eq!(element(copy, 0), element(copy, 3));
    assert!(size_shared(root) < size_object(root));
}

#[test]
fn maps_floats_and_bignums_keep_their_sharing() {
    setup();
    let mut heap = VecHeap::new();
    let (value, float, big) = {
        let mut builder = TermBuilder::new(&mut heap);
        let value = builder.tuple(&[small(7), small(8)]).unwrap();
        let float = builder.float(1.5);
        let big = builder.int_from_i128(1 << 100);
        (value, float, big)
    };
    let entries: Vec<(Term, Term)> = (0..40).map(|n| (small(n), value)).collect();
    let hamt = build_hamt_from_unique(&entries, &mut heap);
    let flat_entries: Vec<(Term, Term)> = (0..3).map(|n| (small(n), float)).collect();
    let flat = build_hamt_from_unique(&flat_entries, &mut heap);
    let root = TermBuilder::new(&mut heap)
        .tuple(&[hamt, hamt, flat, float, big, big, value])
        .unwrap();
    let mut destination = VecHeap::new();
    let copy = copy_checked_with(root, &mut destination, false);
    similar_asserts::assert_eq!(element(copy, 0), element(copy, 1));
    similar_asserts::assert_eq!(element(copy, 4), element(copy, 5));
}
