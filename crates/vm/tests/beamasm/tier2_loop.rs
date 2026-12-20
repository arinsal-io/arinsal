//! Beyond erts: the loop head of a self tail call.
//!
//! The compiler thread installs regions for self-recursive loops (`tier2_sync`) and compares, against erl 29.1.1,
//! results, exceptions with stack traces and the reductions each call charges, for loops that run
//! many reduction slices (yielding mid-loop at the loop head), call `erlang:yield/0` inside, are
//! sampled with `process_info/2` from another process while they run, and whose loop phi changes
//! type on the back edge: a small sum that overflows into a bignum or meets a float, an integer
//! counter that leaves the small range, a list tail that turns improper, a tuple of another arity,
//! and entry values of the other type (the loop's entry test fails). A self call through the export
//! (`?MODULE:ext/2`) loops only while the export resolves to the function: under a global call
//! trace and under `save_calls` every call goes through the export.

const LOOP_SOURCE: &str = r#"
-module(tier2_loop).
-export([run/0, traced/1, saved/1, lsum/2, ints/2, len/2, rev/2, tloop/2, shape/2, yloop/2, ext/2, count/2, upto/2]).

lsum([H | T], S) -> lsum(T, S + H);
lsum([], S) -> S.

ints(0, Acc) -> Acc;
ints(N, Acc) -> ints(N - 1, Acc + N).

len([_ | T], N) -> len(T, N + 1);
len([], N) -> N.

rev([H | T], A) -> rev(T, [H | A]);
rev([], A) -> A.

tloop(0, {A, B}) -> {A, B};
tloop(N, {A, B}) -> tloop(N - 1, {B, A + 1}).

%% The second argument changes type along the loop: integer, list, tuple.
shape(0, X) -> X;
shape(N, X) when is_integer(X) -> shape(N - 1, X + 1);
shape(N, [_ | T]) -> shape(N - 1, T);
shape(N, X) -> shape(N - 1, {X}).

yloop(0, Acc) -> Acc;
yloop(N, Acc) when N rem 1000 =:= 0 -> erlang:yield(), yloop(N - 1, Acc + 1);
yloop(N, Acc) -> yloop(N - 1, Acc + 1).

ext(0, Acc) -> Acc;
ext(N, Acc) -> ?MODULE:ext(N - 1, Acc + 1).

count(0, Acc) -> Acc;
count(N, Acc) -> count(N - 1, Acc + 1).

%% A counter that leaves the small range on the way up.
upto(N, Lim) when N >= Lim -> N;
upto(N, Lim) -> upto(N + 1, Lim).

%% Global call trace on the export the loop calls itself through: every call is traced.
traced(N) ->
    Self = self(),
    P = spawn(fun() -> receive go -> ok end, Self ! {done, ext(N, 0)} end),
    1 = erlang:trace(P, true, [call]),
    1 = erlang:trace_pattern({?MODULE, ext, 2}, true, [global]),
    P ! go,
    R = receive {done, X} -> X end,
    erlang:trace_pattern({?MODULE, ext, 2}, false, [global]),
    %% Every trace message of `P` is in the queue once its delivery is confirmed.
    Delivered = erlang:trace_delivered(P),
    receive {trace_delivered, P, Delivered} -> ok end,
    {R, traces(0)}.

traces(N) ->
    receive {trace, _, call, {?MODULE, ext, [_, _]}} -> traces(N + 1)
    after 0 -> N
    end.

%% `save_calls` runs the process on the save-calls code index: every export call is saved.
saved(N) ->
    Self = self(),
    spawn(fun() ->
        process_flag(save_calls, 4),
        R = ext(N, 0),
        Self ! {saved, R, process_info(self(), last_calls)}
    end),
    receive {saved, R, L} -> {R, L} end.

strip(St) -> [{M, F, A, proplists:get_value(line, Loc)} || {M, F, A, Loc} <- St].

%% One call in a fresh process: its result or exception and the reductions it charged.
call(F, Args) ->
    Self = self(),
    {Pid, Ref} = spawn_opt(fun() ->
        {reductions, R0} = process_info(self(), reductions),
        Res = try {ok, apply(?MODULE, F, Args)}
              catch C:E:St -> {C, E, strip(St)}
              end,
        {reductions, R1} = process_info(self(), reductions),
        Self ! {self(), Res, {reductions, R1 - R0}}
    end, [monitor]),
    receive
        {Pid, Res, Reds} ->
            receive {'DOWN', Ref, _, _, _} -> ok end,
            {F, Res, Reds};
        {'DOWN', Ref, _, _, Why} ->
            {F, down, Why}
    end.

