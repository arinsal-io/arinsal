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
result(send_errors) -> send_errors();
result(received_data) -> received_data();
result(send_shapes) -> send_shapes();
result(send_shapes_queued) -> send_shapes_queued();
result(send_shapes_traced) -> send_shapes_traced();
result(send_shapes_busy) -> send_shapes_busy();
result(caller_traced_lists) -> caller_traced_lists();
result(caller_profiled_lists) -> caller_profiled_lists();
result(local_terms) -> local_terms().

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
%% The caller of a command: a length and a local term, whose hash differs in every run.
norm(<<Len:16, 131, 121, Rest/binary>>, _, _) when byte_size(Rest) >= Len - 2 ->
    {caller, binary:part(Rest, Len - 2, byte_size(Rest) - Len + 2)};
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

%% Data as a binary, a list, and a binary behind a list of its first bytes; on the heap and off
%% it; as a message and as the result of a receive; for a traced port, a traced owner, an owner
%% with its messages off the heap, and one that is gone.
received_data() ->
    Sizes = [1, 63, 64, 65, 300, 5000],
    Data = fun(N) -> binary:part(binary:copy(<<"0123456789">>, 1 + N div 10), 0, N) end,
    Forms = [begin
        {C, S} = Pair = pair([Mode, {packet, 4}, {header, Header}]),
        Active = [begin
            ok = inet:setopts(S, [{active, A}]),
            ok = gen_tcp:send(C, Data(N)),
            R = receive {tcp, S, D} -> D after 5000 -> no_data end,
            ok = inet:setopts(S, [{active, false}]),
            {is_binary(R), R}
        end || N <- Sizes, A <- [once, true]],
        Passive = [begin
            Early = N rem 2 =:= 0,
            Early andalso (ok = gen_tcp:send(C, Data(N))),
            Early orelse spawn(fun() -> receive after 20 -> gen_tcp:send(C, Data(N)) end end),
            gen_tcp:recv(S, 0, 5000)
        end || N <- Sizes],
        {ok, Stat} = inet:getstat(S, [recv_oct, recv_cnt]),
        close(Pair),
        {Mode, Header, Active, Passive, Stat}
    end || {Mode, Header} <- [{binary, 0}, {binary, 1}, {binary, 64}, {binary, 400}, {list, 0},
                              {list, 2}]],
    {Forms, received_traced(Data), received_off_heap(Data), received_no_owner(Data)}.

received_traced(Data) ->
    [begin
        {C, S} = Pair = pair([{packet, 4}]),
        T = collector(),
        1 = erlang:trace(case Who of port -> S; owner -> self() end, true,
                         [send, 'receive', {tracer, T}]),
        Got = [begin
            ok = inet:setopts(S, [{active, once}]),
            ok = gen_tcp:send(C, Data(N)),
            receive {tcp, S, D} -> D =:= Data(N) after 5000 -> no_data end
        end || N <- [3, 300]],
        1 = erlang:trace(case Who of port -> S; owner -> self() end, false, [all]),
        Events = [case E of
            {trace, _, 'receive', {tcp, S, D}} -> {'receive', D};
            {trace, _, send, {tcp, S, D}, _} -> {send, D};
            _ -> other
        end || E <- collected(T)],
        close(Pair),
        {Who, Got, Events}
    end || Who <- [port, owner]].

received_off_heap(Data) ->
    process_flag(message_queue_data, off_heap),
    {C, S} = Pair = pair([{packet, 4}]),
    ok = inet:setopts(S, [{active, true}]),
    [ok = gen_tcp:send(C, Data(N)) || N <- [3, 300, 70]],
    Got = [receive {tcp, S, D} -> D after 5000 -> no_data end || _ <- [1, 2, 3]],
    close(Pair),
    process_flag(message_queue_data, on_heap),
    Got.

received_no_owner(Data) ->
    {C, S} = pair([{packet, 4}]),
    {P, M} = spawn_monitor(fun() -> receive go -> ok end end),
    ok = gen_tcp:controlling_process(S, P),
    ok = gen_tcp:send(C, Data(300)),
    exit(P, kill),
    receive {'DOWN', M, process, P, Reason} -> ok end,
    R = gen_tcp:recv(C, 0, 5000),
    gen_tcp:close(C),
    {Reason, R}.

