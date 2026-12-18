%% seed: 1237
-module(fuzz_1237).
-compile([nowarn_unused_vars, nowarn_unused_function, nowarn_shadow_vars, nowarn_nomatch, nowarn_useless_building]).
-export([fuzz_cases/0, f4/1]).

fuzz_cases() ->
    [
        {f4, [9223372036854775807]}
    ].

f4(V80) ->
    (V80 bsr V80).
