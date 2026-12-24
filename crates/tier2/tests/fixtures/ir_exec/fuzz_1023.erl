%% seed: 1023
-module(fuzz_1023).
-compile([nowarn_unused_vars, nowarn_unused_function, nowarn_shadow_vars, nowarn_nomatch, nowarn_useless_building]).
-export([fuzz_cases/0, f0/2, f1/2, f2/3]).

fuzz_cases() ->
    [
        {f0, [[], 576460752303423486]},
        {f1, [1, #{tag0 => -128}]},
        {f2, [2, [1.0e154, -32768], {0.0, [], 1.0e-308, <<31, 252>>}]},
        {f0, [0.0, -576460752303423487]},
        {f1, [21, 9007199254740993.0]},
        {f2, [340282366920938463463374607431768211455, [<<19>> | <<225>>], <<9, 195, 2>>]}
    ].

f0(V0, V1) ->
    (_ = ((fun () -> V1 end))()), {(try (V0 band -0.0) catch error:V2 -> {err, V2} end), (try (1.7976931348623157e308 + V1) catch error:V3 -> {err, V3} end), (V0 * 32767)}.

f1(V4, V5) when (not (is_integer(V4))); (V4 =< 0) ->
    V5;
f1(V6, V7) ->
    f1((V6 - 1), ((V7 band 65535) + (V6 + 6))).

f2(-576460752303423488, V8, V9) ->
    (fun(FnCallee) -> FnCallee(1) end)({});
f2(-2, V10, V11) ->
    ((fun () -> V11 end))();
f2(-1, V12, V13) ->
    ((fun Rec14(V15, V16) when (V15 =< 0) -> V16; Rec14(V15, V16) -> Rec14((V15 - 1), {V16, fun erlang:is_integer/1}) end))(3, V13);
f2(0, V17, V18) ->
    erlang:setelement(3, V17, fun erlang:is_integer/1);
f2(1, V19, V20) ->
    erlang:element(3, V19);
f2(V21, V22, V23) ->
    V21.

h0(V24) ->
    {(try (V24 bxor V24) catch error:V25 -> {err, V25} end), (try (9007199254740993.0 * 576460752303423487) catch error:V26 -> {err, V26} end), (try (V24 bsr 134217727) catch error:V27 -> {err, V27} end), (try (362 * V24) catch error:V28 -> {err, V28} end)}.

h1(V29) ->
    {(try (V29 bsr -1.0e15) catch error:V30 -> {err, V30} end), (try (V29 bsr -0.0) catch error:V31 -> {err, V31} end)}.

h2(V32, V33, V34) when (not (is_integer(V32))); (V32 =< 0) ->
    V33;
h2(V35, V36, V37) ->
    h2((V35 - 1), [(V35 rem 17) | V36], V37).

