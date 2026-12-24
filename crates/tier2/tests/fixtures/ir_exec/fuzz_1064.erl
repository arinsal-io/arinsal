%% seed: 1064
-module(fuzz_1064).
-compile([nowarn_unused_vars, nowarn_unused_function, nowarn_shadow_vars, nowarn_nomatch, nowarn_useless_building]).
-export([fuzz_cases/0, f0/1, f1/5, f2/2, f3/2, aux/2]).

fuzz_cases() ->
    [
        {f0, [[-3]]},
        {f0, [[3, -3, 4, 4, 3, 5, 10, 6, 11, 6, 12, 12, 6, 7, 1]]},
        {f0, [[-2, 9]]},
        {f0, [[12, 4, -2, 7, 5, 4, 3]]},
        {f1, [162, [], -0.0, 12, -3]},
        {f1, [6, [], [], 10, -2147483648]},
        {f1, [2, 0, [], 9, -2]},
        {f1, [40, undefined, [], 3, 1]},
        {f2, [27, 9]},
        {f2, [19, -3]},
        {f2, [31, false]},
        {f2, [33, 576460752303423486]},
        {f3, [[-3, 10, 11, 9, 10], 3]},
        {f3, [[8, 12, -1, -576460752303423489, 0, 12], -3]},
        {f3, [[1 | [2 | [12 | [2 | [5 | [0 | [0 | [7 | [-1 | [-1 | [10 | -2]]]]]]]]]]], 2]},
        {f3, [[9, -1, 0.0, 9], 8]}
    ].

f0([]) ->
    {};
f0([H2 | T3]) when ((H2 =/= 5) orelse (H2 =/= 4)), (H2 =< 7) ->
    (L4 = H2), [(if (L4 /= -5) -> L4; true -> H2 end) | f0(T3)];
f0([H6 | T7]) ->
    (L8 = (((H6 * H6) + H6) band 255)), (L9 = (bnot (0))), (L10 = (if ((L9 < 4) andalso (H6 >= 5)) -> min(255, L8); (L9 < L8) -> (H6 - -1); true -> H6 end)), (if ((L9 =/= 2) andalso (L10 =:= 8)); ((L10 =:= 6) andalso (H6 =:= 3)) -> f0(T7); true -> [{H6, L9, L9} | f0(T7)] end).

f1(P12, P13, P14, P15, P16) when (P12 > 0), ((P15 < 0) andalso (P16 =/= 0)), (P16 < P12) ->
    (L17 = (P15 rem P15)), [(P16 rem 1) | f1((P12 - 2), [], P14, L17, P15)];
f1(P18, P19, P20, P21, P22) when (P18 > 0), (P21 =:= P22) ->
    (L23 = (P21 rem P21)), f1((P18 - 2), P19, (bnot (P21)), erlang:phash2({P22, P22}, 1000), element(2, {L23, P21, P18}));
f1(P24, P25, P26, P27, P28) when (P24 > 0) ->
    (L29 = (if (P24 =< 0) -> ((P28 * P28) rem -7); true -> P24 end)), (L30 = trunc(P24)), (L31 = ((L30 * P27) rem -7)), (L35 = (case L30 of P28 -> (-(L30)); b -> (if is_integer(L30) -> L29; (L29 >= 255), (P27 > 255); ((P24 band 3) =:= 0), ((P27 =/= 3) andalso (L29 < 8)) -> (L31 band L31) end); 65536 -> (case (P28 - L30) of 255 -> (((L29 band 65535) bsl 0) bsr 9); L31 -> (case P24 of 100 -> P27; C32 -> L31 end); C33 when ((L30 =/= 0) andalso (L31 =:= 7)); (L30 < 255) -> (if is_list(P27), is_float(C33) -> L29; true -> L30 end); C33 -> L31 end); C34 -> (((C34 * P27) + L30) rem 3) end)), (L36 = (-5 - P28)), (L37 = (((L36 * L36) + L31) band 134217727)), (L38 = element(2, {L35, L37, L29})), (L39 = (if (P28 == L31) -> L36; (P24 > L36) -> min(L31, L37); true -> L37 end)), (L40 = ((L38 * L38) rem -7)), (L42 = ((case L35 of -1 -> L31; -5 -> 1; 7 -> P28; C41 when ((L39 band 3) =:= 0) -> -1; C41 -> L40 end) - element(2, {0, L40, L35}))), (if is_integer(L40) -> f1((P24 - 1), P25, [], L38, L38); true -> [((L40 band 65535) bsl 54) | f1((P24 - 1), P25, P26, (if (L30 < 65536) -> -1; (L38 < L37) -> L42; true -> L42 end), (L36 bor P28))] end);
