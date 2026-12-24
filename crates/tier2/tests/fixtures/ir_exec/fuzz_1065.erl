%% seed: 1065
-module(fuzz_1065).
-compile([nowarn_unused_vars, nowarn_unused_function, nowarn_shadow_vars, nowarn_nomatch, nowarn_useless_building]).
-export([fuzz_cases/0, f0/3, f1/4, f2/2, f3/5, f4/3]).

fuzz_cases() ->
    [
        {f0, [8, [<<>>, <<75, 0, 172, 196, 196, 241, 112, 67>>, fun erlang:abs/1], a]},
        {f1, [[-1.7976931348623157e308 | <<(27):(11)/integer-unsigned-big>>], fun erlang:is_integer/1, [-481 | b], []]},
        {f2, [{7}, (fun (V145) when is_number(V145) -> (V145 + 3); (V145) -> {other, V145} end)]},
        {f3, [{32767, <<200, 67>>, <<>>, 1.7976931348623157e308, []}, 9007199254740992.0, 18446744073709551615, fun erlang:is_integer/1, true]},
        {f4, [fun erlang:is_integer/1, #{k1 => -2147483648, k2 => f}, #{}]}
    ].

f0(V0, V1, V2) when (not (is_integer(V0))); (V0 =< 0) ->
    << <<((V3 bxor 232)):16>> || <<V3:16>> <= <<105, 49, 132, 88, 78, 38>> >>;
f0(V4, V5, V6) ->
    (V7 = V6), (V8 = f0((V4 - 1), V5, V6)), {V4, V7, V8}.

f1(V9, <<62, 244, 161, 222>>, V10, #{b := _}) ->
    (V11 = (V9 div V9)), (V12 = binary:encode_hex(V10)), (try V11 catch error:V14 -> ((fun (V16) -> V11 end))(V12) after V10 end);
f1(_, V17, V18, V19) ->
    (V20 = ((fun Rec21(V22, V23) when (V22 =< 0) -> V23; Rec21(V22, V23) -> Rec21((V22 - 1), (fun (V25) when is_number(V25) -> (V25 + 29); (V25) -> {other, V25} end)) end))(3, [982 | -340282366920938463463374607431768211456])), (-(h0(V17, -603, V20, [576460752303423488 | -2147483648], []))).

f2({}, V26) ->
    binary:encode_hex(V26);
f2({V27}, V28) ->
    (if (floor(V28) =< (<<106, 119, 96, 49, 16, 150, 243, 68>> + V27)), (round(V27) =/= #{tag0 => []}) -> V27; (binary_part(V27, 0, 1) =/= <<0>>), (is_tuple(V28) orelse is_reference(18446744073709551615)); (max([], V28) =/= map_get(1.7976931348623157e308, V27)), is_pid(byte_size(false)) -> V28; (not ((binary_part(V28, 0, 1) =/= <<0>>))) -> V28; true -> (fun (V29) when is_number(V29) -> (V29 + 24); (V29) -> {other, V29} end) end);
f2({V30, V31}, V32) ->
    V31;
f2({V33, V34, V35}, V36) ->
    (V33 =< [c | []]);
f2({V37, V38, V39, V40}, V41) ->
    (if (trunc(-0.5) < #{k2 => 4294967295}), ([5.0e-324 | []] > {<<>>, V37}) -> fun erlang:is_integer/1; ((9223372036854775807 >= V37) orelse (not (is_number(V38)))), is_number(V41); (binary_part(18446744073709551615, 0, 1) =/= <<0>>) -> [k0, g, 340282366920938463463374607431768211455, 576460752303423487]; true -> V40 end);
f2(V42, V43) ->
    (try V43 of V44 -> V43 catch exit:V46 -> V46 after <<(<<13>>)/binary, (0):(24)/integer-unsigned-big, (-740):(3)/integer-signed-little>> end).

f3({}, V48, V49, V50, V51) ->
    (V50 >= V50);
f3({V52}, V53, V54, V55, V56) ->
    V56;
f3({V57, V58}, V59, V60, V61, V62) ->
    (-(V57));
f3({V63, V64, V65}, V66, V67, V68, V69) ->
    (try #{k1 => <<(201):(2)/integer-unsigned-big>>} catch _:V71:V72 -> 9223372036854775807 end);
f3({V73, V74, V75, V76}, V77, V78, V79, V80) ->
    ((fun Rec81(V82, V83) when (V82 =< 0) -> V83; Rec81(V82, V83) -> Rec81((V82 - 1), {V83, [fun erlang:abs/1 | []]}) end))(5, V79);
f3(V84, V85, V86, V87, V88) ->
    h0(303, {[], <<154, 219, 140, 240, 2, 129, 59, 108>>, 255, <<190>>, <<(146):(14)/integer-unsigned-big>>}, V84, V88, <<(649):(32)/integer-unsigned-big, (2):(64)/integer-signed-big, (-1.0e15):(32)/float-big, (65)/utf8>>).

f4(V89, V90, V91) ->
    (fun (V92, V93) -> (begin -134217728 end) end).

h0({}, V94, V95, V96, V97) ->
    (begin V95 end);
h0({V98}, V99, V100, V101, V102) ->
    h1(1, <<92, 101, 34, 133, 206, 40, 165>>, [-7 | <<(186):(9)/integer-unsigned-big>>], [], V99);
h0({V103, V104}, V105, V106, V107, V108) ->
    (catch (V104));
h0({V109, V110, V111}, V112, V113, V114, V115) ->
    (begin V112 end);
h0({V116, V117, V118, V119}, V120, V121, V122, V123) ->
    (case (fun (V124) when is_number(V124) -> (V124 + 6); (V124) -> {other, V124} end) of V125 when (#{k3 => V120} == #{k3 => []}), ((V117 * right) =:= [h | []]); (is_boolean(V121) andalso (is_port(V125) andalso is_atom(V119))) -> {[]}; 1 when is_binary(#{b => V120}), (binary_part(V117, 0, 1) =/= <<0>>) -> (fun (V126) when is_number(V126) -> (V126 + 23); (V126) -> {other, V126} end); h -> V116 end);
h0(V127, V128, V129, V130, V131) ->
    V131.

h1(V132, V133, V134, V135, V136) when (not (is_integer(V132))); (V132 =< 0) ->
    V134;
h1(V137, <<V138/utf8, V139/binary>>, V140, V141, V142) ->
    [V138 | h1((V137 - 1), V139, V140, V141, V142)];
h1(_, V143, V144, _, _) ->
    {V144, V143}.

