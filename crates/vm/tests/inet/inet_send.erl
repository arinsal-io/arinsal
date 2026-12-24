%% `prim_inet:send/3` with everything that can observe its steps, and without
%% (docs/runtime/inet-send.md).
-module(inet_send).
-export([run/1, call/2]).
-compile(nowarn_deprecated_catch).

run({Case, Arg}) -> isolated(fun() -> inet_send:call(Case, Arg) end);
run(Case) -> isolated(fun() -> inet_send:call(Case, none) end).

isolated(Fun) ->
    catch ets:new(ac_tab, [named_table, public, set]),
    Self = self(),
    {Pid, Ref} = spawn_opt(fun() -> Self ! {self(), Fun()} end,
                           [monitor, {min_heap_size, 100000}]),
    receive
        {Pid, Result} -> demonitor(Ref, [flush]), Result;
        {'DOWN', Ref, process, Pid, Reason} -> {down, Reason}
    after 60000 -> timeout
    end.

call(results, none) -> results();
call(bad_arguments, none) -> bad_arguments();
call(closed, none) -> closed();
call(linked_exit, none) -> linked_exit();
call(active_exit, none) -> active_exit();
call(partial, none) -> partial();
call(options, none) -> options();
call(mailbox, none) -> mailbox();
call(signal_order, none) -> signal_order();
call(exit_order, none) -> exit_order();
call(process_trace, none) -> process_trace();
call(port_trace, none) -> port_trace();
call(call_trace, none) -> call_trace();
call(call_count, none) -> call_count();
call(seq_trace, none) -> seq_trace_();
call(last_calls, none) -> last_calls();
call(system_monitor, none) -> system_monitor();
call(counters, none) -> counters();
call(references, none) -> references();
call(shared, none) -> shared();
call(datagram, none) -> datagram();
call(reductions, none) -> reductions();
call(own_module, Beam) -> own_module(Beam);
call(paths, none) -> paths();
call(other_module_paths, Beam) -> other_module_paths(Beam);
call(covered, Beam) -> covered(Beam);
call(own_erlang, Beam) -> own_erlang(Beam);
call(saved_calls, none) -> saved_calls();
call(preempted, none) -> preempted().

pair(Extra) -> pair(Extra, Extra).

pair(ExtraC, ExtraS) ->
    Opts = [{inet_backend, inet}, binary, {active, false}],
    {ok, L} = gen_tcp:listen(0, Opts ++ [{ip, {127,0,0,1}} | ExtraS]),
    {ok, Port} = inet:port(L),
    {ok, C} = gen_tcp:connect({127,0,0,1}, Port, Opts ++ [{nodelay, true} | ExtraC], 5000),
    {ok, S} = gen_tcp:accept(L, 5000),
    gen_tcp:close(L),
    {C, S}.

close({C, S}) -> gen_tcp:close(C), gen_tcp:close(S).

flush() -> receive M -> [M | flush()] after 100 -> [] end.

collector() -> spawn(fun() -> collect([]) end).

collect(Acc) ->
    receive
        {get, From} -> From ! {self(), lists:reverse(Acc)}, collect([]);
        Msg -> collect([Msg | Acc])
    end.

collected(Pid) ->
    receive after 100 -> ok end,
    Pid ! {get, self()},
    receive {Pid, Msgs} -> Msgs after 5000 -> no_collector end.

%% References, pids and the header of a command differ from run to run.
norm(T) when is_tuple(T) -> list_to_tuple(norm(tuple_to_list(T)));
norm([H | T]) -> [norm(H) | norm(T)];
norm(R) when is_reference(R) -> ref;
norm(P) when is_pid(P) -> pid;
norm(P) when is_port(P) -> port;
norm(F) when is_function(F) -> function;
norm(<<Len:16, 131, 121, Rest/binary>>) when byte_size(Rest) >= Len - 2 ->
    Skip = Len - 2,
    <<_:Skip/binary, Data/binary>> = Rest,
    {command, Data};
