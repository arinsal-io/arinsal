//! Unit tests of `arinsal_term` (`crates/term/src/raw/copy.rs`), on the runtime of the one VM image.

use arinsal_term::*;
use arinsal_term::{TermBuilder, VecHeap};
use similar_asserts::assert_eq;

#[test]
fn copies_tuples_of_immediates_only() {
    let mut source = VecHeap::new();
    let flat = TermBuilder::new(&mut source).tuple2(Term::small(1).unwrap(), Term::NIL);
    let mut dst = VecHeap::new();
    let copy = copy_flat_tuple(flat, &mut dst).expect("a flat tuple");
    assert_ne!(copy.word(), flat.word());
    assert_eq!(
        arinsal_term::to_owned(copy).unwrap(),
        arinsal_term::to_owned(flat).unwrap()
    );
    let inner = TermBuilder::new(&mut source).tuple(&[Term::small(2).unwrap()]);
    let nested = TermBuilder::new(&mut source).tuple2(Term::small(1).unwrap(), inner);
    assert!(copy_flat_tuple(nested, &mut dst).is_none());
    let empty = TermBuilder::new(&mut source).tuple(&[]);
    assert!(copy_flat_tuple(empty, &mut dst).is_none());
    assert!(copy_flat_tuple(Term::small(1).unwrap(), &mut dst).is_none());
}
