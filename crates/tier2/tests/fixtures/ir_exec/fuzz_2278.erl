%% seed: 2278
-module(fuzz_2278).
-compile([nowarn_unused_vars, nowarn_unused_function, nowarn_shadow_vars, nowarn_nomatch, nowarn_useless_building]).
-export([fuzz_cases/0, f0/1, f1/1, aux/2, module/1, pick/1]).

fuzz_cases() ->
    [
        {f0, [<<201, 179, 114, 36, 2, 216, 27, 116, 109, 212, 24, 99, 160, 24, 175, 137, 172, 60, 126, 127, 236, 49, 212, 14, 10, 250, 166, 207, 237, 222, 205, 194, 116>>]},
        {f0, [<<2, 0, 2, 3, 0, 1, 1, 3, 0, 3, 2, 0, 0, 2, 3, 1, 1, 1, 3, 1, 1, 1, 1, 0, 0, 3, 0, 2, 2, 2, 2>>]},
        {f0, [<<7, 166, 226, 246, 85, 172, 160, 140, 83, 192, 174, 250, 245, 129, 102, 5, 169, 42, 9, 254, 243, 240, 174, 124, 89, 170, 225, 184, 65, 97, 122, 61, 224, 171, 61, 99, 177, 61, 235, 91, 192, 45, 4, 211, 65, 3, 16, 162, 76, 2, 234, 235>>]},
        {f0, [<<148, 126, 130, 141, 45, 33, 65, 13, 113, 4, 96, 80, 55, 201, 195, 2, 238, 221, 92, 151, 167, 163, 84, 165, 178, 2, 232, 170, 171, 93, 188, 52, 66, 158, 58, 181>>]},
        {f0, [<<216, 171, 162, 116, 86, 63, 250, 88, 175, 200, 87, 13, 239, 125, 247, 117, 142, 221, 215, 124, 6, 246, 175, 246, 56, 44, 47, 164, 66>>]},
        {f0, [<<>>]},
        {f1, [[0, 10, -1, 1, 2, 11, -2, 9, 2147483647, 9, 9223372036854775807, 11, 12, 7, 10, 10]]},
        {f1, [[-3, 6, 7, 5, -1, 4, 2, 3, 1, 2, 12, 2, 6, 6]]},
        {f1, [[-576460752303423488, -576460752303423489, -3, 4, 6, 8, 7, 2, 3, 4, 3, -2, -2, 8, {a, 3}, 3]]},
        {f1, [[4, 4, 10, 1, 2, 0, 11, 12, -1, 10, 7, 5, -576460752303423489, -1, -3, 1, -2]]},
        {f1, [lists:seq(1, 214)]},
        {f1, [[10]]}
    ].

f0(<<B2:8/integer-signed-big, T3/bitstring>>) when (B2 /= 1); is_tuple(B2) ->
    (if is_port(B2) -> [[B2 | B2] | f0(T3)]; true -> [{B2, B2, 65536} | f0(T3)] end);
f0(<<B5:8/integer-unsigned-big, T6/bitstring>>) ->
    (self() ! {eff, B5}), ({M7, _} = {B5, B5}), (L8 = (if is_bitstring(M7) -> 65536; is_reference(B5) -> M7; true -> M7 end)), [{M7, B5, M7} | f0(T6)];
f0(<<>>) ->
    [].

f1([H11 | T12]) ->
    (L13 = (H11 + H11)), (L17 = (case <<(L13):(16)/float-little, ((-5 band 127))/utf8>> of <<B14:8/integer-unsigned-big, Sub15:4/bitstring, Sub16/binary>> when is_map(H11); (tuple_size(L13) > 1) -> H11; _ -> L13 end)), f1(T12);
f1([]) ->
    ({J22, J23, J24} = (case 1 of [H19 | T20] -> {(H19 rem -3), (case T20 of {ok, E21} -> E21; _ -> H19 end), H19}; _ -> {true, (if is_pid(0) -> 65536; true -> 2 end), undefined} end)), (L25 = (J24 + J23)), J22.

aux(X, Y) ->
    (case <<((X band 127))/utf8, (97):(8)/integer-unsigned-big, (98):(8)/integer-unsigned-big>> of <<_/utf16, B27:12/integer-signed-little, Sub28/bitstring>> -> (if is_boolean(B27), ((X band 1) =:= 0) -> 0; is_function(B27, 2) -> B27 end); _ -> (X + Y) end).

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

