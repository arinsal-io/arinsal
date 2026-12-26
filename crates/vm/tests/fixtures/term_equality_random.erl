%% Random comparison of =:=, ==, <, and of small-map lookups and updates, for keys of many shapes.
%% One digest per 100 rounds: the same seed must give the same list on every runtime.
-module(term_equality_random).
-export([run/2, ext/1]).

ext(X) -> X.
r(N) -> rand:uniform(N).
pick(L) -> lists:nth(r(length(L)), L).

run(Seed, Rounds) ->
    rand:seed(exsss, Seed),
    %% In the order of the terms: where they were made decides it, not when.
    put(refs, lists:sort([alias() | [make_ref() || _ <- lists:seq(1, 4)]]) ++ [self(), hd(erlang:ports())]),
    loop(1, Rounds, 0).

loop(I, N, _) when I > N -> [];
loop(I, N, D0) ->
    D = erlang:phash2({D0, cmp_round(), key_round()}),
    case I rem 100 of 0 -> [{I, D} | loop(I + 1, N, D)]; _ -> loop(I + 1, N, D) end.

%% Two terms that are equal but share nothing, or differ in a place or two.
cmp_round() ->
    A = gen(r(5), true),
    B = case r(4) of 1 -> gen(r(3), true); 2 -> mutate(A, 1); 3 -> mutate(A, 25); 4 -> mutate(A, 1000000) end,
    Zero = fun() -> {pick([0.0, -0.0]), r(2)} end,
    {Zero() =:= Zero(), A =:= B, A == B, A < B, A > B, A =< B, [A] =:= [B], {x, A, y} =:= {x, B, y}, {x, A} < {x, B}, lists:member(A, [1, B]),
     #{A => 1} =:= #{B => 1}, #{A => 1} < #{B => 1}, B =:= A, B == A, B < A, A =:= mutate(A, 1000000), lists:usort([A, B, A]) =:= [A]}.

leaf(Refs) ->
    case r(16) of
        1 -> r(3); 2 -> -r(3); 3 -> pick([a, b, c, 'ab', nil, x]); 4 -> [];
        5 -> pick([0.0, -0.0, 1.0, 2.0, 1.5, 3.0]);
        6 -> pick([1 bsl 60, -(1 bsl 60), 1 bsl 64, (1 bsl 64) + 1, 1 bsl 200, -(1 bsl 200), (1 bsl 59) - 1]);
        7 -> bin(r(3)); 8 -> bin(20 + r(3)); 9 -> bits(r(80)); 10 -> sub(bin(12)); 11 -> bin(70);
        12 -> fun ?MODULE:ext/1; 13 -> F = r(2), fun(X) -> {X, F} end; 14 -> fun erlang:abs/1;
        15 when Refs -> pick(get(refs)); 15 -> r(3); 16 -> {}
    end.
bin(N) -> list_to_binary([pick([$a, $a, $a, $b]) || _ <- lists:seq(1, N)]).
bits(N) -> <<(pick([0, 1, 5])):N>>.
sub(B) -> S = r(byte_size(B)) - 1, <<_:S/binary, T/bits>> = B, T.

gen(0, R) -> leaf(R);
gen(D, R) ->
    case r(10) of
        1 -> leaf(R);
        2 -> [gen(D - 1, R) || _ <- lists:seq(1, r(4))];
        3 -> [gen(D - 1, R) | gen(D - 1, R)];
        4 -> maps:from_list([{gen(D - 1, R), gen(D - 1, R)} || _ <- lists:seq(1, r(5))]);
        5 -> maps:from_list([{I, gen(0, R)} || I <- lists:seq(1, 30 + r(8))]);
        6 -> X = gen(D - 1, R), fun() -> X end;
        7 -> [$a || _ <- lists:seq(1, r(5))] ++ [gen(D - 1, R)];
        _ -> list_to_tuple([gen(D - 1, R) || _ <- lists:seq(1, r(5))])
    end.

%% A copy that shares no heap object, with a leaf changed once in P.
mutate(T, P) when is_tuple(T) -> list_to_tuple([mutate(X, P) || X <- tuple_to_list(T)]);
mutate([H | T], P) -> [mutate(H, P) | mutate(T, P)];
mutate(T, P) when is_map(T) -> maps:from_list([{mutate(K, P), mutate(V, P)} || {K, V} <- lists:sort(maps:to_list(T))]);
mutate(T, P) -> case r(P) =:= 1 of true -> alter(T); false -> copy(T) end.
copy(T) when is_float(T); is_integer(T), abs(T) > 1 bsl 58 -> binary_to_term(term_to_binary(T));
copy(T) when is_bitstring(T) ->
    %% The last one appends: a short part of a binary outside the heap.
    case r(5) of 1 -> <<_:3, X/bits>> = <<0:3, T/bits>>, X; 2 -> <<_:8, X/bits>> = <<7, T/bits>>, X; 3 -> <<T/bits>>; 4 when T =:= <<>> -> T;
        4 -> N = bit_size(T) - 1, <<H:N/bits, L:1>> = T, <<H/bits, L:1>>; 5 -> cut(T) end;
copy(T) when is_function(T, 1) -> T;
copy(T) -> T.
%% The same bytes in a binary that was made for more of them and then cut, which keeps the header
%% of the longer one if it is on the heap.
cut(T) ->
    case is_binary(T) andalso lists:all(fun(C) -> C < 128 end, binary_to_list(T)) of
        true -> {error, X, _} = unicode:characters_to_binary(binary_to_list(T) ++ [16#D800 | "012345678"]), X;
        false -> <<T/bits>>
    end.
alter(1) -> 1.0; alter(1.0) -> 1; alter(+0.0) -> -0.0; alter(T) when is_integer(T) -> T + 1; alter(T) when is_float(T) -> T + 1;
alter(T) when is_bitstring(T), bit_size(T) > 0 ->
    N = r(bit_size(T)) - 1, <<A:N/bits, X:1, B/bits>> = T, <<A/bits, (1 - X):1, B/bits>>;
alter(_) -> leaf(false).

%% Keys of one shape that differ in one or two places, and some others among them.
key(Shape) ->
    case Shape of
        1 -> {b_var, r(60)}; 2 -> {b_var, {pick([a, b]), r(9)}}; 3 -> {pick([x, y]), r(16)}; 4 -> {r(9), nil, r(3)};
        5 -> bin(r(4)); 6 -> bin(8 + r(4)); 7 -> bits(r(130)); 8 -> [$k, $a + r(20)]; 9 -> [{a, r(5)}, r(5)];
        10 -> pick([0.0, -0.0, r(20) / 4]); 11 -> (1 bsl 64) + r(12); 12 -> #{k => r(9)}; 13 -> {r(4), [r(4)], r(4)}; 14 -> {[r(4)], r(9)};
        15 -> {r(3), r(3), {r(3)}}; 16 -> gen(2, false); 17 -> sub(bin(10)); 18 -> [r(9) | r(4)]; 19 -> {{r(5)}, a}; 20 -> r(40);
        21 -> {pick([1, 1.0, 1 bsl 64]), r(4)}; 23 -> Z = 64 * r(3) + 60, pick([<<(r(9)), 0:Z>>, <<0:Z, (r(9))>>]); 24 -> {nil, r(2), a, b, r(9), r(5)}; 22 -> list_to_tuple(lists:duplicate(r(6), a));
        %% Integers of four and of three words that differ in the first one or in the last one.
        25 -> pick([1, -1]) * ((r(4) bsl 200) + r(2)); 26 -> pick([1, -1]) * ((r(4) bsl 130) + r(2))
    end.
key_round() ->
    S = r(26), T = r(26),
    K = fun() -> key(case r(5) of 1 -> T; _ -> S end) end,
    L = [{copyk(K()), I} || I <- lists:seq(1, r(34))],
    M = lists:foldl(fun({X, V}, A) -> A#{X => V} end, #{}, L),
    P = maps:from_list(L),
    Probes = [copyk(X) || {X, _} <- L] ++ [K() || _ <- lists:seq(1, 6)],
    {M =:= P, maps:size(M), prt(M), [probe(X, M) || X <- Probes]}.
copyk(X) -> mutate(X, 1000000).
probe(K, M) ->
    {maps:find(K, M), is_map_key(K, M), case M of #{K := V} -> V; _ -> none end, catch_(fun() -> map_get(K, M) end),
     prt(M#{K => new}), prt(M#{K => maps:get(K, M, z)}), catch_(fun() -> prt(M#{K := new}) end), prt(maps:remove(K, M)),
     case maps:take(K, M) of error -> error; {W, R} -> {W, prt(R)} end, catch_(fun() -> prt(maps:update(K, 7, M)) end),
     prt(grow(M, K))}.
grow(M, K) -> A = maps:put({K, 1}, 1, M), B = maps:put(K, 2, A), B#{K := 3, {K, 1} := 4}.
catch_(F) -> try F() catch C:{T, _} -> {C, T} end.
%% The entries in the order of the map, if it does not depend on when an atom was made.
prt(T) -> L = maps:to_list(T), erlang:phash2(case length(L) > 32 orelse lists:any(fun({K, _}) -> is_atom(K) end, L) of true -> lists:sort(L); false -> L end).
