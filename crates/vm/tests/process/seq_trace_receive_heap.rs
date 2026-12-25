//! Regression: a message carrying a seq_trace token makes the receiver emit its `receive`
//! event on its own heap inside `remove_message`; the JIT must publish HTOP/E around it.
//! A tracer that is itself the receiver of a tokened message used to get its accumulator
//! (an improper list) overwritten under the JIT.

use arinsal_difftest::{CallResult, RefErl};

const SOURCE: &str = r#"
-module(seq_trace_receive_heap_diff).
-export([run/0, fragments/0, reset_queued/0, spawn_order/0, counter_wraps/0]).
run() ->
    Tracer = spawn_link(fun() -> loop([]) end),
    seq_trace:set_system_tracer(Tracer),
    seq_trace:set_token(label, 17),
    seq_trace:set_token(print, true),
    seq_trace:set_token(send, true),
    seq_trace:set_token('receive', true),
    [seq_trace:print(17, "trace started " ++ integer_to_list(I)) || I <- lists:seq(1, 8)],
    Ref = erlang:trace_delivered(all),
    receive {trace_delivered, all, Ref} -> ok end,
    Tracer ! {get, self()},
    receive {msgs, Msgs} ->
        seq_trace:reset_trace(),
        [Info || {seq_trace, 17, {print, _, _, _, Info}} <- Msgs]
    after 5000 -> tracer_timeout
    end.
loop(Acc) ->
    receive
        {get, From} -> From ! {msgs, lists:reverse(Acc)};
        Msg -> loop([Msg | Acc])
    end.

fragments() ->
    Parent = self(),
    {Receiver, Monitor} = spawn_monitor(fun() ->
        process_flag(message_queue_data, off_heap),
        Parent ! {ready, self()},
        receive collect -> true = erlang:garbage_collect() end,
        Second = receive {second, S} -> S end,
        First = receive {first, F} -> F end,
        true = erlang:garbage_collect(),
        Parent ! {self(), First, Second}
    end),
    receive {ready, Receiver} -> ok end,
    Receiver ! {first, {binary:copy(<<1, 2>>, 50), [a, b]}},
    Receiver ! {second, {binary:copy(<<3>>, 80), [c, d]}},
    Receiver ! collect,
    Answers = receive {Receiver, F, S} -> {F, S} end,
    receive {'DOWN', Monitor, process, Receiver, normal} -> Answers end.

%% Each spawn multiplies the parent's clock by sixteen, so it soon outgrows a small.
counter_wraps() ->
    seq_trace:set_token(label, 1),
    Tokens = [begin
        spawn(fun() -> ok end),
        seq_trace:set_token(send, true),
        {_, _, Serial, _, Last} = seq_trace:get_token(),
        {Serial, Last}
    end || _ <- lists:seq(1, 40)],
    self() ! hello,
    receive hello -> ok end,
    {_, _, After, _, _} = seq_trace:get_token(),
    seq_trace:set_token([]),
    {Tokens, After}.

spawn_order() ->
    Collector = spawn(fun() -> loop([]) end),
    seq_trace:set_system_tracer(Collector),
    erlang:trace(self(), true, [procs, {tracer, Collector}]),
    seq_trace:set_token(label, 9),
    seq_trace:set_token(send, true),
    seq_trace:set_token('receive', true),
    {Child, Monitor} = spawn_opt(fun() -> ok end, [monitor, link]),
    seq_trace:set_token([]),
    erlang:trace(self(), false, [procs]),
    unlink(Child),
    receive {'DOWN', Monitor, process, Child, _} -> ok end,
    Ref = erlang:trace_delivered(all),
    receive {trace_delivered, all, Ref} -> ok end,
    Collector ! {get, self()},
    receive {msgs, Msgs} ->
        seq_trace:reset_trace(),
        [event(Msg) || Msg <- Msgs, involves(Msg, Child)]
    after 5000 -> tracer_timeout
    end.
involves({trace, _, _, Child}, Child) -> true;
involves({trace, _, _, Child, _}, Child) -> true;
involves({seq_trace, 9, {_, _, From, To, _}}, Child) -> From =:= Child orelse To =:= Child;
involves(_, _) -> false.
event({trace, _, What, _}) -> {trace, What};
event({trace, _, What, _, _}) -> {trace, What};
event({seq_trace, 9, {Kind, _, _, _, Msg}}) when is_tuple(Msg) -> {seq, Kind, element(1, Msg)}.

reset_queued() ->
    Port = open_port({spawn_executable, "/bin/cat"}, [binary, {packet, 2}]),
    true = port_command(Port, <<"queued">>),
    true = port_command(Port, <<"ready">>),
    receive {Port, {data, <<"ready">>}} -> ok after 5000 -> exit(port_not_ready) end,
    seq_trace:set_token(label, 7),
    self() ! queued_signal,
    process_flag(message_queue_data, off_heap),
    erts_debug:set_internal_state(available_internal_state, true),
    true = erts_debug:set_internal_state(proc_sig_buffers, true),
    self() ! buffered_signal,
    true = seq_trace:reset_trace(),
    Before = seq_trace:get_token(label),
    seq_trace:set_token(label, 42),
    receive queued_signal -> ok after 5000 -> exit(signal_missing) end,
    AfterSignal = seq_trace:get_token(label),
    seq_trace:set_token(label, 42),
    receive buffered_signal -> ok after 5000 -> exit(buffered_signal_missing) end,
    AfterBuffered = seq_trace:get_token(label),
    seq_trace:set_token(label, 42),
    receive {Port, {data, <<"queued">>}} -> ok after 5000 -> exit(port_data_missing) end,
    AfterPort = seq_trace:get_token(label),
    true = port_close(Port),
    {Before, AfterSignal, AfterBuffered, AfterPort}.
"#;

#[test]
fn tracer_receiving_a_tokened_message_keeps_its_accumulator() {
    compare("run");
}

#[test]
fn received_off_heap_message_fragments_survive_garbage_collection() {
    compare("fragments");
}

#[test]
fn seq_trace_reset_clears_queued_messages_from_processes_and_ports() {
    compare("reset_queued");
}

/// A counter that no longer fits a small wraps.
#[test]
fn a_seq_trace_counter_wraps_after_many_spawns() {
    compare("counter_wraps");
}

/// erl_create_process emits the seq_trace spawn_request events before the procs trace
/// `spawn`/`link` events and the simulated spawn reply after them.
#[test]
fn seq_trace_and_procs_trace_spawn_events_keep_the_erts_order() {
    compare("spawn_order");
}

fn compare(function: &str) {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping seq_trace receive heap differential test");
        return;
    };
    let beam = reference
        .compile_named("seq_trace_receive_heap_diff", SOURCE, &[])
        .unwrap();
    reference
        .load("seq_trace_receive_heap_diff", &beam)
        .unwrap();
    let CallResult::Ok(expected) = reference.call("seq_trace_receive_heap_diff", function, &[])
    else {
        panic!("reference run failed");
    };
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("seq_trace_receive_heap_diff", function, &[], 1)
        .unwrap()
        .term;
    similar_asserts::assert_eq!(actual, expected);
}
