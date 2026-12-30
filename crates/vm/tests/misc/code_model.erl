%% One module that processes run on every scheduler, and one process that changes it at random:
%% loads new versions, purges old ones, loads its native library, and sets breakpoints on its
%% functions. A model says what each operation returns and what each function answers after it;
%% the first difference ends the run.
%%
%% `Seed` gives the operations. `Load` is `load` for workers on all schedulers and `alone` for
%% the changer by itself, which OTP 29.1.1 survives too: there the model is compared with erl.
-module(code_model).
-export([run/4, dump/3, wait/1]).

-define(T, code_model_target).
-define(LIMIT, 60000).

%% A version of the module, and whether its native functions are those of the library.
-record(version, {n, kind, nif = false}).
-record(state, {rng, path, current, old = none, parked = [], breaks = #{}, workers = [],
                killed = false, log = []}).

%% The atomics that tell a worker which answers are possible: the state of version `N` is `2 * N`
%% with its Erlang functions and `2 * N + 1` with the native ones, and states only grow.
-define(LOWEST, 1).
-define(HIGHEST, 2).

%% ---- The module ----

src(N, Kind) ->
    V = integer_to_list(N),
    "-module(code_model_target).\n"
    "-export([load/2, val/1, fn/1, qfn/1, dirty/1, quiet/1, loop/2, qloop/2, calls/1, park/2, pair/1]).\n" ++
    case Kind of
        plain ->
            "load(_, _) -> plain.\n";
        nifs ->
            "-nifs([fn/1, qfn/1, dirty/1]).\n"
            "load(Path, How) -> erlang:load_nif(Path, {" ++ V ++ ", How}).\n";
        on_load ->
            "-nifs([fn/1, qfn/1, dirty/1]).\n"
            "-on_load(init/0).\n"
            "init() -> load(persistent_term:get(code_model_path), ok).\n"
            "load(Path, How) -> erlang:load_nif(Path, {" ++ V ++ ", How}).\n"
    end ++
    %% The Erlang functions of a module whose library is loaded by -on_load are never seen.
    begin
        Erl = case Kind of on_load -> "never"; _ -> "erl" end,
        "fn(X) -> {" ++ V ++ ", " ++ Erl ++ ", X}.\n"
        "qfn(X) -> {" ++ V ++ ", " ++ Erl ++ ", X}.\n"
        "dirty(X) -> {" ++ V ++ ", " ++ Erl ++ ", X}.\n"
    end ++
    "val(X) -> {" ++ V ++ ", X + 1}.\n"
    "quiet(X) -> {" ++ V ++ ", X}.\n"
    "loop(0, Acc) -> {" ++ V ++ ", Acc};\n"
    "loop(I, Acc) -> loop(I - 1, Acc + 2).\n"
    "qloop(0, Acc) -> {" ++ V ++ ", Acc};\n"
    "qloop(I, Acc) -> qloop(I - 1, Acc + 2).\n"
    "calls(0) -> 0;\n"
    "calls(I) -> calls(I - 1) + 1.\n"
    %% Both calls are local: they stay in this version whatever is loaded meanwhile.
    "pair(X) -> A = fn(X), B = calls(20), {" ++ V ++ ", A, B}.\n"
    %% One that waits `here` is found in this version by its instruction pointer, one that waits
    %% `below` only by its return address.
    "park(P, How) -> P ! {self(), parked, " ++ V ++ "}, stay(P, How).\n"
    "stay(P, here) -> receive {P, What} -> told(P, here, What) end;\n"
    "stay(P, below) -> What = code_model:wait(P), told(P, below, What).\n"
    "told(P, How, What) ->\n"
    "    P ! {self(), What, " ++ V ++ ", fn(self()), calls(10)},\n"
    "    case What of go -> ok; ask -> stay(P, How) end.\n".

