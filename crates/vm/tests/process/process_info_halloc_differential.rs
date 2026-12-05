//! `process_info` builds its whole result with one up-front sizing and one allocation per
//! part, so the heap placement and the GC events of the calling process match OTP.
//!
//! A process holds `K` words of live data, calls `process_info` on itself and then collects.
//! When the free heap is smaller than the result, OTP puts each part (the 55 words of the
//! `garbage_collection_info` rows, a 2-tuple, a cons cell) on the heap or whole in a heap
//! fragment. Building the rows cell by cell split a part between the two and moved the heap
//! top and the fragment size, and with them the first collection point and the stack size at
//! it.

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;

const MODULE: &str = "process_info_halloc_differential";
const SOURCE: &str = r#"
-module(process_info_halloc_differential).
-export([probe/0, run/3, remote/0, remote_live/3, fresh_memory/0]).

fresh_memory() ->
    {fresh_memory([]), fresh_memory([{min_heap_size, 512}]), queued_memory()}.

fresh_memory(Options) ->
    Pid = spawn_opt(fun() -> receive stop -> ok end end, Options),
    Sample = process_memory(Pid, 0),
    Pid ! stop,
    Sample.

queued_memory() ->
    Parent = self(),
    Pid = spawn_opt(fun() ->
        self() ! {pending, self()},
        Ref = make_ref(),
        Parent ! {ready, Ref},
        receive {Ref, stop} -> ok end
    end, [{message_queue_data, off_heap}]),
    receive {ready, Ref} -> ok end,
    Sample = process_memory(Pid, 1),
    Pid ! {Ref, stop},
    Sample.

process_memory(Pid, QueueLen) ->
    wait_for_receive(Pid),
    [{heap_size, Heap}, {total_heap_size, Heap}, {message_queue_len, QueueLen},
     {links, []}, {monitors, []}, {monitored_by, []}, {dictionary, []}] =
        process_info(Pid, [heap_size, total_heap_size, message_queue_len,
                           links, monitors, monitored_by, dictionary]),
    {memory, Bytes} = process_info(Pid, memory),
    {Heap, Bytes}.

wait_for_receive(Pid) ->
    case process_info(Pid, status) of
        {status, waiting} -> ok;
        _ -> erlang:yield(), wait_for_receive(Pid)
    end.

probe() ->
    [{Mode, K, one(Mode, K)}
     || Mode <- [list, one, gci, gc, all],
        K <- lists:seq(150, 216, 6)].

one(Mode, K) ->
    Me = self(),
    Tr = spawn(fun() -> col([]) end),
    P = spawn(process_info_halloc_differential, run, [Me, Mode, K]),
    erlang:trace(P, true, [garbage_collection, {tracer, Tr}]),
    P ! go,
    receive {P, done, Info} -> ok end,
    %% trace messages are asynchronous to other senders; trace_delivered/1 is the barrier.
    TD = erlang:trace_delivered(P),
    receive {trace_delivered, P, TD} -> ok end,
    Tr ! {dump, self()},
    receive {ev, L} ->
        {[f(E) || {trace, _, gc_minor_start, _} = E <- L],
         length([E || {trace, _, T, _} = E <- L, T =:= gc_minor_start orelse T =:= gc_major_start]),
         Info}
    end.

f({trace, _, _, I}) ->
    [proplists:get_value(K, I) || K <- [heap_size, heap_block_size, mbuf_size, stack_size]].

col(Acc) ->
    receive
        {dump, From} -> From ! {ev, lists:reverse(Acc)};
        E -> col([E | Acc])
    end.

run(Parent, Mode, K) ->
    receive go -> ok end,
    erlang:garbage_collect(),
    L = lists:duplicate(K div 2, a),
    R = case Mode of
        list -> process_info(self(), [heap_size, total_heap_size, min_heap_size, garbage_collection]);
        one -> process_info(self(), heap_size);
        gci -> process_info(self(), garbage_collection_info);
        gc -> process_info(self(), garbage_collection);
        all -> process_info(self())
    end,
    erlang:garbage_collect(self(), [{type, minor}]),
    Parent ! {self(), done, is_list(R) orelse is_tuple(R)},
    keep(L, R).

keep(L, R) ->
    case erlang:phash2({L, R}) of
        -1 -> ok;
        _ -> ok
    end.

remote() ->
    [remote(Mode, Count) || Mode <- [on_heap, off_heap], Count <- [1, 128]].

