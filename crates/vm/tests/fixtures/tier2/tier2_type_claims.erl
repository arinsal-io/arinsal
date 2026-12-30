%% Beyond erts: programs for which OTP 29.1.1 writes a wrong type or a wrong sign into the `Type`
%% chunk (`tier2_type_ranges.rs`). `X bor 16` is -1 for -17 and the file says "at most -15".
-module(tier2_type_claims).
-compile([export_all, nowarn_export_all]).

%% Behind `V =:= Y` the file says that V is a tuple, because the two ranges do not meet. Numbers are
%% before atoms and tuples behind them.
order([X | T], C, Z, A) when is_integer(X, -17, -15), is_atom(Z) ->
    V = case C of 1 -> {A}; 2 -> {C, A}; _ -> X bor 16 end,
    Y = case C of 4 -> {A}; _ -> X rem 8 end,
    N = A + 1,
    if V =:= Y -> if V < Z -> order(T, C, Z, N + 1); true -> order(T, C, Z, N + 1000000) end;
       true -> order(T, C, Z, N)
    end;
order([], _, _, A) -> A.

equal([X | T], C, Z, A) when is_integer(X, -17, -15), is_number(Z) ->
    V = case C of 1 -> {A}; 2 -> {C, A}; _ -> X bor 16 end,
    Y = case C of 4 -> {A}; _ -> X rem 8 end,
    N = A + 1,
    if V =:= Y -> if V == Z -> equal(T, C, Z, N + 1); true -> equal(T, C, Z, N + 1000000) end;
       true -> equal(T, C, Z, N)
    end;
equal([], _, _, A) -> A.

%% The same with a list and a float.
list([X | T], C, Z, A) when is_integer(X, -17, -15), is_float(Z) ->
    V = case C of 1 -> [A]; 2 -> [C, A]; _ -> X bor 16 end,
    Y = case C of 4 -> [A]; _ -> X rem 8 end,
    N = A + 1,
    if V =:= Y -> if V > Z -> list(T, C, Z, N + 1000000); true -> list(T, C, Z, N + 1) end;
       true -> list(T, C, Z, N)
    end;
list([], _, _, A) -> A.

%% W is -14 for an odd X below zero and the file says "at least 0": erl masks and shifts for `rem`
%% and `div` by a power of two.
-define(W, W = -((X rem 2 - 16) bor 16) - 15).
-define(SUMS, Y1 = X + 1, Y2 = X + 2, Y3 = Y1 + Y2, Y4 = Y3 - Y1, Y5 = Y4 + X, Y6 = Y5 - Y2).

divide([X | T], A, _) when is_integer(X) ->
    ?SUMS, ?W,
    divide(T, [W rem 8, W div 8, W rem 7, W div 7 | A], Y6);
divide([], A, N) -> {N, A}.

both([X | T], A, _) when is_integer(X) ->
    ?SUMS, ?W,
    Q = W div 32, R = W rem 32,
    both(T, [Q, R | A], Y6);
both([], A, N) -> {N, A}.

guard([X | T], A, _) when is_integer(X) ->
    ?SUMS, ?W,
    R = if W rem 8 =:= 2 -> two; W div 8 > 5 -> large; true -> other end,
    guard(T, [R | A], Y6);
guard([], A, N) -> {N, A}.

%% The file says 1 to 8: a binary that the region builds has no test of its width.
width([X | T], A, _) when is_integer(X) ->
    ?SUMS, ?W, U = (W rem 8) + 1,
    width(T, [<<1:U>> | A], Y6);
width([], A, N) -> {N, A}.

%% The region is left between the value and `element/2`, which has no test of its index, when the
%% product is no small integer.
index([X | T], S, A, _) when is_integer(X) ->
    ?SUMS, ?W, U = (W rem 8) + 1,
    K = <<Y1:8, Y5:16, S/binary>>,
    H = Y1 * Y2 * 4,
    index(T, S, [element(U, {a, b, c, d, e, f, g, h}), H, K | A], Y6);
index([], _, A, N) -> {N, A}.

%% A product plus a value that is claimed to be above zero: one instruction where the product and
%% the sum have the same register, so V is used again. On arm64 erl leaves the sign of V out of it.
product([X | T], P, A, _) when is_integer(X), is_integer(P) ->
    ?SUMS, V = 1 - ((X rem 2 - 16) bor 16) - 15,
    product(T, P, [X * P + V, V | A], Y6);
product([], _, A, N) -> {N, A}.
