%% seed: 1103
-module(fuzz_1103).
-compile([nowarn_unused_vars, nowarn_unused_function, nowarn_shadow_vars, nowarn_nomatch, nowarn_useless_building]).
-export([fuzz_cases/0, f0/6, f1/2, aux/2, module/1, pick/1]).

fuzz_cases() ->
    [
        {f0, [7, -3, 5, 5, lists:seq(1, 402), 8]},
        {f0, [8, 0, -576460752303423489, 8, [6], 7]},
        {f0, [8, 0, 11, 2, [11 | [-1 | [-1 | [-3 | [4 | [8 | [9 | [-2 | 1]]]]]]]], {a, 3}]},
        {f0, [6, 4, 10, 1, [-2, 10, 6, -1, 9, 2, 5, 1, 12, 2, 2, 1, 7, 5, -3.0, 10], 1]},
        {f0, [6, 576460752303423489, -576460752303423484, -3, [7, 10, 7, 0, 5, 5, 0, 5, -3, 10, -1, 3, 0, 1, 12], -576460752303423490]},
        {f0, [576460752303423488, -576460752303423487, -576460752303423491, 3, [1, 11, -2, 10, 5, 5, 1], 8]},
        {f1, [2, lists:seq(1, 264)]},
        {f1, [-1, [-2, -2, 4, 12, 6, 4, 8, 7, 10, 4, 9, 0]]},
        {f1, [fun erlang:abs/1, [2.5]]},
        {f1, [12, [-2, 3, 9, 7, 5, 4, -1, 4, 1, 6, 0, 0, 1, 6, -134217729, 6, 0, -2147483648, 5, 3]]},
        {f1, [576460752303423488, [2, -1, 5, -3, 12, 7, 6, -2, 576460752303423486, 11, -2, -2, -1, 11, -1, 8, 8, 9, 7, -1, -3]]},
        {f1, [6, [12, -3, 10, 1, -3, 11, -1, 6, 1, 7, 3]]}
    ].

f0(P1, P2, P3, P4, [H7 | T8], P6) ->
    (L13 = (case <<((P1 + 2)):(3)/integer-unsigned-big>> of <<B9:24/integer-unsigned-big, Sub10/binary-unit:2>> -> P6; <<_:1/integer-signed-big, Sub11:6/binary, _/binary>> -> H7; _ -> P1 end)), [(if (P2 /= H7) -> (L13 - 1); (P1 /= 7) -> L13; true -> (L13 + P6) end) | f0(P1, P2, (case <<((P1 band 127))/utf32>> of <<>> -> 3; _ -> P3 end), L13, T8, P6)];
f0(P14, P15, P16, P17, [], P19) ->
    P15.

f1(P20, [H22 | T23]) ->
    (begin (R26 = f1((case <<(min(H22, P20)):(16)/integer-unsigned-little>> of <<B24:32/float-big, Sub25/bitstring>> when is_function(H22) -> B24; _ -> P20 end), T23)), [{3, P20, H22} | R26] end);
f1(P27, []) ->
    P27.

aux(X, Y) ->
    (if is_function(X) -> (Y + Y); is_reference(X) -> (Y + 1); true -> (X div -1) end).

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

