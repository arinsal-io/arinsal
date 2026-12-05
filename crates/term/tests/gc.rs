#[path = "../src/test_support.rs"]
mod test_support;

use arinsal_term::MagicBin;
use arinsal_term::raw::bitstring_br_val;
use arinsal_term::{
    ExportEntry, FunEntry, HeapAlloc, Node, ProcessHeap, S_REDZONE, S_RESERVED, Term, TermBuilder,
    VecHeap, binary_owner, copy_term, exact_eq, global_atoms, make_hash2, size_object, to_owned,
    writable_bytes_mut, writable_capacity, writable_extend_private,
};
use similar_asserts::assert_eq;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

struct DropCounter(Arc<AtomicUsize>);
arinsal_term::magic_payload!(DropCounter => destroy_drop_counter);
impl Drop for DropCounter {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[path = "support/mod.rs"]
mod support;

#[test]
fn process_heap_allocator_leaves_the_native_stack_redzone() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let reserve = S_REDZONE;
    let words = reserve + 16;
    let mut heap = ProcessHeap::with_words(words);
    assert_eq!(S_REDZONE, 3);
    assert_eq!(S_RESERVED, 4);
    assert_eq!(heap.heap_limit_words(), words - reserve);
    assert!(heap.alloc(words - reserve).is_some());
    assert!(heap.alloc(1).is_none());
}

#[test]
fn halloc_reserves_the_stack_redzone_before_using_a_fragment() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let words = S_REDZONE + 16;
    let mut heap = ProcessHeap::with_words(words);
    assert_eq!(heap.halloc_words_left(), Some(16));
    let _ = heap.alloc_halloc(16);
    assert_eq!(heap.halloc_words_left(), Some(0));
    assert_eq!(heap.mbuf_size(), 0);
    let _ = heap.alloc_halloc(1);
    assert_eq!(heap.mbuf_size(), 1);
    assert_eq!(heap.fragment_count(), 1);
}

#[test]
fn hrelease_shrinks_and_reuses_the_current_heap_fragment() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let mut heap = ProcessHeap::with_words(16);
    let block = heap.heap_fragment(16);
    HeapAlloc::release(&mut heap, block.wrapping_add(16), block.wrapping_add(4));
    assert_eq!(heap.mbuf_size(), 4);
    assert_eq!(heap.fragment_count(), 1);

    let reused = heap.heap_fragment(12);
    assert_eq!(reused, block.wrapping_add(4));
    assert_eq!(heap.mbuf_size(), 16);
    assert_eq!(heap.fragment_count(), 1);
}

#[test]
fn adopted_message_keeps_term_and_off_heap_owner_through_gc() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let mut source = VecHeap::new();
    let binary = TermBuilder::new(&mut source).binary(&[0x5a; 100]).unwrap();
    let list = TermBuilder::new(&mut source).cons(Term::small(7).unwrap(), Term::NIL);
    let message = TermBuilder::new(&mut source)
        .tuple(&[binary, list])
        .unwrap();
    let expected = to_owned(message).unwrap();
    let mut envelope = arinsal_term::message::MessageHeapBlock::with_words(size_object(message));
    let copied = copy_term(message, &mut envelope).unwrap();
    let mut receiver = ProcessHeap::new();
    receiver.link_message_buffer(envelope.into_fragment());
    drop(source);
    assert_eq!(receiver.off_heap_count(), 1);
    let mut roots = [copied];
    receiver.collect(&mut roots, &mut [], 0);
    assert_eq!(receiver.off_heap_count(), 1);
    assert_eq!(to_owned(roots[0]).unwrap(), expected);
}

/// A node value without host structures.
struct NoHost;

impl arinsal_term::message::SignalHost for NoHost {
    unsafe fn take_host(_: usize, _: std::ptr::NonNull<u8>) -> Self {
        unreachable!("these nodes are never host-overlaid")
    }
}

type QueuedNode = arinsal_term::message::OwnedSignal<NoHost>;

/// Link `node` as the only message of the inner queue of `heap` (`sig_qs.first`), on-heap
/// message queue (`FS_ON_HEAP_MSGQ`). The caller keeps owning the node.
fn queue_one_message(heap: &mut ProcessHeap, node: &QueuedNode) {
    heap.abi.sig_qs.first = node.raw_header().as_ptr() as usize;
    heap.abi.sig_qs.flags = arinsal_term::ErtsSignalPrivQueues::FS_ON_HEAP_MSGQ;
}

#[test]
fn gc_leaves_a_combined_message_in_its_node_fragment() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let payload = vec![0x5a; 100];
    let mut node = QueuedNode::new_message(
        arinsal_term::message::MessageWords {
            data: Some(arinsal_term::message::MessageData::combined()),
            term: Term::NIL,
            token: Term::NIL,
        },
        32,
    );
    let message = {
        let mut fragment = node.heap_fragment().unwrap();
        let binary = TermBuilder::new(&mut fragment).binary(&payload).unwrap();
        TermBuilder::new(&mut fragment).tuple(&[binary]).unwrap()
    };
    node.message_words_mut().term = message;
    let expected = to_owned(message).unwrap();

    // erl_proc_sig_queue.c move_msg_to_heap leaves combined messages as they are, and
    // erl_gc.c setup_rootset does not root a message whose data is attached.
    let mut receiver = ProcessHeap::with_words(256);
    queue_one_message(&mut receiver, &node);
    receiver.collect(&mut [], &mut [], 0);
    let words = node.message_words();
    assert!(words.combined());
    assert_eq!(words.term, message);
    assert_eq!(receiver.off_heap_count(), 0);
    assert_eq!(to_owned(words.term).unwrap(), expected);
    receiver.abi.sig_qs.first = 0;
}

