//! Unit tests of `arinsal_term` (`crates/term/src/raw/copy.rs`), on the runtime of the one VM image.

use arinsal_term::*;
use arinsal_term::{HeapAlloc, TermBuilder, VecHeap};

#[test]
fn immediate_head_list_starts_at_the_element_block() {
    let mut source = VecHeap::new();
    let tail = TermBuilder::new(&mut source)
        .tuple(&[Term::small(2).unwrap()])
        .unwrap();
    let root = TermBuilder::new(&mut source).cons(Term::small(1).unwrap(), tail);
    let size = arinsal_term::size_object(root);

    let mut destination = VecHeap::new();
    let first = destination.alloc(1).unwrap();
    let expected = (first.wrapping_add(1) as u64) | 1;
    let copied = copy_ets_element(root, &mut destination, size);

    similar_asserts::assert_eq!(copied.tagged_word(), expected);
    similar_asserts::assert_eq!(
        arinsal_term::to_owned(copied).unwrap(),
        arinsal_term::to_owned(root).unwrap()
    );
}

#[test]
fn immediate_tail_uses_only_the_reserved_cons_cell() {
    let mut source = VecHeap::new();
    let root = TermBuilder::new(&mut source).cons(Term::small(1).unwrap(), Term::NIL);
    let mut destination = VecHeap::new();
    let first = destination.alloc(1).unwrap();
    let expected = (first.wrapping_add(1) as u64) | 1;
    let copied = copy_ets_element(root, &mut destination, 2);

    similar_asserts::assert_eq!(copied.tagged_word(), expected);
    similar_asserts::assert_eq!(destination.used_words(), 3);
}
