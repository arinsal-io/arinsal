//! The off-heap BinRef chain has no length limit, as the erts MSO list has none.
//! Kept in its own test binary: it allocates refc binaries for several seconds and
//! `gc.rs` asserts on the process-global binary byte counter.

#[path = "../src/test_support.rs"]
mod test_support;

use arinsal_term::{ProcessHeap, Term, TermBuilder};

#[test]
fn live_off_heap_chain_longer_than_one_million_survives_heap_resize() {
    arinsal_term::init_global_literals();
    const BINARIES: usize = 1_200_000;
    let mut heap = ProcessHeap::with_words(1024);
    let mut roots = [Term::NIL, Term::NIL];
    for _ in 0..BINARIES {
        loop {
            let mut builder = TermBuilder::new(&mut heap);
            let bin = builder.binary(&[1; 256]);
            let cell = bin.and_then(|bin| builder.cons(bin, roots[1]));
            match cell {
                Ok(list) => {
                    roots[1] = list;
                    break;
                }
                Err(_) => {
                    heap.collect(&mut roots, &mut [], 10);
                }
            }
        }
    }
    heap.collect(&mut roots, &mut [], 0);
    assert_eq!(heap.off_heap_count(), BINARIES);
}

#[path = "support/mod.rs"]
mod support;
