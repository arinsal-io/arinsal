use arinsal_difftest::{CallResult, RefErl};

const SOURCE: &str = r#"
-module(inet_cheap_protocol).
-export([run/0, delayed_replies/0, stack_io_and_scheduled_reply/0, port_monitor_lifetimes/0]).

run() ->
    try ets:new(ac_tab, [named_table, public, set]) catch error:badarg -> ok end,
    [isolated(Mode) || Mode <- [on_heap, off_heap]].

isolated(Mode) ->
    {Pid, Ref} = spawn_monitor(fun() -> exit({inet_protocol, exercise(Mode)}) end),
    receive
        {'DOWN', Ref, process, Pid, {inet_protocol, Result}} -> Result;
        {'DOWN', Ref, process, Pid, Reason} -> error(Reason)
    after 10000 -> error(inet_protocol_timeout)
    end.

exercise(QueueMode) ->
    process_flag(min_heap_size, 4096),
    process_flag(trap_exit, true),
    process_flag(message_queue_data, QueueMode),
    Opts = [{inet_backend, inet}, binary, {active, false}, {packet, 2}],
    {ok, L} = gen_tcp:listen(0, Opts ++ [{ip, {127,0,0,1}}]),
    {ok, P} = inet:port(L),
    {ok, C} = gen_tcp:connect({127,0,0,1}, P, Opts ++ [{nodelay, true}]),
    {ok, S} = gen_tcp:accept(L),
    Self = self(),
    {name, "tcp_inet"} = erlang:port_info(S, name),
    {connected, Self} = erlang:port_info(S, connected),
    {links, Links} = erlang:port_info(S, links),
    true = lists:member(Self, Links),
    Monitor = monitor(port, S),
    Ref = monitor(port, C),
    Tag = term_to_binary(Ref, [local]),
    Tag = term_to_binary(Ref, [local, {minor_version, 2}]),
    Ref = binary_to_term(Tag),
    RefSize = byte_size(Tag),
    Header = <<RefSize:16, Tag/binary>>,

    %% With no older signals, both replies can be delivered during the immediate call.
    true = erlang:port_command(C, [Header, <<"first">>]),
    {inet_reply, C, ok, Ref} = next(),
    {ok, AsyncRef} = prim_inet:async_recv(S, 0, 5000),
    {inet_async, S, AsyncRef, {ok, <<"first">>}} = next(),
    selective_reply(C, S),

    %% Trace receive exposes the original command vector, and trace send exposes the tag.
    1 = erlang:trace(C, true, [send, 'receive', ports]),
    true = erlang:port_command(C, [Header, <<"traced">>]),
    {trace, C, 'receive', {Self, {command, [Command]}}} = next(),
    ExpectedCommand = <<Header/binary, "traced">>,
    ExpectedCommand = Command,
    {trace, C, send, {inet_reply, C, ok, Ref}, Self} = next(),
    {inet_reply, C, ok, Ref} = next(),
    1 = erlang:trace(C, false, [send, 'receive', ports]),
    {ok, <<"traced">>} = gen_tcp:recv(S, 0, 5000),
    true = demonitor(Ref, [flush]),

    %% A generic driver tag still decodes through the normal external-term path.
    Other = {caller_tag, [ok]},
    OtherTag = term_to_binary(Other),
    OtherSize = byte_size(OtherTag),
    Self ! before_reply,
    true = erlang:port_command(C, [<<OtherSize:16>>, OtherTag, <<"credits">>]),
    before_reply = next(),
    {inet_reply, C, ok, Other} = next(),
    ok = inet:setopts(S, [{active, 1}]),
    {tcp, S, <<"credits">>} = next(),
    {tcp_passive, S} = next(),
    {ok, [{active, false}]} = inet:getopts(S, [active]),
    nonordinary_tags(C, S),
    signal_order(C, S),
    process_receive_trace(C, S),
    reply_exceeds_heap(S),
    ok = inet:setopts(S, [{active, true}]),
    ok = gen_tcp:send(C, <<"tail">>),
    ok = gen_tcp:shutdown(C, write),
    {tcp, S, <<"tail">>} = next(),
    {tcp_closed, S} = next(),
    ok = gen_tcp:close(S),
    receive {'DOWN', Monitor, port, S, normal} -> ok after 5000 -> error(no_down) end,
    ok = gen_tcp:close(C),
    ok = gen_tcp:close(L),
    QueueMode.

next() ->
    receive Message -> Message after 5000 -> error(unexpected_empty_mailbox) end.

