%% Differential fuzzing worker for tier2_fuzz and tools/fuzz.
%% Runs identically on reference `erl` 29.1.1 and on Arinsal: every case of a module runs in each
%% stage of its functions' life there (`run_phases`), cold, while the compiler thread installs the
%% regions, after it, and after tracing and a reload took them away.
%% Speaks a 4-byte length-prefixed binary protocol on stdin/stdout ({fd, 0, 1}) and halts
%% immediately on stdin EOF so no beam.smp / arinsal node can ever leak.
-module(fuzz_worker).
-export([main/0]).

main() ->
    ok = logger:set_primary_config(level, emergency),
    process_flag(trap_exit, true),
    %% stdout belongs to the protocol: what a program prints goes to stderr.
    group_leader(whereis(standard_error), self()),
    %% The generators' atoms (`MAP_KEYS`, the actors of fuzz_procs): created here, their order as
    %% the keys of a map is the same on both nodes, whatever ran there before.
    put(map_keys, [k0, k1, k2, k3, k4, k5, tag0, tag1, fz1, fz2, fz3]),
    _ = erts_debug:set_internal_state(available_internal_state, true),
    %% Which runtime this is: erl has no `tier2` internal state.
    put(runtime, try erts_debug:get_internal_state(tier2) of
                     C when is_list(C) -> tier2
                 catch
                     error:badarg -> erts
                 end),
    %% A module that is loaded when it is first called costs its caller messages to the code server.
    ok = code:ensure_modules_loaded([erl_erts_errors, erl_stdlib_errors, erl_kernel_errors, lists, maps, ets, binary, string,
                                     unicode, unicode_util, base64, re, io_lib, io_lib_format, math, compile]),
    Worker = self(),
    %% The port has an owner that only reads, so that the node ends with its input, also in the
    %% middle of a program.
    spawn_opt(fun() ->
                      %% The port ends with an exit signal when nobody reads what it writes.
                      process_flag(trap_exit, true),
                      Port = open_port({fd, 0, 1}, [{packet, 4}, binary, eof]),
                      Worker ! {port, Port},
                      read(Port, Worker)
              end, [link, {priority, max}]),
    receive {port, Port} -> loop(Port) end,
    erlang:halt(0).

read(Port, Worker) ->
    receive
        {Port, {data, Req}} -> Worker ! {Port, {data, Req}}, read(Port, Worker);
        {Port, eof} -> erlang:halt(0);
        {'EXIT', Port, _} -> erlang:halt(0);
        _ -> read(Port, Worker)
    end.

loop(Port) ->
    receive
        {Port, {data, Req}} ->
            case handle(Req, Port) of
                continue -> loop(Port);
                stop -> ok
            end;
        _ ->
            loop(Port)
    end.

reply(Port, Bin) ->
    port_command(Port, Bin).

handle(<<0>>, Port) ->
    reply(Port, <<0, "pong">>),
    continue;
handle(<<2>>, Port) ->
    reply(Port, <<0, "stopped">>),
    stop;
handle(<<3, PathLen:16/unsigned, PathBin:PathLen/binary>>, Port) ->
    Path = binary_to_list(PathBin),
    Resp = case compile:file(Path, [binary, return_errors]) of
        {ok, _Mod, Beam} ->
            <<0, Beam/binary>>;
        {ok, _Mod, Beam, _Warns} ->
            <<0, Beam/binary>>;
        Err ->
            Msg = iolist_to_binary(io_lib:format("~p", [Err])),
            <<1, Msg/binary>>
    end,
    reply(Port, Resp),
    continue;
handle(<<1, Flags:8, TimeoutMs:32/unsigned, ModLen:16/unsigned,
         ModBin:ModLen/binary, Beam/binary>>, Port) ->
    Pretty = (Flags band 1) =/= 0,
    Resp = try
        run_module(ModBin, Beam, TimeoutMs, Pretty)
    catch
        C:R:St ->
            Msg = iolist_to_binary(io_lib:format("worker crash ~p:~p ~p", [C, R, St])),
            <<4, Msg/binary>>
    end,
    reply(Port, Resp),
    continue;
