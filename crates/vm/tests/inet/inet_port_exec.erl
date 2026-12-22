%% The shorter ways a port operation runs, each next to the case that takes the ordinary one:
%% immediate driver calls (profiled or not), port signals that only change the port's lists
%% (traced or not), and input events of an idle port (queued behind other tasks or not).
-module(inet_port_exec).
-export([run/1]).

run(Case) ->
    catch ets:new(ac_tab, [named_table, public, set]),
    Self = self(),
    {Pid, Ref} = spawn_monitor(fun() -> Self ! {self(), result(Case)} end),
    receive
        {Pid, Result} -> demonitor(Ref, [flush]), Result;
        {'DOWN', Ref, process, Pid, Reason} -> {down, Reason}
    after 60000 -> timeout
    end.

result(profiled) -> profiled();
result(traced_lists) -> traced_lists();
result(untraced_lists) -> untraced_lists();
result(exiting_port) -> exiting_port();
result(input_traced) -> input_traced();
result(input_and_tasks) -> input_and_tasks();
result(input_then_close) -> input_then_close();
result(input_deselected) -> input_deselected();
result(partial_send) -> partial_send();
result(send_errors) -> send_errors().

pair(Extra) ->
    Opts = [{inet_backend, inet}, binary, {active, false}, {ip, {127,0,0,1}} | Extra],
    {ok, L} = gen_tcp:listen(0, Opts),
    {ok, Port} = inet:port(L),
    {ok, C} = gen_tcp:connect({127,0,0,1}, Port, [{inet_backend, inet}, binary, {active, false}
                                                  | Extra], 5000),
    {ok, S} = gen_tcp:accept(L, 5000),
    gen_tcp:close(L),
    {C, S}.

close({C, S}) ->
    gen_tcp:close(C),
    gen_tcp:close(S).

collector() ->
    spawn_link(fun() -> collect([]) end).

collect(Acc) ->
    receive
        {get, From} -> From ! {self(), lists:reverse(Acc)}, collect([]);
        Msg -> collect([Msg | Acc])
    end.

%% What the collector has once the messages for `Port` have stopped coming.
collected(Pid) ->
    receive after 100 -> ok end,
    Pid ! {get, self()},
    receive {Pid, Msgs} -> Msgs after 5000 -> no_collector end.

%% Every operation makes the port active and inactive once while runnable_ports is profiled.
profiled() ->
    {C, S} = Pair = pair([]),
    Prof = collector(),
    erlang:system_profile(Prof, [runnable_ports]),
    Step = fun(Port, Fun) ->
        collected(Prof),
        R = Fun(),
        {R, [State || {profile, P, State, _, _} <- collected(Prof), P =:= Port]}
    end,
    Ref = make_ref(),
    Rs = [Step(C, fun() -> gen_tcp:send(C, <<"abc">>) end),
          Step(C, fun() -> {ok, [{active, A}]} = inet:getopts(C, [active]), A end),
          Step(C, fun() -> put(Ref, monitor(port, C)), ok end),
          Step(C, fun() -> demonitor(get(Ref)) end),
          Step(C, fun() -> link(C) end),
          Step(S, fun() -> gen_tcp:recv(S, 3, 5000) end),
          Step(S, fun() ->
              ok = inet:setopts(S, [{active, once}]),
              receive after 50 -> ok end,
              ok = gen_tcp:send(C, <<"xyz">>),
              receive {tcp, S, D} -> D after 5000 -> no_data end
          end)],
    erlang:system_profile(undefined, []),
    After = [gen_tcp:send(C, <<"abc">>), gen_tcp:recv(S, 3, 5000)],
    Last = collected(Prof),
    close(Pair),
    {Rs, After, Last}.