norm(<<131, 121, _:20/binary, _/binary>>) -> encoded_reference;
norm(X) -> X.

shapes() ->
    [<<>>, [], "a", <<"bin">>, ["l", [<<"i">>, $s], <<"t">> | <<"tail">>],
     binary:copy(<<"x">>, 63), binary:copy(<<"y">>, 65), lists:duplicate(300, $z),
     [binary:copy(<<"p">>, 1000), <<"q">>, binary:copy(<<"r">>, 5000)],
     binary:part(binary:copy(<<"s">>, 500), 3, 400),
     lists:duplicate(40, <<"segment">>)].

results() ->
    [begin
         {C, S} = Pair = pair(Opts),
         Rs = [begin
                   R = prim_inet:send(C, D),
                   Got = case iolist_size(D) of
                             0 when Opts =:= [] -> nothing;
                             N when Opts =:= [] -> gen_tcp:recv(S, N, 5000);
                             _ when R =:= ok -> gen_tcp:recv(S, 0, 5000);
                             _ -> nothing
                         end,
                   {R, Got}
               end || D <- shapes()],
         Same = gen_tcp:send(C, <<"end">>),
         close(Pair),
         {Opts, Rs, Same, flush()}
     end || Opts <- [[], [{packet, 1}], [{packet, 2}], [{packet, 4}], [{packet, 4}, {delay_send, true}]]].

%% Bad data ends the port, whose exit signal follows the result.
bad_arguments() ->
    process_flag(trap_exit, true),
    Fresh = fun(D, O) ->
        {C, S} = Pair = pair([]),
        Rs = [catch_send(C, D, O), catch_send(C, <<"good">>, [])],
        close(Pair),
        catch unlink(S),
        {D, O, Rs, norm(flush())}
    end,
    {ok, U} = gen_udp:open(0, [{inet_backend, inet}, {ip, {127,0,0,1}}]),
    %% NEW_PORT_EXT and V4_PORT_EXT of a port `7` of another node.
    Far = [binary_to_term(<<131, 89, 119, 3, "a@b", 7:32, 1:32>>),
           binary_to_term(<<131, 120, 119, 3, "a@b", 7:64, 1:32>>)],
    Ps = [{norm(P), catch_send(P, <<"abc">>, [])} || P <- [U, foo, self(), 1 | Far]],
    gen_udp:close(U),
    {[Fresh(D, []) || D <- [foo, {a}, [foo], [256], [-1], [<<1:3>>], <<1:7>>, [<<"ok">>, x], 1,
                            [a | b]]],
     Ps,
     [Fresh(<<"abc">>, O) || O <- [foo, [foo], [nosuspend], [force], [nosuspend | x]]],
     norm(flush())}.

catch_send(P, D, O) ->
    try prim_inet:send(P, D, O)
    catch Class:Reason:Stack ->
        {Class, Reason, [{M, F, if is_list(A) -> length(A); true -> A end}
                         || {M, F, A, _} <- Stack, M =:= prim_inet orelse M =:= erlang]}
    end.

until_error(_, 0) -> no_error;
until_error(C, N) ->
    case prim_inet:send(C, <<"abc">>) of
        ok -> receive after 5 -> until_error(C, N - 1) end;
        Error -> Error
    end.

closed() ->
    process_flag(trap_exit, true),
    [begin
         {C, S} = pair(Opts),
         case How of
             own -> gen_tcp:close(C);
             port_close -> port_close(C);
             peer -> gen_tcp:close(S);
             abort -> inet:setopts(S, [{linger, {true, 0}}]), gen_tcp:close(S);
             shutdown -> gen_tcp:shutdown(C, write)
         end,
         R = until_error(C, 400),
         R2 = prim_inet:send(C, <<"again">>),
         Msgs = norm(flush()),
         catch gen_tcp:close(C),
         gen_tcp:close(S),
         flush(),
         {How, Opts, R, R2, Msgs}
     end || How <- [own, port_close, peer, abort, shutdown],
            Opts <- [[], [{show_econnreset, true}], [{exit_on_close, false}],
                     [{exit_on_close, false}, {show_econnreset, true}]]].