%% The request of tools/fuzz: a map with the module's name, its .beam and the options of
%% `run_phases/6`, or the `runner` whose `outcomes/2` runs the program instead. The reply is a term: the outcomes of each stage as terms, or why there are none.
handle(<<4, Req/binary>>, Port) ->
    #{module := Mod, beam := Beam} = Request = binary_to_term(Req),
    Resp = try maps:get(runner, Request, none) =:= none andalso
             run_module(atom_to_binary(Mod), Beam, maps:get(timeout, Request, 5000), term, Request) of
        {stages, Installed, Results} ->
            {ok, Installed, [{Stage, [{Reds, Canon} || {ok, Reds, Canon, _} <- Rs]}
                             || {Stage, Rs} <- Results]};
        <<Why, Text/binary>> -> {none, Why, Text};
        false ->
            #{runner := Runner} = Request,
            {ok, 0, [{Stage, case Rs of {no_end, _} -> Rs; _ -> [{0, canonical(R)} || {_, R} <- Rs] end}
                     || {Stage, Rs} <- Runner:outcomes(Mod, Beam)]}
    catch
        C:R:St -> {worker_crash, C, canonical(R), canonical(St)}
    end,
    reply(Port, term_to_binary(Resp)),
    continue;
handle(Other, Port) ->
    Msg = iolist_to_binary(io_lib:format("bad request: ~p", [byte_size(Other)])),
    reply(Port, <<4, Msg/binary>>),
    continue.

