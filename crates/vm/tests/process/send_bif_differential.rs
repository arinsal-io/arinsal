//! `'!'/2`, `send/2` and `send/3` (bif.c `erl_send`, `send_3`) against erl: the `send`
//! instruction, static and applied calls, every destination kind, `send/3` options, and the
//! badarg cases with their `error_info`.

use crate::common::EvalError;
use arinsal_difftest::{CallResult, CompareMode, RefErl, compare};

const SOURCE: &str = r#"
-module(send_bif).
-export([run/0]).

catching(F) ->
    try F() of
        V -> {ok, V}
    catch C:R:St ->
        [{M, Fn, A, Info} | _] = St,
        {C, R, M, Fn, length(A), proplists:get_value(error_info, Info)}
    end.

got() -> receive X -> {got, X} after 1000 -> timeout end.

run() ->
    Self = self(),
    M = erlang,
    register(send_bif_name, Self),
    Dead = spawn(fun() -> ok end),
    DeadRef = monitor(process, Dead),
    dead = receive {'DOWN', DeadRef, process, _, _} -> dead end,
    Alias = alias(),
    Ref = make_ref(),
    Cases = [
        {bang_pid, Self ! a, got()},
        {bang_name, send_bif_name ! b, got()},
        {bang_name_node, {send_bif_name, node()} ! c, got()},
        {bang_alias, Alias ! d, got()},
        {bang_ref, Ref ! ordinary_ref},
        {send3_ref, erlang:send(Ref, ordinary_ref, [priority])},
        {bang_dead, Dead ! e},
        {apply_bang, M:'!'(Self, f), got()},
        {send2, erlang:send(Self, g), got()},
        {send2_apply, M:send(send_bif_name, h), got()},
        {send3, erlang:send(Self, i, []), got()},
        {send3_opts, erlang:send(Self, j, [noconnect, nosuspend]), got()},
        {send3_name, erlang:send(send_bif_name, k, [nosuspend]), got()},
        {send3_priority, erlang:send(Self, l, [priority]), got()},
        {send3_apply, M:send(Self, m, [noconnect]), got()},
        {name_node_missing, {no_such_name, node()} ! n},
        {bad_bang_name, catching(fun() -> no_such_name ! o end)},
        {bad_bang_int, catching(fun() -> M:'!'(1, o) end)},
        {bad_send2_name, catching(fun() -> M:send(no_such_name, o) end)},
        {bad_send2_tuple, catching(fun() -> M:send({a, b, c}, o) end)},
        {bad_send3_opt, catching(fun() -> M:send(Self, o, [bad]) end)},
        {bad_send3_list, catching(fun() -> M:send(Self, o, [noconnect | nosuspend]) end)},
        {bad_send3_name, catching(fun() -> M:send(no_such_name, o, []) end)},
        {remote_not_alive, catching(fun() -> M:send({a, other@host}, o) end)},
        {remote3_not_alive, catching(fun() -> M:send({a, other@host}, o, [noconnect]) end)}
    ],
    unregister(send_bif_name),
    {Cases, receive Any -> {leftover, Any} after 50 -> clean end,
     traced_sends(Dead), seq_sends(Dead), port_sends(),
     seq_alias_send(on_heap), seq_alias_send(off_heap)}.

traced_sends(Dead) ->
    Parent = self(),
    {Pid, Mon} = spawn_monitor(fun() ->
        receive go -> ok end,
        process_flag(save_calls, 16),
        _ = erlang:send(Dead, dead_pid),
        _ = erlang:send(make_ref(), ordinary_ref),
        _ = catch erlang:send(missing_send_name, missing_atom),
        _ = erlang:send({missing_send_name, node()}, missing_tuple),
        _ = catch erlang:send({bad, tuple, size}, malformed_tuple),
        _ = catch erlang:send(42, invalid),
        {last_calls, Last} = process_info(self(), last_calls),
        exit({saved, length([S || S <- Last, S =:= send])})
    end),
    1 = erlang:trace(Pid, true, [send, {tracer, Parent}]),
    Pid ! go,
    collect_sends(Pid, Mon, Dead, []).

collect_sends(Pid, Mon, Dead, Acc) ->
    receive
        {trace, Pid, Kind, Msg, To} ->
            Target = case To of
                Dead -> dead_pid;
                R when is_reference(R) -> ordinary_ref;
                {Name, _Node} -> {Name, this_node};
                _ -> To
            end,
            collect_sends(Pid, Mon, Dead, [{Kind, Msg, Target} | Acc]);
        {'DOWN', Mon, process, Pid, Saved} -> {lists:reverse(Acc), Saved}
    after 1000 -> {send_trace_timeout, Acc}
    end.

seq_sends(Dead) ->
    seq_trace:set_token(label, send_probe),
    seq_trace:set_token(send, true),
    Before = seq_trace:get_token(serial),
    Dead ! seq_dead,
    make_ref() ! seq_ref,
    AfterDrops = seq_trace:get_token(serial),
    self() ! seq_live,
    AfterLive = seq_trace:get_token(serial),
    seq_trace:reset_trace(),
    receive seq_live -> ok end,
    seq_trace:reset_trace(),
    {Before, AfterDrops, AfterLive}.