%% The driver ends an active socket when a write fails: the exit signal and the messages of the
%% port reach its owner before the send returns.
linked_exit() ->
    [begin
         Self = self(),
         {P, M} = spawn_monitor(fun() ->
             process_flag(trap_exit, Trap),
             {C, S} = pair([{show_econnreset, true}, {active, false}]),
             unlink(S),
             inet:setopts(S, [{linger, {true, 0}}]),
             gen_tcp:close(S),
             R = until_error(C, 400),
             {messages, Msgs} = process_info(self(), messages),
             Self ! {result, self(), R, norm(Msgs), erlang:port_info(C)}
         end),
         receive {'DOWN', M, process, P, Reason} -> ok end,
         {Trap, Reason, [norm({R, Ms, I}) || {result, _, R, Ms, I} <- flush()]}
     end || Trap <- [true, false]].

%% An active socket ends its port when a write fails. Its write side is shut down and the peer is
%% open, so the write meets the error and no input event does.
active_exit() ->
    process_flag(trap_exit, true),
    [begin
         {C, S} = pair([{active, true} | Opts]),
         ok = gen_tcp:shutdown(C, write),
         R = prim_inet:send(C, <<"abc">>),
         {messages, Now} = process_info(self(), messages),
         {links, Links} = process_info(self(), links),
         Port = erlang:port_info(C, connected),
         Left = norm(flush()),
         gen_tcp:close(S),
         catch gen_tcp:close(C),
         flush(),
         {Opts, R, [norm(M) || M <- Now, element(2, M) =:= C], lists:member(C, Links), norm(Port),
          lists:sort(Left)}
     end || Opts <- [[], [{exit_on_close, false}]], _ <- lists:seq(1, 5)].

partial() ->
    Big = binary:copy(<<"0123456789abcdef">>, 256 * 1024),
    {C, S} = pair([{sndbuf, 65536}, {high_watermark, 65536},
                   {low_watermark, 1024}]),
    Self = self(),
    %% The rest of the data is queued; the answers of the next commands wait for the queue.
    First = prim_inet:send(C, Big),
    Later = fun(Tag, D) ->
        spawn_link(fun() -> Self ! {Tag, prim_inet:send(C, D)} end),
        receive {Tag, _} -> early after 100 -> waits end
    end,
    Waits = [Later(second, <<"second">>), Later(third, <<"third">>)],
    {ok, Got} = gen_tcp:recv(S, byte_size(Big), 30000),
    {ok, Rest} = gen_tcp:recv(S, 11, 30000),
    Answers = [receive {Tag, R} -> R after 5000 -> none end || Tag <- [second, third]],
    Last = prim_inet:send(C, <<"last">>),
    {ok, End} = gen_tcp:recv(S, 4, 5000),
    ok = inet:setopts(C, [{send_timeout, 50}]),
    ok = prim_inet:send(C, Big),
    Timeout = gen_tcp:send(C, <<"late">>),
    gen_tcp:close(S),
    gen_tcp:close(C),
    {First, Waits, Got =:= Big, Rest, Answers, Last, End, Timeout, norm(flush())}.

options() ->
    {C, S} = Pair = pair([]),
    Rs = [begin
              ok = inet:setopts(C, [O]),
              R = [prim_inet:send(C, <<"abcd">>), gen_tcp:send(C, <<"efgh">>)],
              {O, R, gen_tcp:recv(S, 8, 5000)}
          end || O <- [{delay_send, true}, {delay_send, false}, {nodelay, false}, {nodelay, true},
                       {send_timeout, 1000}, {active, true}, {active, once}, {active, 3},
                       {active, false}]],
    close(Pair),
    {Rs, norm(flush())}.

