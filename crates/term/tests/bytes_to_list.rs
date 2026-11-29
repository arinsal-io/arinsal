//! `TermBuilder::bytes_to_list` builds the same list as `list_from_slice` of small integers.

#[path = "../src/test_support.rs"]
mod test_support;

use arinsal_term::{ProcessHeap, Term, TermBuilder, to_owned};

#[test]
fn bytes_to_list_matches_list_from_slice() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    for len in [0usize, 1, 2, 7, 255, 1024] {
        let bytes: Vec<u8> = (0..len).map(|i| (i * 31 % 256) as u8).collect();
        // HEAP_LIMIT keeps S_REDZONE words below the stack free (erl_process.h:997).
        let mut heap = ProcessHeap::with_words(4096 + arinsal_term::S_REDZONE);
        let fast = TermBuilder::new(&mut heap).bytes_to_list(&bytes).unwrap();
        let terms: Vec<Term> = bytes
            .iter()
            .map(|b| Term::small(i64::from(*b)).unwrap())
            .collect();
        let slow = TermBuilder::new(&mut heap).list_from_slice(&terms).unwrap();
        assert_eq!(
            to_owned(fast).unwrap(),
            to_owned(slow).unwrap(),
            "len {len}"
        );
        assert_eq!(heap.used_words(), 4 * len, "two words per element, twice");
    }
}

#[path = "support/mod.rs"]
mod support;
