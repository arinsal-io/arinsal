%% Beyond erts: the loops of `tier2_int_range.rs`. Each guard holds one relational test pair the
%% loader fuses (`is_ge_lt`, `is_ge_ge`, `is_in_range`, `is_int_in_range`, `is_int_ge`) or a
%% `rem` on operands of a known integer range, inside a self tail-call loop whose region the
%% install rule admits.
-module(tier2_int_range).
-compile([export_all, nowarn_export_all]).

%% `is_ge Src 10 | is_lt 20 Src`.
ge_lt([X | T], Acc) -> ge_lt(T, [if X >= 10, X > 20 -> above; true -> other end | Acc]);
ge_lt([], Acc) -> Acc.

%% `is_ge Src 10 | is_ge Src 20`.
ge_ge([X | T], Acc) -> ge_ge(T, [if X >= 10, X >= 20 -> above; true -> other end | Acc]);
ge_ge([], Acc) -> Acc.

%% `is_ge Src 10 | is_ge 20 Src`.
in_range([X | T], Acc) -> in_range(T, [if X >= 10, X =< 20 -> inside; true -> other end | Acc]);
in_range([], Acc) -> Acc.

int_in_range([X | T], Acc) ->
    int_in_range(T, [if is_integer(X), X >= 10, X =< 20 -> inside; true -> other end | Acc]);
int_in_range([], Acc) -> Acc.

int_ge([X | T], Acc) -> int_ge(T, [if is_integer(X), X >= 10 -> above; true -> other end | Acc]);
int_ge([], Acc) -> Acc.

lt_ge([X | T], Acc) -> lt_ge(T, [if X < 20, X >= 10 -> inside; true -> other end | Acc]);
lt_ge([], Acc) -> Acc.

count_ge_lt([X | T], A) when X >= 10, X > 20 -> count_ge_lt(T, A + 1);
count_ge_lt([_ | T], A) -> count_ge_lt(T, A);
count_ge_lt([], A) -> A.

count_in_range([X | T], A) when X >= 10, X =< 20 -> count_in_range(T, A + 1);
count_in_range([_ | T], A) -> count_in_range(T, A);
count_in_range([], A) -> A.

%% A non-integer or non-positive element leaves with `function_clause`.
even([N | T], Acc) when is_integer(N), N >= 1 ->
    E = case N rem 2 of
            0 -> even;
            _ -> odd
        end,
    even(T, [E | Acc]);
even([], Acc) -> Acc.

rem3([N | T], Acc) when is_integer(N), N >= 5, N =< 100 ->
    R = case N rem 3 of
            0 -> zero;
            1 -> one;
            2 -> two
        end,
    rem3(T, [R | Acc]);
rem3([], Acc) -> Acc.

rem_neg([N | T], Acc) when is_integer(N), N =< -1 ->
    R = case N rem 3 of
            0 -> zero;
            -1 -> minus_one;
            -2 -> minus_two
        end,
    rem_neg(T, [R | Acc]);
rem_neg([], Acc) -> Acc.

rem_var([{N, K} | T], Acc) when is_integer(N), N >= 1, is_integer(K), K >= 2, K =< 4 ->
    R = case N rem K of
            0 -> zero;
            R0 -> R0
        end,
    rem_var(T, [R | Acc]);
rem_var([], Acc) -> Acc.

%% The dividend's range is narrower than the divisor's.
rem_small_dividend([N | T], Acc) when is_integer(N), N >= 1, N =< 2 ->
    R = case N rem 100 of
            0 -> zero;
            R0 -> R0
        end,
    rem_small_dividend(T, [R | Acc]);
rem_small_dividend([], Acc) -> Acc.

count_even(0, A) -> A;
count_even(N, A) when is_integer(N), N >= 1 ->
    case N rem 2 of
        0 -> count_even(N - 1, A + 1);
        _ -> count_even(N - 1, A)
    end.
