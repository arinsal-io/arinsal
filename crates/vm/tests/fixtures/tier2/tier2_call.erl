%% Beyond erts: the case runner of the tier-2 differential tests. Each case runs in a fresh
%% process and gives its value or its exception with the stack trace, and the reductions it
%% charged, tagged `{reductions, N}` (a region may charge fewer than erl, never more).
-module(tier2_call).
-export([call/3, call/4]).

call(M, F, Args) ->
    call(M, F, Args, []).

call(M, F, Args, SpawnOpts) ->
    {Pid, Ref} = spawn_opt(fun() ->
        {reductions, R0} = process_info(self(), reductions),
        Res = try {ok, apply(M, F, Args)}
              catch C:E:St -> {C, E, St}
              end,
        {reductions, R1} = process_info(self(), reductions),
        exit({Res, {reductions, R1 - R0}})
    end, [monitor | SpawnOpts]),
    receive {'DOWN', Ref, process, Pid, Why} -> {F, Why} end.
