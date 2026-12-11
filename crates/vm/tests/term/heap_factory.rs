//! `ErtsHeapFactory`: `FACTORY_HALLOC` prealloc init, park/open, close, undo; the fragment
//! chaining of `FACTORY_HEAP_FRAGS` and `FACTORY_TMP`.

use arinsal_alloc::typed::ErtsAlcType;
use arinsal_term::message::NodeFragment;
use arinsal_term::{
    HeapAlloc, HeapFactory, HeapReservation, ProcessHeap, TemporaryHeapFactory, Term, TermBuilder,
};
use similar_asserts::assert_eq;
use std::mem::MaybeUninit;

fn fill(block: &mut arinsal_term::HeapReservation<'_, ProcessHeap>, words: usize) {
    let cur = block.cursor();
    block.set_cursor(cur.wrapping_add(words));
}

#[test]
fn close_releases_the_unused_tail() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = ProcessHeap::with_words(64);
    let before = heap.used_words();
    let mut factory = HeapFactory::proc_prealloc_init(&mut heap, 16);
    let mut block = factory.open(&mut heap);
    fill(&mut block, 5);
    factory.park(block);
    factory.close(&mut heap);
    assert_eq!(heap.used_words(), before + 5);
}

#[test]
fn release_inside_a_heap_fragment_leaves_contiguous_objects() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = ProcessHeap::with_words(8);
    let mut reservation = HeapReservation::new(&mut heap, 100);
    let first = reservation.cursor();
    let (tuple, _) = reservation.take(4).split_at(3);
    let tuple = tuple.tuple2_at(Term::NIL, Term::NIL);
    reservation.hrelease(first.wrapping_add(4), first.wrapping_add(3));
    let second = reservation.take(2).cons_at(tuple, Term::NIL);
    assert_eq!(second.tagged_word() - 1, first.wrapping_add(3) as u64);
    drop(reservation);
    assert_eq!(heap.fragment_words(), 5);
}

// erts_reserve_heap__ (FACTORY_HALLOC): the unused tail goes back before the next HAllocX, so
// the next block starts at the factory cursor on the young heap.
#[test]
fn an_allocation_past_the_block_releases_its_tail_first() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = ProcessHeap::with_words(256);
    let before = heap.used_words();
    let mut reservation = HeapReservation::new(&mut heap, 8);
    let first = reservation.alloc_halloc(3);
    let second = reservation.alloc_halloc(10);
    assert_eq!(second, first.wrapping_add(3));
    drop(reservation);
    assert_eq!(heap.used_words(), before + 13);
}

// The same overflow when the block is a heap fragment: the fragment ends at the cursor.
#[test]
fn an_allocation_past_a_fragment_block_shrinks_the_fragment() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = ProcessHeap::with_words(8);
    let mut reservation = HeapReservation::new(&mut heap, 100);
    let first = reservation.alloc_halloc(4);
    let second = reservation.alloc_halloc(200);
    assert_ne!(second, first.wrapping_add(100));
    drop(reservation);
    assert_eq!(heap.fragment_words(), 204);
}

#[test]
fn parked_block_keeps_its_cursor_between_slices() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = ProcessHeap::with_words(64);
    let before = heap.used_words();
    let mut factory = HeapFactory::proc_prealloc_init(&mut heap, 16);
    for _ in 0..3 {
        let mut block = factory.open(&mut heap);
        fill(&mut block, 4);
        factory.park(block);
    }
    factory.close(&mut heap);
    assert_eq!(heap.used_words(), before + 12);
}

#[test]
fn undo_restores_the_heap_top() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = ProcessHeap::with_words(64);
    let before = heap.used_words();
    let mut factory = HeapFactory::proc_prealloc_init(&mut heap, 16);
    let mut block = factory.open(&mut heap);
    fill(&mut block, 9);
    factory.park(block);
    factory.undo(&mut heap);
    assert_eq!(heap.used_words(), before);
}

#[test]
fn undo_after_a_dropped_block_and_a_fragment_restores_the_state() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = ProcessHeap::with_words(8);
    let before = heap.used_words();
    // Larger than the young heap: lands in a heap fragment, which `undo` frees.
    let mut factory = HeapFactory::proc_prealloc_init(&mut heap, 100);
    let mut block = factory.open(&mut heap);
    fill(&mut block, 30);
    drop(block);
    factory.undo(&mut heap);
    assert_eq!(heap.used_words(), before);
}

// erts_reserve_heap__ (FACTORY_HEAP_FRAGS): past the estimate a fragment of `need + xtra`
// words is chained in front, the old one keeps what was used, and the spare words serve the
// next allocations.
#[test]
fn a_heap_fragment_factory_chains_a_fragment_past_its_estimate() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let bp = NodeFragment::new_message_buffer(8);
    let ((), heap_frags) = bp.heap_frag_factory(|factory| {
        let mut block = HeapReservation::new(factory, 6);
        TermBuilder::new(&mut block).tuple2(Term::NIL, Term::NIL);
        let second = block.alloc_halloc_with_extra(10, 4);
        let third = block.alloc_halloc(4);
        assert_eq!(third, second.wrapping_add(10));
    });
    assert!(heap_frags.has_next());
    assert_eq!(heap_frags.len(), 14 + 3);
}

// erts_reserve_heap__: a fragment with nothing used is freed instead of chained, and the
// factory's off-heap list moves to its replacement.
#[test]
fn a_heap_fragment_factory_frees_an_unused_first_fragment() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let bp = NodeFragment::new_message_buffer(2);
    let (binary, heap_frags) =
        bp.heap_frag_factory(|factory| TermBuilder::new(factory).new_binary_from_data(&[7; 100]));
    assert!(!heap_frags.has_next());
    assert_eq!(
        arinsal_term::erl_bits::binary_bytes(binary),
        Some(vec![7; 100])
    );
}

// erts_factory_tmp_init over a stack block, then erts_reserve_heap__ (FACTORY_TMP).
#[test]
fn a_temporary_factory_chains_past_its_block() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut block = [const { MaybeUninit::<u64>::uninit() }; 4];
    let start = block.as_ptr().addr();
    let mut factory = TemporaryHeapFactory::tmp_init(&mut block, ErtsAlcType::TMP);
    let first = factory.alloc_halloc(3);
    assert_eq!(first.addr(), start);
    let second = factory.alloc_halloc(3);
    assert!(second.addr() < start || second.addr() >= start + 4 * 8);
    TermBuilder::new(&mut factory).new_binary_from_data(&[7; 100]);
}