#[test]
fn gc_moves_a_heap_frag_message_onto_the_heap_and_roots_it() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let mut message_heap = arinsal_term::message::MessageHeapBlock::with_words(128);
    let payload = vec![0x5a; 100];
    let binary = TermBuilder::new(&mut message_heap)
        .binary(&payload)
        .unwrap();
    let message = TermBuilder::new(&mut message_heap)
        .tuple(&[binary])
        .unwrap();
    let expected = to_owned(message).unwrap();
    let node = QueuedNode::new_message(
        arinsal_term::message::MessageWords {
            data: Some(arinsal_term::message::MessageData::heap_frag(
                message_heap.into_fragment(),
            )),
            term: message,
            token: Term::NIL,
        },
        0,
    );

    let mut receiver = ProcessHeap::with_words(256);
    queue_one_message(&mut receiver, &node);
    receiver.collect(&mut [], &mut [], 0);
    let moved = node.message_words().term;
    assert!(node.message_words().data.is_none());
    assert!(receiver.owns_term(moved));
    assert_eq!(receiver.off_heap_count(), 1);
    assert_eq!(to_owned(moved).unwrap(), expected);

    // The message is now on the heap: the queue roots it through the next collections.
    receiver.collect(&mut [], &mut [], 0);
    receiver.collect(&mut [], &mut [], 512);
    let rooted = node.message_words().term;
    assert_eq!(receiver.off_heap_count(), 1);
    assert!(receiver.owns_term(rooted));
    assert_eq!(to_owned(rooted).unwrap(), expected);
    receiver.abi.sig_qs.first = 0;
}

#[test]
fn magic_reference_survives_copy_and_gc_then_releases() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let count = Arc::new(AtomicUsize::new(0));
    let owner = MagicBin::new(DropCounter(count.clone()));
    let mut source = VecHeap::new();
    let term = TermBuilder::new(&mut source).magic_ref(owner.clone());
    let ordinary =
        TermBuilder::new(&mut source).local_ref([owner.id() as u32, (owner.id() >> 32) as u32, 0]);
    assert!(!exact_eq(term, ordinary));
    let mut heap = ProcessHeap::with_words(128);
    let mut roots = [copy_term(term, &mut heap).unwrap()];
    drop(owner);
    drop(source);
    heap.collect(&mut roots, &mut [], 0);
    // SAFETY: the root and its copied owner remain live on this process heap.
    assert!(unsafe { roots[0].magic_ref() }.is_some());
    assert_eq!(count.load(Ordering::SeqCst), 0);
    heap.collect(&mut [], &mut [], 0);
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[test]
fn magic_reference_is_freed_with_its_last_reference() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let count = Arc::new(AtomicUsize::new(0));
    let mut heap = ProcessHeap::with_words(1 << 16);
    let mut ids = Vec::new();
    for _ in 0..10_000 {
        let owner = MagicBin::new(DropCounter(count.clone()));
        ids.push(owner.id());
        let term = TermBuilder::new(&mut heap).magic_ref(owner);
        assert!(term.is_magic_ref());
    }
    assert_eq!(count.load(Ordering::SeqCst), 0);
    heap.collect(&mut [], &mut [], 0);
    heap.collect(&mut [], &mut [], 0);
    assert_eq!(count.load(Ordering::SeqCst), 10_000);
}

#[test]
fn magic_reference_stays_alive_while_any_heap_holds_it() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let count = Arc::new(AtomicUsize::new(0));
    let owner = MagicBin::new(DropCounter(count.clone()));
    let id = owner.id();
    let mut source = VecHeap::new();
    let term = TermBuilder::new(&mut source).magic_ref(owner.clone());
    let mut heap = ProcessHeap::with_words(128);
    let mut roots = [copy_term(term, &mut heap).unwrap()];
    drop(owner);
    drop(source);
    assert_eq!(count.load(Ordering::SeqCst), 0);
    heap.collect(&mut roots, &mut [], 0);
    // SAFETY: the root and its copied owner remain live on this process heap.
    assert_eq!(unsafe { roots[0].magic_ref() }.unwrap().id(), id);
    heap.collect(&mut [], &mut [], 0);
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[test]
fn collections_with_many_live_magic_references_stay_linear() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    // A mailbox of messages carrying sockets keeps thousands of magic references live; each
    // collection used to search the owner list once per live reference.
    let count = Arc::new(AtomicUsize::new(0));
    let mut heap = ProcessHeap::with_words(1 << 18);
    let mut list = Term::NIL;
    let mut ids = Vec::new();
    for _ in 0..40_000 {
        let owner = MagicBin::new(DropCounter(count.clone()));
        ids.push(owner.id());
        let magic = TermBuilder::new(&mut heap).magic_ref(owner);
        list = TermBuilder::new(&mut heap).cons(magic, list);
    }
    let started = std::time::Instant::now();
    let mut roots = [list];
    for _ in 0..4 {
        heap.collect(&mut roots, &mut [], 0);
    }
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "collecting {} live magic references took {:?}",
        ids.len(),
        started.elapsed()
    );
    assert_eq!(count.load(Ordering::SeqCst), 0);
    heap.request_full_sweep();
    heap.collect(&mut [], &mut [], 0);
    assert_eq!(count.load(Ordering::SeqCst), 40_000);
}

