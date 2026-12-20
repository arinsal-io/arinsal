//! Beyond erts: heap tests of regions.
//!
//! A region tests once per re-execution span for everything the span builds and, where the
//! baseline `test_heap`'s state is complete, collects from a stub with the baseline's need and
//! `Live` instead of exiting. Against erl 29.1.1 this compares, per list-building loop run in
//! a fresh process with the minimum heap (many collections), the result, the heap and total
//! heap sizes after the loop and the minor collection count; a `max_heap_size`
//! kill mid-loop (reason, report sizes and stack trace); a loop whose heap outgrows the
//! limit of a collection on the normal scheduler (the collection is delayed to a dirty
//! scheduler, `delay_garbage_collection`); and a loop collected by `garbage_collect/1` from
//! another process while it runs.

const HEAP_SOURCE: &str = r#"
-module(tier2_heap).
-export([run/0, log/2, rev/2, acc/2, acc2/2, umap/1, two/2, seq/2]).

rev([H | T], A) -> rev(T, [H | A]);
rev([], A) -> A.

acc([H | T], A) -> acc(T, [H + 1 | A]);
acc([], A) -> A.

acc2([H | T], A) -> acc2(T, [{H, H} | A]);
acc2([], A) -> A.

umap([X | T]) -> [X * 2 | umap(T)];
umap([]) -> [].

%% Two heap tests on one path of an iteration: the first asks for both.
two([H | T], A) ->
    B = [H | A],
    case H of
        0 -> two(T, B);
        _ -> two(T, [{H, H} | B])
    end;
two([], A) -> A.

seq(F, L) -> lists:seq(F, L).

strip(St) -> [{M, F, A, proplists:get_value(line, Loc)} || {M, F, A, Loc} <- St].

gc_state() ->
    [{heap_size, H}, {total_heap_size, Th}, {garbage_collection, Gc}] =
        process_info(self(), [heap_size, total_heap_size, garbage_collection]),
    {H, Th, proplists:get_value(minor_gcs, Gc)}.

%% One run in a fresh process: result digest, heap sizes and collections after. erl's own
%% reductions of a loop that collects large heaps vary from run to run (the reductions of
%% each collection), so they are not compared here; `tier2_loop` compares them.
call(Name, Fun, Opts) ->
    Self = self(),
    {Pid, Ref} = spawn_opt(fun() ->
        Res = try {ok, erlang:phash2(Fun())}
              catch C:E:St -> {C, E, strip(St)}
              end,
        Self ! {self(), Res, gc_state()}
    end, [monitor | Opts]),
    receive
        {Pid, Res, Gc} ->
            receive {'DOWN', Ref, _, _, _} -> ok end,
            {Name, Res, Gc};
        {'DOWN', Ref, _, _, Why} ->
            {Name, down, Why}
    end.

log(Event, #{config := #{pid := Pid}}) -> Pid ! {log, Event}.

%% A loop killed by `max_heap_size` in one of its collections: the exit reason and the
%% report (sizes and the stack trace, which names the loop's `test_heap` line).
mhs(Name, Fun) ->
    Self = self(),
    ok = logger:add_handler(tier2_heap, ?MODULE, #{config => #{pid => Self}}),
    {P, R} = spawn_opt(Fun, [monitor, {max_heap_size, #{size => 30000, kill => true,
                                                         error_logger => true}}]),
    Reason = receive {'DOWN', R, process, P, Rsn} -> Rsn end,
    Report = receive {log, #{msg := {_, [_Pid | Args]}}} ->
                 [case A of
                      [{_, _, _, _} | _] -> strip(A);
                      _ -> A
                  end || A <- Args]
             after 10000 -> no_report
             end,
    ok = logger:remove_handler(tier2_heap),
    {Name, Reason, Report}.

%% A loop collected from another process while it runs: only the result is deterministic.
remote_gc(N) ->
    Self = self(),
    L = lists:seq(1, N),
    P = spawn(fun() -> Self ! {looped, [length(rev(L, [])) || _ <- lists:seq(1, 20)]} end),
    Collected = collect(P, 0),
    receive {looped, Res} -> {Res, Collected > 0} end.

collect(P, N) ->
    case erlang:garbage_collect(P) of
        true -> collect(P, N + 1);
        false -> N
    end.

run() ->
    L = lists:seq(1, 50000),
    Bad = L ++ [foo],
    Floats = [1.5 | L],
    Small = [{min_heap_size, 1}],
    Calls = [call(rev, fun() -> rev(L, []) end, Small),
             call(acc, fun() -> acc(L, []) end, Small),
             call(acc_float, fun() -> acc(Floats, []) end, Small),
             call(acc_badarith, fun() -> acc(Bad, []) end, Small),
             call(acc2, fun() -> acc2(L, []) end, Small),
             call(umap, fun() -> umap(L) end, Small),
             call(two, fun() -> two([0, 1, 0, 2 | L], []) end, Small),
             call(lists_seq, fun() -> seq(1, 50000) end, Small),
             call(lists_map, fun() -> lists:map(fun(X) -> X + 1 end, L) end, Small),
             call(lists_reverse, fun() -> lists:reverse(L, []) end, Small),
             call(rev_default, fun() -> rev(L, []) end, []),
             call(acc2_big, fun() -> acc2(lists:seq(1, 400000), []) end, [])],
    Kills = [mhs(rev, fun() -> rev(L, []) end),
             mhs(acc2, fun() -> acc2(L, []) end),
             mhs(two, fun() -> two(L, []) end)],
    Remote = remote_gc(20000),
    {Calls, Kills, Remote}.
"#;

/// Region loops, installed by the compiler thread, equal erl in results, collections (count and
/// heap sizes), a `max_heap_size` kill mid-loop, delayed collections and remote
/// `garbage_collect/1`. `lists:map_1/2` calls the fun on its descent and stays baseline.
#[test]
fn tier2_heap_tests_collect_as_erl() {
    crate::tier2_erl::Tier2Diff {
        sources: &[("tier2_heap", HEAP_SOURCE)],
        flags: &[],
        hot: "[{tier2_heap, rev, 2}, {tier2_heap, acc, 2}, {tier2_heap, acc2, 2}, \
              {tier2_heap, umap, 1}, {tier2_heap, two, 2}, {lists, seq_loop, 3}, \
              {lists, map_1, 2}]",
        expr: "tier2_heap:run()",
    }
    .assert_matches_erl(&[
        "tier2_heap:rev/2",
        "tier2_heap:acc/2",
        "tier2_heap:acc2/2",
        "tier2_heap:umap/1",
        "tier2_heap:two/2",
        "lists:seq_loop/3",
    ]);
}