selective_reply(C, S) ->
    self() ! before_receive_marker,
    {messages, [before_receive_marker]} = process_info(self(), messages),
    Ref = monitor(port, C),
    true = port_command(C, tagged(Ref, <<"selective">>)),
    receive {inet_reply, C, ok, Ref} -> ok
    after 5000 -> error(no_selective_reply)
    end,
    before_receive_marker = next(),
    true = demonitor(Ref, [flush]),
    {ok, <<"selective">>} = gen_tcp:recv(S, 0, 5000).

signal_order(C, S) ->
    Parent = self(),
    OwnRef = monitor(port, C),
    OwnCommand = tagged(OwnRef, <<"self_signal">>),
    Parent ! older_message,
    true = exit(Parent, queued_exit),
    true = port_command(C, OwnCommand),
    older_message = next(),
    {'EXIT', Parent, queued_exit} = next(),
    {inet_reply, C, ok, OwnRef} = next(),
    true = demonitor(OwnRef, [flush]),
    {ok, <<"self_signal">>} = gen_tcp:recv(S, 0, 5000),

    {Child, Mon} = spawn_opt(fun() ->
        receive go -> ok end,
        Parent ! before_exit,
        exit(inet_signal_order)
    end, [link, monitor]),
    Child ! go,
    Ref = monitor(port, C),
    true = port_command(C, tagged(Ref, <<"ordered">>)),
    before_link_exit(Child, Mon, C, Ref, false),
    true = demonitor(Ref, [flush]),
    {ok, <<"ordered">>} = gen_tcp:recv(S, 0, 5000).

%% EXIT and DOWN can be on either side of the port reply. They must both follow
%% the child's ordinary message and there must be exactly one reply for Ref.
before_link_exit(Child, Mon, C, Ref, Replied) ->
    case next() of
        before_exit ->
            receive
                {'EXIT', Child, inet_signal_order} -> ok
            after 5000 -> error(missing_link_exit)
            end,
            receive
                {'DOWN', Mon, process, Child, inet_signal_order} -> ok
            after 5000 -> error(missing_monitor_down)
            end,
            case Replied of
                false ->
                    receive {inet_reply, C, ok, Ref} -> ok
                    after 5000 -> error(missing_ordered_reply)
                    end;
                true -> ok
            end;
        {inet_reply, C, ok, Ref} when not Replied ->
            before_link_exit(Child, Mon, C, Ref, true)
    end.

process_receive_trace(C, S) ->
    Parent = self(),
    Ref = monitor(port, C),
    Tracer = spawn(fun() ->
        receive {trace, Parent, send, inet_marker, Parent} -> ok
        after 5000 -> error(marker_send_not_traced)
        end,
        Reply = {inet_reply, C, ok, Ref},
        inet_marker = next_traced_receive(Parent, Reply),
        Reply = next_traced_receive(Parent, Reply),
        Parent ! {inet_trace, self()}
    end),
    1 = erlang:trace(Parent, true, [send, 'receive', {tracer, Tracer}]),
    Parent ! inet_marker,
    inet_marker = next(),
    true = port_command(C, tagged(Ref, <<"receive_trace">>)),
    {inet_reply, C, ok, Ref} = next(),
    {inet_trace, Tracer} = next(),
    1 = erlang:trace(Parent, false, [send, 'receive']),
    true = demonitor(Ref, [flush]),
    {ok, <<"receive_trace">>} = gen_tcp:recv(S, 0, 5000).

next_traced_receive(Parent, Reply) ->
    receive {trace, Parent, 'receive', Msg} when Msg =:= inet_marker; Msg =:= Reply -> Msg
    after 5000 -> error(missing_receive_trace)
    end.

reply_exceeds_heap(S) ->
    ok = inet:setopts(S, [list, {active, once}]),
    Size = 16384,
    Data = binary:copy(<<35>>, Size),
    true = erlang:garbage_collect(),
    {total_heap_size, Words} = process_info(self(), total_heap_size),
    true = Words < 2 * Size,
    ok = prim_inet:unrecv(S, [<<Size:16>>, Data]),
    {tcp, S, Bytes} = next(),
    Data = list_to_binary(Bytes),
    ok = inet:setopts(S, [binary]).

tagged(Ref, Bytes) ->
    Tag = term_to_binary(Ref, [local]),
    Size = byte_size(Tag),
    [<<Size:16, Tag/binary>>, Bytes].

