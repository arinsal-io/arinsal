%% Changes the code of a module that processes run on every scheduler, by each operation that
%% stores into running code: breakpoints (call_count, call_time, call_memory, local trace), line
%% breakpoints, native functions, optimised functions (tier 2, nothing on erl) and reloads.
%% Every value a worker sees is checked, and every result a changer sees is returned.
-module(code_changes).
-export([run/2, lines/1, halting/2]).

-define(T, code_changes_target).

%% Version `Vsn` of the target. `nif/1` and `dirty/1` are the functions the library replaces.
src(Vsn, Attributes) ->
    "-module(code_changes_target).\n" ++ Attributes ++
    "-export([vsn/0, load/1, nif/1, dirty/1, loop/2, calls/1, leaf/1, quiet/2]).\n"
    "-nifs([nif/1, dirty/1]).\n"
    "vsn() -> " ++ integer_to_list(Vsn) ++ ".\n"
    "load(Path) -> erlang:load_nif(Path, 0).\n"
    "nif(X) -> {erl, X}.\n"
    "dirty(X) -> {erl, X}.\n"
    "loop(0, Acc) -> Acc;\n"
    "loop(N, Acc) when is_integer(N), N > 0 -> loop(N - 1, Acc + N).\n"
    "quiet(0, Acc) -> Acc;\n"
    "quiet(N, Acc) when is_integer(N), N > 0 -> quiet(N - 1, Acc + N).\n"
    "calls(0) -> 0;\n"
    "calls(N) ->\n"
    "    X = leaf(N),\n"
    "    X + calls(N - 1).\n"
    "leaf(X) -> X + 1.\n".

beam(Vsn, Attributes, Options) ->
    {ok, Toks, _} = erl_scan:string(src(Vsn, Attributes)),
    {ok, ?T, Beam} = compile:forms(forms(Toks, [], []), Options),
    Beam.

forms([{dot, _} = Dot | Rest], Cur, Acc) ->
    {ok, Form} = erl_parse:parse_form(lists:reverse([Dot | Cur])),
    forms(Rest, [], [Form | Acc]);
forms([Tok | Rest], Cur, Acc) ->
    forms(Rest, [Tok | Cur], Acc);
forms([], [], Acc) ->
    lists:reverse(Acc).

load(Beam) ->
    {module, ?T} = code:load_binary(?T, "code_changes_target.erl", Beam),
    ok.

%% ---- Workers ----

%% One that never sleeps per scheduler, one that sleeps between its rounds per scheduler (its
%% scheduler may sleep while the code changes), and two inside dirty native functions.
workers() ->
    N = erlang:system_info(schedulers),
    Loops = [fun busy/0 || _ <- lists:seq(1, N)] ++ [fun sleepy/0 || _ <- lists:seq(1, N)]
        ++ [fun dirty/0, fun dirty/0],
    [spawn_monitor(fun() -> worker(F, 0) end) || F <- Loops].

worker(F, Rounds) ->
    F(),
    receive
        {stop, From} -> From ! {self(), Rounds + 1}
    after 0 ->
        worker(F, Rounds + 1)
    end.

busy() ->
    20100 = ?T:loop(200, 0),
    1325 = ?T:calls(50),
    8 = ?T:leaf(7),
    native(?T:nif(self())).

sleepy() ->
    receive after 1 -> busy() end.

dirty() ->
    native(?T:dirty(self())).

native({nif, X}) when X =:= self() -> ok;
native({erl, X}) when X =:= self() -> ok.

%% Every worker did rounds and none failed.
stop(Workers) ->
    [begin
         Pid ! {stop, self()},
         receive
             {Pid, Rounds} when Rounds > 0 -> erlang:demonitor(Ref, [flush]), ok;
             {'DOWN', Ref, process, Pid, Reason} -> {worker, Reason}
         end
     end || {Pid, Ref} <- Workers].

%% ---- Changes ----

change(call_count, _) ->
    M = erlang:trace_pattern({?T, '_', '_'}, true, [local, call_count]),
    5050 = ?T:quiet(100, 0),
    Count = erlang:trace_info({?T, quiet, 2}, call_count),
    {M, Count, erlang:trace_pattern({?T, '_', '_'}, false, [local, call_count])};
change(Kind, _) when Kind =:= call_time; Kind =:= call_memory ->
    1 = erlang:trace(self(), true, [call, silent]),
    M = erlang:trace_pattern({?T, '_', '_'}, true, [local, Kind]),
    5050 = ?T:quiet(100, 0),
    {Kind, [{Self, Count, _}]} = case erlang:trace_info({?T, quiet, 2}, Kind) of
                                     {Kind, [{Self0, Count0, _, _}]} -> {Kind, [{Self0, Count0, 0}]};
                                     Other -> Other
                                 end,
    Off = erlang:trace_pattern({?T, '_', '_'}, false, [local, Kind]),
    1 = erlang:trace(self(), false, [call, silent]),
    {M, Self =:= self(), Count, Off};
change(trace, _) ->
    Tracer = self(),
    {Pid, Ref} = spawn_monitor(fun() ->
                                       receive go -> ok end,
                                       5050 = ?T:quiet(100, 0),
                                       1325 = ?T:calls(50)
                               end),
    1 = erlang:trace(Pid, true, [call, {tracer, Tracer}]),
    M = erlang:trace_pattern({?T, '_', '_'}, [{'_', [], [{return_trace}]}], [local]),
    Pid ! go,
    receive {'DOWN', Ref, process, Pid, normal} -> ok end,
    D = erlang:trace_delivered(Pid),
    receive {trace_delivered, Pid, D} -> ok end,
    {M, traced(Pid, 0, 0), erlang:trace_pattern({?T, '_', '_'}, false, [local])};