struct ExternalPayload {
    bytes: Box<[u8]>,
    _counter: DropCounter,
}
arinsal_term::magic_payload!(ExternalPayload => destroy_external_payload);
// Port of erts/emulator/beam/erl_nif.c (enif_make_resource_binary) and erl_bits.c
// (erts_wrap_refc_bitstring), OTP-29.1.1: the BinRef names the magic Binary itself, whose
// count keeps the resource's bytes alive through a copy and a collection.
#[test]
fn resource_binary_keeps_magic_binary_through_copy_and_gc() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let count = Arc::new(AtomicUsize::new(0));
    let owner = MagicBin::new(ExternalPayload {
        bytes: vec![1, 2, 3].into_boxed_slice(),
        _counter: DropCounter(count.clone()),
    });
    let bytes = owner
        .downcast_ref::<ExternalPayload>()
        .unwrap()
        .bytes
        .as_ptr();
    let mut source = VecHeap::new();
    let term = TermBuilder::new(&mut source).wrap_refc_bitstring(
        MagicBin::into_binary_ref(owner.clone()),
        bytes,
        0,
        3 * 8,
    );
    assert!(std::ptr::eq(
        arinsal_term::bitstring_magic_binary(term).unwrap(),
        MagicBin::as_ptr(&owner)
    ));
    let mut heap = ProcessHeap::with_words(128);
    let mut roots = [copy_term(term, &mut heap).unwrap()];
    drop(owner);
    drop(source);
    heap.collect(&mut roots, &mut [], 0);
    // SAFETY: collection retained the external owner for the live root.
    let view = unsafe { roots[0].binary_ref() }.unwrap();
    let start = view.start_bit() / 8;
    assert_eq!(view.bit_len(), 24);
    assert_eq!(&view.bytes()[start..start + 3], &[1, 2, 3]);
    assert_eq!(count.load(Ordering::SeqCst), 0);
    heap.collect(&mut [], &mut [], 0);
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[test]
fn deep_list_is_iterative() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let count = if cfg!(miri) { 100 } else { 1_000_000 };
    let mut heap = ProcessHeap::with_words(count * 2 + 128);
    let mut root = Term::NIL;
    for i in 0..count {
        root = TermBuilder::new(&mut heap).cons(Term::small((i % 17) as i64).unwrap(), root);
    }
    let mut roots = [root];
    heap.collect(&mut roots, &mut [], 64);
    let mut cursor = roots[0];
    let mut seen = 0;
    // SAFETY: The collected heap remains live and stable during traversal.
    while let Some((_, tail)) = unsafe { cursor.cons_ref() } {
        seen += 1;
        cursor = tail;
    }
    assert_eq!(seen, count);
    assert_eq!(cursor, Term::NIL);
}

#[test]
fn sharing_and_stack_roots_survive() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let mut heap = ProcessHeap::with_words(256);
    let child = TermBuilder::new(&mut heap).cons(Term::small(42).unwrap(), Term::NIL);
    let parent = TermBuilder::new(&mut heap).tuple(&[child, child]).unwrap();
    assert!(heap.reserve_stack(1));
    assert!(heap.stack_set(0, parent));
    let mut roots = [parent];
    heap.collect(&mut roots, &mut [], 32);
    // SAFETY: The collected heap remains live and stable during inspection.
    let tuple = unsafe { roots[0].tuple_ref() }.unwrap();
    assert_eq!(tuple.get(0), tuple.get(1));
    assert_eq!(heap.stack_get(0), Some(roots[0]));
}

#[test]
fn dead_off_heap_binary_is_released() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let mut heap = ProcessHeap::with_words(256);
    let _binary = TermBuilder::new(&mut heap).binary(&[7; 100]).unwrap();
    assert_eq!(heap.off_heap_count(), 1);
    heap.collect(&mut [], &mut [], 1);
    assert_eq!(heap.off_heap_count(), 0);
}

#[test]
fn reachable_fragment_is_merged() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let mut heap = ProcessHeap::with_words(64);
    let pointer = heap.gc_fragment(2);
    // SAFETY: The fragment reserves exactly two initialized cons words and stays live until GC.
    let fragment_term = unsafe {
        *pointer = Term::small(7).unwrap().raw_bits();
        *pointer.add(1) = Term::NIL.raw_bits();
        std::mem::transmute::<u64, Term>((pointer as u64) | 1)
    };
    let mut roots = [fragment_term];
    heap.collect(&mut roots, &mut [], 0);
    // SAFETY: The collected heap retains the rewritten cons cell.
    let (head, tail) = unsafe { roots[0].cons_ref() }.unwrap();
    assert_eq!(head.as_small(), Some(7));
    assert_eq!(tail, Term::NIL);
}

