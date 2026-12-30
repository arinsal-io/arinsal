%% Loops over integers whose results are compared at the edges of what a compiler can know about
%% them: `X rem 10` is never 10 and may be 9, `X band 7` may be 7, `(X rem 2 - 16) bor 16` may be -1,
%% which the compiler's own types deny. The arguments reach the edges.
%% The optimising compiler leaves out a comparison that its ranges decide.
-module(fuzz_facts).
-export([program/2]).
-import(fuzz_gen, [r/1, pick/1, chance/1, choose/1, commas/1, times/2]).

program(_Seed, Name) ->
    Fs = [function(I) || I <- lists:seq(1, 1 + r(3))],
    Cases = [["{", F, ", [[", commas(Args), "]]}"] || {F, Args, _} <- Fs],
    {["-module(", Name, ").\n-export([fuzz_cases/0]).\n-compile([export_all, nowarn_export_all]).\n\nfuzz_cases() -> [",
      lists:join(",\n                 ", Cases), "].\n\n", [T || {_, _, T} <- Fs]], #{}}.

function(I) ->
    F = ["f", integer_to_list(I)],
    put(edges, [0]),
    N = 1 + r(4),
    Lets = [let_(K) || K <- lists:seq(1, N)],
    Edges = get(edges),
    Guard = pick(["is_integer(X)", "is_integer(X)", "is_integer(X), X >= 0", "is_integer(X), X > -100, X < 100", "X >= -5, X =< 70"]),
    Text = [F, "(L) -> ", F, "(L, 0, []).\n",
            F, "([X | T], N, A) when ", Guard, " ->\n    ", lists:join(",\n    ", Lets), ",\n",
            "    R = ", test(N, 2), ",\n    ", F, "(T, N + V", integer_to_list(N), ", [R | A]);\n",
            F, "([_ | T], N, A) -> ", F, "(T, N, [other | A]);\n",
            F, "([], N, A) -> {N, A}.\n\n"],
    {F, [arg(Edges) || _ <- lists:seq(1, 12 + r(30))], Text}.

%% A value of the ones before. The edges of its range go to its own comparisons, to the arguments
%% and to the other comparisons.
let_(K) ->
    All = get(edges),
    put(edges, []),
    E = value(K),
    Own = get(edges),
    put({edges, K}, Own),
    put(edges, Own ++ All),
    [var(K), " = ", E].

value(K) ->
    From = case K of 1 -> "X"; _ -> pick(["X", var(r(K - 1)), var(K - 1)]) end,
    C = pick([2, 3, 5, 7, 8, 10, 16, 60, 64, 100, 255, 256, 1000]),
    choose([{5, fun() -> edges([C - 1, 1 - C, C]), [From, " rem ", str(C)] end},
                {4, fun() -> edges([C - 1, C]), [From, " band ", str(pick([C, C - 1]))] end},
                {2, fun() -> edges([C]), [From, " div ", str(C)] end},
                {2, fun() -> [From, " bsr ", str(r(6))] end},
                {1, fun() -> [From, " bsl ", str(r(6))] end},
                {3, fun() -> edges([C]), [From, pick([" + ", " - "]), str(C)] end},
                {1, fun() -> [From, " * ", str(pick([-1, 2, 3, 10]))] end},
                {1, fun() -> [pick(["-", "bnot "]), From] end},
                {2, fun() -> [From, bit_op(), str(pick([C, C - 1, -C, 1 - C]))] end},
                {6, fun() -> below_zero(From, C) end},
                {1, fun() -> [From, bit_op(), case K of 1 -> "X"; _ -> var(K - 1) end] end},
                {2, fun() -> edges([C]), [pick(["min(", "max("]), From, ", ", str(C), ")"] end},
                {1, fun() -> ["abs(", From, ")"] end}]).

%% A bitwise operation on a range that ends below zero: the compiler computes a wrong one for `bor`.
%% One bit of the mask above the other operand is what does it. The edges are results it has.
below_zero(From, C) ->
    Less = C + pick([-1, 0, 0, 1, r(40), 256]),
    Mask = pick([1 bsl r(9), 1 bsl r(9), pick([1, 7, 15, 31, 63, 255]), 1 - r(20), -(1 bsl r(9))]),
    {Text, F} = pick([{" bor ", fun erlang:'bor'/2}, {" bor ", fun erlang:'bor'/2},
                      {" band ", fun erlang:'band'/2}, {" bxor ", fun erlang:'bxor'/2}]),
    edges([F(Rem - Less, Mask) || Rem <- [1 - C, 0, C - 1, r(2 * C - 1) - C]]),
    [Left, Right] = pick([[["(", From, " rem ", str(C), " - ", str(Less), ")"], str(Mask)],
                          [str(Mask), ["(", From, " rem ", str(C), " - ", str(Less), ")"]]]),
    [Left, Text, Right].

bit_op() -> pick([" bor ", " band ", " bxor "]).

var(K) -> ["V", str(K)].
str(N) when N < 0 -> ["(", integer_to_list(N), ")"];
str(N) -> integer_to_list(N).
edges(Es) -> put(edges, Es ++ get(edges)).
edge(K) ->
    Edges = case get({edges, K}) of [] -> get(edges); Own -> pick([Own, get(edges)]) end,
    pick(Edges) + pick([0, 0, 0, 1, -1]).

%% Which way the comparisons go.
test(N, 0) -> pick([var(r(N)), "X", "k1", ["{", var(N), ", ", var(1), "}"]]);
test(N, D) ->
    K = r(N),
    V = var(K),
    choose([{3, fun() -> ["if ", V, op(), str(edge(K)), " -> ", test(N, D - 1), "; true -> ", test(N, D - 1), " end"] end},
            {3, fun() -> Es = lists:usort(times(1 + r(3), fun() -> edge(K) end)),
                         ["case ", V, " of ", [[integer_to_list(E), " -> ", test(N, D - 1), "; "] || E <- Es], "_ -> ", test(N, 0), " end"] end},
            {1, fun() -> ["if ", V, op(), var(r(N)), " -> ", test(N, D - 1), "; true -> k2 end"] end}]).

op() -> pick([" =:= ", " =/= ", " < ", " =< ", " > ", " >= ", " == "]).

arg(Edges) ->
    E = pick(Edges),
    integer_to_list(choose([{4, fun() -> E + pick([0, 0, 1, -1]) end},
                            {3, fun() -> E * (r(20) - 10) - pick([0, 1, -1]) end},
                            {2, fun() -> r(300) - 150 end},
                            {1, fun() -> pick([(1 bsl 59) - 1, -(1 bsl 59), 1 bsl 59, 1 bsl 70, -(1 bsl 63), (1 bsl 58) + E]) end}])).
