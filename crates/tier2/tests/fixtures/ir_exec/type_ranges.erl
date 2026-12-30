%% By hand: integers whose range in the `Type` chunk is wrong (`beam_bounds:bounds('bor', ...)` of
%% OTP 29.1.1), and every operation that a range could decide.
-module(type_ranges).
-export([bor_test/1, bor_switch/1, bor_derived/2, bor_phi/2, bor_loop/2, values/1, sizes/2,
         index/2, limits/2]).

-define(V(X), ((X rem 2 - 16) bor 16)).

bor_test(X) when is_integer(X) ->
    V = ?V(X),
    {if V > -10 -> hi; true -> lo end, V =:= -1, V < -14, max(V, -12), min(V, -12), abs(V)}.

bor_switch(X) when is_integer(X) ->
    case ?V(X) of -16 -> a; -15 -> b; -14 -> c; -2 -> d; -1 -> e; _ -> f end.

bor_derived(X, Y) when is_integer(X), is_integer(Y) ->
    W = -?V(X) - 15,
    Z = (Y band 63) bor (X rem 4 - 40),
    {if W < 0 -> neg; true -> pos end, W rem 7, W div 3, W * 3 + 5, bnot W, Z bsr 1, Z bsl 2,
     if Z >= -8 -> hi; true -> lo end, W + Z, W bxor Z}.

bor_phi(X, Y) when is_integer(X) ->
    V = case Y of true -> ?V(X); _ -> X rem 5 - 20 end,
    if V >= -14 -> {high, V}; true -> {low, V} end.

bor_loop([X | T], P) when is_integer(X), is_integer(P) ->
    if P > -14 -> [P | bor_loop(T, ?V(X))]; true -> bor_loop(T, ?V(X)) end;
bor_loop([], P) -> P.

values(X) when is_integer(X), X > -1000, X < 1000 ->
    Y = X + 2,
    {Y > 5, Y =< 5, Y =:= 5, Y =/= 5, Y == 5, Y /= 5}.

sizes(<<S:4, B/bits>>, A) ->
    N = S band 7,
    case B of
        <<_:N/unit:4, V, W:N, _/bits>> -> [V, W | sizes(B, A)];
        _ -> sizes(B, A)
    end;
sizes(_, A) -> A.

index(X, T) when is_integer(X), is_tuple(T) -> element(abs(X) rem 3 + 1, T).

%% At the ends of small integers.
limits(X, Y) when is_integer(X, 0, 576460752303423487), is_integer(Y, -576460752303423488, 0) ->
    {X + 1, Y - 1, -Y, X * 2, X - Y, X * 3 + 1, X * 3 + Y, Y bsl 1, bnot Y};
limits(_, _) -> other.
