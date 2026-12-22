//! Monitor, demonitor and message signals to a process that is not running, which the sender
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
    order: 1;
    mixed_order: 1;
    running: 2;
    suspended: 1;
    exiting: 1;
    queued_on_heap: 1;
    queued_off_heap: 1;
    aliases: 1;
    waiting_alias: 1;
    timeouts: 1;
    trace_unfetched: 1;
    trace_fetched: 1;
    long_queue: 1;
    last_calls: 1;
    stress: 4;
}
