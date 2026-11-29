//! `ErtsHeapFactory` of a process (`FACTORY_HALLOC`): prealloc init, park/open, close, undo.

#[path = "../src/test_support.rs"]
mod test_support;

use arinsal_term::{
    HeapAlloc, HeapFactory, HeapReservation, ProcessHeap, Term, cons_at, tuple2_at,
};
use similar_asserts::assert_eq;

fn fill(block: &mut arinsal_term::HeapReservation<'_, ProcessHeap>, words: usize) {
    let cur = block.cursor();
    block.set_cursor(cur.wrapping_add(words));
}

#[path = "support/mod.rs"]
mod support;

#[test]
fn close_releases_the_unused_tail() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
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
    arinsal_alloc::typed::configure(1, 0).unwrap();
    let mut heap = ProcessHeap::with_words(8);
    let mut reservation = HeapReservation::new(&mut heap, 100);
    let first = reservation.alloc_halloc(4);
    let tuple = tuple2_at(first, Term::NIL, Term::NIL);
    reservation.release(first.wrapping_add(4), first.wrapping_add(3));
    let second = reservation.alloc_halloc(2);
    assert_eq!(second, first.wrapping_add(3));
    cons_at(second, tuple, Term::NIL);
    drop(reservation);
    assert_eq!(heap.fragment_words(), 5);
}

#[test]
fn parked_block_keeps_its_cursor_between_slices() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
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
    arinsal_alloc::typed::configure(1, 0).unwrap();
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
    arinsal_alloc::typed::configure(1, 0).unwrap();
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
