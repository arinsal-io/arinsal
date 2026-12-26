//! Unit tests of `arinsal_term` garbage collection (`crates/term/src/gc.rs`, erl_gc.c), on the
//! runtime of the one VM image.

use arinsal_alloc::typed::ErtsAlcType;
use arinsal_term::raw::heap_frag::{ErlHeapFragment, iter};
use arinsal_term::raw::heap_words::heap_alloc;
use arinsal_term::{
    HeapAlloc, MoveRange, ProcessHeap, Term, TermBuilder, erts_next_heap_size, heap_sizes,
    offset_heap, offset_off_heap_head,
};
use similar_asserts::assert_eq;

/// Read one heap word.
fn load(address: usize) -> u64 {
    // SAFETY: every caller reads a word of a live heap block or of its copy.
    unsafe { (address as *const u64).read() }
}

/// `heap->htop - heap->heap` in words.
fn htop_index(heap: &ProcessHeap) -> usize {
    (heap.abi.htop as usize - heap.abi.heap as usize) / size_of::<u64>()
}

/// The old generation of erl_gc.c (minor_collection): `ERTS_HEAP_ALLOC(ERTS_ALC_T_OLD_HEAP)`
/// stored in `p->old_heap`, `p->old_htop` and `p->old_hend`.
fn init_old_heap(heap: &mut ProcessHeap, words: usize) {
    let base = heap_alloc(ErtsAlcType::OLD_HEAP, words);
    heap.abi.old_heap = base;
    heap.abi.old_htop = base;
    heap.abi.old_hend = base.wrapping_add(words);
}

#[test]
fn heap_offset_rebases_young_off_heap_links_and_keeps_old_tail() {
    use similar_asserts::assert_eq;

    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = ProcessHeap::with_words(64);
    let mut roots = [TermBuilder::new(&mut heap).binary(&[1; 100])];
    heap.collect(&mut roots, &mut [], 0);
    heap.collect(&mut roots, &mut [], 0);
    let old_bin = heap.abi.off_heap.first;
    assert!(old_bin >= heap.abi.old_heap as usize && old_bin < heap.abi.old_htop as usize);
    TermBuilder::new(&mut heap).binary(&[2; 100]);
    let first = heap.abi.off_heap.first;
    TermBuilder::new(&mut heap).binary(&[3; 100]);
    let second = heap.abi.off_heap.first;

    let words = htop_index(&heap);
    let old_start = heap.abi.heap as usize;
    let mut moved: Vec<u64> = (0..words).map(|ix| load(old_start + ix * 8)).collect();
    let range = MoveRange {
        old_start,
        old_end: old_start + words * size_of::<u64>(),
        new_start: moved.as_mut_ptr() as usize,
    };
    let rebase = |address: usize| range.new_start + (address - range.old_start);
    offset_heap(moved.as_mut_ptr(), words, range);
    let mut head = second;
    offset_off_heap_head(&mut head, range);

    assert_eq!(head, rebase(second));
    assert_eq!(load(head + 16) as usize, rebase(first));
    assert_eq!(load(rebase(first) + 16) as usize, old_bin);
    assert_eq!(load(old_bin + 16), 0);
}

#[test]
fn next_heap_size_matches_erts_table_bisection() {
    let sizes = heap_sizes();
    let mut probes: Vec<usize> = (1..5000).collect();
    for &size in sizes {
        probes.extend([size - 1, size, size + 1]);
    }
    probes.extend([usize::MAX / 2, 1 << 40]);
    for target in probes {
        let index = sizes.partition_point(|&size| size < target);
        let expected = sizes.get(index).copied();
        assert_eq!(
            // Past the table erts_next_heap_size ends the node.
            expected.map(|_| erts_next_heap_size(target, 0)),
            expected,
            "target {target}"
        );
        let expected_offset = if target < sizes[0] {
            Some(sizes[0])
        } else {
            index
                .checked_add(1)
                .and_then(|next| sizes.get(next).copied())
        };
        assert_eq!(
            expected_offset.map(|_| erts_next_heap_size(target, 1)),
            expected_offset,
            "offset target {target}"
        );
    }
}

#[test]
fn literal_area_scan_finds_raw_heap_references() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = ProcessHeap::with_words(16);
    let mut literals = ProcessHeap::with_words(16);
    assert!(heap.alloc(1).is_some());
    let literal = TermBuilder::new(&mut literals).tuple(&[Term::NIL]);
    assert!(heap.debug_write_heap_word(0, literal.word()));

    assert!(heap.has_heap_reference(|term| term == literal));
    assert!(!heap.has_heap_reference(|_| false));
}

#[test]
fn moving_a_message_fragment_chain_rebases_cross_fragment_terms() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut older = arinsal_term::message::NodeFragment::new_message_buffer(8);
    let inner = {
        let mut fragment = older.fragment_mut();
        TermBuilder::new(&mut fragment).binary(&[0x5a; 100])
    };
    let mut newer = arinsal_term::message::NodeFragment::new_message_buffer(8);
    let outer = {
        let mut fragment = newer.fragment_mut();
        TermBuilder::new(&mut fragment).tuple(&[inner])
    };
    older.prepend(newer);
    similar_asserts::assert_eq!(
        iter(older.header_address() as *mut ErlHeapFragment).count(),
        2
    );
    let expected = arinsal_term::to_owned(outer).unwrap();

    let mut heap = ProcessHeap::with_words(64);
    let mut refs = [outer];
    heap.move_message_heap(arinsal_term::message::MessageHeap::Node(older), &mut refs);

    similar_asserts::assert_eq!(heap.off_heap_count(), 1);
    similar_asserts::assert_eq!(arinsal_term::to_owned(refs[0]).unwrap(), expected);
}

