%% seed: 2084
-module(fuzz_2084).
-compile([nowarn_unused_vars, nowarn_unused_function, nowarn_shadow_vars, nowarn_nomatch, nowarn_useless_building]).
-export([fuzz_cases/0, f0/6, f1/4, aux/2, module/1, pick/1]).

fuzz_cases() ->
    [
        {f0, [<<>>, <<>>, 4, lists:seq(1, 343), -2, 8]},
        {f0, [[], [], 10, [9, 2, 2, 3, 0, 134217727, 3, 11, 10, 12, 2, 4294967296, -2, 7, 7, -3, 9, 10, 4, 7, 12, 11, 2], 6, 8]},
        {f0, [[], {a, 3}, 0, 0.0, 7, 6]},
        {f0, [<<>>, [], 5, [10, 5, 10, 0, 9, 3, 9, 4, 11, -3, 9, 7, -2, 5, -2, 3, 9, 10, 4], 9223372036854775807, {1, a}]},
        {f0, [[], <<>>, 576460752303423488, [-2], 576460752303423485, 576460752303423485]},
        {f0, [[], <<>>, -576460752303423486, [18446744073709551616, -1, 6, -3, 5, -1, 4, 2147483647, 3, 11, -1, -3, -2, 4, 2, 9, 4, 1, 10, 6], 576460752303423490, -576460752303423489]},
        {f1, [<<0, 3, 0, 1, 3, 2, 2, 1>>, 7, 8, []]},
        {f1, [<<1, 3, 1, 2, 0, 3, 1, 1, 1, 3, 0, 1, 2, 1, 0, 0, 0, 0, 0, 2, 2, 1, 3, 3, 0, 0, 0, 0, 3, 0, 1, 3, 1, 3, 0, 1, 0, 3, 2, 2, 3, 0, 3, 1, 0, 0, 0, 2, 0, 1, 3, 1, 3, 3, 1, 2, 0, 0, 3, 2, 2, 3, 3, 0, 1, 0, 1, 1, 1, 1, 3, 3, 1, 0, 2, 3, 3, 3, 3, 0, 1, 3, 1, 2, 3, 2, 3, 0, 1, 2, 2, 0, 2, 3, 1, 0, 2, 2, 0, 0, 2, 0, 2, 2, 2, 1, 2, 1, 1, 0, 1, 2, 3, 3, 2, 3, 2, 1, 3, 3, 1, 3, 0, 2, 1, 0, 2, 0, 3, 0, 1, 3, 0, 3, 3, 1, 3, 2, 1, 0, 2, 2, 2, 2, 1, 3, 0, 3, 1, 3, 0, 2, 2, 2, 0, 2, 0, 2, 2, 3, 3, 1, 3, 3, 1, 0, 3, 3, 0, 3, 2, 2, 3, 2, 1, 2, 1, 0, 2, 1, 0, 2, 3, 2, 2, 3, 0, 2, 3, 2, 1, 0, 1, 3, 1, 2, 2, 0, 2, 0, 2, 0, 1, 3, 1, 1, 0, 2, 0, 3, 1, 1, 3, 2, 2, 1, 0, 3, 0, 1, 2, 0, 0, 2, 2, 0, 0, 1, 1, 0, 0, 0, 2, 1, 3, 1, 0, 0, 1, 3, 1, 2, 0, 0, 2, 0, 3, 1, 2, 0, 3, 2, 2, 0, 3, 3, 1, 2, 0, 3, 0, 1, 0, 0, 1, 0, 0, 3, 0, 2, 1, 2, 2, 0, 3, 2, 0, 1, 1, 3, 0, 1, 3, 2, 1, 3, 3, 1, 1, 0, 3, 1, 0, 1, 3, 1, 1, 2, 0, 0, 0, 2, 1, 3, 2, 1, 1, 0, 2, 2, 2, 3, 1, 3, 1, 2, 2, 0, 1, 0, 3, 1, 1, 1, 2, 1, 2, 1, 0, 1, 3, 0, 3, 2, 0, 2, 3, 2, 3, 0, 1, 0, 1, 1, 2, 3, 0, 1, 0, 2, 2, 2, 0, 1, 2, 2, 3, 3, 0, 0, 0, 3, 0, 2, 1, 1, 2, 0, 3, 2, 3, 2, 3, 1, 2, 2, 1, 3, 0, 1, 3, 2, 1, 0, 2, 3, 1, 1, 3, 1, 1, 1, 0, 1, 3, 0, 0, 0, 1, 3>>, 6, 10, <<>>]},
        {f1, [<<1, 1, 2, 2, 0, 0, 1, 1, 2, 0, 1, 0, 0, 1, 0, 1, 1, 0, 2, 3, 0, 2, 3, 2, 0, 1, 3, 2, 3, 3, 0>>, 5, 1, <<>>]},
        {f1, [<<2, 2, 2, 0, 2, 3, 1, 3, 0, 3, 0, 2, 2, 3, 3>>, -3, {1, a}, {1, a}]},
        {f1, [<<235, 223, 66, 45, 9, 42, 94, 189, 194, 211, 97, 81, 251, 37, 179, 69, 123, 46, 127, 181, 130, 240, 217, 29, 38, 27, 189, 18, 196, 18, 232, 120, 124, 1, 67, 60, 55, 123, 115, 135, 125, 253, 155, 225, 220, 242, 145, 131, 84, 195, 214, 16, 128>>, 576460752303423484, 576460752303423485, <<>>]},
        {f1, [<<3, 2, 2, 1, 1, 0, 2, 2, 2, 1, 0, 1, 2, 2, 0, 3, 1, 0, 0, 3, 3, 0, 3, 2, 3, 2, 1, 0, 1, 2, 0, 0, 2, 1, 2, 2, 0, 1, 1, 0, 2, 2, 3, 0>>, 576460752303423491, 7, <<>>]}
    ].

