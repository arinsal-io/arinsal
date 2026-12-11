use super::{Message, Process, Term, TermBuilder};
use arinsal_test_child::CommandExt as _;
use similar_asserts::assert_eq;

fn envelope() -> super::MessageNode {
    let mut frag = arinsal_term::message::NodeFragment::new_message_buffer(2);
    let term = TermBuilder::new(&mut frag.fragment_mut()).tuple(&[Term::small(17).unwrap()]);
    let mut mp = Message::from_message_buffer(frag);
    // TERM and TOKEN as erts_queue_message stores them.
    let words = mp.message_words_mut();
    words.term = term;
    words.set_token(Term::atom(arinsal_term::atoms::UNDEFINED));
    mp
}

#[test]
fn reply_heap_allocation_uses_main_lock_and_queue_mode() {
    use crate::{Priority, psflg};

    crate::boot::init_test_node();
    let scheduler = crate::erl_process::erts_scheduler();
    let mut child = scheduler
        .spawn_unscheduled_handle(Priority::Normal)
        .unwrap();
    let pid = child.pid();
    {
        // The test thread is unmanaged: it delays thread progress around erts_proc_lookup_raw.
        let _delay = crate::erts_thr_progress_unmanaged_delay();
        crate::erl_process::proc_tab_lookup_raw(pid, |receiver| {
            let allocate = |current: Option<*mut Process>| {
                let mut rp_locks = if current.is_some() {
                    crate::ERTS_PROC_LOCK_MAIN
                } else {
                    0
                };
                let (mut mp, mut hp) = crate::erts_alloc_message_heap(receiver, &mut rp_locks, 3);
                let msg = hp.build(&mut mp, 3, |heap| {
                    TermBuilder::new(heap).tuple2(Term::NIL, Term::NIL)
                });
                // The message is freed unqueued: its term is set first, as every erts path
                // does before erts_cleanup_messages.
                mp.message_words_mut().term = msg;
                (
                    mp.heap_fragment().is_some(),
                    mp.message_words().has_heap_frag(),
                )
            };
            assert_eq!(allocate(None), (false, true));
            child.with_task(|c_p| {
                let before = c_p.heap().used_words();
                assert_eq!(allocate(Some(c_p.as_ptr())), (false, false));
                assert_eq!(c_p.heap().used_words(), before + 3);
            });
            receiver.proc_state().read_bor_nob(psflg::OFF_HEAP_MSGQ);
            assert_eq!(allocate(None), (true, false));
            receiver.proc_state().read_band_nob(!psflg::OFF_HEAP_MSGQ);
            drop(child);
            assert_eq!(allocate(None), (false, false));
            receiver.proc_state().read_bor_nob(psflg::DIRTY_RUNNING);
            assert_eq!(allocate(None), (false, true));
        })
        .unwrap();
    }
}

/// Whether the message at the save pointer has attached data, and its term.
fn peek_message(p: &mut crate::CP<'_>) -> (bool, Term) {
    let msgq = p.msgq();
    let message = msgq.peek().unwrap();
    (message.data.is_some(), message.term)
}

#[test]
fn off_heap_message_fragment_stays_outside_gc_roots_until_removed() {
    let mut process = crate::boot::test_empty_process();
    // An off-heap process as erl_create_process sets it: the queue mode and the state bit.
    process.heap.abi.sig_qs.flags = arinsal_term::ErtsSignalPrivQueues::FS_OFF_HEAP_MSGQ;
    process.heap.abi.state.set_nob(crate::psflg::OFF_HEAP_MSGQ);
    let heap_words = process.heap.total_heap_size_words();
    process.msgq().push_message(envelope());

    let (attached, term) = peek_message(&mut process.c_p());
    assert!(attached);
    assert!(!process.heap.owns_term(term));
    assert_eq!(process.heap.total_heap_size_words(), heap_words);
    process.c_p().collect_heap_roots_objv(
        arinsal_term::raw::INVALID_HFRAG_PTR,
        &mut [],
        &mut [],
        0,
    );
    let term = process.msgq().peek().unwrap().term;
    process.c_p().remove_message();
    assert_eq!(
        arinsal_term::to_owned(term).unwrap(),
        arinsal_etf::OwnedTerm::Tuple(vec![arinsal_etf::OwnedTerm::Int(17)])
    );
    assert!(process.heap.total_heap_size_words() > heap_words);
}