nonordinary_tags(C, S) ->
    Alias = alias(),
    %% A local PID reference includes two creator PID words after the ordinary
    %% reference numbers. Both the binary and the returned alias must retain them.
    34 = byte_size(term_to_binary(Alias, [local])),
    true = port_command(C, tagged(Alias, <<"alias">>)),
    {inet_reply, C, ok, ReturnedAlias} = next(),
    Alias = ReturnedAlias,
    ReturnedAlias ! alias_reached_creator,
    alias_reached_creator = next(),
    true = unalias(Alias),
    {ok, <<"alias">>} = gen_tcp:recv(S, 0, 5000),
    Atomic = atomics:new(1, []),
    ok = atomics:put(Atomic, 1, 42),
    true = port_command(C, tagged(Atomic, <<"magic">>)),
    {inet_reply, C, ok, ReturnedAtomic} = next(),
    Atomic = ReturnedAtomic,
    42 = atomics:get(ReturnedAtomic, 1),
    {ok, <<"magic">>} = gen_tcp:recv(S, 0, 5000).

delayed_replies() ->
    process_flag(trap_exit, true),
    Opts = [binary, {active, false}, {packet, 2}],
    {ok, L} = gen_tcp:listen(0, [{ip, {127,0,0,1}} | Opts]),
    {ok, Port} = inet:port(L),
    {ok, Accept} = prim_inet:async_accept(L, 5000),
    {ok, C} = prim_inet:open(tcp, inet, stream, Opts),
    {ok, C, Connect} = prim_inet:async_connect(C, {127,0,0,1}, Port, 5000),
    receive {inet_async, C, Connect, ok} -> ok
    after 5000 -> error(no_connect)
    end,
    S = receive {inet_async, L, Accept, {ok, Accepted}} -> Accepted
        after 5000 -> error(no_accept)
        end,
    ok = prim_inet:setopts(S, Opts),
    {ok, Recv} = prim_inet:async_recv(S, 0, 30),
    ok = inet:setopts(L, [{reuseaddr, true}]),
    {inet_async, S, Recv, {error, timeout}} = next(),

    %% With writes disabled the second command takes the queue over the high
    %% watermark and retains its caller tag until a later output callback.
    ok = inet:setopts(C, [{high_watermark, 256}, {low_watermark, 128}]),
    {First, Last, Data} = queue_while_ignored(C),
    ok = inet:setopts(C, [{nodelay, true}]),
    ok = prim_inet:ignorefd(C, false),
    {inet_reply, C, ok, Last} = next(),
    {ok, <<"queued">>} = prim_inet:recv(S, 0, 5000),
    {ok, Data} = prim_inet:recv(S, 0, 5000),
    true = demonitor(First, [flush]),
    true = demonitor(Last, [flush]),

    {_, Closing, _} = queue_while_ignored(C),
    true = port_close(C),
    receive {'DOWN', Closing, port, C, normal} -> ok
    after 5000 -> error(no_pending_caller_down)
    end,
    {ok, CloseAccept} = prim_inet:async_accept(L, 5000),
    true = port_close(L),
    receive {inet_async, L, CloseAccept, {error, closed}} -> ok
    after 5000 -> error(no_pending_accept_reply)
    end,
    true = port_close(S),
    ok.

queue_while_ignored(C) ->
    ok = prim_inet:ignorefd(C, true),
    First = monitor(port, C),
    true = port_command(C, tagged(First, <<"queued">>)),
    {inet_reply, C, ok, First} = next(),
    Data = binary:copy(<<123, 45>>, 256),
    Last = monitor(port, C),
    true = port_command(C, tagged(Last, Data)),
    {queue_size, Size} = erlang:port_info(C, queue_size),
    true = Size > byte_size(Data),
    receive {inet_reply, C, Status, Last} -> error({early_reply, Status})
    after 0 -> {First, Last, Data}
    end.

