//! Tracer terms and the events sent through a tracer module, compared with erl: which
//! `{tracer, ...}`, `{meta, ...}` and session tracer terms `erts_term_to_tracer` accepts, the
//! tracer `trace_info` and `seq_trace` give back, the port and immediate port call events, and
//! the tracers and flags of new processes, new ports and trace sessions. Also the send and
//! receive event patterns and the `on_load` pattern as they are changed more than once, and a
//! session that is garbage collected while it still traces.
//!
//! Regression: `{tracer, {Module, State}}` was accepted, `seq_trace` and `trace_info` did not
//! give back the pid of `{erl_tracer, Pid}`, port events skipped the tracer module (their
//! timestamp lost the unique integer), an immediate port call reported `[]` as the MFA and a
//! port tracer got no receive or process events (`enif_port_command` without a process).
//! Turning some flags off for new processes kept the others (erts drops them all with the
//! tracer), and turning flags off with a tracer did not replace the tracee's tracer.

use arinsal_difftest::{CallResult, RefErl};

const MODULE: &str = "trace_tracer_terms";

const SOURCE: &str = r#"-module(trace_tracer_terms).
-export([run/0]).
run() ->
    {terms(), port_events(), sequential(), immediate(), port_tracer(), new_tracing(),
     replace_off(), session_tracer(), reload(), event_patterns(), on_load_pattern(),
     session_gc()}.
terms() ->
    R = fun(F) -> try F() catch C:E -> {C, E} end end,
    P = spawn(fun() -> receive stop -> ok end end),
    T = spawn(fun() -> receive stop -> ok end end),
    Out = [R(fun() -> erlang:trace(P, true, [call, {tracer, {erl_tracer, T}}]) end),
           R(fun() -> erlang:trace(P, true, [call, {tracer, no_such_module, T}]) end),
           R(fun() -> erlang:trace(P, true, [call, {tracer, erl_tracer, T}]) end),
           erlang:trace_info(P, tracer) =:= {tracer, T},
           R(fun() -> erlang:trace(P, false, [call]) end),
           R(fun() -> trace:session_create(x, {no_such_module, 1}, []) end),
           R(fun() -> element(1, trace:session_create(x, {erl_tracer, T}, [])) =/= error end),
           R(fun() -> trace:session_create(x, [], []) end),
           R(fun() -> erlang:trace_pattern({trace_tracer_terms, run, 0}, true, [{meta, no_such_module, 1}]) end),
           R(fun() -> erlang:trace_pattern({trace_tracer_terms, run, 0}, true, [{meta, erl_tracer, T}]) end),
           erlang:trace_info({trace_tracer_terms, run, 0}, meta) =:= {meta, T},
           R(fun() -> erlang:trace_pattern({trace_tracer_terms, run, 0}, false, [meta]) end)],
    P ! stop, T ! stop,
    Out.
port_events() ->
    Self = self(),
    T = spawn_link(fun() -> collect(Self, []) end),
    Port = open_port({spawn, "cat"}, [binary]),
    1 = erlang:trace(Port, true, [send, 'receive', strict_monotonic_timestamp, {tracer, T}]),
    true = erlang:port_command(Port, <<"x">>),
    receive {Port, {data, <<"x">>}} -> ok end,
    Info = erlang:trace_info(Port, tracer) =:= {tracer, T},
    Ref = erlang:trace_delivered(all),
    receive {trace_delivered, all, Ref} -> ok end,
    1 = erlang:trace(Port, false, [send, 'receive']),
    port_close(Port),
    T ! done,
    receive {events, Events} -> {Info, [shape(E, Port) || E <- Events]} end.
shape({trace_ts, Port, 'receive', {_, {command, C}}, {M, U}}, Port) ->
    {command, C, is_integer(M), is_integer(U)};
shape({trace_ts, Port, send, Msg, To, {M, U}}, Port) ->
    {send, element(2, Msg), is_pid(To), is_integer(M), is_integer(U)};
shape(Other, _) -> Other.
collect(Parent, Acc) ->
    receive
        done -> Parent ! {events, lists:reverse(Acc)};
        Msg -> collect(Parent, [Msg | Acc])
    end.
sequential() ->
    T = spawn(fun() -> receive stop -> ok end end),
    A = seq_trace:set_system_tracer({erl_tracer, T}),
    B = seq_trace:get_system_tracer() =:= T,
    C = seq_trace:set_system_tracer(false) =:= T,
    D = try erlang:system_flag(sequential_tracer, {no_such_module, 1}) catch Cl:E -> {Cl, E} end,
    Dead = spawn(fun() -> ok end),
    M = monitor(process, Dead),
    receive {'DOWN', M, _, _, _} -> ok end,
    F = try seq_trace:set_system_tracer(Dead) catch Cl2:E2 -> {Cl2, E2} end,
    T ! stop,
    {A, B, C, D, F, seq_trace:get_system_tracer()}.
