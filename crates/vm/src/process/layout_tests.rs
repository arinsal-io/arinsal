use super::{Message, Process, ProcessHeap, Term, TermBuilder};
use similar_asserts::assert_eq;

fn envelope() -> super::MessageNode {
    let mut source = ProcessHeap::with_words(8);
    let term = TermBuilder::new(&mut source)
        .tuple(&[Term::small(17).unwrap()])
        .unwrap();
    Message::copy_from(term).unwrap()
}

#[test]
fn reply_heap_allocation_uses_main_lock_and_queue_mode() {
    use arinsal_sched::{Priority, psflg};
    use std::sync::atomic::Ordering;

    let runtime = crate::boot::test_runtime();
    let scheduler = runtime.scheduler().unwrap();
    let mut child = scheduler
        .spawn_unscheduled_handle(Process::new(runtime), Priority::Normal)
        .unwrap();
    let pid = child.pid();
    scheduler
        .with_proc_lookup_raw(pid, |receiver| {
            let allocate = |current: Option<&mut Process>| {
                let mut storage = None;
                Message::alloc_message_heap(
                    receiver,
                    current.map(std::ptr::from_mut),
                    Term::atom(arinsal_term::atoms::SYSTEM),
                    3,
                    |heap| TermBuilder::new(heap).tuple2(Term::NIL, Term::NIL),
                    |mut node, _| {
                        storage = Some((
                            node.heap_fragment().is_some(),
                            node.message_words().has_heap_frag(),
                        ));
                    },
                );
                storage.unwrap()
            };
            assert_eq!(allocate(None), (false, true));
            child
                .with_task::<Process, _>(|process| {
                    let before = process.heap.used_words();
                    assert_eq!(allocate(Some(process)), (false, false));
                    assert_eq!(process.heap.used_words(), before + 3);
                })
                .unwrap();
            receiver
                .proc_state()
                .fetch_or(psflg::OFF_HEAP_MSGQ, Ordering::Relaxed);
            assert_eq!(allocate(None), (true, false));
            receiver
                .proc_state()
                .fetch_and(!psflg::OFF_HEAP_MSGQ, Ordering::Relaxed);
            drop(child);
            assert_eq!(allocate(None), (false, false));
            receiver
                .proc_state()
                .fetch_or(psflg::DIRTY_RUNNING, Ordering::Relaxed);
            assert_eq!(allocate(None), (false, true));
        })
        .unwrap();
}

#[test]
fn off_heap_message_fragment_stays_outside_gc_roots_until_removed() {
    let mut process = Process::new(crate::boot::test_runtime());
    arinsal_sched::Task::init_in_place(&mut process, arinsal_sched::Pid::from_data(0));
    process.init_off_heap_msgq();
    let heap_words = process.heap.total_heap_size_words();
    process.inbox.push_message(envelope()).unwrap();

    let message = process.inbox.entries.peek().unwrap();
    assert!(message.data.is_some());
    assert!(!process.heap.owns_term(message.term));
    assert_eq!(process.heap.total_heap_size_words(), heap_words);
    process.collect_heap_roots_objv(arinsal_term::raw::INVALID_HFRAG_PTR, &mut [], &mut [], 0);
    let term = process.inbox.entries.peek().unwrap().term;
    process.remove_message();
    assert_eq!(
        arinsal_term::to_owned(term).unwrap(),
        arinsal_etf::OwnedTerm::Tuple(vec![arinsal_etf::OwnedTerm::Int(17)])
    );
    assert!(process.heap.total_heap_size_words() > heap_words);
}

