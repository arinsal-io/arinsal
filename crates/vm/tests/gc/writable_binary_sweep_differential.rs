//! erl_gc.c sweep_off_heap on `p->wrt_bins`: writable binaries shrink with the erts margins
//! and an emasculated (pinned) one moves onto the refc list, both visible through
//! `process_info(self(), binary)` sizes and order.

use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;

const MODULE: &str = "writable_binary_sweep_differential";
const SOURCE: &str = r#"
-module(writable_binary_sweep_differential).
-export([one_active/0, pinned/0, many/0, mixed/0]).
build(0, Acc) -> Acc;
build(N, Acc) -> build(N - 1, <<Acc/binary, N:8>>).
info() -> [S || {_, S, _} <- element(2, process_info(self(), binary))].
in_proc(F) ->
    Parent = self(),
    {Pid, Ref} = spawn_monitor(fun() -> Parent ! {self(), F()} end),
    receive {Pid, R} -> receive {'DOWN', Ref, _, _, _} -> R end end.
%% one writable: active at first GC, then an inactive candidate (20% left)
one_active() -> in_proc(fun one_active_/0).
one_active_() ->
    B = build(300, <<>>),
    I0 = info(),
    erlang:garbage_collect(), I1 = info(),
    erlang:garbage_collect(), I2 = info(),
    erlang:garbage_collect(), I3 = info(),
    {byte_size(B), I0, I1, I2, I3}.
%% a pinned (emasculated) binary moves to the refc list; a fresh refc binary orders it
pinned() -> in_proc(fun pinned_/0).
pinned_() ->
    A = build(300, <<>>),
    <<_:8, _/binary>> = A,  % match pins it
    C = binary:copy(<<1>>, 100),
    W = build(500, <<>>),
    I0 = info(),
    erlang:garbage_collect(), I1 = info(),
    erlang:garbage_collect(), I2 = info(),
    {byte_size(A), byte_size(C), byte_size(W), I0, I1, I2}.
%% more than ten inactive candidates: no margin left
many() -> in_proc(fun many_/0).
many_() ->
    L = [build(100 + K, <<>>) || K <- lists:seq(1, 12)],
    erlang:garbage_collect(), I1 = info(),
    erlang:garbage_collect(), I2 = info(),
    {length(L), I1, I2}.
%% one active writer among candidates: the rest shrink fully
mixed() -> in_proc(fun mixed_/0).
mixed_() ->
    L = [build(100 + K, <<>>) || K <- lists:seq(1, 3)],
    erlang:garbage_collect(),
    W = build(400, <<>>),
    erlang:garbage_collect(), I1 = info(),
    erlang:garbage_collect(), I2 = info(),
    {length(L), byte_size(W), I1, I2}.
"#;

#[test]
fn writable_binaries_shrink_and_move_like_erts() {
    const FUNCTIONS: [&str; 4] = ["one_active", "pinned", "many", "mixed"];
    let reference = RefErl::start().expect("OTP 29.1.1");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let expected = FUNCTIONS.map(|function| reference.call(MODULE, function, &[]));
    drop(reference);
    let mut vm = crate::common::node();
    crate::common::load_fresh(&mut vm, &beam);
    for (function, expected) in FUNCTIONS.into_iter().zip(expected) {
        let actual = vm
            .eval_scheduled(MODULE, function, &[], 1)
            .map(|outcome| CallResult::Ok(outcome.term))
            .unwrap_or_else(|error| CallResult::TransportError(format!("{error:?}")));
        assert_eq!(expected, actual, "{function}");
    }
}