f0(P1, P2, P3, [H7 | T8], P5, P6) when (P6 < 2) ->
    (L11 = (if (P5 =< 0) -> (P3 - P5); is_map(H7), is_reference(P6) -> (case P1 of <<B9:8/integer-unsigned-little, Sub10/binary-unit:2>> when is_bitstring(B9) -> P3; _ -> 2 end); true -> (H7 div -1) end)), (L12 = (L11 - H7)), (L14 = (case <<(100):(64)/float-big, (H7):(8)/integer-unsigned-big>> of <<Sub13/binary>> -> L11; _ -> H7 end)), f0(<< <<(L11):8>> || <<C15:8>> <= <<(P5):(64)/float-big, (L12):(64)/float-big, (97):(8)/integer-unsigned-big, (98):(8)/integer-unsigned-big, (99):(8)/integer-unsigned-big, (100):(8)/integer-unsigned-big, (101):(8)/integer-unsigned-big, (102):(8)/integer-unsigned-big, (103):(8)/integer-unsigned-big, (104):(8)/integer-unsigned-big>> >>, << <<(L14):16>> || <<C16:16>> <= <<((case P2 of {ok, E17} -> -1; _ -> L11 end)):(32)/integer-unsigned-little, (((L12 * L14) rem -7)):(16)/integer-unsigned-big, ((H7 band 127))/utf16>> >>, P3, T8, (if ((P3 + 3) > 3), (L12 >= 65536) -> L12; true -> H7 end), P6);
f0(P18, P19, P20, [H24 | [H26 | T25]], P22, P23) when ((P20 =:= 7) orelse (P23 < 4)), is_pid(H24) ->
    ({M27, _} = {P22, H26}), f0(<<(P19)/bitstring, ((case P20 of 3 -> M27; ok -> P22; b -> M27; C28 -> H26 end)):(3)/integer-unsigned-big>>, <<(P19)/bitstring, (97):(8)/integer-unsigned-big, (98):(8)/integer-unsigned-big, (99):(8)/integer-unsigned-big, (100):(8)/integer-unsigned-big, (101):(8)/integer-unsigned-big, (102):(8)/integer-unsigned-big, (103):(8)/integer-unsigned-big>>, P20, T25, H26, P23);
f0(P29, P30, P31, [H35 | T36], P33, P34) ->
    (L39 = ((case P30 of <<>> -> (P33 + 3); <<B37:8/integer-signed-little, _/binary-unit:24>> -> (P31 + 3); _ -> ((P34 * H35) band 134217727) end) + ((P33 - P34) bxor ((P33 * P34) rem -7)))), (L40 = min((H35 + 3), min((case (7 =< P34) of true -> P34; false -> P31 end), (if is_list(P31) -> 100; (H35 /= P33) -> L39; true -> L39 end)))), f0((if is_binary(P33) -> P30; true -> [L40 | P30] end), #{k0 => H35, k1 => L40}, H35, T36, (if is_tuple(L40), is_boolean(L40) -> H35; true -> H35 end), (H35 - 2));
f0(P41, P42, P43, [], P45, P46) ->
    (L47 = element(2, {P43, P43, -1})), {P43, P45, P46, L47, P41, P42}.

f1(<<1:8/integer-unsigned-big, _/utf16, T52/binary-unit:16>>, P49, (-5 = P50), P51) when (P49 =< 1), is_function(P50) ->
    (L53 = element(2, {P49, P49, P49})), (L54 = (fun(FnCallee) -> FnCallee(P50, P49) end)(pick(P50))), (L55 = (if ((L54 =:= 4) andalso (L54 < 8)), (P50 < -5); ((L53 < 6) orelse (L53 < 5)) -> ((L53 * P50) band 255); is_atom(L54) -> (P49 + P50); true -> L53 end)), f1(T52, (P49 bxor 65536), P50, P51);
f1(<<B60:40/integer-unsigned-big, Sub61:3/binary, Sub62:4/binary, T63/bitstring>>, P57, P58, P59) when (P57 == 7); (P57 =/= -1), ((P57 < 8) orelse (P57 < 6)) ->
    (L65 = ((case B60 of 65536 -> P57; 1 -> B60; C64 -> B60 end) - max(B60, P58))), f1(T63, B60, P58, Sub62);
f1(<<Sub70:6/binary, B71:16/integer-signed-big, T72/bitstring>>, P67, P68, P69) ->
    f1(T72, P68, P68, P69);
f1(P73, P74, P75, P76) ->
    P73.

aux(X, Y) ->
    ((case <<(X):((Y band 31))/integer-unsigned-big, ((if (byte_size(Y) > 0) -> Y; ((Y =/= 6) orelse (Y < 7)) -> X; true -> X end)):(8)/integer-unsigned-big, (97):(8)/integer-unsigned-big, (98):(8)/integer-unsigned-big, (99):(8)/integer-unsigned-big, (100):(8)/integer-unsigned-big, (101):(8)/integer-unsigned-big, (102):(8)/integer-unsigned-big>> of <<B77:59/integer-signed-big, _/binary>> when (Y =< 1) -> Y; _ -> Y end) - (bnot (Y))).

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