%% Samples a running loop from another process until it ends: the distinct current functions
%% and top stack frames seen (a preempted loop sits at its function entry, as in erts).
watch(F, Args) ->
    P = spawn(?MODULE, F, Args),
    watch(P, [], 0).

%% A process running on another scheduler shows no stack frames, so only the frames of a
%% process seen between slices are kept.
watch(P, Seen, N) ->
    case process_info(P, [current_function, current_stacktrace]) of
        undefined -> {lists:usort([Cf || {Cf, _} <- Seen]),
                      lists:usort([Top || {_, [_] = Top} <- Seen]), N > 0};
        [{current_function, Cf}, {current_stacktrace, St}] ->
            watch(P, [{Cf, strip(lists:sublist(St, 1))} | Seen], N + 1)
    end.

run() ->
    Max = (1 bsl 59) - 1,
    Big = lists:seq(1, 30000),
    Cases = [{lsum, [Big, 0]}, {lsum, [[1, 2, 3, Max, Max, 4], 0]},
             {lsum, [[1, 2, 3.5, 4], 0]}, {lsum, [[1, 2 | 3], 0]}, {lsum, [[1, 2, foo], 0]},
             {lsum, [Big, 1 bsl 70]}, {lsum, [Big, 0.5]}, {lsum, [Big ++ [Max], Max]},
             {lsum, [foo, 0]}, {lsum, [[], foo]},
             {ints, [100000, 0]}, {ints, [10, Max - 20]}, {ints, [10, 1 bsl 64]},
             {ints, [foo, 0]}, {ints, [5, foo]}, {ints, [3, 1.5]},
             {upto, [Max - 5, Max + 5]}, {upto, [1 bsl 64, (1 bsl 64) + 3]},
             {upto, [-Max - 5, -Max + 5]},
             {len, [Big, 0]}, {len, [[a, b | c], 0]}, {len, [[a, b], Max - 1]},
             {len, [Big, foo]},
             {rev, [Big, []]}, {rev, [[1 | 2], []]}, {rev, [Big, foo]},
             {tloop, [20000, {0, 0}]}, {tloop, [10, {a, b}]}, {tloop, [10, {1, 2, 3}]},
             {tloop, [3, foo]}, {tloop, [10, {Max - 3, Max - 3}]},
             {shape, [10, [1, 2, 3]]}, {shape, [5, 1]}, {shape, [6, [a | b]]},
             {shape, [4, {x}]}, {shape, [10, Max - 4]},
             {yloop, [20000, 0]}, {yloop, [20000, Max - 10]},
             {ext, [30000, 0]}, {ext, [10, foo]},
             {count, [200000, 0]}],
    Calls = [call(F, A) || {F, A} <- Cases],
    Watches = [watch(count, [3000000, 0]), watch(lsum, [lists:seq(1, 300000), 0])],
    Exports = [traced(100), saved(100)],
    {Calls, Watches, Exports}.
"#;

/// Region loops, installed by the compiler thread, equal erl on results, exceptions, stack
/// traces, reductions and what `process_info/2` sees while they run.
#[test]
fn tier2_loop_heads_match_erl() {
    let loops = [
        "lsum/2", "ints/2", "len/2", "rev/2", "tloop/2", "shape/2", "yloop/2", "ext/2", "count/2",
        "upto/2",
    ]
    .map(|fa| format!("tier2_loop:{fa}"));
    crate::tier2_erl::Tier2Diff {
        sources: &[("tier2_loop", LOOP_SOURCE)],
        flags: &[],
        hot: "[{tier2_loop, F, A} || {F, A} <- [{lsum, 2}, {ints, 2}, {len, 2}, {rev, 2}, \
              {tloop, 2}, {shape, 2}, {yloop, 2}, {ext, 2}, {count, 2}, {upto, 2}]]",
        expr: "tier2_loop:run()",
    }
    .assert_matches_erl(&loops.each_ref().map(String::as_str));
}