#[test]
fn on_heap_message_is_a_gc_root_in_the_process_heap() {
    let mut process = crate::boot::test_empty_process();
    process.msgq().push_message(envelope());

    // The fetched message keeps its fragment until a collection moves it onto the heap.
    // `data.attached != NULL`: the message is not on the heap yet.
    let (attached, term) = peek_message(&mut process.c_p());
    assert!(attached);
    assert!(!process.heap.owns_term(term));
    process.c_p().collect_heap_roots_objv(
        arinsal_term::raw::INVALID_HFRAG_PTR,
        &mut [],
        &mut [],
        0,
    );
    assert_eq!(process.msgq().len(), 1);
    let (attached, term) = peek_message(&mut process.c_p());
    assert!(!attached);
    assert!(process.heap.owns_term(term));
    process.c_p().collect_heap_roots_objv(
        arinsal_term::raw::INVALID_HFRAG_PTR,
        &mut [],
        &mut [],
        0,
    );
    let term = process.msgq().peek().unwrap().term;
    process.c_p().remove_message();
    assert_eq!(
        arinsal_term::to_owned(term).unwrap(),
        arinsal_etf::OwnedTerm::Tuple(vec![arinsal_etf::OwnedTerm::Int(17)])
    );
}

/// Regression for the Elixir `base_test`/`calendar/iso_test` crashes: a collection inside a
/// native helper that returns an error (or any path without its own header sync) left
/// `heap`/`hend` of the ABI prefix on the old heap, and the next helper committed cursors of
/// the new heap against the old base.
#[test]
fn collection_publishes_the_new_heap_to_the_native_header() {
    let _node = crate::boot::test_node();
    let mut process = crate::boot::test_empty_process();
    let before = process.heap.heap_bounds();
    // Force a collection that grows the young heap.
    process.c_p().ensure_objv(1 << 14, &mut []);
    let (heap, hend) = process.heap.heap_bounds();
    let (htop, stop) = process.heap.heap_cursor();
    similar_asserts::assert_eq!(
        (heap, hend) == before,
        false,
        "the collection must move or grow the heap"
    );
    similar_asserts::assert_eq!(process.heap.abi.heap, heap);
    similar_asserts::assert_eq!(process.heap.abi.hend, hend);
    assert!(heap <= htop && htop <= stop && stop <= hend);
    similar_asserts::assert_eq!(process.heap.abi.htop, htop);
    similar_asserts::assert_eq!(process.heap.abi.stop, stop);
}

#[test]
fn delayed_collection_updates_active_heap_bounds_and_keeps_allocated_size() {
    let mut process = crate::boot::test_empty_process();
    let (original_heap, _) = process.heap.heap_bounds();
    let original_size = process.heap.heap_size_words();
    process.heap.delay_collection(8);
    let (heap, hend) = process.heap.heap_bounds();
    assert!(process.heap.has_abandoned_heap());
    assert!(heap != original_heap);
    similar_asserts::assert_eq!(heap, process.heap.abi.htop);
    similar_asserts::assert_eq!(hend, process.heap.abi.stop);
    similar_asserts::assert_eq!(process.heap.heap_size_words(), original_size);
}

#[test]
fn post_bif_result_root_survives_collection_in_the_fast_arm() {
    let mut process = crate::boot::test_empty_process();
    let elements = [
        Term::small(1).unwrap(),
        Term::small(2).unwrap(),
        Term::small(3).unwrap(),
    ];
    let result = TermBuilder::new(&mut process.heap).tuple(&elements);
    let expected = arinsal_term::to_owned(result).unwrap();
    let mut roots = [result];
    let stats = process.c_p().collect_heap_roots_objv(
        arinsal_term::raw::INVALID_HFRAG_PTR,
        &mut [],
        &mut roots,
        0,
    );
    assert_eq!(stats.collections, 1);
    similar_asserts::assert_eq!(roots[0] == result, false);
    assert_eq!(arinsal_term::to_owned(roots[0]).unwrap(), expected);
}