#[test]
fn heap_fragment_is_merged() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let mut heap = ProcessHeap::with_words(64);
    let pointer = heap.heap_fragment(2);
    // SAFETY: the stored fragment reserves two initialized cons words.
    let fragment_term = unsafe {
        *pointer = Term::small(11).unwrap().raw_bits();
        *pointer.add(1) = Term::NIL.raw_bits();
        std::mem::transmute::<u64, Term>((pointer as u64) | 1)
    };
    let mut roots = [fragment_term];
    heap.collect(&mut roots, &mut [], 0);
    // SAFETY: collection moved the cell into the new stable process heap.
    let head = unsafe { roots[0].cons_ref() }.unwrap().0;
    assert_eq!(head.as_small(), Some(11));
}

#[test]
fn heap_alloc_fills_the_newest_fragment_before_adding_one() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    // erts_heap_alloc (utils.c:135): HAlloc fragments are exact-size, and a request goes
    // to the newest fragment while it has room, as a delayed-GC heap joining mbuf does.
    let mut heap = ProcessHeap::with_words(64);
    heap.heap_fragment(3);
    heap.heap_fragment(2);
    assert_eq!(heap.fragment_count(), 2);
    heap.delay_collection(8);
    heap.delay_collection(8);
    let fragments = heap.fragment_count();
    heap.heap_fragment(1);
    assert_eq!(heap.fragment_count(), fragments);
    assert_eq!(heap.fragment_words(), 6);
}

#[test]
fn collection_moves_fragment_terms_and_keeps_the_global_empty_tuple() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let empty = arinsal_term::global_empty_tuple();
    let mut heap = ProcessHeap::with_words(64);
    let pointer = heap.heap_fragment(3);
    // SAFETY: the fragment reserves the three words of a 2-tuple.
    let tuple = unsafe {
        *pointer = 2 << 6;
        *pointer.add(1) = empty.raw_bits();
        *pointer.add(2) = Term::small(7).unwrap().raw_bits();
        std::mem::transmute::<u64, Term>((pointer as u64) | 2)
    };
    let mut roots = [tuple, empty];
    heap.collect(&mut roots, &mut [], 0);
    assert_eq!(heap.fragment_count(), 0);
    assert!(heap.owns_term(roots[0]));
    assert_eq!(roots[1], empty);
    // SAFETY: the tuple now lives in the collected heap.
    let elements = unsafe { roots[0].tuple_ref() }.unwrap();
    assert_eq!(elements.get(0), Some(empty));
    assert_eq!(elements.get(1).unwrap().as_small(), Some(7));
}

#[test]
fn sparse_heap_shrinks_after_full_collection() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let mut heap = ProcessHeap::with_words(10_000);
    let mut roots = [TermBuilder::new(&mut heap)
        .tuple(&[Term::small(1).unwrap()])
        .unwrap()];
    heap.collect(&mut roots, &mut [], 0);
    assert!(heap.capacity_words() < 10_000);
    // SAFETY: the tuple is still live in the shrunken heap.
    let element = unsafe { roots[0].tuple_ref() }.unwrap().get(0).unwrap();
    assert_eq!(element.as_small(), Some(1));
}

#[test]
fn random_shared_graphs_survive_repeated_collections() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let mut heap = ProcessHeap::with_words(2048);
    let mut roots = [Term::NIL; 16];
    let mut seed = 0x1234_5678_u64;
    for step in 0..if cfg!(miri) { 100 } else { 1000 } {
        if heap.free_words() < 64 {
            heap.collect(&mut roots, &mut [], 64);
        }
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let source = roots[(seed as usize) % roots.len()];
        let next = if step % 2 == 0 {
            TermBuilder::new(&mut heap).cons(source, source)
        } else {
            TermBuilder::new(&mut heap)
                .tuple(&[source, source])
                .unwrap()
        };
        roots[(seed as usize / 3) % roots.len()] = next;
        if step % 100 == 99 {
            heap.collect(&mut roots, &mut [], 64);
        }
    }
    for root in roots {
        // SAFETY: All roots point into the live, stable heap.
        if let Some(tuple) = unsafe { root.tuple_ref() } {
            assert_eq!(tuple.get(0), tuple.get(1));
        }
        // SAFETY: All roots point into the live, stable heap.
        if let Some((head, tail)) = unsafe { root.cons_ref() } {
            assert_eq!(head, tail);
        }
    }
}

#[test]
fn hamt_sizes_survive_repeated_collections() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let sizes: &[usize] = if cfg!(miri) {
        &[33, 48]
    } else {
        &[33, 48, 64, 257, 1_000, 5_000]
    };
    for &size in sizes {
        let mut heap = ProcessHeap::with_words(size * 8 + 256);
        let pairs = (0..size)
            .map(|i| {
                (
                    Term::small(i as i64).unwrap(),
                    Term::small((i * 7) as i64).unwrap(),
                )
            })
            .collect::<Vec<_>>();
        let map = TermBuilder::new(&mut heap)
            .flatmap_from_pairs(&pairs)
            .unwrap();
        assert!(map.is_hashmap());
        let expected = to_owned(map).unwrap();
        let hash = make_hash2(map);
        let words = size_object(map);
        let mut roots = [map];
        for _ in 0..if cfg!(miri) { 2 } else { 8 } {
            heap.collect(&mut roots, &mut [], 0);
            assert_eq!(to_owned(roots[0]).unwrap(), expected);
            assert_eq!(make_hash2(roots[0]), hash);
            assert_eq!(size_object(roots[0]), words);
        }
    }
}

