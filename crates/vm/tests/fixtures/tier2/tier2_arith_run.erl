%% Beyond erts: the driver of `tier2_arith.rs`: each loop of `tier2_arith` in a fresh process
%% per operand pair, then the small pairs in one run; the values, exceptions with stack traces
%% and reductions are compared against erl.
-module(tier2_arith_run).
-export([run/0]).

-define(MAXS, ((1 bsl 59) - 1)).
-define(MINS, (-(1 bsl 59))).

call(F, Args) -> tier2_call:call(tier2_arith, F, Args).

vals() ->
    [0, 1, -1, 3, -3, 7, 63, 64, -64, ?MAXS, ?MAXS - 1, ?MINS, ?MINS + 1, ?MAXS + 1, ?MINS - 1,
     1 bsl 70, -(1 bsl 70), 2.5, -0.5, foo, [], {}].

counts() ->
    [0, 1, 3, 4, 59, 60, 63, 64, 65, -1, -4, -64, -65, 1 bsl 70, 2.5, foo].

run() ->
    Vs = vals(),
    Binary = [add, sub, mul, idiv, irem, band_, bor_, bxor_,
              g_add, g_sub, g_mul, g_div, g_rem, g_band, g_bor, g_bxor,
              chain, chain2, cmp_after, range_l, range_r, cmp_rhs_after],
    Shifts = [bsl_, bsr_, g_bsl, g_bsr],
    Unary = [neg, bnot_, g_neg, g_bnot, add_c, sub_c, mul_c, div_c, rem_c, band_c, bor_c,
             bxor_c, bsl_c, bsr_c, div_m1, bsl_60, c_sub],
    Small = [V || V <- Vs, is_integer(V), V >= -64, V =< 64],
    %% Every operand pair alone, then the small pairs in one run of the loop.
    C1 = [call(F, [[{A, B}], []]) || F <- Binary, A <- Vs, B <- Vs]
        ++ [call(F, [[{A, B} || A <- Small, B <- Small], []]) || F <- Binary -- [idiv, irem]],
    C2 = [call(F, [[{A, B}], []]) || F <- Shifts, A <- Vs, B <- counts()],
    C3 = [call(F, [[A], []]) || F <- Unary, A <- Vs] ++ [call(F, [Vs -- [foo, [], {}], []]) || F <- Unary],
    Loops = [[0, 0], [10, 0], [5000, 0], [3, ?MAXS], [3, ?MINS], [3, 2.5], [3, foo], [foo, 0],
             [3, ?MAXS - 5], [2.5, 0]],
    C4 = [call(loop, Args) || Args <- Loops],
    Seq10 = lists:seq(1, 10),
    Lists = [{lists, sum, [Seq10, 0]}, {lists, sum, [[?MAXS, 1], 0]},
             {lists, sum, [[1, 2.5], 0]}, {lists, sum, [[1, foo], 0]},
             {lists, sum, [lists:seq(1, 5000), 0]}, {lists, sum, [[1], ?MINS]},
             {lists, seq, [1, 10]}, {lists, seq, [?MAXS - 3, ?MAXS + 2]},
             {lists, seq, [1, 0]}, {lists, seq, [1, -5]}, {lists, seq, [foo, 3]},
             {lists, seq, [1, 2.0]}, {lists, seq, [-3, 3]},
             {lev, row_body, [5, Seq10, lists:seq(2, 11), 0, 1]},
             {lev, row_body, [5, Seq10, lists:seq(2, 11), ?MAXS, 1]},
             {lev, row_body, [5, Seq10, lists:seq(2, 11), 0, ?MAXS]},
             {lev, row_body, [5, Seq10, lists:seq(2, 11), 2.5, 1]},
             {lev, row_body, [5, Seq10, lists:seq(2, 11), 0, foo]},
             {lev, row_body, [5, [5, 6], [?MAXS, ?MAXS], 0, 1]},
             {lev, row_body, [5, lists:seq(1, 3000), lists:seq(2, 3001), 0, 1]}],
    C5 = [tier2_call:call(M, F, A) || {M, F, A} <- Lists],
    {C1, C2, C3, C4, C5}.