#[test]
fn trace_frame_kinds_round_trip_through_their_return_addresses() {
    crate::boot::test_init_atoms();
    crate::beam_jit_main::beamasm_init();
    use crate::trace::TraceFrameKind;
    for kind in [
        TraceFrameKind::ReturnTrace,
        TraceFrameKind::ExceptionTrace,
        TraceFrameKind::ReturnToTrace,
        TraceFrameKind::CallTraceReturn,
    ] {
        assert_eq!(TraceFrameKind::of(kind.address().addr()), Some(kind));
        assert_eq!(TraceFrameKind::of(kind.address().addr() + 4), None);
    }
}

#[test]
fn check_process_code_sees_the_function_of_a_return_trace_frame() {
    // A return trace frame names its traced function by a pc in it (erts `&mfa`); a purge of
    // that code has to find it.
    let mut process = crate::boot::test_empty_process();
    let range = (0x4000_usize, 0x5000_usize);
    let stub = crate::trace::TraceFrameKind::ReturnTrace.address();
    assert!(process.heap.reserve_stack(4));
    let words = [
        arinsal_term::make_cp(stub),
        arinsal_term::make_cp(arinsal_term::ErtsCodePtr::from_addr(0x4468)),
        Term::atom(arinsal_term::atoms::TRUE),
        Term::atom(arinsal_term::atoms::DEFAULT),
    ];
    for (index, word) in words.into_iter().enumerate() {
        process.heap.stack_set(index, word);
    }
    assert!(Process::check_code_roots(&mut process.heap, |address| {
        range.0 <= address && address < range.1
    }));
    assert!(!Process::check_code_roots(&mut process.heap, |address| {
        (0x8000..0x9000).contains(&address)
    }));
    assert!(!Process::check_code_roots(&mut process.heap, |_| false));
}

/// `check_process_code` drops a saved exception trace that names the module and still
/// answers false. A trace for another module, and a process whose own code is the module,
/// are left alone (the latter answers true).
#[test]
fn check_process_code_clears_ftrace_that_names_the_module() {
    fn install(p: &mut crate::CP<'_>, pc: u64, current: u64, trace: &[u64]) {
        let mut digits = vec![
            arinsal_beamasm::exc::EXC_ERROR,
            pc,
            current,
            trace.len() as u64 | ((trace.len() as u64) << 32),
        ];
        digits.extend_from_slice(trace);
        let stack = TermBuilder::new(p.heap_mut()).pos_bignum_from_digits(&digits);
        let ftrace = TermBuilder::new(p.heap_mut()).tuple3(stack, Term::NIL, Term::NIL);
        p.heap_mut().abi.exc.freason = arinsal_beamasm::exc::EXC_ERROR;
        p.heap_mut().abi.exc.fvalue = Term::small(1).unwrap();
        p.heap_mut().abi.ftrace = ftrace;
    }

    let mut process = crate::boot::test_empty_process();
    install(&mut process.c_p(), 0x4500, 0, &[]);
    assert!(!Process::check_code_roots(
        &mut process.heap,
        |address| address == 0x4500
    ));
    assert_eq!(process.heap.abi.exc.freason, 0);
    assert_eq!(process.heap.abi.exc.fvalue, Term::NIL);
    assert_eq!(process.heap.abi.ftrace, Term::NIL);

    install(&mut process.c_p(), 0, 0x4600, &[]);
    assert!(!Process::check_code_roots(
        &mut process.heap,
        |address| address == 0x4600
    ));
    assert_eq!(process.heap.abi.ftrace, Term::NIL);

    install(&mut process.c_p(), 0, 0, &[0x4700]);
    assert!(!Process::check_code_roots(
        &mut process.heap,
        |address| address == 0x4700
    ));
    assert_eq!(process.heap.abi.ftrace, Term::NIL);

    // A BIF `ErtsCodeMFA*` in `current` lives in the export table, not the purged module.
    install(&mut process.c_p(), 0x4500, 0x100, &[0x4501]);
    let other = process.heap.abi.ftrace;
    assert!(!Process::check_code_roots(
        &mut process.heap,
        |address| address == 0x9999
    ));
    assert_eq!(process.heap.abi.ftrace, other);
    assert_eq!(
        process.heap.abi.exc.freason,
        arinsal_beamasm::exc::EXC_ERROR
    );

    // The process itself is in the module (`rp->i`): erts returns before looking at ftrace.
    process.heap.abi.i = arinsal_term::ErtsCodePtr::from_addr(0x7000);
    install(&mut process.c_p(), 0x4500, 0, &[]);
    let live = process.heap.abi.ftrace;
    assert!(Process::check_code_roots(
        &mut process.heap,
        |address| address == 0x7000
    ));
    assert_eq!(process.heap.abi.ftrace, live);

    process.heap.abi.i = arinsal_term::ErtsCodePtr::NULL;
    process.heap.abi.ftrace = Term::NIL;
    process.heap.abi.exc.freason = arinsal_beamasm::exc::EXC_ERROR;
    assert!(!Process::check_code_roots(&mut process.heap, |_| false));
    assert_eq!(
        process.heap.abi.exc.freason,
        arinsal_beamasm::exc::EXC_ERROR
    );
}