%% The events of a tracer callback that runs without a process reach a port tracer.
port_tracer() ->
    T = open_port({spawn, "cat"}, [binary, {packet, 4}]),
    P = spawn(fun() -> receive _ -> ok end end),
    1 = erlang:trace(P, true, ['receive', procs, {tracer, T}]),
    P ! hello,
    Events = from_port(T, P),
    port_close(T),
    Events.
from_port(T, P) ->
    receive
        {T, {data, Data}} ->
            case binary_to_term(Data) of
                {trace, P, exit, Reason} -> [{exit, Reason}];
                {trace, P, What, Arg} -> [{What, Arg} | from_port(T, P)]
            end
    after 5000 -> [timeout]
    end.
%% `trace(new_processes | new_ports, ...)`: what each change leaves, and what a child gets.
new_tracing() ->
    T = spawn(fun() -> receive stop -> ok end end),
    [new_tracing(new_processes, T, [send, procs, timestamp]),
     new_tracing(new_ports, T, [send, ports, timestamp])].
new_tracing(Spec, T, [A, B, C] = All) ->
    Info = fun() ->
                   {flags, Flags} = erlang:trace_info(Spec, flags),
                   {tracer, Tracer} = erlang:trace_info(Spec, tracer),
                   {lists:sort(Flags), Tracer =:= T orelse Tracer}
           end,
    Change = fun(How, Flags) ->
                     Opts = case How of true -> [{tracer, T} | Flags]; false -> Flags end,
                     _ = erlang:trace(Spec, How, Opts),
                     Info()
             end,
    Steps = [Change(true, All), Change(false, [A]), Change(true, [A]), Change(false, All),
             Change(true, [C]), Change(true, [A, B])],
    Child = case Spec of
                new_processes ->
                    P = spawn(fun() -> receive stop -> ok end end),
                    {flags, F} = erlang:trace_info(P, flags),
                    {tracer, Tr} = erlang:trace_info(P, tracer),
                    P ! stop,
                    {lists:sort(F), Tr =:= T orelse Tr};
                new_ports ->
                    Port = open_port({spawn, "cat"}, [binary]),
                    {flags, F} = erlang:trace_info(Port, flags),
                    {tracer, Tr} = erlang:trace_info(Port, tracer),
                    port_close(Port),
                    {lists:sort(F), Tr =:= T orelse Tr}
            end,
    {Steps, Child, Change(false, All)}.
%% Turning flags off with a tracer replaces the tracer of a tracee that stays traced.
replace_off() ->
    Wait = fun() -> receive stop -> ok end end,
    [P, T1, T2] = [spawn(Wait) || _ <- [1, 2, 3]],
    1 = erlang:trace(P, true, [send, procs, {tracer, T1}]),
    1 = erlang:trace(P, false, [send, {tracer, T2}]),
    {tracer, Tracer} = erlang:trace_info(P, tracer),
    {flags, Flags} = erlang:trace_info(P, flags),
    [X ! stop || X <- [P, T1, T2]],
    {Tracer =:= T2, Flags}.
%% A session's own tracer is used for its tracees and new processes, and gone with the session.
session_tracer() ->
    Wait = fun() -> receive stop -> ok end end,
    [P, T] = [spawn(Wait) || _ <- [1, 2]],
    S = trace:session_create(sample, T, []),
    1 = trace:process(S, P, true, [send]),
    _ = trace:process(S, new_processes, true, [send]),
    {tracer, A} = trace:info(S, P, tracer),
    {tracer, B} = trace:info(S, new_processes, tracer),
    _ = trace:process(S, new_processes, false, [send]),
    C = trace:info(S, new_processes, flags),
    D = trace:info(S, new_processes, tracer),
    BadTracer = try trace:process(S, P, true, [send, {tracer, T}])
                catch Cl:E -> {Cl, E} end,
    true = trace:session_destroy(S),
    [X ! stop || X <- [P, T]],
    {A =:= T, B =:= T, C, D, BadTracer}.
%% A code commit empties `tracer_hash`; the next event resolves the tracer module again.
reload() ->
    Self = self(),
    M = trace_tracer_reload,
    {ok, M, Bin} = compile:forms([{attribute, 1, module, M}]),
    T = spawn_link(fun() -> collect(Self, []) end),
    P = spawn_link(fun L() -> receive {N, From} -> From ! N, L(); stop -> ok end end),
    1 = erlang:trace(P, true, [send, {tracer, T}]),
    lists:foreach(fun(N) ->
                          P ! {N, Self},
                          receive N -> ok end,
                          _ = code:purge(M),
                          {module, M} = code:load_binary(M, "reload", Bin)
                  end, lists:seq(1, 20)),
    Ref = erlang:trace_delivered(P),
    receive {trace_delivered, P, Ref} -> ok end,
    P ! stop,
    T ! done,
    receive {events, Events} -> [N || {trace, _, send, N, _} <- Events] end.