%% Messages that look like the answer stay where they are.
mailbox() ->
    [begin
         process_flag(message_queue_data, Q),
         {C, S} = Pair = pair([]),
         self() ! {inet_reply, C, {error, fake}},
         self() ! {inet_reply, C, {error, fake}, make_ref()},
         self() ! {inet_reply, S, ok, make_ref()},
         self() ! {'DOWN', make_ref(), port, C, normal},
         self() ! before,
         Rs = [prim_inet:send(C, <<"abc">>) || _ <- [1, 2, 3]],
         self() ! 'after',
         {message_queue_len, Len} = process_info(self(), message_queue_len),
         Msgs = norm(flush()),
         Info = [erlang:port_info(C, monitored_by), process_info(self(), monitors)],
         close(Pair),
         {Q, Rs, Len, Msgs, Info}
     end || Q <- [on_heap, off_heap]].

%% A command, a close and a new owner sent before the send are done before it.
signal_order() ->
    process_flag(trap_exit, true),
    Self = self(),
    Try = fun(Before) ->
        {C, S} = pair([]),
        X = Before(C),
        R = prim_inet:send(C, <<"abc">>),
        Got = gen_tcp:recv(S, 0, 300),
        Msgs = norm(flush()),
        catch gen_tcp:close(C),
        gen_tcp:close(S),
        flush(),
        {norm(X), R, Got, Msgs}
    end,
    [Try(fun(C) -> [C ! {Self, close} || _ <- [1]], ok end),
     Try(fun(C) -> exit(C, kill) end),
     Try(fun(C) -> exit(C, normal) end),
     Try(fun(C) -> C ! {self(), {connect, Self}}, ok end),
     Try(fun(C) -> unlink(C) end),
     Try(fun(C) -> erlang:port_connect(C, spawn(fun() -> receive after 2000 -> ok end end)) end),
     Try(fun(C) -> P = spawn(fun() -> prim_inet:send(C, <<"first">>) end),
                   R = monitor(process, P),
                   receive {'DOWN', R, _, _, _} -> ok end end)].

%% An exit signal sent to the caller before the send ends it at the send or before.
exit_order() ->
    {C, S} = Pair = pair([]),
    {P, M} = spawn_monitor(fun() ->
        receive go -> ok end,
        exit(self(), stop),
        prim_inet:send(C, <<"never">>)
    end),
    P ! go,
    Reason = receive {'DOWN', M, process, P, R} -> R end,
    Got = gen_tcp:recv(S, 0, 100),
    close(Pair),
    {Reason, Got}.

process_trace() ->
    [begin
         T = collector(),
         {C, S} = Pair = pair([]),
         1 = erlang:trace(self(), true, [{tracer, T} | Flags]),
         R = prim_inet:send(C, <<"abc">>),
         1 = erlang:trace(self(), false, [all]),
         Got = gen_tcp:recv(S, 3, 5000),
         close(Pair),
         {Flags, R, Got, [norm(E) || E <- collected(T)]}
     end || Flags <- [[send], ['receive'], [procs], [send, 'receive', procs, ports]]].

port_trace() ->
    [begin
         T = collector(),
         {C, S} = Pair = pair([]),
         1 = erlang:trace(C, true, [{tracer, T} | Flags]),
         R = [prim_inet:send(C, <<"abc">>), prim_inet:send(C, ["d", <<"ef">>])],
         1 = erlang:trace(C, false, [all]),
         Got = gen_tcp:recv(S, 6, 5000),
         close(Pair),
         {Flags, R, Got, [norm(E) || E <- collected(T)]}
     end || Flags <- [[send], ['receive'], [ports], [running_ports], [send, 'receive', ports]]].

functions() ->
    [{prim_inet, send, 3}, {prim_inet, send, 4}, {erlang, monitor, 2}, {erlang, port_command, 3},
     {erts_internal, port_command, 3}, {erlang, demonitor, 2}, {erlang, term_to_binary, 2}].