run_module(ModBin, Beam, TimeoutMs, Pretty) ->
    run_module(ModBin, Beam, TimeoutMs, Pretty, #{}).

run_module(ModBin, Beam, TimeoutMs, Pretty, Options) ->
    Mod = binary_to_atom(ModBin, utf8),
    _ = code:purge(Mod),
    _ = code:delete(Mod),
    _ = code:purge(Mod),
    await_literal_collector(),
    FileName = binary_to_list(ModBin) ++ ".beam",
    case code:load_binary(Mod, FileName, Beam) of
        {module, Mod} ->
            try
                run_phases(Mod, FileName, Beam, TimeoutMs, Pretty, Options)
            catch
                throw:{no_end, What, Func, Arity} ->
                    Msg = iolist_to_binary(io_lib:format("case ~p:~p/~p ~s",
                                                         [Mod, Func, Arity, What])),
                    <<3, Msg/binary>>
            after
                _ = code:delete(Mod),
                _ = code:purge(Mod)
            end;
        Error ->
            Msg = iolist_to_binary(io_lib:format("load_binary failed: ~p", [Error])),
            <<1, Msg/binary>>
    end.

%% Every case runs in each stage of a function's life, on both runtimes, in a process of its own
%% whose heap, major-collection frequency and place in its time slice differ per stage
%% (`proc_opts`, `burn`), so that yields and collections fall on other iterations each time:
%%   cold        baseline code only;
%%   installing  the compiler thread is compiling and publishing the regions meanwhile;
%%   installed   every region the install rule admits is there;
%%   worn        after 40 more calls of the case: past the exits that make the runtime
%%               compile the function again without speculation;
%%   traced      every local call traced, which unlinks the regions: the trace messages of the
%%               calls are part of the outcome;
%%   untraced    the regions are installed again;
%%   reloaded    a process still runs the old instance while the module is loaded again; its
%%               outcomes are checked, then the cases run in the new instance while the literal
%%               area collector still has its `copy_literals` task carried out by every process.
%% `stages` in the options names the stages to run, `trace => full` traces what the processes of
%% a case do and not only the calls.
run_phases(Mod, FileName, Beam, TimeoutMs, Pretty, Options) ->
    Cases = Mod:fuzz_cases(),
    put(trace, maps:get(trace, Options, calls)),
    put(installed, 0),
    Run = fun(Stage) -> {Stage, run_stage(Stage, Mod, Cases, TimeoutMs, Pretty)} end,
    Stages = maps:get(stages, Options, [cold, installing, installed, worn, traced, untraced, reloaded]),
    Results = lists:append([
        case Stage of
            installing -> request_tier2(Mod), [Run(Stage)];
            installed -> put(installed, await_tier2(Mod)), [Run(Stage)];
            untraced -> request_tier2(Mod), _ = await_tier2(Mod), [Run(Stage)];
            reloaded ->
                Old = start_old_runner(Mod, Cases),
                {module, Mod} = code:load_binary(Mod, FileName, Beam),
                OldResults = old_runner_results(Old, length(Cases), TimeoutMs, Pretty),
                _ = code:purge(Mod),
                request_tier2(Mod),
                _ = await_tier2(Mod),
                [{old, OldResults}, Run(Stage)];
            _ -> [Run(Stage)]
        end || Stage <- Stages]),
    case Pretty of
        term -> {stages, get(installed), Results};
        _ -> encode_results(get(installed), lists:append([Rs || {_, Rs} <- Results]))
    end.

%% The purge before a module's first stage leaves the literal area collector work: it asks every
%% process to look for the literals of the purged instance, and the process is charged for that.
await_literal_collector() ->
    [Collector] = [P || P <- processes(),
                        {initial_call, {erts_literal_area_collector, start, 0}} =:=
                            process_info(P, initial_call)],
    await_idle(Collector).

await_idle(Collector) ->
    Ref = make_ref(),
    Collector ! {get_status, Ref, self()},
    receive
        {Ref, idle} -> ok;
        {Ref, working} -> timer:sleep(1), await_idle(Collector)
    end.

%% On Arinsal every function of `Mod` becomes hot (`{tier2_install, M, F, A}`), as when its
%% samples reach the threshold.
request_tier2(Mod) ->
    case get(runtime) of
        erts -> ok;
        tier2 ->
            _ = [erts_debug:get_internal_state({tier2_install, Mod, F, A})
                 || {F, A} <- functions(Mod)],
            ok
    end.

%% Waits until the compiler thread has served every request. Returns how many functions have a
%% region then; 0 on erl.
await_tier2(Mod) ->
    case get(runtime) of
        erts -> 0;
        tier2 ->
            ok = erts_debug:get_internal_state(tier2_idle),
            length([FA || {F, A} = FA <- functions(Mod),
                          true =:= erts_debug:get_internal_state({tier2_installed, Mod, F, A})])
    end.

functions(Mod) ->
    [FA || {F, _} = FA <- Mod:module_info(functions), F =/= module_info, F =/= fuzz_cases].

run_stage(Stage, Mod, Cases, TimeoutMs, Pretty) ->
    [run_one_case(Stage, I, Mod, Func, Args, TimeoutMs, Pretty)
     || {I, {Func, Args}} <- lists:enumerate(Cases)].

encode_results(Installed, Results) ->
    Num = length(Results),
    Payload = iolist_to_binary(
        [<<Reds:64/unsigned,
           (byte_size(Canon)):32/unsigned, Canon/binary,
           (byte_size(Text)):32/unsigned, Text/binary>>
         || {ok, Reds, Canon, Text} <- Results]),
    <<0, Installed:32/unsigned, Num:16/unsigned, Payload/binary>>.

%% What a case may use: the generated ones stay far below it. A candidate of the minimizer that
%% lost its terminating clause has no end on either runtime, and one building a list all along
%% takes gigabytes a second.
-define(MAX_HEAP_WORDS, (32 * 1024 * 1024)).

heap_limit() ->
    #{size => ?MAX_HEAP_WORDS, kill => true, error_logger => false,
      include_shared_binaries => true}.

%% A case without an end is no outcome to compare: it ends the module.
-spec no_end(string(), atom(), arity()) -> no_return().
no_end(What, Func, Arity) ->
    throw({no_end, What, Func, Arity}).

