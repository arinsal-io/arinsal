%% Differential fuzzing worker for tier2_fuzz.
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
    %% The generator's map keys (`MAP_KEYS`): created here, they have the same order on both nodes.
    put(map_keys, [k0, k1, k2, k3, k4, k5, tag0, tag1]),
    _ = erts_debug:set_internal_state(available_internal_state, true),
    %% Which runtime this is: erl has no `tier2` internal state.
    put(runtime, try erts_debug:get_internal_state(tier2) of
                     C when is_list(C) -> tier2
                 catch
                     error:badarg -> erts
                 end),
    Port = open_port({fd, 0, 1}, [{packet, 4}, binary, eof]),
    loop(Port),
    erlang:halt(0).

loop(Port) ->
    receive
        {Port, {data, Req}} ->
            case handle(Req, Port) of
                continue -> loop(Port);
                stop -> ok
            end;
        {Port, eof} ->
            ok;
        {Port, {exit_status, _}} ->
            ok;
        {'EXIT', Port, _} ->
            ok;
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
handle(Other, Port) ->
    Msg = iolist_to_binary(io_lib:format("bad request: ~p", [byte_size(Other)])),
    reply(Port, <<4, Msg/binary>>),
    continue.

run_module(ModBin, Beam, TimeoutMs, Pretty) ->
    Mod = binary_to_atom(ModBin, utf8),
    _ = code:purge(Mod),
    _ = code:delete(Mod),
    _ = code:purge(Mod),
    await_literal_collector(),
    FileName = binary_to_list(ModBin) ++ ".beam",
    case code:load_binary(Mod, FileName, Beam) of
        {module, Mod} ->
            try
                run_phases(Mod, FileName, Beam, TimeoutMs, Pretty)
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
run_phases(Mod, FileName, Beam, TimeoutMs, Pretty) ->
    Cases = Mod:fuzz_cases(),
    Run = fun(Stage) -> run_stage(Stage, Mod, Cases, TimeoutMs, Pretty) end,
    Cold = Run(cold),
    request_tier2(Mod),
    Installing = Run(installing),
    Installed = await_tier2(Mod),
    Hot = Run(installed),
    Worn = Run(worn),
    Traced = Run(traced),
    request_tier2(Mod),
    _ = await_tier2(Mod),
    Untraced = Run(untraced),
    Old = start_old_runner(Mod, Cases),
    {module, Mod} = code:load_binary(Mod, FileName, Beam),
    OldResults = old_runner_results(Old, length(Cases), TimeoutMs, Pretty),
    _ = code:purge(Mod),
    request_tier2(Mod),
    _ = await_tier2(Mod),
    Reloaded = Run(reloaded),
    encode_results(Installed,
                   lists:append([Cold, Installing, Hot, Worn, Traced, Untraced, OldResults,
                                 Reloaded])).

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
        kill_case(Pid, Ref),
        no_end("timed out", old_runner, 0)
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
        Res = outcome(Mod, Func, Args),
        {reductions, R1} = process_info(self(), reductions),
        Self ! {case_res, self(), R1 - R0, Res}
    end, [monitor | proc_opts(H)]),
    _ = Trace andalso begin
        _ = erlang:trace_pattern({Mod, '_', '_'}, true, [local]),
        erlang:trace(Pid, true, [call])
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
        kill_case(Pid, Ref),
        no_end("timed out", Func, length(Args))
    end.

%% The outcome of a call and the messages it sent to its own process, in order. The argument
%% `fuzz_self` stands for that process, which the cases do not know.
outcome(Mod, Func, Args0) ->
    Args = [case A of fuzz_self -> self(); _ -> A end || A <- Args0],
    Res = try
        {ok, apply(Mod, Func, Args)}
    catch
        Class:Reason:Stack ->
            {exc, Class, Reason, trim_stack(Stack)}
    end,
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
    D = erlang:trace_delivered(Pid),
    receive {trace_delivered, Pid, D} -> ok end,
    trace_messages_1(Pid).

trace_messages_1(Pid) ->
    receive
        {trace, Pid, call, {_, F, A}} -> [{F, A} | trace_messages_1(Pid)]
    after 0 ->
        []
    end.

%% Whether a call is short enough to repeat and to trace: no long list or counter.
is_short(Args) ->
    lists:all(fun(A) when is_integer(A) -> A < 100 orelse A > 10000;
                 (A) when is_binary(A) -> byte_size(A) < 100;
                 (A) -> erts_debug:flat_size(A) < 400
              end, Args).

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
canonical(T) when is_tuple(T) ->
    {'__tuple', [canonical(E) || E <- tuple_to_list(T)]};
canonical(T) when is_map(T) ->
    Pairs = [{canonical(K), canonical(V)} || K := V <- T],
    Sorted = lists:sort(fun({K1, _}, {K2, _}) ->
        term_to_binary(K1, [{minor_version, 2}]) =< term_to_binary(K2, [{minor_version, 2}])
    end, Pairs),
    {'__map', Sorted};
canonical([H | T]) ->
    [canonical(H) | canonical(T)];
canonical([]) ->
    [].
