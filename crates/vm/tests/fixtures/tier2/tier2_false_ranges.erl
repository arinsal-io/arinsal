%% Beyond erts: loops over small integers for `tier2_false_ranges_run`, which replaces the ranges in
%% this module's `Type` chunk. What a region could decide by a range is here: comparisons with
%% constants and between variables, switches with and without a jump table, results of arithmetic,
%% `min`/`max`, the count of a loop, bytes of a binary. What erl itself relies on a range for
%% (`element/2` with a variable index, the width of a binary segment built from an integer, sums at
%% the limits of small integers) is not, but for the results that depend on a sign: `signs/3`.
%% `crates/tier2/src/ir_exec/false_ranges.rs` has the operations that no region contains.
-module(tier2_false_ranges).
-compile([export_all, nowarn_export_all]).

compare([X | T], A) when is_integer(X), X > -1000, X < 1000 ->
    Y = X + 3,
    R = {if Y > 5 -> gt; true -> le end, if Y =:= 5 -> eq; true -> ne end,
         if 7 >= Y -> ge; true -> lt end, if Y == 4 -> eq; true -> ne end},
    compare(T, [R | A]);
compare([], A) -> A.

between([X | T], P, A) when is_integer(X), X > -1000, X < 1000, is_integer(P) ->
    Y = X - 1,
    between(T, Y, [if Y < P -> down; Y =:= P -> same; true -> up end | A]);
between([], P, A) -> {P, A}.

table([X | T], A) when is_integer(X), X > -1000, X < 1000 ->
    R = case X + 1 of 0 -> a; 1 -> b; 2 -> c; 3 -> d; 4 -> e; 5 -> f; 6 -> g; _ -> z end,
    table(T, [R | A]);
table([], A) -> A.

sparse([X | T], A) when is_integer(X), X > -1000, X < 1000 ->
    R = case X * 7 of -7 -> a; 0 -> b; 700 -> c; 35 -> d; _ -> z end,
    sparse(T, [R | A]);
sparse([], A) -> A.

arith([X | T], S, A) when is_integer(X), X > -1000, X < 1000, is_integer(S) ->
    Y = X + 1,
    R = [Y + X, Y - X, Y * X, X * 3, -Y, bnot Y, Y band X, Y bor X, Y bxor X, Y bsl 2, Y bsr 1,
         Y rem 7, Y div 3, min(Y, 5), max(Y, 5), min(X, Y), abs(Y)],
    arith(T, S + Y, [R | A]);
arith([], S, A) -> {S, A}.

signs([X | T], S, A) when is_integer(X), X > -1000, X < 1000, is_integer(S) ->
    Y = X + 1,
    R = [Y rem 8, Y div 8, Y rem 2, Y div 2, Y rem 1, Y div 1, Y rem 7, Y div 7, X * S + Y, Y * Y + X],
    signs(T, S + Y, [R | A]);
signs([], S, A) -> {S, A}.

nested([X | T], A) when is_integer(X), X > -1000, X < 1000 ->
    Y = (X + 1) * 2,
    R = if Y > 10, Y < 20 -> if Y =:= 12 -> twelve; Y > 14 -> big; true -> small end;
           Y =< -4 -> case Y of -4 -> m4; -6 -> m6; _ -> low end;
           true -> mid
        end,
    nested(T, [R | A]);
nested([], A) -> A.

count(N, A) when is_integer(N), N > 0 -> count(N - 1, A + 1);
count(_, A) -> A.

bytes(<<X, R/binary>>, N, A) when is_integer(N) ->
    Y = X - 100,
    bytes(R, N + 1, [if Y < 0 -> neg; Y =:= 0 -> zero; true -> N end | A]);
bytes(<<>>, N, A) -> {N, A}.
