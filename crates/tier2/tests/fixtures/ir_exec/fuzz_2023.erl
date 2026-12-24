%% seed: 2023
-module(fuzz_2023).
-compile([nowarn_unused_vars, nowarn_unused_function, nowarn_shadow_vars, nowarn_nomatch, nowarn_useless_building]).
-export([fuzz_cases/0, f0/2, f1/6, f2/6, f3/2, aux/2, module/1, pick/1]).

fuzz_cases() ->
    [
        {f0, [[], [0, 2, 12, 4, 12, 9, -2, 5]]},
        {f0, [a, [5, 7, -2, -2, -1, 0, -3, -1, 9, 12, -3, 9]]},
        {f0, [<<>>, [7, 7, 8, 8, 8, 3, 8]]},
        {f0, [[], [8, 8, 2]]},
        {f0, [<<>>, [-3, 11, 11]]},
        {f0, [0.0, [9, 5, 0, 10, 12, 10, 5, 7, 6, 11, 11, -3]]},
        {f1, [1, 9, -1, 25, -2, -1]},
        {f1, [-1, -1, 1, 30, 7, 5]},
        {f1, [4, #{1 => 2}, 9, 8, 12, 2]},
        {f1, [6, 576460752303423488, <<0, 1>>, 33, 2, 8]},
        {f1, [8, 4, -576460752303423484, 23, -576460752303423491, 576460752303423490]},
        {f1, [576460752303423484, 2, 6, 35, -576460752303423485, 576460752303423485]},
        {f2, [7, -134217729, lists:seq(1, 343), 11, [], module(0)]},
        {f2, [-2, -576460752303423489, [-1, 3, 8, 4, 2, 3, -3, 6, 2, 7, 4, 0, 12, -1, -1, -2, 4, 12, 4, 12], 4, [], module(7)]},
        {f2, [10, [], [12, -1, 12, 9, 10, 2, 10, 6, 4, 11, 0, 8, 11, -2, 12], true, [], module(6)]},
        {f2, [2, 6, [-1, 10, 5, 10, 8, 10, 9, 4], b, <<>>, module(2)]},
        {f2, [576460752303423489, 576460752303423490, [10, 1, 6, 8, 3, 2, 6, 1, 4, 9, 576460752303423487, -3, 7, 8, 12, -2, 10, -3, -2, 9, 9, -1, 9], 7, [], module(3)]},
        {f2, [-576460752303423488, -576460752303423489, [-3, 2, 9, 8, -3, -2, 576460752303423486, -3, -9223372036854775808, -1, -3, 9, 9], 576460752303423484, <<0, 1, 2>>, module(6)]},
        {f3, [{1, a}, 11]},
        {f3, [1, 4]},
        {f3, [[], 25]},
        {f3, [[], 7]},
        {f3, [[], 220]},
        {f3, [[], 5]}
    ].

f0(P1, [H3 | T4]) when ((H3 =:= 7) andalso (H3 =:= 4)) ->
    (L7 = (case P1 of <<B5:4/integer-unsigned-little, _/binary-unit:16>> -> (B5 + H3); _ -> (if ((H3 rem 5) > 0), is_integer(H3); (H3 =< 3) -> H3; true -> H3 end) end)), (L8 = H3), ({M9, _} = {0, L7}), (L10 = (L8 =/= L7)), (if (tuple_size(H3) > 2) -> (if is_binary(H3); ((L8 =/= 5) andalso (L7 >= 8)) -> [[L10 | -5] | f0((case <<(L7)/utf8>> of <<Sub11/binary>> -> L10; <<Sub12/bitstring>> -> L8; _ -> 0 end), T4)]; true -> [{M9, L7, 7} | f0((if (M9 >= 255), is_function(L7, 1) -> P1; true -> [L8 | P1] end), T4)] end); true -> (if (byte_size(L8) > 2); ((H3 - 2) > 4) -> [M9 | f0(P1, T4)]; true -> [trunc(L10) | f0(<<(P1)/binary, (M9):(32)/float-big, (97):(8)/integer-unsigned-big, (98):(8)/integer-unsigned-big, (99):(8)/integer-unsigned-big, (100):(8)/integer-unsigned-big, (101):(8)/integer-unsigned-big, (L7):((-5 band 31))/integer-unsigned-big>>, T4)] end) end);
f0(P13, [H15 | [H17 | T16]]) ->
    (L18 = (-3.0 / H15)), (L19 = H15), ({J22, J23, J24} = (case P13 of [H20 | T21] -> {L18, H20, (H20 + H17)}; _ -> {H17, aux(L18, L19), (H15 + 2)} end)), (L25 = (trunc(J22) + (bnot (J23)))), (L27 = (case J23 of 255 -> J24; 3 -> J23 end)), (L29 = (case P13 of {ok, E28} -> J24; _ -> H15 end)), (L30 = round(J24)), (L31 = H17), (L32 = L19), (L33 = ((-1 * J24) band 134217727)), (L38 = (case P13 of <<B34:12/integer-signed-big, Sub35/binary>> when (L29 =/= L29) -> (J23 - L27); <<Sub36:6/bitstring, _/binary>> -> (J24 + -5); _ -> (L32 rem 1) end)), (L40 = (case <<((L30 - J24)):(8)/integer-unsigned-little, ((1 + 3)):(32)/integer-unsigned-little, (L38):(64)/float-big>> of <<_/bitstring>> -> ((L30 band 65535) bsl 27); _ -> (L38 + L38) end)), [{L40, J24, L27} | f0(P13, T16)];
f0(P41, []) ->
    [].

f1(P43, P44, P45, P46, P47, (0 = P48)) when (P46 > 0), is_port(P47); (P46 > 0), (tuple_size(P44) > 1), (P44 == 100) ->
    [[65536 | P47] | f1((P45 - P44), P44, P47, (P46 - 1), (P47 + P48), P48)];
f1(P49, P50, P51, P52, P53, P54) when (P52 > 0), (P51 == 100) ->
    (L55 = (if (tuple_size(P54) > 2) -> ((7 * P52) band 18446744073709551615); true -> ((P53 - 1) + (-0.0 + 1)) end)), (L56 = (L55 + (fun(FnCallee) -> FnCallee(L55, P54) end)(pick(P52)))), (L58 = (if ((P49 >= 8) orelse (P53 < 6)) -> (case L55 of {ok, E57} -> L56; _ -> L55 end); (P49 >= P54) -> round(L56); true -> (((P52 * P51) + P51) rem -7) end)), [{P49, P50, P51, P53, P54, P52, L55, L56, L58} | f1((L56 + 3), L58, P51, (P52 - 1), P53, P54)];
f1(P59, P60, P61, P62, P63, P64) when (P62 > 0) ->
    ({M65, _} = {P64, P62}), [(if (bit_size(P60) > 2); (byte_size(M65) > 1) -> 65536 end) | f1(P59, P60, (begin (M66 = module(M65)), M66:max(576460752303423486, P59) end), (P62 - 2), P63, aux(M65, P64))];
f1(P67, P68, P69, 0, P71, P72) ->
    ({J75, J76} = (case P71 of [H73 | T74] -> {H73, 7}; _ -> {P68, 100} end)), (L77 = (case (-5 == 7) of true -> P71; false -> P72 end)), (L78 = (if is_number(J75) -> L77; is_bitstring(P67) -> J75; true -> J76 end)), (L79 = (((P71 * J76) + L77) band 134217727)), (self() ! {eff, P67}), (L82 = min((case L77 of {ok, E80, E81} -> aux(E80, E81); _ -> (bnot (J75)) end), aux(L79, P68))), ({J88, J89, J90} = (if (tuple_size(P68) > 2); is_boolean(P72) -> {trunc((L77 / L78)), (case <<(J75):(16)/float-big, (L79)/utf32, ((case (L82 =< 7) of true -> L78; false -> -3.0 end)):(8)/integer-unsigned-big>> of <<Sub83:9/bitstring, Sub84:6/binary, Sub85/binary>> when is_function(P72); (J76 /= 3) -> P68; <<Sub86:4/bitstring, B87:3/integer-unsigned-little>> when is_pid(P72) -> L82; _ -> ok end), 1}; true -> {L78, L78, ((L82 * L79) band 134217727)} end)), (L91 = ((J89 * J88) rem 1024)), (L98 = (case <<(97):(8)/integer-unsigned-big, (98):(8)/integer-unsigned-big, (99):(8)/integer-unsigned-big, (100):(8)/integer-unsigned-big, (101):(8)/integer-unsigned-big, (J89):(64)/float-big, (97):(8)/integer-unsigned-big, (98):(8)/integer-unsigned-big, (99):(8)/integer-unsigned-big, (100):(8)/integer-unsigned-big, (101):(8)/integer-unsigned-big, (102):(8)/integer-unsigned-big, (103):(8)/integer-unsigned-big, (104):(8)/integer-unsigned-big, (105):(8)/integer-unsigned-big>> of <<B92:1/integer-unsigned-big, B93:24/integer-signed-little, Sub94/bitstring>> when ((B93 - 2) > 4) -> (bnot (B93)); <<B95:64/integer-unsigned-little, Sub96/bitstring>> -> (begin (M97 = module(L91)), M97:min(L91, B95) end); _ -> (aux(J75, L91) - (-(L78))) end)), ({J102, J103, J104} = (case J90 of [H99 | T100] -> {(((L98 * -5) + H99) band 255), (L98 - J88), (J89 bxor 0.0)}; _ -> {(case J90 of 7 -> P72; C101 -> L77 end), L98, element(2, {L98, L79, J90})} end)), (L108 = (case <<(L98):((L91 band 31))/integer-unsigned-little, ((if is_boolean(L77), ((J104 =/= 1) orelse (J90 =:= 7)) -> J90; true -> P71 end)):(32)/integer-unsigned-big>> of <<B105:8/integer-unsigned-little, _:24/integer-unsigned-big>> -> (case J75 of 255 -> L78; 2 -> J103; C106 when is_reference(J88) -> B105; C106 -> B105 end); _ -> (case J102 of 3 -> L98; C107 when ((P69 =/= 6) orelse (P72 =:= 1)) -> P71; C107 -> 7 end) end)), ({J111, J112, J113} = (case L108 of [H109 | T110] -> {min(H109, L108), J104, H109}; _ -> {P72, max(2, 65536), L91} end)), [].

f2(P129, P130, [], P132, P133, P134) ->
    (L135 = (if (P129 >= 0) -> P129; true -> P132 end)), (L136 = (P130 rem -1)), (L140 = ((P129 + (P129 + 1)) - (if is_function(P130) -> (case P133 of <<Sub137/bitstring>> -> P129; <<B138:16/integer-signed-big, Sub139/binary>> -> L135; _ -> L136 end); true -> element(3, {L136, P132, 3}) end))), L136;
f2(P114, P115, [H120 | T121], P117, P118, P119) ->
    ({J126, J127, J128} = (case P117 of [H122 | T123] -> {(P115 - a), H120, (case P118 of {a, E124, E125} -> P117; _ -> P115 end)}; _ -> {(if is_function(H120, 2) -> P114; is_function(H120, 2); ((P114 =:= 8) orelse (P117 >= 1)) -> P115; true -> P115 end), H120, ((P117 * 100) rem 1024)} end)), f2(J127, P115, T121, (J128 rem 1), P118, P119).

f3(P141, P142) when (P142 > 0), is_tuple(P142) ->
    (L143 = aux(P142, P142)), ({M144, _} = {L143, L143}), (L145 = abs(L143)), [{L143, M144, M144} | f3(P141, (P142 - 2))];
f3(P146, P147) when (P147 > 0) ->
    (L148 = (P147 - 3)), (L149 = max((case (P147 =:= P147) of true -> L148; false -> P147 end), (if (byte_size(P147) > 1); (P147 >= L148) -> (if is_function(P147) -> L148; true -> -9223372036854775808 end); true -> ((P147 * P147) band 18446744073709551615) end))), ({J152, J153} = (case P147 of [H150 | T151] -> {P147, L149}; _ -> {(P147 + 3), P147} end)), (if (bit_size(L148) > 2) -> [(L148 + L149) | f3(#{k0 => P147, k1 => L149}, (P147 - 1))]; true -> [(case P146 of {ok, E155} -> J153; _ -> (if is_boolean(L149) -> L149; true -> L148 end) end) | f3(<< <<(L149):8>> || <<C154:8>> <= <<(2):(32)/float-big>> >>, (P147 - 1))] end);
f3(P156, P157) ->
    ({J162, J163} = (case P157 of [H158 | T159] -> {(case T159 of <<>> when is_map(H158); is_boolean(H158) -> H158; <<B160:40/integer-unsigned-big, _:8/integer-unsigned-big, _/bitstring>> when is_function(B160, 2), (tuple_size(H158) > 0); ((H158 + 4) > 3) -> H158; _ -> H158 end), (H158 /= H158)}; _ -> {0, 100} end)), J162.

aux(X, Y) ->
    (case Y of {a, E164, E165} -> (Y band Y); {ok, E166} -> (1 - Y); _ -> X end).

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

