//! Beyond erts: body recursion that builds a list, run as a loop (`cons_loop.rs`).
//!
//! The compiler thread installs regions for list-building body recursions (`tier2_sync`) and
//! compares against erl
//! 29.1.1, per call in a fresh process: the result, exceptions with stack traces, the reductions
//! charged and the process's `heap_size`, `stack_size` and `minor_gcs` after it. The functions: a
//! list comprehension (whose `bad_generator` path builds a tuple), two base clauses, a base clause
//! returning an argument, a skipped element as a self tail call, base clauses that tail-call a
//! local and a remote function, `lev:row_body/5`, and `lists:map/2` (the fun call on its descent
//! keeps it out). The cases: lists that yield mid-loop many times, atoms, floats, bignums and
//! max-small overflows in the list, improper tails, length mismatches (`function_clause` at depth),
//! `max_heap_size` kill points across the boundary on two functions, `call_count` before and during
//! a loop, and `process_info/2` of a loop at every point it schedules out.

const CONS_SOURCE: &str = r#"
-module(tier2_cons).
-export([run/0, call/2, fin/2, lc/1, two/2, cat/2, filt/1, row_body/5, cells/5, map/1,
         tail/1,
         heap_kill/3, counted/1, traced_mid/1, run_yields/0, yields/2, raising/1]).

%% `[X * 2 || X <- L]`: the comprehension's function is the loop.
lc(L) -> [X * 2 || X <- L].

%% Two base clauses.
two([], _) -> [];
two(_, []) -> [];
two([A | As], [B | Bs]) -> [A + B | two(As, Bs)].

%% The base clause returns an argument.
cat([], L) -> L;
cat([H | T], L) -> [H | cat(T, L)].

%% A skipped element is a self tail call.
filt([]) -> [];
filt([H | T]) when H > 0 -> [H | filt(T)];
filt([_ | T]) -> filt(T).

%% Base clauses that tail-call a local and a remote function, as `beam_clean:move_out_funs_is/1`:
%% erts' callee returns through the frames of the elements before it.
tail([{local, X} | T]) -> fin(X, T);
tail([{remote, X} | T]) -> ?MODULE:fin(X, T);
tail([H | T]) -> [H | tail(T)];
tail([]) -> [].

fin(X, T) -> {X, length(T)}.

%% A base clause whose tail-called function raises: the exception passes the frames of every
%% element before it, rebuilt from the cells.
raising([{raise, X} | T]) -> fin(X, T);
raising([H | T]) -> [H | raising(T)];
raising([]) -> [].

%% As in crates/vm/tests/fixtures/lev.erl.
row_body(_Ca, [], [], _Diag, _Left) -> [];
row_body(Ca, [Cb | Bs], [Up | Prev], Diag, Left) ->
    Cost = if Ca =:= Cb -> 0; true -> 1 end,
    V = min(min(Up + 1, Left + 1), Diag + Cost),
    [V | row_body(Ca, Bs, Prev, Up, V)].

%% An argument (`Diag`) that one branch hands to the join as it is and the other changes.
cells(_, [], _, _, _) -> [];
cells(C, [X | Xs], Diag, [U | Up], Left) ->
    S = if C =:= X -> Diag; true -> Diag + 1 end,
    V = min(S, min(U, Left) + 1),
    [V | cells(C, Xs, U, Up, V)].

%% `lists:map/2` calls the fun on the descent: not a loop, the baseline as before.
map(L) -> lists:map(fun(X) -> X * 2 end, L).

strip(St) -> [{M, F, A, proplists:get_value(line, Loc)} || {M, F, A, Loc} <- St].

