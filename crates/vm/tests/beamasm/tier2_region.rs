//! Beyond erts: tier-2 regions of `lists:reverse/1,2`, `lists:foldl/3`, `lists:sum/1`,
//! `lev:row_body/5` and a dedicated test module, installed by the compiler thread, give erl's
//! results, exceptions with stack traces, collections, yields, `max_heap_size` kills and
//! `call_count`, charging no more reductions than erl.

/// The Levenshtein kernel of the application benchmarks (`lev:row_body/5` and its drivers).
const LEV_SOURCE: &str = include_str!("../fixtures/lev.erl");

/// The module that runs every case in a process of its own and returns its result or exception
/// with stack trace and the reductions it charged.
const DRIVER_SOURCE: &str = r#"
-module(tier2_region_driver).
-export([run_all/0, rev/2, tail_hop/1, tail_last/1, call_out/1,
         map_build/1, gc_alloc_bin/1, recv_exit/1, try_exit/1,
         helper_inc/1, helper_raise/1]).

%% Pure self-tail-call loop: stays completely inside the region (self tail call, test_heap GC,
%% mid-loop yield at 4000 iterations, function_clause, return).
rev([], Acc) -> Acc;
rev([H | T], Acc) -> rev(T, [H | Acc]).

%% Non-self local tail call (`i_call_only`).
tail_hop(X) -> helper_inc(X).

%% Non-self local tail call with frame deallocation (`i_call_last`).
tail_last(X) ->
    Y = {X, X},
    helper_inc(element(1, Y)).

%% Direct local call-out (`i_call`) with post-call continuation in baseline.
call_out(X) ->
    A = helper_inc(X),
    {after_call, A}.

%% Map construction (`i_new_small_map_lit`): no IR.
map_build(X) when is_integer(X) ->
    #{k => X, v => X};
map_build(X) ->
    {not_int, X}.

%% `GcAlloc` exit (`i_bs_create_bin`).
gc_alloc_bin(X) when is_integer(X) ->
    <<X:32, X:32>>;
gc_alloc_bin(X) ->
    {not_int, X}.

%% `ReceiveOrYield` exit (`i_loop_rec`).
recv_exit(Tag) ->
    receive
        {Tag, V} -> {got, V}
    after 0 ->
        empty
    end.

%% `ExceptionHandling` exit (`catch` / `try`).
try_exit(X) ->
    try helper_raise(X)
    catch error:Reason -> {caught, Reason}
    end.

helper_inc(X) -> X + 1.
helper_raise(boom) -> erlang:error(kaboom);
helper_raise(X) -> {ok, X}.


run_one(M, F, Args) ->
    run_one(M, F, Args, []).

run_one(M, F, Args, Opts) ->
    Self = self(),
    {Pid, Ref} = spawn_opt(fun() ->
        {reductions, R0} = process_info(self(), reductions),
        Res = try {ok, apply(M, F, Args)}
              catch C:E:St -> {C, E, St}
              end,
        {reductions, R1} = process_info(self(), reductions),
        Self ! {self(), Res, R1 - R0}
    end, [monitor | Opts]),
    receive
        {Pid, Res, Reds} ->
            receive {'DOWN', Ref, _, _, _} -> ok end,
            {Res, {reductions, Reds}};
        {'DOWN', Ref, _, _, Why} ->
            {down, Why}
    end.

put_at(L, K, X) ->
    {A, [_ | B]} = lists:split(K, L),
    A ++ [X | B].

%% Whether a process running `M:F(Args)` is scheduled out in `Mfa` (`c_p->current` at a yield).
yields_in(M, F, Args, Mfa) ->
    Self = self(),
    {Pid, Ref} = spawn_monitor(fun() ->
        receive go -> ok end,
        _ = apply(M, F, Args),
        Self ! {done, self()}
    end),
    1 = erlang:trace(Pid, true, [running]),
    Pid ! go,
    Collect = fun C(Acc) ->
        receive
            {trace, Pid, out, Out} -> C([Out | Acc]);
            {trace, Pid, in, _} -> C(Acc);
            {done, Pid} ->
                receive {'DOWN', Ref, _, _, normal} -> ok end,
                Acc
        end
    end,
    lists:member(Mfa, Collect([])).