#[test]
fn writable_append_survives_collections_and_releases_dead_owners() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let mut heap = ProcessHeap::with_words(256);
    let mut roots = [TermBuilder::new(&mut heap)
        .writable_binary(&[], 0, 1_048_576)
        .unwrap()];
    let capacity = writable_capacity(roots[0]).unwrap();
    for block in 0..if cfg!(miri) { 4 } else { 64 } {
        let block_size = if cfg!(miri) { 256 } else { 16_384 };
        let end = (block + 1) * block_size;
        assert!(writable_extend_private(roots[0], end * 8).unwrap());
        // SAFETY: this process owns the active writer and no view is retained.
        unsafe { writable_bytes_mut(roots[0]) }.unwrap()[block * block_size..end].fill(block as u8);
        heap.collect(&mut roots, &mut [], 0);
        assert_eq!(writable_capacity(roots[0]), Some(capacity));
    }
    // SAFETY: the collected heap retains the writable owner and no append runs.
    let view = unsafe { roots[0].binary_ref() }.unwrap();
    let block_size = if cfg!(miri) { 256 } else { 16_384 };
    assert_eq!(
        view.bit_len(),
        (if cfg!(miri) { 4 } else { 64 }) * block_size * 8
    );
    for (block, chunk) in view.bytes().chunks(block_size).enumerate() {
        assert!(chunk.iter().all(|&byte| byte == block as u8));
    }
    for _ in 0..3 {
        let _dead = TermBuilder::new(&mut heap)
            .writable_binary(&[1; 100], 800, 4_096)
            .unwrap();
    }
    assert_eq!(heap.off_heap_count(), 4);
    heap.collect(&mut roots, &mut [], 0);
    assert_eq!(heap.off_heap_count(), 1);
}

#[test]
fn external_things_move_their_node_reference_through_collections() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let mut heap = ProcessHeap::with_words(256);
    let module = global_atoms().intern("gc_external_node_module").unwrap();
    let node = Node::new(module, 1);
    let mut roots = [
        TermBuilder::new(&mut heap).external_pid(node.clone(), 1, 0),
        TermBuilder::new(&mut heap).external_port(node.clone(), 7),
        TermBuilder::new(&mut heap)
            .external_ref(node.clone(), &[1, 2, 3])
            .unwrap(),
    ];
    // A dead one among live ones.
    let _dead = TermBuilder::new(&mut heap).external_pid(node.clone(), 2, 0);
    assert_eq!(node.refc(), 5);
    heap.collect(&mut roots, &mut [], 0);
    assert_eq!(node.refc(), 4);
    heap.collect(&mut roots, &mut [], 0);
    heap.set_fullsweep_after(0);
    heap.collect(&mut roots, &mut [], 0);
    assert_eq!(node.refc(), 4);
    drop(heap);
    assert_eq!(node.refc(), 1);
}

#[test]
fn live_binary_keeps_one_reference_per_binref_through_collections() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let mut heap = ProcessHeap::with_words(256);
    let binary = TermBuilder::new(&mut heap).binary(&[7; 100]).unwrap();
    let Some(token) = binary_owner(binary) else {
        panic!("a 100 byte binary is reference counted");
    };
    // The BinRef and the token.
    assert_eq!(token.ref_count(), Some(2));
    let mut roots = [binary];
    heap.collect(&mut roots, &mut [], 0);
    assert_eq!(token.ref_count(), Some(2));
    heap.collect(&mut roots, &mut [], 0);
    heap.set_fullsweep_after(0);
    heap.collect(&mut roots, &mut [], 0);
    assert_eq!(token.ref_count(), Some(2));
    assert_eq!(heap.off_heap_count(), 1);
    heap.collect(&mut [], &mut [], 0);
    assert_eq!(token.ref_count(), Some(1));
}

#[test]
fn br_val_names_the_binary_without_taking_a_count() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let mut heap = ProcessHeap::with_words(256);
    let binary = TermBuilder::new(&mut heap).binary(&[7; 100]).unwrap();
    let small = TermBuilder::new(&mut heap).binary(&[7; 8]).unwrap();
    let br_val = bitstring_br_val(binary).expect("a 100 byte binary is reference counted");
    let Some(owner) = binary_owner(binary) else {
        panic!("a 100 byte binary is reference counted");
    };
    assert_eq!(br_val.as_ptr().cast_const(), owner.header_ptr());
    let _again = bitstring_br_val(binary);
    // The BinRef and `owner`: reading `br->val` added none.
    assert_eq!(owner.ref_count(), Some(2));
    // A heap bitstring has no `br`.
    assert_eq!(bitstring_br_val(small), None);
    assert_eq!(bitstring_br_val(Term::NIL), None);
}

