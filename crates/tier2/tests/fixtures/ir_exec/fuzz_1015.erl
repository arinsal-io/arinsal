%% seed: 1015
-module(fuzz_1015).
-compile([nowarn_unused_vars, nowarn_unused_function, nowarn_shadow_vars, nowarn_nomatch, nowarn_useless_building]).
-export([fuzz_cases/0, f0/1, f1/6, f2/5, aux/2]).

fuzz_cases() ->
    [
        {f0, [[12, -3, 8, 1, 0, 1, 4]]},
        {f0, [lists:seq(1, 524)]},
        {f0, [[134217727, 6, 3]]},
        {f0, [[4 | [7 | [3 | [4 | 7]]]]]},
        {f1, [8, 5, 12, 11, [8, 0, 6, 11, 6, 5, -576460752303423489, 4, 4], 11]},
        {f1, [3, 5, 3, 5, [9, 8, 5, 12, 11, -1, 1, 0, 7, 7, 2, 1, 9, -3, 2, 6, 4, 8, -2, 5, 12, 9, 9], 7]},
        {f1, [134217728, -1, 10, -3.0, [12 | [6 | [3 | [12 | [2 | [6 | [-2 | [9 | [0 | [2 | [1 | [-2 | [12 | [[] | [6 | [8 | [11 | [8 | [0 | {1, a}]]]]]]]]]]]]]]]]]]], 7]},
        {f1, [11, 12, 3, -2, [0, 8, {1, a}, 2, 10], 6]},
        {f2, [[], [-1, 134217728, -1, 9, -1, 2, -3, 11, 6, 6, 1, -1, 7, 4], [], 12, 12]},
        {f2, [[], lists:seq(1, 538), [], -2, 4]},
        {f2, [9, [1, -2, -1, 0], [], {1, a}, 2147483647]},
        {f2, [{1, a}, [], [], -0.0, 11]}
    ].

f0([H2 | T3]) when ((H2 band 1) =:= 0) ->
    (L4 = ((H2 * H2) rem -7)), (L5 = (max(L4, erlang:phash2({H2, L4}, 1000)) rem L4)), (L6 = (element(3, {L4, H2, 0}) + L4)), (L7 = H2), [[L4 | L6] | f0(T3)];
f0([H9 | T10]) when (H9 >= 100) ->
    (L11 = ((if ((H9 band 3) =:= 0) -> aux(H9, H9); ((H9 band 2) =:= 0) -> (if is_list(H9); is_list(H9) -> H9; ((H9 band 1) =:= 0) -> H9; true -> H9 end); true -> element(3, {H9, H9, H9}) end) - H9)), (L12 = max(L11, H9)), [{H9, L11, L12} | f0(T10)];
f0([H14 | T15]) ->
    [{255, -5, H14} | f0(T15)];
f0([]) ->
    [].

f1(P60, P61, P62, P63, [], P65) ->
    [];
f1(P17, P18, P19, P20, [H23 | T24], P22) when ((H23 + 4) > 1), (P19 =< 2) ->
    (L25 = 3), (L27 = (case (P18 - P19) of 0 -> erlang:phash2({P20, L25}, 1000); C26 when ((P17 >= 7) orelse (P17 =/= 5)), ((P22 =/= 4) orelse (H23 =:= 0)) -> round(P17); C26 -> ((if (P18 =< P18); ((L25 band 2) =:= 0) -> H23; true -> H23 end) + P20) end)), (L28 = ((((P22 * P18) + P17) rem 1000003) + (case (P17 =< H23) of true -> L27; false -> L27 end))), (L29 = aux(2, L27)), (L30 = element(3, {P17, L29, L29})), (L31 = ((abs(L29) band 65535) bsl 63)), (L32 = P22), (L33 = L31), ({M34, _} = {L33, L32}), (L38 = (if ((L28 + 5) > 4), (H23 > 0); (L33 =< 65536), (P17 > -5) -> (case (case L32 of 65536 -> L30; 255 -> L27; 7 -> P19; C35 when ((P17 - 1) > 3) -> 0; C35 -> P20 end) of -1 -> (case (M34 < L33) of true -> L28; false -> M34 end); C36 -> min(P19, L31) end); true -> (case (((P17 * L32) + L33) band 576460752303423487) of 65536 -> ((L31 * P19) band 576460752303423487); 0 -> max(P20, M34); C37 when (L32 =/= L33) -> (P22 rem -3); C37 -> (P19 div -3) end) end)), [{L38, L33, L32} | f1((case P22 of a -> L31; -5 -> P20; C39 when (P17 >= 3) -> L31; C39 -> L27 end), P18, P19, H23, T24, 65536)];