change(library, _) ->
    %% Functions of a module of OTP that every process may be running.
    M = erlang:trace_pattern({lists, '_', '_'}, true, [local, call_count]),
    55 = lists:foldl(fun(X, A) -> X + A end, 0, lists:seq(1, 10)),
    M = erlang:trace_pattern({lists, '_', '_'}, false, [local, call_count]),
    ok;
change(link, _) ->
    ok = request([{loop, 2}, {quiet, 2}, {calls, 1}]),
    ok = tier2_sync:idle(),
    5050 = ?T:quiet(100, 0);
change({reload, Beams, _}, Round) ->
    ok = load(element(Round rem 2 + 1, Beams)),
    ok = soft_purge(),
    ?T:vsn();
change({nif, Beams, Path}, Round) ->
    Vsn = change({reload, Beams, Path}, Round),
    ok = ?T:load(Path),
    {Vsn, native(?T:nif(self())), native(?T:dirty(self()))};
change(schedulers, _) ->
    blocked = erlang:system_flag(multi_scheduling, block),
    {count, _} = {count, erlang:trace_pattern({?T, leaf, 1}, true, [local, call_count])},
    8 = ?T:leaf(7),
    1 = erlang:trace_pattern({?T, leaf, 1}, false, [local, call_count]),
    enabled = erlang:system_flag(multi_scheduling, unblock),
    ok.

traced(Pid, Calls, Returns) ->
    receive
        {trace, Pid, call, {?T, _, _}} -> traced(Pid, Calls + 1, Returns);
        {trace, Pid, return_from, {?T, _, _}, _} -> traced(Pid, Calls, Returns + 1)
    after 0 ->
        {Calls, Returns}
    end.

request(Functions) ->
    case tier2_sync:runtime() of
        tier2 ->
            [erts_debug:get_internal_state({tier2_install, ?T, F, A}) || {F, A} <- Functions],
            ok;
        erts ->
            ok
    end.

%% No worker may be killed: the old code goes when none runs it any more.
soft_purge() ->
    case code:soft_purge(?T) of
        true -> ok;
        false -> receive after 1 -> soft_purge() end
    end.

%% `Rounds` rounds of all kinds under load. The workers' results and the changes'.
run(Rounds, Path) ->
    _ = tier2_sync:runtime(),
    Beams = {beam(1, "", []), beam(2, "", [])},
    ok = load(element(1, Beams)),
    Workers = workers(),
    Kinds = [link, call_count, link, call_time, link, call_memory, trace, {nif, Beams, Path},
             call_count, library, {reload, Beams, Path}, schedulers],
    Changes = [[change(Kind, Round) || Kind <- Kinds] || Round <- lists:seq(1, Rounds)],
    {lists:usort(stop(Workers)), lists:usort(Changes)}.

%% ---- Line breakpoints (`+D`) ----

%% Sets and clears the breakpoint of every line of the target while the workers run through
%% them: each hit stops its process until the debugger, this process, resumes it.
lines(Rounds) ->
    ok = erl_debugger:toggle_instrumentations(#{line_breakpoint => true}),
    Beam = beam(1, "", [beam_debug_info]),
    ok = load(Beam),
    {ok, Session} = erl_debugger:register(self()),
    {ok, All} = erl_debugger:breakpoints(?T),
    Lines = lists:usort([Line || F := Of <- All, F =:= {leaf, 1} orelse F =:= {loop, 2},
                                 Line := _ <- Of]),
    Workers = workers(),
    Hits = lists:sum([toggle(Session, Line) || _ <- lists:seq(1, Rounds), Line <- Lines]),
    true = Hits > 0,
    ok = resume(Session, 10),
    {Lines, lists:usort(stop(Workers))}.

toggle(Session, Line) ->
    ok = erl_debugger:breakpoint(?T, Line, true),
    Hits = hits(Session, 5, 0),
    ok = erl_debugger:breakpoint(?T, Line, false),
    Hits.

hits(_, 0, Hits) ->
    Hits;
hits(Session, Left, Hits) ->
    receive
        {debugger_event, Session, {breakpoint, _, {?T, _, _}, _, Resume}} ->
            ok = Resume(),
            hits(Session, Left - 1, Hits + 1)
    after 1000 ->
        Hits
    end.

resume(Session, After) ->
    receive
        {debugger_event, Session, {breakpoint, _, _, _, Resume}} ->
            ok = Resume(),
            resume(Session, After)
    after After ->
        ok
    end.

%% ---- A node that ends ----

%% Halts the node while two processes change code.
halting(Path, Ms) ->
    _ = tier2_sync:runtime(),
    Beams = {beam(1, "", []), beam(2, "", [])},
    ok = load(element(1, Beams)),
    _ = workers(),
    _ = spawn_link(fun() -> forever([call_count, {nif, Beams, Path}], 1) end),
    _ = spawn_link(fun() -> forever([library], 1) end),
    receive after Ms -> halt(0) end.

forever(Kinds, Round) ->
    _ = [change(Kind, Round) || Kind <- Kinds],
    forever(Kinds, Round + 1).
