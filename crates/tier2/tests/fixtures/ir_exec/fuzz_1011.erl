%% seed: 1011
-module(fuzz_1011).
-compile([nowarn_unused_vars, nowarn_unused_function, nowarn_shadow_vars, nowarn_nomatch, nowarn_useless_building]).
-export([fuzz_cases/0, f0/4, f1/3, f2/1]).

fuzz_cases() ->
    [
        {f0, [{-128, -1.0}, -0.5, fun erlang:is_integer/1, [0.5]]},
        {f1, [0, 1, fun erlang:is_integer/1]},
        {f2, [790]},
        {f0, [{[]}, fun erlang:is_integer/1, (fun (V81) when is_number(V81) -> (V81 + -30); (V81) -> {other, V81} end), [fun erlang:abs/1 | -1]]}
    ].

f0({}, V0, V1, V2) ->
    (catch (<<32, 210>>));
f0({V3}, V4, V5, V6) ->
    (if ((V6 == 576460752303423488) orelse (<<232, 87, 129, 42, 46, 115, 238>> =:= V3)), ((V5 =/= 0.0) xor is_function(-7, 0)) -> V6; is_function((-(V5)), 2), (V4 < (V5 - none)) -> V6; is_reference(V4); (not ((V3 >= V6))), ([V5 | []] == ([] bxor V3)) -> V4 end);
f0({V7, V8}, V9, V10, V11) ->
    binary:encode_hex(V10);
f0({V12, V13, V14}, V15, V16, V17) ->
    (catch ({<<(240):(12)/integer-unsigned-big>>, 16, 1.0e15, fun erlang:abs/1, []}));
f0({V18, V19, V20, V21}, V22, V23, V24) ->
    (try 1152921504606846975 catch error:V26:V27 -> {caught, V26, erlang:length(V27)} end);
f0(V28, V29, V30, V31) ->
    V30(1).

f1(V32, V33, V34) when (not (is_integer(V32))); (V32 =< 0) ->
    V33;
f1(V35, V36, V37) ->
    f1((V35 - 1), ((V36 band 65535) + (V35 + 1)), V37).

f2(V38) ->
    {(try (9007199254740993.0 + 340282366920938463463374607431768211455) catch error:V39 -> {err, V39} end), (try (-1.0 band -1.0e15) catch error:V40 -> {err, V40} end)}.

h0(V41, V42, V43, V44, V45) when (not ((-32768 == V41))) ->
    <<(<<65>>)/binary, (erlang:max([32767 | -9223372036854775808], V45)):(7)/integer-signed-big>>;
h0(V46, V47, V48, V49, V50) when (is_map(V50) andalso (is_port(V46) orelse is_tuple(V46))) ->
    (V51 = V50), [[V50 || V53 <- [f, V46]] || V52 <- [], erlang:is_integer(V52)];
h0(V54, V55, V56, V57, V58) when (not (is_tuple(V58))) ->
    (V59 = [V54 | (fun (V60) when is_number(V60) -> (V60 + -3); (V60) -> {other, V60} end)]), (V61 = erlang:byte_size(V55)), maps:merge(V54, ((fun () -> V61 end))());
h0(V62, V63, V64, V65, V66) when (element(1, V63) =< V66), (is_map(V63) andalso (V62 /= V63)); (not (is_binary(V66))), (V64 =:= [V64 | []]) ->
    (V67 = << <<((V68 bxor 166)):8>> || <<V68:8>> <= <<119, 84, 183, 96, 245, 170, 209>> >>), (fun erlang:is_integer/1)(1);
h0(V69, V70, V71, V72, V73) ->
    h1(4, V71).

h1(V74, V75) when (not (is_integer(V74))); (V74 =< 0) ->
    << <<((V76 bxor 62)):8>> || <<V76:8>> <= <<120, 33, 31, 69, 69, 147, 56>> >>;
h1(V77, V78) ->
    (V79 = ok), (V80 = h1((V77 - 1), V78)), {V77, V79, V80}.