f1(0, P44, P45, P46, P47) ->
    {P46, P47, P44, P45}.

f2(P48, P49) when (P48 > 0), (P49 < P48), (P49 /= P48) ->
    (L50 = P48), (L51 = erlang:phash2({P48, P48}, 1000)), (L52 = erlang:phash2({L50, L50}, 1000)), (L53 = (65536 + L51)), (L54 = (if (L51 == L50) -> L53; true -> L51 end)), (L55 = L52), (L56 = element(L55, {P49, P49, L53})), (L58 = (case L55 of 255 -> L51; 255 -> L55; -1 -> b; C57 -> L56 end)), (L59 = (L58 - L55)), (L60 = L59), (L61 = erlang:phash2({L52, P49}, 1000)), (L62 = (bnot (L58))), [(if (L56 /= 0) -> L61; (L51 =/= 1) -> L54; true -> P49 end) | f2((P48 - 2), (if ((L50 =:= 6) orelse (L59 =:= 4)), (L55 =/= L54); (L60 < L53) -> L55; true -> L60 end))];
f2(P63, P64) when (P63 > 0), (P64 < 255) ->
    (L65 = P64), (L68 = (case (case P63 of L65 -> P64; 100 -> P64; -5 -> b; C66 when (P64 =/= P63) -> L65; C66 -> P63 end) of 7 -> trunc(L65); -5 -> trunc(L65); 65536 -> (P63 - P64); C67 -> L65 end)), (L70 = min((case P64 of 255 -> L68; 2 -> P64; C69 when (P63 == -1) -> C69; C69 -> L68 end), (L68 div 1))), (L71 = ((P64 * L68) rem 1024)), (L72 = (if (L65 =< -5) -> erlang:phash2({L70, L70}, 1000); true -> min(element(L70, {P63, L68, L68}), aux(L68, L70)) end)), [{P64, P63, L65, L68, L70, L71, L72} | f2((P63 - 2), P64)];
f2(P73, P74) when (P73 > 0), (P74 =/= P74) ->
    erlang:send(self(), {eff, P73}), (L75 = min(((if (P73 >= -1), ((P74 band 2) =:= 0) -> P74; (P74 < P73) -> P73; true -> P74 end) rem 8), P73)), [{P74, P73, L75} | ?MODULE:f2((P73 - 1), P74)];
f2(0, P77) ->
    [].

f3([H80 | T81], P79) when (H80 =:= P79), (H80 =< P79) ->
    (L82 = (H80 - ((if (H80 > 2) -> H80; (P79 =:= 0) -> P79; true -> P79 end) - (H80 bor P79)))), (if (H80 >= -5) -> [(-5 bxor H80) | f3(T81, H80)]; true -> [(case H80 of 100 -> P79; L82 -> 3; 2 -> H80; C83 when (L82 =< -1); ((L82 =/= 4) orelse (H80 =:= 2)), (H80 >= L82) -> 1.0; C83 -> H80 end) | ?MODULE:f3(T81, P79)] end);
f3([H86 | T87], P85) when (H86 == 65536) ->
    (L88 = H86), ({M89, _} = {P85, H86}), (L91 = (case M89 of 100 -> M89; C90 when (L88 =< 65536); is_float(L88) -> H86; C90 -> C90 end)), (L93 = (case (if (L88 >= -1) -> M89; true -> L88 end) of 1 -> ((P85 * L88) band 576460752303423487); C92 when ((L91 >= 7) andalso (C92 >= 2)) -> C92; C92 -> ((C92 * L88) rem 1000003) end)), [(case 100 of 3 -> L93; -1 -> L93; 255 -> L91; C94 when ((L93 =:= 0) orelse (L88 >= 2)) -> L88; C94 -> L88 end) | f3(T87, (if (L93 == L93) -> P85; ((L88 =/= 2) andalso (L88 =/= 2)), ((P85 =:= 7) andalso (L88 < 0)) -> M89; true -> L93 end))];
f3([H97 | T98], P96) when (H97 > P96), ((H97 =/= 4) orelse (P96 >= 8)) ->
    (L100 = min((case P96 of -1 -> H97; -5 -> P96; C99 -> P96 end), -5)), ({M101, _} = {L100, P96}), [{L100, H97, H97} | f3(T98, (case M101 of 100 -> L100; 255 -> M101; C102 when ((M101 >= 2) andalso (L100 =/= 7)) -> H97; C102 -> M101 end))];
f3([], P104) ->
    P104.

aux(X, Y) ->
    min(X, (X - X)).

