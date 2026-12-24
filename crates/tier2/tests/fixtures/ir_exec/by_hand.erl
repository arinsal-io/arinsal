-module(by_hand).
-export([same_body/2, skips/2, two_ways/3, cells/5, skipping/5, picked/4, bounded/3, joined/3, joined2/4, scan/3, framed/2, tagged/2, sized/2, handed/2, pairs/3, sum/2,
         positions/2, fused/3, deep/3, words/1, in_order/3, rem_first/3, div_first/3,
         product_first/3]).

%% Lists built front to back whose elements read arguments through joins.
cells(_, [], _, _, _) -> [];
cells(C, [X | Xs], Diag, [U | Up], Left) ->
    S = if C =:= X -> Diag; true -> Diag + 1 end,
    V = min(S, min(U, Left) + 1),
    [V | cells(C, Xs, U, Up, V)].

skipping(_, [], _, _, _) -> [];
skipping(C, [X | Xs], Diag, [U | Up], Left) ->
    S = if C =:= X -> Diag; true -> Diag + 1 end,
    D = min(min(U + 1, Left + 1), S),
    [D | skipping(C, Xs, U, Up, D)];
skipping(C, [_ | Xs], Diag, Up, Left) -> skipping(C, Xs, Left, Up, Diag).

picked([], _, _, _) -> [];
picked([H | T], A, B, C) ->
    P = if H =:= 1 -> A; true -> C end,
    [min(P, B) | picked(T, C, A, B)].

bounded([H | T], A, B) ->
    P = if A < H -> B; true -> A end,
    [max(P, H) | bounded(T, B, P)];
bounded([], A, _) -> A.

joined([], _, _) -> [];
joined([{C, X} | T], D, E) ->
    S = if C =:= X -> D; true -> D + 1 end,
    [S | joined(T, X, E)].

joined2([], A, B, C) -> {A, B, C};
joined2([H | T], A, B, C) ->
    S = case H of
            0 -> A;
            1 -> min(A, B);
            _ when H > C -> max(B, C);
            _ -> C
        end,
    [{S, A} | joined2(T, B, A, S)].

%% Binary loops: the context goes round, to another function, and stays behind.
scan(<<$,, R/binary>>, N, Acc) -> scan(R, N + 1, Acc);
scan(<<C, R/binary>>, N, Acc) when C < 100 -> scan(R, N, Acc + C);
scan(<<_, R/binary>>, N, Acc) -> scan(R, Acc, N);
scan(<<>>, N, Acc) -> {N, Acc}.

%% A literal too long for one register, on a path beside the hot one.
framed(<<1, "a longer mark", R/binary>>, N) -> framed(R, N - 1);
framed(<<C, R/binary>>, N) when C < 200 -> framed(R, N + C);
framed(_, N) -> N.

tagged(<<1, X:16, R/binary>>, Acc) -> tagged(R, X + Acc);
tagged(<<2, X:16/little-signed, R/binary>>, Acc) -> tagged(R, X - Acc);
tagged(<<3:3, X:5, R/binary>>, Acc) -> handed(R, X + Acc);
tagged(Rest, Acc) -> {Rest, Acc}.

sized(<<N, X:N/binary, R/binary>>, Acc) -> sized(R, [X | Acc]);
sized(<<N, R/bitstring>>, Acc) -> handed(R, [N | Acc]);
sized(R, Acc) -> {R, Acc}.

handed(<<1, R/bitstring>>, Acc) -> handed(R, Acc);
handed(<<2, R/binary>>, Acc) -> tagged(R, Acc);
handed(R, Acc) -> {Acc, R}.

pairs(<<A:4, B:4, R/bitstring>>, X, Y) when A > B -> pairs(R, Y, X + A);
pairs(<<A:4, B:4, R/bitstring>>, X, Y) when A =:= B -> pairs(R, X, Y);
pairs(<<_:8, R/bitstring>>, X, Y) -> pairs(R, X * 2, Y);
pairs(<<R/bitstring>>, X, Y) -> {R, X, Y}.

sum([H | T], S) when is_integer(H), H > 0 -> sum(T, S + H);
sum([H | T], S) -> sum(T, S - H);
sum([], S) -> S.

positions(<<B:2/binary, 7, R/binary>>, Acc) -> positions(R, [B | Acc]);
positions(<<A, B, _, R/binary>> = All, Acc) when A < B -> positions(R, [All, Acc]);
positions(<<_, R/binary>>, Acc) -> positions(R, Acc);
positions(_, Acc) -> Acc.

%% Two back edges that give an argument different types.
two_ways([H | T], A, B) when H > 0 -> two_ways(T, B + 1, A);
two_ways([H | T], A, B) when A =/= H -> two_ways(T, H, B);
two_ways([_ | T], A, B) when is_integer(A), A < 5 -> two_ways(T, {A, B}, B);
two_ways([_ | T], A, _) -> two_ways(T, A, 7);
two_ways(T, A, B) -> {T, A, B}.

%% The guard's operation succeeds and fails on to the same block.
same_body([H | T], A) when H band 4 =:= 0 -> same_body(T, A);
same_body([_ | T], A) -> same_body(T, A);
same_body([], A) -> A.

fused([], A, _) -> A;
fused([H | T], A, B) ->
    C = (H * H + H) rem 3,
    fused(T, {C, H, A}, B * C + H).

deep([[H | T] | R], A, B) when H =:= A -> [H | deep([T | R], B, A)];
deep([[H | T] | R], A, B) -> deep([T | R], A, {H, B});
deep([[] | R], A, B) -> [B | deep(R, B, A)];
deep([], A, B) -> [A | B].

skips(<<_, R/binary>>, A) when A > 1 -> skips(R, A - 2);
skips(<<B, R/binary>>, A) -> skips(R, A + B);
skips(R, A) -> {R, A}.

words(<<W:32, R/binary>>) when W band 1 =:= 0 -> [W | words(R)];
words(<<W:32/little, R/binary>>) -> [-W | words(R)];
words(<<X, R/binary>>) -> [X | words(R)];
words(<<>>) -> [].

%% Two operations fail on the same element: the first one raises, and the second one's types hold
%% only after it.
in_order(A, B, [H | T]) -> in_order(B + H, B bxor H, T);
in_order(A, B, []) -> {A, B}.

rem_first([H | T], A, B) -> X = H rem A, Y = H div A, rem_first(T, A, B + X * 7 + Y);
rem_first([], _, B) -> B.

div_first([H | T], A, B) -> X = H div A, Y = H rem A, div_first(T, A, B + X * 7 + Y);
div_first([], _, B) -> B.

product_first([H | T], A, B) -> product_first(T, A + H, (B * H) bxor A);
product_first([], A, B) -> {A, B}.