%% Commands of one entry, of several, and of more entries or copied bytes than a short command
%% has, from every kind of binary; and terms that are not iodata.
shapes() ->
    Big = binary:copy(<<"0123456789abcdef">>, 20),
    <<_:3, Unaligned:200/binary, _/bits>> = Big,
    <<_:5/binary, Sub:100/binary, _/binary>> = Big,
    <<_:4, Bits:77/bits, _/bits>> = Big,
    Small = <<"small">>,
    [Small, Big, Sub, Unaligned, [], <<>>, [<<>>, [], [[]]], "list", [1, 2 | Small], [1 | Big],
     [Big | Big], [Big, Small, Big], [Small, Big, "x", Small, Sub, $y | Unaligned],
     [[[[$a], Small], [Big | Small]], [] | Small],
     lists:duplicate(127, $a), lists:duplicate(128, $b), lists:duplicate(129, $c),
     [lists:duplicate(100, $d), Big, lists:duplicate(28, $e)],
     [lists:duplicate(100, $d), Big, lists:duplicate(29, $e)],
     lists:duplicate(15, Big), lists:duplicate(16, Big), lists:duplicate(40, [Big, $z]),
     lists:duplicate(7, [Big, $z]), lists:duplicate(8, [$z, Big]),
     [binary:copy(<<"h">>, 64), binary:copy(<<"i">>, 65)],
     [binary:copy(<<"h">>, 64), binary:copy(<<"i">>, 64)],
     Bits, [Small, Bits], [Big, 256], [Big | 1], [Big, -1], [a], [Big, self()], [1.0], {Big},
     [Small, #{}], [Big | a]].

send_shapes() ->
    [begin
        {C, S} = Pair = pair([{packet, Packet}]),
        Rs = [begin
            Sent = gen_tcp:send(C, Data),
            Direct = catch erlang:port_command(C, [Data, {}]),
            Got = case catch iolist_size(Data) of
                Size when is_integer(Size), Sent =:= ok, Size + Packet > 0 ->
                    {ok, Bin} = gen_tcp:recv(S, case Packet of 0 -> Size; _ -> 0 end, 5000),
                    {Size, Bin =:= iolist_to_binary(Data)};
                Other -> {none, is_integer(Other)}
            end,
            {Sent, element(1, element(2, Direct)), Got}
        end || Data <- shapes()],
        {ok, Stat} = inet:getstat(C, [send_oct, send_cnt, send_max]),
        close(Pair),
        {Packet, Rs, Stat}
     end || Packet <- [0, 1, 2, 4], Packet =/= 1] ++ packet_1().

%% One length byte: longer commands are refused.
packet_1() ->
    {C, S} = Pair = pair([{packet, 1}]),
    Rs = [case gen_tcp:send(C, D) of
              ok -> {ok, B} = gen_tcp:recv(S, 0, 5000), {ok, B =:= iolist_to_binary(D)};
              E -> E
          end || D <- [<<"a">>, [<<"a">>, "bc"], lists:duplicate(255, $x),
                       binary:copy(<<"y">>, 255), []]],
    Long = gen_tcp:send(C, binary:copy(<<"y">>, 256)),
    close(Pair),
    [{1, Rs, Long}].

good_shapes() -> [D || D <- shapes(), is_integer(catch iolist_size(D))].

%% The same commands behind a queue the kernel does not take yet: the driver keeps them. The
%% sender's own binaries and lists are gone by the time they are written.
send_shapes_queued() ->
    {C, S} = Pair = pair([{sndbuf, 8192}, {recbuf, 8192}, {high_watermark, 100000000}]),
    Head = binary:copy(<<"head">>, 1000000),
    ok = gen_tcp:send(C, Head),
    {queue_size, Q} = erlang:port_info(C, queue_size),
    {P, M} = spawn_monitor(fun() ->
        [ok = gen_tcp:send(C, D) || _ <- [1, 2, 3], D <- good_shapes()]
    end),
    receive {'DOWN', M, process, P, normal} -> ok end,
    garbage_collect(),
    All = iolist_to_binary([Head, [good_shapes() || _ <- [1, 2, 3]]]),
    {ok, Got} = gen_tcp:recv(S, byte_size(All), 20000),
    close(Pair),
    {Q > 0, Got =:= All}.

%% A traced port shows each command.
send_shapes_traced() ->
    {C, S} = Pair = pair([]),
    T = collector(),
    1 = erlang:trace(C, true, [send, 'receive', running_ports, {tracer, T}]),
    [ok = gen_tcp:send(C, D) || D <- good_shapes()],
    All = iolist_to_binary(good_shapes()),
    {ok, Got} = gen_tcp:recv(S, byte_size(All), 5000),
    Events = [norm(E, C, self()) || E <- collected(T)],
    close(Pair),
    {Got =:= All, Events}.

%% Commands to a port that others keep busy are scheduled with their data.
send_shapes_busy() ->
    {C, S} = Pair = pair([{packet, 4}]),
    Noise = [spawn_link(fun Loop() ->
        inet:getopts(C, [active, buffer]),
        receive stop -> ok after 0 -> Loop() end
    end) || _ <- lists:seq(1, 6)],
    Rs = [begin
        ok = gen_tcp:send(C, D),
        {ok, B} = gen_tcp:recv(S, 0, 5000),
        B =:= iolist_to_binary(D)
    end || _ <- lists:seq(1, 50), D <- good_shapes()],
    [P ! stop || P <- Noise],
    close(Pair),
    lists:usort(Rs).

%% The caller is traced as running: each port operation shows it going out and in.
caller_traced_lists() ->
    [begin
        T = collector(),
        {P, M} = spawn_monitor(fun() ->
            {C, _} = Pair = pair([]),
            1 = erlang:trace(self(), true, Flags ++ [{tracer, T}]),
            {_, _} = {lists_ops(C), erlang:trace(self(), false, [all])},
            close(Pair)
        end),
        receive {'DOWN', M, process, P, Reason} -> ok end,
        {Flags, Reason, [case E of
                             {trace, _, Ev, _} when Ev =:= in; Ev =:= out -> Ev;
                             {trace, _, Ev, _} -> Ev;
                             {trace, _, Ev, _, _} -> Ev
                         end || E <- collected(T)]}
     end || Flags <- [[running], [procs], [exiting]]].

%% Profiled processes: only `exclusive` shows the caller inactive in every port operation.
caller_profiled_lists() ->
    [begin
        {C, _} = Pair = pair([]),
        Prof = collector(),
        Me = self(),
        erlang:system_profile(Prof, Opts),
        [demonitor(monitor(port, C)) || _ <- lists:seq(1, 500)],
        N = length([P || {profile, P, inactive, _, _} <- collected(Prof), P =:= Me]),
        R = lists_ops(C),
        erlang:system_profile(undefined, []),
        close(Pair),
        {Opts, N >= 1000, N < 500, R}
     end || Opts <- [[runnable_procs], [runnable_procs, exclusive],
                     [runnable_ports, runnable_procs, exclusive]]].

%% `term_to_binary(T, [local])` is read back, and refused after any change.
%% The funs and term_to_iovec/2 are in term_to_binary_local: erl does not read all its own bytes for
%% them.
local_terms() ->
    Big = binary:copy(<<"0123456789abcdef">>, 20),
    Terms = [make_ref(), self(), 1, [], {}, "text", Big, [Big, Big], lists:seq(1, 3000),
             #{a => Big, b => [Big | tail]}, binary:copy(Big, 1000),
             lists:duplicate(300, Big), <<1:3>>],
    %% With a time slice of its own, which is enough for the largest of these terms: OTP takes a
    %% changed term when the check of its hash does not end in the slice of the call.
    Refused = fun(B) -> erlang:yield(), try binary_to_term(B), false catch error:badarg -> true end end,
    Flip = fun(B, Bit) ->
        <<A:Bit/bits, X:1, Z/bits>> = B,
        <<A/bits, (1 - X):1, Z/bits>>
    end,
    [begin
        B = term_to_binary(T, [local]),
        N = bit_size(B),
        %% The first two bytes name the format; the change of them is another format.
        Bits = lists:usort([16 + (I * 7919) rem (N - 16) || I <- lists:seq(1, 200)]),
        {Refused(B) orelse binary_to_term(B) =:= T,
         B =:= term_to_binary(T, [local]),
         lists:usort([Refused(Flip(B, Bit)) || Bit <- Bits]),
         Refused(binary:part(B, 0, byte_size(B) - 1))}
     end || T <- Terms].