#[test]
fn worker_panic_is_not_recovered() {
    const TEST_NAME: &str = "process::layout_tests::worker_panic_is_not_recovered";
    if std::env::var_os("ARINSAL_TEST_WORKER_PANIC").is_some() {
        panic!("worker panic sentinel");
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", TEST_NAME, "--nocapture"])
        .env("ARINSAL_TEST_WORKER_PANIC", "1")
        .output_polled()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("worker panic sentinel"));
}

#[test]
fn idle_process_layout_stays_compact() {
    // Handle to `c_p->sig_qs` in the 768-byte prefix: one pointer.
    // The erts `first`/`last`/`save`/`mq_len`/`flags` words live in `NativeAbi.sig_qs`.
    assert_eq!(std::mem::size_of::<super::MessageQueue>(), 8);
    // Before `MessageHeapBlock`, the enum was the same size as its 240-byte ProcessHeap
    // payload; the NodeFragment variant needed no extra discriminant space.
    // The heap is `struct process` itself: nothing follows the native prefix.
    assert_eq!(
        std::mem::size_of::<arinsal_term::ProcessHeap>(),
        std::mem::size_of::<arinsal_term::NativeAbi>()
    );
    eprintln!(
        "Process={} ProcessHeap={} MessageHeap={} PreviousMessageHeap={} VecDeque={}",
        std::mem::size_of::<crate::Process>(),
        std::mem::size_of::<arinsal_term::ProcessHeap>(),
        std::mem::size_of::<arinsal_term::message::MessageHeap>(),
        std::mem::size_of::<arinsal_term::ProcessHeap>(),
        std::mem::size_of::<std::collections::VecDeque<arinsal_term::Term>>()
    );
}

#[test]
fn monitor_data_is_one_small_block() {
    use crate::monitor_link::{MonLnkNode, MonitorDataHeap, MonitorDataTagged, MonitorSuspend};
    use crate::proc_create::{MonitorInfo, OriginMonitor, ProcessMonitorData};
    use similar_asserts::assert_eq;
    use std::mem::size_of;

    assert_eq!(size_of::<MonLnkNode>(), 48);
    assert_eq!(size_of::<ProcessMonitorData>(), 112);
    assert_eq!(
        size_of::<MonitorDataHeap<MonitorInfo, OriginMonitor, ()>>(),
        144
    );
    assert_eq!(
        size_of::<MonitorDataTagged<MonitorInfo, OriginMonitor, ()>>(),
        152
    );
    assert_eq!(
        size_of::<MonitorSuspend<MonitorInfo, OriginMonitor, ()>>(),
        128
    );
}

#[test]
fn queued_event_stays_compact() {
    // The intrusive link names ErtsSignalCommon. The allocation also carries mlenoffs
    // and the typed event.
    type Event = crate::Event;
    type Header = arinsal_term::message::SignalNode<Event>;
    type Node = arinsal_term::message::OwnedSignal<Event>;
    // A message has no value: it is words 1-3 of its node. A signal keeps its data in its
    // own specific structure, so the message type is an uninhabited marker.
    assert_eq!(std::mem::size_of::<Message>(), 0);
    // erl_proc_sig_queue.c (erts_proc_sig_send_dist_spawn_reply) stores the distributed
    // spawn reply in the ErtsMessage trailer. The remaining typed events fit in three words.
    assert_eq!(std::mem::size_of::<crate::Signal>(), 24);
    assert_eq!(std::mem::size_of::<Event>(), 24);
    assert_eq!(std::mem::size_of::<Header>(), 24);
    // erl_message.h: a message without a fragment is an `ErtsMessageRef` (`MSG_REF` block,
    // `message_ref_alloc`), 40 bytes, with no signal value; `sizeof(ErtsMessage)` adds the
    // `ErlHeapFragment` with its one-word `mem`.
    assert_eq!(Node::MESSAGE_REF_BYTES, 40);
    assert_eq!(Node::ERTS_MESSAGE_BYTES, 88);
}