beam(N, Kind) ->
    {ok, Toks, _} = erl_scan:string(src(N, Kind)),
    {ok, ?T, Beam} = compile:forms(forms(Toks, [], []), []),
    Beam.

forms([{dot, _} = Dot | Rest], Cur, Acc) ->
    {ok, Form} = erl_parse:parse_form(lists:reverse([Dot | Cur])),
    forms(Rest, [], [Form | Acc]);
forms([Tok | Rest], Cur, Acc) ->
    forms(Rest, [Tok | Cur], Acc);
forms([], [], Acc) ->
    lists:reverse(Acc).

%% What `From` says next.
wait(From) -> receive {From, What} -> What end.

%% ---- The processes that run it ----

workers(alone) ->
    [];
workers(load) ->
    Kinds = [busy, sleepy] ++ [dirty || erlang:system_info(schedulers) > 1],
    [worker(Kind, I) || I <- lists:seq(1, erlang:system_info(schedulers)), Kind <- Kinds].

worker(Kind, I) ->
    Bounds = persistent_term:get(code_model_bounds),
    {Pid, Ref} = spawn_opt(fun() -> work(Kind, Bounds) end, [monitor, {scheduler, I}]),
    {Ref, Pid, Kind, I}.

work(Kind, Bounds) ->
    Lowest = atomics:get(Bounds, ?LOWEST),
    States = case Kind of
                 dirty ->
                     case ?T:dirty(self()) of
                         %% The upgrade callback stops the normal schedulers only (erl_nif.c,
                         %% erts_load_nif), so a dirty function can run while one that refuses
                         %% has the private data. OTP answers the same.
                         {-1, nif, X} when X =:= self() -> [];
                         Answer -> [answer(Answer)]
                     end;
                 _ -> erlang_functions() ++ [answer(?T:fn(self())), pair(?T:pair(self()))]
             end,
    Highest = atomics:get(Bounds, ?HIGHEST),
    [exit({impossible, Kind, Lowest, State, Highest})
     || {Low, High} = State <- States, High < Lowest orelse Low > Highest],
    Kind =:= sleepy andalso receive after 1 -> ok end,
    work(Kind, Bounds).

%% The states a value may come from, as the lowest and the highest one.
erlang_functions() ->
    {A, 8} = ?T:val(7),
    {B, 400} = ?T:loop(200, 0),
    50 = ?T:calls(50),
    [{2 * N, 2 * N + 1} || N <- [A, B]].

answer({N, erl, X}) when X =:= self() -> {2 * N, 2 * N};
answer({N, nif, X}) when X =:= self() -> {2 * N + 1, 2 * N + 1}.

pair({N, {N, _, _} = Answer, 20}) -> answer(Answer).

