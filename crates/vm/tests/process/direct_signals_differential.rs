//! Monitor, demonitor, link, unlink and message signals to a process that is not running, which the sender
//! acts on itself (docs/runtime/direct-signals.md), against OTP 29.1.1, together with the
//! receivers that take the signal queue: running, suspended, traced, exiting, off heap, with a
//! signal queued before, and with a queue length limit.

use arinsal_difftest::{CallResult, RefErl};

const MODULE: &str = "direct_signals_test";

const SOURCE: &str = r#"-module(direct_signals_test).
-compile([export_all, nowarn_export_all]).

%% A process that sends every message it gets to `Parent`, in order, until `stop`.
echo(Parent) ->
    receive
        stop -> ok;
        {exit, Reason} -> exit(Reason);
        Msg -> Parent ! {self(), Msg}, echo(Parent)
    end.

waiting(Fun) -> waiting(Fun, []).
waiting(Fun, Opts) ->
    P = spawn_opt(Fun, Opts),
    until_waiting(P),
    P.

until_waiting(P) ->
    case process_info(P, status) of
        {status, waiting} -> ok;
        _ -> erlang:yield(), until_waiting(P)
    end.

echoed(P, N) -> [receive {P, M} -> M after 5000 -> timeout end || _ <- lists:seq(1, N)].

rest() -> receive M -> [M | rest()] after 50 -> [] end.

down(Ref) -> receive {'DOWN', Ref, T, _, R} -> {T, R} after 5000 -> timeout end.

monitors() ->
    Me = self(),
    P = waiting(fun() -> echo(Me) end),
    R1 = monitor(process, P),
    {monitored_by, By1} = process_info(P, monitored_by),
    R2 = monitor(process, P),
    {monitored_by, By2} = process_info(P, monitored_by),
    {monitors, Mine} = process_info(Me, monitors),
    true = demonitor(R1),
    {monitored_by, By3} = process_info(P, monitored_by),
    Again = demonitor(R1),
    P ! {exit, bye},
    Down = down(R2),
    {[B =:= Me || B <- By1], [B =:= Me || B <- By2], [M =:= {process, P} || M <- Mine],
     [B =:= Me || B <- By3], Again, Down, demonitor(R2, [info]), rest()}.

%% The monitor precedes the message that makes the target exit, and the reply its DOWN.
order() ->
    Me = self(),
    P = waiting(fun() -> receive go -> Me ! reply, exit(done) end end),
    Ref = monitor(process, P),
    P ! go,
    First = receive A -> A end,
    Second = receive {'DOWN', Ref, process, P, Reason} -> Reason end,
    {First, Second, down(monitor(process, P)), rest()}.

%% A message, a link, an exit signal and more messages in one run of the sender.
mixed_order() ->
    Me = self(),
    P = waiting(fun() -> process_flag(trap_exit, true), echo(Me) end),
    P ! a,
    link(P),
    P ! b,
    exit(P, one),
    P ! c,
    Ref = monitor(process, P),
    exit(P, two),
    P ! d,
    unlink(P),
    P ! e,
    true = demonitor(Ref),
    P ! f,
    Got = [case M of {'EXIT', From, R} -> {'EXIT', From =:= Me, R}; _ -> M end
           || M <- echoed(P, 8)],
    P ! stop,
    {Got, rest()}.

running() ->
    Me = self(),
    P = spawn(fun() -> Me ! up, spin(200000), echo(Me) end),
    receive up -> ok end,
    Ref = monitor(process, P),
    [P ! N || N <- lists:seq(1, 20)],
    true = demonitor(Ref),
    Ref2 = monitor(process, P),
    P ! {exit, finished},
    {echoed(P, 20), down(Ref2), rest()}.

spin(0) -> ok;
spin(N) -> spin(N - 1).

suspended() ->
    Me = self(),
    P = waiting(fun() -> echo(Me) end),
    true = erlang:suspend_process(P),
    Ref = monitor(process, P),
    P ! a,
    P ! b,
    Info = process_info(P, [message_queue_len, messages]),
    {monitored_by, By} = process_info(P, monitored_by),
    true = demonitor(Ref),
    Silent = rest(),
    true = erlang:resume_process(P),
    {Info, lists:member(Me, By), Silent, echoed(P, 2)}.

exiting() ->
    P = waiting(fun() -> receive never -> ok end end),
    Before = monitor(process, P),
    P ! unread,
    exit(P, kill),
    During = monitor(process, P),
    P ! late,
    {down(Before), element(1, down(During)), down(monitor(process, P)), rest()}.

