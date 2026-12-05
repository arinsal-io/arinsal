//! Differential tests for the sig_bifs task (process/signal BIFs).

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::Term;

const SOURCE: &str = r##"
-module(sig_bifs).
-export([run/1]).

err(F) ->
    try F() of
        Value -> {ok, Value}
    catch
        error:Reason -> Reason;
        exit:Reason -> {exit, Reason}
    end.

run(0) ->
    Msg = {sig_bifs_bang, make_ref()},
    Msg = erlang:apply(erlang, '!', [self(), Msg]),
    Got = receive Msg -> ok after 500 -> timeout end,
    Dead = list_to_pid("<0.9999.0>"),
    {Got,
     erlang:exit_signal(Dead, reason),
     erlang:exit_signal(Dead, reason, []),
     erlang:exit_signal(Dead, reason, [priority]),
     erlang:exit(Dead, reason, []),
     erlang:exit(Dead, reason, [priority]),
     err(fun() -> erlang:exit(Dead, reason, [foo]) end),
     err(fun() -> erlang:exit_signal(Dead, reason, [foo]) end)};

run(1) ->
    Self = self(),
    {erlang:link(Self, []),
     erlang:link(Self, [priority]),
     err(fun() -> erlang:link(Self, [foo]) end),
     err(fun() -> erlang:link(list_to_pid("<0.9999.0>"), []) end),
     begin
         process_flag(trap_exit, true),
         true = erlang:exit_signal(Self, bye),
         receive
             {'EXIT', Self, bye} -> trapped
         after 500 -> timeout
         end
     end};

run(2) ->
    Self = self(),
    Text = pid_to_list(Self),
    Port = open_port({spawn, "true"}, [eof]),
    PortText = port_to_list(Port),
    Ref = make_ref(),
    RefText = ref_to_list(Ref),
    RoundPid = list_to_pid(Text) =:= Self,
    RoundPort = list_to_port(PortText) =:= Port,
    RoundRef = list_to_ref(RefText) =:= Ref,
    port_close(Port),
    {RoundPid, RoundPort, RoundRef,
     err(fun() -> list_to_pid("nope") end),
     err(fun() -> list_to_pid("<1.0.0>") end),
     err(fun() -> list_to_port("#Port<1.0>") end),
     err(fun() -> list_to_ref("#Ref<1.0.0.0>") end),
     err(fun() -> list_to_ref("nope") end)};

run(3) ->
    R = make_ref(),
    AliveOk = erts_internal:is_process_alive(self(), R),
    AliveReply = receive {R, true} -> true after 1000 -> timeout end,
    Dead = list_to_pid("<0.9999.0>"),
    R2 = make_ref(),
    DeadOk = erts_internal:is_process_alive(Dead, R2),
    DeadReply = receive {R2, false} -> false after 1000 -> timeout end,
    Td = erlang:trace_delivered(all),
    TdMsg = receive {trace_delivered, all, Td} -> ok after 1000 -> timeout end,
    TdPid = erlang:trace_delivered(self()),
    TdPidMsg = receive {trace_delivered, Pid, TdPid} when Pid =:= self() -> ok
               after 1000 -> timeout end,
    Port = open_port({spawn, "true"}, [eof]),
    %% An I/O task can make the call return a reply reference.
    Call = badarg = err(fun() -> erlang:port_call(Port, 1, []) end),
    port_close(Port),
    {AliveOk, AliveReply, DeadOk, DeadReply,
     is_reference(Td), TdMsg, is_reference(TdPid), TdPidMsg,
     erts_internal:is_process_executing_dirty(self()),
     err(fun() -> erts_internal:is_process_executing_dirty(1) end),
     err(fun() -> erts_internal:is_process_alive(self(), self()) end),
     err(fun() -> erlang:trace_delivered(1) end),
     Call,
     erts_trace_cleaner:check(),
     err(fun() -> erts_trace_cleaner:send_trace_clean_signal(self()) end)};

