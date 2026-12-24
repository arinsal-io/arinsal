%% seed: 1111
-module(fuzz_1111).
-compile([nowarn_unused_vars, nowarn_unused_function, nowarn_shadow_vars, nowarn_nomatch, nowarn_useless_building]).
-export([fuzz_cases/0, f0/1, f1/1, f2/3, f3/3, aux/2]).

fuzz_cases() ->
    [
        {f0, [21]},
        {f0, [31]},
        {f0, [15]},
        {f0, [264]},
        {f1, [[{4, 12}, {10, -2}, {1, 576460752303423486}, {12, 8}, {10, 3}, {0, 5}, {9, 0}, {6, 7}, {12, 8}, {0, 4}, {12, 2}, {12, 1}, {1, -1}, {12, 10}, {9223372036854775807, 12}, {-1, 4}, {6, 10}]]},
        {f1, [[{(Q58 band 7), Q58} || Q58 <- lists:seq(1, 272)]]},
        {f1, [[{0, 2}, {12, 2}, {7, 9}, {1, []}, {8, 134217728}, {10, -3}, {1, 3}, {8, -2}, {10, 5}, {1, 11}, {1, 5}, {6, 12}, {1, 1}, {-2, -3}]]},
        {f1, [[{3, 7}, {1, 0}, {10, 6}, {4, 3}, {10, 2.5}, {-1, 12}, {4, 0}, {3, -1}, {0, -3}, {6, 1}]]},
        {f2, [7, -2, [5, 5, 11, -3]]},
        {f2, [9, 6, [6, 5, 1, 5, 0, -1, -1, 2, 3]]},
        {f2, [4, 10, [2 | [-2 | [-9223372036854775808 | [-1 | [-3 | [12 | [10 | 6]]]]]]]]},
        {f2, [12, 12, [6, -1, 10, 5, 10, 4, 12, -2, 7, 11, 2, -3, 11, 3]]},
        {f3, [576460752303423486, 25, -3]},
        {f3, [0, 40, 10]},
        {f3, [ok, 124, 12]},
        {f3, [-0.0, 331, -1]}
    ].

f0(P1) when (P1 > 0), (P1 =/= P1) ->
    (L2 = (if (P1 /= P1); (P1 < 1), ((P1 =:= 6) andalso (P1 >= 4)) -> ((if (P1 /= P1) -> P1; (P1 =:= P1), ((P1 < 4) andalso (P1 =:= 6)) -> P1; true -> P1 end) band (P1 bxor P1)); true -> max((P1 div P1), min(P1, P1)) end)), (L3 = ((((L2 * P1) + L2) rem 3) + ((P1 div P1) + max(P1, L2)))), (L4 = (P1 rem L2)), (L5 = (if ((L2 - 1) > 4), ((L4 band 1) =:= 0) -> (bnot (L4)); true -> ((if ((L2 band 1) =:= 0) -> 1; true -> L4 end) bor (if ((P1 band 3) =:= 0); (L4 /= 7), (L4 =:= L3) -> L2; true -> L2 end)) end)), (L6 = ((L4 * L2) band 18446744073709551615)), (L9 = (if (L2 =/= L6), ((L2 band 1) =:= 0) -> (case (case 255 of 0 -> L5; 100 -> P1; C7 -> 2.5 end) of a -> L5; L2 -> (L5 + L5); C8 when is_float(L2) -> max(L6, L2); C8 -> min(L5, C8) end); ((L3 band 3) =:= 0) -> aux(L4, L6); true -> ((L3 + L5) bsr 2) end)), (L11 = ((case L5 of 0 -> L9; 0 -> L3; -5 -> L6; C10 when (L2 > 3) -> L3; C10 -> L6 end) + (7 + L6))), (L12 = ((bnot (L11)) bsr 2)), [[7 | L11] | f0((P1 - 2))];
f0(P13) when (P13 > 0), (P13 >= P13), ((P13 < 4) andalso (P13 =:= 6)); (P13 > 0), (P13 > P13) ->
    erlang:send(self(), {eff, P13}), (L15 = ((case (if ((P13 < 5) orelse (P13 =/= 8)) -> P13; (P13 == -5) -> -5; true -> P13 end) of true -> (if (P13 > 0) -> P13; (P13 == 100) -> P13; true -> P13 end); C14 when ((P13 =/= 8) andalso (P13 =/= 8)), is_number(P13) -> (C14 - P13); C14 -> ((C14 * P13) rem 1024) end) - min(P13, (100 + P13)))), (L17 = (case (if (P13 < 0) -> L15; true -> L15 end) of 2 -> P13; C16 -> min(L15, L15) end)), [{L17, P13, L17} | f0((P13 - 2))];
f0(P18) when (P18 > 0) ->
    (L19 = (P18 + (if (P18 < P18), (P18 =< 2) -> (-(P18)); (P18 /= 1) -> (P18 - P18); true -> ((P18 * P18) band 18446744073709551615) end))), erlang:send(self(), {eff, L19}), (if (L19 =< P18), (P18 =:= L19) -> [(if ((P18 >= 2) andalso (L19 >= 2)) -> L19; (L19 < 65536) -> P18; true -> P18 end) | f0((P18 - 2))]; true -> [(-(P18)) | f0((P18 - 2))] end);
f0(0) ->
    [].

f1([{H22, H23} | T24]) when (H22 /= H23) ->
    (L25 = ((H22 * H22) rem -7)), (L26 = H22), (L27 = L26), f1(T24);
f1([{H29, H30} | T31]) ->
    (L33 = ((case H30 of 7 -> H30; 100 -> H30; 255 -> 100; C32 -> 2 end) band erlang:phash2({H29, H30}, 1000))), erlang:send(self(), {eff, L33}), (if (H29 < H29) -> f1(T31); true -> f1(T31) end);
f1([]) ->
    {}.

f2(P35, P36, [H38 | T39]) ->
    (L41 = (case H38 of P35 -> P36; 65536 -> P35; C40 when ((C40 band 2) =:= 0), (P35 =:= 0) -> P35; C40 -> P35 end)), erlang:send(self(), {eff, H38}), (L42 = (max(aux(H38, P36), (P36 bxor H38)) - aux(P36, L41))), [(((P36 * L42) + 3) rem -7) | f2((L41 rem H38), P36, T39)];
f2(P43, P44, []) ->
    [].

f3(P46, P47, P48) when (P47 > 0), (P48 == P48) ->
    (L49 = erlang:phash2({P46, b}, 1000)), [(case P48 of -1 -> P46; 1 -> P47; C50 -> P48 end) | f3((if (P47 =:= 3), (P48 == 1); ((P47 >= 0) orelse (P47 >= 2)), ((P47 + 5) > 3) -> P48; ((P48 band 4) =:= 0) -> 100; true -> -5 end), (P47 - 1), P48)];
f3(P51, P52, P53) when (P52 > 0) ->
    (L54 = round(P52)), (if (P51 > L54); ((P53 < 7) orelse (P51 =/= 5)), ((L54 >= 7) orelse (P51 =/= 7)) -> f3(L54, (P52 - 2), P51); true -> f3(1, (P52 - 2), aux(P53, P52)) end);
f3(P55, 0, P57) ->
    {P55, P57}.

aux(X, Y) ->
    ((Y rem 1) - (if (Y > 100) -> X; true -> Y end)).