%% Unmatched messages stay queued, in order, on and off heap.
queued(Mode) ->
    Me = self(),
    P = waiting(fun() -> receive go -> echo(Me) end end, [{message_queue_data, Mode}]),
    [begin P ! {N, lists:seq(1, N)}, until_waiting(P) end || N <- [1, 2, 600, 3]],
    [P ! N || N <- lists:seq(1, 5)],
    until_waiting(P),
    Info = process_info(P, [message_queue_len, messages, message_queue_data]),
    P ! go,
    {Info, echoed(P, 9)}.
queued_on_heap() -> queued(on_heap).
queued_off_heap() -> queued(off_heap).

aliases() ->
    Me = self(),
    Server = waiting(fun() -> alias_server() end),
    Call = fun(Alias, Msgs) ->
        Server ! {send, Alias, Msgs, Me},
        receive sent -> ok end
    end,
    Explicit = alias(),
    Call(Explicit, [1, 2]),
    true = unalias(Explicit),
    Call(Explicit, [3]),
    Reply = alias([reply]),
    Call(Reply, [4, 5]),
    MonReply = monitor(process, Server, [{alias, reply_demonitor}]),
    Call(MonReply, [6, 7]),
    MonDemon = monitor(process, Server, [{alias, demonitor}]),
    Call(MonDemon, [8, 9]),
    true = demonitor(MonDemon),
    Call(MonDemon, [10]),
    Prio = alias([priority]),
    Call(Prio, [{prio, 11}, 12]),
    {monitors, Left} = process_info(Me, monitors),
    {rest(), Left, demonitor(MonReply, [info])}.

%% The messages of `aliases/0` go to a process that waits.
waiting_alias() ->
    Me = self(),
    P = waiting(fun() ->
        A = alias([reply]),
        B = alias(),
        Me ! {A, B},
        receive go -> ok end,
        Got = rest(),
        Me ! {got, Got, unalias(A), unalias(B)}
    end),
    receive {A, B} -> ok end,
    until_waiting(P),
    A ! 1, A ! 2, B ! 3, B ! 4,
    P ! go,
    receive Result -> Result end.

%% A reply that ends its alias, sent to a process that waits for it: by the process the alias
%% monitors (known by pid or name, idle or with signals of its own), by another one, and with
%% priority. What both sides know about the monitor afterwards, and what a second reply does.
reply_ends_alias() ->
    Me = self(),
    true = register(direct_signals_server, waiting(fun() -> reply_server() end)),
    Server = whereis(direct_signals_server),
    Other = waiting(fun() -> reply_server() end),
    {ok, Port} = gen_tcp:listen(0, [{ip, {127, 0, 0, 1}}]),
    Makes = [{plain, fun() -> alias([reply]) end},
             {monitor, fun() -> monitor(process, Server, [{alias, reply_demonitor}]) end},
             {name, fun() -> monitor(process, direct_signals_server,
                                     [{alias, reply_demonitor}]) end},
             {tag, fun() -> monitor(process, Server, [{alias, reply_demonitor}, {tag, x}]) end},
             {port, fun() -> monitor(port, Port, [{alias, reply_demonitor}]) end},
             {two, fun() -> monitor(process, Server),
                            monitor(process, Server, [{alias, reply_demonitor}]) end},
             {prio, fun() -> monitor(process, Server, [{alias, reply_demonitor}, priority]) end},
             {prio_plain, fun() -> alias([reply, priority]) end},
             {unalias, fun() -> monitor(process, Server, [{alias, explicit_unalias}]) end},
             {demonitor, fun() -> monitor(process, Server, [{alias, demonitor}]) end}],
    Rs = [begin
         {C, M} = spawn_monitor(fun() ->
             A = Make(),
             To ! {reply, A, Msgs, Extra, self()},
             Got = receive R when R =/= done -> R after 5000 -> none end,
             receive done -> ok end,
             {monitors, Mons} = process_info(self(), monitors),
             {monitored_by, By} = process_info(Server, monitored_by),
             {monitored_by, PortBy} = erlang:port_info(Port, monitored_by),
             Info = demonitor(A, [info]),
             Me ! {result, self(), {Got, length(Mons), length([B || B <- By, B =:= self()]),
                                    length(PortBy), Info, unalias(A), queued()}}
         end),
         Result = receive {result, C, X} -> X after 10000 -> no_result end,
         {process, normal} = down(M),
         {Name, To =:= Server, Extra, Result}
     end || {Name, Make} <- Makes, To <- [Server, Other], Extra <- [none, signal],
            Msgs <- [[a], [{b, lists:seq(1, 200)}, c]]],
    Left = [process_info(P, [monitored_by, links, message_queue_len]) || P <- [Server, Other]],
    gen_tcp:close(Port),
    [exit(P, kill) || P <- [Server, Other]],
    {Rs, Left}.