lists_ops(C) ->
    Self = self(),
    M1 = monitor(port, C),
    M2 = monitor(port, C),
    {monitored_by, By} = erlang:port_info(C, monitored_by),
    true = demonitor(M1),
    true = unlink(C),
    {links, []} = erlang:port_info(C, links),
    true = link(C),
    {links, [Self]} = erlang:port_info(C, links),
    {monitored_by, [Self]} = erlang:port_info(C, monitored_by),
    true = demonitor(M2, [info]),
    false = demonitor(M2, [info]),
    {monitored_by, []} = erlang:port_info(C, monitored_by),
    [P =:= Self || P <- By].

%% The port is traced: the caller itself or another process gets the events.
traced_lists() ->
    [begin
        {C, _} = Pair = pair([]),
        Self = self(),
        Tracer = case Who of self -> Self; other -> collector() end,
        1 = erlang:trace(C, true, Flags ++ [{tracer, Tracer}]),
        R = lists_ops(C),
        1 = erlang:trace(C, false, [all]),
        Events = case Who of
            self -> flush([]);
            other -> collected(Tracer)
        end,
        close(Pair),
        {Who, Flags, R, [norm(E, C, Self) || E <- Events]}
     end || Who <- [self, other], Flags <- [[ports], [running_ports], [ports, running_ports],
                                            [send, 'receive']]].

flush(Acc) ->
    receive Msg -> flush([Msg | Acc]) after 100 -> lists:reverse(Acc) end.

norm(T, C, Self) when is_tuple(T) ->
    list_to_tuple([norm(E, C, Self) || E <- tuple_to_list(T)]);
norm([H | T], C, Self) -> [norm(H, C, Self) | norm(T, C, Self)];
norm(C, C, _) -> port;
norm(Self, _, Self) -> self;
norm(R, _, _) when is_reference(R) -> ref;
norm(P, _, _) when is_pid(P) -> pid;
norm(P, _, _) when is_port(P) -> other_port;
norm(X, _, _) -> X.

%% Several processes change the lists of one port that others keep busy with commands.
untraced_lists() ->
    {C, S} = Pair = pair([]),
    Self = self(),
    Pids = [spawn_link(fun() ->
        [begin
            M = monitor(port, C),
            link(C),
            I rem 3 =:= 0 andalso inet:getopts(C, [active]),
            unlink(C),
            true = demonitor(M, [flush, info])
         end || I <- lists:seq(1, 500)],
        K = monitor(port, C),
        Self ! {self(), ready},
        receive {'DOWN', K, port, C, Reason} -> Self ! {self(), Reason} end
    end) || _ <- lists:seq(1, 8)],
    [receive {P, ready} -> ok end || P <- Pids],
    {monitored_by, By} = erlang:port_info(C, monitored_by),
    {links, Links} = erlang:port_info(C, links),
    gen_tcp:close(C),
    Downs = [receive {P, R} -> R after 5000 -> no_down end || P <- Pids],
    gen_tcp:close(S),
    close(Pair),
    {lists:sort(By) =:= lists:sort(Pids), Links =:= [Self], lists:usort(Downs)}.

exiting_port() ->
    process_flag(trap_exit, true),
    {C, _} = Pair = pair([]),
    M0 = monitor(port, C),
    gen_tcp:close(C),
    Down = receive {'DOWN', M0, port, C, R0} -> R0 after 5000 -> no_down end,
    M1 = monitor(port, C),
    Noproc = receive {'DOWN', M1, port, C, R1} -> R1 after 5000 -> no_down end,
    Link = catch link(C),
    Exit = receive {'EXIT', C, R2} -> R2 after 100 -> none end,
    Errors = [catch erlang:port_command(C, <<"x">>),
              catch erlang:port_control(C, 1, <<>>),
              erlang:port_info(C)],
    close(Pair),
    {Down, Noproc, Link, Exit, [case E of {'EXIT', {W, _}} -> W; _ -> E end || E <- Errors],
     demonitor(M1), demonitor(M0)}.

