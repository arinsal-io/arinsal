%% seed: 1133
-module(fuzz_1133).
-compile([nowarn_unused_vars, nowarn_unused_function, nowarn_shadow_vars, nowarn_nomatch, nowarn_useless_building]).
-export([fuzz_cases/0, f0/5, f1/4, aux/2]).

fuzz_cases() ->
    [
        {f0, [2, 0, 12, <<176, 3, 79, 27, 193, 244, 10, 204, 191, 10>>, 0]},
        {f0, [-2, 6, 4294967296, <<1, 1, 0, 2, 1, 2, 0, 1, 2, 1, 2, 3, 2, 3, 0, 0, 0, 3, 2, 0, 0, 3, 1, 1, 1, 0, 2, 1, 3, 3, 3, 2, 1, 0, 1, 0, 1, 2, 3, 3, 3, 1, 1, 2, 3, 2, 3, 3, 0, 0, 1>>, 12]},
        {f0, [{1, a}, 1, 10, <<81, 136, 245, 187, 91, 166, 105, 182, 251, 147, 168, 78, 223, 187, 22, 184, 162, 154, 0, 90, 146, 42, 13, 212, 108, 252, 14, 66, 129, 78, 1, 238, 227, 48, 21, 240, 239, 174>>, []]},
        {f0, [-0.0, -3, 6, <<3>>, 4]},
        {f1, [[], lists:seq(1, 560), -3, 9]},
        {f1, [[], [10, -1, 5, -3, -3, 1, 1, 4, 3, 576460752303423488, 4, 6, 6, -1], 7, 6]},
        {f1, [11, [12, 11, -3.0, 7, -1], 1, 12]},
        {f1, [[], [7 | [8 | [0 | [6 | [3 | [-1 | [3 | [5 | [1 | [0 | [8 | [11 | [[] | [11 | {1, a}]]]]]]]]]]]]]], -576460752303423488, 6]}
    ].

f0(P1, P2, P3, <<B6:40/integer-unsigned-little, B7:60/integer-unsigned-big, Sub8:9/bitstring, T9/bitstring>>, P5) when ((P1 =/= 1) orelse (B7 =:= 8)) ->
    (L10 = (B6 bxor (if ((P3 =/= 1) orelse (P3 =:= 1)) -> P3; true -> P2 end))), f0(P2, P2, P2, T9, L10);
f0(P11, P12, P13, <<B16:3/integer-signed-big, B17:4/integer-unsigned-big, 3:12/integer-signed-big, T18/bitstring>>, P15) when (P12 =:= 7), (P15 > -5) ->
    (L20 = (case (65536 rem 3) of 7 -> aux(P15, B17); -5 -> (if ((P11 =/= 8) orelse (P12 < 7)); ((B17 =/= 6) andalso (P13 < 0)) -> B16; true -> B17 end); C19 when ((C19 =/= 1) orelse (P15 < 5)) -> C19; C19 -> erlang:phash2({B17, C19}, 1000) end)), f0(P11, (if (L20 /= 65536) -> P15; ((P13 band 4) =:= 0) -> P15; true -> L20 end), (if (B17 == L20); (P11 < P15), ((P15 >= 8) orelse (B16 =:= 3)) -> B16; is_float(P11) -> L20 end), T18, B17);
f0(P21, P22, P23, P24, P25) ->
    {P21, P22, P23, P25, P24}.

f1(P26, [H30 | [H32 | T31]], P28, P29) ->
    (L33 = (aux(H30, H32) + (if (P28 =/= 0), (P28 >= -1); (P29 == 3) -> H30; (H32 >= 255) -> P29; true -> P28 end))), (L35 = (case L33 of P28 -> 7; L33 -> -576460752303423487; C34 when ((H30 =/= 0) andalso (H32 =/= 0)) -> C34; C34 -> C34 end)), f1(P26, T31, (case H32 of 100 -> H30; C36 -> P29 end), P28);
f1(P37, [], P39, P40) ->
    {P39, P40, P37}.

aux(X, Y) ->
    Y.

