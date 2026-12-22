//! `lists:reverse/2` builds the reversed cells in the free young-heap interval
//! (`lists_reverse_onheap`). Each case runs in a fresh process whose filler moves HTOP by every
//! residue modulo four, so the interval ends at every cell position, odd end distances, the
//! `HeapWordsLeft > 8` boundary and the hand-off to the counted `HAlloc` path. Results, tail
//! sharing, errors, GC of the result, a copy to another process and traps with an improper
//! remainder are compared against OTP.

use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;

const MODULE: &str = "lists_reverse_interval";
const SOURCE: &str = r#"
-module(lists_reverse_interval).
-export([interval/0, traps/0]).

head(I) ->
    case I rem 4 of
        0 -> I;
        1 -> {I};
        2 -> <<I:16>>;
        3 -> lit
    end.

input(N, improper) -> lists:foldl(fun(I, Acc) -> [head(I) | Acc] end, improper, lists:seq(1, N));
input(N, _) -> [head(I) || I <- lists:seq(1, N)].

tail(_, nil) -> [];
tail(_, atom) -> tail_atom;
tail(Input, shared) -> Input;
tail(_, improper) -> [].

frame([{M, F, Args, _} | _]) -> {M, F, [erlang:phash2(A) || A <- Args]}.

drop(0, L) -> L;
drop(N, [_ | T]) -> drop(N - 1, T).

digest(V) when length(V) > 300 -> {length(V), erlang:phash2(V)};
digest(V) -> V.

child(Parent, Filler, N, Kind) ->
    Input = input(N, Kind),
    Pad = erlang:make_tuple(Filler + 1, 0),
    Tail = tail(Input, Kind),
    Result =
        try lists:reverse(Input, Tail) of
            V ->
                Same = erts_debug:same(drop(N, V), Tail),
                erlang:garbage_collect(),
                {ok, digest(V), Same}
        catch
            C:R:St -> {C, R, frame(St)}
        end,
    Parent ! {self(), Result, tuple_size(Pad)}.

one(Filler, N, Kind, MinHeap) ->
    Parent = self(),
    {Pid, Ref} = spawn_opt(fun() -> child(Parent, Filler, N, Kind) end,
                           [monitor, {min_heap_size, MinHeap}]),
    receive
        {Pid, Result, _} -> erlang:demonitor(Ref, [flush]), Result;
        {'DOWN', Ref, process, Pid, Why} -> {down, Why}
    end.

interval() ->
    Lengths = lists:seq(0, 9) ++ [16, 17, 18, 19, 32, 33, 34, 35, 39, 40, 41, 59, 60, 61, 119, 120, 121, 241],
    [{F, N, K, H, one(F, N, K, H)}
     || H <- [233, 376],
        F <- lists:seq(0, 23),
        N <- Lengths,
        K <- [nil, atom, shared, improper]].

%% Long inputs trap and hand off to HAlloc; an improper remainder raises after resumption
%% with the trap's arguments.
traps() ->
    [{N, K, one(F, N, K, 233)}
     || N <- [6000, 6001, 6002, 6003, 100000, 100001],
        F <- [0, 1, 2, 3],
        K <- [nil, shared, improper]] ++
    [{N, improper, one(0, N, improper, 233)} || N <- [400000, 400001]].
"#;

fn run_both(function: &str) {
    let reference = RefErl::start().expect("OTP 29 reference");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let expected = reference.call(MODULE, function, &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled(MODULE, function, &[], 1).unwrap();
    assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn reverse_heap_interval_and_roots() {
    run_both("interval");
}

#[test]
fn reverse_heap_interval_traps() {
    run_both("traps");
}
