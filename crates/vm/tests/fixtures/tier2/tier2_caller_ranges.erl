%% Beyond erts: functions whose argument has a range that only their callers know
%% (`tier2_type_ranges.rs`). The baseline leaves out checks by it and a region cannot, so a region
%% of `bits/1` removes nothing, one of `offset/3` has checks more than the baseline, and `sum/3`
%% removes the checks of what no range tells about.
-module(tier2_caller_ranges).
-export([run/0]).

run() ->
    [[calls(N) || N <- lists:seq(0, 99)] || _ <- lists:seq(1, 20)].

calls(N) when is_integer(N), N >= 0, N < 100 ->
    L = [N rem 7, N rem 3, 5],
    {bits(N), offset(L, N rem 8, []), sum(L, N, 0)}.

bits(N) -> {N band 3, N bor 9, N bxor 5, N band 12, N bor 64, N bxor 33}.

offset([H | T], Base, A) when is_integer(H) ->
    offset(T, Base, [element((H band 7) + Base + 1, {a, b, c, d, e, f, g, h, i, j, k, l, m, n, o}) | A]);
offset([], _, A) -> A.

sum([H | T], N, S) when is_integer(H), is_integer(S) -> sum(T, N, S + H * H + H);
sum([], N, S) -> S + N.
