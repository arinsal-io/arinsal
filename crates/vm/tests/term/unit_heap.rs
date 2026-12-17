//! Unit tests of `arinsal_term` process heaps and heap blocks (`crates/term/src/heap.rs`), on the
//! runtime of the one VM image.

use arinsal_difftest::RefErl;
use arinsal_term::raw::heap_words::heap_realloc;
use arinsal_term::{
    HeapAlloc, HeapFactory, ProcessHeap, Term, TermBuilder, VecHeap, pflags, to_owned,
};

/// Read one heap word.
fn load(word: *const u64) -> u64 {
    // SAFETY: every caller reads a word of the live young heap it allocated.
    unsafe { word.read() }
}

/// Write one heap word.
fn store(word: *mut u64, value: u64) {
    // SAFETY: every caller writes a word of the live young heap it allocated.
    unsafe { word.write(value) }
}

#[test]
fn typed_heap_constructors_match_erts_on_young_heap_and_fragments() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let otp = RefErl::start().expect("OTP 29.1.1 reference");
    let expected = otp
        .eval(
            "[{1,2},{1,2,3},{1,2,3,4},#{1=>11},#{1=>11,2=>22},#{1=>11,2=>22,3=>33},\
              [1|2],<<90:7>>,binary:decode_unsigned(<<1,0:64>>),1 bsl 64,-(1 bsl 64),[{1,2}]]",
        )
        .expect("reference constructor values");

    let mut heap = ProcessHeap::with_words(32);
    let [a, b, c, d, x, y, z] = [1, 2, 3, 4, 11, 22, 33].map(Term::make_small);
    assert!(heap.reserve_halloc(usize::MAX, 1).is_none());
    assert!(heap.reserve_native_halloc(1, usize::MAX).is_none());
    let tuple = heap
        .reserve_halloc(3, 2)
        .unwrap()
        .allocate()
        .tuple2_at(a, b);
    similar_asserts::assert_eq!(heap.used_words(), 3);

    let mut digits = [1, 0].into_iter();
    let terms = [
        tuple,
        heap.reserve_native_halloc(4, 2)
            .unwrap()
            .allocate()
            .tuple3_at(a, b, c),
        heap.halloc(5).tuple4_at(a, b, c, d),
        heap.halloc(6).map1_at(a, x),
        heap.halloc(8).map2_at(a, x, b, y),
        heap.halloc(10).map3_at([a, b, c], [x, y, z]),
        heap.halloc(2).cons_at(a, b),
        heap.halloc(3).write_heap_bitstring(&[0xda], 1, 7),
        heap.halloc(3)
            .make_pos_bignum_at(2, || digits.next().unwrap()),
        heap.halloc(3).pos_bignum_prefix_at(2, [0, 1]),
        heap.halloc(3).neg_bignum_prefix_at(2, [0, 1]),
        {
            let (tuple, cell) = heap.halloc(5).split_at(3);
            cell.cons_at(tuple.tuple2_at(a, b), Term::NIL)
        },
    ];
    assert!(heap.fragment_words() > 0);
    let list = TermBuilder::new(&mut heap).list_from_slice(&terms);
    similar_asserts::assert_eq!(to_owned(list).unwrap(), expected);
}

#[test]
fn clear_for_exit_releases_heap_storage_and_preserves_the_process_prefix() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    // Port of erts/emulator/beam/erl_process.c:13394 (delete_process) and
    // erl_gc.c:2101 (erts_deallocate_young_generation): heap ownership ends, while the
    // process prefix remains available to the post-exit scheduler path.
    let mut heap = ProcessHeap::with_words(64);
    *heap.abi.common.id.get_mut() = 0x1234;
    heap.abi.fcalls = 3882;
    heap.abi.i = arinsal_term::ErtsCodePtr::from_addr(0x1111);
    heap.abi.current = std::ptr::without_provenance::<arinsal_term::ErtsCodeMfa>(0x2222);
    heap.abi.flags = pflags::F_FORCE_GC;
    // SAFETY: the word is only stored and read back, never dereferenced.
    heap.abi.def_arg_reg[5] = unsafe { Term::from_raw_bits(4000) };
    heap.abi.exc.fvalue = Term::make_small(0x3333);
    heap.abi
        .state
        .set_nob(arinsal_term::PsFlg::from_bits(0x4444));
    heap.clear_for_exit();
    similar_asserts::assert_eq!(
        heap.abi
            .common
            .id
            .load(std::sync::atomic::Ordering::Relaxed),
        0x1234
    );
    similar_asserts::assert_eq!(heap.abi.fcalls, 3882);
    similar_asserts::assert_eq!(heap.abi.i, arinsal_term::ErtsCodePtr::from_addr(0x1111));
    similar_asserts::assert_eq!(
        heap.abi.current,
        std::ptr::without_provenance::<arinsal_term::ErtsCodeMfa>(0x2222)
    );
    similar_asserts::assert_eq!(heap.abi.flags, pflags::F_FORCE_GC);
    similar_asserts::assert_eq!(heap.abi.def_arg_reg[5].tagged_word(), 4000);
    similar_asserts::assert_eq!(heap.abi.exc.fvalue, Term::make_small(0x3333));
    similar_asserts::assert_eq!(
        heap.abi.state.read_nob(),
        arinsal_term::PsFlg::from_bits(0x4444)
    );
    assert!(heap.abi.heap.is_null());
    assert!(heap.abi.hend.is_null());
    similar_asserts::assert_eq!(heap.abi.heap_sz, 0);
    similar_asserts::assert_eq!(heap.abi.mbuf_sz, 0);
}