%% Priority messages via priority alias + send/3 [priority].
run(4) ->
    Parent = self(),
    Child = spawn(fun() ->
        Alias = erlang:alias([priority]),
        Parent ! {ready, Alias},
        receive go -> ok end,
        Parent ! {order, drain([])}
    end),
    Alias = receive {ready, A} -> A after 2000 -> error(ready) end,
    Child ! {ord, 1},
    Child ! {ord, 2},
    Child ! {ord, 3},
    erlang:send(Alias, {prio, a}, [priority]),
    Child ! {ord, 4},
    erlang:send(Alias, {prio, b}, [priority]),
    Alias ! {via_alias_plain, x},
    erlang:send(Child, {prio_to_pid, y}, [priority]),
    Child ! go,
    receive {order, Msgs} -> Msgs after 3000 -> timeout end;

%% Priority EXIT via link/2 [priority].
run(5) ->
    process_flag(trap_exit, true),
    Victim = spawn(fun() -> receive stop -> exit(boom) end end),
    true = erlang:link(Victim, [priority]),
    self() ! {ord, 1},
    self() ! {ord, 2},
    Victim ! stop,
    self() ! {ord, 3},
    receive
        {'EXIT', Victim, boom} -> drain([])
    after 2000 -> timeout
    end;

%% Priority EXIT via exit_signal to priority alias.
run(6) ->
    Parent = self(),
    Child = spawn(fun() ->
        process_flag(trap_exit, true),
        Alias = erlang:alias([priority]),
        Parent ! {ready, Alias},
        receive go -> ok end,
        Parent ! {order, drain([])}
    end),
    Alias = receive {ready, A} -> A after 2000 -> error(ready) end,
    Child ! {ord, 1},
    Child ! {ord, 2},
    erlang:exit_signal(Alias, boom, [priority]),
    Child ! {ord, 3},
    Child ! go,
    receive {order, Msgs} -> normalize_exits(Msgs) after 3000 -> timeout end;

%% A priority signal arriving after the receive save cursor moved past old messages.
run(7) ->
    Parent = self(),
    Child = spawn(fun() ->
        Alias = erlang:alias([priority]),
        Parent ! {ready, Alias},
        receive
            {wanted, Value} -> Parent ! {got, Value}
        after 2000 -> Parent ! missed
        end
    end),
    Alias = receive {ready, A} -> A after 2000 -> error(ready) end,
    Child ! skipped,
    timer:sleep(50),
    erlang:send(Alias, {wanted, reached}, [priority]),
    receive
        {got, Value} -> Value;
        missed -> missed
    after 2500 -> timeout
    end;

%% Priority monitor DOWN messages precede ordinary messages already in the mailbox.
run(8) ->
    Child = spawn(fun() -> receive stop -> ok end end),
    Ref = erlang:monitor(process, Child, [priority]),
    self() ! {ordinary, 1},
    Child ! stop,
    receive
        {'DOWN', Ref, process, Child, normal} -> drain([])
    after 2000 -> timeout
    end;

%% `exit/2` to self goes through the normal exit-signal path, including normal_kills.
run(9) ->
    process_flag(trap_exit, true),
    Self = self(),
    true = erlang:exit(Self, normal),
    receive {'EXIT', Self, normal} -> trapped after 1000 -> timeout end;
run(10) ->
    {Child, Ref} = spawn_monitor(fun() -> erlang:exit(self(), normal) end),
    receive {'DOWN', Ref, process, Child, normal} -> normal_kills after 1000 -> timeout end;
run(11) ->
    {Child, Ref} = spawn_monitor(fun() -> erlang:exit(self(), bye) end),
    receive {'DOWN', Ref, process, Child, bye} -> bye after 1000 -> timeout end;
run(12) ->
    {Child, Ref} = spawn_monitor(fun() ->
        process_flag(trap_exit, true),
        erlang:exit(self(), kill)
    end),
    receive {'DOWN', Ref, process, Child, killed} -> killed after 1000 -> timeout end;