f1(P40, P41, P42, P43, [H46 | T47], P45) when ((P40 < 5) andalso (P43 >= 6)) ->
    (if is_number(P43) -> [(case P43 of -5 -> P43; 7 -> P43; P45 -> H46; C48 -> P43 end) | f1(H46, P41, H46, (case (P41 =:= P45) of true -> P40; false -> H46 end), T47, (if (H46 > -5), (P43 > H46) -> P42; (P43 =:= P43) -> P45; true -> -5 end))]; true -> (if is_list(P40); (P42 =:= H46) -> [{P40, P41, P42, P43, P45, H46} | ?MODULE:f1(P40, P43, P43, P42, T47, (P41 - P43))]; true -> [((0 * P45) rem 3) | f1(max(P40, H46), H46, 100, 7, T47, (((P41 band 65535) bsl 54) bsr 15))] end) end);
f1(P49, P50, P51, P52, [H55 | T56], P54) ->
    (L57 = (-(H55))), (if (P54 /= P54), ((P50 < 8) andalso (H55 =:= 5)) -> [P49 | f1(P50, P50, P51, P52, T56, (case P50 of 0 -> P51; 255 -> P54; 2 -> P52; C58 when ((C58 =:= 3) andalso (L57 < 4)); (P52 =< 2) -> H55; C58 -> L57 end))]; true -> [{-576460752303423489, P50, P54} | f1(abs(P51), L57, L57, L57, T56, (case P54 of true -> 2; C59 when ((P52 band 1) =:= 0) -> H55; C59 -> P52 end))] end).

f2(P66, [H71 | T72], P68, P69, P70) when ((P69 rem 3) > 3) ->
    (L73 = (if (H71 =/= P69), ((P69 + 1) > 0) -> (case (P69 =:= P70) of true -> H71; false -> -5 end); true -> (H71 + H71) end)), (L74 = (L73 band P70)), (L75 = ((if (L73 =/= 3) -> erlang:phash2({P70, H71}, 1000); (L74 =:= 255); (H71 < L74), ((L74 band 1) =:= 0) -> min(L74, L74) end) div H71)), (L76 = L74), (L77 = ((L73 * L76) rem -7)), (if ((L73 band 1) =:= 0) -> [[H71 | L75] | f2([(case (L75 =/= L75) of true -> P70; false -> H71 end) | P66], T72, (if (P70 > -5); ((L76 =/= 2) andalso (L74 =:= 3)) -> P66; true -> [L76 | P66] end), L76, P69)]; true -> [(case ((L73 * L73) band 18446744073709551615) of 100 -> (L73 bsr 0); 1 -> ((L77 * L77) band 18446744073709551615); C79 when (H71 > P69), ((L76 band 1) =:= 0) -> (if (C79 =/= 100) -> L76; true -> L76 end); C79 -> (L75 bsr 0) end) | f2(P68, T72, (case L76 of true -> L75; 65536 -> 0; C78 -> 65536 end), L75, L74)] end);
f2(P80, [H85 | T86], P82, P83, P84) when ((H85 band 2) =:= 0) ->
    (L88 = ((case 0 of P83 -> P84; C87 -> C87 end) bxor element(3, {P84, 65536, P83}))), (L89 = (if ((L88 band 2) =:= 0) -> (case (H85 < P83) of true -> P84; false -> L88 end); is_atom(L88), ((H85 - 1) > 2) -> (if ((L88 =:= 0) orelse (P83 =/= 8)); (P83 =:= P84) -> max(L88, P83); ((P84 band 2) =:= 0) -> (if ((L88 band 1) =:= 0); (H85 =/= P83), (P84 /= 3) -> H85; ((P84 =/= 5) andalso (P84 =/= 3)) -> L88; true -> P84 end); true -> (((P83 * H85) + L88) band 134217727) end); true -> abs(L88) end)), [(case H85 of 100 -> L89; 255 -> L88; undefined -> H85; C90 -> C90 end) | f2((if (P83 < P84) -> P80; true -> [P83 | P80] end), T86, {P84, H85}, (if (H85 == 65536) -> P84 end), P83)];
f2(P91, [], P93, P94, P95) ->
    [].

aux(X, Y) ->
    X.

