%% Exceptions raised from depth, nested try and catch, erlang:raise/3, and the content and
%% order of stack traces.
-module(t2_exc).
-export([depth/0, nested/0, raise/0, loop/0]).
-compile(nowarn_deprecated_catch).

classes() -> [throw, error, exit].

%% A body recursion `N` deep whose bottom raises: `Expr` raises (the `exit` after it is never
%% reached, so no path returns from the bottom, the shape whose region the install rule admits).
%% `?CONS` builds a list on the way back (a cons loop: the region elides the frames of its
%% descent), `?SUM` adds on the way back.
-define(CONS(Name, Expr),
        Name(0, R) -> _ = Expr, exit(unreachable);
        Name(N, R) -> V = Name(N - 1, R), [Name | V]).
-define(SUM(Name, Expr),
        Name(0, R) -> _ = Expr, exit(unreachable);
        Name(N, R) -> 1 + Name(N - 1, R)).

?CONS(a_throw, throw(R)).
?SUM(b_throw, throw(R)).
?CONS(a_error, error(R)).
?SUM(b_error, error(R)).
?CONS(a_exit, exit(R)).
?SUM(b_exit, exit(R)).
?CONS(a_badmatch, begin ok = R end).
?SUM(b_badmatch, begin ok = R end).
?CONS(a_case_clause, case R of ok -> ok end).
?SUM(b_case_clause, case R of ok -> ok end).
?CONS(a_if_clause, if R =:= ok -> ok end).
?SUM(b_if_clause, if R =:= ok -> ok end).
?CONS(a_badarg, atom_to_list(R)).
?SUM(b_badarg, atom_to_list(R)).
?CONS(a_badarith, R + 1).
?SUM(b_badarith, R + 1).
?CONS(a_undef, ?MODULE:no_such(R)).
?SUM(b_undef, ?MODULE:no_such(R)).
?CONS(a_badfun, R()).
?SUM(b_badfun, R()).
?CONS(a_badarity, (fun(X) -> X end)(R, R)).
?SUM(b_badarity, (fun(X) -> X end)(R, R)).
?CONS(a_badkey, maps:get(R, #{})).
?SUM(b_badkey, maps:get(R, #{})).
?CONS(a_badmap, R#{a => 1}).
?SUM(b_badmap, R#{a => 1}).
?CONS(a_try_clause, try R of ok -> ok catch _:_ -> no end).
?SUM(b_try_clause, try R of ok -> ok catch _:_ -> no end).
?CONS(a_function_clause, only_ok(R)).
?SUM(b_function_clause, only_ok(R)).

%% The chains of each kind of exception.
a(N, throw, R) -> a_throw(N, R);
a(N, error, R) -> a_error(N, R);
a(N, exit, R) -> a_exit(N, R);
a(N, badmatch, R) -> a_badmatch(N, R);
a(N, case_clause, R) -> a_case_clause(N, R);
a(N, if_clause, R) -> a_if_clause(N, R);
a(N, badarg, R) -> a_badarg(N, R);
a(N, badarith, R) -> a_badarith(N, R);
a(N, undef, R) -> a_undef(N, R);
a(N, badfun, R) -> a_badfun(N, R);
a(N, badarity, R) -> a_badarity(N, R);
a(N, badkey, R) -> a_badkey(N, R);
a(N, badmap, R) -> a_badmap(N, R);
a(N, try_clause, R) -> a_try_clause(N, R);
a(N, function_clause, R) -> a_function_clause(N, R).

b(N, throw, R) -> b_throw(N, R);
b(N, error, R) -> b_error(N, R);
b(N, exit, R) -> b_exit(N, R);
b(N, badmatch, R) -> b_badmatch(N, R);
b(N, case_clause, R) -> b_case_clause(N, R);
b(N, if_clause, R) -> b_if_clause(N, R);
b(N, badarg, R) -> b_badarg(N, R);
b(N, badarith, R) -> b_badarith(N, R);
b(N, undef, R) -> b_undef(N, R);
b(N, badfun, R) -> b_badfun(N, R);
b(N, badarity, R) -> b_badarity(N, R);
b(N, badkey, R) -> b_badkey(N, R);
b(N, badmap, R) -> b_badmap(N, R);
b(N, try_clause, R) -> b_try_clause(N, R);
b(N, function_clause, R) -> b_function_clause(N, R).

only_ok(ok) -> ok.

depth() ->
    Kinds = classes() ++ [badmatch, case_clause, if_clause, badarg, badarith, undef, badfun,
                          badarity, badkey, badmap, try_clause, function_clause],
    [{K, N, catch_one(fun() -> a(N, K, opaque(reason)) end),
      catch_one(fun() -> b(N, K, opaque(reason)) end)}
     || K <- Kinds, N <- [1, 10, 1000]].

opaque(X) -> persistent_term:get({?MODULE, none}, X).

catch_one(F) ->
    try F() of
        V -> {ok, V}
    catch
        C:R:S -> {C, R, frames(S)}
    end.

%% Line and error_info are part of the trace; generated fun names differ only by compilation,
%% which is shared by both runtimes.
frames(S) ->
    [{M, F, A, [I || I <- Info, element(1, I) =:= line orelse element(1, I) =:= error_info]}
     || {M, F, A, Info} <- S, M =:= ?MODULE orelse M =:= erlang orelse M =:= maps].

nested() ->
    [n1(C, D) || C <- classes(), D <- [1, 10, 1000]].

n1(C, D) ->
    Log0 = [],
    try
        try
            try
                a(D, C, inner)
            catch
                throw:inner -> n2([caught_throw | Log0], error, D);
                error:inner:S1 -> n2([{caught_error, hd(frames(S1))} | Log0], exit, D)
            after
                put(after1, C)
            end
        catch
            exit:inner -> {caught_exit, erase(after1), catch a(D, C, again)}
        end
    of
        V -> {value, strip(V)}
    catch
        Class:Reason:St -> {outer, Class, Reason, frames(St), erase(after1)}
    end.

n2(Log, Next, D) ->
    Old = (catch a(D, Next, second)),
    {Log, Next, strip(Old)}.

%% The 'EXIT' tuple of a catch expression carries a stack trace.
strip({'EXIT', {R, S}}) when is_list(S) -> {'EXIT', {R, frames(S)}};
strip({A, B, C}) -> {A, B, strip(C)};
strip(V) -> V.

raise() ->
    Custom = [{m, f, [1, 2], [{file, "x.erl"}, {line, 7}]}, {m, g, 0, []}],
    [catch_raw(fun() -> erlang:raise(C, {r, C}, Custom) end) || C <- classes()]
        ++ [catch_one(fun() -> reraise(C, D) end) || C <- classes(), D <- [1, 10, 1000]]
        ++ [catch_one(fun() -> swap_class(C, 5) end) || C <- classes()]
        ++ [catch_one(fun() -> badraise(opaque(B)) end) || B <- [1, bad_class]]
        ++ [{build, catch_one(fun() -> build_then_call(100) end)}].

catch_raw(F) ->
    try F() catch C:R:S -> {C, R, S} end.

reraise(C, D) ->
    try a(D, C, re)
    catch Class:Reason:Stack -> erlang:raise(Class, Reason, Stack)
    end.

swap_class(C, D) ->
    try a(D, C, swapped)
    catch _:Reason:Stack -> erlang:raise(next(C), Reason, Stack)
    end.

next(throw) -> error;
next(error) -> exit;
next(exit) -> throw.

badraise(Class) ->
    R = erlang:raise(Class, x, []),
    {returned, R}.

%% The saved trace must not change when more calls and exceptions happen before it is read.
build_then_call(D) ->
    try a(D, error, first)
    catch error:first:S ->
        _ = (catch a(D, error, second)),
        _ = body(1000),
        erlang:raise(error, first, S)
    end.

body(0) -> 0;
body(N) -> 1 + body(N - 1).

%% Exceptions thrown and caught inside a long loop, with stack traces built each round.
loop() ->
    loop(20000, 0, []).

loop(0, Acc, Last) -> {Acc, Last};
loop(N, Acc, _) ->
    K = case N rem 3 of 0 -> throw; 1 -> error; 2 -> exit end,
    try a(N rem 12, K, N)
    catch
        throw:V -> loop(N - 1, Acc + V, throw);
        error:V:S -> loop(N - 1, Acc + V + length(S), frames(S));
        exit:V -> loop(N - 1, Acc - V, exit)
    end.
