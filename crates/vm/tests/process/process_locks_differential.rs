//! What processes do without a lock that OTP 29.1.1 takes for it, compared with it
//! (docs/runtime/process-locks.md): a receive that looks for signals and then waits while other
//! schedulers send, the same with a timeout that fires meanwhile, and the schedule-in and
//! schedule-out of processes that are traced, profiled, suspended or watched.

use arinsal_difftest::{CallOptions, CallResult, RefErl};

const MODULE: &str = "process_locks_test";

const SOURCE: &str = r#"-module(process_locks_test).
-compile([export_all, nowarn_export_all]).

until_waiting(P) ->
    case process_info(P, status) of
        {status, waiting} -> ok;
        _ -> erlang:yield(), until_waiting(P)
    end.
waiting(Fun) -> P = spawn(Fun), until_waiting(P), P.
rest() -> receive M -> [M | rest()] after 50 -> [] end.
join(Ps) -> [receive {'DOWN', R, process, P, Why} -> Why after 60000 -> timeout end || {P, R} <- Ps].

%% Senders on every scheduler against a receiver that waits again after each message: each
%% message arrives once, in the order of its sender.
no_wakeup_lost() -> [no_wakeup_lost(Data) || Data <- [on_heap, off_heap]].
no_wakeup_lost(Data) ->
    Me = self(),
    {P, _} = spawn_opt(fun() -> Me ! {got, take(80000, #{})} end, [monitor, {message_queue_data, Data}]),
    Ss = [spawn_monitor(fun() -> [begin P ! {S, I}, pause(I) end || I <- lists:seq(1, 10000)] end)
          || S <- lists:seq(1, 8)],
    [normal, normal, normal, normal, normal, normal, normal, normal] = join(Ss),
    receive {got, X} -> X after 60000 -> {lost, process_info(P, [status, message_queue_len])} end.
take(0, Last) -> maps:to_list(Last);
take(N, Last) ->
    receive {S, I} -> true = I =:= maps:get(S, Last, 0) + 1, take(N - 1, Last#{S => I}) end.
pause(I) when I rem 7 =:= 0 -> erlang:yield();
pause(I) when I rem 501 =:= 0 -> timer:sleep(1);
pause(_) -> ok.

%% The same, one message at a time, so that every one finds the receiver about to wait.
hand_over() ->
    Rings = [spawn_monitor(fun() -> ring(4000) end) || _ <- lists:seq(1, 6)],
    lists:usort(join(Rings)).
ring(N) ->
    Me = self(),
    A = spawn_link(fun() -> relay(Me) end),
    B = spawn_link(fun() -> relay(A) end),
    C = spawn_link(fun() -> relay(B) end),
    [begin C ! {token, I}, receive {token, I} -> ok after 60000 -> exit({stuck, I}) end end
     || I <- lists:seq(1, N)],
    exit(done).
relay(To) -> receive {token, I} -> To ! {token, I}, relay(To) end.

%% Timeouts that fire as the process starts to wait, with messages that race with them.
timeouts_fire() ->
    Ps = [spawn_monitor(fun() -> exit(timed(300, I rem 3, 0)) end) || I <- lists:seq(1, 60)],
    lists:usort(join(Ps)).
timed(0, _, _) -> all_fired;
timed(N, T, X) ->
    receive never -> never after T -> ok end,
    receive after T -> ok end,
    timed(N - 1, T, X).

messages_and_timeouts() ->
    Ps = [begin
              P = spawn_opt(fun() -> exit(count(2000, 0)) end, [monitor]),
              {Q, _} = P,
              spawn(fun() -> [begin Q ! m, pause(I * 3), timer:sleep(I rem 40 div 39) end
                              || I <- lists:seq(1, 2000)] end),
              P
          end || _ <- lists:seq(1, 12)],
    lists:usort(join(Ps)).
count(0, _) -> all;
count(N, T) -> receive m -> count(N - 1, T) after 1 -> count(N, T + 1) end.

%% The waits there are: with and without clauses, timed, endless, polling, refused.
waits() ->
    Me = self(),
    Poll = receive a -> a after 0 -> none end,
    Bare = receive after 3 -> bare end,
    BareZero = receive after 0 -> bare_zero end,
    Bad = [try receive a -> a after T -> none end catch C:R -> {C, R} end || T <- [-1, a, 1 bsl 32]],
    BadBare = [try receive after T -> none end catch C:R -> {C, R} end || T <- [-1, a, 1 bsl 32]],
    Me ! x, Me ! a,
    Selected = receive a -> a after 0 -> none end,
    %% A wait without clauses is not ended, or kept busy, by a message that is queued.
    BareQueued = receive after 5 -> process_info(self(), message_queue_len) end,
    Sleeper = waiting(fun() -> receive after 60000 -> ok end end),
    Sleeper ! queued,
    until_waiting(Sleeper),
    {reductions, R1} = process_info(Sleeper, reductions),
    timer:sleep(20),
    {reductions, R2} = process_info(Sleeper, reductions),
    exit(Sleeper, kill),
    Left = receive x -> x after infinity -> none end,
    P = waiting(fun() -> receive after infinity -> ok end end),
    P ! ignored, P ! too,
    until_waiting(P),
    Queue = process_info(P, [messages, message_queue_len, status]),
    M = monitor(process, P),
    exit(P, stop),
    Down = receive {'DOWN', M, process, P, W} -> W after 5000 -> timeout end,
    {Poll, Bare, BareZero, Bad, BadBare, Selected, BareQueued, R2 - R1 < 1000, Left, Queue, Down}.

%% Signals other than messages reach a process that waits, and one that is about to.
signals_while_waiting() ->
    Me = self(),
    Rounds = [begin
        P = spawn(fun() -> process_flag(trap_exit, true), Me ! {ready, self()}, signals(Me, []) end),
        receive {ready, P} -> ok end,
        case I rem 2 of 0 -> until_waiting(P); 1 -> ok end,
        exit(P, {first, I rem 5}),
        M = monitor(process, P),
        {status, _} = process_info(P, status),
        L = spawn(fun() -> link(P), exit(second) end),
        ML = monitor(process, L),
        receive {'DOWN', ML, _, _, _} -> ok end,
        true = erlang:suspend_process(P),
        P ! third,
        {status, suspended} = process_info(P, status),
        true = erlang:resume_process(P),
        Got = receive {P, G} -> G after 5000 -> timeout end,
        receive {'DOWN', M, process, P, Why} -> {Got, Why} after 5000 -> no_down end
    end || I <- lists:seq(1, 200)],
    lists:usort(Rounds).
signals(To, Got) when length(Got) =:= 3 -> To ! {self(), lists:reverse(Got)}, exit(bye);
signals(To, Got) ->
    receive {'EXIT', _, Why} -> signals(To, [Why | Got]); M -> signals(To, [M | Got]) end.

%% The schedule-in and schedule-out events of a receiver, in order.
running_events() ->
    P = waiting(fun() -> receiver() end),
    1 = erlang:trace(P, true, [running, 'receive', procs]),
    [begin P ! M, until_waiting(P) end || M <- [one, {wait, 5}, two, {sleep, 2}, three]],
    timer:sleep(20),
    until_waiting(P),
    P ! stop,
    Es = rest(),
    [case E of {trace, _, W, X} -> {W, X}; {trace, _, W, X, Y} -> {W, X, Y} end || E <- Es].
receiver() ->
    receive
        stop -> exit(stopped);
        {wait, T} -> receive never -> ok after T -> ok end, receiver();
        {sleep, T} -> receive after T -> ok end, receiver();
        _ -> receiver()
    end.

%% The active and inactive messages of a profiled receiver, and of its suspension.
profiled() ->
    Me = self(),
    P = waiting(fun() -> receiver() end),
    Collector = spawn(fun() -> profile(P, []) end),
    undefined = erlang:system_profile(Collector, [runnable_procs]),
    [begin P ! M, until_waiting(P) end || M <- [one, two, {wait, 3}]],
    timer:sleep(20),
    until_waiting(P),
    true = erlang:suspend_process(P),
    P ! three,
    true = erlang:resume_process(P),
    until_waiting(P),
    P ! stop,
    timer:sleep(50),
    {Collector, _} = erlang:system_profile(undefined, []),
    Collector ! {get, Me},
    receive {profile, L} -> L after 5000 -> timeout end.
profile(P, L) ->
    receive
        {profile, P, S, {M, F, A}, _} -> profile(P, [{S, {M, F, A}} | L]);
        {get, To} -> To ! {profile, lists:reverse(L)};
        _ -> profile(P, L)
    end.

%% A queue length limit and receive tracing act on messages when they are fetched.
watched() ->
    Me = self(),
    P = waiting(fun() -> held(Me) end),
    Old = erlang:system_monitor(Me, [{long_message_queue, {2, 8}}]),
    [P ! {n, I} || I <- lists:seq(1, 20)],
    until_waiting(P),
    P ! go,
    Taken = receive {taken, P, N} -> N after 5000 -> timeout end,
    Events = [{What, Q =:= P} || {monitor, Q, long_message_queue, What} <- rest(), Q =:= P],
    erlang:system_monitor(Old),
    {Taken, Events}.
held(To) -> receive go -> To ! {taken, self(), length(all())}, held(To) end.
all() -> receive {n, I} -> [I | all()] after 0 -> [] end.
"#;

fn compare(function: &str, schedulers: usize) {
    let reference =
        RefErl::start_with_erl_args(&["+S", &format!("{schedulers}:{schedulers}")]).expect("OTP");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    // The fixture has limits of its own, 60 s for a lost message. The default limit of a call is
    // shorter than 600 timers in each of 60 processes take on a slow machine.
    let limit = CallOptions {
        timeout_ms: Some(120_000),
        ..Default::default()
    };
    let expected = reference.call_opts(MODULE, function, &[], &limit).result;
    assert!(
        matches!(expected, CallResult::Ok(_)),
        "{function}: {expected:?}"
    );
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
    no_wakeup_lost: 4;
    hand_over: 4;
    timeouts_fire: 4;
    messages_and_timeouts: 4;
    waits: 1;
    signals_while_waiting: 2;
    running_events: 1;
    profiled: 1;
    watched: 1;
}
