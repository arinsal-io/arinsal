%% seed: 198
-module(fuzz_198).
-compile([nowarn_unused_vars, nowarn_unused_function, nowarn_shadow_vars, nowarn_nomatch, nowarn_useless_building]).
-export([fuzz_cases/0, f2/1]).

fuzz_cases() ->
    [
        {f2, [-576460752303423488]}
    ].

f2(V41) ->
    (V41 bsr V41).
