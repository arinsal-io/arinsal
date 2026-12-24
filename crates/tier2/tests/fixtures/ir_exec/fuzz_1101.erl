%% seed: 1101
-module(fuzz_1101).
-compile([nowarn_unused_vars, nowarn_unused_function, nowarn_shadow_vars, nowarn_nomatch, nowarn_useless_building]).
-export([fuzz_cases/0, f0/3, f1/5, f2/3]).

fuzz_cases() ->
    [
        {f0, [{[], fun erlang:abs/1, 247, []}, #{}, <<50, 149, 200, 93, 206, 109>>]},
        {f1, [1152921504606846975, (fun (V159) when is_number(V159) -> (V159 + 19); (V159) -> {other, V159} end), [e, tag2], <<70, 36, 155>>, #{9007199254740992.0 => k2}]},
        {f2, [boom, 18446744073709551615, #{k1 => 4294967296, tag0 => 5.0e-324, [] => -32768}]},
        {f0, [{-576460752303423489}, [<<84, 46, 195, 231, 233>> | <<(96):(7)/integer-unsigned-big>>], fun erlang:is_integer/1]},
        {f1, [7, -1.0e15, [f], fun erlang:is_integer/1, fun erlang:is_integer/1]},
        {f2, [false, fun erlang:is_integer/1, <<228, 11, 109>>]},
        {f0, [{2.5, -0.0}, {}, fun erlang:is_integer/1]}
    ].

f0({}, V0, V1) ->
    {V1, V0, [], fun erlang:is_integer/1};
f0({V2}, V3, V4) ->
    (try V3 of V5 -> V2 catch Cls6:V7 -> V7 end);
f0({V9, V10}, V11, V12) ->
    <<(288230376151711743):(7)/integer-unsigned-big>>;
f0({V13, V14, V15}, V16, V17) ->
    ((fun Rec18(V19, V20) when (V19 =< 0) -> V20; Rec18(V19, V20) -> Rec18((V19 - 1), V15) end))(7, [-0.0 | 451]);
f0({V21, V22, V23, V24}, V25, V26) ->
    V21;
f0(V27, V28, V29) ->
    (fun (V30, V31) -> 2 end).

f1(-576460752303423488, V32, V33, V34, V35) ->
    (catch (V35));
f1(-2, V36, V37, V38, V39) ->
    erlang:error(V36);
f1(-1, V40, V41, V42, V43) ->
    ((fun Rec44(V45, V46) when (V45 =< 0) -> V46; Rec44(V45, V46) -> Rec44((V45 - 1), V41) end))(5, #{tag1 => <<(252):(12)/integer-unsigned-big>>, -391 => <<44>>, -612 => -9223372036854775808, tag0 => 2});
f1(0, V47, V48, V49, V50) ->
    (catch (right));
f1(1, V51, V52, V53, V54) ->
    h1(V51, V53, -1.0, V53);
f1(2, V55, V56, V57, V58) ->
    (try V58 catch Cls59:V60 -> V55 end);
f1(7, V62, V63, V64, V65) ->
    V63;
f1(16, V66, V67, V68, V69) ->
    maps:remove(k2, [<<(98):(3)/integer-unsigned-big>>, 489, some, fun erlang:abs/1]);
f1(V70, V71, V72, V73, V74) ->
    (catch (V70)).

f2(a, V75, V76) ->
    V76;
f2(b, V77, V78) ->
    (fun h1/4)(V78, V78, 409, V77);
f2(c, V79, V80) ->
    << <<((V81 bxor 75)):4>> || <<V81:4>> <= <<124, 147, 17>> >>;
f2(d, V82, V83) ->
    (case V82 of (V84 = V85) -> V83; {V86, V87} when is_reference(V83), (not ((not (is_boolean(V82))))); is_boolean((V83 bsl 29)) -> #{k2 => <<(126):(11)/integer-unsigned-big>>, tag1 => [], k3 => fun erlang:abs/1}; V88 -> V83 end);
f2(e, V89, V90) ->
    h1(V89, #{[] => fun erlang:abs/1, k0 => -737, k1 => 7, b => <<148, 194, 46, 248, 215>>}, fun erlang:is_integer/1, V90);
f2(V91, V92, V93) ->
    (fun(MapBase) -> MapBase#{tag0 => V92} end)(1.0).

h0(V94, V95, V96, V97, V98) when (not ((not (is_float(V96))))) ->
    (V99 = (fun h1/4)({tag2, tag0}, V95, 1.7976931348623157e308, V95)), (V100 = [{[], -670, <<18, 61, 168, 60, 97, 237, 44>>} || V101 <- []]), {<< <<((V102 bxor 13)):16>> || <<V102:16>> <= <<173, 15, 52, 229, 179, 69, 5, 213>> >>};
h0(V103, V104, V105, V106, V107) when (binary_part(V104, 0, 1) =/= <<0>>), (V103 == min([], V104)) ->
    (V108 = (if ((binary_part(d, 0, 1) =/= <<0>>) xor is_binary(V106)) -> V107; (V105 =< V107) -> [fun erlang:abs/1, -753, -797]; true -> -2147483648 end)), <<(1.0e15):(32)/float-big>>;
h0(V109, V110, V111, V112, V113) when is_function(V111, 1) ->
    erlang:tuple_to_list(([] =< 340282366920938463463374607431768211455));
h0(V114, V115, V116, V117, V118) when (binary_part(V116, 0, 1) =/= <<0>>), is_atom(9223372036854775807) ->
    (V119 = (V115 * V114)), V119;
h0(V120, V121, V122, V123, V124) when (#{tag1 => k1} < (V121 bsl 62)) ->
    (V125 = (<<125, 84, 227, 141, 193, 147>> > V124)), #{};
h0(V126, V127, V128, V129, V130) when is_map_key(tag1, []) ->
    (V131 = h1(V128, V128, 1, [-26, fun erlang:abs/1, true])), (V132 = (V126 >= [-1.0, fun erlang:abs/1])), {h1((fun (V133) when is_number(V133) -> (V133 + 21); (V133) -> {other, V133} end), false, V128, V131)}.

h1(-576460752303423488, V134, V135, V136) ->
    (try V134 catch exit:V138:V139 -> V135 after <<(18446744073709551616):(5)/integer-signed-big, (9007199254740992.0):(32)/float-big, (-576460752303423489):(8)/integer-signed-little>> end);
h1(-2, V140, V141, V142) ->
    (if (V140 == []), is_bitstring((-(tag0))) -> V141; true -> V142 end);
h1(-1, V143, V144, V145) ->
    ((fun () -> V144 end))();
h1(0, V146, V147, V148) ->
    (fun (V149) -> V148 end);
h1(1, V150, V151, V152) ->
    [<<(<<104>>)/binary, (340282366920938463463374607431768211455):(3)/integer-unsigned-little, (134217727):(32)/integer-signed-big>> | V150];
h1(V153, V154, V155, V156) ->
    lists:foldl((fun (V157, V158) -> {V157, V158} end), V155, [V154, V156, <<(1.0):(32)/float-big, (<<133, 180, 56>>)/binary, (1.0e-308):(64)/float-little, (2.5):(32)/float-little>>]).