#[test]
fn on_heap_message_is_a_gc_root_in_the_process_heap() {
    let mut process = Process::new(crate::boot::test_runtime());
    arinsal_sched::Task::init_in_place(&mut process, arinsal_sched::Pid::from_data(0));
    process.inbox.push_message(envelope()).unwrap();

    // The fetched message keeps its fragment until a collection moves it onto the heap.
    // `data.attached != NULL`: the message is not on the heap yet.
    let message = process.inbox.entries.peek().unwrap();
    assert!(message.data.is_some());
    assert!(!process.heap.owns_term(message.term));
    process.collect_heap_roots_objv(arinsal_term::raw::INVALID_HFRAG_PTR, &mut [], &mut [], 0);
    assert_eq!(process.inbox.entries.len(), 1);
    let message = process.inbox.entries.peek().unwrap();
    assert!(message.data.is_none());
    assert!(process.heap.owns_term(message.term));
    process.collect_heap_roots_objv(arinsal_term::raw::INVALID_HFRAG_PTR, &mut [], &mut [], 0);
    let term = process.inbox.entries.peek().unwrap().term;
    process.remove_message();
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
    let mut process = Process::new(crate::boot::test_runtime());
    arinsal_sched::Task::init_in_place(&mut process, arinsal_sched::Pid::from_data(0));
    let before = process.heap.heap_bounds();
    // Force a collection that grows the young heap.
    process.ensure_objv(1 << 14, &mut []);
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
    let mut process = Process::new(crate::boot::test_runtime());
    arinsal_sched::Task::init_in_place(&mut process, arinsal_sched::Pid::from_data(0));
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
    let mut process = Process::new(crate::boot::test_runtime());
    arinsal_sched::Task::init_in_place(&mut process, arinsal_sched::Pid::from_data(0));
    let elements = [
        Term::small(1).unwrap(),
        Term::small(2).unwrap(),
        Term::small(3).unwrap(),
    ];
    let result = TermBuilder::new(&mut process.heap)
        .tuple(&elements)
        .unwrap();
    let expected = arinsal_term::to_owned(result).unwrap();
    let mut roots = [result];
    let stats = process.collect_heap_roots_objv(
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
    arinsal_difftest::start_test_allocators();
    crate::beam_jit_main::beamasm_init();
    use crate::trace::TraceFrameKind;
    for kind in [
        TraceFrameKind::ReturnTrace,
        TraceFrameKind::ExceptionTrace,
        TraceFrameKind::ReturnToTrace,
        TraceFrameKind::CallTraceReturn,
    ] {
        assert_eq!(TraceFrameKind::of(kind.address()), Some(kind));
        assert_eq!(TraceFrameKind::of(kind.address() + 4), None);
    }
}

#[test]
fn check_process_code_sees_the_function_of_a_return_trace_frame() {
    // A return trace frame names its traced function by a pc in it (erts `&mfa`); a purge of
    // that code has to find it.
    let mut process = Process::new(crate::boot::test_runtime());
    arinsal_sched::Task::init_in_place(&mut process, arinsal_sched::Pid::from_data(0));
    let range = (0x4000_usize, 0x5000_usize);
    let stub = crate::trace::TraceFrameKind::ReturnTrace.address();
    assert!(process.heap.reserve_stack(4));
    let words = [
        crate::proc_create::native_continuation_term(stub),
        crate::proc_create::native_continuation_term(0x4468),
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
    fn install(process: &mut Process, pc: u64, current: u64, trace: &[u64]) {
        let mut digits = vec![
            arinsal_beamasm::exc::EXC_ERROR,
            pc,
            current,
            trace.len() as u64 | ((trace.len() as u64) << 32),
        ];
        digits.extend_from_slice(trace);
        let stack = TermBuilder::new(&mut process.heap)
            .pos_bignum_from_digits(&digits)
            .unwrap();
        let ftrace = TermBuilder::new(&mut process.heap).tuple3(stack, Term::NIL, Term::NIL);
        process.heap.abi.exc.freason = arinsal_beamasm::exc::EXC_ERROR;
        process.heap.abi.exc.fvalue = Term::small(1).unwrap().tagged_word();
        process.heap.abi.ftrace = ftrace.tagged_word();
    }

    let mut process = Process::new(crate::boot::test_runtime());
    arinsal_sched::Task::init_in_place(&mut process, arinsal_sched::Pid::from_data(0));
    install(&mut process, 0x4500, 0, &[]);
    assert!(!Process::check_code_roots(
        &mut process.heap,
        |address| address == 0x4500
    ));
    assert_eq!(process.heap.abi.exc.freason, 0);
    assert_eq!(process.heap.abi.exc.fvalue, 0);
    assert_eq!(process.heap.abi.ftrace, 0);

    install(&mut process, 0, 0x4600, &[]);
    assert!(!Process::check_code_roots(
        &mut process.heap,
        |address| address == 0x4600
    ));
    assert_eq!(process.heap.abi.ftrace, 0);

    install(&mut process, 0, 0, &[0x4700]);
    assert!(!Process::check_code_roots(
        &mut process.heap,
        |address| address == 0x4700
    ));
    assert_eq!(process.heap.abi.ftrace, 0);

    // A BIF `ErtsCodeMFA*` in `current` lives in the export table, not the purged module.
    install(&mut process, 0x4500, 0x100, &[0x4501]);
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
    process.set_native_pc(Some(0x7000));
    install(&mut process, 0x4500, 0, &[]);
    let live = process.heap.abi.ftrace;
    assert!(Process::check_code_roots(
        &mut process.heap,
        |address| address == 0x7000
    ));
    assert_eq!(process.heap.abi.ftrace, live);

    process.set_native_pc(None);
    process.heap.abi.ftrace = 0;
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
        .output()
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
    // The native ABI words (erts c_p htop/stop/heap/hend/fcalls/freason) moved into the heap.
    assert!(
        std::mem::size_of::<arinsal_term::ProcessHeap>()
            <= 160
                + std::mem::size_of::<arinsal_term::NativeAbi>()
                + arinsal_term::ProcessHeap::OWNERS_SIZE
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
    type Event = arinsal_sched::Event<Message>;
    type Header = arinsal_term::message::SignalNode<Event>;
    type Node = arinsal_term::message::OwnedSignal<Event>;
    // A message has no value: it is words 1-3 of its node. A signal keeps its data in its
    // own specific structure, so the message type is an uninhabited marker.
    assert_eq!(std::mem::size_of::<Message>(), 0);
    // erl_proc_sig_queue.c (erts_proc_sig_send_dist_spawn_reply) stores the distributed
    // spawn reply in the ErtsMessage trailer. The remaining typed events fit in three words.
    assert_eq!(std::mem::size_of::<arinsal_sched::Signal<Message>>(), 24);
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
    arinsal_difftest::start_test_allocators();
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
    let mut node: super::MessageNode = arinsal_sched::erts_alloc_message_term(term);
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

/// Live `Process` fields the scheduler and native fragments read in the 768-byte erts prefix.
#[test]
fn live_process_fields_in_native_prefix_match_erts() {
    let fields = [
        (
            "schedule_count",
            132usize,
            std::mem::offset_of!(crate::Process, heap.abi.schedule_count),
        ),
        (
            "def_arg_reg[5]",
            184usize,
            super::PROCESS_DEF_ARG_REG5_OFFSET,
        ),
        (
            "next",
            296,
            std::mem::offset_of!(crate::Process, heap.abi.next),
        ),
        ("sig_qs.save", 328, super::PROCESS_SIGQ_SAVE_OFFSET),
        ("state", 624, super::PROCESS_STATE_OFFSET),
        (
            "xstate",
            628,
            std::mem::offset_of!(crate::Process, heap.abi.xstate),
        ),
        (
            "run_queue",
            752,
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
    arinsal_difftest::start_test_allocators();
    let mut qs = Box::<arinsal_term::ErtsSignalPrivQueues>::default();
    let mut queue = super::MessageQueue::default();
    queue.entries.bind(&mut qs);
    queue.init_in_place();
    let term = Term::small(42).expect("small");
    queue.push_back(term);
    let node = queue
        .entries
        .peek_node()
        .expect("a message at the save pointer");
    let save = queue.entries.save_field();
    assert_eq!(queue.entries.first_field(), save);
    let term_at = node.as_ptr() as usize + super::ERTS_MESSAGE_TERM_OFFSET;
    assert_eq!(
        std::ptr::from_ref(&queue.entries.peek().expect("peek").term) as usize,
        term_at
    );
    similar_asserts::assert_eq!(super::PROCESS_SIGQ_FIRST_OFFSET, 312);
    similar_asserts::assert_eq!(super::PROCESS_SIGQ_SAVE_OFFSET, 328);
    similar_asserts::assert_eq!(super::PROCESS_SIGQ_CONT_OFFSET, 344);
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
}
