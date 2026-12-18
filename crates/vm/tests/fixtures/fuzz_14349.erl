%% seed: 14349
-module(fuzz_14349).
-compile([nowarn_unused_vars, nowarn_unused_function, nowarn_shadow_vars, nowarn_nomatch, nowarn_useless_building]).
-export([fuzz_cases/0, f1/3]).

fuzz_cases() ->
    [
        {f1, [0, <<(97)/utf8>>, 0]}
    ].

f1(V39, V40, V41) ->
    (if ({V39, <<210, 145, 227, 20, 179, 174, 231>>} == -1.0); ((binary_part(V40, 0, 1) =/= <<0>>) xor (V40 < 576460752303423486)) -> V41 end).
