%% seed: 1004
-module(fuzz_1004).
-compile([nowarn_unused_vars, nowarn_unused_function, nowarn_shadow_vars, nowarn_nomatch, nowarn_useless_building]).
-export([fuzz_cases/0, f0/3, f1/1, f2/3, f3/2, aux/2]).

fuzz_cases() ->
    [
        {f0, [-2, 2, <<3, 0, 3, 0, 2, 2, 2, 3, 3, 0, 3, 0, 2, 1, 1, 3, 1, 1, 1, 1, 1, 3, 0, 0, 2, 1, 1, 2, 3, 2, 3, 0, 2, 3, 0, 3, 1, 2, 3, 3, 1, 1, 0, 0, 2, 1, 0, 2, 2, 0, 2, 0, 3, 2, 3>>]},
        {f0, [1, 0, <<0, 1, 1, 3, 1, 1, 3, 2, 0, 2, 2, 0, 2, 1, 1, 1, 3, 3, 3, 1, 2, 3, 1, 1, 2, 2, 2, 3, 1, 0, 0, 3, 1>>]},
        {f0, [ok, 0, <<2, 2, 2, 1, 0>>]},
        {f0, [10, -2, <<0, 0, 2, 2, 3, 1, 1, 2, 1, 2, 1, 0, 3, 0, 0, 3, 3, 3, 1, 0, 2>>]},
        {f1, [-1]},
        {f1, [37]},
        {f1, [7.0]},
        {f1, [368]},
        {f2, [5, -1, [8, 10, -1, -3, 4, 3, 8, 7, 4, 11, 12, -2, -576460752303423488, 7, 6, 12, 7, 0, 10, 4, 1, 5, 11]]},
        {f2, [2, 1, [3]]},
        {f2, [-3, -1, [12 | [8 | [a | [4 | 18446744073709551616]]]]]},
        {f2, [undefined, 11, [1, -2, 3, {1, a}]]},
        {f3, [[], 6]},
        {f3, [[], 24]},
        {f3, [[], 13]},
        {f3, [[], 225]}
    ].

f0(P1, P2, <<B4:12/integer-unsigned-little, Sub5:7/binary, B6:7/integer-unsigned-big, T7/bitstring>>) when is_number(P1) ->
    (L8 = (if (P1 =< P2) -> P1; true -> P1 end)), (L9 = ((P2 * B4) rem 1024)), ({M10, _} = {B6, L8}), (L11 = round(1)), (L12 = (if (M10 /= P2); (L11 /= B4), (B4 =/= L11) -> 3; true -> 100 end)), (L13 = (L11 + L9)), (L16 = (case (case L12 of b -> M10; 7 -> L11; b -> L13; C14 when (B4 < -1) -> L13; C14 -> C14 end) of false -> erlang:phash2({B6, 7}, 1000); -5 -> (((-1 * L13) + 65536) band 18446744073709551615); C15 -> (if ((C15 >= 3) andalso (L11 =:= 0)) -> (if (L8 =< L12), (P1 =< 255) -> L13; (P2 =< 7), (L9 =/= 255) -> C15; true -> P1 end); true -> (B4 band 100) end) end)), (L17 = (B6 bsr 5)), (L18 = (((P1 * L11) + L17) rem 1024)), (if (L13 >= L13) -> [erlang:phash2({L17, B4}, 1000) | f0(aux(7, 7), P2, T7)]; true -> f0((if ((L8 band 4) =:= 0); (B4 =:= 100), (L18 =/= 3) -> L17; ((B4 >= 2) orelse (L9 =/= 5)), ((B6 =:= 6) orelse (L8 >= 2)) -> L16; true -> L17 end), (bnot (L12)), T7) end);
f0(P19, P20, <<B22:8/integer-unsigned-big, B23:24/integer-signed-big, T24/bitstring>>) ->
    (L25 = ((B23 band 65535) bsl 36)), (L26 = (if ((P20 band 1) =:= 0), is_number(L25); (B23 =/= 65536), ((B23 =/= 8) andalso (B23 >= 0)) -> B23; true -> B22 end)), (L27 = ((B23 * L25) band 576460752303423487)), (L28 = (P19 + L26)), (L29 = (aux(0, -2147483648) bor (((B23 * L28) + L25) rem 1024))), (L30 = (L28 + L29)), (L31 = (if (B22 < -5); (B22 /= 255) -> aux(L25, L26); (L28 =/= L28), (B23 =< -5) -> L25; true -> L29 end)), (L32 = (if ((L30 rem 2) > 2) -> (-134217729 - 3); ((L27 - 4) > 0) -> (if (L31 =/= L25) -> 65536; (L25 < L25) -> B23; true -> P19 end); true -> L29 end)), erlang:send(self(), {eff, 7}), ?MODULE:f0(B22, element(L28, {L32, L29, P20}), T24);
f0(P33, P34, P35) ->
    {P33, P34, P35}.

f1(P36) when (P36 > 0), (P36 =:= P36) ->
    [min(P36, P36) | f1((P36 - 1))];
f1(P37) when (P37 > 0) ->
    ({M38, _} = {P37, P37}), [{P37, M38} | f1((P37 - 2))];
f1(0) ->
    {}.

f2(P40, P41, [H43 | T44]) ->
    (L46 = ((case (P41 + P41) of 65536 -> (H43 div -1); C45 -> (bnot (C45)) end) + element(1, {P40, P41, P40}))), (L48 = (if (P40 > 255), (P40 > P41) -> (P40 - L46); true -> (case H43 of P41 -> P40; 65536 -> P41; 3 -> 0; C47 when is_integer(H43) -> P40; C47 -> C47 end) end)), (L49 = erlang:phash2({L48, H43}, 1000)), (if (P41 =< P40) -> f2(P40, P41, T44); true -> f2(L49, 0, T44) end);
f2(P50, P51, []) ->
    {P50, P51}.

f3(P53, P54) when (P54 > 0), ((P54 band 3) =:= 0); (P54 > 0), (P54 /= 0) ->
    f3(P53, (P54 - 2));
f3(P55, P56) when (P56 > 0), ((P56 =:= 1) andalso (P56 =:= 3)); (P56 > 0), (P56 /= 2) ->
    f3(P55, (P56 - 2));
f3(P57, P58) when (P58 > 0) ->
    (L59 = (if (P58 > P58), ((P58 < 3) andalso (P58 =/= 7)); (P58 < 3) -> (P58 + 1); true -> abs(P58) end)), (L60 = (if ((P58 =/= 4) orelse (P58 >= 1)) -> P58; ((P58 band 3) =:= 0) -> 0; true -> P58 end)), f3(#{k0 => L60, k1 => L59}, (P58 - 2));
f3(P61, P62) ->
    P61.

aux(X, Y) ->
    erlang:phash2({X, X}, 1000).