call_trace() ->
    {C, S} = Pair = pair([]),
    Rs = [begin
              T = collector(),
              1 = erlang:trace_pattern(MFA, [{'_', [], [{return_trace}]}], [Type]),
              1 = erlang:trace(self(), true, [call, {tracer, T}]),
              R = prim_inet:send(C, <<"abc">>),
              1 = erlang:trace(self(), false, [all]),
              1 = erlang:trace_pattern(MFA, false, [Type]),
              Untraced = prim_inet:send(C, <<"def">>),
              Got = gen_tcp:recv(S, 6, 5000),
              {MFA, Type, R, Untraced, Got, [norm(E) || E <- collected(T)]}
          end || {_, F, _} = MFA <- functions(), Type <- [local, global],
                 Type =:= local orelse F =/= send],
    close(Pair),
    Rs.

call_count() ->
    {C, S} = Pair = pair([]),
    Rs = [begin
              1 = erlang:trace_pattern(MFA, true, [call_count]),
              R = [prim_inet:send(C, <<"abc">>) || _ <- [1, 2, 3]],
              Count = erlang:trace_info(MFA, call_count),
              1 = erlang:trace_pattern(MFA, false, [call_count]),
              Got = gen_tcp:recv(S, 9, 5000),
              {MFA, R, Count, Got}
          end || MFA <- functions()],
    T = collector(),
    1 = erlang:trace_pattern({erlang, monitor, 2}, true, [{meta, T}]),
    M = prim_inet:send(C, <<"abc">>),
    1 = erlang:trace_pattern({erlang, monitor, 2}, false, [meta]),
    Meta = [norm({element(2, E), element(3, E), element(4, E)}) || E <- collected(T)],
    close(Pair),
    {Rs, M, Meta}.

seq_trace_() ->
    {C, S} = Pair = pair([]),
    T = collector(),
    seq_trace:set_system_tracer(T),
    seq_trace:set_token(label, 17),
    [seq_trace:set_token(F, true) || F <- [send, 'receive', print]],
    R = prim_inet:send(C, <<"abc">>),
    Serial = seq_trace:get_token(serial),
    self() ! hello,
    receive hello -> ok end,
    seq_trace:set_token([]),
    seq_trace:set_system_tracer(false),
    Got = gen_tcp:recv(S, 3, 5000),
    close(Pair),
    {R, Serial, Got, [norm(E) || E <- collected(T)]}.

last_calls() ->
    {C, S} = Pair = pair([]),
    process_flag(save_calls, 20),
    R = prim_inet:send(C, <<"abc">>),
    {last_calls, Calls} = process_info(self(), last_calls),
    process_flag(save_calls, 0),
    Got = gen_tcp:recv(S, 3, 5000),
    close(Pair),
    {R, Got, [X || {M, _, _} = X <- Calls, M =/= inet_send]}.

system_monitor() ->
    T = collector(),
    {C, S} = Pair = pair([]),
    [self() ! filler || _ <- [1, 2, 3]],
    erlang:system_monitor(T, [{long_message_queue, {0, 3}}]),
    erlang:yield(),
    R1 = prim_inet:send(C, <<"abc">>),
    erlang:system_monitor(undefined),
    Queue = [E || E = {monitor, P, _, _} <- collected(T), P =:= self()],
    %% The reply is the message that reaches the limit, or one short of it.
    Reached = [begin
                   erlang:system_monitor(T, [{long_message_queue, {0, Limit}}]),
                   erlang:yield(),
                   ok = prim_inet:send(C, <<"abc">>),
                   erlang:system_monitor(undefined),
                   {Limit, [E || {monitor, P, _, _} = E <- collected(T), P =:= self()]}
               end || Limit <- [4, 5]],
    [filler, filler, filler] = flush(),
    erlang:system_monitor(T, [busy_port, {long_schedule, 10000}]),
    R2 = prim_inet:send(C, <<"abc">>),
    erlang:system_monitor(undefined),
    Got = gen_tcp:recv(S, 12, 5000),
    close(Pair),
    {R1, norm(Queue), norm(Reached), R2, [E || E = {monitor, P, _, _} <- collected(T), P =:= self()], Got}.

