%% seed: 1141
-module(fuzz_1141).
-compile([nowarn_unused_vars, nowarn_unused_function, nowarn_shadow_vars, nowarn_nomatch, nowarn_useless_building]).
-export([fuzz_cases/0, f0/1, f1/3, f2/2, aux/2, module/1, pick/1]).

fuzz_cases() ->
    [
        {f0, [[11, 1, 5, 7, 0, 7, 11, 8, -1]]},
        {f0, [[]]},
        {f0, [[2, -2, 2147483647, 10, 11, 5, 5, -2, 7, 9, 5, 10]]},
        {f0, [[-2, 6, 134217728, -1, 8, 4, 6, 6, -2, 8, 1, 5, 4, 10, 3, 10]]},
        {f0, [[9, 12, 4, 7, -2147483648, 3, 4, 7, 3, 11, -2, 8]]},
        {f0, [[11, 5, -2, 5, 3, 5, -2, -1, -1, 5]]},
        {f1, [module(2), 3, -2]},
        {f1, [module(1), 166, 6]},
        {f1, [module(1), 29, 3]},
        {f1, [module(2), 19, 1]},
        {f1, [module(2), 29, 576460752303423491]},
        {f1, [module(4), 12, 576460752303423491]},
        {f2, [[10, 12, 2, 4, 576460752303423486, 5, 10, 10, 0, 11, 576460752303423486, 134217727, 10, -3, 10, 0, -576460752303423487], 6]},
        {f2, [[5, -3, 3, 0], 4]},
        {f2, [[0, 1, 3, 8, 12, 0, {1, a}, 1, 7, 3], 18446744073709551616]},
        {f2, [[], 8]},
        {f2, [[2, 7, 10, 5, -576460752303423487, -1, 0, 12, 6, 10, 10, -1, 7, 1, 1, -3, 3, -1], 9]},
        {f2, [[3, 1, 4, -1], 1]}
    ].

f0([]) ->
    (L15 = (case <<((255 bsr 7)):(8)/integer-unsigned-big, (97):(8)/integer-unsigned-big, (98):(8)/integer-unsigned-big, (99):(8)/integer-unsigned-big, (100):(8)/integer-unsigned-big, (101):(8)/integer-unsigned-big, (102):(8)/integer-unsigned-big, (103):(8)/integer-unsigned-big, (104):(8)/integer-unsigned-big, (105):(8)/integer-unsigned-big, (106):(8)/integer-unsigned-big, (107):(8)/integer-unsigned-big>> of <<B10:32/integer-unsigned-big, B11/utf32, Sub12/binary>> -> B11; <<B13:4/integer-unsigned-little, Sub14/binary-unit:16>> -> B13; _ -> 0 end)), (L16 = round(L15)), [];
f0([H2 | T3]) when (H2 > H2) ->
    (L4 = ((H2 band 65535) bsl 63)), erlang:send(self(), {eff, L4}), [(if is_map(H2) -> (L4 + H2); is_tuple(H2) -> L4; true -> ((L4 * H2) band 576460752303423487) end) | f0(T3)];
f0([H6 | T7]) when is_reference(H6) ->
    (L8 = (H6 / H6)), (if ((H6 band 2) =:= 0); is_boolean(L8) -> [[H6 | L8] | f0(T7)]; true -> [(2 - L8) | f0(T7)] end).

f1(P17, P18, (7 = P19)) when (P18 > 0), is_boolean(P18) ->
    ({J23, J24} = (case P19 of [H20 | T21] -> {H20, (case P18 of 1 -> P19; -1 -> H20; a -> H20; C22 when is_reference(P18) -> P18; C22 -> P19 end)}; _ -> {P19, P19} end)), [(J23 band P18) | f1(P17, (P18 - 1), P18)];
f1(P25, P26, P27) when (P26 > 0) ->
    (L28 = (if (P26 /= P27) -> P27; is_pid(P26); (P27 =/= P26) -> P27; true -> P26 end)), [{P27, P26, P27} | f1(P25, (P26 - 2), P27)];
f1(P29, 0, P31) ->
    (L32 = P31), ({J33, J34, J35} = (case L32 of 7 -> {P31, element(2, {P31, P31, L32}), L32}; _ -> {trunc((L32 / -5)), L32, 2} end)), J35.

f2([H38 | T39], (3 = P37)) when (H38 =< 2) ->
    ({J40, J41} = (if is_bitstring(P37) -> {min(P37, P37), ((H38 * H38) rem 1000003)}; true -> {P37, trunc((H38 / 100))} end)), (L42 = max((if ((P37 =:= 2) andalso (P37 =:= 2)), is_tuple(J41) -> J40; ((J41 < 0) orelse (J40 < 8)), (J40 =:= J41) -> J40; true -> H38 end), (H38 - 3))), (L48 = min(min(65536, P37), (case <<(max(7, J41)):(8)/integer-unsigned-big, (P37):((H38 band 31))/integer-unsigned-little, ((case <<(H38):(64)/float-big, ((case J41 of {a, E43} -> J41; {ok, E44, E45} -> E45; _ -> J41 end)):(32)/integer-unsigned-little>> of <<Sub46/binary-unit:16>> -> L42; _ -> J41 end)):(32)/integer-unsigned-big>> of <<_/binary>> -> L42; _ -> P37 end))), f2(T39, J41);
f2([H51 | T52], P50) ->
    erlang:send(self(), {eff, H51}), (L57 = (case <<(H51):(8)/integer-unsigned-big>> of <<B53:59/integer-unsigned-big, _:16/integer-unsigned-big, _/bitstring>> -> B53; <<B55:8/integer-signed-big, Sub56/bitstring>> -> H51; _ -> P50 end)), (L59 = (case <<(97):(8)/integer-unsigned-big, (98):(8)/integer-unsigned-big, (99):(8)/integer-unsigned-big, (100):(8)/integer-unsigned-big, (101):(8)/integer-unsigned-big, (102):(8)/integer-unsigned-big, (103):(8)/integer-unsigned-big, (104):(8)/integer-unsigned-big, (97):(8)/integer-unsigned-big, (98):(8)/integer-unsigned-big, (99):(8)/integer-unsigned-big, (100):(8)/integer-unsigned-big, (101):(8)/integer-unsigned-big, (102):(8)/integer-unsigned-big, (103):(8)/integer-unsigned-big, (104):(8)/integer-unsigned-big, (105):(8)/integer-unsigned-big, (97):(8)/integer-unsigned-big, (98):(8)/integer-unsigned-big, (99):(8)/integer-unsigned-big, (100):(8)/integer-unsigned-big>> of <<_:32/integer-unsigned-little, Sub58/bitstring>> -> max(L57, L57); _ -> min(2, L57) end)), f2(T52, (if (P50 > L59) -> H51; true -> H51 end));
f2([], P61) ->
    {P61}.

aux(X, Y) ->
    element(3, {Y, 65536, Y}).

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