queued() -> receive M -> [M | queued()] after 0 -> [] end.

reply_server() ->
    process_flag(trap_exit, true),
    receive
        {reply, A, Msgs, Extra, From} ->
            %% A signal of its own to handle takes the reply through the queue.
            Extra =:= signal andalso begin
                Me = self(),
                Sent = atomics:new(1, []),
                spawn(fun() -> exit(Me, note), atomics:put(Sent, 1, 1) end),
                (fun Wait() -> atomics:get(Sent, 1) =:= 1 orelse Wait() end)()
            end,
            [A ! M || M <- Msgs],
            From ! done,
            reply_server();
        {'EXIT', _, note} ->
            reply_server()
    end.

%% The monitored process exits right after its reply: the reply arrives and no DOWN does.
reply_then_exit() ->
    lists:usort([begin
        P = waiting(fun() -> receive {A, M} -> A ! M, exit(gone) end end),
        A = monitor(process, P, [{alias, reply_demonitor}]),
        P ! {A, hello},
        Got = receive X -> X after 5000 -> none end,
        {process, _} = down(monitor(process, P)),
        {Got, rest()}
    end || _ <- lists:seq(1, 20)]).

%% A traced client, or server, sees the same events.
reply_traced() ->
    [begin
         S = waiting(fun() -> reply_server() end),
         C = waiting(fun() ->
             receive go -> ok end,
             A = case Kind of
                     plain -> alias([reply]);
                     monitor -> monitor(process, S, [{alias, reply_demonitor}])
                 end,
             S ! {reply, A, [one, two], none, self()},
             receive one -> ok end
         end),
         T = case Who of client -> C; server -> S end,
         1 = erlang:trace(T, true, [send, 'receive', procs]),
         C ! go,
         {process, normal} = down(monitor(process, C)),
         D = erlang:trace_delivered(T),
         receive {trace_delivered, T, D} -> ok end,
         exit(S, kill),
         {Kind, Who, [case E of
                          {trace, _, Ev, {reply, _, M, _, _}, _} -> {Ev, M};
                          {trace, _, Ev, {reply, _, M, _, _}} -> {Ev, M};
                          {trace, _, Ev, M, _} when is_atom(M) -> {Ev, M};
                          {trace, _, Ev, M} -> {Ev, M};
                          _ -> other
                      end || E <- rest()]}
     end || Kind <- [plain, monitor], Who <- [client, server]].

alias_server() ->
    receive
        {send, Alias, Msgs, From} ->
            [case M of
                 {prio, V} -> erlang:send(Alias, V, [priority]);
                 _ -> Alias ! M
             end || M <- Msgs],
            From ! sent,
            alias_server()
    end.

%% A receive with a timeout and no clause does not look at the queue; the next one does.
timeouts() ->
    Me = self(),
    P = waiting(fun() ->
        receive after 100 -> ok end,
        {message_queue_len, L} = process_info(self(), message_queue_len),
        A = receive b -> b after 0 -> none end,
        B = receive x -> x after 50 -> none end,
        Me ! {L, A, B, rest()}
    end),
    P ! a, P ! b, P ! c,
    receive R -> R end.

%% Receive tracing that starts after the message was sent and before the receiver got it.
trace_unfetched() ->
    Me = self(),
    [begin
         P = waiting(Fun),
         [P ! M || M <- Msgs],
         1 = erlang:trace(P, true, ['receive']),
         P ! last,
         Ref = monitor(process, P),
         {process, normal} = down(Ref),
         D = erlang:trace_delivered(P),
         receive {trace_delivered, P, D} -> ok end,
         [M || {trace, T, 'receive', M} <- rest(), T =:= P]
     end || {Fun, Msgs} <-
         [{fun() -> receive last -> ok end end, [one]},
          {fun() -> receive last -> ok end end, [one, two, lists:seq(1, 600), three]},
          {fun() -> receive after 50 -> ok end, receive last -> ok end end, [one, two]},
          {fun() -> receive last -> ok end end, []},
          {fun() -> receive one -> receive last -> ok end end end, [one, two]}]]
        ++ [Me =:= self()].

