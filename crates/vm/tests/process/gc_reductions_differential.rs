//! Differential tests for GC reduction charging (`gc_cost`, `erts_garbage_collect`,
//! `erts_garbage_collect_nobump`, `erts_gc_after_bif_call_lhf`, and
//! `erts_garbage_collect_hibernate`) via `process_info(Pid, reductions)` against OTP 29.1.1.

use arinsal_difftest::{CallResult, RefErl};

const MODULE: &str = "gc_reductions_test";

const SOURCE: &str = r#"-module(gc_reductions_test).
-export([run/0, wake/2]).

build(0, Acc) -> Acc;
build(N, Acc) -> build(N - 1, [N | Acc]).

build_tuples(0, Acc) -> Acc;
build_tuples(N, Acc) -> build_tuples(N - 1, [{N, N + 1, N + 2} | Acc]).

gc_loop(0, _Keep, Acc) ->
    lists:reverse(Acc);
gc_loop(N, Keep, Acc) ->
    Trash = build(200, []),
    erlang:yield(),
    {reductions, R0} = process_info(self(), reductions),
    true = erlang:garbage_collect(self(), [{type, minor}]),
    {reductions, R1} = process_info(self(), reductions),
    true = erlang:garbage_collect(),
    {reductions, R2} = process_info(self(), reductions),
    _ = length(Trash),
    gc_loop(N - 1, Keep, [{R1 - R0, R2 - R1} | Acc]).

growth_loop(0, Acc) ->
    Acc;
growth_loop(N, Acc) ->
    Chunk = build_tuples(400, []),
    growth_loop(N - 1, [hd(Chunk) | Acc]).

wake(Me, L) ->
    receive
        go ->
            {reductions, R1} = process_info(self(), reductions),
            Me ! {woke, R1, length(L)}
    end.

run_in_child(Fun) ->
    Self = self(),
    spawn(fun() -> Self ! {done, Fun()} end),
    receive {done, Res} -> Res end.

hibernate_delta(Size) ->
    Me = self(),
    Child = spawn(fun() ->
        L = build(Size, []),
        erlang:yield(),
        {reductions, R0} = process_info(self(), reductions),
        Me ! {ready, self(), R0},
        erlang:hibernate(gc_reductions_test, wake, [Me, L])
    end),
    receive {ready, Child, R0} -> ok end,
    wait_hibernate(Child, 200),
    {reductions, Rh} = process_info(Child, reductions),
    Child ! go,
    receive {woke, R1, Len} -> {Rh - R0, R1 - R0, Len} end.

wait_hibernate(_Pid, 0) ->
    ok;
wait_hibernate(Pid, Attempts) ->
    case process_info(Pid, current_function) of
        {current_function, {gc_reductions_test, wake, 2}} -> ok;
        _ ->
            receive after 1 -> ok end,
            wait_hibernate(Pid, Attempts - 1)
    end.

run() ->
    ExplicitLoop = run_in_child(fun() ->
        process_flag(fullsweep_after, 3),
        Keep = build(600, []),
        Deltas = gc_loop(4, Keep, []),
        {Deltas, length(Keep)}
    end),
    HeapGrowth = run_in_child(fun() ->
        process_flag(fullsweep_after, 2),
        erlang:yield(),
        {reductions, R0} = process_info(self(), reductions),
        A = growth_loop(8, []),
        {reductions, R1} = process_info(self(), reductions),
        B = build_tuples(1500, A),
        {reductions, R2} = process_info(self(), reductions),
        true = erlang:garbage_collect(),
        {reductions, R3} = process_info(self(), reductions),
        {R1 - R0, R2 - R1, R3 - R2, length(B)}
    end),
    MinorPromoteAndShrink = run_in_child(fun() ->
        process_flag(fullsweep_after, 10),
        Keep = build(400, []),
        Drop = build(4000, []),
        _ = length(Drop),
        erlang:yield(),
        {reductions, R0} = process_info(self(), reductions),
        true = erlang:garbage_collect(self(), [{type, minor}]),
        {reductions, R1} = process_info(self(), reductions),
        true = erlang:garbage_collect(self(), [{type, minor}]),
        {reductions, R2} = process_info(self(), reductions),
        true = erlang:garbage_collect(self(), [{type, major}]),
        {reductions, R3} = process_info(self(), reductions),
        {R1 - R0, R2 - R1, R3 - R2, length(Keep)}
    end),
    BifEpilogue = run_in_child(fun() ->
        Bin = binary:copy(<<$x>>, 3000),
        Keep = build(500, []),
        erlang:yield(),
        {reductions, R0} = process_info(self(), reductions),
        L = binary_to_list(Bin),
        {reductions, R1} = process_info(self(), reductions),
        {R1 - R0, length(L) + length(Keep)}
    end),
    HibernateSmall = hibernate_delta(5),
    HibernateLarge = hibernate_delta(2000),
    {ExplicitLoop, HeapGrowth, MinorPromoteAndShrink, BifEpilogue, HibernateSmall, HibernateLarge}.
"#;

#[test]
fn gc_reductions_match_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let CallResult::Ok(expected) = reference.call(MODULE, "run", &[]) else {
        panic!("OTP gc_reductions_test:run/0 failed");
    };
    let actual = vm
        .eval_scheduled_reductions(MODULE, "run", &[], 1, 4_000)
        .unwrap();
    similar_asserts::assert_eq!(expected, actual.term);
}
