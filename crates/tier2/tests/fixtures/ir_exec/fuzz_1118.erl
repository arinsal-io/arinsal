%% seed: 1118
-module(fuzz_1118).
-compile([nowarn_unused_vars, nowarn_unused_function, nowarn_shadow_vars, nowarn_nomatch, nowarn_useless_building]).
-export([fuzz_cases/0, f0/1, f1/3, f2/2, f3/6, aux/2, module/1, pick/1]).

fuzz_cases() ->
    [
        {f0, [4]},
        {f0, [204]},
        {f0, [7.0]},
        {f0, [22]},
        {f0, [22]},
        {f0, [-1]},
        {f1, [[{2, 576460752303423486}, {-2, 9}, {11, 12}, {9, -2}], 2, {a, 3}]},
        {f1, [[{-3, 2}, {6, 10}, {4, 8}, {11, 2}, {4, -3}, {-3, 3}, {4294967296, 1}, {11, 9}], 1, []]},
        {f1, [[], 5, -3]},
        {f1, [[{-2, 12} | [{8, 12} | [{5, 3} | [{1, 4} | 4]]]], 1.0, []]},
        {f1, [[{8, 5}, {1, 0}, {10, 9}, {11, 6}, {5, 5}, {11, -2}, {-1, 3}, {-3, 5}, {3, 1}, {3, -1}, {-1, 1}, {0, 11}, {-2, 11}, {9, 3}, {-2, 2}, {5, 1}, {-3, 2}, {11, 1}, {7, 5}], 2, []]},
        {f1, [[{3, 7}, {1, 9}, {-3, 3}, {-3, 9}, {3, 1}, {6, -2}, {6, 6}, {-1, 11}, {-3, 4}, {11, 4}, {6, 11}, {3, -3}, {-134217729, 11}, {1, 10}, {1, 12}, {5, 2}, {12, -3}, {0, -576460752303423488}, {-3, 8}], 576460752303423489, 3]},
        {f2, [3, <<23, 183, 81, 178, 215, 208, 180, 123, 82, 113, 151, 170, 251, 254, 76, 247, 23, 49, 206, 26, 8, 177, 249, 165, 208, 63, 227, 52, 151, 238, 227, 93, 221, 37, 103, 57, 203, 227, 21>>]},
        {f2, [7, <<19, 108, 49, 104, 27, 203, 229, 12, 160, 98, 209, 125, 25, 139, 126, 6, 24, 111, 169, 214, 228, 117, 199, 107, 37, 150, 122, 51, 214, 3, 72, 46, 205, 72, 203, 26, 100, 168, 32, 212, 82, 163, 186, 124, 105, 188, 26, 56, 229, 107, 250>>]},
        {f2, [-2, <<119, 89, 16, 187, 84, 61, 25, 78, 125, 222, 40, 27, 120, 187, 165, 28, 59, 27, 84, 216, 185, 60, 228, 151, 155, 49, 176, 247, 23, 110, 111>>]},
        {f2, [576460752303423487, <<95, 7, 108, 211, 65, 47, 12, 47, 176, 201, 69, 99, 50, 8, 67, 112, 224>>]},
        {f2, [3, <<1, 2, 1, 3, 0, 3, 3, 3, 2, 2, 1, 3, 0, 1, 3, 1, 1, 0, 1, 2, 1, 2, 3, 1, 2, 0, 1, 0, 2, 0, 1, 0, 3>>]},
        {f2, [2, <<2, 2, 1, 2, 1, 3, 2, 0, 3, 3, 2, 2, 3, 3, 3, 2, 3, 2, 2, 0, 1, 0, 3, 0, 3, 3, 3, 2, 3, 3, 0, 1, 0, 2, 0, 3, 1, 3, 1, 1, 1, 0, 2, 2, 0, 3, 1, 3>>]},
        {f3, [lists:seq(1, 483), -3, 2, -3, 0, 9]},
        {f3, [[2, 134217728, 8, 4, 8, 12], 9, 2, 0, -2, -2147483648]},
        {f3, [[7, 10, 0, 2, true, 12, 10, 9, 10, 7, 1, -2, 10, 3, 5, -1, 8, 11, 576460752303423488, 0, -3, 10], [], 2, 2, -3, -2]},
        {f3, [[6, 11, 5, 2, 4, 0, 8, 6, 2, 12, 9, 4, 6, 8, 7, [], 4, 2, 6, -3], true, true, 0.0, <<0, 1, 2>>, <<0, 1, 2>>]},
        {f3, [[-3], -576460752303423489, 576460752303423489, 5, -576460752303423485, 576460752303423485]},
        {f3, [[8, 2, 2147483647, 0, -3, 3, -3, -1, 10, 11, 4, 3, 9, 7, -2, 9], -3, -576460752303423487, 576460752303423487, -576460752303423488, 8]}
    ].