#[test]
fn heaps_do_not_count_fun_or_export_entries() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let mut heap = ProcessHeap::with_words(256);
    let module = global_atoms().intern("gc_owner_module").unwrap();
    let function = global_atoms().intern("gc_owner_function").unwrap();
    let node = Node::new(module, 1);
    let fun = Arc::new(FunEntry {
        dispatch_target: Default::default(),
        pend_purge_address: Default::default(),
        module,
        arity: 0,
        uniq: [1; 16],
        index: 1,
        old_index: 1,
        old_uniq: 1,
        pid: Term::pid(1, 0).unwrap(),
        dispatch: Default::default(),
        dispatch_epoch: Default::default(),
    });
    let export = Arc::new(ExportEntry::new(module, function, 0));
    let _identity = TermBuilder::new(&mut heap).external_pid(node.clone(), 1, 0);
    let _fun = TermBuilder::new(&mut heap).local_fun(&fun, &[]).unwrap();
    let _export = TermBuilder::new(&mut heap).export_fun(export.clone());
    let fun_owners = Arc::strong_count(&fun);
    let export_owners = Arc::strong_count(&export);
    let binary = TermBuilder::new(&mut heap).binary(&[9; 100]).unwrap();
    let Some(binary_owner) = binary_owner(binary) else {
        panic!("a 100 byte binary is reference counted");
    };
    assert_eq!(binary_owner.ref_count(), Some(2));
    heap.collect(&mut [], &mut [], 0);
    assert_eq!(binary_owner.ref_count(), Some(1));
    assert_eq!(heap.off_heap_count(), 0);
    assert_eq!(node.refc(), 1);
    assert_eq!(Arc::strong_count(&fun), fun_owners);
    assert_eq!(Arc::strong_count(&export), export_owners);
}

#[test]
fn fun_entries_survive_heap_owner_drop_and_collection() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let mut heap = ProcessHeap::with_words(256);
    let module = global_atoms().intern("gc_permanent_fun_module").unwrap();
    let function = global_atoms().intern("gc_permanent_fun_function").unwrap();
    let local = {
        let entry = Arc::new(FunEntry {
            dispatch_target: Default::default(),
            pend_purge_address: Default::default(),
            module,
            arity: 0,
            uniq: [2; 16],
            index: 2,
            old_index: 2,
            old_uniq: 2,
            pid: Term::pid(2, 0).unwrap(),
            dispatch: Default::default(),
            dispatch_epoch: Default::default(),
        });
        TermBuilder::new(&mut heap).local_fun(&entry, &[]).unwrap()
    };
    let export = {
        let entry = Arc::new(ExportEntry::new(module, function, 0));
        TermBuilder::new(&mut heap).export_fun(entry)
    };
    let mut roots = [local, export];
    heap.set_fullsweep_after(0);
    heap.collect(&mut roots, &mut [], 0);
    heap.collect(&mut roots, &mut [], 0);
    assert!(matches!(
        to_owned(roots[0]).unwrap(),
        arinsal_etf::OwnedTerm::Fun { ref module, .. } if module == "gc_permanent_fun_module"
    ));
    assert!(matches!(
        to_owned(roots[1]).unwrap(),
        arinsal_etf::OwnedTerm::Export { ref function, .. } if function == "gc_permanent_fun_function"
    ));
}

#[test]
fn sub_binary_of_writable_owner_shares_the_binref_and_owner_is_released() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let mut heap = ProcessHeap::with_words(256);
    let writable = TermBuilder::new(&mut heap)
        .writable_binary(&[5; 100], 800, 1_024)
        .unwrap();
    let Some(witness) = binary_owner(writable) else {
        panic!("a writable binary is owned by an erts Binary");
    };
    let sub = TermBuilder::new(&mut heap)
        .sub_binary(writable, 8, 400)
        .unwrap();
    let mut roots = [writable, sub];
    heap.collect(&mut roots, &mut [], 0);
    let binary_info = heap.off_heap_binary_info();
    assert_eq!(binary_info.len(), 1);
    assert!(binary_info.iter().all(|entry| entry.2 == 2));
    assert_eq!(witness.ref_count(), Some(2));
    heap.collect(&mut [], &mut [], 0);
    assert_eq!(witness.ref_count(), Some(1));
    assert_eq!(heap.off_heap_count(), 0);
}

#[test]
fn stack_skips_return_addresses_and_catch_markers() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let mut heap = ProcessHeap::with_words(128);
    assert!(heap.reserve_stack(2));
    // SAFETY: a raw aligned code address is a stack word, never dereferenced here.
    let code = unsafe { std::mem::transmute::<u64, Term>(0x1000) };
    assert!(heap.stack_set(0, code));
    assert!(heap.stack_set(1, Term::catch(42)));
    heap.collect(&mut [], &mut [], 0);
    assert_eq!(heap.stack_get(0), Some(code));
    assert_eq!(heap.stack_get(1), Some(Term::catch(42)));
}

