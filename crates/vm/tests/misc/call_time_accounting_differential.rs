//! Call time and call memory accounting (`beam_bp.c`) matches OTP: the per-process hashes,
//! the per-session `process_breakpoint_trace_t` of a process and `trace:info` while counting.

use arinsal_difftest::{CallResult, RefErl};

const MODULE: &str = "call_time_accounting_diff";
const SOURCE: &str = r#"
-module(call_time_accounting_diff).
-export([many_processes/0, two_sessions/0, info_while_counting/0, pause_restart/0,
         memory_sessions/0, destroy_while_counting/0]).

leaf(X) -> X.
down(0) -> 0;
down(N) -> leaf(N), 1 + down(N - 1).
loop(0) -> ok;
loop(N) -> leaf(N), loop(N - 1).
alloc(N) -> lists:duplicate(N, N).

session() ->
    Tracer = spawn(fun Idle() -> receive _ -> Idle() end end),
    trace:session_create(call_time_accounting_diff, Tracer, []).

counts(Session, MFA, Key) ->
    case trace:info(Session, MFA, Key) of
        {Key, List} when is_list(List) -> lists:sort([{element(1, T), element(2, T)} || T <- List]);
        Other -> Other
    end.

%% More processes than the initial 32 buckets of a scheduler's hash: rehash, probing and the
%% merge of the per-scheduler hashes.
many_processes() ->
    S = session(),
    MFA = {call_time_accounting_diff, leaf, 1},
    1 = trace:function(S, MFA, true, [call_time]),
    Me = self(),
    Pids = [spawn(fun() ->
                          receive go -> ok end,
                          loop(I),
                          erlang:yield(),
                          down(I),
                          Me ! {done, self()},
                          receive stop -> ok end
                  end) || I <- lists:seq(1, 200)],
    [1 = trace:process(S, P, true, [call]) || P <- Pids],
    [P ! go || P <- Pids],
    [receive {done, P} -> ok end || P <- Pids],
    Counted = counts(S, MFA, call_time),
    Expected = lists:sort([{P, 2 * I} || {I, P} <- lists:zip(lists:seq(1, 200), Pids)]),
    1 = trace:function(S, MFA, false, [call_time]),
    [P ! stop || P <- Pids],
    trace:session_destroy(S),
    {length(Counted), Counted =:= Expected}.

%% Two sessions on one function, tracing different functions of one process.
two_sessions() ->
    A = session(),
    B = session(),
    1 = trace:function(A, {call_time_accounting_diff, leaf, 1}, true, [call_time]),
    1 = trace:function(A, {call_time_accounting_diff, down, 1}, true, [call_time]),
    1 = trace:function(B, {call_time_accounting_diff, leaf, 1}, true, [call_time]),
    1 = trace:process(A, self(), true, [call]),
    1 = trace:process(B, self(), true, [call]),
    down(50),
    loop(7),
    erlang:yield(),
    1 = trace:process(B, self(), false, [call]),
    down(3),
    Me = self(),
    Result = {[C || {P, C} <- counts(A, {call_time_accounting_diff, leaf, 1}, call_time), P =:= Me],
              [C || {P, C} <- counts(A, {call_time_accounting_diff, down, 1}, call_time), P =:= Me],
              [C || {P, C} <- counts(B, {call_time_accounting_diff, leaf, 1}, call_time), P =:= Me]},
    trace:session_destroy(A),
    trace:session_destroy(B),
    Result.

%% trace:info on active counters swaps in temporary hashes and moves their counts back.
info_while_counting() ->
    S = session(),
    MFA = {call_time_accounting_diff, leaf, 1},
    1 = trace:function(S, MFA, true, [call_time]),
    Me = self(),
    Worker = spawn(fun Work() ->
                           receive
                               {calls, N} -> loop(N), Me ! called, Work();
                               stop -> ok
                           end
                   end),
    1 = trace:process(S, Worker, true, [call]),
    Seen = [begin
                Worker ! {calls, 10},
                receive called -> ok end,
                [{Worker, C}] = counts(S, MFA, call_time),
                C
            end || _ <- lists:seq(1, 5)],
    1 = trace:function(S, MFA, false, [call_time]),
    Worker ! stop,
    trace:session_destroy(S),
    Seen.

pause_restart() ->
    S = session(),
    MFA = {call_time_accounting_diff, leaf, 1},
    1 = trace:function(S, MFA, true, [call_time]),
    1 = trace:process(S, self(), true, [call]),
    Me = self(),
    Count = fun() -> [C || {P, C} <- counts(S, MFA, call_time), P =:= Me] end,
    loop(4),
    First = Count(),
    1 = trace:function(S, MFA, pause, [call_time]),
    loop(5),
    Paused = Count(),
    1 = trace:function(S, MFA, restart, [call_time]),
    Restarted = counts(S, MFA, call_time),
    loop(6),
    Again = Count(),
    trace:session_destroy(S),
    {First, Paused, Restarted, Again}.

%% call_memory and call_time state of one process in two sessions.
memory_sessions() ->
    A = session(),
    B = session(),
    MFA = {call_time_accounting_diff, alloc, 1},
    1 = trace:function(A, MFA, true, [call_memory, call_time]),
    1 = trace:function(B, MFA, true, [call_memory]),
    1 = trace:process(A, self(), true, [call]),
    1 = trace:process(B, self(), true, [call]),
    Lengths = [length(alloc(N)) || N <- [100, 200, 300]],
    Me = self(),
    Words = fun(S) ->
                    {call_memory, List} = trace:info(S, MFA, call_memory),
                    [{C, W} || {P, C, W} <- List, P =:= Me]
            end,
    Result = {Lengths, Words(A), Words(B),
              [C || {P, C} <- counts(A, MFA, call_time), P =:= Me]},
    trace:session_destroy(A),
    trace:session_destroy(B),
    Result.

%% A session destroyed under frames that still name it.
destroy_while_counting() ->
    S = session(),
    Matched = trace:function(S, {call_time_accounting_diff, '_', '_'}, true, [call_time]),
    1 = trace:process(S, self(), true, [call]),
    Result = destroy_below(S, 20),
    {Matched, Result, down(10)}.

destroy_below(S, 0) -> trace:session_destroy(S);
destroy_below(S, N) -> true = destroy_below(S, N - 1), true.
"#;

fn check(function: &str) {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping call time accounting differential test");
        return;
    };
    let beam = reference
        .compile_named(MODULE, SOURCE, &[])
        .expect("compile fixture");
    reference.load(MODULE, &beam).expect("load reference");
    let expected = reference.call(MODULE, function, &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load VM fixture");
    let actual = vm
        .eval_scheduled(MODULE, function, &[], 1)
        .unwrap_or_else(|error| panic!("{function}: {error}"));
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term), "{function}");
}

#[test]
fn call_time_counts_of_many_processes_match_erts() {
    check("many_processes");
}

#[test]
fn call_time_counts_of_two_sessions_match_erts() {
    check("two_sessions");
}

#[test]
fn call_time_info_while_counting_matches_erts() {
    check("info_while_counting");
}

#[test]
fn call_time_pause_and_restart_match_erts() {
    check("pause_restart");
}

#[test]
fn call_memory_of_two_sessions_matches_erts() {
    check("memory_sessions");
}

#[test]
fn call_time_session_destroyed_under_traced_frames_matches_erts() {
    check("destroy_while_counting");
}
