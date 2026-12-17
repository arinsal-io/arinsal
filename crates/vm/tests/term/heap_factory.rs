//! `ErtsHeapFactory`: `FACTORY_HALLOC` prealloc init, produce across slices, close, undo; the
//! fragment chaining of `FACTORY_HEAP_FRAGS` and `FACTORY_TMP`.

use arinsal_alloc::typed::ErtsAlcType;
use arinsal_term::message::NodeFragment;
use arinsal_term::{
    HeapAlloc, HeapFactory, HeapReservation, HeapWithOffHeap, ProcessHeap, Term, TermBuilder,
};
use similar_asserts::assert_eq;

fn fill(factory: &mut HeapFactory, words: usize) {
    let cur = factory.cursor();
    factory.set_cursor(cur.wrapping_add(words));
}

#[test]
fn close_releases_the_unused_tail() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = ProcessHeap::with_words(64);
    let before = heap.used_words();
    let mut factory = HeapFactory::proc_prealloc_init(&mut heap, 16);
    fill(&mut factory, 5);
    factory.erts_factory_close();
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

// `ctx->u.dc.factory` across yields: each slice reads `factory->hp` and writes it back.
#[test]
fn factory_keeps_its_cursor_between_slices() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = ProcessHeap::with_words(64);
    let before = heap.used_words();
    let mut factory = HeapFactory::proc_prealloc_init(&mut heap, 16);
    for _ in 0..3 {
        fill(&mut factory, 4);
    }
    factory.erts_factory_close();
    assert_eq!(heap.used_words(), before + 12);
}

#[test]
fn undo_restores_the_heap_top() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = ProcessHeap::with_words(64);
    let before = heap.used_words();
    let mut factory = HeapFactory::proc_prealloc_init(&mut heap, 16);
    fill(&mut factory, 9);
    factory.erts_factory_undo();
    assert_eq!(heap.used_words(), before);
}

#[test]
fn undo_after_a_fragment_restores_the_state() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = ProcessHeap::with_words(8);
    let before = heap.used_words();
    // Larger than the young heap: lands in a heap fragment, which `undo` frees.
    let mut factory = HeapFactory::proc_prealloc_init(&mut heap, 100);
    fill(&mut factory, 30);
    factory.erts_factory_undo();
    assert_eq!(heap.used_words(), before);
}

// erts_reserve_heap__ (FACTORY_HEAP_FRAGS): past the estimate a fragment of `need + xtra`
// words is chained in front, the old one keeps what was used, and the spare words serve the
// next allocations.
#[test]
fn a_heap_fragment_factory_chains_a_fragment_past_its_estimate() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let bp = NodeFragment::new_message_buffer(8);
    let ((), Some(heap_frags)) = bp.heap_frag_factory(|factory| {
        let mut block = HeapReservation::new(factory, 6);
        TermBuilder::new(&mut block).tuple2(Term::NIL, Term::NIL);
        let second = block.alloc_halloc_with_extra(10, 4);
        let third = block.alloc_halloc(4);
        assert_eq!(third, second.wrapping_add(10));
    }) else {
        panic!("a closed heap fragment factory keeps its fragments");
    };
    assert!(heap_frags.has_next());
    assert_eq!(heap_frags.len(), 14 + 3);
}

// erts_reserve_heap__: a fragment with nothing used is freed instead of chained, and the
// factory's off-heap list moves to its replacement.
#[test]
fn a_heap_fragment_factory_frees_an_unused_first_fragment() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let bp = NodeFragment::new_message_buffer(2);
    let (binary, Some(heap_frags)) =
        bp.heap_frag_factory(|factory| TermBuilder::new(factory).new_binary_from_data(&[7; 100]))
    else {
        panic!("a closed heap fragment factory keeps its fragments");
    };
    assert!(!heap_frags.has_next());
    assert_eq!(
        arinsal_term::erl_bits::binary_bytes(binary),
        Some(vec![7; 100])
    );
}

// ErtsHeapFactory in FACTORY_TMP mode: erts_factory_tmp_init over a stack block, then
// erts_reserve_heap__ chains `atype` fragments; erts_factory_close is erts_factory_undo.
#[test]
fn a_tmp_mode_factory_chains_fragments_and_close_undoes() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut block = [0u64; 4];
    let start = block.as_mut_ptr();
    let mut factory = HeapFactory::tmp_init(start, block.len(), ErtsAlcType::TMP);
    assert_eq!(factory.produce_heap(3, 0), start);
    let second = factory.produce_heap(3, 0);
    assert!(second.addr() < start.addr() || second.addr() >= start.addr() + 4 * 8);
    let binary = TermBuilder::new(&mut factory).new_binary_from_data(&[7; 100]);
    assert_eq!(
        arinsal_term::erl_bits::binary_bytes(binary),
        Some(vec![7; 100])
    );
    factory.erts_factory_close();
}

// ErtsHeapFactory in FACTORY_STATIC mode: words come from the caller's block, off-heap
// objects go to the caller's list, and erts_factory_undo unlinks only what the factory added.
#[test]
fn a_static_mode_factory_links_to_the_callers_list_and_undo_restores_it() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = ProcessHeap::with_words(512);
    let kept = TermBuilder::new(&mut heap).new_binary_from_data(&[1; 100]);
    let before = heap.off_heap().first;
    assert_ne!(before, 0);
    let mut block = [0u64; 16];
    let start = block.as_mut_ptr();
    let mut factory = HeapFactory::static_init(start, 8, heap.off_heap());
    let binary = TermBuilder::new(&mut factory).new_binary_from_data(&[2; 100]);
    factory.erts_factory_close();
    let linked = heap.off_heap().first;
    assert_ne!(linked, before);
    let mut factory = HeapFactory::static_init(start.wrapping_add(8), 8, heap.off_heap());
    TermBuilder::new(&mut factory).new_binary_from_data(&[3; 100]);
    assert_ne!(heap.off_heap().first, linked);
    factory.erts_factory_undo();
    assert_eq!(heap.off_heap().first, linked);
    assert_eq!(
        arinsal_term::erl_bits::binary_bytes(binary),
        Some(vec![2; 100])
    );
    assert_eq!(
        arinsal_term::erl_bits::binary_bytes(kept),
        Some(vec![1; 100])
    );
}

// A static factory never grows: erts_reserve_heap__ aborts with "Invalid factory mode".
#[test]
#[should_panic(expected = "Invalid factory mode")]
fn a_static_mode_factory_cannot_grow() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut off_heap = arinsal_term::ErlOffHeap::default();
    let mut block = [0u64; 2];
    let mut factory = HeapFactory::static_init(block.as_mut_ptr(), 2, &mut off_heap);
    factory.produce_heap(3, 0);
}

// FACTORY_HALLOC through the HeapAlloc impl: an overflow HRelease's the block and HAllocX's
// the next one on the process; erts_factory_undo rolls both back.
#[test]
fn a_halloc_factory_grows_on_the_process_and_undo_rolls_back() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = ProcessHeap::with_words(64);
    let before = heap.used_words();
    let mut factory = HeapFactory::proc_prealloc_init(&mut heap, 4);
    factory.produce_heap(2, 0);
    TermBuilder::new(&mut factory).new_binary_from_data(&[9; 100]);
    factory.produce_heap(200, 0);
    factory.erts_factory_undo();
    assert_eq!(heap.used_words(), before);
}
