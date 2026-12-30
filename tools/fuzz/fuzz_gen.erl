%% What the generators of tools/fuzz share: random choices, the source text of random terms, and
%% the frame of a program.
%%
%% A program is the source text of one module. `fuzz_cases/0` gives its cases, `[{Function,
%% Args}]`, which `fuzz_worker` (tools/tier2_fuzz) runs in each stage of the module's life. The
%% programs written here are made of steps, `V = t(fun() -> Expr end)`: a step that raises gives
%% the exception with its error_info, and the steps behind it go on.
-module(fuzz_gen).
-export([seed/2, r/1, pick/1, chance/1, choose/1, times/2, s/2, commas/1, lines/1]).
-export([module/3, module/4, steps/2, support/0]).
-export([term/1, int/0, small/0, num/0, atom/0, bin/0, bits/0, list/1, tuple/1, map/1, key/0, func/1]).

%% ---- choices ------------------------------------------------------------------------------

seed(Family, Seed) ->
    _ = rand:seed(exsss, {erlang:phash2(Family), Seed, 2812}),
    ok.

r(N) -> rand:uniform(N).
pick(L) -> lists:nth(r(length(L)), L).
chance(P) -> r(100) =< P.
times(N, F) -> [F() || _ <- lists:seq(1, N)].

%% One of [{Weight, Fun}].
choose(L) -> choose(r(lists:sum([W || {W, _} <- L])), L).
choose(N, [{W, F} | _]) when N =< W -> F();
choose(N, [{W, _} | T]) -> choose(N - W, T).

s(F, A) -> io_lib:format(F, A).
commas(L) -> lists:join(", ", L).
lines(L) -> lists:join(",\n    ", L).

%% ---- the frame of a program ----------------------------------------------------------------

module(Name, Cases, Functions) -> module(Name, Cases, Functions, "").

%% `Cases` are the names of functions without arguments. The support functions are the only
%% ones a program calls outside of OTP, so that its file is a test of its own.
module(Name, Cases, Functions, More) ->
    [s("-module(~s).~n-export([fuzz_cases/0]).~n-compile([export_all, nowarn_export_all]).~n~n", [Name]),
     s("fuzz_cases() -> [~s].~n~n", [commas([s("{~s, []}", [C]) || C <- Cases])]),
     [[F, "\n"] || F <- Functions], More, support()].

support() ->
    "%% A step: its value, or its exception with its stack and what explains it.\n"
    "t(F) ->\n"
    "    try F() of V -> {ok, V}\n"
    "    catch C:R:S -> {C, R, lists:takewhile(fun(F) -> element(1, F) =/= fuzz_worker end, S), why(R, S)}\n"
    "    end.\n\n"
    "why(R, [{_, _, _, Info} | _] = S) ->\n"
    "    case lists:keyfind(error_info, 1, Info) of\n"
    "        {_, I} -> (maps:get(module, I, erl_erts_errors)):(maps:get(function, I, format_error))(R, S);\n"
    "        false -> none\n"
    "    end.\n\n"
    "%% The value of an earlier step.\n"
    "v({ok, V}) -> V;\n"
    "v(_) -> none.\n\n"
    "%% Hides a value from the compiler.\n"
    "id(X) -> X.\n\n"
    "%% What is left of a binary behind some bits.\n"
    "part(B, N) -> <<_:N, Rest/bits>> = B, Rest.\n".

%% A function of steps: `[{Var, Expr}]`; the expression may use `v(Var)` of those before.
steps(Name, Steps) ->
    [Name, "() ->\n    ",
     lines([[V, " = t(fun() -> ", E, " end)"] || {V, E} <- Steps] ++ [["[", commas([V || {V, _} <- Steps]), "]"]]),
     ".\n"].

%% ---- terms --------------------------------------------------------------------------------

%% The text of an expression whose value is a random term.
term(0) ->
    choose([{4, fun int/0}, {2, fun num/0}, {4, fun atom/0}, {3, fun bin/0}, {1, fun bits/0},
            {1, fun() -> pick(["[]", "{}", "#{}", "\"\"", "<<>>"]) end}]);
term(D) ->
    choose([{4, fun() -> term(0) end}, {3, fun() -> list(D) end}, {3, fun() -> tuple(D) end},
            {2, fun() -> map(D) end}, {1, fun() -> func(r(3) - 1) end},
            {1, fun() -> ["id(", term(D - 1), ")"] end}]).

small() -> integer_to_list(r(12) - 3).

int() ->
    choose([{6, fun small/0},
            {2, fun() -> integer_to_list(r(1000) - 500) end},
            {2, fun() ->
                    Bits = pick([7, 8, 15, 16, 27, 31, 32, 52, 53, 58, 59, 60, 62, 63, 64, 65, 127, 128, 200]),
                    Base = (1 bsl Bits) + r(3) - 2,
                    integer_to_list(pick([Base, -Base]))
                end},
            {1, fun() -> ["(1 bsl id(", integer_to_list(r(90)), "))"] end}]).

