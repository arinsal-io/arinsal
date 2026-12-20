%% Differential fuzzing worker for tier2_fuzz.
%% Runs identically on reference `erl` 29.1.1 and on Arinsal, where the compiler thread installs
%% the regions of each module before its cases run.
%% Speaks a 4-byte length-prefixed binary protocol on stdin/stdout ({fd, 0, 1}) and halts
%% immediately on stdin EOF so no beam.smp / arinsal node can ever leak.
-module(fuzz_worker).
-export([main/0]).

main() ->
    ok = logger:set_primary_config(level, emergency),
    process_flag(trap_exit, true),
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
    FileName = binary_to_list(ModBin) ++ ".beam",
    case code:load_binary(Mod, FileName, Beam) of
        {module, Mod} ->
            try
                eval_cases(Mod, TimeoutMs, Pretty, install_tier2(Mod))
            after
                _ = code:delete(Mod),
                _ = code:purge(Mod)
            end;
        Error ->
            Msg = iolist_to_binary(io_lib:format("load_binary failed: ~p", [Error])),
            <<1, Msg/binary>>
    end.

%% On Arinsal every function of `Mod` becomes hot (`{tier2_install, M, F, A}`), as when its
%% samples reach the threshold: the compiler thread installs the regions the install rule
%% admits, and the worker waits until it has served them all (`tier2_idle`). Returns how many
%% functions have a region then; 0 on erl.
install_tier2(Mod) ->
    case get(runtime) of
        erts ->
            0;
        tier2 ->
            Funs = [FA || {F, _} = FA <- Mod:module_info(functions), F =/= module_info],
            _ = [erts_debug:get_internal_state({tier2_install, Mod, F, A}) || {F, A} <- Funs],
            ok = erts_debug:get_internal_state(tier2_idle),
            length([FA || {F, A} = FA <- Funs,
                          erts_debug:get_internal_state({tier2_installed, Mod, F, A})])
    end.

eval_cases(Mod, TimeoutMs, Pretty, Installed) ->
    Cases = Mod:fuzz_cases(),
    Results = [run_one_case(Mod, Func, Args, TimeoutMs, Pretty) || {Func, Args} <- Cases],
    case lists:keyfind(timeout, 1, Results) of
        {timeout, Func, Arity} ->
            Msg = iolist_to_binary(
                io_lib:format("case ~p:~p/~p timed out after ~pms", [Mod, Func, Arity, TimeoutMs])),
            <<3, Msg/binary>>;
        false ->
            Num = length(Results),
            Payload = iolist_to_binary(
                [<<Reds:64/unsigned,
                   (byte_size(Canon)):32/unsigned, Canon/binary,
                   (byte_size(Text)):32/unsigned, Text/binary>>
                 || {ok, Reds, Canon, Text} <- Results]),
            <<0, Installed:32/unsigned, Num:16/unsigned, Payload/binary>>
    end.

run_one_case(Mod, Func, Args, TimeoutMs, Pretty) ->
    Self = self(),
    {Pid, Ref} = spawn_opt(fun() ->
        {reductions, R0} = process_info(self(), reductions),
        Res = try
            {ok, apply(Mod, Func, Args)}
        catch
            Class:Reason:Stack ->
                {exc, Class, Reason, trim_stack(Stack)}
        end,
        {reductions, R1} = process_info(self(), reductions),
        Canon = canonical(Res),
        CanonBin = term_to_binary(Canon, [{minor_version, 2}]),
        TextBin = case Pretty of
            true -> iolist_to_binary(io_lib:format("~0p", [Canon]));
            false -> <<>>
        end,
        Self ! {case_res, self(), R1 - R0, CanonBin, TextBin}
    end, [monitor]),
    receive
        {case_res, Pid, Reds, CanonBin, TextBin} ->
            receive {'DOWN', Ref, process, Pid, _} -> ok end,
            {ok, Reds, CanonBin, TextBin};
        {'DOWN', Ref, process, Pid, Reason} ->
            Canon = canonical({down, Reason}),
            CanonBin = term_to_binary(Canon, [{minor_version, 2}]),
            TextBin = case Pretty of
                true -> iolist_to_binary(io_lib:format("~0p", [Canon]));
                false -> <<>>
            end,
            {ok, 0, CanonBin, TextBin}
    after TimeoutMs ->
        exit(Pid, kill),
        receive {'DOWN', Ref, process, Pid, _} -> ok after 1000 -> ok end,
        {timeout, Func, length(Args)}
    end.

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