%% Each change of an event pattern is staged next to the active one and then published, so
%% several changes in a row check that both copies stay equal.
event_patterns() ->
    Self = self(),
    T = spawn_link(fun() -> collect(Self, []) end),
    S = trace:session_create(events, T, []),
    P = spawn_link(fun L() -> receive {send, M} -> Self ! M, L(); stop -> ok; _ -> L() end end),
    1 = trace:process(S, P, true, [send, 'receive']),
    Step = fun(N) ->
                   P ! {send, N},
                   receive N -> ok end,
                   Ref = erlang:trace_delivered(P),
                   receive {trace_delivered, P, Ref} -> ok end
           end,
    Only = fun(N) -> [{['_', N], [], []}] end,
    Info = fun() -> {trace:info(S, send, match_spec), trace:info(S, 'receive', match_spec)} end,
    Changes = [{send, Only(2)}, {send, false}, {'receive', false}, {send, true},
               {'receive', [{['_', '_', {send, 6}], [], []}]}, {send, Only(7)},
               {'receive', true}],
    Step(1),
    Infos = [begin
                 1 = case Event of
                         send -> trace:send(S, Spec, []);
                         'receive' -> trace:recv(S, Spec, [])
                     end,
                 Step(N),
                 Info()
             end || {N, {Event, Spec}} <- lists:enumerate(2, Changes)],
    true = trace:session_destroy(S),
    P ! stop,
    T ! done,
    receive
        {events, Events} ->
            {Infos, [{Kind, case M of {send, N} -> N; N -> N end}
                     || E <- Events, {Kind, M} <- [event(E)]]}
    end.
event({trace, _, send, M, _}) -> {send, M};
event({trace, _, 'receive', M}) -> {'receive', M};
event(Other) -> {other, Other}.
%% The `on_load` pattern of a session reaches modules loaded afterwards, until it is removed.
on_load_pattern() ->
    M = trace_tracer_on_load,
    {ok, M, Bin} = compile:forms([{attribute, 1, module, M},
                                  {attribute, 2, export, [{f, 1}]},
                                  {function, 3, f, 1,
                                   [{clause, 3, [{var, 3, 'X'}], [], [{var, 3, 'X'}]}]}]),
    S = trace:session_create(loads, self(), []),
    Load = fun() ->
                   _ = code:purge(M),
                   true = code:delete(M) orelse not erlang:module_loaded(M),
                   _ = code:purge(M),
                   {module, M} = code:load_binary(M, "on_load", Bin),
                   Traced = trace:info(S, {M, f, 1}, traced),
                   {Traced, trace:info(S, on_load, traced), trace:info(S, on_load, match_spec)}
           end,
    A = Load(),
    _ = trace:function(S, on_load, [{'_', [], []}], [local]),
    B = {Load(), lists:member(loads, [Name || {Name, _} <- trace:session_info(on_load)])},
    _ = trace:function(S, on_load, true, [call_count]),
    C = {Load(), trace:info(S, on_load, call_count)},
    _ = trace:function(S, on_load, false, [local, call_count]),
    D = Load(),
    _ = trace:function(S, on_load, true, [local]),
    true = trace:session_destroy(S),
    {A, B, C, D, trace:session_info(on_load)}.
%% A session whose last reference is collected while it traces is destroyed: its tracees (the
%% one linked with `set_on_link` too) lose it and its weak reference stops working.
session_gc() ->
    Self = self(),
    Wait = fun L() -> receive {link, Q} -> link(Q), Self ! linked, L(); stop -> ok end end,
    T = spawn(fun() -> receive stop -> ok end end),
    Rounds = [session_gc_round(Wait, T) || _ <- lists:seq(1, 20)],
    T ! stop,
    lists:usort(Rounds).
session_gc_round(Wait, T) ->
    P = spawn(Wait),
    Q = spawn(Wait),
    Self = self(),
    {Maker, Ref} = spawn_monitor(fun() ->
                                         {_, Weak} = S = trace:session_create(gone, T, []),
                                         1 = trace:process(S, P, true, [set_on_link, send]),
                                         1 = trace:function(S, {lists, seq, 2}, true, [local]),
                                         1 = trace:send(S, false, []),
                                         Self ! {self(), Weak},
                                         receive done -> ok end
                                 end),
    Weak = receive {Maker, W} -> W end,
    P ! {link, Q},
    receive linked -> ok end,
    Inherited = wait_sessions(Q),
    Maker ! done,
    receive {'DOWN', Ref, process, Maker, _} -> ok end,
    Gone = {wait_gone(P, 500), wait_gone(Q, 500)},
    Info = try trace:info(Weak, P, flags) catch error:badarg -> badarg end,
    Left = {erlang:trace_info(Q, flags), trace:session_info({lists, seq, 2})},
    P ! stop,
    Q ! stop,
    {[Name || {Name, _} <- Inherited], Gone, Info, Left}.
