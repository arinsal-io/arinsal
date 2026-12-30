%% `load_nif` over functions that another process is scheduled out in. The process completes the
%% Erlang function it was called in; a call after the load runs the native one.
-module(nif_replaced_body).
-export([run/1, run/2]).
run(Path) -> [run(Path, Case) || Case <- [at_entry, in_call, in_receive]].

run(Path, Case) ->
    {module, nif_replaced_body_target} = code:load_file(nif_replaced_body_target),
    Main = self(),
    P = spawn(fun() -> enter(Main, Case, 0) end),
    ok = stop(P, Case),
    ok = nif_replaced_body_target:load(Path),
    receive after 100 -> ok end,
    New = nif_replaced_body_target:Case(2),
    P ! go,
    true = erlang:resume_process(P),
    Old = receive {P, R} -> R after 5000 -> no_result end,
    exit(P, kill),
    _ = code:purge(nif_replaced_body_target), true = code:delete(nif_replaced_body_target), _ = code:purge(nif_replaced_body_target),
    {Case, New, Old}.

%% Calls the function at every distance from the end of a time slice.
enter(Main, at_entry, N) ->
    _ = erlang:bump_reductions(4000 - N rem 64),
    case nif_replaced_body_target:at_entry(1) of
        {erl, 1} -> receive go -> Main ! {self(), {erl, 1}} after 0 -> enter(Main, at_entry, N + 1) end;
        Other -> Main ! {self(), Other}
    end;
enter(Main, Case, _) -> Main ! {self(), nif_replaced_body_target:Case(1)}.

%% Suspends the process while it is scheduled out at the place the case names.
stop(P, Case) ->
    true = erlang:suspend_process(P),
    F = case Case of in_call -> slow; _ -> Case end,
    case erlang:process_info(P, current_function) of
        {current_function, {nif_replaced_body_target, F, 1}} -> ok;
        _ -> true = erlang:resume_process(P), erlang:yield(), stop(P, Case)
    end.
