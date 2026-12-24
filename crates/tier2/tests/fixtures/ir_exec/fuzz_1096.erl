%% seed: 1096
-module(fuzz_1096).
-compile([nowarn_unused_vars, nowarn_unused_function, nowarn_shadow_vars, nowarn_nomatch, nowarn_useless_building]).
-export([fuzz_cases/0, f0/4, f1/2, f2/1, f3/2, aux/2]).

fuzz_cases() ->
    [
        {f0, [27, 2, 7, 9]},
        {f0, [21, 4, 5, 12]},
        {f0, [15, {1, a}, 3, 0.0]},
        {f0, [1, {1, a}, {1, a}, 1.0]},
        {f1, [-3, 6]},
        {f1, [3, -1]},
        {f1, [-3.0, 11]},
        {f1, [0, 14]},
        {f2, [[5, -3, 9, 8, 5, 4, 9]]},
        {f2, [[-576460752303423488, 9, 10, 576460752303423487, 7, 12, 5, -1, -3, 5, 9, -1]]},
        {f2, [[7, -134217729, -2, 3, 0, 2, 12, 3, -1, 4, 12, 1, -1, 2, 8, -3, 10, -2]]},
        {f2, [[-3, 11, 3, 10, 2.5, 10, 4, 12, -2, 1, -1, -2, 12, 5, 12, 9]]},
        {f3, [[], []]},
        {f3, [[-2, 4, 12], {1, a}]},
        {f3, [[4, 5, 2, 0.0, -3, -2, 10, 11, 7], []]},
        {f3, [[-2, 9, -3, -3, -1, -2, 9, 4, 2, 2, 11, 8, -3], 7]}
    ].

f0(P1, P2, P3, P4) when (P1 > 0), (P2 >= -5), (P1 == 0) ->
    (L5 = (P4 rem 3)), (L6 = round(L5)), [(if ((P2 rem 3) > 3) -> P1; is_integer(P2), ((P1 - 5) > 4); (P1 =< 100) -> L6; true -> P2 end) | f0((P1 - 2), P2, P2, P4)];
f0(P7, P8, P9, P10) when (P7 > 0), ((P8 =/= 2) andalso (P7 >= 3)) ->
    (L11 = element(3, {P10, P9, P7})), (L12 = aux(L11, P8)), [(aux(P9, P9) bsr 1) | f0((P7 - 2), (P8 - P7), P8, P7)];
f0(P13, P14, P15, P16) when (P13 > 0) ->
    (L18 = (case (P13 bxor 576460752303423488) of 2 -> erlang:phash2({P13, P13}, 1000); C17 when ((P16 >= 3) orelse (P15 < 0)); (P15 =:= 2), ((P13 =/= 2) orelse (P15 >= 8)) -> (C17 - P13); C17 -> (C17 - C17) end)), ({M19, _} = {P13, P14}), (L20 = aux(P15, P15)), (L21 = (((M19 * L18) + P15) band 576460752303423487)), (L22 = (P13 + L20)), [(-(M19)) | ?MODULE:f0((P13 - 2), (-(-5)), P15, L22)];
f0(0, P24, P25, P26) ->
    {P24, P25, P26}.

f1(P27, P28) when (P28 > 0), (P27 =< 0); (P28 > 0), (P28 =< 2) ->
    (L29 = P27), (L31 = (case P27 of 0 -> L29; 7 -> P28; C30 -> P28 end)), (L32 = (if (P28 >= 255), (L31 > 2); (L29 == P28) -> aux(L29, P27); (P28 =/= -5) -> erlang:phash2({L29, L29}, 1000); true -> L29 end)), (if ((P28 + 3) > 0); (P27 =:= 3) -> f1(P27, (P28 - 2)); true -> (if (L31 >= 3), (L29 /= P28); (L32 /= 0), (P27 < 7) -> ?MODULE:f1((case L32 of L32 -> L32; C33 -> C33 end), (P28 - 2)); true -> f1(P27, (P28 - 2)) end) end);
f1(P34, P35) when (P35 > 0), (P35 >= P35), (P34 >= 0); (P35 > 0), (P34 =/= 7) ->
    (L36 = (((P35 * P35) + P35) band 18446744073709551615)), (L39 = (case (P34 + P35) of 3 -> (case (L36 == L36) of true -> P34; false -> P34 end); P34 -> L36; 7 -> (case P35 of 7 -> P34; -1 -> P35; C37 -> P35 end); C38 -> aux(L36, P35) end)), (L40 = erlang:phash2({L39, L36}, 1000)), f1((if ((L40 < 8) orelse (L40 >= 1)) -> L40; is_list(P35), is_float(L40); (P34 > -1), ((L40 band 2) =:= 0) -> 4294967296; true -> 0 end), (P35 - 2));
f1(P41, P42) ->
    {P41, P42}.

f2([]) ->
    {};
f2([H44 | T45]) when (H44 =:= H44) ->
    (if (H44 =< H44); is_list(H44), is_atom(H44) -> (if ((H44 =/= 4) orelse (H44 =/= 6)); ((H44 rem 4) > 3) -> [{H44, H44, H44} | f2(T45)]; true -> [aux(H44, H44) | ?MODULE:f2(T45)] end); true -> f2(T45) end);
f2([H47 | T48]) ->
    (L49 = element(H47, {H47, -1, H47})), [{L49, H47, H47} | ?MODULE:f2(T48)].

f3([], P68) ->
    P68;
f3([H53 | T54], P52) when (H53 /= H53), (H53 /= 3) ->
    (L55 = (if (H53 =< 2) -> (H53 - H53); (H53 > -1) -> min(H53, H53); true -> (H53 - H53) end)), erlang:send(self(), {eff, L55}), f3(T54, [(if (H53 > -1) -> H53; true -> H53 end) | P52]);
f3([H58 | T59], P57) when ((H58 =:= 3) orelse (H58 < 0)) ->
    (L60 = element(2, {H58, H58, H58})), (if is_number(L60), (L60 =< 100); ((H58 - 1) > 3) -> (if ((L60 =/= 4) andalso (H58 < 5)) -> f3(T59, P57); true -> f3(T59, [(case L60 of 255 -> L60; 3 -> H58; 1 -> H58; C61 when is_atom(C61); ((L60 < 0) orelse (H58 =/= 6)) -> C61; C61 -> 65536 end) | P57]) end); true -> f3(T59, P57) end);
f3([H64 | T65], P63) ->
    (L66 = (if ((H64 =/= 3) andalso (H64 =/= 5)) -> H64; true -> H64 end)), f3(T65, H64).

aux(X, Y) ->
    (if ((Y < 8) orelse (Y =:= 7)) -> trunc(Y); ((X >= 1) orelse (X >= 8)), (X < Y); (Y =< 1), ((Y - 2) > 1) -> (((Y * Y) + X) band 255); true -> max(X, X) end).