/// The allocated node starts with the erl_message.h `ErtsMessageRef` prefix on x86_64 and
/// arm64: `next` 0, `data` 8, `m[0]` (ERL_MESSAGE_TERM) 16, `m[1]` (ERL_MESSAGE_TOKEN) 24,
/// `m[2]` (ERL_MESSAGE_FROM) 32, `sizeof(ErtsMessageRef)` 40.
#[test]
fn message_node_prefix_matches_erl_message_h() {
    use arinsal_term::message::ErtsMessageRef;
    crate::nif_test_support::start_nif_test_scheduler();
    assert_eq!(ErtsMessageRef::DATA_OFFSET, 8);
    assert_eq!(ErtsMessageRef::TERM_OFFSET, 16);
    assert_eq!(ErtsMessageRef::TOKEN_OFFSET, 24);
    assert_eq!(ErtsMessageRef::FROM_OFFSET, 32);
    assert_eq!(std::mem::size_of::<ErtsMessageRef>(), 40);
    // `OwnedSignal::from` reads the word at `offsetof(AllocatedSignal, from)`, which the term
    // crate asserts is 32.
    // `ERL_MESSAGE_TERM` is `m[0]`, word 2 of the node, where generated code loads it.
    assert_eq!(super::ERTS_MESSAGE_TERM_OFFSET, 16);
    let from = Term::pid(77, 0).expect("local pid");
    let term = Term::small(5).expect("small");
    let mut node: super::MessageNode = crate::erts_alloc_message(0);
    node.message_words_mut().term = term;
    node.message_words_mut().token = Term::NIL;
    node.set_from(from);
    assert_eq!(node.from(), from);
    let base = node.raw_header().as_ptr() as usize;
    let words = node.message_words();
    assert_eq!(std::ptr::from_ref(&words.data) as usize - base, 8);
    assert_eq!(std::ptr::from_ref(&words.term) as usize - base, 16);
    assert_eq!(std::ptr::from_ref(&words.token) as usize - base, 24);
    assert_eq!(
        (words.data.is_none(), words.term, words.token),
        (true, term, Term::NIL)
    );
}

/// Live `Process` fields the scheduler and native fragments read in the erts prefix (x86-64
/// Linux offsets, one word lower after `frame_pointer` elsewhere).
#[test]
fn live_process_fields_in_native_prefix_match_erts() {
    let fields = [
        (
            "schedule_count",
            132 - arinsal_term::NO_FRAME_POINTER_SHIFT,
            std::mem::offset_of!(crate::Process, heap.abi.schedule_count),
        ),
        (
            "def_arg_reg[5]",
            184 - arinsal_term::NO_FRAME_POINTER_SHIFT,
            super::PROCESS_DEF_ARG_REG5_OFFSET,
        ),
        (
            "next",
            296 - arinsal_term::NO_FRAME_POINTER_SHIFT,
            std::mem::offset_of!(crate::Process, heap.abi.next),
        ),
        (
            "sig_qs.save",
            328 - arinsal_term::NO_FRAME_POINTER_SHIFT,
            super::PROCESS_SIGQ_SAVE_OFFSET,
        ),
        (
            "state",
            624 - arinsal_term::NO_FRAME_POINTER_SHIFT,
            super::PROCESS_STATE_OFFSET,
        ),
        (
            "xstate",
            628 - arinsal_term::NO_FRAME_POINTER_SHIFT,
            std::mem::offset_of!(crate::Process, heap.abi.xstate),
        ),
        (
            "run_queue",
            752 - arinsal_term::NO_FRAME_POINTER_SHIFT,
            std::mem::offset_of!(crate::Process, heap.abi.run_queue),
        ),
    ];
    for (name, erts, ours) in fields {
        eprintln!("{name}: erts={erts} arinsal={ours}");
        similar_asserts::assert_eq!(ours, erts, "{name}");
        assert_eq!(ours % 4, 0);
        assert!(
            ours < std::mem::size_of::<arinsal_term::NativeAbi>(),
            "{name} at {ours:#x}"
        );
    }
}

