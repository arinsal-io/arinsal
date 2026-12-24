%% seed: 2116
-module(fuzz_2116).
-compile([nowarn_unused_vars, nowarn_unused_function, nowarn_shadow_vars, nowarn_nomatch, nowarn_useless_building]).
-export([fuzz_cases/0, f0/3, f1/1, f2/6, f3/1, aux/2, module/1, pick/1]).

fuzz_cases() ->
    [
        {f0, [8, 3, <<1, 0, 1, 0, 2, 1, 3, 0, 0, 3, 1, 0, 2, 1, 3, 0, 1, 2, 3, 0, 0, 3, 1, 2, 3, 3, 2, 0, 0, 2, 2, 2, 0, 3, 2, 3, 1, 0, 0, 2, 1, 1, 3, 0, 2, 3, 1, 2, 2, 0, 2, 2, 0, 2, 1>>]},
        {f0, [10, -1, <<56, 60, 109>>]},
        {f0, [fun erlang:abs/1, 5, <<210, 27, 252, 162, 123, 238, 111, 103, 6, 59, 37, 46, 3, 192, 34, 87, 197, 8, 139, 45, 21, 53, 42, 66, 245, 190, 55, 92, 157, 244, 16, 57, 242, 216, 198, 125, 125, 20, 188, 203, 195, 139, 118, 99, 215, 150, 169, 255, 107, 83, 152, 172, 170, 112, 173, 138, 3, 90, 37>>]},
        {f0, [6, 2, <<162, 226, 188, 219>>]},
        {f0, [576460752303423484, 576460752303423484, <<56, 178, 70, 250, 250, 152, 243, 0, 155, 217, 141, 189, 196, 74>>]},
        {f0, [576460752303423491, 1, <<1, 2, 1, 2, 2, 1, 1, 1, 1, 2, 1, 1, 0, 2, 0, 0, 1, 0, 0, 0, 1, 1, 2, 2, 3, 2, 0, 0, 2, 1, 1, 3, 2, 1, 1, 3, 3, 1, 2, 2, 0, 2, 0, 3, 1, 0, 2, 2, 0, 2, 3, 2, 1, 1, 1>>]},
        {f1, [[5, 11, 12]]},
        {f1, [[0, 3, 12, 12, 8, 3, 1, 6, -3, -3, 11, 1]]},
        {f1, [[1, 11, b, 4, -3, 7, -1, 1, -2, 8, 0, 3, -2, 10, 12]]},
        {f1, [[7, 6, 9, -2, 4, 3, 3, 11, 2, 3, -3, 2, 12, 11, 9, 6]]},
        {f1, [[1, 9, -3, 2, 0, -3, 7, -3, 7, 7, 8, 8, 11, 0, -1, 12]]},
        {f1, [[9, 11, 1, 12, 12, 8, -2, 4, -1, 11, -2, -1, 6, 9, 3, 0, 6]]},
        {f2, [[], -2147483648, 2, {1, a}, <<2, 3, 2, 2, 2, 3, 0, 1, 1, 2, 0, 3, 0, 1, 0, 1, 2, 0, 1, 0, 1, 2, 0, 0, 3, 2, 2, 3, 1, 0, 0, 2, 2, 1, 1, 3, 3, 2, 2, 3, 3, 0, 3, 3, 0, 3, 1, 1, 0, 0, 3, 1, 3, 1, 2>>, fuzz_self]},
        {f2, [[], 3, -1, -2, <<1, 0, 2, 1, 2, 2, 0, 0, 2, 0, 3, 3, 0, 2, 0, 0, 3, 3, 1, 2, 2, 2, 2, 3, 2, 3, 3, 0, 1, 2, 0, 1, 3, 3, 2, 0, 0, 1, 3, 1, 3, 0, 2, 3, 1, 2, 2, 0, 2, 2, 2, 3>>, fuzz_self]},
        {f2, [<<>>, 11, true, <<>>, <<253, 175, 102, 250, 221, 16, 217, 99, 98, 64, 241, 214, 37, 115, 60, 200, 191, 220, 72, 184, 116, 47, 71, 150, 204, 148, 170, 117, 29, 204, 178, 91, 198, 246, 215, 149, 130, 102, 29, 129, 198, 86, 36, 219, 134, 47, 85, 109, 154, 75, 41, 151, 215, 64, 184, 186, 83, 234>>, fuzz_self]},
        {f2, [<<>>, -3, 6, -0.0, <<1, 0, 3, 2, 2, 2, 0, 1, 1, 3, 2, 2, 2, 0, 0, 3, 3, 0, 3, 1, 2, 1, 2, 2, 0, 0>>, fuzz_self]},
        {f2, [<<>>, 576460752303423490, -1, [], <<2, 3, 1, 3, 3, 0, 3, 0, 3, 3, 2, 3, 3, 2, 3, 3, 2>>, fuzz_self]},
        {f2, [[], 4, 576460752303423487, [], <<0, 0, 1, 3, 1, 1, 3, 1>>, fuzz_self]},
        {f3, [[10, -576460752303423488, 6, 7, 10, 11, 4, 5, 7, 12, 4, -3, 4, 11, 8, 0, 4, 9]]},
        {f3, [[12, 12, 9, -3, 576460752303423487, 576460752303423486, 0, 1]]},
        {f3, [[4 | [8 | [2 | true]]]]},
        {f3, [[0, 3, -2, -3, 12, 1.0, 1, 6, 12, 12]]},
        {f3, [[8, -3, 2, 9, 1, 8, 10, 4]]},
        {f3, [[-2, 2, 11, 0, 4, 6, 7, 0, 1, -2, 11, -1, 9, 10, -2, 9, 9]]}
    ].

