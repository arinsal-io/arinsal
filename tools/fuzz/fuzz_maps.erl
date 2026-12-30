%% Maps under every operation, small and large, around the size where the one becomes the other,
%% with keys that are equal but not identical. (Loops that update a map are map_token_fuzz.)
-module(fuzz_maps).
-export([program/2]).
-import(fuzz_gen, [r/1, pick/1, chance/1, choose/1, commas/1, s/2]).

program(_Seed, Name) ->
    Cases = [["f", integer_to_list(I)] || I <- lists:seq(1, r(3))],
    Fs = [begin
              %% The first is a map, whatever comes later.
              First = {"M1", new()},
              Steps = [First | steps(2, 3 + r(9), ["M1"])],
              fuzz_gen:steps(F, Steps)
          end || F <- Cases],
    {fuzz_gen:module(Name, Cases, Fs), #{}}.

steps(I, N, _) when I > N -> [];
steps(I, N, Maps) ->
    M = ["v(", pick(Maps), ")"],
    case chance(65) of
        true ->
            V = ["M", integer_to_list(I)],
            [{V, update(M, Maps)} | steps(I + 1, N, [V, V | Maps])];
        false ->
            [{["R", integer_to_list(I)], read(M, Maps)} | steps(I + 1, N, Maps)]
    end.

size_() -> pick([0, 1, 2, 5, 16, 30, 31, 32, 33, 34, 40, 100, 300]).

%% Large maps of keys whose order does not hang on the indexes of atoms.
new() ->
    N = size_(),
    K = pick(["I", "I", "{I, 0}", "<<I:16>>", "I * 1.0", "[I]", "I bsl 60", "integer_to_binary(I)"]),
    pick([s("maps:from_list([{~s, I} || I <- lists:seq(1, ~p)])", [K, N]),
          s("#{~s => {I} || I <- lists:seq(1, ~p)}", [K, N]),
          s("maps:from_keys([~s || I <- lists:seq(1, ~p)], k1)", [K, N]),
          fuzz_gen:map(2), fuzz_gen:map(1)]).

key() ->
    choose([{5, fun() -> integer_to_list(r(40)) end}, {4, fun fuzz_gen:key/0},
            {2, fun() -> s("{~p, 0}", [r(40)]) end}, {1, fun() -> s("<<~p:16>>", [r(40)]) end},
            {1, fun() -> s("~p.0", [r(40)]) end}]).

val() -> fuzz_gen:term(1).
keys() -> ["[", commas(fuzz_gen:times(r(6) - 1, fun key/0)), "]"].

update(M, Maps) ->
    O = ["v(", pick(Maps), ")"],
    choose([{4, fun() -> ["maps:put(", key(), ", ", val(), ", ", M, ")"] end},
            {4, fun() -> ["(", M, ")#{", commas(fuzz_gen:times(r(4), fun() -> [key(), pick([" => ", " => ", " := "]), val()] end)), "}"] end},
            {2, fun() -> ["maps:update(", key(), ", ", val(), ", ", M, ")"] end},
            {4, fun() -> ["maps:remove(", key(), ", ", M, ")"] end},
            {4, fun() -> ["maps:merge(", M, ", ", O, ")"] end},
            {2, fun() -> ["maps:merge(", M, ", ", new(), ")"] end},
            {2, fun() -> ["maps:merge_with(", fuzz_gen:func(3), ", ", M, ", ", O, ")"] end},
            {1, fun() -> ["maps:intersect(", M, ", ", O, ")"] end},
            {1, fun() -> ["maps:intersect_with(fun(_, A, B) -> {A, B} end, ", M, ", ", O, ")"] end},
            {2, fun() -> ["maps:with(", keys(), ", ", M, ")"] end},
            {2, fun() -> ["maps:without(", keys(), ", ", M, ")"] end},
            {2, fun() -> ["maps:without(lists:seq(1, ", integer_to_list(r(40)), "), ", M, ")"] end},
            {2, fun() -> ["maps:filter(fun(K, _) -> erlang:phash2(K, 3) > 0 end, ", M, ")"] end},
            {1, fun() -> ["maps:map(fun(_, V) -> [V] end, ", M, ")"] end},
            {1, fun() -> ["maps:update_with(", key(), ", fun(V) -> {V} end, ", val(), ", ", M, ")"] end},
            {1, fun() -> ["maps:from_list(lists:reverse(maps:to_list(", M, ")))"] end},
            {1, fun() -> ["binary_to_term(term_to_binary(", M, "))"] end},
            {1, fun() -> ["element(2, maps:take(", key(), ", ", M, "))"] end},
            {1, fun() -> ["#{V => K || K := V <- ", M, "}"] end}]).

read(M, Maps) ->
    O = ["v(", pick(Maps), ")"],
    choose([{3, fun() -> ["maps:get(", key(), ", ", M, ")"] end},
            {3, fun() -> ["maps:find(", key(), ", ", M, ")"] end},
            {2, fun() -> ["maps:get(", key(), ", ", M, ", none)"] end},
            {2, fun() -> ["maps:is_key(", key(), ", ", M, ")"] end},
            {2, fun() -> ["case ", M, " of #{", key(), " := A, ", key(), " := B} -> {A, B}; #{", key(), " := C} -> C; _ -> no end"] end},
            {2, fun() -> ["maps:to_list(", M, ")"] end},
            {1, fun() -> ["maps:keys(", M, ")"] end}, {1, fun() -> ["maps:values(", M, ")"] end},
            {1, fun() -> ["maps:take(", key(), ", ", M, ")"] end},
            {2, fun() -> ["maps:fold(fun(K, V, A) -> [{K, V} | A] end, [], ", M, ")"] end},
            {2, fun() -> ["maps:next(maps:iterator(", M, "))"] end},
            {1, fun() -> ["maps:to_list(maps:iterator(", M, ", ", pick(["ordered", "reversed", "undefined", "fun(A, B) -> A >= B end"]), "))"] end},
            {2, fun() -> ["{", M, " =:= ", O, ", ", M, " == ", O, ", ", M, " < ", O, "}"] end},
            {1, fun() -> ["erlang:phash2(", M, ")"] end},
            {1, fun() -> ["erts_debug:flat_size(", M, ")"] end},
            {1, fun() -> ["map_size(", M, ")"] end}]).