remote(Mode, Count) ->
    {Pid, Mon} = spawn_opt(process_info_halloc_differential, remote_live, [self(), Count, Mode],
                          [monitor, {message_queue_data, Mode}, {min_heap_size, 1598}]),
    receive {ready, Pid} -> ok end,
    Bin = binary:copy(<<1, 2, 3, 4>>, 256),
    ExpectedMessages = [{queued, I, [<<I:16>>, Bin]} || I <- lists:seq(1, Count)],
    [Pid ! Msg || Msg <- ExpectedMessages],
    Key = {key, Bin},
    KeyItem = {dictionary, Key},
    Keys = [registered_name, current_function, initial_call, status, messages, message_queue_len,
            links, monitors, monitored_by, dictionary, trap_exit, error_handler, heap_size,
            stack_size, memory, garbage_collection, group_leader, reductions, priority, trace,
            binary, sequential_trace_token, catchlevel, backtrace, last_calls, total_heap_size,
            suspending, min_heap_size, min_bin_vheap_size, max_heap_size, current_location,
            current_stacktrace, message_queue_data, garbage_collection_info, magic_ref,
            fullsweep_after, parent, async_dist, KeyItem, label, priority_messages, KeyItem],
    Info = process_info(Pid, Keys),
    Keys = [K || {K, _} <- Info],
    {KeyItem, Value} = process_info(Pid, KeyItem),
    {messages, ExpectedMessages} = process_info(Pid, messages),
    {memory, Memory} = lists:keyfind(memory, 1, Info),
    {memory, Memory} = process_info(Pid, memory),
    {heap_size, HeapSize} = lists:keyfind(heap_size, 1, Info),
    {heap_size, HeapSize} = process_info(Pid, heap_size),
    {total_heap_size, TotalHeapSize} = lists:keyfind(total_heap_size, 1, Info),
    {total_heap_size, TotalHeapSize} = process_info(Pid, total_heap_size),
    {binary, Binaries} = lists:keyfind(binary, 1, Info),
    true = lists:any(fun({Id, Size, Refs}) ->
                         is_integer(Id) andalso Size =:= byte_size(Bin) andalso Refs > 0
                     end, Binaries),
    Parent = self(),
    {links, [Parent]} = lists:keyfind(links, 1, Info),
    {monitors, [{process, Parent}]} = lists:keyfind(monitors, 1, Info),
    {monitored_by, [Parent]} = lists:keyfind(monitored_by, 1, Info),
    {parent, Parent} = lists:keyfind(parent, 1, Info),
    GL = group_leader(),
    {group_leader, GL} = lists:keyfind(group_leader, 1, Info),
    unlink(Pid),
    exit(Pid, kill),
    receive {'DOWN', Mon, process, Pid, killed} -> ok end,
    true = garbage_collect(),
    {messages, ExpectedMessages} = lists:keyfind(messages, 1, Info),
    [Value, Value] = [V || {K, V} <- Info, K =:= KeyItem],
    Value = [{I, Bin} || I <- lists:seq(1, Count)],
    {label, {reply_label, Bin}} = lists:keyfind(label, 1, Info),
    {dictionary, Dictionary} = lists:keyfind(dictionary, 1, Info),
    true = lists:sort(Dictionary) =:=
        lists:sort([{Key, Value}, {'$process_label', {reply_label, Bin}}]),
    [{K, comparable(K, V)} || {K, V} <- Info].

remote_live(Parent, Count, Mode) ->
    register(process_info_reply_fixture, self()),
    process_flag(trap_exit, true),
    link(Parent),
    monitor(process, Parent),
    Bin = binary:copy(<<1, 2, 3, 4>>, 256),
    put({key, Bin}, [{I, Bin} || I <- lists:seq(1, Count)]),
    put('$process_label', {reply_label, Bin}),
    Table = ets:new(reply_info, [set]),
    Parent ! {ready, self()},
    try remote_wait(Table, Mode) catch _:_ -> ok end.

remote_wait(Table, Mode) ->
    receive {stop, Mode} -> ets:delete(Table) end.

comparable(K, _V) when K =:= parent; K =:= links; K =:= monitors; K =:= monitored_by;
                       K =:= group_leader ->
    true;
comparable(K, V) when K =:= binary; K =:= magic_ref ->
    true = V =/= [],
    true = lists:all(fun({Id, Bytes, Refc}) ->
                         is_integer(Id) andalso is_integer(Bytes) andalso Refc > 0
                     end, V);
comparable(backtrace, V) -> is_binary(V) andalso byte_size(V) > 0;
comparable(K, V) when K =:= memory; K =:= heap_size; K =:= total_heap_size;
                       K =:= stack_size; K =:= reductions ->
    is_integer(V) andalso V > 0;
comparable(garbage_collection_info, V) ->
    [{K, is_integer(N) andalso N >= 0} || {K, N} <- V];
comparable(garbage_collection, V) ->
    [{K, case K of minor_gcs -> is_integer(N) andalso N >= 0; _ -> N end} || {K, N} <- V];
comparable(messages, V) -> length(V);
comparable(dictionary, V) -> length(V);
comparable({dictionary, _}, V) -> length(V);
comparable(_, V) -> V.
"#;

fn render(term: &OwnedTerm) -> String {
    format!("{term:?}")
}