/// The state word is in the native prefix and in reach of a 32-bit load with an unsigned
/// scaled immediate from `c_p` (arm64 `ldr w, [c_p, #imm]`: up to 4095 * 4), as erts keeps
/// `c_p->state` addressable by a single displacement.
#[test]
fn process_state_word_offset_is_a_single_load_from_c_p() {
    let offset = super::PROCESS_STATE_OFFSET;
    eprintln!("PROCESS_STATE_OFFSET = {offset:#x}");
    assert!(offset < std::mem::size_of::<arinsal_term::NativeAbi>());
    assert_eq!(offset % 4, 0);
    assert!(offset <= 4095 * 4, "state word at {offset:#x}");
}

/// `sig_qs.save` and `ErtsMessage.m[0]` as generated code reads them: the word at
/// `PROCESS_SIGQ_SAVE_OFFSET` names the `next` field holding the node at the save pointer, and
/// the term of that node is at `ERTS_MESSAGE_TERM_OFFSET`. The fields are in reach of one
/// `ldr x, [c_p, #imm]` (unsigned scaled immediate: up to 4095 * 8).
#[test]
fn sig_qs_fields_are_at_their_exported_offsets() {
    crate::nif_test_support::start_nif_test_scheduler();
    let mut qs = Box::<arinsal_term::ErtsSignalPrivQueues>::default();
    let mut queue = super::MessageQueue::new(&mut qs);
    queue.init_in_place();
    let term = Term::small(42).expect("small");
    queue.push_back_term(term);
    let node = queue.peek_node().expect("a message at the save pointer");
    let save = queue.save_field();
    assert_eq!(queue.first_field(), save);
    let term_at = node.as_ptr() as usize + super::ERTS_MESSAGE_TERM_OFFSET;
    assert_eq!(
        std::ptr::from_ref(&queue.peek().expect("peek").term) as usize,
        term_at
    );
    similar_asserts::assert_eq!(
        super::PROCESS_SIGQ_FIRST_OFFSET,
        312 - arinsal_term::NO_FRAME_POINTER_SHIFT
    );
    similar_asserts::assert_eq!(
        super::PROCESS_SIGQ_SAVE_OFFSET,
        328 - arinsal_term::NO_FRAME_POINTER_SHIFT
    );
    similar_asserts::assert_eq!(
        super::PROCESS_SIGQ_CONT_OFFSET,
        344 - arinsal_term::NO_FRAME_POINTER_SHIFT
    );
    for offset in [
        super::PROCESS_SIGQ_FIRST_OFFSET,
        super::PROCESS_SIGQ_LAST_OFFSET,
        super::PROCESS_SIGQ_SAVE_OFFSET,
        super::PROCESS_SIGQ_MQ_LEN_OFFSET,
        super::PROCESS_SIGQ_CONT_OFFSET,
    ] {
        eprintln!("sig_qs field at {offset:#x}");
        assert_eq!(offset % 8, 0);
        assert!(offset <= 4095 * 8, "sig_qs field at {offset:#x}");
    }
    assert_eq!(queue.len(), 1);
    queue.clear();
}

/// erl_message.h `ERTS_INIT_MESSAGE`: a new message has TERM = TOKEN = `THE_NON_VALUE` and
/// FROM = `NIL`, with and without an inline fragment.
#[test]
fn erts_alloc_message_initialises_as_erts_init_message() {
    crate::nif_test_support::start_nif_test_scheduler();
    for sz in [0, 4] {
        let mut mp = crate::erts_alloc_message(sz);
        let words = mp.message_words();
        assert_eq!(
            (words.term, words.token, words.combined()),
            (Term::NON_VALUE, Term::NON_VALUE, sz != 0)
        );
        assert_eq!(mp.from(), Term::NIL);
        // Freed unqueued: `m[0] = NIL` first, as erts_factory_undo does.
        mp.message_words_mut().term = Term::NIL;
    }
}