%% The process fetches its queue without a receive before the trace starts: no event for what
%% was there, whichever way it looks at the queue.
trace_after_fetch() ->
    Me = self(),
    [begin
         P = waiting(fun() ->
             receive after 100 -> ok end,
             Look(),
             Me ! looked,
             receive after 100 -> ok end,
             receive last -> ok end
         end),
         P ! one, P ! two,
         receive looked -> ok end,
         until_waiting(P),
         1 = erlang:trace(P, true, ['receive']),
         P ! last,
         {process, normal} = down(monitor(process, P)),
         D = erlang:trace_delivered(P),
         receive {trace_delivered, P, D} -> ok end,
         {Name, [M || {trace, _, 'receive', M} <- rest()]}
     end || {Name, Look} <-
         [{none, fun() -> ok end},
          {length, fun() -> process_info(self(), message_queue_len) end},
          {messages, fun() -> process_info(self(), messages) end},
          {marker, fun() -> make_ref_and_wait() end},
          {other, fun() -> process_info(Me, message_queue_len) end},
          {alive, fun() -> is_process_alive(Me) end},
          {self, fun() -> self() ! three end},
          {gc, fun() -> erlang:garbage_collect() end}]].

make_ref_and_wait() ->
    Ref = make_ref(),
    receive Ref -> ok after 0 -> ok end.

%% ... and starts the trace itself.
trace_self_after_fetch() ->
    Me = self(),
    process_flag(trap_exit, true),
    [begin
         P = waiting(fun() ->
             receive after 100 -> ok end,
             Look(),
             erlang:trace(self(), true, ['receive', {tracer, Me}]),
             receive last -> ok end
         end),
         P ! one, P ! two,
         timer:sleep(150),
         P ! last,
         {process, normal} = down(monitor(process, P)),
         D = erlang:trace_delivered(P),
         receive {trace_delivered, P, D} -> ok end,
         {Name, [M || {trace, _, 'receive', M} <- rest()]}
     end || {Name, Look} <-
         [{none, fun() -> ok end},
          {length, fun() -> process_info(self(), message_queue_len) end},
          {status, fun() -> process_info(self(), status) end},
          {marker, fun() -> make_ref_and_wait() end},
          {other, fun() -> process_info(Me, status) end},
          {alive, fun() -> is_process_alive(Me) end},
          {send, fun() -> Me ! hi end},
          {link, fun() -> link(Me), unlink(Me) end},
          {monitor, fun() -> demonitor(monitor(process, Me)) end},
          {gc, fun() -> erlang:garbage_collect() end}]].

%% ... or another process asks about it.
trace_after_inspection() ->
    [begin
         P = waiting(fun() -> receive after 100 -> ok end, receive last -> ok end end),
         P ! one, P ! two,
         Look(P),
         1 = erlang:trace(P, true, ['receive']),
         P ! last,
         {process, normal} = down(monitor(process, P)),
         D = erlang:trace_delivered(P),
         receive {trace_delivered, P, D} -> ok end,
         {Name, [M || {trace, _, 'receive', M} <- rest()]}
     end || {Name, Look} <-
         [{none, fun(_) -> ok end},
          {status, fun(P) -> process_info(P, status) end},
          {length, fun(P) -> process_info(P, message_queue_len) end},
          {alive, fun(P) -> is_process_alive(P) end},
          {monitor, fun(P) -> demonitor(monitor(process, P)) end},
          {links, fun(P) -> link(P), unlink(P) end}]].

%% The driver answers a port command of the process itself behind messages it has not looked at.
trace_unfetched_reply() ->
    Me = self(),
    {ok, L} = gen_tcp:listen(0, [{ip, {127,0,0,1}}, binary, {active, false}]),
    {ok, Port} = inet:port(L),
    P = spawn(fun() ->
        {ok, S} = gen_tcp:connect({127,0,0,1}, Port, [binary, {active, false}]),
        Me ! up,
        receive after 200 -> ok end,
        Tag = term_to_binary(make_ref(), [local]),
        true = erlang:port_command(S, [<<(byte_size(Tag)):16, Tag/binary>>, <<"x">>]),
        Me ! sent,
        receive after 200 -> ok end,
        receive last -> ok end
    end),
    receive up -> ok end,
    until_waiting(P),
    P ! one, P ! two,
    receive sent -> ok end,
    until_waiting(P),
    1 = erlang:trace(P, true, ['receive']),
    P ! last,
    {process, normal} = down(monitor(process, P)),
    D = erlang:trace_delivered(P),
    receive {trace_delivered, P, D} -> ok end,
    gen_tcp:close(L),
    [case M of {inet_reply, _, _} -> inet_reply; {inet_reply, _, _, _} -> inet_reply; _ -> M end
     || {trace, _, 'receive', M} <- rest()].