#[test]
fn clear_for_exit_frees_the_temporary_heap_fragment_of_an_abandoned_generation() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = ProcessHeap::with_words(64);
    heap.delay_collection(1);
    assert!(heap.has_abandoned_heap());
    heap.clear_for_exit();
    assert!(!heap.has_abandoned_heap());
    assert!(heap.abi.heap.is_null());
    assert!(heap.abi.mbuf.is_empty());
    assert!(!heap.has_flag(pflags::F_ABANDONED_HEAP_USE));
}

#[test]
fn positive_bignum_block_leaves_digits_for_incremental_fill() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = VecHeap::new();
    let mut block = TermBuilder::new(&mut heap).pos_bignum_block(3);
    let term = block.term_at(0);
    for digit in [11, 22, 33] {
        block.write_header(digit);
    }
    similar_asserts::assert_eq!(block.finish_at(0), term);
    similar_asserts::assert_eq!(
        arinsal_term::raw::with_bignum_digits(term, |digits, _| digits.to_vec()),
        Some(vec![11, 22, 33])
    );
}

#[test]
fn bignum_multiplication_can_read_the_same_operand_twice() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let otp = RefErl::start().expect("OTP 29.1.1 reference");
    let expected = otp
        .eval("X = (1 bsl 100) + 444, X * X")
        .expect("reference bignum square");
    let mut heap = VecHeap::new();
    let mut builder = TermBuilder::new(&mut heap);
    let operand = builder.int_from_i128((1i128 << 100) + 444);
    let product = builder.bignum_times(operand, operand).unwrap();
    similar_asserts::assert_eq!(to_owned(product).unwrap(), expected);
}

#[test]
fn temporary_factory_grows_and_keeps_prior_terms_stable() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = HeapFactory::tmp_init(
        std::ptr::null_mut(),
        0,
        arinsal_alloc::typed::ErtsAlcType::TMP,
    );
    let first = TermBuilder::new(&mut heap).tuple(&[Term::small(17).unwrap()]);
    let values = (0..400).map(|value| Term::small(value).unwrap());
    let list = TermBuilder::new(&mut heap).list_from_iter(values);

    let tuple_value = arinsal_term::raw::Tuple::try_from(first)
        .unwrap()
        .get(0)
        .unwrap();
    similar_asserts::assert_eq!(tuple_value, Term::small(17).unwrap());
    similar_asserts::assert_eq!(arinsal_term::term_sequence(list).unwrap().len(), 400);
}