f0(P1, P2, <<Sub4:8/binary, B5:24/integer-signed-big, B6:7/integer-unsigned-little, 1:32/integer-signed-big, T7/bitstring>>) when is_bitstring(P1); is_number(P2) ->
    (L8 = round(B6)), (L9 = min(L8, B6)), (L10 = (L8 + 1)), [{P1, P2, B5, B6, L8, L9, L10} | f0(65536, P2, T7)];
f0(P11, P12, <<B14/utf8, B15:16/integer-unsigned-little, T16/bitstring>>) ->
    (L17 = max(B14, P12)), (L18 = (if is_pid(P12) -> (-(P11)); is_list(P11) -> erlang:phash2({B15, P12}, 1000); true -> P12 end)), (L19 = element(2, {B14, L18, L17})), [{L18, B15, B14} | f0(P11, P12, T16)];
f0(P20, P21, <<>>) ->
    ({J23, J24, J25} = (case P21 of 100 -> {P20, (((P20 * P20) + P21) rem 3), P21}; _ -> {65536, P21, P20} end)), ({J29, J30, J31} = (case J25 of [H26 | T27] -> {H26, (fun(FnCallee) -> FnCallee(J25, J24) end)(pick(J23)), (case <<(J24):((J23 band 31))/integer-unsigned-big, (P20):(8)/integer-unsigned-little>> of <<Sub28/binary-unit:2>> -> P20; _ -> P20 end)}; _ -> {(J23 + P20), J24, J24} end)), {P20, P21, J23, J24, J25, J29, J30, J31}.

f1([]) ->
    ({J46, J47} = (if is_function(0, 0); is_function(0) -> {(-(3)), 2}; true -> {1, (-576460752303423487 + 1)} end)), J47;
