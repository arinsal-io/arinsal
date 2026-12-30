%% Beyond erts: loops whose `Type` chunk holds wrong integer ranges (`tier2_type_ranges.rs`).
%% `beam_bounds:bounds('bor', ...)` of OTP 29.1.1 gives too low an upper bound when one operand is
%% negative and the other reaches zero or more: `V` below is -1 for an odd negative `X`, and the
%% compiler writes `-inf..-15`. Every value made from `V` inherits a wrong range. erl still tests
%% at run time wherever this module does.
-module(tier2_type_ranges).
-compile([export_all, nowarn_export_all]).

-define(V(X), ((X rem 2 - 16) bor 16)).

eq([X | T], N, A) when is_integer(X) ->
    V = ?V(X),
    eq(T, N + 1, [case V of -1 -> k2; _ -> {} end | A]);
eq([], N, A) -> {N, A}.

gt([X | T], A) when is_integer(X) ->
    V = ?V(X),
    gt(T, [if V > -10 -> hi; true -> lo end | A]);
gt([], A) -> A.

switch([X | T], A) when is_integer(X) ->
    R = case ?V(X) of
            -16 -> a;
            -15 -> b;
            -14 -> c;
            -3 -> d;
            -2 -> e;
            -1 -> f;
            _ -> g
        end,
    switch(T, [R | A]);
switch([], A) -> A.

%% The value goes round as an argument of the loop.
argument([X | T], P, A) when is_integer(X), is_integer(P) ->
    argument(T, ?V(X), [if P < -14 -> low; P =:= -1 -> one; true -> other end | A]);
argument([], P, A) -> {P, A}.

%% It meets another value.
phi([X | T], A) when is_integer(X) ->
    V = case X rem 3 of
            0 -> X rem 5 - 20;
            _ -> ?V(X)
        end,
    phi(T, [if V >= -14 -> {high, V}; true -> {low, V} end | A]);
phi([], A) -> A.

tuple([X | T], {P, _}, A) when is_integer(X), is_integer(P) ->
    tuple(T, {?V(X), X}, [if P > -13 -> hi; true -> lo end | A]);
tuple([], P, A) -> {P, A}.

map([X | T], #{v := P} = M, A) when is_integer(X), is_integer(P) ->
    map(T, M#{v := ?V(X)}, [if P =:= -1 -> one; true -> P end | A]);
map([], M, A) -> {M, A}.

%% What arithmetic makes of the range. `W` cannot be negative by its range.
derived([X | T], A) when is_integer(X) ->
    V = ?V(X),
    W = -V - 15,
    R = {if W < 0 -> neg; true -> pos end,
         if W rem 7 < 0 -> neg; true -> pos end,
         if W div 3 =:= -4 -> four; true -> other end,
         if W * 3 =:= -42 -> yes; true -> no end,
         if W + 5 > 0 -> pos; true -> neg end},
    derived(T, [R | A]);
derived([], A) -> A.

bits([X | T], A) when is_integer(X) ->
    V = ?V(X),
    R = {if V bsl 1 > -20 -> hi; true -> lo end,
         if V bsr 1 > -5 -> hi; true -> lo end,
         if bnot V < 5 -> lo; true -> hi end,
         if V bor 3 =:= -1 -> one; true -> other end,
         if (V band 31) =:= 31 -> all; true -> some end,
         if (V bxor 3) > -10 -> hi; true -> lo end},
    bits(T, [R | A]);
bits([], A) -> A.

clip([X | T], A) when is_integer(X) ->
    V = ?V(X),
    R = {if max(V, -12) =:= -12 -> clipped; true -> above end,
         if min(V, -12) =:= -12 -> clipped; true -> below end,
         if abs(V) < 10 -> near; true -> far end},
    clip(T, [R | A]);
clip([], A) -> A.

%% Both operands vary, and the negative one is the second.
swapped([X | T], A) when is_integer(X) ->
    V = (X band 63) bor (X rem 4 - 40),
    swapped(T, [if V >= -8 -> {hi, V}; true -> {lo, V} end | A]);
swapped([], A) -> A.

%% The wrong bound decides a number of turns.
count(V, N) when is_integer(V), V < -1 -> count((V + 1) bor 16, N + 1);
count(V, N) -> {V, N}.