num() ->
    choose([{2, fun int/0},
            {2, fun() -> pick(["0.0", "-0.0", "1.0", "2.0", "-1.0", "0.5", "1.5", "3.7", "-2.5", "1.0e15",
                               "9007199254740992.0", "9007199254740993.0", "5.0e-324", "1.0e-308",
                               "1.7976931348623157e308", "1.0e22", "123456789.125", "1.0e100"]) end}]).

%% The atoms `fuzz_worker` makes on both nodes: the order of the keys of a map is that of the
%% indexes of its atoms, which is another one for an atom of OTP.
atom() -> pick(["k0", "k1", "k2", "k3", "k4", "k5", "tag0", "tag1"]).

chars() -> pick(["", "a", "ab", "abc", "b", "hello world", "0123456789", "  x ", "12", "-7", "1.5", "a,b,c", "\\n"]).

bin() ->
    choose([{4, fun() -> ["<<\"", chars(), "\">>"] end},
            {2, fun() -> ["<<", commas(times(r(5), fun() -> integer_to_list(r(256) - 1) end)), ">>"] end},
            {1, fun() -> s("binary:copy(<<\"~s\">>, ~p)", [pick(["x", "ab", "0123456789abcdef"]), pick([3, 63, 64, 65, 100, 300])]) end},
            {1, fun() -> pick(["<<\"\\x{e9}\\x{20ac}\"/utf8>>", "<<\"\\x{1f600}z\"/utf8>>", "<<255, 254>>", "<<195>>", "<<237, 160, 128>>"]) end},
            %% The rest of a longer one, at a byte and at a bit.
            {1, fun() -> s("part(id(~s), ~p)", [["<<\"", pick(["hello world", "0123456789"]), "\">>"], r(24) - 1]) end}]).

bits() ->
    choose([{3, fun() -> s("<<~p:~p>>", [r(1000), r(75)]) end},
            {1, fun() -> s("<<~s/binary, ~p:~p>>", [["(", bin(), ")"], r(7), r(7)]) end}]).

list(D) ->
    N = pick([0, 1, 1, 2, 2, 3, 4, 6]),
    choose([{5, fun() -> ["[", commas(times(N, fun() -> term(D - 1) end)), "]"] end},
            {1, fun() -> ["[", commas(times(max(1, N), fun() -> term(D - 1) end)), " | ", term(0), "]"] end},
            {1, fun() -> s("lists:seq(~p, ~p)", [r(3), pick([3, 10, 33, 100])]) end},
            {1, fun() -> ["\"", chars(), "\""] end},
            {2, fun() -> ["[", commas(times(N, fun() -> ["{", atom_or_int(), ", ", term(0), "}"] end)), "]"] end}]).

atom_or_int() -> pick([atom(), small()]).

tuple(D) -> ["{", commas(times(pick([0, 1, 2, 2, 3, 3, 5]), fun() -> term(D - 1) end)), "}"].

%% The keys of a large map are in the order of their hashes, and that of an atom is its index.
map(D) ->
    choose([{4, fun() -> ["#{", commas(times(r(5) - 1, fun() -> [key(), " => ", term(D - 1)] end)), "}"] end},
            {1, fun() -> s("maps:from_list([{I, ~s} || I <- lists:seq(1, ~p)])", [pick(["I", "{I}", "k1", "I * 1.0"]), pick([5, 31, 32, 33, 34, 60])]) end}]).

key() ->
    choose([{4, fun small/0}, {3, fun atom/0}, {1, fun() -> pick(["1.0", "2.0", "0.0", "-0.0"]) end},
            {2, fun() -> ["<<\"", pick(["a", "ab", "abc", "0123456789"]), "\">>"] end},
            {1, fun() -> ["{", small(), ", ", pick([atom(), small()]), "}"] end},
            {1, fun() -> pick(["(1 bsl 70)", "-(1 bsl 60)", "[]", "{}", "[1, 2]", "#{k1 => 1}", "\"ab\""]) end}]).

func(0) -> pick(["fun() -> k1 end", "fun() -> error(boom) end", "fun erlang:node/0"]);
func(1) -> pick(["fun(X) -> X end", "fun(X) -> {X, X} end", "fun is_integer/1", "fun(X) -> X > 1 end",
                 "fun(_) -> true end", "fun(_) -> throw(k2) end", "fun(X) -> X + 1 end", "fun erlang:abs/1",
                 "fun(X) when X < 3 -> k3 end", "fun(_) -> [] end"]);
func(2) -> pick(["fun(A, B) -> A + B end", "fun(A, B) -> [A | B] end", "fun(A, B) -> A =< B end", "fun(_, B) -> B end",
                 "fun(A, B) -> {A, B} end", "fun erlang:max/2", "fun(A, _) -> A end", "fun(_, _) -> error(k4) end"]);
func(3) -> pick(["fun(K, _, A) -> [K | A] end", "fun(_, X, Y) -> {X, Y} end", "fun(_, X, _) -> X end", "fun(_, _, _) -> exit(k5) end"]).