%% What the processes that are as young as the case are doing: it waits for something that did not
%% come, or it still runs.
doing(Pid) ->
    Items = [status, current_stacktrace, message_queue_len, reductions],
    lists:flatten(io_lib:format("~n~p", [[{P, process_info(P, Items)} || P <- processes(), P >= Pid]])).

%% The next case starts only once this one's memory is gone.
kill_case(Pid, Ref) ->
    exit(Pid, kill),
    receive {'DOWN', Ref, process, Pid, _} -> ok end.

%% One process that calls every case through the module, each call entering the current
%% instance, and stays in the old one for the calls already begun.
start_old_runner(Mod, Cases) ->
    Self = self(),
    spawn_opt(fun() ->
        Self ! {old_case, self(), [outcome(Mod, F, A) || {F, A} <- Cases]}
    end, [monitor, {max_heap_size, heap_limit()}]).

old_runner_results({Pid, Ref}, N, TimeoutMs, Pretty) ->
    receive
        {old_case, Pid, Outcomes} ->
            receive {'DOWN', Ref, process, Pid, _} -> ok end,
            [pack(0, O, Pretty) || O <- Outcomes];
        {'DOWN', Ref, process, Pid, killed} ->
            no_end("over the heap limit", old_runner, 0);
        {'DOWN', Ref, process, Pid, Reason} ->
            [pack(0, {down, Reason}, Pretty) || _ <- lists:seq(1, N)]
    after TimeoutMs ->
        Doing = doing(Pid),
        kill_case(Pid, Ref),
        no_end("timed out" ++ Doing, old_runner, 0)
    end.

%% The heap holds everything the call builds (32 MB, and as much in binaries: a loop over some
%% hundred bytes whose sum doubles each time fills two), or collections happen all along it.
proc_opts(H) ->
    [{max_heap_size, heap_limit()},
     {min_heap_size, element(H rem 4 + 1, {1, 233, 610, 4000000})},
     {min_bin_vheap_size, element(H rem 4 + 1, {1, 233, 46422, 4000000})},
     {fullsweep_after, element(H div 4 rem 3 + 1, {0, 1, 65535})}].

run_one_case(Stage, I, Mod, Func, Args, TimeoutMs, Pretty) ->
    Self = self(),
    H = erlang:phash2({Stage, I, Mod}),
    %% The slice (4000 reductions) ends within the first iterations.
    Burn = 4000 - H div 16 rem 64,
    Again = case Stage =:= worn andalso is_short(Args) of
        true -> 40;
        false -> 0
    end,
    Trace = Stage =:= traced andalso is_short(Args),
    {Pid, Ref} = spawn_opt(fun() ->
        receive go -> ok end,
        _ = [outcome(Mod, Func, Args) || _ <- lists:seq(1, Again)],
        %% The call starts in a new slice. What is left of this one depends on whether the
        %% receive waited and on what the calls above were charged, and a call that is
        %% scheduled out is charged by where in the slice it started.
        erlang:yield(),
        erlang:bump_reductions(Burn),
        {reductions, R0} = process_info(self(), reductions),
        Res = result(Mod, Func, Args),
        %% Before the look for messages: erl charges it when the slice has just ended.
        {reductions, R1} = process_info(self(), reductions),
        Self ! {case_res, self(), R1 - R0, with_effects(Res)}
    end, [monitor | proc_opts(H)]),
    _ = Trace andalso begin
        {Spec, Flags} = case get(trace) of
            calls -> {true, [call]};
            full -> {[{'_', [], [{exception_trace}]}], [call, procs, send, 'receive', set_on_spawn]}
        end,
        _ = erlang:trace_pattern({Mod, '_', '_'}, Spec, [local]),
        erlang:trace(Pid, true, Flags)
    end,
    Pid ! go,
    receive
        {case_res, Pid, Reds, Res} ->
            receive {'DOWN', Ref, process, Pid, _} -> ok end,
            case Trace of
                true ->
                    _ = erlang:trace_pattern({Mod, '_', '_'}, false, [local]),
                    %% Tracing is charged to the process: its reductions are not the region's.
                    pack(0, {traced, Res, trace_messages(Pid)}, Pretty);
                false when H rem 4 =:= 3, Again =:= 0, Stage =/= reloaded,
                           element(1, Res) =/= effects ->
                    pack(Reds, Res, Pretty);
                false ->
                    %% A collection is charged by what it moves (erts_garbage_collect), and a
                    %% region tests the heap at fewer places, with a smaller stack, than the
                    %% baseline: only a call without collections has comparable reductions.
                    %% Fetching self-sent messages is charged by the receive, not the region, and
                    %% in the stage after a purge the literal area collector's task is charged.
                    pack(0, Res, Pretty)
            end;
        {'DOWN', Ref, process, Pid, killed} ->
            no_end("over the heap limit", Func, length(Args));
        {'DOWN', Ref, process, Pid, Reason} ->
            pack(0, {down, Reason}, Pretty)
    after TimeoutMs ->
        Doing = doing(Pid),
        kill_case(Pid, Ref),
        no_end("timed out" ++ Doing, Func, length(Args))
    end.

