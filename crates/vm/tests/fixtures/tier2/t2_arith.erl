%% Arithmetic at the overflow edges of small integers, shifts, division by zero and mixed
%% float/integer operations, with the exceptions and their stack traces.
%% Each operation runs in a self tail-recursive loop over its operands (`?LOOP`), the shape whose
%% region the install rule admits, so on Arinsal it runs in an installed region; an operation
%% that raises is run on one operand pair at a time.
-module(t2_arith).
-export([binary_ops/0, unary_ops/0, traces/0, loops/0]).

%% `Name(List, [])` maps `Expr` over `List` (each element bound to `Pat`) in reverse order.
-define(LOOP(Name, Pat, Expr),
        Name([Pat | Xs__], Acc__) -> Name(Xs__, [Expr | Acc__]);
        Name([], Acc__) -> Acc__).

-define(MAX_SMALL, ((1 bsl 59) - 1)).
-define(MIN_SMALL, (-(1 bsl 59))).

opaque(X) -> persistent_term:get({?MODULE, none}, X).

ints() ->
    [0, 1, -1, 2, -2, 3, 7, -7, 59, 60, 63, 64, 1 bsl 29, 1 bsl 30, 1 bsl 31, 1 bsl 32,
     ?MAX_SMALL, ?MAX_SMALL - 1, ?MAX_SMALL + 1, ?MIN_SMALL, ?MIN_SMALL + 1,
     ?MIN_SMALL - 1, 1 bsl 62, 1 bsl 63, -(1 bsl 63), 1 bsl 64, 1 bsl 128, -(1 bsl 128)].

floats() -> [0.0, -0.0, 1.0, -1.0, 2.5, 1.0e308, -1.0e308, 5.0e-324, 9.007199254740993e15].

others() -> [a, [], {1}, <<1>>].

numbers() -> ints() ++ floats() ++ others().

norm(V) when is_float(V) -> {float, <<V:64/float>>};
norm(V) -> V.

ops() -> [add, sub, mul, 'div', 'rem', fdiv, band_, bor_, bxor_, bsl_, bsr_].

%% The operation `Op` on `A` and `B`, run by its loop.
apply2(Op, A, B) ->
    [V] = loop2(Op, [{A, B}]),
    V.

loop2(add, L) -> l_add(L, []);
loop2(sub, L) -> l_sub(L, []);
loop2(mul, L) -> l_mul(L, []);
loop2('div', L) -> l_div(L, []);
loop2('rem', L) -> l_rem(L, []);
loop2(fdiv, L) -> l_fdiv(L, []);
loop2(band_, L) -> l_band(L, []);
loop2(bor_, L) -> l_bor(L, []);
loop2(bxor_, L) -> l_bxor(L, []);
loop2(bsl_, L) -> l_bsl(L, []);
loop2(bsr_, L) -> l_bsr(L, []).

?LOOP(l_add, {A, B}, A + B).
?LOOP(l_sub, {A, B}, A - B).
?LOOP(l_mul, {A, B}, A * B).
?LOOP(l_div, {A, B}, A div B).
?LOOP(l_rem, {A, B}, A rem B).
?LOOP(l_fdiv, {A, B}, A / B).
?LOOP(l_band, {A, B}, A band B).
?LOOP(l_bor, {A, B}, A bor B).
?LOOP(l_bxor, {A, B}, A bxor B).
?LOOP(l_bsl, {A, B}, A bsl B).
?LOOP(l_bsr, {A, B}, A bsr B).

%% Shift counts stay small enough to keep the results printable.
skip(Op, B) when (Op =:= bsl_ orelse Op =:= bsr_), is_integer(B), abs(B) > 200 -> true;
skip(_, _) -> false.

run(Op, A, B) ->
    try norm(apply2(Op, A, B))
    catch C:R:S -> {C, R, top(S)}
    end.

%% The top frame carries the operator, its arguments and the source line.
top([{M, F, A, I} | _]) -> {M, F, A, proplists:get_value(line, I)}.

binary_ops() ->
    N = numbers(),
    [{Op, erlang:md5(term_to_binary(R)), length(R)}
     || Op <- ops(),
        R <- [[run(Op, opaque(A), opaque(B)) || A <- N, B <- N, not skip(Op, B)]]]
        ++ [{detail, Op, A, B, run(Op, opaque(A), opaque(B))}
            || Op <- ops(),
               A <- [?MAX_SMALL, ?MIN_SMALL, -1, 1.0e308, a],
               B <- [0, 1, -1, 59, 64, 0.0, -0.0, ?MIN_SMALL, 1.0e308],
               not skip(Op, B)].

