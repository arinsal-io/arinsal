%% Beyond erts: loops with every test that erl answers by the type of an operand
%% (`tier2_type_ranges.rs`). `tier2_false_types_run` writes any type for P and Q into the `Type`
%% chunk: theirs is the only one there that names more than five types.
-module(tier2_false_types).
-export([run/3]).

-define(LOOP(F, B), F([H | T], P, Q, N, A) ->
    Y1 = N + H, Y2 = Y1 + H, Y3 = Y2 - Y1, F(T, P, Q, Y3 + Y1, [B | A]);
F([], _, _, N, A) -> [N | A]).
-define(IF(F, C), ?LOOP(F, if C -> yes; true -> no end)).

%% The value I, built anew each time; X is 1. No port: a function that returns one has no type.
term(I, X) ->
    case I of
        1 -> X + 4;
        2 -> -X;
        3 -> X bsl 62;
        4 -> -X bsl 62;
        5 -> foo;
        6 -> true;
        7 -> [];
        8 -> [X];
        9 -> {X};
        10 -> {X, a};
        11 -> float(X);
        12 -> #{};
        13 -> #{a => X};
        14 -> self();
        15 -> make_ref();
        16 -> fun() -> X end;
        17 -> <<X:64>>;
        _ -> <<>>
    end.

run(I, J, X) when is_integer(X) ->
    P = term(I, X), Q = term(J, X), L = [X, X + 1, X + 2],
    [atom(L, P, Q, 0, []), nil(L, P, Q, 0, []), pid(L, P, Q, 0, []), port(L, P, Q, 0, []),
     integer(L, P, Q, 0, []), number(L, P, Q, 0, []), float(L, P, Q, 0, []), map(L, P, Q, 0, []),
     tuple(L, P, Q, 0, []), reference(L, P, Q, 0, []), function(L, P, Q, 0, []),
     binary(L, P, Q, 0, []), bitstring(L, P, Q, 0, []), list(L, P, Q, 0, []),
     less(L, P, Q, 0, []), at_least(L, P, Q, 0, []), above(L, P, Q, 0, []), range(L, P, Q, 0, []),
     same(L, P, Q, 0, []), other(L, P, Q, 0, []), empty(L, P, Q, 0, []), one(L, P, Q, 0, []),
     atoms(L, P, Q, 0, []), numbers(L, P, Q, 0, []), least(L, P, Q, 0, []),
     from(L, P, Q, 0, []), equal(L, P, Q, 0, []), unequal(L, P, Q, 0, [])].

?IF(atom, is_atom(P)).
?IF(nil, P =:= []).
?IF(pid, is_pid(P)).
?IF(port, is_port(P)).
?IF(integer, is_integer(P)).
?IF(number, is_number(P)).
?IF(float, is_float(P)).
?IF(map, is_map(P)).
?IF(tuple, is_tuple(P)).
?IF(reference, is_reference(P)).
?IF(function, is_function(P)).
?IF(binary, is_binary(P)).
?IF(bitstring, is_bitstring(P)).
?IF(list, is_list(P)).
?IF(less, P < 5).
?IF(at_least, P >= -7).
?IF(above, 5 < P).
?IF(range, is_integer(P, -10, 1 bsl 58)).
?IF(same, P =:= Q).
?IF(other, P =/= Q).
?IF(equal, P == 1).
?IF(unequal, P /= 1).
?IF(empty, P =:= <<>>).
?IF(one, P =:= 5).
?IF(from, (is_integer(P) andalso P >= -7)).
?LOOP(atoms, case P of foo -> 1; true -> 2; a -> 3; b -> 4; c -> 5; _ -> 0 end).
?LOOP(numbers, case P of 5 -> 1; -1 -> 2; 3 -> 3; 4 -> 4; 6 -> 5; _ -> 0 end).
?LOOP(least, is_integer(min(P, 5))).