%% The outcome of a call and the messages it sent to its own process, in order. The argument
%% `fuzz_self` stands for that process, which the cases do not know.
outcome(Mod, Func, Args) ->
    with_effects(result(Mod, Func, Args)).

result(Mod, Func, Args0) ->
    Args = [case A of fuzz_self -> self(); _ -> A end || A <- Args0],
    try
        {ok, apply(Mod, Func, Args)}
    catch
        Class:Reason:Stack ->
            {exc, Class, Reason, trim_stack(Stack)}
    end.

with_effects(Res) ->
    case effects() of
        [] -> Res;
        Effects -> {effects, Res, Effects}
    end.

effects() ->
    receive
        {eff, V} -> [V | effects()]
    after 0 ->
        []
    end.

trace_messages(Pid) ->
    Of = case get(trace) of calls -> Pid; full -> all end,
    D = erlang:trace_delivered(Of),
    receive {trace_delivered, Of, D} -> ok end,
    case Of of
        all -> streams([T || T <- all_trace_messages(), not steers(T, Pid), not answers(T)]);
        _ -> trace_messages_1(Pid)
    end.

trace_messages_1(Pid) ->
    receive
        {trace, Pid, call, {_, F, A}} ->
            %% A comprehension calls itself once more for each batch of pairs (iterator/2).
            case [x || [P | M] <- A, is_integer(P), is_map(M)] of
                [] -> [{F, A} | trace_messages_1(Pid)];
                _ -> trace_messages_1(Pid)
            end
    after 0 ->
        []
    end.

%% The answer to this process holds the reductions of the case, which tracing changes.
all_trace_messages() ->
    receive
        {trace, _, send, {case_res, _, _, _}, _} -> all_trace_messages();
        T when element(1, T) =:= trace -> [T | all_trace_messages()]
    after 0 ->
        []
    end.

%% The messages of the process that runs the case and tells the others what to do: whether one of
%% them still finds a process that is ending is chance.
steers(T, Pid) -> element(2, T) =:= Pid andalso lists:member(element(3, T), [send, send_to_non_existing_process, 'receive']).

%% The answer to `process_info/2` or `is_process_alive/1`: erts asks the other process by a signal
%% only when that has signals waiting or its lock is taken, which is chance.
answers({trace, _, 'receive', {Ref, _}}) -> is_reference(Ref);
answers(_) -> false.