counters() ->
    {C, S} = Pair = pair([]),
    Rs = [begin
              {output, O1} = erlang:port_info(C, output),
              {ok, B} = inet:getstat(C, [send_cnt, send_oct, send_max, send_avg, send_pend]),
              R = prim_inet:send(C, D),
              {output, O2} = erlang:port_info(C, output),
              {ok, A} = inet:getstat(C, [send_cnt, send_oct, send_max, send_avg, send_pend]),
              {R, O2 - O1, B, A, erlang:port_info(C, queue_size), erlang:port_info(C, input)}
          end || D <- [<<"abc">>, <<>>, ["a", <<"bc">>], binary:copy(<<"x">>, 5000), [bad]]],
    {ok, _} = gen_tcp:recv(S, 5006, 5000),
    close(Pair),
    Rs.

%% A send makes one reference.
references() ->
    {C, _} = Pair = pair([]),
    Low = fun() ->
        [_, _, _, Last] = string:tokens(ref_to_list(make_ref()), ".>"),
        list_to_integer(Last)
    end,
    Diff = fun(F) -> lists:min([D || _ <- lists:seq(1, 200),
                                     D <- [begin A = Low(), F(), Low() - A end], D > 0]) end,
    R = {Diff(fun() -> ok end), Diff(fun() -> prim_inet:send(C, <<"a">>) end)},
    close(Pair),
    R.

%% Several processes send on one socket: no command is lost or cut.
shared() ->
    {C, S} = Pair = pair([{packet, 4}]),
    Ps = [spawn_monitor(fun() ->
              [ok = prim_inet:send(C, <<Id, N:32, (binary:copy(<<Id>>, N rem 200))/binary>>)
               || N <- lists:seq(1, 500)]
          end) || Id <- lists:seq(1, 8)],
    Got = [begin {ok, <<Id, N:32, Data/binary>>} = gen_tcp:recv(S, 0, 10000),
                 true = Data =:= binary:copy(<<Id>>, N rem 200),
                 {Id, N}
           end || _ <- lists:seq(1, 4000)],
    Ends = [receive {'DOWN', M, process, P, Reason} -> Reason end || {P, M} <- Ps],
    close(Pair),
    {Ends, [[N || {I, N} <- Got, I =:= Id] =:= lists:seq(1, 500) || Id <- lists:seq(1, 8)]}.

datagram() ->
    Opts = [{inet_backend, inet}, binary, {active, false}, {ip, {127,0,0,1}}],
    {ok, A} = gen_udp:open(0, Opts),
    {ok, B} = gen_udp:open(0, Opts),
    {ok, PortB} = inet:port(B),
    ok = gen_udp:connect(A, {127,0,0,1}, PortB),
    R = [gen_udp:send(A, <<"abc">>), prim_inet:send(A, <<"def">>)],
    Got = [case gen_udp:recv(B, 0, 200) of {ok, {_, _, D}} -> D; E -> E end || _ <- R],
    gen_udp:close(A),
    gen_udp:close(B),
    {R, Got}.

reductions_of(F) ->
    {_, A} = process_info(self(), reductions),
    F(),
    {_, B} = process_info(self(), reductions),
    B - A.

%% The reductions of a send, and with a counter that makes every step run.
reductions() ->
    {C, _} = Pair = pair([]),
    Send = fun() -> prim_inet:send(C, <<"abc">>) end,
    M = fun() -> lists:min([reductions_of(Send) || _ <- lists:seq(1, 20)]) end,
    Plain = M(),
    1 = erlang:trace_pattern({lists, seq, 2}, true, [call_count]),
    Steps = M(),
    1 = erlang:trace_pattern({lists, seq, 2}, false, [call_count]),
    close(Pair),
    {Plain, Steps}.