#[test]
#[ignore = "timing: cargo nextest run --release -p arinsal_vm --test term heap_fragment_cycle_bench --run-ignored only --no-capture"]
fn heap_fragment_cycle_bench() {
    // Short timed rounds on scheduler 1: a scheduler blocked in one long job holds back thread
    // progress.
    let cycles: usize = std::env::var("FRAG_CYCLES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(200_000);
    let mut best = f64::MAX;
    for round in 0..5_u64 {
        let nanos = arinsal_vm::nif_test_support::run_on_scheduler(1, move || {
            let mut state = 0x2545_f491_4f6c_dd1d_u64 ^ round;
            let mut next = move || {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state
            };
            let mut heap = ProcessHeap::with_words(64);
            let started = std::time::Instant::now();
            for _ in 0..cycles {
                for _ in 0..26 {
                    std::hint::black_box(heap.heap_fragment(1 + (next() % 12) as usize));
                }
                // free_message_buffer(c_p->mbuf), as a collection does.
                drop(std::mem::take(&mut heap.abi.mbuf));
                heap.abi.mbuf_sz = 0;
            }
            started.elapsed().as_nanos() as f64 / (cycles as f64 * 26.0)
        });
        best = best.min(nanos);
    }
    eprintln!("heap fragment path: {best:.2} ns per alloc+free pair");
}

#[test]
fn hrelease_returns_the_tail_to_the_young_heap_or_the_newest_fragment() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = ProcessHeap::with_words(64);
    let block = heap.alloc_halloc(8);
    let endp = block.wrapping_add(8);
    heap.hrelease(endp, endp);
    similar_asserts::assert_eq!(heap.abi.htop, endp);
    heap.hrelease(endp, block.wrapping_add(3));
    similar_asserts::assert_eq!(heap.abi.htop, block.wrapping_add(3));

    // Larger than the young heap: `HAlloc` takes a heap fragment.
    let fragment = heap.alloc_halloc(200);
    similar_asserts::assert_eq!(heap.mbuf_size(), 200);
    heap.hrelease(fragment.wrapping_add(200), fragment.wrapping_add(5));
    similar_asserts::assert_eq!(heap.mbuf_size(), 5);
    similar_asserts::assert_eq!(heap.abi.htop, block.wrapping_add(3));
}

#[test]
fn vec_heap_reset_reuses_the_first_chunk_and_discards_overflow() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = VecHeap::with_initial_chunk_words(8);
    let first = heap.alloc(8).unwrap();
    heap.alloc(8).unwrap();
    similar_asserts::assert_eq!(heap.chunk_count(), 2);

    heap.reset(8);

    similar_asserts::assert_eq!(heap.chunk_count(), 1);
    similar_asserts::assert_eq!(heap.alloc(8).unwrap(), first);
}

#[test]
fn heap_realloc_preserves_words_and_can_shrink() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = ProcessHeap::with_words(64);
    assert!(heap.abi.old_heap.is_null());
    store(heap.abi.heap, 0x1111);
    store(heap.abi.heap.wrapping_add(3), 0x2222);
    store(heap.abi.heap.wrapping_add(60), 0x3333);
    // `ERTS_HEAP_REALLOC`, then the `p->heap`/`p->hend`/`p->heap_sz` updates of
    // erl_gc.c (resize_new_heap).
    let set_young_heap = |heap: &mut ProcessHeap, base: *mut u64, words: usize| {
        let used = heap.abi.htop as usize - heap.abi.heap as usize;
        heap.abi.heap = base;
        heap.abi.hend = base.wrapping_add(words);
        heap.abi.heap_sz = words;
        heap.abi.htop = base.wrapping_byte_add(used);
    };
    let grown = heap_realloc(heap.abi.heap, 128);
    set_young_heap(&mut heap, grown, 128);
    similar_asserts::assert_eq!(heap.capacity_words(), 128);
    similar_asserts::assert_eq!(load(grown), 0x1111);
    similar_asserts::assert_eq!(load(grown.wrapping_add(3)), 0x2222);
    similar_asserts::assert_eq!(load(grown.wrapping_add(60)), 0x3333);
    let shrunk = heap_realloc(heap.abi.heap, 32);
    set_young_heap(&mut heap, shrunk, 32);
    similar_asserts::assert_eq!(heap.capacity_words(), 32);
    similar_asserts::assert_eq!(load(shrunk), 0x1111);
    similar_asserts::assert_eq!(load(shrunk.wrapping_add(3)), 0x2222);
}

#[test]
fn heap_fragment_reuses_hallocx_extra_words() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = ProcessHeap::with_words(1);
    let first = heap.heap_fragment_with_extra(2, 200);
    let second = heap.heap_fragment_with_extra(3, 200);

    similar_asserts::assert_eq!(
        second as usize,
        first as usize + 2 * std::mem::size_of::<u64>()
    );
    similar_asserts::assert_eq!(heap.mbuf_size(), 5);
    let released_to = second as usize + std::mem::size_of::<u64>();
    let end = (second as usize + 3 * std::mem::size_of::<u64>()) as *mut u64;
    heap.hrelease(end, released_to as *mut u64);
    similar_asserts::assert_eq!(heap.mbuf_size(), 3);
    similar_asserts::assert_eq!(heap.heap_fragment_with_extra(1, 200) as usize, released_to);
}
