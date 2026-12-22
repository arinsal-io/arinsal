//! The reductions of a process exit, against OTP 29.1.1. erl_process.c: erts_do_exit_process
//! charges `BUMP_REDS(p, 100)`; erts_continue_exit_process then runs on a local budget, so an
//! exit that finishes in one slice charges nothing more, and one that does not yields where
//! that budget ends.

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;

const MODULE: &str = "exit_reductions_test";

const SOURCE: &str = r#"-module(exit_reductions_test).
-export([per_exit/0, per_exit_with_timers/0, yield_points/0, slices/0, port_demonitor/0]).

per_exit() ->
    per_exit(500, fun() -> ok end).

%% 20 BIF timers are 1600 reductions of the exit's budget and none of the scheduler's.
per_exit_with_timers() ->
    per_exit(200, fun() -> set_timers(20) end).

per_exit(N, Setup) ->
    Self = self(),
    Ps = [spawn(fun() -> Setup(), Self ! ready, receive go -> ok end end)
          || _ <- lists:seq(1, N)],
    [receive ready -> ok end || _ <- Ps],
    wait(30),
    {A, _} = statistics(reductions),
    [P ! go || P <- Ps],
    wait(50),
    {B, _} = statistics(reductions),
    (B - A + N * 5) div (N * 10).

wait(Ms) -> receive after Ms -> ok end.

%% The smallest count of each resource that makes the exit yield. The timers and tables
%% variants move the point where the monitors that follow them run out of budget.
yield_points() ->
    [first_yield(fun monitors/1, 0, 5000),
     first_yield(fun links/1, 0, 5000),
     first_yield(fun(N) -> timers(N) end, 0, 100),
     first_yield(fun(N) -> both(timers(20), monitors(N)) end, 0, 5000),
     first_yield(fun(N) -> both(tables(20), monitors(N)) end, 0, 5000)].

%% The yields of exits that need several slices.
slices() ->
    [yields(monitors(8000)), yields(monitors(20000)),
     yields(timers(60)), yields(timers(500)),
     yields(tables(10)), yields(tables(200)), yields(tables(1000))].

first_yield(_, Lo, Hi) when Hi - Lo =< 1 -> Hi;
first_yield(F, Lo, Hi) ->
    Mid = (Lo + Hi) div 2,
    case yields(F(Mid)) of
        0 -> first_yield(F, Mid, Hi);
        _ -> first_yield(F, Lo, Mid)
    end.

%% `out_exiting` events: the times the exit continuation was scheduled out unfinished.
yields(Setup) ->
    Self = self(),
    Idle = spawn(fun() -> receive stop -> ok end end),
    P = spawn(fun() -> Setup(Idle), Self ! ready, receive go -> ok end end),
    receive ready -> ok end,
    1 = erlang:trace(P, true, [running, exiting]),
    MRef = monitor(process, P),
    P ! go,
    receive {'DOWN', MRef, _, _, _} -> ok end,
    TRef = erlang:trace_delivered(P),
    receive {trace_delivered, P, TRef} -> ok end,
    Yields = count_yields(P, 0),
    exit(Idle, kill),
    Yields.

count_yields(P, N) ->
    receive
        {trace, P, out_exiting, _} -> count_yields(P, N + 1);
        {trace, P, out_exited, _} -> N;
        {trace, P, _, _} -> count_yields(P, N)
    end.

both(A, B) -> fun(Idle) -> A(Idle), B(Idle) end.
monitors(N) -> fun(Idle) -> repeat(fun() -> monitor(process, Idle) end, N) end.
links(N) -> fun(_) -> repeat(fun() -> spawn_link(fun() -> receive stop -> ok end end) end, N) end.
timers(N) -> fun(_) -> set_timers(N) end.
set_timers(N) -> repeat(fun() -> erlang:send_after(1000000, self(), x) end, N).
tables(N) -> fun(_) -> repeat(fun() -> ets:new(t, []) end, N) end.

repeat(_, 0) -> ok;
repeat(F, N) -> F(), repeat(F, N - 1).

%% `erts_port_demonitor` charges the demonitoring process for an immediate port call.
port_demonitor() ->
    Port = open_port({spawn, "cat"}, []),
    Ref = monitor(port, Port),
    {reductions, A} = process_info(self(), reductions),
    true = demonitor(Ref),
    {reductions, B} = process_info(self(), reductions),
    port_close(Port),
    B - A.
"#;

fn both(function: &str) -> (OwnedTerm, OwnedTerm) {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let CallResult::Ok(expected) = reference.call(MODULE, function, &[]) else {
        panic!("OTP {function} failed");
    };
    let actual = vm
        .eval_scheduled_reductions(MODULE, function, &[], 1, 4_000)
        .unwrap();
    (expected, actual.term)
}

/// Tens of reductions per exit. The `go` that wakes a process costs it 4 reductions less than
/// in OTP (docs/runtime/direct-signals.md), which may round down by one.
fn assert_tens_per_exit(function: &str) {
    let (OwnedTerm::Int(expected), OwnedTerm::Int(actual)) = both(function) else {
        panic!("{function} returns an integer");
    };
    assert!(expected >= 10);
    assert!(
        (expected - 1..=expected).contains(&actual),
        "{function}: OTP {expected}, Arinsal {actual}"
    );
}

#[test]
fn exit_reductions_match_otp() {
    assert_tens_per_exit("per_exit");
}

#[test]
fn exit_budget_is_not_charged_to_the_scheduler() {
    assert_tens_per_exit("per_exit_with_timers");
}

#[test]
fn exit_first_yield_points_match_otp() {
    let (expected, actual) = both("yield_points");
    similar_asserts::assert_eq!(expected, actual);
}

#[test]
fn exit_yield_counts_match_otp() {
    let (expected, actual) = both("slices");
    similar_asserts::assert_eq!(expected, actual);
}

#[test]
fn port_demonitor_charges_the_caller() {
    let (expected, actual) = both("port_demonitor");
    similar_asserts::assert_eq!(expected, actual);
}