run(13) ->
    monitor_exit_reason(normal, on_heap),
    monitor_exit_reason(normal, off_heap);
run(14) ->
    Reason = {boxed, binary:copy(<<"reason">>, 64), make_ref()},
    monitor_exit_reason(Reason, on_heap),
    monitor_exit_reason(Reason, off_heap);
run(15) ->
    process_flag(trap_exit, true),
    process_flag(message_queue_data, off_heap),
    Self = self(),
    Reason = {boxed, binary:copy(<<"linked">>, 64), make_ref()},
    Child = spawn_link(fun() ->
        receive go -> Self ! before_exit, exit(Reason) end
    end),
    Child ! go,
    receive before_exit -> ok after 3000 -> exit(no_message) end,
    true = erlang:garbage_collect(),
    receive {'EXIT', Child, Reason} -> ok after 3000 -> exit(no_link_exit) end,
    {links, Links} = process_info(self(), links),
    false = lists:member(Child, Links),
    {Watcher, Ref} = spawn_monitor(fun() ->
        spawn_link(fun() -> exit(Reason) end),
        receive after 3000 -> exit(no_propagation) end
    end),
    receive {'DOWN', Ref, process, Watcher, Reason} -> ok
    after 4000 -> exit(no_propagated_exit)
    end;
run(16) ->
    Parent = self(),
    Watcher = spawn(fun() ->
        receive go -> ok end,
        Child = spawn(fun() -> receive die -> exit({boxed, reason}) end end),
        Ref = monitor(process, Child, [priority, {tag, {custom, tag}}]),
        Child ! die,
        receive {Tag, Ref, process, Child, {boxed, reason}} -> Parent ! {received, Tag}
        after 3000 -> Parent ! no_down
        end
    end),
    1 = erlang:trace(Watcher, true, ['receive', {tracer, Parent}]),
    Watcher ! go,
    Traced = receive {trace, Watcher, 'receive', {TraceTag, _, process, _, {boxed, reason}}} ->
        TraceTag
    after 3000 -> no_trace
    end,
    Received = receive {received, ReceivedTag} -> ReceivedTag after 3000 -> no_message end,
    {Traced, Received};
run(17) ->
    process_flag(trap_exit, true),
    local_exit_reason(on_heap),
    local_exit_reason(off_heap).

local_exit_reason(Queue) ->
    process_flag(message_queue_data, Queue),
    Parent = self(),
    {Child, Monitor} = spawn_monitor(fun() ->
        Reason = {boxed, binary:copy(<<"reason">>, 64), make_ref()},
        Parent ! before_exit,
        true = erlang:exit(Parent, Reason)
    end),
    receive {'DOWN', Monitor, process, Child, normal} -> ok
    after 3000 -> error(no_down)
    end,
    true = erlang:garbage_collect(),
    receive First -> before_exit = First after 3000 -> error(no_message) end,
    receive
        {'EXIT', Child, {boxed, Binary, Ref}} when is_reference(Ref) ->
            Expected = binary:copy(<<"reason">>, 64),
            Expected = Binary,
            ok
    after 3000 -> error(no_local_exit)
    end.

monitor_exit_reason(Reason, Queue) ->
    process_flag(message_queue_data, Queue),
    Self = self(),
    Tag = {custom_down, binary:copy(<<"tag">>, 64), make_ref()},
    Child = spawn(fun() ->
        receive go -> Self ! before_down, exit(Reason) end
    end),
    {Monitor, Object} = case Queue of
        on_heap -> {Child, Child};
        off_heap ->
            true = register(sig_down_test, Child),
            {sig_down_test, {sig_down_test, node()}}
    end,
    Ref = monitor(process, Monitor, [{tag, Tag}]),
    Child ! go,
    receive before_down -> ok after 3000 -> exit(no_message) end,
    true = erlang:garbage_collect(),
    receive {Tag, Ref, process, Object, Reason} -> ok after 3000 -> exit(no_down) end,
    false = demonitor(Ref, [info]),
    ok.