%% An input event runs as `ready_input` whether the port was idle or not.
input_traced() ->
    {C, S} = Pair = pair([]),
    T = collector(),
    1 = erlang:trace(S, true, [running_ports, {tracer, T}]),
    Rs = [begin
        ok = inet:setopts(S, [{active, once}]),
        collected(T),
        ok = gen_tcp:send(C, <<N>>),
        D = receive {tcp, S, X} -> X after 5000 -> no_data end,
        {D, [norm(E, S, self()) || E <- collected(T)]}
     end || N <- lists:seq(1, 3)],
    close(Pair),
    Rs.

%% Data arrives while other processes queue operations on the receiving port.
input_and_tasks() ->
    {C, S} = Pair = pair([{packet, 4}]),
    N = 3000,
    Noise = [spawn_link(fun Loop() ->
        inet:getopts(S, [active, buffer]),
        receive stop -> ok after 0 -> Loop() end
    end) || _ <- lists:seq(1, 6)],
    ok = inet:setopts(S, [{active, true}]),
    %% One packet under way at a time: each is an input event of its own.
    Got = [begin
        ok = gen_tcp:send(C, <<I:32>>),
        receive {tcp, S, <<J:32>>} -> J after 10000 -> exit(no_data) end
    end || I <- lists:seq(1, N)],
    [P ! stop || P <- Noise],
    close(Pair),
    Got =:= lists:seq(1, N).

%% The port closes with an event on its way: no message follows the close.
input_then_close() ->
    Rs = [begin
        {C, S} = pair([]),
        ok = inet:setopts(S, [{active, true}]),
        spawn(fun() -> gen_tcp:send(C, <<"data">>) end),
        [erlang:yield() || _ <- lists:seq(1, I rem 40)],
        ok = gen_tcp:close(S),
        Early = receive {tcp, S, <<"data">>} -> ok after 0 -> ok end,
        Late = receive {tcp, S, _} = M -> M; {tcp_closed, S} = M -> M after 1 -> none end,
        gen_tcp:close(C),
        {Early, Late, erlang:port_info(S)}
    end || I <- lists:seq(1, 400)],
    lists:usort(Rs).

%% Passive again with an event on its way: the data stays for the next receive.
input_deselected() ->
    {C, S} = Pair = pair([]),
    Rs = [begin
        ok = inet:setopts(S, [{active, true}]),
        spawn(fun() -> ok = gen_tcp:send(C, <<I:32>>) end),
        [erlang:yield() || _ <- lists:seq(1, I rem 40)],
        ok = inet:setopts(S, [{active, false}]),
        receive {tcp, S, <<I:32>>} -> ok
        after 0 -> {ok, <<I:32>>} = gen_tcp:recv(S, 4, 5000), ok
        end
    end || I <- lists:seq(1, 1000)],
    close(Pair),
    lists:usort(Rs).

%% The kernel takes a part of the vector: the rest is queued and written later.
partial_send() ->
    {C, S} = Pair = pair([{sndbuf, 8192}, {recbuf, 8192}, {high_watermark, 100000000}]),
    Parts = [binary:copy(<<N>>, 100000 + N) || N <- lists:seq(1, 40)],
    ok = gen_tcp:send(C, Parts),
    {queue_size, Q} = erlang:port_info(C, queue_size),
    Bin = iolist_to_binary(Parts),
    {ok, Got} = gen_tcp:recv(S, byte_size(Bin), 20000),
    {ok, Stat} = inet:getstat(C, [send_oct, send_cnt]),
    {io, Out} = {io, Got =:= Bin},
    close(Pair),
    {Q > 0, Out, Stat}.

send_errors() ->
    {C, S} = pair([{linger, {true, 0}}]),
    gen_tcp:close(S),
    receive after 50 -> ok end,
    R1 = gen_tcp:send(C, <<"x">>),
    R2 = gen_tcp:send(C, <<"x">>),
    gen_tcp:close(C),
    {C2, S2} = pair([]),
    ok = gen_tcp:shutdown(C2, write),
    R3 = gen_tcp:send(C2, [<<"x">>, <<"y">>]),
    R4 = gen_tcp:send(S2, []),
    close({C2, S2}),
    {R1, R2, R3, R4, gen_tcp:send(C2, <<"z">>)}.
