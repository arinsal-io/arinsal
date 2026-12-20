%% Beyond erts: the driver of `tier2_int_range.rs`: every loop of `tier2_int_range` in a fresh
%% process on values on both sides of every bound and of every other type, one value per run
%% and all values in one run.
-module(tier2_int_range_run).
-export([run/0]).

call(F, Args) -> tier2_call:call(tier2_int_range, F, Args).

run() ->
    Max = (1 bsl 59) - 1,
    Values = [-1, 0, 9, 10, 11, 15, 19, 20, 21, 25, Max, Max + 1, -Max - 2, 1 bsl 70,
              -(1 bsl 70), 9.5, 10.0, 15.5, 20.0, 20.5, foo, [], [15], {15}, <<15>>],
    Fused = [ge_lt, ge_ge, in_range, int_in_range, int_ge, lt_ge],
    Tests = [call(F, [[V], []]) || F <- Fused, V <- Values]
        ++ [call(F, [Values, []]) || F <- Fused],
    Mixed = lists:seq(1, 40) ++ [10.0, 20.5, foo, 1 bsl 70, -5],
    Counts = [call(count_ge_lt, [Mixed, 0]), call(count_in_range, [Mixed, 0]),
              call(count_ge_lt, [lists:seq(-50, 3000), 0]),
              call(count_in_range, [lists:seq(-50, 3000), 0])],
    Even = [1, 2, 3, 4, Max, Max + 1, (1 bsl 70) + 1, 0, -2, foo],
    Rem3 = [4, 5, 6, 7, 8, 99, 100, 101, foo],
    RemNeg = [-1, -2, -3, -4, -Max - 1, -(1 bsl 70), 0, 3],
    RemVar = [{N, K} || N <- [1, 2, 3, 4, 5, 12, Max, 1 bsl 70], K <- [1, 2, 3, 4, 5]],
    Small = [0, 1, 2, 3],
    Rems = [call(F, [[V], []]) || {F, Vs} <- [{even, Even}, {rem3, Rem3}, {rem_neg, RemNeg},
                                              {rem_var, RemVar}, {rem_small_dividend, Small}],
                                  V <- Vs]
        ++ [call(even, [lists:seq(1, 3000), []]), call(rem3, [lists:seq(5, 100), []]),
            call(rem_neg, [lists:seq(-3000, -1), []]),
            call(rem_var, [[{N, K} || N <- lists:seq(1, 300), K <- [2, 3, 4]], []]),
            call(rem_small_dividend, [[1, 2, 1, 2], []])]
        ++ [call(count_even, [V, 0]) || V <- [0, 1, 2, 7, 100000, -1, foo]],
    {Tests, Counts, Rems}.
