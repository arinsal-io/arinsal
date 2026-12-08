//! Unit tests of `arinsal_term` (`crates/term/src/raw.rs`), on the runtime of the one VM image.

use arinsal_term::erts_bin_bytes_to_list;
use arinsal_term::raw::Cons;
use arinsal_term::{HeapAlloc, Term, VecHeap};
use similar_asserts::assert_eq;

#[test]
fn aligned_bytes_become_a_list_backwards() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = VecHeap::new();
    let hp = heap.alloc(6).expect("test heap");
    let list = erts_bin_bytes_to_list(
        Term::NIL,
        hp as usize,
        [10u8, 20, 30].as_ptr() as usize,
        3,
        0,
    );
    let first = Cons::try_from(list).unwrap();
    assert_eq!(first.head(), Term::small(10).unwrap());
    let second = Cons::try_from(first.tail()).unwrap();
    assert_eq!(second.head(), Term::small(20).unwrap());
    let third = Cons::try_from(second.tail()).unwrap();
    assert_eq!(third.head(), Term::small(30).unwrap());
    assert_eq!(third.tail(), Term::NIL);
}
