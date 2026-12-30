%% Beyond erts: the driver of `tier2_type_claims`. The outcomes before the functions have regions,
%% the ones that differ with the regions (none), and the functions without one (none).
-module(tier2_type_claims_run).
-export([run/0]).

cases() ->
    Low = [-17, -17, -16, -15, -17],
    Big = (1 bsl 40) + 1,
    Xs = [[-1], [-1, -2, -1, 3], [-Big], [-1, -Big], lists:seq(-20, 20)],
    [{F, [Low, C, Z, 0]} || {F, Z} <- [{order, foo}, {equal, -1.0}, {list, 2.5}], C <- [1, 2, 3, 4]]
        ++ [{F, [L, [], 0]} || F <- [divide, both, guard, width], L <- Xs]
        ++ [{index, [L, <<5>>, [], 0]} || L <- Xs]
        ++ [{product, [L, P, [], 0]} || L <- Xs, P <- [1, 7, -1, 1 bsl 19]].

value({F, Args}) ->
    try apply(tier2_type_claims, F, Args) catch C:R -> {C, R} end.

run() ->
    {module, _} = code:ensure_loaded(tier2_type_claims),
    Before = [value(C) || C <- cases()],
    Installed = tier2_sync:load([tier2_type_claims]),
    After = [value(C) || C <- cases()],
    Without = case tier2_sync:runtime() of
                  tier2 -> lists:usort([F || {F, _} <- cases(), not lists:keymember(F, 2, Installed)]);
                  _ -> []
              end,
    {Before, [{C, B, A} || {C, B, A} <- lists:zip3(cases(), Before, After), B =/= A], Without}.
