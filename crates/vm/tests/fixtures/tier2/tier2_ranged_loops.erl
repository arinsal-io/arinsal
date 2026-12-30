%% Loops whose region tests the range of a loop constant or a counter once before the loop, on
%% values at both sides of every bound, and shifts of a known integer by every count.
-module(tier2_ranged_loops).
-export([run/0, add_l/3, add_r/3, sub_l/3, sub_r/3, own/3, full/3, two/4, down/2, skip/2, up/2,
         one/2, three/2, minus/2, none/2, large/2, bucket/3, by1/2, by6/2, by18/2, by27/2, by28/2, by58/2, left/2, mixed/2, sum/2, pick/2]).

-define(MAX, 16#7ffffffffffffff).
-define(MIN, -16#800000000000000).
%% 100 elements, each its own position.
-define(T, {1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,
            31,32,33,34,35,36,37,38,39,40,41,42,43,44,45,46,47,48,49,50,51,52,53,54,55,56,57,58,
            59,60,61,62,63,64,65,66,67,68,69,70,71,72,73,74,75,76,77,78,79,80,81,82,83,84,85,86,
            87,88,89,90,91,92,93,94,95,96,97,98,99,100}).

%% The offset `P` of an index, on both sides of `+` and `-`.
add_l([X | L], P, S) -> add_l(L, P, S + element(P + (X band 63), ?T));
add_l([], _, S) -> S.
add_r([X | L], P, S) -> add_r(L, P, S + element((X band 63) + P, ?T));
add_r([], _, S) -> S.
sub_l([X | L], P, S) -> sub_l(L, P, S + element(P - (X band 63), ?T));
sub_l([], _, S) -> S.
sub_r([X | L], P, S) -> sub_r(L, P, S + element((X band 63) - P, ?T));
sub_r([], _, S) -> S.
%% The index itself.
own([X | L], P, S) -> own(L, P, S + element(P, ?T) + X);
own([], _, S) -> S.
%% One offset is left.
full([X | L], P, S) -> full(L, P, S + element((X band 3) + P, {X, 2, 3, X}));
full([], _, S) -> S.
%% A guard that an index outside of the table fails.
two([X | L], P, Q, S) when element((X band 63) + P, ?T) > Q -> two(L, P, Q, S + 1);
two([_ | L], P, Q, S) -> two(L, P, Q, S - 1);
two([], _, _, S) -> S.

%% Counters: one that ends at zero, one that passes it, one that ends below.
down(0, S) -> S;
down(_, S) when S > 300 -> {over, S};
down(N, S) -> down(N - 1, S + 1).
skip(0, S) -> S;
skip(N, S) when S > 300 -> {over, N, S};
skip(N, S) -> skip(N - 2, S + 1).
up(N, S) when N >= 0 -> {N, S};
up(_, S) when S > 300 -> {over, S};
up(N, S) -> up(N + 1, S + 1).

%% A known integer shifted by every count, then used.
one([N | L], S) -> one(L, [1 bsl N | S]);
one([], S) -> S.
three([N | L], S) -> three(L, [3 bsl (N - 1) | S]);
three([], S) -> S.
minus([N | L], S) -> minus(L, [-5 bsl N | S]);
minus([], S) -> S.
none([N | L], S) -> none(L, [0 bsl N | S]);
none([], S) -> S.
large([N | L], S) -> large(L, [?MAX bsl N, ?MIN bsl N | S]);
large([], S) -> S.
bucket([{A, N} | L], B, S) -> bucket(L, B, [(A - B) rem (1 bsl N), (A - B) div (1 bsl N) | S]);
bucket([], _, S) -> S.
%% Any integer shifted by one count: alone, as one shift that leaves the loop hides the others.
by1([X | L], S) -> by1(L, [X bsl 1 | S]);
by1([], S) -> S.
by6([X | L], S) -> by6(L, [X bsl 6 | S]);
by6([], S) -> S.
by18([X | L], S) -> by18(L, [X bsl 18 | S]);
by18([], S) -> S.
by27([X | L], S) -> by27(L, [X bsl 27 | S]);
by27([], S) -> S.
by28([X | L], S) -> by28(L, [X bsl 28 | S]);
by28([], S) -> S.
by58([X | L], S) -> by58(L, [X bsl 58 | S]);
by58([], S) -> S.
left([{X, N} | L], S) -> left(L, [X bsl N, X bsr N | S]);
left([], S) -> S.

%% A table of integers and one of integers and atoms.
mixed([X | L], S) ->
    case element((X band 3) + 1, {7, bad, 9, eq}) of
        bad -> mixed(L, S);
        eq -> mixed(L, S + 1);
        N -> mixed(L, S + N * 2)
    end;
mixed([], S) -> S.
sum([X | L], S) ->
    T = element((X band 3) + 1, {-3, 0, 5, ?MAX}),
    sum(L, (element((X band 1) + 1, {4, 6}) + T) bxor S);
sum([], S) -> S.
%% Three values that lead to one arm, and the rest.
pick([X | L], S) ->
    N = X band 7,
    if N =:= 1; N =:= 3; N =:= 6 -> pick(L, [element(N, {a, 2, c, 4, 5, f}), N * 2 | S]);
       true -> pick(L, [N, N - 8 | S])
    end;
pick([], S) -> S.

terms() ->
    [?MIN, ?MIN - 1, ?MAX, ?MAX + 1, 1 bsl 64, -(1 bsl 64), 1.0, a, [], {1}, <<1>>, [1]].
offsets() -> lists:seq(-170, 170) ++ terms().

call(F, As) ->
    try apply(?MODULE, F, As) catch C:R:T -> {C, R, [{M, G, A, I} || {M, G, A, I} <- lists:sublist(T, 1), is_list(I)]} end.

run() ->
    L0 = [[], [0], [63], [0, 63], lists:seq(0, 70)],
    [[{F, P, [call(F, [L, P, 0]) || L <- L0]}
      || F <- [add_l, add_r, sub_l, sub_r, own, full], P <- offsets()],
     [{two, P, [call(two, [L, P, 50, 0]) || L <- L0]} || P <- offsets()],
     [{F, N, call(F, [N, S])} || F <- [down, skip, up], N <- offsets(), S <- [0, 1.5, ?MAX]],
     [{F, N, call(F, [[1, N, 2], []])}
      || F <- [one, three, minus, none, large], N <- lists:seq(-70, 70) ++ [128] ++ (terms() -- [?MAX, ?MAX + 1, 1 bsl 64])],
     [{bucket, A, N, call(bucket, [[{A, N}], B, []])}
      || A <- [0, 1, -1, 1000, ?MAX, ?MIN, ?MAX + 1, 2.0], N <- [-1, 0, 1, 4, 57, 58, 59, 60, 63, 64, x],
         B <- [0, 7, -7, ?MIN]],
     [{F, X, call(F, [[3, X], []])}
      || F <- [by1, by6, by18, by27, by28, by58],
         X <- terms() ++ [S * ((1 bsl E) + D) || S <- [1, -1], E <- [0, 1, 30, 31, 32, 40, 41, 52, 53, 57, 58], D <- [-1, 0, 1]]],
     [{left, X, N, call(left, [[{X, N}], []])}
      || X <- [0, 1, -1, 5, 1 bsl 30, ?MAX, ?MIN, 1 bsl 60, a], N <- [-65, -1, 0, 1, 28, 29, 57, 58, 59, 60, 62, 63, 64, 65]],
     [{F, X, call(F, [[X, 1, 2, 3, 0], 0])} || F <- [mixed, sum], X <- [0, 1, 2, 3, 4, -1 | terms()]],
     [{pick, X, call(pick, [[X, 0], []])} || X <- lists:seq(-9, 9) ++ terms()]].