drain(Acc) ->
    receive
        M -> drain([M | Acc])
    after 0 ->
        lists:reverse(Acc)
    end.

normalize_exits(Messages) ->
    [case Message of
         {'EXIT', _Pid, Reason} -> {exit, Reason};
         Message -> Message
     end || Message <- Messages].
"##;

fn assert_scenario(reference: &RefErl, scenario: i64) {
    let beam = reference
        .compile_named("sig_bifs", SOURCE, &[])
        .expect("compile sig_bifs");
    reference.load("sig_bifs", &beam).expect("load into erl");
    let expected = reference.call("sig_bifs", "run", &[OwnedTerm::Int(scenario)]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load into arinsal");
    let actual = vm
        .eval_scheduled("sig_bifs", "run", &[Term::small(scenario).unwrap()], 1)
        .unwrap_or_else(|error| panic!("scenario {scenario}: {error}"));
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term), "scenario {scenario}");
}

#[test]
fn immediate_monitor_down_keeps_custom_tag_across_gc() {
    let reference = RefErl::start().expect("OTP 29.1.1");
    assert_scenario(&reference, 13);
}

#[test]
fn boxed_monitor_down_keeps_custom_tag_across_gc() {
    let reference = RefErl::start().expect("OTP 29.1.1");
    assert_scenario(&reference, 14);
}

#[test]
fn linked_exit_keeps_boxed_reason_across_gc() {
    let reference = RefErl::start().expect("OTP 29.1.1");
    assert_scenario(&reference, 15);
}

#[test]
fn local_exit_keeps_boxed_reason_after_sender_exit_and_receiver_gc() {
    let reference = RefErl::start().expect("OTP 29.1.1");
    assert_scenario(&reference, 17);
}

#[test]
fn priority_boxed_monitor_down_is_traced_before_installing_custom_tag() {
    let reference = RefErl::start().expect("OTP 29.1.1");
    assert_scenario(&reference, 16);
}

#[test]
fn sig_bifs_exit_signal_and_bang() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping sig_bifs exit/bang test");
        return;
    };
    assert_scenario(&reference, 0);
}

#[test]
fn sig_bifs_link_and_trap_exit() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping sig_bifs link test");
        return;
    };
    assert_scenario(&reference, 1);
}

#[test]
fn sig_bifs_list_to_pid_port_ref() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping sig_bifs list_to_* test");
        return;
    };
    assert_scenario(&reference, 2);
}

#[test]
fn sig_bifs_alive_trace_port_cleaner() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping sig_bifs alive/trace test");
        return;
    };
    assert_scenario(&reference, 3);
}

#[test]
fn sig_bifs_priority_alias_send_order() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping sig_bifs priority alias test");
        return;
    };
    assert_scenario(&reference, 4);
}

#[test]
fn sig_bifs_priority_link_exit_order() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping sig_bifs priority link test");
        return;
    };
    assert_scenario(&reference, 5);
}

#[test]
fn sig_bifs_priority_exit_signal_alias_order() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping sig_bifs priority exit_signal test");
        return;
    };
    assert_scenario(&reference, 6);
}

#[test]
fn sig_bifs_priority_late_arrival_preserves_receive_cursor() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping sig_bifs late priority test");
        return;
    };
    assert_scenario(&reference, 7);
}

#[test]
fn sig_bifs_priority_monitor_down_order() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping sig_bifs priority monitor test");
        return;
    };
    assert_scenario(&reference, 8);
}

#[test]
fn sig_bifs_exit_self_signal_and_normal_kills() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping sig_bifs self-exit test");
        return;
    };
    for scenario in 9..=12 {
        assert_scenario(&reference, scenario);
    }
}