f0(P1) when (P1 > 0), is_tuple(P1) ->
    (L2 = (((P1 * P1) + P1) band 134217727)), (L3 = (P1 - L2)), (L4 = (P1 div -1)), (L5 = (L2 - 1)), (L6 = max(L5, L2)), (L7 = L2), (L8 = ((L4 * L4) rem 1024)), (L9 = (L4 / L6)), (L13 = (case <<(97):(8)/integer-unsigned-big, (98):(8)/integer-unsigned-big, (99):(8)/integer-unsigned-big, (100):(8)/integer-unsigned-big, (101):(8)/integer-unsigned-big, (102):(8)/integer-unsigned-big, (103):(8)/integer-unsigned-big, (104):(8)/integer-unsigned-big, (105):(8)/integer-unsigned-big, (106):(8)/integer-unsigned-big, (107):(8)/integer-unsigned-big, (97):(8)/integer-unsigned-big, (98):(8)/integer-unsigned-big, (99):(8)/integer-unsigned-big, (100):(8)/integer-unsigned-big, (101):(8)/integer-unsigned-big, (102):(8)/integer-unsigned-big, (97):(8)/integer-unsigned-big, (98):(8)/integer-unsigned-big, (99):(8)/integer-unsigned-big, (100):(8)/integer-unsigned-big, (101):(8)/integer-unsigned-big, (102):(8)/integer-unsigned-big>> of <<Sub10/binary-unit:16>> when ((L7 =/= 2) orelse (L4 >= 4)) -> 100; <<B11:12/integer-unsigned-big, Sub12/binary-unit:2>> -> L3; _ -> L2 end)), (L14 = (P1 - 1)), (L15 = L14), (L16 = (L6 + 3)), (L26 = (case <<(97):(8)/integer-unsigned-big, (98):(8)/integer-unsigned-big, (99):(8)/integer-unsigned-big, (100):(8)/integer-unsigned-big, (97):(8)/integer-unsigned-big, (98):(8)/integer-unsigned-big, (99):(8)/integer-unsigned-big>> of <<B17/utf32, Sub18:1/bitstring, Sub19/binary-unit:16>> -> trunc(B17); <<Sub20/bitstring>> -> (case <<((case L4 of 1 -> L6; 0 -> L16; undefined -> L15; C21 when (L15 =< P1) -> L8; C21 -> L9 end)):(8)/integer-unsigned-little>> of <<B22:4/integer-unsigned-big, B23:1/integer-unsigned-little, Sub24/binary-unit:24>> -> L16; <<Sub25/binary>> -> L4; _ -> L8 end); _ -> L2 end)), (L27 = trunc((L8 / L5))), (if is_pid(L15) -> [{P1, L2, L3, L4, L5, L6, L7, L8, L9, L13, L14, L15, L16, L26, L27} | f0((P1 - 1))]; true -> (if ((L5 band 2) =:= 0); is_boolean(L27) -> [[L15 | L5] | ?MODULE:f0((P1 - 1))]; true -> [{P1, L2, L3, L4, L5, L6, L7, L8, L9, L13, L14, L15, L16, L26, L27} | f0((P1 - 1))] end) end);
f0(P28) when (P28 > 0), ((P28 + 1) > 2); (P28 > 0), (P28 =:= P28) ->
    (L29 = (P28 - 1)), (L30 = (L29 + 1)), (L31 = ((L30 * P28) band 576460752303423487)), [(case <<((L30 band 127))/utf8, (L30):(16)/float-big, (L31):((3 band 31))/integer-unsigned-little>> of <<B32:4/integer-signed-big, Sub33/binary-unit:3>> -> L31; _ -> L29 end) | f0((P28 - 1))];
f0(P34) when (P34 > 0), ((P34 + 4) > 2) ->
    [(begin (M35 = module(P34)), M35:max(P34, P34) end) | ?MODULE:f0((P34 - 1))];
f0(P36) ->
    P36.

f1([{H40, H41} | T42], P38, P39) when ((H40 >= 5) andalso (H41 >= 2)); (P38 =:= H40) ->
    (L43 = H41), [(case P39 of {a, E44, E45} -> P38; _ -> H40 end) | f1(T42, H40, P39)];
