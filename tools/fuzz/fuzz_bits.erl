%% Building bit strings and matching them: a value and a pattern of segments, most of them of the
%% same shape, so that most patterns match. The matching functions take the value as an argument
%% and are called in a loop, as a parser is.
-module(fuzz_bits).
-export([program/2]).
-import(fuzz_gen, [r/1, pick/1, chance/1, choose/1, commas/1, times/2]).

program(_Seed, Name) ->
    Cs = [case chance(75) of true -> case_(I); false -> grown(I) end || I <- lists:seq(1, 1 + r(3))],
    {fuzz_gen:module(Name, [C || {C, _} <- Cs], [Fs || {_, Fs} <- Cs]), #{}}.

case_(I) ->
    N = integer_to_list(I),
    {F, M, L} = {["b", N], ["m", N], ["l", N]},
    Shape = times(r(5), fun segment/0),
    Value = fun() -> value(case chance(80) of true -> Shape; false -> times(r(4), fun segment/0) end) end,
    Steps = [{["A", integer_to_list(K)], case chance(35) of
                 true -> ["part(id(", Value(), "), ", integer_to_list(r(9) - 1), ")"];
                 false -> Value()
             end} || K <- lists:seq(1, 1 + r(3))],
    Calls = [{["R", V], [pick([M, L]), "(v(", V, "))"]} || {V, _} <- Steps],
    {F, [fuzz_gen:steps(F, Steps ++ Calls), "\n", match(M, Shape), "\n", loop(L, Shape)]}.

%% Bit strings that grow, each made from one before: two may have the same beginning, and what is
%% written behind it for the one must not show in the other. They are looked at when all are made.
grown(I) ->
    F = ["g", integer_to_list(I)],
    First = {"B1", ["binary:copy(<<", integer_to_list(r(256) - 1), ">>, ", integer_to_list(pick([0, 1, 20, 63, 64, 65, 200, 1000])), ")"]},
    Steps = [{["B", integer_to_list(K)], grow(["(v(B", integer_to_list(max(1, K - r(3))), "))"])} || K <- lists:seq(2, 4 + r(10))],
    {F, [fuzz_gen:steps(F, [First | Steps])]}.

grow(B) ->
    More = fun() -> ["(", int(), "):", size_(pick([1, 3, 7, 8, 8, 16, 32, 64, 600]))] end,
    choose([{8, fun() -> ["<<", B, "/bits, ", commas(times(r(3), More)), ">>"] end},
            {2, fun() -> ["<<", B, "/binary, ", More(), ">>"] end},
            {2, fun() -> ["<<", B, "/bits, ", B, "/bits>>"] end},
            {1, fun() -> ["<<", More(), ", ", B, "/bits>>"] end},
            {2, fun() -> ["part(", B, ", ", integer_to_list(r(20) - 1), ")"] end},
            {1, fun() -> ["<< <<X, 1:1>> || <<X>> <= ", B, " >>"] end},
            {1, fun() -> ["begin erlang:garbage_collect(), ", B, " end"] end}]).

%% {Type, Size, Unit, Flags}
segment() ->
    choose([{8, fun() -> {integer, bits(), 1, flags()} end},
            {3, fun() -> {float, pick([16, 32, 64, 64]), 1, endian()} end},
            {3, fun() -> {binary, r(6) - 1, 8, ""} end},
            {1, fun() -> {binary, r(30) - 1, pick([1, 3, 7]), ""} end},
            {2, fun() -> {utf8, none, none, ""} end},
            {1, fun() -> {utf16, none, none, endian()} end},
            {1, fun() -> {utf32, none, none, endian()} end}]).

bits() -> pick([1, 3, 4, 7, 8, 8, 8, 9, 12, 13, 16, 16, 17, 24, 31, 32, 32, 33, 48, 57, 58, 59, 60, 61, 63, 64, 64, 65, 80, 128, 0]).
endian() -> pick(["", "", "-little", "-native", "-big"]).
flags() -> [endian(), pick(["", "", "-signed", "-unsigned"])].

value(Shape) ->
    Tail = case chance(40) of true -> [["(", fuzz_gen:bits(), ")/bits"]]; false -> [] end,
    ["<<", commas([build(S) || S <- Shape] ++ Tail), ">>"].

build({integer, N, _, F}) -> ["(", int(), "):", size_(N), "/integer", F];
build({float, N, _, F}) -> ["(", pick(["1.0", "-2.5", "0.0", "1.0e10", "id(3)", "1.0e300", "-0.0"]), "):", size_(N), "/float", F];
build({binary, N, 8, _}) when N < 6 -> ["(binary:copy(<<", integer_to_list(r(256) - 1), ">>, ", integer_to_list(N), "))/binary"];
build({binary, N, U, _}) -> ["<<", integer_to_list(r(1 bsl 30)), ":", integer_to_list(N * U), ">>/bits"];
build({Utf, _, _, F}) -> ["(", pick(["$a", "0", "127", "128", "16#7ff", "16#800", "16#20ac", "16#ffff", "16#10000", "16#10ffff", "id($z)", "16#d7ff", "16#e000"]),
                          ")/", atom_to_list(Utf), F].

int() -> pick([fuzz_gen:int(), fuzz_gen:int(), "255", "-1", "128"]).

%% A size the compiler knows, or one it does not.
size_(N) -> case chance(80) of true -> integer_to_list(N); false -> ["(id(", integer_to_list(N), "))"] end.

%% Clauses for the shape and for changed ones; the last one takes everything.
match(M, Shape) ->
    Shapes = [Shape | [change(Shape) || _ <- lists:seq(1, r(3) - 1)]],
    case chance(60) of
        true ->
            [[[M, "(<<", commas(pattern(S) ++ [rest()]), ">>) -> ", result(S), ";\n"] || S <- Shapes], M, "(_) -> nomatch.\n"];
        false ->
            %% Sizes that the compiler does not know, each in a variable.
            put(sizes, []),
            Clauses = [["        <<", commas(pattern(S) ++ [rest()]), ">> -> ", result(S), ";\n"] || S <- Shapes],
            Sizes = lists:usort(erase(sizes)),
            [M, "(B) ->\n", [["    S", integer_to_list(N), " = id(", integer_to_list(N), "),\n"] || N <- Sizes],
             "    case B of\n", Clauses, "        _ -> nomatch\n    end.\n"]
    end.

%% In `match/2` a size may be a variable.
known(N) ->
    case get(sizes) of
        Sizes when is_list(Sizes) -> case chance(60) of true -> put(sizes, [N | Sizes]), ["S", integer_to_list(N)]; false -> integer_to_list(N) end;
        undefined -> integer_to_list(N)
    end.

rest() -> put(rest, pick(["T/bits", "T/bits", "T/binary", "_/bits"])), get(rest).

pattern(Shape) -> [take(S, I) || {I, S} <- lists:enumerate(Shape)].

result(Shape) ->
    Names = [["X", integer_to_list(I)] || {I, _} <- lists:enumerate(Shape), not lists:member(I, get(hidden))],
    ["{", commas(case get(rest) of "T" ++ _ -> ["T"]; _ -> [] end ++ Names), "}"].

change(Shape) ->
    [case chance(35) of true -> segment(); false -> S end || S <- Shape].

%% Some segments are compared or skipped.
take(S, I) ->
    I =:= 1 andalso put(hidden, []),
    Hide = fun(T) -> put(hidden, [I | get(hidden)]), T end,
    Var = ["X", integer_to_list(I)],
    case S of
        {integer, N, _, F} ->
            choose([{8, fun() -> [Var, ":", known(N), "/integer", F] end},
                    {1, fun() -> Hide(["_:", known(N)]) end},
                    {1, fun() -> Hide([pick(["0", "255", "1", "$a"]), ":", known(N), "/integer", F]) end}]);
        {float, N, _, F} -> [Var, ":", known(N), "/float", F];
        {binary, N, 8, _} -> [Var, ":", known(N), "/binary"];
        {binary, N, U, _} -> [Var, ":", known(N), "/binary-unit:", integer_to_list(U)];
        {Utf, _, _, F} -> case chance(85) of true -> [Var, "/", atom_to_list(Utf), F]; false -> Hide(["_/", atom_to_list(Utf), F]) end
    end.

%% Takes the first segments again and again, with a size from the value now and then.
loop(L, Shape) ->
    S = lists:sublist(Shape, r(2)),
    A = [L, "(B) -> ", L, "(B, []).\n",
         L, "(<<", commas(pattern(S) ++ ["T/bits"]), ">>, A) when length(A) < 40, bit_size(T) > 0 -> ", L, "(T, ["],
    put(rest, "_"),
    [A, result(S), " | A]);\n",
     case chance(50) of
         true -> [L, "(<<N:", integer_to_list(r(8)), ", B:N/binary, T/bits>>, A) when length(A) < 20 -> ", L, "(T, [B | A]);\n"];
         false -> ""
     end,
     L, "(T, A) -> {A, T, bit_size(T)}.\n"].