%% The steps leave the monitor's reference and the command on the heap, one operation nothing.
path(C, Opts) ->
    erlang:garbage_collect(),
    Loop = fun Loop(0) -> ok; Loop(N) -> prim_inet:send(C, <<"abc">>, Opts), Loop(N - 1) end,
    Count = fun() ->
        {_, L} = process_info(self(), garbage_collection),
        proplists:get_value(minor_gcs, L)
    end,
    Before = Count(),
    Loop(1000),
    case Count() - Before of
        0 -> one_operation;
        N when N > 1 -> steps
    end.

path(C) -> path(C, []).

%% A connected socket whose port has the parallelism hint.
open_parallel() ->
    {ok, L} = gen_tcp:listen(0, [{inet_backend, inet}, binary, {ip, {127,0,0,1}}]),
    {ok, Port} = inet:port(L),
    C = open_port({spawn_driver, "tcp_inet"}, [binary, {parallelism, true}]),
    %% INET_REQ_OPEN, with the IPv4, stream and TCP selectors.
    <<1>> = iolist_to_binary(port_control(C, 16#03f1a301, [1, [1], 1])),
    ok = prim_inet:connect(C, {127,0,0,1}, Port, 5000),
    {ok, _} = gen_tcp:accept(L, 5000),
    C.

%% Which way a send goes in each case.
paths() ->
    process_flag(min_heap_size, 233),
    {C, _} = Pair = pair([]),
    Self = self(),
    T = collector(),
    With = fun(On, Off) ->
        On(),
        R = path(C),
        Off(),
        {R, path(C)}
    end,
    Trace = fun(What, Flag) ->
        With(fun() -> 1 = erlang:trace(What, true, [Flag, {tracer, T}]) end,
             fun() -> 1 = erlang:trace(What, false, [all]) end)
    end,
    Pattern = fun(MFA, Type) ->
        With(fun() -> 1 = erlang:trace_pattern(MFA, true, [Type]) end,
             fun() -> 1 = erlang:trace_pattern(MFA, false, [Type]) end)
    end,
    path(C),
    Rs = [{plain, path(C)},
          {options, path(C, [nosuspend])},
          {trace_send, Trace(Self, send)},
          {trace_receive, Trace(Self, 'receive')},
          {trace_call, Trace(Self, call)},
          {trace_running, Trace(Self, running)},
          {trace_port, Trace(C, send)},
          {count_send, Pattern({prim_inet, send, 3}, call_count)},
          {count_monitor, Pattern({erlang, monitor, 2}, call_count)},
          {time_command, Pattern({erlang, port_command, 3}, call_time)},
          {meta, Pattern({erlang, demonitor, 2}, meta)},
          {last_calls, With(fun() -> process_flag(save_calls, 5) end,
                            fun() -> process_flag(save_calls, 0) end)},
          {seq_trace, With(fun() -> seq_trace:set_token(label, 1) end,
                           fun() -> seq_trace:set_token([]) end)},
          {long_message_queue,
           With(fun() -> erlang:system_monitor(T, [{long_message_queue, {0, 1}}]),
                         erlang:yield() end,
                fun() -> erlang:system_monitor(undefined) end)},
          {below_the_limit,
           With(fun() -> erlang:system_monitor(T, [{long_message_queue, {0, 1000}}]),
                         erlang:yield() end,
                fun() -> erlang:system_monitor(undefined) end)},
          {session, With(fun() ->
                             Ses = trace:session_create(inet_send, T, []),
                             put(session, Ses),
                             1 = trace:process(Ses, Self, true, ['receive'])
                         end,
                         fun() -> trace:session_destroy(erase(session)) end)},
          {session_function, With(fun() ->
                             Ses = trace:session_create(inet_send, T, []),
                             put(session, Ses),
                             1 = trace:function(Ses, {lists, seq, 2}, true, [call_count])
                         end,
                         fun() -> trace:session_destroy(erase(session)),
                                  receive after 200 -> ok end end)},
          {parallelism, begin
              Parallel = open_parallel(),
              Way = path(Parallel),
              port_close(Parallel),
              {Way, path(C)}
          end},
          {profile, With(fun() -> erlang:system_profile(T, [runnable_ports]) end,
                         fun() -> erlang:system_profile(undefined, []) end)},
          {queued, With(fun() -> self() ! {inet_reply, C, ok} end, fun flush/0)}],
    {Q, R} = pair([{sndbuf, 8192}, {recbuf, 8192}, {high_watermark, 1 bsl 26}]),
    ok = prim_inet:send(Q, binary:copy(<<"x">>, 1 bsl 23)),
    Behind = path(Q),
    gen_tcp:close(R),
    gen_tcp:close(Q),
    close(Pair),
    Rs ++ [{behind_a_queue, Behind}].

%% A user's prim_inet is loaded as it is.
own_module(Beam) ->
    {C, S} = Pair = pair([]),
    {prim_inet, Old, File} = code:get_object_code(prim_inet),
    code:unstick_mod(prim_inet),
    {module, prim_inet} = erlang:load_module(prim_inet, Beam),
    R = [prim_inet:send(C, <<"abc">>), prim_inet:send(C, <<"def">>, [])],
    erlang:purge_module(prim_inet),
    {module, prim_inet} = erlang:load_module(prim_inet, Old),
    R2 = prim_inet:send(C, <<"ghi">>),
    erlang:purge_module(prim_inet),
    Got = gen_tcp:recv(S, 0, 5000),
    close(Pair),
    {R, R2, Got, filename:basename(File)}.

other_module_paths(Beam) ->
    process_flag(min_heap_size, 233),
    {C, _} = Pair = pair([]),
    path(C),
    Before = path(C),
    code:unstick_mod(prim_inet),
    {module, prim_inet} = erlang:load_module(prim_inet, Beam),
    path(C),
    Changed = {path(C), prim_inet:send(C, <<"abc">>)},
    close(Pair),
    {Before, Changed}.

%% The calls save_calls keeps of a send.
saved_calls() ->
    {C, _} = Pair = pair([]),
    process_flag(save_calls, 20),
    ok = prim_inet:send(C, <<"abc">>),
    {last_calls, Calls} = process_info(self(), last_calls),
    process_flag(save_calls, 0),
    close(Pair),
    Calls.

%% A user's erlang:port_command/3 notes its options in the process dictionary.
own_erlang(Beam) ->
    {C, S} = Pair = pair([]),
    ok = prim_inet:send(C, <<"abc">>),
    Before = get(port_command),
    code:unstick_mod(erlang),
    {module, erlang} = erlang:load_module(erlang, Beam),
    R = prim_inet:send(C, <<"def">>),
    After = get(port_command),
    Got = gen_tcp:recv(S, 6, 5000),
    close(Pair),
    {Before, R, After, Got}.

%% The calls a prim_inet with coverage counters counts.
covered(Beam) ->
    none = code:set_coverage_mode(function_counters),
    {module, prim_inet} = erlang:load_module(prim_inet, Beam),
    function_counters = code:set_coverage_mode(none),
    {C, _} = Pair = pair([]),
    ok = code:reset_coverage(prim_inet),
    [ok = prim_inet:send(C, <<"abc">>) || _ <- lists:seq(1, 10)],
    Counts = code:get_coverage(function, prim_inet),
    close(Pair),
    [Count || {{send, _}, _} = Count <- Counts].

%% A process that only sends gives way: the switches 20000 sends make at the least.
preempted() ->
    {C, S} = Pair = pair([]),
    spawn_link(fun Drain() ->
        case gen_tcp:recv(S, 0) of {ok, _} -> Drain(); _ -> ok end
    end),
    Loop = fun Loop(0) -> ok; Loop(N) -> ok = prim_inet:send(C, <<"abc">>), Loop(N - 1) end,
    Reds = reductions_of(fun() -> Loop(20000) end),
    {A, _} = statistics(context_switches),
    Loop(20000),
    {B, _} = statistics(context_switches),
    process_flag(min_heap_size, 233),
    P = path(C),
    unlink(S),
    close(Pair),
    {P, Reds >= 20000 * 80, B - A >= Reds div 4000}.
