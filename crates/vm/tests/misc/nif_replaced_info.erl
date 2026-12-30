%% What the node tells about a module whose functions `load_nif` replaces: `process_info` of
%% the processes that wait in them, the call trace of the first calls, and the coverage.
-module(nif_replaced_info).
-export([run/1]).

-define(T, nif_replaced_info_target).

run(Library) ->
    {module, ?T} = code:ensure_loaded(?T),
    Main = self(),
    Waiting = [spawn(fun() -> Main ! {done, self(), ?T:F(Main)} end) || F <- [outer, calls_out]],
    [receive {waiting, Pid} -> ok end || Pid <- Waiting],
    Before = [calls(), infos(Waiting), coverage()],
    Traced = trace_pattern(),
    ok = ?T:load(Library),
    After = [infos(Waiting), calls(), traced_calls(), coverage()],
    %% erl 29.1.1 resumes these processes inside the native code (docs/runtime/code-changes.md).
    [exit(Pid, kill) || Pid <- Waiting],
    {Before, Traced, After}.

infos(Pids) ->
    [process_info(Pid, [current_function, current_location, current_stacktrace, status])
     || Pid <- Pids].

calls() ->
    [try ?T:F(Arg) catch Class:Reason:Stack -> {Class, Reason, hd(Stack)} end
     || {F, Arg} <- [{raises, 1}, {raises_term, 2}, {id, 3}, {plain, 4}]].

trace_pattern() ->
    erlang:trace_pattern({?T, '_', '_'}, [{'_', [], [{exception_trace}]}], [local]).

traced_calls() ->
    Main = self(),
    Tracer = spawn(fun() -> tracer(Main, []) end),
    {Tracee, Monitor} = spawn_monitor(fun() -> receive go -> exit(calls()) end end),
    1 = erlang:trace(Tracee, true, [call, {tracer, Tracer}]),
    Tracee ! go,
    Results = receive {'DOWN', Monitor, _, _, Reason} -> Reason end,
    Ref = erlang:trace_delivered(Tracee),
    receive {trace_delivered, Tracee, Ref} -> ok end,
    Tracer ! stop,
    {Results, receive {traces, Traces} -> Traces end}.

tracer(Main, Acc) ->
    receive
        stop -> Main ! {traces, lists:reverse(Acc)};
        Trace -> tracer(Main, [setelement(2, Trace, tracee) | Acc])
    end.

coverage() ->
    [try code:get_coverage(Level, ?T) catch error:Reason -> Reason end
     || Level <- [function, line]].
