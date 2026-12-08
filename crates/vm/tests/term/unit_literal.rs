//! Unit tests of `arinsal_term` (`crates/term/src/literal.rs`), on the runtime of the one VM image.

use arinsal_term::HeapAlloc;
use arinsal_term::*;

#[test]
fn literal_chunks_share_the_reserved_range_and_keep_purge_tracking() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = arinsal_term::VecHeap::new_literal();
    let first = heap.alloc(1024).unwrap() as usize;
    heap.alloc(1025).unwrap();

    let (space_start, space_end) = literal_area();
    let ranges = heap.pointer_ranges();
    assert_eq!(ranges.len(), 2);
    for &(start, end) in &ranges {
        assert!(start >= space_start && end <= space_end);
        assert!(is_literal_address(start));
        assert!(is_literal_address(end - 1));
    }
    assert!(LiteralAreas::empty().keeps(first as u64));

    let literals = LiteralAreas::from_purge_range(ranges.first().copied());
    assert!(!literals.keeps(first as u64));
    assert!(LiteralAreas::empty().keeps(first as u64));

    drop(heap);
    assert!(is_literal_address(first));
    assert!(LiteralAreas::empty().is_literal(first as u64));
}
