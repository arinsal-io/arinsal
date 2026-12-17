//! A BIF epilogue collects at most once, compared with erts.
//!
//! erts decides in `erts_gc_after_bif_call_lhf` whether a BIF result needs a collection: heap
//! fragments larger than the free young area and an off-heap binary overhead above the virtual
//! binary heap limit are one test and one collection. `ets:lookup/2` of a row holding a long
//! list and a large reference-counted binary returns both in one fragment, so each call finds
//! both conditions at once.

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use similar_asserts::assert_eq;

const MODULE: &str = "gc_bif_epilogue_once";
const ROUNDS: i64 = 20;
const SOURCE: &str = r#"
-module(gc_bif_epilogue_once).
-export([both/0, fragments/0, binary_lists/0, queued_roots/0]).

both() -> measure(4000, 500000).

fragments() -> measure(4000, 0).

%% Every round collects explicitly and then looks the row up, so the lookup epilogue is the
%% only other collection. The result is the collections beyond the explicit ones.
measure(Length, Size) ->
    Table = ets:new(rows, []),
    true = ets:insert(Table, {1, lists:seq(1, Length), binary:copy(<<1>>, Size)}),
    true = erlang:garbage_collect(),
    {C0, _, _} = erlang:statistics(garbage_collection),
    Sum = loop(20, Table, 0),
    {C1, _, _} = erlang:statistics(garbage_collection),
    true = Sum >= 0,
    C1 - C0 - 20.

loop(0, _, Acc) -> Acc;
loop(N, Table, Acc) ->
    true = erlang:garbage_collect(),
    [{1, List, Bin}] = ets:lookup(Table, 1),
    loop(N - 1, Table, Acc + length(List) + byte_size(Bin)).

binary_lists() ->
    Parent = self(),
    {Pid, Ref} = spawn_opt(fun() ->
        Bin = binary:copy(<<17, 93>>, 512),
        true = garbage_collect(),
        Parent ! {self(), list_batches(8, Bin, [])}
    end, [monitor, {min_heap_size, 6772}]),
    receive
        {Pid, Result} ->
            erlang:demonitor(Ref, [flush]),
            Result;
        {'DOWN', Ref, process, Pid, Reason} ->
            error(Reason)
    end.

list_batches(0, _, Acc) -> lists:reverse(Acc);
list_batches(N, Bin, Acc) ->
    %% Retain results from both ends of the loop across later BIF epilogue collections.
    First = binary_to_list(Bin),
    Last = make_lists(19, Bin),
    {heap_size, Heap} = process_info(self(), heap_size),
    {garbage_collection, GC} = process_info(self(), garbage_collection),
    First = Last,
    Bin = list_to_binary(First),
    list_batches(N - 1, Bin, [{Heap, proplists:get_value(minor_gcs, GC), length(Last)} | Acc]).

make_lists(1, Bin) -> binary_to_list(Bin);
make_lists(N, Bin) ->
    [17, 93 | _] = binary_to_list(Bin),
    make_lists(N - 1, Bin).

queued_roots() ->
    process_flag(message_queue_data, on_heap),
    N = 48,
    lists:foreach(fun(I) -> self() ! {I, [I, I + 1], <<I:16>>} end, lists:seq(1, N)),
    {message_queue_len, N} = process_info(self(), message_queue_len),
    %% The queue exceeds Rootset.def, and the payloads are live only through the queue.
    true = erlang:garbage_collect(self(), [{type, minor}]),
    true = erlang:garbage_collect(self(), [{type, major}]),
    [receive Message -> Message end || _ <- lists:seq(1, N)].
"#;

fn collections(term: &OwnedTerm) -> i64 {
    match term {
        OwnedTerm::Int(value) => *value,
        other => panic!("expected integer, got {other:?}"),
    }
}

fn run(reference: &RefErl, beam: &[u8], function: &str) -> (i64, i64) {
    let expected = match reference.call(MODULE, function, &[]) {
        CallResult::Ok(term) => collections(&term),
        other => panic!("reference {function} failed: {other:?}"),
    };
    let mut vm = crate::common::node();
    crate::common::load_fresh(&mut vm, beam);
    let outcome = vm
        .eval_scheduled(MODULE, function, &[], 1)
        .unwrap_or_else(|error| panic!("Arinsal {function} failed: {error:?}"));
    (expected, collections(&outcome.term))
}

#[test]
fn bif_epilogue_collects_once_with_fragments_and_vheap() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping BIF epilogue collection test");
        return;
    };
    let beam = reference
        .compile_named(MODULE, SOURCE, &[])
        .expect("compile probe");
    reference.load(MODULE, &beam).expect("load probe");
    for function in ["both", "fragments"] {
        let (expected, actual) = run(&reference, &beam, function);
        eprintln!("{function}: erl {expected}, arinsal {actual}");
        assert!(
            (actual - expected).abs() <= 2,
            "{function}: Arinsal {actual} epilogue collections in {ROUNDS} rounds vs OTP {expected}"
        );
        assert!(
            (ROUNDS - 2..=ROUNDS + 2).contains(&actual),
            "{function}: {actual} epilogue collections in {ROUNDS} rounds, one each expected"
        );
    }
}

#[test]
fn binary_lists_survive_epilogue_gc_with_otp_heap_sizes() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping binary-list GC differential test");
        return;
    };
    let beam = reference
        .compile_named(MODULE, SOURCE, &[])
        .expect("compile binary-list GC probe");
    reference.load(MODULE, &beam).expect("load GC probe");
    let expected = match reference.call(MODULE, "binary_lists", &[]) {
        CallResult::Ok(term) => term,
        other => panic!("reference GC probe failed: {other:?}"),
    };
    let mut vm = crate::common::node();
    crate::common::load_fresh(&mut vm, &beam);
    let actual = vm
        .eval_scheduled(MODULE, "binary_lists", &[], 1)
        .expect("Arinsal GC probe")
        .term;
    assert_eq!(actual, expected);
}

#[test]
fn on_heap_queue_survives_when_gc_root_descriptors_outgrow_the_stack_array() {
    let reference = RefErl::start().expect("start Erlang/OTP reference");
    let beam = reference
        .compile_named(MODULE, SOURCE, &[])
        .expect("compile GC rootset probe");
    reference
        .load(MODULE, &beam)
        .expect("load GC rootset probe");
    let expected = match reference.call(MODULE, "queued_roots", &[]) {
        CallResult::Ok(term) => term,
        other => panic!("reference GC rootset probe failed: {other:?}"),
    };
    let mut vm = crate::common::node();
    crate::common::load_fresh(&mut vm, &beam);
    let actual = vm
        .eval_scheduled(MODULE, "queued_roots", &[], 1)
        .expect("Arinsal GC rootset probe")
        .term;
    assert_eq!(actual, expected);
}
