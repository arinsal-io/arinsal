%% Beyond erts: the driver of `tier2_type_ranges.rs`: every loop in a fresh process, one element
%% per run and all in one run. `before_and_after/0` runs them in one process while no function has a
%% region, then with the regions, and returns the outcomes with every later one that differs.
-module(tier2_type_ranges_run).
-export([run/0, before_and_after/0]).

call(F, Args) -> tier2_call:call(tier2_type_ranges, F, Args).

lists() ->
    Max = (1 bsl 59) - 1,
    Xs = [-1, -2, -3, 0, 1, 2, 3, -39, -64, 63, 64, Max, -Max - 1, Max + 1, -Max - 2,
          -(1 bsl 70) - 1, (1 bsl 70) + 1],
    [[X] || X <- Xs] ++ [Xs, lists:seq(-300, 300), lists:duplicate(50, -1), [-1, foo], [-1, 1.0]].

cases() ->
    [{F, [L | Rest]} || {F, Rest} <- [{eq, [0, []]}, {gt, [[]]}, {switch, [[]]},
                                      {argument, [-16, []]}, {phi, [[]]}, {tuple, [{-15, 0}, []]},
                                      {map, [#{v => -15}, []]}, {derived, [[]]}, {bits, [[]]},
                                      {clip, [[]]}, {swapped, [[]]}],
                        L <- lists()]
        ++ [{count, [V, 0]} || V <- [-1, -15, -16, -17, -40, -1000]].

run() -> [call(F, Args) || {F, Args} <- cases()].

value({F, Args}) ->
    try apply(tier2_type_ranges, F, Args) catch C:R -> {C, R} end.

before_and_after() ->
    {module, _} = code:ensure_loaded(tier2_type_ranges),
    Before = [value(C) || C <- cases()],
    _ = tier2_sync:load([tier2_type_ranges]),
    After = [value(C) || C <- cases()],
    {Before, [{C, B, A} || {C, B, A} <- lists:zip3(cases(), Before, After), B =/= A]}.