%% One call in a fresh process: its result or exception, the reductions it charged and the
%% heap it leaves.
call(F, Args) ->
    Self = self(),
    {Pid, Ref} = spawn_opt(fun() ->
        {reductions, R0} = process_info(self(), reductions),
        Res = try {ok, erlang:phash2(apply(?MODULE, F, Args))}
              catch C:E:St -> {C, E, strip(St)}
              end,
        [{reductions, R1}, {heap_size, H}, {stack_size, S}, {garbage_collection, G}] =
            process_info(self(), [reductions, heap_size, stack_size, garbage_collection]),
        Self ! {self(), Res, {reductions, R1 - R0}, H, S, proplists:get_value(minor_gcs, G)}
    end, [monitor]),
    receive
        {Pid, Res, Reds, H, S, Gcs} ->
            receive {'DOWN', Ref, _, _, _} -> ok end,
            {F, Res, Reds, H, S, Gcs};
        {'DOWN', Ref, _, _, Why} ->
            {F, down, Why}
    end.

%% `max_heap_size` kills the loop where erts' frames and heap reach the limit.
heap_kill(F, Size, Len) ->
    L = lists:seq(1, Len),
    Args = case F of
        cat -> [L, []];
        row_body -> [$c, [I rem 26 + $a || I <- L], L, 0, 1]
    end,
    {Pid, Ref} = spawn_opt(fun() ->
        process_flag(max_heap_size, #{size => Size, kill => true, error_logger => false}),
        _ = apply(?MODULE, F, Args),
        exit(done)
    end, [monitor]),
    receive {'DOWN', Ref, process, Pid, Why} -> Why end.

%% `call_count` set on the loop: every element is a call.
counted(N) ->
    L = lists:seq(1, N),
    erlang:trace_pattern({?MODULE, cat, 2}, true, [call_count]),
    R = length(cat(L, [])),
    {call_count, C} = erlang:trace_info({?MODULE, cat, 2}, call_count),
    erlang:trace_pattern({?MODULE, cat, 2}, false, [call_count]),
    {R, C}.

%% `call_count` set while the loop runs in another process: erts counts the calls after the
%% pattern took effect, which depends on timing; the result and a count in range are compared.
traced_mid(N) ->
    L = lists:seq(1, N),
    Self = self(),
    P = spawn(fun() -> receive go -> ok end, Self ! {len, length(cat(L, []))} end),
    P ! go,
    erlang:trace_pattern({?MODULE, cat, 2}, true, [call_count]),
    Len = receive {len, X} -> X end,
    {call_count, C} = erlang:trace_info({?MODULE, cat, 2}, call_count),
    erlang:trace_pattern({?MODULE, cat, 2}, false, [call_count]),
    {Len, is_integer(C) andalso C =< N + 1}.

run() ->
    Max = (1 bsl 59) - 1,
    Big = lists:seq(1, 30000),
    Neg = [case I rem 3 of 0 -> -I; _ -> I end || I <- Big],
    Prev = lists:seq(0, 20000),
    Bs = [I rem 26 + $a || I <- lists:seq(1, 20000)],
    Cases = [{lc, [Big]}, {lc, [[1, 2, a, 4]]}, {lc, [[1, 2 | 3]]}, {lc, [[1.5, 2]]},
             {lc, [[1 bsl 70, 1]]}, {lc, [[Max, 1]]}, {lc, [Big ++ [foo]]}, {lc, [[]]},
             {two, [Big, Big]}, {two, [Big, lists:sublist(Big, 9000)]}, {two, [[1, a], [2, 3]]},
             {two, [[1, 2 | x], [1, 2, 3]]}, {two, [Big ++ [Max], Big ++ [Max]]},
             {cat, [Big, [x]]}, {cat, [[1, 2 | b], []]}, {cat, [lists:seq(1, 9000), done]},
             {cat, [[], y]},
             {filt, [Neg]}, {filt, [[1, -1, a, 2 | z]]}, {filt, [[-1, -2]]},
             {row_body, [$c, Bs, tl(Prev), 0, 1]},
             {row_body, [$c, lists:sublist(Bs, 5000), lists:sublist(tl(Prev), 5000), 0, 1]},
             {row_body, [$c, Bs, lists:sublist(tl(Prev), 10000), 0, 1]},
             {row_body, [$c, "abc", [1, foo, 3], 0, 1]},
             {row_body, [$c, "abc", [1, 2.5, 3], 0, 1]},
             {row_body, [$c, "abc", [Max, Max, Max], Max, Max]},
             {row_body, [$c, "abc", [1, 2 | 3], 0, 1]},
             {row_body, [$c, "ab" ++ [1 bsl 70], [1, 2, 3], 0, 1]},
             {row_body, [$c, "ab", [1, 2], 1 bsl 64, 1]},
             {cells, [$c, Bs, 0, tl(Prev), 1]}, {cells, [$c, "cccc", 9, [1, 2, 3, 4], 9]},
             {cells, [$c, "acca", a, [Max, 2.5, b, 1], Max]},
             {map, [Big]}, {map, [[1, a]]},
             {tail, [Big ++ [{local, x} | Big]]}, {tail, [Big ++ [{remote, y}, 1]]},
             {tail, [[{local, x}]]}, {tail, [Big]}, {tail, [[1, 2 | z]]},
             {raising, [Big ++ [{raise, x} | y]]}, {raising, [[{raise, x} | y]]},
             {raising, [lists:seq(1, 5000) ++ [{raise, x} | lists:seq(1, 5000)]]}]
            %% Lists whose loop ends with too few reductions for its returns in a fresh process:
            %% erts makes f of the k returns and schedules out, for every f in 0..k.
            ++ [{cat, [lists:seq(1, N), x]} || N <- lists:seq(1940, 2030) ++ lists:seq(3930, 4010)],
    Calls = [call(F, A) || {F, A} <- Cases],
    Kills = [heap_kill(cat, S, 5000) || S <- lists:seq(42000, 45000, 250)]
            ++ [heap_kill(row_body, S, 5000) || S <- lists:seq(74000, 78000, 250)],
    Counts = [counted(10), counted(30000), traced_mid(300000)],
    {Calls, Kills, Counts}.

%% The state of a loop at every point it schedules out, on one scheduler: the sampler, at high
%% priority, traces the loop's process scheduling out and reads it before it runs again.
run_yields() ->
    Bs = [I rem 26 + $a || I <- lists:seq(1, 30000)],
    Row = [{30000, row_body, [$c, Bs, lists:seq(1, 30000), 0, 1]},
           {30000, cat, [lists:seq(1, 30000), []]}, {30000, lc, [lists:seq(1, 30000)]}],
    %% In this harness 1814 elements are the most whose returns all fit erts' first slice, and
    %% from 3634 on the slice ends in the descent: around the first boundary the loop ends with
    %% f = k, k - 1, ... of its k returns possible, around the second with f = ..., 1, 0.
    Ends = [{N, cat, [lists:seq(1, N), x]}
            || N <- lists:seq(1800, 1830) ++ lists:seq(3595, 3640)],
    Old = erlang:system_flag(schedulers_online, 1),
    Res = [{F, N, yields(F, Args)} || {N, F, Args} <- Row ++ Ends],
    erlang:system_flag(schedulers_online, Old),
    Res.

yields(F, Args) ->
    Self = self(),
    {W, Ref} = spawn_opt(fun() ->
        receive go -> ok end,
        Self ! {self(), erlang:phash2(apply(?MODULE, F, Args))}
    end, [monitor]),
    1 = erlang:trace(W, true, [running]),
    Prio = process_flag(priority, high),
    W ! go,
    Samples = collect(W, []),
    process_flag(priority, Prio),
    receive {'DOWN', Ref, _, _, _} -> ok end,
    Samples.

collect(W, Acc) ->
    receive
        {trace, W, out, Mfa} ->
            case process_info(W, [stack_size, current_stacktrace, heap_size, reductions]) of
                undefined ->
                    collect(W, Acc);
                [{stack_size, S}, {current_stacktrace, St}, {heap_size, H}, {reductions, R}] ->
                    collect(W, [{Mfa, S, strip(St), H, {reductions, R}} | Acc])
            end;
        {trace, W, in, _} ->
            collect(W, Acc);
        {W, Hash} ->
            {Hash, lists:reverse(Acc)}
    end.
"#;

/// The loops `tier2_sync` makes hot; the compiler thread installs a region for each.
const LOOPS: &str = "[{tier2_cons, F, A} || {F, A} <- [{'-lc/1-lc$^0/1-0-', 1}, {two, 2}, \
                     {cat, 2}, {filt, 1}, {row_body, 5}, {cells, 5}, {tail, 1}, \
                     {raising, 1}]]";

const INSTALLED: [&str; 8] = [
    "tier2_cons:-lc/1-lc$^0/1-0-/1",
    "tier2_cons:two/2",
    "tier2_cons:cat/2",
    "tier2_cons:filt/1",
    "tier2_cons:row_body/5",
    "tier2_cons:cells/5",
    "tier2_cons:tail/1",
    "tier2_cons:raising/1",
];

/// A loop's state at every point it schedules out equals erl's: the stack size, the current
/// stack trace, the heap size and the reductions, on rows that schedule out inside the loop,
/// at its end with `f` of `k` returns made for every `f` in `0..=k`, and in the returns.
#[test]
fn tier2_cons_loop_yields_match_erl() {
    crate::tier2_erl::Tier2Diff {
        sources: &[("tier2_cons", CONS_SOURCE)],
        flags: &[],
        hot: LOOPS,
        expr: "tier2_cons:run_yields()",
    }
    .assert_matches_erl(&INSTALLED);
}

const LONG_SCHEDULE_SOURCE: &str = r#"
-module(tier2_lsched).
-export([run/0, cat/2]).

cat([], L) -> L;
cat([H | T], L) -> [H | cat(T, L)].

%% The worker's last slice starts where the loop's returns last scheduled out, finishes them
%% and fills a large tuple on its preallocated heap before it waits: `long_schedule` reports
%% that slice with `in` at the loop's function.
run() ->
    Seq = lists:seq(1, 30000),
    erlang:system_monitor(self(), [{long_schedule, 5}]),
    {W, Ref} = spawn_opt(fun() ->
        L = cat(Seq, []),
        T = erlang:make_tuple(12000000, 0),
        receive stop -> {length(L), tuple_size(T)} end
    end, [monitor, {min_heap_size, 13000000}]),
    Slice = last_slice(W),
    erlang:system_monitor(undefined),
    W ! stop,
    receive {'DOWN', Ref, _, _, _} -> ok end,
    Slice.

%% The `in` and `out` of the worker's slice that ends in its `receive`.
last_slice(W) ->
    receive
        {monitor, W, long_schedule, Info} ->
            case lists:keyfind(out, 1, Info) of
                {out, {?MODULE, cat, 2}} -> last_slice(W);
                Out -> {lists:keyfind(in, 1, Info), Out}
            end
    after 30000 -> none
    end.
"#;

/// `long_schedule` names the function of the code a slice started in, also when the slice
/// started at a region's resume point.
#[test]
fn tier2_cons_loop_long_schedule_in_matches_erl() {
    crate::tier2_erl::Tier2Diff {
        sources: &[("tier2_lsched", LONG_SCHEDULE_SOURCE)],
        flags: &[],
        hot: "[{tier2_lsched, cat, 2}]",
        expr: "tier2_lsched:run()",
    }
    .assert_matches_erl(&["tier2_lsched:cat/2"]);
}

/// Region loops equal erl on results, exceptions, stack traces, reductions, heap and stack
/// sizes, collections, `max_heap_size` kills and `call_count`.
#[test]
fn tier2_cons_loops_match_erl() {
    crate::tier2_erl::Tier2Diff {
        sources: &[("tier2_cons", CONS_SOURCE)],
        flags: &[],
        hot: LOOPS,
        expr: "tier2_cons:run()",
    }
    .assert_matches_erl(&INSTALLED);
}
