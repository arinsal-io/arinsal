//! The off-heap BinRef chain has no length limit, as the erts MSO list has none.
//! Kept in its own test binary: it allocates refc binaries for several seconds and
//! `gc.rs` asserts on the process-global binary byte counter.

#[path = "../src/test_support.rs"]
mod test_support;

use arinsal_term::{ProcessHeap, S_RESERVED, Term, TermBuilder};
use similar_asserts::assert_eq;

#[test]
fn live_off_heap_chain_longer_than_one_million_survives_heap_resize() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    const BINARIES: usize = 1_200_000;
    const HEAP_WORDS: usize = 3 + 5 + 2; // BinRef, SubBits, and cons.
    let mut heap = ProcessHeap::with_words(1024);
    let mut roots = [Term::NIL, Term::NIL];
    for _ in 0..BINARIES {
        // Port of erts/emulator/beam/emu/macros.tab (GC_TEST), OTP-29.1.1.
        if heap.free_words() < HEAP_WORDS + S_RESERVED {
            heap.collect(&mut roots, &mut [], HEAP_WORDS);
        }
        let mut builder = TermBuilder::new(&mut heap);
        let binary = builder.binary(&[1; 256]).unwrap();
        roots[1] = builder.cons(binary, roots[1]);
    }
    heap.collect(&mut roots, &mut [], 0);
    assert_eq!(heap.off_heap_count(), BINARIES);
}

#[path = "support/mod.rs"]
mod support;
