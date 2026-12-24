%% seed: 1116
-module(fuzz_1116).
-compile([nowarn_unused_vars, nowarn_unused_function, nowarn_shadow_vars, nowarn_nomatch, nowarn_useless_building]).
-export([fuzz_cases/0, f0/4, f1/1, f2/3]).

fuzz_cases() ->
    [
        {f0, [2, (fun (V50) when is_number(V50) -> (V50 + 22); (V50) -> {other, V50} end), [], [fun erlang:abs/1]]},
        {f1, [k2]},
        {f2, [20, <<80, 125, 216, 222>>, k3]},
        {f0, [18, [-489 | tag0], [], (fun (V51) when is_number(V51) -> (V51 + 14); (V51) -> {other, V51} end)]},
        {f1, [tag2]}
    ].

f0(V0, V1, V2, V3) when (not (is_integer(V0))); (V0 =< 0) ->
    V1;
f0(V4, V5, V6, V7) ->
    f0((V4 - 1), ((V5 band 65535) + (V4 + 5)), V6, V7).

f1(a) ->
    #{b => fun erlang:abs/1, b => c, tag0 => -1};
f1(b) ->
    (try {-1.7976931348623157e308, -1.0} catch Cls8:V9 -> V9 after (fun (V11) when is_number(V11) -> (V11 + 0); (V11) -> {other, V11} end) end);
f1(c) ->
    ((fun (V12) when is_number(V12) -> (V12 + -12); (V12) -> {other, V12} end) bsr <<116, 49, 87, 54, 231, 159, 214, 26>>);
f1(d) ->
    (try #{k3 => <<(203):(12)/integer-unsigned-big>>, tag1 => fun erlang:abs/1, -461 => 1.0} catch error:V14:V15 -> fun erlang:is_integer/1 end);
f1(e) ->
    (+({false, <<179, 123>>}));
f1(f) ->
    (try [fun erlang:abs/1 | 576460752303423486] catch error:V17 -> <<79, 176, 151, 230, 224, 235, 190>> end);
f1(g) ->
    ((fun () -> -268 end))();
f1(V19) ->
    [V20 || V20 <- []].

f2(V21, V22, V23) when (not (is_integer(V21))); (V21 =< 0) ->
    V23;
f2(V24, <<V25:3/integer-unsigned-little, V26/bitstring>>, V27) ->
    f2((V24 - 1), V26, [V25 | V27]);
f2(_, V28, V29) ->
    {V29, V28}.

h0(V30, V31, V32) when (not (is_integer(V30))); (V30 =< 0) ->
    V31;
h0(V33, V34, V35) ->
    h0((V33 - 1), [(V33 rem 17) | V34], V35).

h1(V36, V37) when (not (is_integer(V36))); (V36 =< 0) ->
    (case V36 of <<75, 15, 181, 159, 156, 114, 229>> when ((V36 - V37) =< []); is_list({V37, V36}), ((tag3 =:= V36) andalso (V37 > [])) -> V36; V38 -> V38; [V39 | V40] when is_pid(element(1, V37)) -> V37; V41 -> V41 end);
h1(V42, V43) ->
    (V44 = V43), (V45 = h1((V42 - 1), V43)), {V42, V44, V45}.

h2(V46, V47) when (not (is_integer(V46))); (V46 =< 0) ->
    V47;
h2(V48, V49) ->
    h2((V48 - 1), {V48, (V48 bxor 255)}).