#[test]
fn fragment_pressure_tracks_allocated_and_adopted_fragment_words() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = ProcessHeap::with_words(128);
    heap.gc_fragment(64);
    assert_eq!(heap.fragment_words(), 64);
    assert!(!heap.gc_desired());
    heap.gc_fragment(65);
    assert_eq!(heap.fragment_words(), 129);
    assert!(heap.gc_desired());

    let mut message_heap = arinsal_term::message::MessageHeapBlock::with_words(32);
    let _ = message_heap.alloc(7).unwrap();
    heap.link_message_buffer(message_heap.into_fragment());
    assert_eq!(heap.fragment_words(), 136);

    let mut dirty_shadow = heap.dirty_shadow_view();
    assert_eq!(htop_index(&dirty_shadow), htop_index(&heap));
    dirty_shadow.abi.htop = dirty_shadow.abi.heap.wrapping_add(htop_index(&heap) + 9);
    dirty_shadow.gc_fragment(5);
    heap.flush_dirty_shadow(&mut dirty_shadow);
    assert_eq!(heap.used_words(), 9);
    assert_eq!(heap.fragment_words(), 141);
}

#[test]
fn list_that_fits_the_heap_lands_entirely_on_it() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = ProcessHeap::with_words(64);
    TermBuilder::new(&mut heap).string_to_list("12345");
    assert_eq!(heap.fragment_words(), 0);
    assert_eq!(heap.used_words(), 10);
}

#[test]
fn adopted_message_fragment_exposes_only_the_words_below_its_heap_top() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    // The message heap block is not cleared; words above its heap top are not objects, so a
    // literal-area scan must not walk them (heap fragment `used_size`).
    let mut message_heap = arinsal_term::message::MessageHeapBlock::with_words(256);
    TermBuilder::new(&mut message_heap).tuple2(Term::NIL, Term::NIL);
    let mut heap = ProcessHeap::with_words(64);
    heap.link_message_buffer(message_heap.into_fragment());
    assert_eq!(heap.fragment_count(), 1);
    assert_eq!(heap.abi.mbuf.iter().next().unwrap().used_size(), 3);
    assert_eq!(heap.message_data_size(), 3);
}

#[test]
fn minor_collection_keeps_empty_off_heap_lists() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = ProcessHeap::with_words(128);
    init_old_heap(&mut heap, 128);

    heap.collect(&mut [], &mut [], 0);

    assert!(!heap.collection_is_major());
    similar_asserts::assert_eq!((heap.abi.off_heap.first, heap.abi.wrt_bins), (0, 0));
    similar_asserts::assert_eq!(heap.abi.off_heap.overhead, 0);
}

#[test]
fn minor_collection_returns_minus_one_when_the_old_heap_has_no_room() {
    // erl_gc.c:1483-1576 (minor_collection): no room in the old heap for the mature region,
    // or a full old binary vheap, returns -1 before anything is copied.
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = ProcessHeap::with_words(512);
    init_old_heap(&mut heap, 100);
    heap.abi.old_htop = heap.abi.old_heap.wrapping_add(25);
    heap.abi.high_water = heap.abi.heap.wrapping_add(80);
    let before = (heap.abi.heap, heap.abi.old_heap, heap.abi.gen_gcs);
    let gc_args = arinsal_term::GcArgs {
        live_hf_end: arinsal_term::raw::INVALID_HFRAG_PTR,
        ygen_usage: heap.young_gen_usage(),
        incoming_binaries: 0,
    };

    assert!(!heap.collection_is_major());
    assert!(heap.minor_collection(&mut [], 0, gc_args).is_none());
    assert_eq!((heap.abi.heap, heap.abi.old_heap, heap.abi.gen_gcs), before);

    heap.abi.old_htop = heap.abi.old_heap;
    heap.abi.bin_old_vheap = heap.abi.bin_old_vheap_sz;
    assert!(heap.minor_collection(&mut [], 0, gc_args).is_none());
    assert_eq!((heap.abi.heap, heap.abi.old_heap, heap.abi.gen_gcs), before);
}

/// The binaries of a term that is copied after the collection count as if they hung on the process
/// already (docs/runtime/ets-collect-first.md): 900 of 1000 words are more than three quarters, and
/// both virtual heaps grow by the golden ratio, as `sweep_off_heap` does it in OTP.
#[test]
fn incoming_binaries_size_the_virtual_heaps() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = ProcessHeap::with_words(512);
    heap.init_bin_vheap_size(1000);
    heap.abi.off_heap.overhead = 900;
    let gc_args = arinsal_term::GcArgs {
        live_hf_end: arinsal_term::raw::INVALID_HFRAG_PTR,
        ygen_usage: heap.young_gen_usage(),
        incoming_binaries: 900,
    };
    heap.major_collection(&mut [], 0, gc_args);
    assert_eq!(
        (
            heap.bin_vheap_used(),
            heap.bin_vheap_block_size(),
            heap.bin_old_vheap_block_size()
        ),
        (900, 1618, 1618)
    );
}
