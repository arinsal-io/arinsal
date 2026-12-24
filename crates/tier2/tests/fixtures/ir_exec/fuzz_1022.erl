%% seed: 1022
-module(fuzz_1022).
-compile([nowarn_unused_vars, nowarn_unused_function, nowarn_shadow_vars, nowarn_nomatch, nowarn_useless_building]).
-export([fuzz_cases/0, f0/2, f1/3, aux/2]).

fuzz_cases() ->
    [
        {f0, [12, []]},
        {f0, [371, []]},
        {f0, [21, []]},
        {f0, [33, []]},
        {f1, [[], 11, <<0, 0, 3, 2, 0, 1, 1, 1, 3, 1, 3, 2, 3>>]},
        {f1, [[], 1, <<250, 218, 19, 79, 52, 96, 223, 50, 211, 36, 130, 164, 155, 231, 186, 56, 183, 179, 137, 120, 181, 215, 126, 39, 184, 86, 177, 188, 46>>]},
        {f1, [[], -2, <<116, 51, 75, 125, 93, 243, 59, 5, 100, 207, 180, 252, 149, 112, 191, 215, 248, 97, 102, 124, 238, 186, 214, 32, 168, 69, 177, 249, 9, 237, 91, 91, 39, 35, 27, 63, 101, 6, 166, 113, 204, 22, 91, 217, 183, 244, 26, 112, 24, 129, 178>>]},
        {f1, [[], 0, <<2, 3, 1, 3, 3, 0, 2, 0, 2, 0, 0, 1, 1, 1, 1, 1, 2, 1, 0, 3, 1>>]}
    ].

f0(P1, P2) when (P1 > 0), ((P1 band 1) =:= 0); (P1 > 0), (P1 /= -5), (P1 =:= P1) ->
    (L3 = aux(P1, P1)), (L4 = (((L3 * L3) + L3) rem -7)), (L5 = element(7, {P1, L4, P1})), (L6 = (L3 + L5)), (L9 = max(min(L4, (case L5 of 0 -> L5; L6 -> L3; b -> L5; C7 -> L4 end)), (case (case (L5 < L6) of true -> L5; false -> P1 end) of true -> L5; ok -> L6; C8 when ((L4 + 4) > 4) -> aux(P1, P1); C8 -> (L6 bsr 2) end))), (L10 = (L6 div L5)), ({M11, _} = {L3, L4}), (L12 = L6), (L13 = min(L6, L6)), (L14 = (((L6 * L12) + L13) band 134217727)), (L15 = (((case (L5 =:= L3) of true -> L12; false -> M11 end) + L12) - min(erlang:phash2({L9, L12}, 1000), L9))), (L16 = L12), (L17 = min((L14 + L14), L16)), (L18 = L13), (if (P1 > L5), (L9 >= 1) -> f0((P1 - 1), P2); true -> f0((P1 - 1), []) end);
f0(P19, P20) when (P19 > 0) ->
    (L21 = round(P19)), (L23 = (case P19 of L21 -> L21; C22 when (L21 /= 100) -> L21; C22 -> C22 end)), (L25 = (case (P19 div 8) of L21 -> (if is_list(L21), ((P19 - 1) > 0); (L21 >= P19) -> L23; (L21 =:= -5), (P19 /= 100); (P19 == -5) -> L21; true -> -0.0 end); -5 -> min(P19, P19); C24 when ((C24 =:= 6) orelse (C24 >= 8)) -> aux(P19, L21); C24 -> (L21 - P19) end)), (L26 = (((L21 * L21) + L23) band 576460752303423487)), (L27 = erlang:phash2({L26, P19}, 1000)), (L28 = (if ((L23 =/= 2) orelse (P19 >= 2)), is_integer(P19); ((L26 + 1) > 3) -> round(L23); true -> (case (-5 =/= L21) of true -> -5; false -> L27 end) end)), (L29 = (if (L27 > 255) -> (L27 + undefined); true -> element(1, {L26, L25, L27}) end)), f0((P19 - 2), {L23, P20});
f0(P30, P31) ->
    {P30, P31}.

f1(P32, P33, <<_:7/integer-signed-little, B35:8/integer-signed-big, T36/bitstring>>) when ((P33 =/= 1) orelse (P33 >= 3)) ->
    (L37 = (((P33 * P33) + 576460752303423486) rem 3)), (L38 = L37), (if (L38 > -5) -> f1(P32, L37, T36); true -> f1([], P33, T36) end);
f1(P39, P40, <<B42:1/integer-signed-big, B43:60/integer-unsigned-little, Sub44:7/binary, T45/bitstring>>) ->
    (L47 = max(B43, (case P40 of 100 -> P40; C46 when (P40 >= B42), ((B43 band 1) =:= 0) -> C46; C46 -> P40 end))), f1(P39, P40, T45);
f1(P48, P49, P50) ->
    {P49, P48, P50}.

aux(X, Y) ->
    (if is_atom(X) -> (Y + Y); (X =:= X) -> Y; true -> (Y - X) end).

