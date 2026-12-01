//! Bit match tests run through the VM's erts ABI entry, on a real process heap.

#[path = "erl_bits_tests/binary_parse.rs"]
mod binary_parse;
#[path = "erl_bits_tests/bits_bench.rs"]
mod bits_bench;
#[path = "erl_bits_tests/byte_views.rs"]
mod byte_views;
#[path = "erl_bits_tests/contexts_append.rs"]
mod contexts_append;
#[path = "erl_bits_tests/differential.rs"]
mod differential;
#[path = "erl_bits_tests/erl_bits_port.rs"]
mod erl_bits_port;

use crate::Process;
use arinsal_term::{
    ExportEntry, FunEntry, Node, ProcessHeap, Term, TermBuilder, VecHeap, copy_term, exact_eq,
    global_atoms, match_position, set_match_position,
};
use similar_asserts::assert_eq;

fn process_with_heap(words: usize) -> Process {
    Process::with_spawn_registers_heap(
        crate::boot::test_runtime(),
        6,
        ProcessHeap::with_words(words),
    )
}

/// Call the raw erts entry and tag its returned `ErlSubBits*` as an Erlang term.
fn invoke_erts_bs_start_match_3(process: &mut Process, source: Term) -> Term {
    let context =
        crate::raw::erl_bits::erts_bs_start_match_3(process.native_header(), source.word());
    crate::native_hooks::from_raw(context as u64 | 2)
}

#[test]
fn match_context_aliases_keep_one_cursor_and_moved_base() {
    let mut process = process_with_heap(256);
    arinsal_term::init_global_literals();
    let source = TermBuilder::new(&mut process.heap)
        .binary(&[0xa5; 32])
        .unwrap();
    let context = invoke_erts_bs_start_match_3(&mut process, source);
    assert!(set_match_position(context, 19));
    let mut roots = [context, context];
    process.heap.collect(&mut roots, &mut [], 0);
    assert_eq!(roots[0], roots[1]);
    assert_eq!(match_position(roots[0]), Some(19));
    assert!(set_match_position(roots[0], 37));
    assert_eq!(match_position(roots[1]), Some(37));
    // SAFETY: the collected process heap retains the moved HeapBits owner.
    let view = unsafe { roots[1].binary_ref() }.unwrap();
    assert_eq!(view.bytes()[0], 0xa5);
    assert_eq!(view.start_bit(), 37);
}

#[test]
fn start_match_uses_the_heap_test_without_rechecking_a_stale_stack_pointer() {
    let mut process = process_with_heap(64);
    arinsal_term::init_global_literals();
    let source = TermBuilder::new(&mut process.heap)
        .binary(&[0xa5; 8])
        .unwrap();
    let htop = process.heap.abi.htop;
    // The native stack cursor remains in E across eHeapOnlyAlloc and is newer than c_p->stop.
    process.heap.abi.stop = htop;

    let context = invoke_erts_bs_start_match_3(&mut process, source);

    assert!(arinsal_term::is_match_context(context));
    assert_eq!(process.heap.abi.htop, htop.wrapping_add(5));
}

#[test]
fn mixed_boxed_graph_survives_one_hundred_collections() {
    let mut process = process_with_heap(32_768);
    arinsal_term::init_global_literals();
    let module = global_atoms().intern("gc_graph_module").unwrap();
    let name = global_atoms().intern("gc_graph_name").unwrap();
    let node = Node::new(module, 3);
    let number = TermBuilder::new(&mut process.heap).int_from_i128(1_i128 << 100);
    let float = TermBuilder::new(&mut process.heap).float(1.25);
    let local_ref = TermBuilder::new(&mut process.heap).local_ref([1, 2, 3]);
    let heap_bits = TermBuilder::new(&mut process.heap)
        .bitstring(&[0xab; 32], 253)
        .unwrap();
    let context = invoke_erts_bs_start_match_3(&mut process, heap_bits);
    let off_heap = TermBuilder::new(&mut process.heap)
        .binary(&[0xcd; 100])
        .unwrap();
    let sub_bits = TermBuilder::new(&mut process.heap)
        .sub_binary(off_heap, 5, 700)
        .unwrap();
    let flatmap = TermBuilder::new(&mut process.heap)
        .flatmap_from_pairs(&[
            (Term::small(1).unwrap(), number),
            (Term::small(2).unwrap(), float),
        ])
        .unwrap();
    let pairs = (0..40)
        .map(|i| (Term::small(i).unwrap(), Term::small(i * 3).unwrap()))
        .collect::<Vec<_>>();
    let hamt = TermBuilder::new(&mut process.heap)
        .flatmap_from_pairs(&pairs)
        .unwrap();
    let record = TermBuilder::new(&mut process.heap)
        .native_record(module, name, true, &[(name, flatmap)])
        .unwrap();
    let fun_entry = std::sync::Arc::new(FunEntry {
        dispatch_target: Default::default(),
        pend_purge_address: Default::default(),
        module,
        arity: 1,
        uniq: [7; 16],
        index: 2,
        old_index: 2,
        old_uniq: 7,
        pid: Term::pid(1, 0).unwrap(),
        dispatch: Default::default(),
        dispatch_epoch: Default::default(),
    });
    let fun = TermBuilder::new(&mut process.heap)
        .local_fun(&fun_entry, &[record, hamt])
        .unwrap();
    let export = TermBuilder::new(&mut process.heap)
        .export_fun(std::sync::Arc::new(ExportEntry::new(module, name, 2)));
    let pid = TermBuilder::new(&mut process.heap).external_pid(node.clone(), 10, 2);
    let port = TermBuilder::new(&mut process.heap).external_port(node.clone(), 999);
    let reference = TermBuilder::new(&mut process.heap)
        .external_ref(node, &[1, 2, 3])
        .unwrap();
    let samples = [
        number, float, local_ref, heap_bits, context, off_heap, sub_bits, flatmap, hamt, record,
        fun, export, pid, port, reference,
    ];
    let mut root = TermBuilder::new(&mut process.heap).tuple(&samples).unwrap();
    let mut seed = 0x9e37_79b9_u64;
    for _ in 0..if cfg!(miri) { 6 } else { 32 } {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let leaf = samples[(seed as usize) % samples.len()];
        root = if seed & 1 == 0 {
            TermBuilder::new(&mut process.heap)
                .tuple(&[leaf, root])
                .unwrap()
        } else {
            TermBuilder::new(&mut process.heap).cons(leaf, root)
        };
    }
    let mut reference_heap = VecHeap::new();
    let expected = copy_term(root, &mut reference_heap).unwrap();
    let mut roots = [root];
    for _ in 0..if cfg!(miri) { 10 } else { 100 } {
        process.heap.collect(&mut roots, &mut [], 0);
        assert!(process.heap.old_generation_is_closed());
        assert!(exact_eq(roots[0], expected));
    }
}