wait_sessions(P) ->
    case trace:session_info(P) of
        [] -> receive after 10 -> wait_sessions(P) end;
        Sessions -> Sessions
    end.
wait_gone(P, N) ->
    case trace:session_info(P) of
        [] -> gone;
        _ when N > 0 -> receive after 10 -> wait_gone(P, N - 1) end;
        Left -> Left
    end.
%% Tracing starts when `P` is already in its receive, so its first schedule is not an event.
blocked(P) ->
    case process_info(P, status) of
        {status, waiting} -> ok;
        _ -> erlang:yield(), blocked(P)
    end.
immediate() ->
    Self = self(),
    T = spawn_link(fun() -> collect(Self, []) end),
    Port = open_port({spawn, "cat"}, [binary]),
    P = spawn(fun() -> receive go -> true = erlang:port_command(Port, <<>>), Self ! connected, receive stop -> ok end end end),
    ok = blocked(P),
    1 = erlang:trace(P, true, [running_procs, {tracer, T}]),
    P ! go,
    receive connected -> ok end,
    ok = blocked(P),
    Ref = erlang:trace_delivered(P),
    receive {trace_delivered, P, Ref} -> ok end,
    T ! done,
    port_close(Port),
    receive
        {events, Events} ->
            P ! stop,
            %% Only these four are fixed. When the tracer's queue is busy, `enif_send`
            %% keeps the message in `P` and schedules `P` once more to flush it
            %% (`erts_schedule_flush_trace_messages`), which traces further in/out pairs.
            lists:sublist([{What, is_tuple(MFA) orelse MFA}
                           || {trace, _, What, MFA} <- Events], 4)
    end.
"#;

#[test]
fn tracer_terms_and_events_match_erl() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping tracer_terms differential test");
        return;
    };
    let beam = reference
        .compile_named(MODULE, SOURCE, &[])
        .expect("compile trace_tracer_terms");
    reference.load(MODULE, &beam).expect("load into erl");
    let CallResult::Ok(expected) = reference.call(MODULE, "run", &[]) else {
        panic!("{MODULE}:run() failed on erl");
    };
    let actual = crate::common::peer_eval(&[], &[&beam], &format!("{MODULE}:run()"));
    similar_asserts::assert_eq!(expected, actual);
}

const LINK_AFTER_COLLECT: &str = r#"-module(trace_session_link_collect).
-export([run/0]).
run() ->
    Wait = fun L() -> receive {link, Q} -> link(Q), L(); stop -> ok end end,
    T = spawn(fun() -> receive stop -> ok end end),
    Rounds = [round(Wait, T) || _ <- lists:seq(1, 200)],
    T ! stop,
    [{gone, gone}] = lists:usort(Rounds),
    ok.
round(Wait, T) ->
    P = spawn(Wait),
    Q = spawn(Wait),
    {M, Ref} = spawn_monitor(fun() ->
                                     S = trace:session_create(gone, T, []),
                                     1 = trace:process(S, P, true, [set_on_link, send])
                             end),
    receive {'DOWN', Ref, process, M, _} -> ok end,
    P ! {link, Q},
    Gone = {wait_gone(P, 500), wait_gone(Q, 500)},
    P ! stop,
    Q ! stop,
    Gone.
wait_gone(P, N) ->
    case trace:session_info(P) of
        [] -> gone;
        _ when N > 0 -> receive after 10 -> wait_gone(P, N - 1) end;
        Left -> Left
    end.
"#;

/// A `set_on_link` tracee links right after the last reference of its session is dropped, so
/// `sig_enqueue_trace` counts and releases a session that is waiting to be destroyed. erl
/// 29.1.1 segfaults on this module, so it runs on this runtime only.
#[test]
fn link_after_session_collect_destroys_it_once() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erlc unavailable; skipping");
        return;
    };
    let beam = reference
        .compile_named("trace_session_link_collect", LINK_AFTER_COLLECT, &[])
        .expect("compile trace_session_link_collect");
    let actual = crate::common::peer_eval(&[], &[&beam], "trace_session_link_collect:run()");
    similar_asserts::assert_eq!(arinsal_etf::OwnedTerm::Atom("ok".into()), actual);
}