%% ... and after the receiver looked at the message: no event for that one.
trace_fetched() ->
    P = waiting(fun() -> receive last -> ok end end),
    P ! one,
    until_waiting(P),
    P ! two,
    until_waiting(P),
    1 = erlang:trace(P, true, ['receive']),
    P ! three,
    P ! last,
    {process, normal} = down(monitor(process, P)),
    D = erlang:trace_delivered(P),
    receive {trace_delivered, P, D} -> ok end,
    [M || {trace, _, 'receive', M} <- rest()].

%% A queue length limit set while the messages are queued, reported at the next receive.
long_queue() ->
    Me = self(),
    P = waiting(fun() ->
        receive after 300 -> ok end,
        receive go -> Me ! done end
    end),
    [P ! N || N <- lists:seq(1, 20)],
    erlang:system_monitor(Me, [{long_message_queue, {0, 10}}]),
    P ! go,
    Got = receive {monitor, P, long_message_queue, V} -> V after 3000 -> none end,
    receive done -> ok end,
    erlang:system_monitor(undefined),
    Got.

last_calls() ->
    Me = self(),
    P = waiting(fun() -> process_flag(save_calls, 20), echo(Me) end),
    P ! a,
    [a] = echoed(P, 1),
    until_waiting(P),
    {last_calls, Calls} = process_info(P, last_calls),
    [C || C <- Calls, is_atom(C)].