f1([{H49, H50} | T51], P47, P48) ->
    ({J55, J56, J57} = (case P48 of [H52 | T53] -> {(0 + H49), H49, (case <<(97):(8)/integer-unsigned-big, (98):(8)/integer-unsigned-big, (99):(8)/integer-unsigned-big, (100):(8)/integer-unsigned-big, ((H52 div H49)):(3)/integer-unsigned-big, ((-5 bor H52)):(16)/integer-unsigned-little>> of <<_:3/integer-signed-big, Sub54/binary-unit:16>> -> H52; _ -> H52 end)}; _ -> {(H49 - P47), H49, (H49 + 3)} end)), (L59 = (case J56 of -1 -> 3; -5 -> 1.0; C58 when ((H49 =/= 3) andalso (H50 =/= 1)) -> J55; C58 -> C58 end)), [{P47, H49, H50, J55, J56, J57, L59} | f1(T51, P47, <<(P48)/binary, ((J57 band 127))/utf16>>)];
f1([], P61, P62) ->
    [].

f2((0 = P63), <<2:8/integer-unsigned-big, B65/utf8, T66/bitstring>>) when ((P63 =:= 5) orelse (B65 =:= 8)) ->
    (L68 = (case (B65 bor P63) of b -> (B65 < B65); 255 -> ((B65 * P63) rem 1000003); C67 -> P63 end)), (L72 = (case <<((case B65 of 0 -> L68; -5 -> L68; 255 -> P63; C69 -> L68 end)):(8)/integer-unsigned-big>> of <<_/binary-unit:2>> when (B65 > -5); ((L68 band 3) =:= 0) -> (fun(FnCallee) -> FnCallee(B65, B65) end)(pick(L68)); <<_/bitstring>> -> max(P63, 65536); _ -> (L68 - P63) end)), (L74 = (((case B65 of 0 -> B65; -1 -> B65; B65 -> L72; C73 -> 3 end) - (B65 - L72)) rem L68)), (if ((L72 =:= 6) orelse (B65 >= 8)) -> [(case T66 of <<B75:16/integer-signed-big, B76:4/integer-unsigned-big, Sub77/bitstring>> -> B65; _ -> L68 end) | f2(L68, T66)]; true -> [(L72 bsr 7) | f2(L74, T66)] end);
f2(P78, <<B80:8/integer-unsigned-big, Sub81:6/bitstring, T82/binary-unit:16>>) when (byte_size(B80) > 2) ->
    (L84 = (B80 + ((case P78 of 65536 -> P78; 7 -> P78; P78 -> B80; C83 -> B80 end) band element(3, {B80, -1, P78})))), [(case Sub81 of <<1:3/integer-unsigned-little, _/utf8, Sub85/binary-unit:16>> -> L84; <<Sub86:8/bitstring, Sub87/binary-unit:16>> -> B80; _ -> L84 end) | f2((if (P78 == 1), ((B80 >= 6) orelse (P78 =:= 6)) -> B80; true -> 65536 end), T82)];
f2(P88, <<>>) ->
    P88.

f3([H96 | T97], P91, P92, P93, P94, P95) when is_function(P93, 2), is_float(P91); is_tuple(P93) ->
    erlang:send(self(), {eff, P93}), (if ((P93 band 1) =:= 0) -> (begin (R98 = f3(T97, P91, P92, (if ((P91 + 3) > 4); is_bitstring(P92), is_map(P92) -> H96; true -> P92 end), P94, P95)), {{H96, P92, 100}, R98} end); true -> f3(T97, (P94 + 2), (case 255 of 7 -> H96; C99 -> P95 end), P93, P94, P94) end);
f3([H106 | T107], P101, P102, P103, P104, P105) when ((P102 < 0) andalso (P104 >= 2)); is_list(H106), (P104 == P101) ->
    (L108 = (((P105 * P102) + P101) rem 3)), f3(T107, H106, P102, (((P105 * P104) + P105) rem 1000003), H106, (if (tuple_size(P103) > 1) -> H106; ((P105 - 2) > 2), (byte_size(P105) > 0) -> L108 end));
f3([H115 | T116], P110, P111, P112, P113, P114) ->
    f3(T116, (if ((P113 - 5) > 0) -> H115; (H115 < 3) -> P112; true -> 255 end), P111, P112, 7, H115);
f3([], P118, P119, P120, P121, P122) ->
    {P118, P119, P120, P121, P122}.

aux(X, Y) ->
    ((X + Y) bsr 3).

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