unary_ops() ->
    [{norm(A),
      [try norm(u(Op, opaque(A))) catch C:R:S -> {C, R, top(S)} end
       || Op <- [neg, plus, bnot_, abs, trunc, round, ceil, floor, float, inc, dec, dbl]]}
     || A <- numbers()].

u(Op, A) ->
    [V] = loop1(Op, [A]),
    V.

loop1(neg, L) -> u_neg(L, []);
loop1(plus, L) -> u_plus(L, []);
loop1(bnot_, L) -> u_bnot(L, []);
loop1(abs, L) -> u_abs(L, []);
loop1(trunc, L) -> u_trunc(L, []);
loop1(round, L) -> u_round(L, []);
loop1(ceil, L) -> u_ceil(L, []);
loop1(floor, L) -> u_floor(L, []);
loop1(float, L) -> u_float(L, []);
loop1(inc, L) -> u_inc(L, []);
loop1(dec, L) -> u_dec(L, []);
loop1(dbl, L) -> u_dbl(L, []).

?LOOP(u_neg, A, -A).
?LOOP(u_plus, A, +A).
?LOOP(u_bnot, A, bnot A).
?LOOP(u_abs, A, abs(A)).
?LOOP(u_trunc, A, trunc(A)).
?LOOP(u_round, A, round(A)).
?LOOP(u_ceil, A, ceil(A)).
?LOOP(u_floor, A, floor(A)).
?LOOP(u_float, A, float(A)).
?LOOP(u_inc, A, A + 1).
?LOOP(u_dec, A, A - 1).
?LOOP(u_dbl, A, A * 2).

%% Full stack traces of a failing operation below two non-tail frames.
traces() ->
    [trace(fun() -> deep1(Op, opaque(A), opaque(B)) end)
     || {Op, A, B} <- [{'div', 1, 0}, {'rem', 1, 0}, {fdiv, 1, 0}, {fdiv, 1.0, 0.0},
                       {add, a, 1}, {mul, 1.0e308, 1.0e308}, {add, 1.0e308, 1 bsl 2000},
                       {bsl_, 1, 1 bsl 64}, {bsr_, a, 1}, {band_, 1.0, 1},
                       {sub, ?MIN_SMALL, 1}, {mul, ?MAX_SMALL, ?MAX_SMALL}]]
        ++ [trace(fun() -> float_chain(opaque(A), opaque(B)) end)
            || {A, B} <- [{1.0, 2.0}, {1.0e308, 10.0}, {1.0e200, 1.0e200}, {0.0, 0.0},
                          {1, 2}, {a, 1.0}, {1 bsl 2000, 1.0}]].

trace(F) ->
    try F() of
        V -> {ok, V}
    catch C:R:S -> {C, R, [{M, Fn, A, proplists:get_value(line, I)}
                           || {M, Fn, A, I} <- S, M =:= ?MODULE orelse M =:= erlang,
                              not is_fun_frame(Fn)]}
    end.

is_fun_frame(Fn) ->
    hd(atom_to_list(Fn)) =:= $-.

deep1(Op, A, B) ->
    V = deep2(Op, A, B),
    {v, V}.

deep2(Op, A, B) ->
    V = apply2(Op, A, B),
    norm(V).

%% A chain of float operations on proven floats, the shape of a numeric kernel.
float_chain(A0, B0) ->
    A = float(A0),
    B = float(B0),
    C = A * B,
    D = C + A,
    E = D / B,
    F = E - C,
    {norm(C), norm(D), norm(E), norm(F)}.

%% Loops that cross the small-integer boundary in both directions while running.
loops() ->
    {count(opaque(?MAX_SMALL - 50000), 100000, 0),
     count_down(opaque(?MIN_SMALL + 50000), 100000, 0),
     grow(opaque(1), 200),
     fsum(100000, 0.0),
     mixed(100000, 0, 0.0),
     trace(fun() -> fail_at(100000, opaque(7777), 0) end)}.

count(_, 0, Acc) -> Acc;
count(X, N, Acc) -> count(X + 1, N - 1, Acc + X).

count_down(_, 0, Acc) -> Acc;
count_down(X, N, Acc) -> count_down(X - 1, N - 1, Acc + X).

grow(X, 0) -> X;
grow(X, N) -> grow(X * 3 - 1, N - 1).

fsum(0, Acc) -> norm(Acc);
fsum(N, Acc) -> fsum(N - 1, Acc + 1.0 / N).

mixed(0, I, F) -> {I, norm(F)};
mixed(N, I, F) -> mixed(N - 1, I + N rem 7 + (N div 3), F + N * 0.5 - N).

fail_at(0, _, Acc) -> Acc;
fail_at(N, K, Acc) -> fail_at(N - 1, K, Acc + 1000 div (N - K)).