f1([H33 | T34]) when ((H33 < 2) andalso (H33 >= 2)) ->
    (L35 = (((100 * H33) + H33) rem 3)), (L36 = (L35 band H33)), (L38 = (((L36 + 3) - (case <<((if is_reference(L35), is_integer(H33) -> L36; ((H33 band 3) =:= 0) -> L36; true -> H33 end)):(8)/integer-unsigned-big>> of <<Sub37/bitstring>> -> L36; _ -> L36 end)) + ((L36 - 1) - aux(H33, L35)))), (if (L38 == L35) -> [L36 | f1(T34)]; true -> [erlang:phash2({L36, L36}, 1000) | ?MODULE:f1(T34)] end);
f1([H40 | T41]) ->
    (L42 = erlang:phash2({H40, 0}, 1000)), (L43 = (H40 band L42)), (L44 = L43), [L43 | f1(T41)].

f2(P48, P50, P50, P51, <<0:8/integer-unsigned-big, B54:8/integer-unsigned-big, T55/bitstring>>, P53) when (P50 =< 2) ->
    (L56 = max(P50, P50)), f2(P48, ((L56 * L56) rem -7), (case (-5 =/= P50) of true -> 1; false -> B54 end), {P50, P50}, T55, P53);
f2(P57, P58, P59, P60, <<Sub63:3/binary, B64:60/integer-signed-little, T65/binary-unit:3>>, P62) when (byte_size(B64) > 0); (P58 /= P59) ->
    (L66 = (P59 + B64)), (L67 = max(P59, P59)), (if (P58 < -1), (tuple_size(P59) > 2) -> (if ((L67 =/= 0) orelse (P58 =:= 4)) -> f2([(L66 bxor L67) | Sub63], (if ((L66 band 3) =:= 0), (byte_size(P58) > 0) -> P59; true -> 255 end), (B64 + 3), [], T65, P62); true -> f2({L67, Sub63}, L67, P59, (P59 =/= B64), T65, P62) end); true -> (if (P58 =< 2) -> {P58, f2([(fun(FnCallee) -> FnCallee(P58, B64) end)(pick(1)) | Sub63], P58, P59, P60, T65, P62)}; true -> (begin (R70 = f2(P57, -5, P59, << <<(P59):16>> || <<C69:16>> <= <<(L67):(16)/integer-unsigned-little, ((L66 band 127))/utf8>> >>, T65, P62)), [{L67, L66, L67} | R70] end) end) end);
f2(P71, P72, P73, P74, P75, P76) ->
    P73.

f3([H78 | T79]) when (H78 > H78), (H78 > -1); is_binary(H78) ->
    f3(T79);
f3([H81 | T82]) ->
    (L86 = ((H81 - 3) - (case <<(97):(8)/integer-unsigned-big, (98):(8)/integer-unsigned-big, (99):(8)/integer-unsigned-big, (100):(8)/integer-unsigned-big, (101):(8)/integer-unsigned-big, (102):(8)/integer-unsigned-big, (103):(8)/integer-unsigned-big, (104):(8)/integer-unsigned-big, (105):(8)/integer-unsigned-big, (106):(8)/integer-unsigned-big, (107):(8)/integer-unsigned-big, (108):(8)/integer-unsigned-big, (109):(8)/integer-unsigned-big, (H81):(16)/float-big, (H81):(64)/float-big>> of <<B83:8/integer-signed-little, _:24/integer-unsigned-little>> -> B83; <<B84:60/integer-unsigned-big, B85/utf8>> -> 100; _ -> H81 end))), (L87 = erlang:phash2({L86, H81}, 1000)), f3(T82);
f3([]) ->
    ({J91, J92} = (case 65536 of [H89 | T90] -> {H89, H89}; _ -> {3, 255} end)), (L93 = ((J91 * J91) rem 1024)), L93.

aux(X, Y) ->
    (((X * Y) + Y) band 134217727).

module(1) ->
    no_module;
module(_) ->
    erlang.

pick(1) ->
    fun aux/2;
pick(2) ->
    (fun (A, B) -> (B - A) end);
pick(3) ->
    fun erlang:abs/1;
pick(_) ->
    fun erlang:max/2.