%% Many senders and receivers on all schedulers: calls with a monitor whose reference is the
%% reply alias, numbered casts, and monitors dropped before the answer. The messages of one
%% sender stay in order and every monitor is gone at the end.
stress() ->
    Me = self(),
    Servers = [spawn(fun() -> stress_server(#{}) end) || _ <- lists:seq(1, 4)],
    Clients = [spawn_monitor(fun() -> stress_client(Me, C, Servers, 1, 3000) end)
               || C <- lists:seq(1, 16)],
    Results = [receive {'DOWN', R, process, P, Reason} -> Reason end || {P, R} <- Clients],
    Left = [begin
                S ! {monitored, Me},
                receive {S, By} -> By end
            end || S <- Servers],
    {lists:usort(Results), Left, rest()}.

stress_client(_, _, _, N, Max) when N > Max -> ok;
stress_client(Me, C, Servers, N, Max) ->
    S = lists:nth(1 + (N + C) rem 4, Servers),
    S ! {cast, C, N},
    Ref = monitor(process, S, [{alias, reply_demonitor}]),
    case N rem 7 of
        0 ->
            S ! {call, Ref, C, N},
            demonitor(Ref, [flush]),
            receive {Ref, _} -> ok after 0 -> ok end;
        _ ->
            S ! {call, Ref, C, N},
            receive
                {Ref, N} -> ok;
                {'DOWN', Ref, _, _, R} -> exit({down, R})
            end
    end,
    stress_client(Me, C, Servers, N + 1, Max).

stress_server(Last) ->
    receive
        {cast, C, N} ->
            case Last of
                #{C := M} when M >= N -> exit({order, C, M, N});
                _ -> stress_server(Last#{C => N})
            end;
        {call, Ref, C, N} ->
            #{C := N} = Last,
            Ref ! {Ref, N},
            stress_server(Last);
        {monitored, From} ->
            {monitored_by, By} = process_info(self(), monitored_by),
            From ! {self(), By}
    end.
links_of(P) -> {links, L} = process_info(P, links), L.

%% Both halves of a link to a waiting process, made twice, removed and made again; the exit of
%% either side reaches the other, and does not after the removal.
links() ->
    Me = self(),
    process_flag(trap_exit, true),
    P = waiting(fun() -> process_flag(trap_exit, true), echo(Me) end),
    See = fun() -> {lists:member(P, links_of(Me)), lists:member(Me, links_of(P))} end,
    true = link(P), A = See(),
    true = link(P), B = See(),
    true = unlink(P), C = See(),
    true = unlink(P), D = See(),
    true = link(P), E = See(),
    P ! {exit, bye},
    Exit = receive {'EXIT', P, R} -> R after 5000 -> none end,
    Q = waiting(fun() -> echo(Me) end),
    true = link(Q),
    true = unlink(Q),
    M = monitor(process, Q),
    Q ! {exit, quiet},
    Down = down(M),
    {A, B, C, D, E, Exit, lists:member(P, links_of(Me)), Down, rest()}.

%% The client of a waiting process exits right after it linked: normally, and with a reason
%% the process does not trap.
link_then_exit() ->
    Me = self(),
    [begin
         P = waiting(fun() -> process_flag(trap_exit, Trap), echo(Me) end),
         {C, M} = spawn_monitor(fun() -> link(P), P ! hello, exit(Reason) end),
         {process, Reason} = down(M),
         MP = monitor(process, P),
         First = receive {P, hello} -> hello after 200 -> none end,
         Then = receive
                    {P, {'EXIT', C, R}} -> {trapped, R};
                    {'DOWN', MP, _, _, _} -> died
                after 200 -> alive
                end,
         exit(P, kill),
         {Trap, Reason, First, Then, rest() =/= []}
     end || Trap <- [true, false], Reason <- [normal, crash]].

%% Links to processes that take the signal queue.
link_queued() ->
    Me = self(),
    process_flag(trap_exit, true),
    Suspended = waiting(fun() -> echo(Me) end),
    true = erlang:suspend_process(Suspended),
    Suspended ! one,
    true = link(Suspended),
    S1 = lists:member(Me, links_of(Suspended)),
    true = unlink(Suspended),
    S2 = lists:member(Me, links_of(Suspended)),
    true = link(Suspended),
    true = erlang:resume_process(Suspended),
    [one] = echoed(Suspended, 1),
    Suspended ! {exit, resumed},
    S3 = receive {'EXIT', Suspended, R1} -> R1 after 5000 -> none end,
    Dying = waiting(fun() -> echo(Me) end),
    exit(Dying, kill),
    true = link(Dying),
    D1 = receive {'EXIT', Dying, _} -> exited after 5000 -> none end,
    true = unlink(Dying),
    Running = spawn(fun() -> spin(200000), echo(Me) end),
    [begin true = link(Running), true = unlink(Running) end || _ <- lists:seq(1, 50)],
    true = link(Running),
    R3 = lists:member(Me, links_of(Running)),
    true = unlink(Running),
    R4 = lists:member(Me, links_of(Running)),
    {S1, S2, S3, D1, R3, R4, rest()}.

%% An exit signal sent before the unlink is queued on the caller and still arrives.
unlink_behind_exit() ->
    Me = self(),
    process_flag(trap_exit, true),
    P = waiting(fun() -> receive go -> exit(Me, sent), Me ! after_exit, echo(Me) end end),
    true = link(P),
    P ! go,
    until_waiting(P),
    true = unlink(P),
    Links = {lists:member(P, links_of(Me)), lists:member(Me, links_of(P))},
    P ! {exit, later},
    {[case M of {'EXIT', P, R} -> R; _ -> M end || M <- rest()], Links}.

%% A link made with the priority option is removed as well.
priority_link() ->
    Me = self(),
    process_flag(trap_exit, true),
    P = waiting(fun() -> echo(Me) end),
    true = link(P, [priority]),
    A = {lists:member(P, links_of(Me)), lists:member(Me, links_of(P))},
    true = unlink(P),
    B = {lists:member(P, links_of(Me)), lists:member(Me, links_of(P))},
    true = link(P),
    true = link(P, [priority]),
    P ! {exit, bye},
    {A, B, receive {'EXIT', P, R} -> R after 5000 -> none end, rest()}.

%% Linked processes inherit the trace flags of a process traced with set_on_link; the events of
%% both sides of a link.
link_trace() ->
    Me = self(),
    [begin
         Peer = waiting(fun() -> echo(Me) end),
         P = waiting(fun() -> receive go -> link(Peer), unlink(Peer), Me ! linked end end),
         1 = erlang:trace(case Who of peer -> Peer; _ -> P end, true, [procs | Flags]),
         P ! go,
         receive linked -> ok end,
         {process, _} = down(monitor(process, P)),
         {flags, F} = erlang:trace_info(Peer, flags),
         [begin
              D = erlang:trace_delivered(T),
              receive {trace_delivered, T, D} -> ok end
          end || T <- [P, Peer]],
         exit(Peer, kill),
         Name = fun(X) when X =:= P -> client; (X) when X =:= Peer -> peer; (X) -> X end,
         {Who, Flags, lists:sort(F),
          [{Name(T), Event, Name(Arg)} || {trace, T, Event, Arg} <- rest()]}
     end || {Who, Flags} <- [{client, []}, {client, [set_on_link]},
                             {client, [set_on_first_link]}, {peer, []}]].

%% A sensitive process takes part like any other.
sensitive() ->
    Me = self(),
    process_flag(trap_exit, true),
    P = waiting(fun() -> process_flag(sensitive, true), echo(Me) end),
    Ref = monitor(process, P),
    true = link(P),
    P ! a, P ! b,
    true = demonitor(Ref),
    [a, b] = echoed(P, 2),
    until_waiting(P),
    Hidden = process_info(P, messages),
    P ! {exit, bye},
    {Hidden, receive {'EXIT', P, R} -> R after 5000 -> none end, rest()}.

%% What a process sees of its own queue, with nothing queued, messages, and signals queued.
flush() ->
    Me = self(),
    process_flag(trap_exit, true),
    None = process_info(Me, message_queue_len),
    Me ! a, Me ! b,
    Two = process_info(Me, [message_queue_len, messages]),
    exit(Me, self_exit),
    Three = process_info(Me, [message_queue_len, messages]),
    P = waiting(fun() -> receive go -> Me ! c, exit(Me, other), Me ! d, ok end end),
    P ! go,
    {process, _} = down(monitor(process, P)),
    Six = [case I of
               {messages, L} -> [case M of {'EXIT', P, R} -> {'EXIT', p, R};
                                           {'EXIT', Me, R} -> {'EXIT', me, R};
                                           _ -> M end || M <- L];
               _ -> I
           end || I <- process_info(Me, [message_queue_len, messages])],
    Alive = is_process_alive(P),
    Dead = spawn(fun() -> ok end),
    {process, _} = down(monitor(process, Dead)),
    {None, Two, length(element(2, lists:last(Three))), Six, Alive, is_process_alive(Dead),
     length(rest())}.

%% Port commands and controls whose answers and exits pass through the caller's queue.
flush_port() ->
    process_flag(trap_exit, true),
    Port = open_port({spawn, "cat"}, [binary, stream]),
    true = port_command(Port, <<"one">>),
    Got = receive {Port, {data, D}} -> D after 5000 -> none end,
    self() ! x,
    {connected, C} = erlang:port_info(Port, connected),
    Bad = (catch port_control(Port, 1, <<"x">>)),
    true = port_close(Port),
    Closed = (catch port_command(Port, <<"two">>)),
    {Got, C =:= self(), element(1, Bad), element(1, Closed),
     [case M of {'EXIT', Port, R} -> R; _ -> M end || M <- rest()]}.

%% Processes on all schedulers link and unlink each other, and exit while linked.
link_stress() ->
    process_flag(trap_exit, true),
    Hubs = [spawn(fun() -> process_flag(trap_exit, true), hub(0) end) || _ <- lists:seq(1, 4)],
    Clients = [spawn_monitor(fun() -> link_client(C, Hubs, 2000) end) || C <- lists:seq(1, 16)],
    Results = [receive {'DOWN', R, process, P, Reason} -> Reason end || {P, R} <- Clients],
    Left = [begin H ! {count, self()}, receive {H, N, L} -> {N, L} end end || H <- Hubs],
    {lists:usort(Results), lists:sum([N || {N, _} <- Left]), [L || {_, L} <- Left], rest()}.

hub(N) ->
    receive
        {'EXIT', _, last} -> hub(N + 1);
        {ping, From} -> From ! pong, hub(N);
        {count, From} -> From ! {self(), N, links_of(self())}
    end.

%% A server whose reply leaves more in heap fragments than its heap has free is collected when
%% the client's demonitor, or its next monitor, wakes it: before the next request is in its heap.
%% `Pad` moves the point where that happens over every position in the heap.
collection_due() ->
    [begin
         P = waiting(fun() -> counter(#{n => 0, pad => lists:seq(1, Pad)}) end,
                     [{fullsweep_after, Full}]),
         Heaps = [begin counted(How, P, N), heap_shape(P) end || N <- lists:seq(1, 40)],
         exit(P, kill),
         {Pad, Full, How, Heaps}
     end || Pad <- lists:seq(1, 24), Full <- [0, 65535], How <- [demonitor, reply_demonitor, mixed]].

%% The old map is read after the update, so that it is copied here as in OTP
%% (docs/runtime/maps-in-place-update.md).
counter(S = #{n := N}) ->
    receive
        {From, Ref, K} -> S1 = S#{n := N + K}, From ! {Ref, map_size(S)}, counter(S1);
        {add, K} -> S1 = S#{n := N + K}, 2 = map_size(S), counter(S1)
    end.

%% A message without an answer wakes the server by itself: what it leaves stays for the next one.
counted(mixed, P, K) when K rem 4 =/= 0 -> P ! {add, K}, true;
counted(mixed, P, K) -> counted(reply_demonitor, P, K);
counted(demonitor, P, K) ->
    Ref = monitor(process, P),
    P ! {self(), Ref, K},
    receive {Ref, 2} -> true = demonitor(Ref, [flush]); {'DOWN', Ref, _, _, _} -> false end;
counted(reply_demonitor, P, K) ->
    Ref = monitor(process, P, [{alias, reply_demonitor}]),
    P ! {Ref, Ref, K},
    receive {Ref, 2} -> true; {'DOWN', Ref, _, _, _} -> false end.

%% The collection of a server at rest finds the heap over the limit: the client has its answer,
%% and the server dies before the next request.
limit_at_rest() ->
    [begin
         {P, M} = spawn_opt(fun() -> keeper([]) end,
                            [monitor, {fullsweep_after, Full},
                             {max_heap_size, #{size => Size, kill => true, error_logger => false}}]),
         Kept = kept_until_down(How, P, lists:seq(1, Len), 0),
         {Size, Len, Full, How, Kept, receive {'DOWN', M, _, _, Why} -> Why end}
     end || Size <- [1000, 5000, 20000], Len <- [10, 100, 1000], Full <- [0, 65535],
            How <- [demonitor, reply_demonitor]].

keeper(L) -> receive {From, Ref, V} -> From ! {Ref, 2}, keeper([V | L]) end.

kept_until_down(How, P, V, N) ->
    case until_waiting_or_dead(P) andalso counted(How, P, V) of
        true -> kept_until_down(How, P, V, N + 1);
        false -> N
    end.

until_waiting_or_dead(P) ->
    case process_info(P, status) of
        {status, waiting} -> true;
        undefined -> false;
        _ -> erlang:yield(), until_waiting_or_dead(P)
    end.

%% A server that keeps its requests pays for each collection in the turn that made it due, though
%% it handles no demonitor. The bound is far above a turn without one, and no cost lies near it.
cost_at_rest() ->
    [begin
         P = waiting(fun() -> keeper([]) end, [{fullsweep_after, Full}]),
         Collected = costly_turns(How, P, 3000, reductions(P)),
         exit(P, kill),
         {Full, How, Collected}
     end || Full <- [0, 65535], How <- [demonitor, reply_demonitor]].

costly_turns(_, _, 0, _) -> [];
costly_turns(How, P, N, Before) ->
    true = counted(How, P, N),
    case reductions(P) of
        After when After - Before > 240 -> [N | costly_turns(How, P, N - 1, After)];
        After -> costly_turns(How, P, N - 1, After)
    end.

reductions(P) ->
    until_waiting(P),
    {reductions, R} = process_info(P, reductions),
    R.

heap_shape(P) ->
    until_waiting(P),
    {_, Info} = process_info(P, garbage_collection_info),
    [proplists:get_value(K, Info)
     || K <- [heap_size, heap_block_size, old_heap_size, old_heap_block_size, mbuf_size]].

link_client(C, Hubs, 0) ->
    link(lists:nth(1 + C rem 4, Hubs)),
    exit(last);
link_client(C, Hubs, N) ->
    H = lists:nth(1 + (N + C) rem 4, Hubs),
    link(H),
    case N rem 3 of
        0 -> H ! {ping, self()}, receive pong -> ok end;
        _ -> ok
    end,
    unlink(H),
    link_client(C, Hubs, N - 1).
"#;

fn compare(function: &str, schedulers: usize) {
    let reference =
        RefErl::start_with_erl_args(&["+S", &format!("{schedulers}:{schedulers}")]).expect("OTP");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let expected = reference.call(MODULE, function, &[]);
    crate::common::Vm::request_eval_plus_s(schedulers);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled(MODULE, function, &[], schedulers)
        .unwrap();
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term), "{function}");
}

macro_rules! cases {
    ($($name:ident: $schedulers:expr;)*) => {$(
        #[test]
        fn $name() {
            compare(stringify!($name), $schedulers);
        }
    )*};
}

cases! {
    monitors: 1;
    collection_due: 1;
    limit_at_rest: 1;
    cost_at_rest: 1;
    order: 1;
    mixed_order: 1;
    running: 2;
    suspended: 1;
    exiting: 1;
    queued_on_heap: 1;
    queued_off_heap: 1;
    aliases: 1;
    waiting_alias: 1;
    reply_ends_alias: 2;
    reply_then_exit: 1;
    reply_traced: 1;
    timeouts: 1;
    trace_unfetched: 1;
    trace_after_fetch: 1;
    trace_self_after_fetch: 1;
    trace_after_inspection: 1;
    trace_unfetched_reply: 1;
    trace_fetched: 1;
    long_queue: 1;
    last_calls: 1;
    stress: 4;
    links: 1;
    link_then_exit: 1;
    link_queued: 2;
    unlink_behind_exit: 1;
    priority_link: 1;
    link_trace: 1;
    sensitive: 1;
    flush: 1;
    flush_port: 1;
    link_stress: 4;
}