%% The events of a process have an order in three streams of their own: what it does, the
%% messages that come and the links that others make. The streams have none between them.
streams(Events) ->
    Streams = lists:foldl(fun(T, Acc) ->
        [trace, P, Tag | Data] = tuple_to_list(T),
        Kind = case Tag of
            'receive' -> comes;
            getting_linked -> linked;
            getting_unlinked -> linked;
            _ -> does
        end,
        Key = {P, Kind},
        Acc#{Key => [canonical([Tag | Data]) | maps:get(Key, Acc, [])]}
    end, #{}, Events),
    {streams, lists:sort([{Kind, lists:reverse(L)} || {_, Kind} := L <- Streams])}.

%% Whether a call is short enough to repeat and to trace: no long list or counter.
is_short(Args) ->
    lists:all(fun(A) when is_integer(A) -> A < 100 orelse A > 10000;
                 (A) when is_binary(A) -> byte_size(A) < 100;
                 (A) -> erts_debug:flat_size(A) < 400
              end, Args).

pack(Reds, Res, term) ->
    {ok, Reds, canonical(Res), <<>>};
pack(Reds, Res, Pretty) ->
    Canon = canonical(Res),
    Text = case Pretty of
        true -> iolist_to_binary(io_lib:format("~0p", [Canon]));
        false -> <<>>
    end,
    {ok, Reds, term_to_binary(Canon, [{minor_version, 2}]), Text}.

trim_stack(Stack) ->
    lists:takewhile(fun(Frame) ->
        is_tuple(Frame) andalso tuple_size(Frame) >= 1 andalso element(1, Frame) =/= fuzz_worker
    end, Stack).

%% Deterministic, node-independent canonical representation of any Erlang term.
%% Preserves exact IEEE-754 float bits (distinguishing +0.0 from -0.0), exact integer
%% vs float distinction, improper lists, bitstrings, fun metadata + closure env,
%% and strict key ordering for maps.
canonical(T) when is_integer(T) -> T;
canonical(T) when is_atom(T) -> T;
canonical(T) when is_bitstring(T) -> T;
canonical(T) when is_float(T) -> {'__float', <<T/float>>};
canonical(T) when is_pid(T) -> {'__pid'};
canonical(T) when is_reference(T) -> {'__ref'};
canonical(T) when is_port(T) -> {'__port'};
canonical(T) when is_function(T) ->
    {module, M} = erlang:fun_info(T, module),
    {name, N} = erlang:fun_info(T, name),
    {arity, A} = erlang:fun_info(T, arity),
    {type, Ty} = erlang:fun_info(T, type),
    {env, Env} = erlang:fun_info(T, env),
    {'__fun', M, N, A, Ty, canonical(Env)};
canonical({_, _, _} = T) ->
    iterator(T, fun() -> {'__tuple', [canonical(E) || E <- tuple_to_list(T)]} end);
canonical(T) when is_tuple(T) ->
    {'__tuple', [canonical(E) || E <- tuple_to_list(T)]};
canonical(T) when is_map(T) ->
    Pairs = [{canonical(K), canonical(V)} || K := V <- T],
    %% Pids are the same key here: the values have their part in the order.
    Sorted = lists:sort(fun({K1, V1}, {K2, V2}) ->
        term_to_binary({K1, V1}, [{minor_version, 2}]) =< term_to_binary({K2, V2}, [{minor_version, 2}])
    end, Pairs),
    {'__map', Sorted};
canonical([H | T] = L) when is_integer(H), is_map(T) ->
    iterator(L, fun() -> [H | canonical(T)] end);
canonical([H | T]) ->
    [canonical(H) | canonical(T)];
canonical([]) ->
    [].

%% How many pairs an iterator of a map holds ready, before a path into the map, hangs on the
%% reductions left. The building of a large map costs a random number of them in erl and fewer in
%% Arinsal (map-building.md), so the batches after it differ, between two runs of erl too. It is
%% the same iterator if the same pairs are to come. (Not maps:to_list/1 or maps:fold/3: the compiler
%% of OTP 29.1.1 takes them to fail for a term that it knows to be no map, and drops the code after
%% them.)
iterator(T, Other) ->
    case is_iterator(T) of
        true ->
            try {'__iterator', pairs_to_come(maps:next(T))}
            catch error:_ -> Other()
            end;
        false -> Other()
    end.
pairs_to_come({K, V, I}) -> [canonical({K, V}) | pairs_to_come(maps:next(I))];
pairs_to_come(none) -> [].
is_iterator({_, _, I}) -> is_iterator(I);
is_iterator([P | M]) -> is_integer(P) andalso is_map(M);
is_iterator(I) -> I =:= none.