seq_alias_send(Mode) ->
    Parent = self(),
    Receiver = spawn_opt(fun() ->
        A = alias([priority]),
        Parent ! {alias, A},
        receive {payload, Payload} ->
            Label = seq_trace:get_token(label),
            seq_trace:reset_trace(),
            Parent ! {alias_result, length(Payload), Label}
        end
    end, [{message_queue_data, Mode}]),
    A = receive {alias, Alias} -> Alias after 1000 -> exit({no_alias, Receiver}) end,
    seq_trace:set_token(label, alias_probe),
    seq_trace:set_token(send, true),
    ok = erlang:send(A, {payload, lists:seq(1, 2000)}, [priority]),
    seq_trace:reset_trace(),
    receive {alias_result, N, Label} -> {N, Label} after 1000 -> no_alias_result end.

port_sends() ->
    P = open_port({spawn, "cat"}, [binary]),
    register(send_probe_port, P),
    A = erlang:send(send_probe_port, {self(), {command, <<"a">>}}, [nosuspend]),
    AData = receive {P, {data, A0}} -> A0 after 1000 -> timeout end,
    B = erlang:send({send_probe_port, node()}, {self(), {command, <<"b">>}}),
    BData = receive {P, {data, B0}} -> B0 after 1000 -> timeout end,
    true = port_close(P),
    {A, AData, element(2, element(2, B)), BData}.
"#;

#[test]
fn send_bifs_match_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1");
    let beam = reference
        .compile_named("send_bif", SOURCE, &[])
        .expect("compile differential");
    reference
        .load("send_bif", &beam)
        .expect("load reference module");
    let expected = reference.call("send_bif", "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load VM module");
    let actual = match vm.eval_scheduled("send_bif", "run", &[], 2) {
        Ok(outcome) => CallResult::Ok(outcome.term),
        Err(EvalError::Raised(raised)) => CallResult::Exception {
            class: format!("{:?}", raised.class).to_lowercase(),
            reason: raised.reason,
            stack_top: Some(raised.stack),
        },
        Err(error) => CallResult::TransportError(error.to_string()),
    };
    compare(&expected, &actual, CompareMode::Exact)
        .unwrap_or_else(|diff| panic!("send BIFs differ: {diff}"));
}

#[test]
fn list_round_trip_with_references_matches_otp() {
    let otp = arinsal_difftest::reference::otp_root().expect("OTP root");
    let erl = otp.join("bin/erl");
    let arinsal = crate::common::arinsal_binary().expect("Arinsal CLI");
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let expr = r#"begin
        process_flag(scheduler, 1),
        RoundTrip = fun(Mode) ->
            process_flag(message_queue_data, Mode),
            Peer = spawn_opt(fun Echo() ->
                receive
                    {From, Ref, List} ->
                        From ! {Ref, make_ref(), List},
                        Echo();
                    stop -> ok
                end
            end, [{message_queue_data, Mode}, {scheduler, 2}]),
            Pairs = [begin
                Ref = make_ref(),
                Payload = lists:seq(1, 100),
                Peer ! {self(), Ref, Payload},
                receive
                    {Ref, Other, Payload} when is_reference(Other) -> [Ref, Other]
                after 5000 -> exit(list_round_trip_timeout)
                end
            end || _ <- lists:seq(1, 300)],
            Peer ! stop,
            Refs = lists:append(Pairs),
            {Mode, length(Refs), length(lists:usort(Refs))}
        end,
        [RoundTrip(on_heap), RoundTrip(off_heap)]
    end"#;
    let flags = ["+S", "2"];
    let expected = crate::common::eval_once(&erl, &flags, dir, expr).expect("OTP list round trip");
    let actual =
        crate::common::eval_once(&arinsal, &flags, dir, expr).expect("Arinsal list round trip");
    similar_asserts::assert_eq!(expected, actual);
}

#[test]
fn port_send_modes_match_otp() {
    let otp = arinsal_difftest::reference::otp_root().expect("OTP root");
    let erl = otp.join("bin/erl");
    let arinsal = crate::common::arinsal_binary().expect("Arinsal CLI");
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let expr = r#"begin
        process_flag(trap_exit, true),
        P = open_port({spawn, "cat"}, [binary]),
        P ! invalid_command,
        Bad = receive {'EXIT', P, Reason} -> Reason after 2000 -> timeout end,
        Sent = erlang:send(P, {self(), {command, <<"a">>}}, [nosuspend]),
        Echo = receive {P, {data, Data}} -> Data after 2000 -> timeout end,
        P ! {self(), close},
        Closed = receive {P, closed} -> closed after 2000 -> timeout end,
        {Bad, Sent, Echo, Closed}
    end"#;
    for mode in ["a", "s"] {
        let flags = ["+n", mode];
        let expected = crate::common::eval_once(&erl, &flags, dir, expr).expect("OTP port mode");
        let actual =
            crate::common::eval_once(&arinsal, &flags, dir, expr).expect("Arinsal port mode");
        similar_asserts::assert_eq!(expected, actual, "+n {mode}");
    }
}