stack_io_and_scheduled_reply() ->
    Opts = [binary, {active, false}, {packet, 2}],
    {ok, L} = gen_tcp:listen(0, [{ip, {127,0,0,1}} | Opts]),
    {ok, Port} = inet:port(L),
    C = open_port({spawn_driver, "tcp_inet"}, [binary, {parallelism, true}]),
    Magic = 16#03f1a300,
    %% INET_REQ_OPEN, with the IPv4, stream and TCP selectors.
    <<1>> = iolist_to_binary(port_control(C, Magic + 1, [1, [1], 1])),
    ok = prim_inet:setopts(C, Opts),
    ok = prim_inet:connect(C, {127,0,0,1}, Port, 5000),
    {ok, S} = gen_tcp:accept(L, 5000),
    %% Repeat a valid option to drive control iodata beyond its stack storage.
    Active = 22,
    {ok, Options} = prim_inet:getopts(C, lists:duplicate(96, active)),
    Options = lists:duplicate(96, {active, false}),
    <<1, Active, 0:32>> = iolist_to_binary(port_control(C, Magic + 8, [[Active]])),

    %% A bang to a parallel port runs as a port task. The driver also queues
    %% the referenced binary with ignorefd, past the lifetime of the sender.
    ok = prim_inet:ignorefd(C, true),
    Data = list_to_binary(lists:duplicate(512, 97)),
    Parent = self(),
    {Sender, Monitor} = spawn_monitor(fun() ->
        receive send -> ok end,
        Ref = monitor(port, C),
        C ! {self(), {command, tagged(Ref, [lists:duplicate(160, 98), [Data]])}},
        {inet_reply, C, ok, Ref} = next(),
        true = port_connect(C, Parent),
        true = unlink(C),
        Parent ! {scheduled, self()}
    end),
    true = port_connect(C, Sender),
    true = unlink(C),
    Sender ! send,
    {scheduled, Sender} = next(),
    {'DOWN', Monitor, process, Sender, normal} = next(),
    {monitored_by, []} = erlang:port_info(C, monitored_by),
    ok = prim_inet:ignorefd(C, false),
    Expected = list_to_binary([lists:duplicate(160, 98), Data]),
    {ok, Expected} = gen_tcp:recv(S, 0, 5000),
    true = port_close(C),
    ok = gen_tcp:close(S),
    ok = gen_tcp:close(L),
    ok.

port_monitor_lifetimes() ->
    Parent = self(),
    {Owner, OwnerRef} = spawn_opt(fun() ->
        Ports = [open_port({spawn_driver, "tcp_inet"}, [binary])
                 || _ <- lists:seq(1, 80)],
        Parent ! {ports, self(), Ports},
        receive stop -> exit(inet_owner_stopped) end
    end, [monitor, {scheduler, 2}]),
    {ports, Owner, Ports} = next(),
    process_flag(scheduler, 1),
    1 = erlang:system_info(scheduler_id),
    Refs = [{P, monitor(port, P), monitor(port, P)} || P <- Ports],
    [TagPort | _] = Ports,
    Tagged = monitor(port, TagPort, [{tag, monitored_port}]),
    process_flag(scheduler, 2),
    erlang:yield(),
    2 = erlang:system_info(scheduler_id),
    [true = demonitor(Drop, [flush, info]) || {_, _, Drop} <- Refs],
    Owner ! stop,
    receive {'DOWN', OwnerRef, process, Owner, inet_owner_stopped} -> ok
    after 5000 -> error(owner_alive)
    end,
    [receive {'DOWN', Keep, port, P, inet_owner_stopped} -> ok
     after 5000 -> error({missing_port_down, P})
     end || {P, Keep, _} <- Refs],
    receive {monitored_port, Tagged, port, TagPort, inet_owner_stopped} -> ok
    after 5000 -> error(missing_tagged_port_down)
    end,
    receive Extra -> error({extra_port_down, Extra}) after 0 -> ok end.
"#;

fn compare(function: &str) {
    let reference = RefErl::start().expect("start OTP reference");
    let beam = reference
        .compile_named("inet_cheap_protocol", SOURCE, &[])
        .expect("compile inet protocol fixture");
    reference
        .load("inet_cheap_protocol", &beam)
        .expect("load inet protocol fixture");
    let expected = reference.call("inet_cheap_protocol", function, &[]);
    assert!(matches!(expected, CallResult::Ok(_)), "OTP: {expected:?}");
    let mut vm = crate::common::node();
    crate::common::load_fresh(&mut vm, &beam);
    let actual = vm
        .eval_scheduled("inet_cheap_protocol", function, &[], 2)
        .expect("run inet protocol fixture");
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn inet_caller_tags_traces_and_mailbox_order_match_erts() {
    compare("run");
}

#[test]
fn inet_delayed_replies_keep_the_caller_tag() {
    compare("delayed_replies");
}

#[test]
fn inet_stack_io_and_scheduled_reply_match_erts() {
    compare("stack_io_and_scheduled_reply");
}

#[test]
fn inet_port_monitor_pool_survives_cross_scheduler_release() {
    compare("port_monitor_lifetimes");
}
