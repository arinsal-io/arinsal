%% `Mod:Fun(...)` and `apply/3` whose module and function are known only at run time: the first
%% call of an export on a thread, the calls after it, exports that share a place in the
%% thread's memory, and exports whose code, trace pattern or existence changes between calls.
-module(dynamic_apply).
-export([run/1, tail/3, tail/4]).
%% Calls that no loaded module has.
-export(['$handle_undefined_function'/2]).

'$handle_undefined_function'(F, Args) -> {undefined_function, F, Args}.

run(Case) ->
    Self = self(),
    {Pid, Ref} = spawn_monitor(fun() -> Self ! {self(), result(Case)} end),
    receive
        {Pid, Result} -> demonitor(Ref, [flush]), Result;
        {'DOWN', Ref, process, Pid, Reason} -> {down, Reason}
    after 60000 -> timeout
    end.

result(many) -> many();
result(reload) -> reload();
result(traced) -> traced();
result(exceptions) -> exceptions();
result(bad_terms) -> bad_terms().

tail(M, F, A) -> apply(M, F, A).
tail(M, F, X, fixed) -> M:F(X).

%% The same work in a process on every scheduler, twice in a row on each.
everywhere(Fun) ->
    Self = self(),
    Pids = [spawn_opt(fun() -> Self ! {self(), Fun(), Fun()} end, [link, {scheduler, N}])
            || N <- lists:seq(1, erlang:system_info(schedulers_online))],
    lists:usort([receive {P, A, B} -> {A, B} end || P <- Pids]).

%% More exports than a thread remembers, in rounds, with the arities of one name between them.
many() ->
    Names = [list_to_atom("dynamic_apply_" ++ integer_to_list(I)) || I <- lists:seq(1, 5000)],
    M = dynamic_apply,
    Right = fun() ->
        [] =:= [F || F <- Names,
                {undefined_function, F, [1]} =/= M:F(1)
                orelse {undefined_function, F, []} =/= M:F()
                orelse {undefined_function, F, [1, 2]} =/= apply(M, F, [1, 2])
                orelse {undefined_function, F, [2]} =/= M:F(2)]
    end,
    everywhere(Right).

calls() ->
    M = dynamic_apply_target,
    [try Fun() catch Class:Reason:Stack -> {Class, Reason, setelement(4, hd(Stack), [])} end
     || Fun <- [fun() -> M:value() end, fun() -> apply(M, value, []) end,
                fun() -> M:value(1) end, fun() -> tail(M, value, [2]) end,
                fun() -> tail(M, value, 3, fixed) end,
                fun() -> M:only_two() end, fun() -> M:nowhere(4) end]].

load(Beam) ->
    {module, dynamic_apply_target} = erlang:load_module(dynamic_apply_target, Beam),
    ok.

reload() ->
    M = dynamic_apply_target,
    Before = everywhere(fun calls/0),
    ok = load(?V1),
    One = everywhere(fun calls/0),
    ok = load(?V2),
    Two = everywhere(fun calls/0),
    true = erts_code_purger:purge(M) =/= error,
    Purged = everywhere(fun calls/0),
    true = erlang:delete_module(M),
    Deleted = everywhere(fun calls/0),
    _ = erts_code_purger:purge(M),
    Gone = everywhere(fun calls/0),
    ok = load(?V1),
    Again = everywhere(fun calls/0),
    true = erlang:delete_module(M),
    _ = erts_code_purger:purge(M),
    [{before, Before}, {one, One}, {two, Two}, {purged, Purged}, {deleted, Deleted},
     {gone, Gone}, {again, Again}].

flush(Acc) ->
    receive Msg -> flush([Msg | Acc]) after 100 -> lists:reverse(Acc) end.

%% A call pattern on an export a thread has already called, and its removal.
traced() ->
    ok = load(?V1),
    M = dynamic_apply_target,
    Self = self(),
    Traced = fun(Flags, Pattern) ->
        Tracee = spawn_link(fun() -> receive go -> ok end, Self ! {self(), calls(), calls()} end),
        1 = erlang:trace(Tracee, true, [call]),
        Set = [erlang:trace_pattern(MFA, Pattern, Flags)
               || MFA <- [{M, value, 0}, {M, value, 1}, {M, nowhere, 1}]],
        Tracee ! go,
        R = receive {Tracee, A, B} -> {A, B} end,
        {Set, R, [case E of
            {trace, Tracee, call, MFArgs} -> {call, MFArgs};
            {trace, Tracee, return_from, MFArity, V} -> {return_from, MFArity, V};
            _ -> other
         end || E <- flush([])]}
    end,
    Plain = calls(),
    Rs = [Traced(Flags, P) || Flags <- [[global], [local]],
          P <- [true, [{'_', [], [{return_trace}]}], false]],
    After = calls(),
    true = erlang:delete_module(M),
    _ = erts_code_purger:purge(M),
    {Plain, Rs, After}.

%% The BIFs whose tail call adjusts the stack for the exception, first and later calls.
exceptions() ->
    E = erlang,
    Try = fun(Fun) ->
        try Fun() of V -> {ok, V}
        catch Class:Reason:Stack ->
            {Class, Reason, [{M, F, A} || {M, F, A, _} <- Stack,
                             M =:= dynamic_apply orelse M =:= erlang]}
        end
    end,
    Case = fun() ->
        [Try(Fun) || Fun <- [
            fun() -> tail(E, error, [a]) end, fun() -> tail(E, error, a, fixed) end,
            fun() -> tail(E, error, [a, [b]]) end, fun() -> tail(E, error, [a, [b], []]) end,
            fun() -> tail(E, exit, [a]) end, fun() -> tail(E, exit, a, fixed) end,
            fun() -> tail(E, throw, [a]) end, fun() -> tail(E, throw, a, fixed) end,
            fun() -> {no_tail, E:error(a)} end, fun() -> {no_tail, E:exit(a)} end,
            fun() -> {no_tail, E:throw(a)} end, fun() -> {no_tail, apply(E, throw, [a])} end,
            fun() -> tail(E, atom_to_list, 1, fixed) end, fun() -> tail(E, hd, [[]]) end,
            fun() -> tail(E, atom_to_list, a, fixed) end,
            fun() -> tail(E, apply, [E, apply, [E, abs, [-1]]]) end,
            fun() -> E:apply(E, apply, [E, throw, [a]]) end,
            fun() -> E:apply(E, abs, [-2]) end, fun() -> E:apply(E, abs, -2) end]]
    end,
    everywhere(Case).

%% Terms that are no module and no function, and argument lists that are none.
bad_terms() ->
    Terms = [1, -1, 1.0, "s", <<"b">>, {dynamic_apply, x}, [], #{}, 1 bsl 70, self(), make_ref(),
             fun() -> ok end],
    Class = fun(Fun) -> try Fun() catch C:R -> {C, case R of undef -> R; badarg -> R;
                                                      _ -> element(1, R) end} end end,
    [[Class(fun() -> T:foo(1) end), Class(fun() -> erlang:T(1) end),
      Class(fun() -> tail(T, foo, [1]) end), Class(fun() -> tail(erlang, T, [1]) end),
      Class(fun() -> tail(T, foo, 1, fixed) end), Class(fun() -> tail(erlang, abs, T) end),
      Class(fun() -> tail(erlang, abs, [1 | T]) end)] || T <- Terms, _ <- [1, 2]].