#[test]
#[ignore = "release-mode throughput measurement"]
fn gc_throughput() {
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    arinsal_term::erts_system_monitor_long_gc.store(1, Ordering::Relaxed);
    fn measure(label: &str, mut heap: ProcessHeap, root: Term) {
        heap.set_fullsweep_after(0);
        let mut roots = [root];
        let live_bytes = heap.used_words() * 8;
        let mut nanos = 0_u64;
        let mut copied = 0_u64;
        for _ in 0..5 {
            let stats = heap.collect(&mut roots, &mut [], 0);
            nanos += stats.nanoseconds;
            copied += stats.words_copied;
        }
        let mbps = (copied as f64 * 8.0 / 1_000_000.0) / (nanos as f64 / 1e9);
        println!("{label}: {live_bytes} live bytes, {mbps:.1} MB/s fullsweep copy");
    }

    let mut list_heap = ProcessHeap::with_words(2_000_128);
    let mut list = Term::NIL;
    for i in 0..1_000_000 {
        list = TermBuilder::new(&mut list_heap).cons(Term::small(i).unwrap(), list);
    }
    measure("list", list_heap, list);

    let mut tree_heap = ProcessHeap::with_words(1_000_000);
    let mut level = (0..(1 << 18))
        .map(|i| Term::small(i).unwrap())
        .collect::<Vec<_>>();
    while level.len() > 1 {
        level = level
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| TermBuilder::new(&mut tree_heap).tuple(pair).unwrap())
            .collect();
    }
    measure("tuple tree", tree_heap, level[0]);

    let mut map_heap = ProcessHeap::with_words(100_000);
    let pairs = (0..10_000)
        .map(|i| (Term::small(i).unwrap(), Term::small(i * 2).unwrap()))
        .collect::<Vec<_>>();
    let map = TermBuilder::new(&mut map_heap)
        .flatmap_from_pairs(&pairs)
        .unwrap();
    measure("10k HAMT", map_heap, map);
}

#[test]
fn promotion_closes_old_graph_without_young_references() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let mut heap = ProcessHeap::with_words(512);
    let leaf = TermBuilder::new(&mut heap).cons(Term::small(9).unwrap(), Term::NIL);
    let mut roots = [TermBuilder::new(&mut heap).tuple(&[leaf, leaf]).unwrap()];
    // erts runs the first collection of a heap without old heap or mature data as a full
    // sweep (erl_gc.c:1461-1488); the second one then tenures the data.
    let first = heap.collect(&mut roots, &mut [], 0);
    assert_eq!(first.major_collections, 1);
    assert_eq!(heap.old_used_words(), 0);
    let second = heap.collect(&mut roots, &mut [], 0);
    assert!(second.words_promoted >= 5);
    assert!(heap.old_generation_contains(roots[0]));
    assert!(heap.old_generation_is_closed());
    let old_parent = roots[0];
    // SAFETY: The old heap remains allocated across minor collections.
    let tuple = unsafe { roots[0].tuple_ref() }.unwrap();
    let old_leaf = tuple.get(0).unwrap();
    assert_eq!(tuple.get(1), Some(old_leaf));
    assert!(heap.old_generation_contains(old_leaf));
    let young = TermBuilder::new(&mut heap)
        .tuple(&[Term::small(99).unwrap()])
        .unwrap();
    let mut extra = [young];
    heap.collect(&mut roots, &mut extra, 0);
    assert_eq!(roots[0], old_parent);
    assert!(!heap.old_generation_contains(extra[0]));
    assert!(heap.old_generation_is_closed());
    // SAFETY: Promotion preserved the complete old graph.
    let tuple = unsafe { roots[0].tuple_ref() }.unwrap();
    assert!(heap.old_generation_contains(tuple.get(0).unwrap()));
}

#[test]
fn fullsweep_after_zero_never_builds_old_generation() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let mut heap = ProcessHeap::with_words(256);
    heap.set_fullsweep_after(0);
    let mut roots = [TermBuilder::new(&mut heap)
        .tuple(&[Term::small(1).unwrap()])
        .unwrap()];
    for _ in 0..5 {
        let stats = heap.collect(&mut roots, &mut [], 0);
        assert_eq!(stats.major_collections, 1);
        assert_eq!(stats.minor_collections, 0);
        assert_eq!(heap.old_used_words(), 0);
    }
}

#[test]
fn fullsweep_shrinks_heap_with_many_dead_objects() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let mut heap = ProcessHeap::with_words(12_000);
    heap.set_fullsweep_after(0);
    let mut roots = [TermBuilder::new(&mut heap)
        .tuple(&[Term::small(7).unwrap()])
        .unwrap()];
    for i in 0..if cfg!(miri) { 100 } else { 3_000 } {
        let value = Term::small(i).unwrap();
        let _dead = TermBuilder::new(&mut heap).tuple(&[value, value]).unwrap();
    }
    heap.collect(&mut roots, &mut [], 0);
    assert!(heap.capacity_words() < 1_000);
    // SAFETY: The root was rewritten by the full sweep and remains live.
    let tuple = unsafe { roots[0].tuple_ref() }.unwrap();
    assert_eq!(tuple.get(0).unwrap().as_small(), Some(7));
}

#[test]
fn young_owners_release_on_minor_and_old_owners_on_major() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let mut heap = ProcessHeap::with_words(1024);
    let mut roots = [TermBuilder::new(&mut heap).binary(&[1; 100]).unwrap()];
    heap.collect(&mut roots, &mut [], 0);
    heap.collect(&mut roots, &mut [], 0);
    assert!(heap.old_generation_contains(roots[0]));
    assert_eq!(heap.off_heap_count(), 1);
    let _dead_young = TermBuilder::new(&mut heap).binary(&[2; 100]).unwrap();
    assert_eq!(heap.off_heap_count(), 2);
    heap.collect(&mut roots, &mut [], 0);
    assert_eq!(heap.off_heap_count(), 1);
    roots[0] = Term::NIL;
    heap.collect(&mut roots, &mut [], 0);
    assert_eq!(heap.off_heap_count(), 1);
    heap.set_fullsweep_after(0);
    heap.collect(&mut roots, &mut [], 0);
    assert_eq!(heap.off_heap_count(), 0);
}

