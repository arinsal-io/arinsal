%% Versions of a module, loaded, called, deleted and purged while processes run them, hold their
%% funs and have their literals. The steps are those of fuzz_procs.
-module(fuzz_code).
-export([program/2, support/0]).
-import(fuzz_gen, [r/1, pick/1, chance/1, choose/1, commas/1, s/2]).

program(_Seed, Name) ->
    Actors = ["fz1", "fz2"],
    put(funs, []),
    Steps = [["V0 = load(1)"] | [step(["V", integer_to_list(I)]) || I <- lists:seq(1, 5 + r(12))]],
    N = length(Steps) - 1,
    Main = ["main() ->\n    start([", commas(Actors), "]),\n    ",
            fuzz_gen:lines(Steps ++ ["End = finish()", "clean()",
                                     ["[", commas([["V", integer_to_list(I)] || I <- lists:seq(0, N)] ++ ["End"]), "]"]]), ".\n"],
    {fuzz_gen:module(Name, ["main"], [Main], [support(), fuzz_procs:support()]),
     #{trace => full, stages => [cold, installed, traced]}}.

actor() -> pick(["fz1", "fz2"]).
version() -> integer_to_list(r(3)).

%% In the main process, or in an actor.
step(V) ->
    choose([{8, fun() -> [V, " = load(", version(), ")"] end},
            {5, fun() -> [V, " = [t(fun() -> ", manage(), " end) | settle()]"] end},
            {5, fun() -> E = [V, " = do(", actor(), ", fun() -> ", keep(), " end)"], put(funs, [V | get(funs)]), E end},
            {8, fun() -> [V, " = do(", actor(), ", fun() -> ", use(), " end)"] end},
            {5, fun() -> [V, " = enter(", actor(), ", fun() -> fz_code:hold(fun actor/0) end)"] end},
            {3, fun() -> [V, " = leave(", actor(), ")"] end}]).

manage() ->
    pick(["code:purge(fz_code)", "code:soft_purge(fz_code)", "code:soft_purge(fz_code)", "code:delete(fz_code)", "erlang:purge_module(fz_code)",
          "erlang:delete_module(fz_code)", "erlang:check_old_code(fz_code)", "erlang:module_loaded(fz_code)",
          "erlang:function_exported(fz_code, f, 1)", "fz_code:v()", "code:is_loaded(fz_code)", "fz_code:module_info(exports)",
          "fz_code:module_info(md5)", "erlang:get_module_info(fz_code, attributes)", "fz_code:none()", "code:load_binary(fz_code, \"x\", <<\"FOR1\">>)",
          "erlang:check_process_code(self(), fz_code)", "code:module_md5(<<1>>)"]).

%% Values that lead into the module.
keep() -> pick(["put(k, fz_code:f(k1))", "put(k, fun fz_code:v/0)", "put(k, fz_code:lit())", "p(fz1) ! fz_code:lit()", "p(fz2) ! fz_code:f(k2)",
                "put(k, [fz_code:lit() | fz_code:lit()])", "put(l, fz_code:f(k3))", "put(l, binary:part(element(3, fz_code:lit()), 3, 80))"]).

use() -> pick(["fz_code:v()", "(get(k))()", "(get(k))(1)", "(get(l))(2)", "get(k)", "get(l)", "erase(k)", "q()", "fz_code:lit()", "erlang:garbage_collect()",
               "erlang:check_process_code(self(), fz_code)", "erlang:check_process_code(p(fz1), fz_code)", "erlang:fun_info(get(k), env)",
               "erlang:fun_info(get(l), module)", "fz_code:raise(k1)", "fz_code:hold(fun() -> k5 end)", "receive F when is_function(F) -> F(3) after 0 -> none end",
               "fz_code:f(1) =:= get(k)", "fz_code:f(k1) == get(k)", "term_to_binary(get(k)) =:= term_to_binary(fz_code:f(k1))"]).

%% The versions differ in their values and in the size of their functions.
support() ->
"load(V) ->
    X = integer_to_list(V),
    Text = [\"-module(fz_code).\", \"-export([v/0, lit/0, f/1, hold/1, raise/1]).\", \"-vsn(\" ++ X ++ \").\", \"v() -> \" ++ X ++ \".\",
            \"lit() -> {lit, [\" ++ X ++ \", {a, 1.5}], <<\\\"\" ++ lists:duplicate(100, $a + V) ++ \"\\\">>, #{k1 => \" ++ X ++ \"}}.\",
            \"f(X) -> fun(Y) -> {\" ++ X ++ \", X, Y} end.\", \"hold(F) -> X = F(), {\" ++ X ++ \", held, X, lit()}.\", \"raise(X) -> \" ++ lists:append(lists:duplicate(V, \"id(X), \")) ++ \"error({\" ++ X ++ \", X}).\",
            \"id(X) -> X.\"],
    Forms = [begin {ok, Ts, _} = erl_scan:string(L), {ok, F} = erl_parse:parse_form(Ts), F end || L <- Text],
    {ok, _, Beam} = compile:forms(Forms, [binary]),
    R = t(fun() -> code:load_binary(fz_code, \"fz_code.beam\", Beam) end),
    [R | settle()].

clean() -> code:purge(fz_code), code:delete(fz_code), code:purge(fz_code).

".