%% Workers die only of a purge, which kills what runs old code: `killed` once there was one.
check_workers(#state{workers = Workers, killed = Killed} = S) ->
    receive
        {'DOWN', Ref, process, Pid, Reason} ->
            case lists:keytake(Ref, 1, Workers) of
                {value, {Ref, Pid, Kind, I}, Rest} when Reason =:= killed, Killed ->
                    check_workers(S#state{workers = [worker(Kind, I) | Rest]});
                _ ->
                    fail(S, {died, Pid}, none, Reason)
            end
    after 0 ->
        S
    end.

%% ---- The model ----

run(Seed, Steps, Path, Load) ->
    S = steps(Steps, start(Seed, Path, Load)),
    {ok, lists:usort([element(1, Op) || Op <- S#state.log])}.

%% Changes the module until the node ends with a crash dump, some time after the start.
dump(Seed, Path, Load) ->
    S = start(Seed, Path, Load),
    {After, Rng} = rand:uniform_s(1500, S#state.rng),
    spawn_opt(fun() -> receive after After -> halt("the node ends while its code changes") end end,
              [{priority, high}]),
    steps(infinity, S#state{rng = Rng}).

start(Seed, Path, Load) ->
    _ = tier2_sync:runtime(),
    process_flag(trap_exit, true),
    persistent_term:put(code_model_path, Path),
    persistent_term:put(code_model_bounds, atomics:new(2, [])),
    First = #version{n = 1, kind = plain},
    {module, ?T} = erlang:load_module(?T, beam(1, plain)),
    bounds(First, First),
    #state{rng = rand:seed_s(exsss, Seed), path = Path, current = First, workers = workers(Load)}.

steps(0, S) ->
    [begin
         erlang:demonitor(Ref, [flush]),
         exit(Pid, kill)
     end || {Ref, Pid, _, _} <- S#state.workers],
    S;
steps(Left, S0) ->
    {Op, S1} = choose(S0),
    S2 = S1#state{log = [Op | S1#state.log]},
    S3 = check_workers(state(op(Op, S2))),
    steps(case Left of infinity -> infinity; _ -> Left - 1 end, S3).

choose(S) ->
    pick([{6, {load, plain}}, {8, {load, nifs}},
          {3, {code_load, plain}}, {3, {code_load, nifs}}, {4, {code_load, on_load}},
          {16, {library, ok}}, {4, {library, refuse}}, {5, {refused_upgrade}},
          {5, {park, here}}, {5, {park, below}}, {8, {leave}}, {10, {soft_purge}}, {6, {purge}}]
         ++ [{2, {break, F, Flag, On}} || F <- functions(), Flag <- [call_count, call_time, call_memory, local],
                                          On <- [true, false]]
         ++ [{6, {break, F, call_count, true}} || F <- counted_functions()]
         ++ [{2, {break, F, call_count, How}} || F <- functions(), How <- [restart, pause]]
         ++ [{2, {all_breaks, Flag, On}} || Flag <- [call_count, call_time, local], On <- [true, false]]
         ++ [{10, {counts}}, {10, {traced}}, {4, {library_trace}}, {16, {optimise}}, {2, {block}}, {2, {online}}],
         S).

pick(Weighted, #state{rng = Rng0} = S) ->
    {R, Rng} = rand:uniform_s(lists:sum([W || {W, _} <- Weighted]), Rng0),
    {nth(R, Weighted), S#state{rng = Rng}}.

nth(R, [{W, Op} | _]) when R =< W -> Op;
nth(R, [{W, _} | Rest]) -> nth(R - W, Rest).

functions() -> [{val, 1}, {fn, 1}, {dirty, 1}, {loop, 2}, {calls, 1} | counted_functions()].

%% Those that only this process calls, so that their counts are exact.
counted_functions() -> [{quiet, 1}, {qfn, 1}, {qloop, 2}].

%% -- Loading and purging

op({load, Kind} = Op, #state{old = none, current = #version{n = N} = Current} = S) ->
    New = #version{n = N + 1, kind = Kind},
    Beam = beam(N + 1, Kind),
    bounds(Current, New),
    expect(S, Op, {module, ?T}, erlang:load_module(?T, Beam)),
    bounds(New, New),
    S#state{current = New, old = Current, breaks = #{}};
op({load, Kind} = Op, #state{current = #version{n = N}} = S) ->
    expect(S, Op, {error, not_purged}, erlang:load_module(?T, beam(N + 1, Kind))),
    S;
%% code:load_binary/3 purges the old code first.
op({code_load, Kind} = Op, #state{current = #version{n = N} = Current} = S) ->
    New = #version{n = N + 1, kind = Kind, nif = Kind =:= on_load},
    Beam = beam(N + 1, Kind),
    bounds(Current, New),
    expect(S, Op, {module, ?T}, code:load_binary(?T, "code_model_target.erl", Beam)),
    bounds(New, New),
    (killed(S))#state{current = New, old = Current, breaks = #{}};
op({soft_purge} = Op, #state{old = Old, parked = Parked} = S) ->
    case Old =/= none andalso [P || {P, _, N} <- Parked, N =:= Old#version.n] of
        [_ | _] ->
            expect(S, Op, false, code:soft_purge(?T)),
            S;
        _ ->
            %% A worker may be in the old code for a moment.
            soft_purge(S, Op, erlang:monotonic_time(millisecond) + ?LIMIT),
            S#state{old = none}
    end;
op({purge}, S) ->
    _ = code:purge(?T),
    killed(S#state{old = none}, S#state.old);

%% -- The native library

op({library, How} = Op, #state{current = Current, old = Old, path = Path} = S) ->
    Expected = case Current of
                   #version{kind = plain} -> plain;
                   #version{nif = true} -> {error, reload};
                   _ when How =:= ok -> ok;
                   _ when Old =/= none, Old#version.nif -> {error, upgrade};
                   _ -> {error, load}
               end,
    New = Current#version{nif = Current#version.nif orelse Expected =:= ok},
    bounds(Current, New),
    expect(S, Op, Expected, case ?T:load(Path, How) of
                                {error, {Reason, _Text}} -> {error, Reason};
                                Result -> Result
                            end),
    bounds(New, New),
    S#state{current = New};

%% The old library gets its private data back, and a process of the old version sees it.
op({refused_upgrade}, S) ->
    lists:foldl(fun(Op, Acc) -> state(op(Op, Acc)) end, S,
                [{code_load, nifs}, {library, ok}, {park, here}, {code_load, nifs},
                 {library, refuse}]);

%% -- Processes that wait in a version while it is replaced, and go on in it

op({park, How} = Op, #state{current = #version{n = N}, parked = Parked} = S) ->
    Self = self(),
    {Pid, Ref} = spawn_monitor(?T, park, [Self, How]),
    receive
        {Pid, parked, Got} -> expect(S, Op, N, Got);
        {'DOWN', Ref, process, Pid, Reason} -> fail(S, Op, N, Reason)
    after ?LIMIT -> fail(S, Op, N, timeout)
    end,
    S#state{parked = [{Pid, Ref, N} | Parked]};
op({leave}, #state{parked = []} = S) ->
    S;
op({leave} = Op, #state{parked = Parked} = S0) ->
    {{_, Ref, _} = Leaver, S} = pick([{1, P} || P <- Parked], S0),
    ask(S, Op, Leaver, go),
    erlang:demonitor(Ref, [flush]),
    S#state{parked = lists:delete(Leaver, Parked)};

%% -- Breakpoints

op({break, {F, A}, Flag, On} = Op, S) ->
    expect(S, Op, 1, trace_pattern({?T, F, A}, Flag, On)),
    set_break(S, {F, A}, Flag, On);
op({all_breaks, Flag, On}, S) ->
    true = trace_pattern({?T, '_', '_'}, Flag, On) >= length(functions()),
    lists:foldl(fun(FA, Acc) -> set_break(Acc, FA, Flag, On) end, S, functions());
op({counts}, S) ->
    count_calls(S, 5);
%% What a tracer sees of a process that calls each function once.
op({traced} = Op, #state{current = V, breaks = Breaks} = S) ->
    {Pid, Ref} = spawn_monitor(fun() ->
                                       receive go -> ok end,
                                       exit({?T:quiet(1), ?T:qfn(2), ?T:val(3), ?T:fn(4)})
                               end),
    1 = erlang:trace(Pid, true, [call]),
    Pid ! go,
    N = V#version.n,
    Values = {{N, 1}, native(V, 2), {N, 4}, native(V, 4)},
    receive {'DOWN', Ref, process, Pid, Reason} -> expect(S, Op, Values, Reason)
    after ?LIMIT -> fail(S, Op, Values, timeout)
    end,
    Delivered = erlang:trace_delivered(Pid),
    receive {trace_delivered, Pid, Delivered} -> ok end,
    Expected = [{F, X} || {F, X} <- [{quiet, 1}, {qfn, 2}, {val, 3}, {fn, 4}],
                          is_map_key({{F, 1}, local}, Breaks)],
    expect(S, Op, Expected, trace_messages(Pid)),
    lists:foldl(fun(F, Acc) -> counted(Acc, {F, 1}, 1) end, S, [quiet, qfn]);

%% -- Other changes of running code meanwhile

op({library_trace}, S) ->
    M = erlang:trace_pattern({lists, '_', '_'}, true, [local, call_count]),
    55 = lists:foldl(fun(X, Acc) -> X + Acc end, 0, lists:seq(1, 10)),
    M = erlang:trace_pattern({lists, '_', '_'}, false, [local, call_count]),
    S;
op({optimise}, S) ->
    tier2_sync:runtime() =:= tier2 andalso
        [erts_debug:get_internal_state({tier2_install, ?T, F, A}) || {F, A} <- functions()],
    ok = tier2_sync:idle(),
    S;
op({block}, S) ->
    _ = erlang:system_flag(multi_scheduling, block),
    _ = erlang:system_flag(multi_scheduling, unblock),
    S;
op({online}, S0) ->
    N = erlang:system_info(schedulers),
    {Online, S} = pick([{1, I} || I <- lists:seq(1, N)], S0),
    N = erlang:system_flag(schedulers_online, Online),
    Online = erlang:system_flag(schedulers_online, N),
    S.

%% A parked process answers from the version it waits in, with the native functions of it.
ask(S, Op, {Pid, Ref, N}, What) ->
    [Version] = [V || #version{n = M} = V <- [S#state.current, S#state.old], M =:= N],
    Expected = {N, native(Version, Pid), 10},
    Pid ! {self(), What},
    receive
        {Pid, What, Got, Fn, Calls} -> expect(S, Op, Expected, {Got, Fn, Calls});
        {'DOWN', Ref, process, Pid, Reason} -> fail(S, Op, Expected, Reason)
    after ?LIMIT -> fail(S, Op, Expected, timeout)
    end.

soft_purge(S, Op, Deadline) ->
    case code:soft_purge(?T) of
        true ->
            ok;
        false ->
            erlang:monotonic_time(millisecond) < Deadline orelse fail(S, Op, true, false),
            receive after 1 -> ok end,
            soft_purge(S, Op, Deadline)
    end.

killed(S) -> killed(S, S#state.old).

%% The processes that waited in the purged code were killed, and no others.
killed(S, none) ->
    S;
killed(#state{parked = Parked} = S, #version{n = N}) ->
    {Killed, Rest} = lists:partition(fun({_, _, M}) -> M =:= N end, Parked),
    [receive {'DOWN', Ref, process, Pid, Reason} -> expect(S, {purge}, killed, Reason)
     after ?LIMIT -> fail(S, {purge}, killed, alive)
     end || {Pid, Ref, _} <- Killed],
    [true = is_process_alive(Pid) || {Pid, _, _} <- Rest],
    S#state{parked = Rest, killed = true}.

trace_pattern(MFA, local, true) -> erlang:trace_pattern(MFA, [], [local]);
trace_pattern(MFA, local, false) -> erlang:trace_pattern(MFA, false, [local]);
trace_pattern(MFA, Flag, On) -> erlang:trace_pattern(MFA, On, [Flag]).

%% `breaks` has `{FA, Flag} => on`, and for call_count the number of calls and if they are counted.
set_break(#state{breaks = B} = S, FA, call_count, How) ->
    Key = {FA, call_count},
    S#state{breaks = case {How, B} of
                         {false, _} -> maps:remove(Key, B);
                         {pause, #{Key := {Count, _}}} -> B#{Key := {Count, paused}};
                         {true, _} -> B#{Key => {0, counting}};
                         %% Without a counter, `restart` and `pause` start one on a function
                         %% that has another breakpoint (beam_bp.c, set_function_break).
                         {_, _} ->
                             case [on || {F, _} <- maps:keys(B), F =:= FA] of
                                 [] -> B;
                                 _ -> B#{Key => {0, counting}}
                             end
                     end};
set_break(#state{breaks = B} = S, FA, Flag, false) ->
    S#state{breaks = maps:remove({FA, Flag}, B)};
set_break(#state{breaks = B} = S, FA, Flag, true) ->
    S#state{breaks = B#{{FA, Flag} => on}}.

counted(#state{breaks = B} = S, FA, Calls) ->
    case B of
        #{{FA, call_count} := {Count, counting}} ->
            S#state{breaks = B#{{FA, call_count} := {Count + Calls, counting}}};
        _ ->
            S
    end.

count_calls(#state{current = V} = S0, Calls) ->
    [begin
         expect(S0, {counts}, {V#version.n, X}, ?T:quiet(X)),
         expect(S0, {counts}, native(V, X), ?T:qfn(X)),
         expect(S0, {counts}, {V#version.n, 2 * X}, ?T:qloop(X, 0))
     end || X <- lists:seq(1, Calls)],
    S = counted(counted(S0, {quiet, 1}, Calls), {qfn, 1}, Calls),
    counted(S, {qloop, 2}, lists:sum(lists:seq(2, Calls + 1))).

trace_messages(Pid) ->
    receive
        {trace, Pid, call, {?T, F, [X]}} -> [{F, X} | trace_messages(Pid)]
    after 0 ->
        []
    end.

%% ---- What holds after every step ----

state(#state{current = V, old = Old, breaks = Breaks} = S) ->
    N = V#version.n,
    expect(S, val, {N, 8}, ?T:val(7)),
    expect(S, fn, native(V, x), ?T:fn(x)),
    expect(S, dirty, native(V, y), ?T:dirty(y)),
    expect(S, loop, {N, 20}, ?T:loop(10, 0)),
    expect(S, pair, {N, native(V, z), 20}, ?T:pair(z)),
    expect(S, old_code, Old =/= none, erlang:check_old_code(?T)),
    [ask(S, parked, Parked, ask) || Parked <- S#state.parked],
    [begin
         {Flag, Info} = erlang:trace_info({?T, F, A}, Flag),
         expect(S, {trace_info, F, Flag}, is_map_key({FA, Flag}, Breaks), Info =/= false),
         case Breaks of
             #{{FA, call_count} := {Count, _}} when Flag =:= call_count ->
                 lists:member(FA, counted_functions())
                     andalso expect(S, {trace_info, F, Flag}, Count, Info);
             _ ->
                 ok
         end
     end || {F, A} = FA <- functions(), Flag <- [call_count, call_time, call_memory]],
    [begin
         {traced, Traced} = erlang:trace_info({?T, F, A}, traced),
         expect(S, {trace_info, F, traced}, is_map_key({FA, local}, Breaks), Traced =:= local)
     end || {F, A} = FA <- functions()],
    S.

native(#version{n = N, nif = true}, X) -> {N, nif, X};
native(#version{n = N}, X) -> {N, erl, X}.

bounds(#version{n = N0, nif = Nif0}, #version{n = N1, nif = Nif1}) ->
    Bounds = persistent_term:get(code_model_bounds),
    atomics:put(Bounds, ?HIGHEST, number(N1, Nif1)),
    atomics:put(Bounds, ?LOWEST, number(N0, Nif0)).

number(N, true) -> 2 * N + 1;
number(N, false) -> 2 * N.

expect(_, _, Value, Value) -> ok;
expect(S, What, Expected, Got) -> fail(S, What, Expected, Got).

-spec fail(_, _, _, _) -> no_return().
fail(#state{log = Log, current = Current, old = Old}, What, Expected, Got) ->
    io:format("~p: expected ~p, got ~p~ncurrent ~p, old ~p~nsteps, last first: ~p~n",
              [What, Expected, Got, Current, Old, lists:sublist(Log, 12)]),
    erlang:halt(3).