#[test]
fn trees_like_short_lived_tuples_copy_few_words() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let mut heap = ProcessHeap::with_words(2048);
    heap.set_min_heap_size(2048);
    let leaves = (0..256)
        .map(|i| Term::small(i).unwrap())
        .collect::<Vec<_>>();
    let mut roots = [TermBuilder::new(&mut heap).tuple(&leaves).unwrap()];
    // The first collection is a full sweep without an old heap (erl_gc.c:1461-1488);
    // run it up front so the measured loop only sees minor collections.
    assert_eq!(heap.collect(&mut roots, &mut [], 0).major_collections, 1);
    let mut minor = 0;
    let mut major = 0;
    let mut copied = 0;
    let mut promoted = 0;
    let mut nanos = 0;
    for _ in 0..if cfg!(miri) { 4 } else { 40 } {
        for i in 0..200 {
            let value = Term::small(i).unwrap();
            let _temporary = TermBuilder::new(&mut heap).tuple(&[value, value]).unwrap();
        }
        let stats = heap.collect(&mut roots, &mut [], 0);
        minor += stats.minor_collections;
        major += stats.major_collections;
        copied += stats.words_copied;
        promoted += stats.words_promoted;
        nanos += stats.nanoseconds;
    }
    assert_eq!(major, 0);
    assert_eq!(minor, if cfg!(miri) { 4 } else { 40 });
    assert!(copied <= 257);
    assert!(promoted <= 257);
    assert!(heap.old_generation_contains(roots[0]));
    println!(
        "trees-like: {minor} minor, {major} major, {copied} copied words, {promoted} promoted words, {nanos} ns GC"
    );
}

#[test]
fn repeated_short_lived_bursts_do_not_expand_young_heap() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let mut heap = ProcessHeap::with_words(512);
    let mut roots = [TermBuilder::new(&mut heap)
        .tuple(&[Term::small(1).unwrap()])
        .unwrap()];
    for _ in 0..if cfg!(miri) { 4 } else { 40 } {
        // HeapWordsLeft (erl_vm.h:175): what HAlloc may take below HEAP_LIMIT.
        while heap.words_left() >= 3 {
            let _dead = TermBuilder::new(&mut heap)
                .tuple(&[Term::small(2).unwrap(), Term::small(3).unwrap()])
                .unwrap();
        }
        heap.collect(&mut roots, &mut [], 3);
        assert!(heap.capacity_words() < 1_000);
    }
}

#[test]
fn high_survival_grows_young_without_oversizing_old() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let mut heap = ProcessHeap::with_words(512);
    heap.set_min_heap_size(512);
    let values = [Term::small(1).unwrap(); 127];
    let mut roots = [TermBuilder::new(&mut heap).tuple(&values).unwrap()];
    heap.collect(&mut roots, &mut [], 0);
    for _ in 0..190 {
        roots[0] = TermBuilder::new(&mut heap).cons(Term::small(2).unwrap(), roots[0]);
    }
    let stats = heap.collect(&mut roots, &mut [], 0);
    assert_eq!(stats.major_collections, 0);
    assert!(heap.capacity_words() > 512);
    assert_eq!(heap.old_used_words(), 128);
    let old_capacity = heap.total_heap_size_words() - heap.capacity_words();
    // Port of erl_gc.c:1445-1471: the old heap uses
    // erts_next_heap_size(size_before, 1). This setup has 508 young words;
    // the next strictly larger OTP ladder entry is 987.
    assert_eq!(old_capacity, 987);
    assert!(heap.old_generation_is_closed());

    roots[0] = Term::NIL;
    heap.set_fullsweep_after(0);
    heap.collect(&mut roots, &mut [], 0);
    assert_eq!(heap.old_used_words(), 0);
    assert_eq!(heap.total_heap_size_words(), heap.capacity_words());
    assert_eq!(heap.capacity_words(), 610);
}

#[test]
fn minor_gc_shrinks_a_dead_heap_without_a_presizing_walk() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let mut heap = ProcessHeap::with_words(16_000);
    let bits = TermBuilder::new(&mut heap).binary(&[0xab; 32]).unwrap();
    let off_heap = TermBuilder::new(&mut heap).binary(&[0xcd; 80]).unwrap();
    let sub = TermBuilder::new(&mut heap)
        .sub_binary(off_heap, 1, 16)
        .unwrap();
    let live = TermBuilder::new(&mut heap).tuple(&[bits, sub]).unwrap();
    assert!(heap.reserve_stack(2));
    assert!(heap.stack_set(0, live));
    assert!(heap.stack_set(1, Term::catch(7)));
    for i in 0..if cfg!(miri) { 40 } else { 3_000 } {
        let value = Term::small(i).unwrap();
        let _dead = TermBuilder::new(&mut heap).tuple(&[value, value]).unwrap();
    }
    let mut reference = VecHeap::new();
    let expected = copy_term(live, &mut reference).unwrap();
    let mut roots = [live];
    heap.collect(&mut roots, &mut [], 8);
    assert!(heap.capacity_words() < 2_000);
    assert!(heap.free_words() >= 8);
    assert_eq!(heap.stack_get(0), Some(roots[0]));
    assert_eq!(heap.stack_get(1), Some(Term::catch(7)));
    assert!(exact_eq(roots[0], expected));
    assert!(heap.old_generation_is_closed());
}