run_all() ->
    MaxS = (1 bsl 59) - 1,
    AddFun = fun(X, Acc) -> X + Acc end,
    ConsFun = fun(X, Acc) -> [X | Acc] end,
    BoomFun = fun(3, _Acc) -> erlang:error(fold_boom); (X, Acc) -> X + Acc end,
    Seq10 = lists:seq(1, 10),
    Seq200 = lists:seq(1, 200),
    Cases = [
        %% Instructions a region exits at or does not cover.
        {gc_alloc_bin_int, ?MODULE, gc_alloc_bin, [7], []},
        {gc_alloc_bin_other, ?MODULE, gc_alloc_bin, [x], []},
        {map_build, ?MODULE, map_build, [7], []},
        {recv_exit, ?MODULE, recv_exit, [x], []},
        {try_exit, ?MODULE, try_exit, [boom], []},
        %% `lists:reverse/2` and `lists:reverse/1` (return, test_heap GC, call_ext_only,
        %% function_clause).
        {reverse2_empty, lists, reverse, [[], [tail]], []},
        {reverse2_small, lists, reverse, [[1, 2, 3], [4, 5]], []},
        {reverse2_long, lists, reverse, [lists:seq(1, 5000), []], []},
        {reverse2_badarg, lists, reverse, [not_a_list, []], []},
        {reverse2_improper, lists, reverse, [[1, 2 | bad], []], []},
        {reverse1_empty, lists, reverse, [[]], []},
        {reverse1_one, lists, reverse, [[a]], []},
        {reverse1_two, lists, reverse, [[a, b]], []},
        {reverse1_two_gc, lists, reverse, [[a, b]], [{min_heap_size, 10}]},
        {reverse1_many, lists, reverse, [lists:seq(1, 50)], []},
        {reverse1_fc, lists, reverse, [not_a_list], []},
        {reverse1_improper, lists, reverse, [[1 | bad]], []},
        %% `lists:sum/1` and its loop `sum/2` (overflow to a bignum, a float, type failures,
        %% function_clause).
        {sum2_empty, lists, sum, [[]], []},
        {sum2_small, lists, sum, [lists:seq(1, 20)], []},
        {sum2_long, lists, sum, [lists:seq(1, 5000)], []},
        {sum2_bignum, lists, sum, [[MaxS, 1, 1 bsl 70]], []},
        {sum2_float, lists, sum, [[1, 2.5, 3]], []},
        {sum2_type_fail_head, lists, sum, [[not_a_num]], []},
        {sum2_type_fail_mid, lists, sum, [[1, 2, bad, 4]], []},
        {sum2_fc_atom, lists, sum, [42], []},
        {sum2_fc_improper, lists, sum, [[1, 2 | foo]], []},
        %% `lists:foldl/3` and its loop `foldl_1/3` (allocate GC, call_fun2, a fun that raises,
        %% function_clause).
        {foldl1_empty, lists, foldl, [AddFun, 99, []], []},
        {foldl1_small, lists, foldl, [AddFun, 0, lists:seq(1, 20)], []},
        {foldl1_long, lists, foldl, [AddFun, 0, lists:seq(1, 2000)], []},
        {foldl1_gc, lists, foldl, [ConsFun, [], lists:seq(1, 200)], [{min_heap_size, 10}]},
        {foldl1_fun_raises, lists, foldl, [BoomFun, 0, [1, 2, 3, 4]], []},
        {foldl3_badfun, lists, foldl, [not_a_fun, 0, [1]], []},
        {foldl3_badarity, lists, foldl, [fun(X) -> X end, 0, [1]], []},
        {foldl3_case_end, lists, foldl, [AddFun, 0, 42], []},
        {foldl1_fc_atom, lists, foldl, [AddFun, 0, 42], []},
        {foldl1_fc_improper, lists, foldl, [AddFun, 0, [1, 2 | bad]], []},
        %% `lev:row_body/5` (is_eq_exact, overflow, type failures, function_clause, yields,
        %% `max_heap_size`).
        {lev_empty, lev, row_body, [5, [], [], 0, 1], []},
        {lev_small, lev, row_body, [5, [5, 6, 7], [1, 2, 3], 0, 1], []},
        {lev_medium, lev, row_body, [5, Seq200, lists:seq(2, 201), 0, 1], []},
        {lev_long_yield, lev, row_body, [5, lists:seq(1, 5000), lists:seq(2, 5001), 0, 1], []},
        {lev_type_fail_prev, lev, row_body, [5, Seq10, put_at(Seq10, 0, foo), 0, 1], []},
        {lev_type_fail_prev_mid, lev, row_body, [5, Seq10, put_at(Seq10, 5, foo), 0, 1], []},
        {lev_type_fail_diag, lev, row_body, [5, Seq10, Seq10, bad_diag, 1], []},
        {lev_type_fail_left, lev, row_body, [5, Seq10, Seq10, 0, bad_left], []},
        {lev_float_prev, lev, row_body, [5, Seq10, put_at(Seq10, 3, 2.5), 0, 1], []},
        {lev_bignum_up, lev, row_body, [5, Seq10, put_at(Seq10, 2, MaxS), 0, 1], []},
        {lev_fc_bs_longer, lev, row_body, [5, [1, 2], [1], 0, 1], []},
        {lev_fc_prev_longer, lev, row_body, [5, [1], [1, 2], 0, 1], []},
        {lev_fc_empty_prev_nonempty, lev, row_body, [5, [], [1], 0, 1], []},
        {lev_fc_improper_bs, lev, row_body, [5, [1 | bad], [1, 2], 0, 1], []},
        {lev_fc_improper_prev, lev, row_body, [5, [1, 2], [1 | bad], 0, 1], []},
        {lev_max_heap_kill, lev, row_body, [5, lists:seq(1, 5000), lists:seq(2, 5001), 0, 1],
         [{max_heap_size, #{size => 10000, kill => true, error_logger => false}}]},
        %% A self tail-call loop: mid-loop yields (over 4000 iterations), `test_heap`
        %% collections, a `max_heap_size` kill, function_clause.
        {my_rev_empty, ?MODULE, rev, [[], []], []},
        {my_rev_small, ?MODULE, rev, [lists:seq(1, 50), []], []},
        {my_rev_mid_loop_yield, ?MODULE, rev, [lists:seq(1, 5000), []], []},
        {my_rev_tight_gc, ?MODULE, rev, [lists:seq(1, 2000), []], [{min_heap_size, 10}]},
        {my_rev_fc, ?MODULE, rev, [[1, 2 | bad], []], []},
        {my_rev_max_heap_kill, ?MODULE, rev, [lists:seq(1, 5000), []],
         [{max_heap_size, #{size => 2000, kill => true, error_logger => false}}]},
        %% Non-self tail calls and a local call out.
        {tail_hop_ok, ?MODULE, tail_hop, [41], []},
        {tail_hop_err, ?MODULE, tail_hop, [not_int], []},
        {tail_last_ok, ?MODULE, tail_last, [41], []},
        {call_out_ok, ?MODULE, call_out, [41], []},
        {call_out_err, ?MODULE, call_out, [not_int], []}
    ],
    Results = [{Name, run_one(M, F, Args, Opts)} || {Name, M, F, Args, Opts} <- Cases],
    %% A yield reports the function's own MFA, from the loop and from `lists:sum/2`.
    Yields = {yields_in(?MODULE, rev, [lists:seq(1, 5000), []], {?MODULE, rev, 2}),
              yields_in(lists, sum, [lists:seq(1, 20000)], {lists, sum, 2})},
    %% `call_count` on `rev/2` unlinks its region and counts every call.
    1 = erlang:trace_pattern({?MODULE, rev, 2}, true, [local, call_count]),
    Counted = run_one(?MODULE, rev, [[1, 2, 3], []]),
    CallCount = erlang:trace_info({?MODULE, rev, 2}, call_count),
    1 = erlang:trace_pattern({?MODULE, rev, 2}, false, [local, call_count]),
    {Results, Yields, Counted, CallCount}.
"#;

/// Every case matches erl, with the regions the install rule admits for the driver, `lev` and
/// the `lists` functions installed by the compiler thread.
#[test]
fn tier2_regions_match_erl_on_results_exceptions_and_reductions() {
    // The cases call `lev:row_body/5`, a local function of the benchmark module.
    let lev = LEV_SOURCE.replacen(
        "-export([",
        "-compile([export_all, nowarn_export_all]).\n-export([",
        1,
    );
    crate::tier2_erl::Tier2Diff {
        sources: &[("lev", &lev), ("tier2_region_driver", DRIVER_SOURCE)],
        flags: &[],
        hot: "[tier2_region_driver, lev, {lists, reverse, 2}, {lists, reverse, 1}, \
              {lists, foldl, 3}, {lists, foldl_1, 3}, {lists, sum, 1}, {lists, sum, 2}]",
        expr: "tier2_region_driver:run_all()",
    }
    .assert_matches_erl(&[
        "tier2_region_driver:rev/2",
        "lev:row/6",
        "lev:row_body/5",
        "lev:lev_rows_bin/4",
        // Its hot path removes one x86-64 instruction and none on aarch64.
        #[cfg(target_arch = "x86_64")]
        "lev:row_bin/5",
        "lev:gen/3",
        "lists:sum/2",
    ]);
}
