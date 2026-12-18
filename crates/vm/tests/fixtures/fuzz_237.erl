%% seed: 237
-module(fuzz_237).
-compile([nowarn_unused_vars, nowarn_unused_function, nowarn_shadow_vars, nowarn_nomatch, nowarn_useless_building]).
-export([fuzz_cases/0, f1/1]).

fuzz_cases() ->
    [
        {f1, [-2]}
    ].

f1(V7) ->
    (V7 bsr V7).