#[test]
fn process_info_memory_counts_the_process_allocation_and_queue() {
    fn snapshot(term: &OwnedTerm) -> ([i64; 3], [i64; 3]) {
        fn sample(term: &OwnedTerm) -> (i64, i64) {
            if let OwnedTerm::Tuple(items) = term
                && let [OwnedTerm::Int(heap), OwnedTerm::Int(bytes)] = items.as_slice()
            {
                return (*heap, *bytes);
            }
            panic!("expected {{heap words, memory bytes}}, got {term:?}");
        }

        if let OwnedTerm::Tuple(samples) = term
            && let [default, enlarged, queued] = samples.as_slice()
        {
            let [
                (default_heap, default_bytes),
                (enlarged_heap, enlarged_bytes),
                (queued_heap, queued_bytes),
            ] = [default, enlarged, queued].map(sample);
            return (
                [default_heap, enlarged_heap, queued_heap],
                [default_bytes, enlarged_bytes, queued_bytes],
            );
        }
        panic!("expected three process memory samples, got {term:?}");
    }

    if arinsal_difftest::reference::otp_root().is_none() {
        eprintln!("erl unavailable; skipping process_info memory differential test");
        return;
    }
    let scheduler_flags = ["+S", "1:1"];
    let reference = RefErl::start_with_erl_args(&scheduler_flags).expect("start reference Erlang");
    let beam = reference
        .compile_named(MODULE, SOURCE, &[])
        .expect("compile memory probe");
    reference.load(MODULE, &beam).expect("load memory probe");
    let expected = match reference.call(MODULE, "fresh_memory", &[]) {
        CallResult::Ok(term) => term,
        other => panic!("reference memory probe failed: {other:?}"),
    };
    let actual = crate::common::peer_eval(
        &scheduler_flags,
        &[&beam],
        &format!("{MODULE}:fresh_memory()"),
    );
    let (otp_heaps, otp_memory) = snapshot(&expected);
    let (vm_heaps, vm_memory) = snapshot(&actual);
    similar_asserts::assert_eq!(vm_heaps, otp_heaps);
    assert!(otp_heaps[1] > otp_heaps[0]);

    let word = std::mem::size_of::<arinsal_term::Term>() as i64;
    let heap_bytes = otp_heaps.map(|heap| heap * word);
    // The first two samples have just a process struct and a heap.
    let otp_process = otp_memory[0] - heap_bytes[0];
    let vm_process = std::mem::size_of::<arinsal_vm::erl_process::Process>() as i64;
    similar_asserts::assert_eq!(otp_memory[1], otp_process + heap_bytes[1]);
    let queue_bytes = otp_memory[2] - otp_process - heap_bytes[2];
    // ERTS charges an ErtsRecvMarker, an ErtsMessage, and the three words of {pending, Pid}.
    similar_asserts::assert_eq!(queue_bytes, 56 + 88 + 3 * word);
    similar_asserts::assert_eq!(
        vm_memory,
        [
            vm_process + heap_bytes[0],
            vm_process + heap_bytes[1],
            vm_process + heap_bytes[2] + queue_bytes,
        ]
    );
}

#[test]
fn process_info_result_placement_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping process_info allocation differential test");
        return;
    };
    let beam = reference
        .compile_named(MODULE, SOURCE, &[])
        .expect("compile probe");
    reference.load(MODULE, &beam).expect("load probe");
    let expected = match reference.call(MODULE, "probe", &[]) {
        CallResult::Ok(term) => term,
        other => panic!("reference probe failed: {other:?}"),
    };
    let actual = crate::common::peer_eval(&[], &[&beam], &format!("{MODULE}:probe()"));
    let (
        OwnedTerm::List { elems: actual, .. },
        OwnedTerm::List {
            elems: expected, ..
        },
    ) = (&actual, &expected)
    else {
        panic!("probe did not return lists");
    };
    similar_asserts::assert_eq!(actual.len(), expected.len());
    let differing: Vec<String> = actual
        .iter()
        .zip(expected)
        .filter(|(left, right)| render(left) != render(right))
        .map(|(left, right)| format!("arinsal {}\n   erl     {}", render(left), render(right)))
        .collect();
    assert!(
        differing.is_empty(),
        "{} of {} cases differ:\n{}",
        differing.len(),
        expected.len(),
        differing.join("\n")
    );
}

#[test]
fn process_info_remote_reply_owns_all_items_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping remote process_info differential test");
        return;
    };
    let beam = reference
        .compile_named(MODULE, SOURCE, &[])
        .expect("compile remote process_info probe");
    reference.load(MODULE, &beam).expect("load probe");
    let expected = match reference.call(MODULE, "remote", &[]) {
        CallResult::Ok(term) => term,
        other => panic!("reference probe failed: {other:?}"),
    };
    let actual = crate::common::peer_eval(&[], &[&beam], &format!("{MODULE}:remote()"));
    similar_asserts::assert_eq!(actual, expected);
}
