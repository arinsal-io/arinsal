%% seed: 2321
-module(fuzz_2321).
-compile([nowarn_unused_vars, nowarn_unused_function, nowarn_shadow_vars, nowarn_nomatch, nowarn_useless_building]).
-export([fuzz_cases/0, f0/5, f1/5, f2/5, aux/2, module/1, pick/1]).

fuzz_cases() ->
    [
        {f0, [<<>>, 2, 12, [12, 1, -1, 12, 9, 8, 11, 12, -2, 11, 2, 8], <<>>]},
        {f0, [576460752303423488.0, 10, -1, [-3, 4, 6, 10, 2], -134217729]},
        {f0, [<<>>, 2147483647, 2, [2, 12, 7, 134217728, 8, 9, -576460752303423489, 4, 11, 6, 11, 5, 10], {a, 3}]},
        {f0, [[], 3, -0.0, [6, [], 8, 3], []]},
        {f0, [11, 576460752303423487, 8, [9, 1, 4, -3, -1, 4, 10, 8, 5, 1, -1, 4, -2, 6, 12, 2, 7, -3], <<>>]},
        {f0, [#{1 => 2}, 8, 7, [2, -3, 9, 6, 8, -1, 11, 1, 5, 9, 4, 6, 1, 0, 6, 3], <<>>]},
        {f1, [[], pick(1), 8, 9, <<221, 196, 101, 217, 204, 194, 23>>]},
        {f1, [<<>>, pick(5), 12, -3, <<3, 2>>]},
        {f1, [[], pick(4), 0, -576460752303423487, <<1, 3, 2, 1, 3, 0, 0, 3, 1>>]},
        {f1, [[], pick(4), true, true, <<2, 1, 2, 2, 3, 2, 0, 3, 2, 3, 3, 1, 0, 1, 0, 3, 2, 1, 3, 0, 2, 1, 1, 2, 1, 2, 3, 2, 3, 3, 3, 0, 1, 2, 0, 2, 0, 3, 3, 3, 3, 2, 2, 3, 2, 2, 1, 2, 3, 3, 1, 3, 3, 3, 1, 0, 2, 2>>]},
        {f1, [undefined, pick(2), -1, 576460752303423485, <<2, 3, 2, 1, 3, 2, 2, 0, 0, 0, 3, 2, 0, 1, 3, 0, 1, 0, 3, 0, 0, 1, 2, 1, 0, 1, 1, 3, 1, 2, 3, 0, 2, 3, 1, 3, 3, 3, 0, 2, 2, 1, 0, 0, 3, 3, 2, 1, 2, 1>>]},
        {f1, [[], pick(3), 576460752303423485, 0, <<1, 2, 1, 0, 1, 1, 0, 3, 3, 3, 0, 0, 1>>]},
        {f2, [[], fuzz_self, 22, module(4), 11]},
        {f2, [[], fuzz_self, 256, module(1), -2]},
        {f2, [[], fuzz_self, 28, module(7), 12]},
        {f2, [[], fuzz_self, 31, module(6), -3]},
        {f2, [[], fuzz_self, 264, module(4), 12]},
        {f2, [[], fuzz_self, 3, module(2), 576460752303423488]}
    ].

f0(P10, P11, P12, [], P14) ->
    (L18 = (case <<(P12):((P12 band 31))/integer-unsigned-big, ((P12 band 127))/utf32, (97):(8)/integer-unsigned-big, (98):(8)/integer-unsigned-big, (99):(8)/integer-unsigned-big, (100):(8)/integer-unsigned-big>> of <<Sub15/bitstring>> -> P12; <<B16:4/integer-unsigned-little, Sub17/binary-unit:16>> when ((P11 band 2) =:= 0) -> P11; _ -> P11 end)), ({J22, J23} = (case P14 of [H19 | T20] -> {(case (P12 =:= L18) of true -> L18; false -> H19 end), H19}; _ -> {(case <<(L18):((P11 band 31))/integer-unsigned-little, (97):(8)/integer-unsigned-big, (98):(8)/integer-unsigned-big, (99):(8)/integer-unsigned-big, (100):(8)/integer-unsigned-big, (101):(8)/integer-unsigned-big, (102):(8)/integer-unsigned-big, (103):(8)/integer-unsigned-big, (104):(8)/integer-unsigned-big, (105):(8)/integer-unsigned-big, (106):(8)/integer-unsigned-big, (107):(8)/integer-unsigned-big, (108):(8)/integer-unsigned-big>> of <<_/bitstring>> when ((P11 + 2) > 1); (bit_size(P12) > 1) -> -5; _ -> P11 end), L18} end)), {P11, P12, L18, J22, J23, P10, P14};
f0(P1, P2, P3, [H6 | T7], P5) ->
    (L8 = (P3 - 1)), (L9 = H6), f0(P1, P2, 65536, T7, {P3, P5}).

f1(P24, P25, P26, P27, <<B29:8/integer-unsigned-big, T30/bitstring>>) ->
    ({M31, _} = {B29, P26}), (L32 = (B29 - 2)), (L38 = (case P24 of <<B33:1/integer-unsigned-little, B34:24/integer-unsigned-big>> -> 3; <<B35:4/integer-unsigned-big, Sub36/binary>> -> (if ((L32 =/= 0) andalso (P27 >= 0)) -> ((P26 band 65535) bsl 54); ((M31 band 1) =:= 0); (L32 =:= M31) -> (P26 + 1); true -> (L32 + P27) end); _ -> ((begin (M37 = module(P27)), M37:max(B29, M31) end) - (M31 - P27)) end)), [(if is_binary(L38); is_integer(M31) -> L38; true -> L32 end) | f1(P24, P25, (P27 + L32), P27, T30)];
f1(P39, P40, P41, P42, <<>>) ->
    ({J46, J47} = (case P39 of [H44 | T45] -> {T45, H44}; _ -> {(P42 + 2), P39} end)), (if (J46 =:= J47) -> eq; true -> J46 end).

f2(P48, P49, P50, P51, P52) when (P50 > 0), is_float(P52); (P50 > 0), ((P50 band 1) =:= 0) ->
    ({J53, J54, J55} = (if ((P52 band 1) =:= 0) -> {P50, false, (P50 /= P52)}; true -> {(255 - 3), abs(P52), (P50 + P50)} end)), ({J56, J57, J58} = (if ((J53 >= 8) orelse (J55 =:= 6)), (J54 == -5); (P52 > 100), (P50 < J54) -> {(((J53 * J55) + J55) band 255), (if ((J55 >= 8) orelse (J53 =/= 4)) -> J53; true -> J53 end), J54}; true -> {J53, P52, J53} end)), f2(P48, P49, (P50 - 2), P51, P52);
f2(P59, P60, P61, P62, (2 = P63)) when (P61 > 0), (P61 == P61); (P61 > 0), is_map(P63) ->
    ({J68, J69} = (case P61 of [H64 | T65] -> {(fun(FnCallee) -> FnCallee(H64, H64) end)(pick(P61)), H64}; _ -> {(case P59 of {a, E66, E67} -> P61; _ -> P61 end), P61} end)), f2({-134217729, P59}, P60, (P61 - 2), P62, (J69 - J68));
f2(P70, P71, P72, P73, P74) when (P72 > 0) ->
    (L75 = P73:max(65536, P72)), f2(P70, P71, (P72 - 1), P73, P72);
f2(P76, P77, P78, P79, P80) ->
    P80.

aux(X, Y) ->
    ((if is_boolean(Y) -> 7; ((Y band 3) =:= 0); is_list(Y) -> Y; true -> X end) - max(X, Y)).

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

