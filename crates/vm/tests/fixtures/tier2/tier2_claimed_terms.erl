%% Beyond erts: a tuple and a list that the file calls "an atom or a map" (`tier2_type_ranges.rs`).
%% V is -1 and the file says "at most -15"; T is -1 and the file is right. For the compiler {V} and
%% {T} are never equal, so P has no tuple in its type after `P =:= Q`. erl answers by that type.
-module(tier2_claimed_terms).
-export([run/0]).

run() ->
    [{K, go(K, X, C, lists:seq(1, 5))} || K <- [tuple, list], X <- [-17, -15], C <- [1, 2, 3]].

go(K, X, C, L) when is_integer(X, -17, -15) ->
    V = X bor 16, T = X rem 8,
    if V > -1000 -> case K of tuple -> tuple(V, T, C, L); list -> list(V, T, C, L) end; true -> none end.

tuple(V, T, C, L) ->
    P = case C of 1 -> {V}; 2 -> foo; 3 -> #{a => 1} end,
    Q = case C of 1 -> {T}; 2 -> foo; 3 -> #{a => 1} end,
    tuples(L, P, Q, []).
tuples([_ | R], P, Q, A) when P =:= Q -> B = if is_map(P) -> map; true -> other end, tuples(R, P, Q, [B | A]);
tuples([_ | R], P, Q, A) -> tuples(R, P, Q, [unequal | A]);
tuples([], _, _, A) -> A.

list(V, T, C, L) ->
    P = case C of 1 -> [V]; 2 -> foo; 3 -> #{a => 1} end,
    Q = case C of 1 -> [T]; 2 -> foo; 3 -> #{a => 1} end,
    lists(L, P, Q, []).
lists([_ | R], P, Q, A) when P =:= Q -> B = if is_atom(P) -> atom; true -> other end, lists(R, P, Q, [B | A]);
lists([_ | R], P, Q, A) -> lists(R, P, Q, [unequal | A]);
lists([], _, _, A) -> A.
