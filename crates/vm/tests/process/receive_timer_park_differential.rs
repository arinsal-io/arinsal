//! A receive timer parked when its receive takes a message and re-armed in place by the next
//! receive (beyond erts, `erts_park_proc_timer`) times out exactly as erl's freshly created
//! one: shorter and equal timeouts after a park, many re-arms, a message during a re-armed
//! wait, exit, suspend and resume with a set or parked timer, a gen-style alias call that times
//! out with its late reply dropped, parked timers on every scheduler, and processes that park
//! and re-arm a timer in the wheel of a scheduler they have left. A wait that reads no clock when
//! it begins (`UnreadDeadlines`) never ends early either: longer timeouts than the parked one, more
//! of them than one list holds, next to a busy process, and in a process killed or suspended right
//! after. Elapsed times are compared as bounds.

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::{Term, global_atoms};

const MODULE: &str = "receive_timer_park_differential";
const CASES: &[&str] = &[
    "basic",
    "shorter",
    "rearm",
    "many",
    "msg_during",
    "exit",
    "suspend",
    "suspend_parked",
    "alias_call_timeout",
    "schedulers",
    "migrate",
    "migrate_shorter",
    "migrate_race",
    "longer",
    "longer_then_shorter",
    "crowd",
    "crowd_messages",
    "busy",
    "exit_armed",
    "suspend_armed",
];

const SOURCE: &str = r#"-module(receive_timer_park_differential).
-export([run/1]).

ms(T0) -> erlang:monotonic_time(millisecond) - T0.
now_ms() -> erlang:monotonic_time(millisecond).
delayed(To, Msg, D) -> spawn(fun() -> timer:sleep(D), To ! Msg end).
park(T) -> S = self(), delayed(S, parked, 1), receive parked -> ok after T -> bad end.

acall(P, Req, T) ->
    Mref = erlang:monitor(process, P, [{alias, demonitor}]),
    erlang:send(P, {call, [alias | Mref], Req}, [noconnect]),
    receive
        {[alias | Mref], Reply} -> erlang:demonitor(Mref, [flush]), {ok, Reply};
        {'DOWN', Mref, _, _, R} -> {down, R}
    after T -> erlang:demonitor(Mref, [flush]), timeout
    end.
aserver() ->
    receive
        {call, [alias | A] = Tag, {sleep, D}} -> timer:sleep(D), A ! {Tag, late}, aserver();
        {call, [alias | A] = Tag, ping} -> A ! {Tag, pong}, aserver()
    end.

run(basic) ->
    T0 = now_ms(), R = receive x -> got after 100 -> timeout end, {R, ms(T0) >= 100};
run(shorter) ->
    park(5000),
    T0 = now_ms(), R = receive x -> got after 50 -> timeout end, E = ms(T0),
    {R, E >= 50, E < 1000};
run(rearm) ->
    S = self(), delayed(S, a, 150), T1 = now_ms(),
    receive a -> ok after 300 -> bad end, Waited = ms(T1),
    T0 = now_ms(), R = receive x -> got after 300 -> timeout end, E = ms(T0),
    {R, Waited >= 150, E >= 300, E < 1000};
run(many) ->
    [park(200) || _ <- lists:seq(1, 200)],
    T0 = now_ms(), R = receive x -> got after 200 -> timeout end, E = ms(T0),
    {R, E >= 200, E < 1000};
run(msg_during) ->
    park(300),
    S = self(), delayed(S, b, 100), T0 = now_ms(),
    R = receive b -> got after 300 -> timeout end, E = ms(T0),
    {R, E >= 100, E < 300};
run(exit) ->
    P = spawn(fun() -> park(5000), receive stop -> ok end end),
    timer:sleep(50), M = monitor(process, P), P ! stop,
    receive {'DOWN', M, _, _, R} -> R after 1000 -> no_down end;
run(suspend) ->
    Me = self(),
    P = spawn(fun() -> park(5000), T0 = now_ms(),
                       R = receive x -> got after 200 -> timeout end, Me ! {done, R, ms(T0)} end),
    timer:sleep(50), true = erlang:suspend_process(P), timer:sleep(300),
    true = erlang:resume_process(P),
    receive {done, R, E} -> {R, E >= 200} after 2000 -> no_done end;
run(suspend_parked) ->
    Me = self(),
    P = spawn(fun() -> park(5000), receive go -> ok end, T0 = now_ms(),
                       R = receive x -> got after 100 -> timeout end, Me ! {done, R, ms(T0)} end),
    timer:sleep(50), true = erlang:suspend_process(P), true = erlang:resume_process(P), P ! go,
    receive {done, R, E} -> {R, E >= 100, E < 1000} after 2000 -> no_done end;
run(alias_call_timeout) ->
    P = spawn(fun aserver/0),
    Pongs = lists:usort([acall(P, ping, 5000) || _ <- lists:seq(1, 1000)]),
    Late = acall(P, {sleep, 200}, 100),
    timer:sleep(200),
    Stray = receive M -> {stray, M} after 0 -> none end,
    After = acall(P, ping, 5000),
    exit(P, kill),
    {Pongs, Late, Stray, After};
run(schedulers) ->
    Me = self(),
    Ps = [spawn_opt(fun() -> park(300), T0 = now_ms(),
                             R = receive x -> got after 300 -> timeout end,
                             Me ! {self(), R, ms(T0) >= 300} end,
                    [{scheduler, (I rem erlang:system_info(schedulers)) + 1}])
          || I <- lists:seq(1, 16)],
    lists:usort([receive {P, R, Ok} -> {R, Ok} after 3000 -> lost end || P <- Ps]);
%% The timer stays in the wheel of the first scheduler.
run(migrate) ->
    on(fun() ->
        to(1), park(300),
        to(2), [park(300) || _ <- lists:seq(1, 50)],
        T0 = now_ms(), R = receive x -> got after 300 -> timeout end, E = ms(T0),
        to(1), T1 = now_ms(), R1 = receive x -> got after 100 -> timeout end, E1 = ms(T1),
        {R, E >= 300, E < 1000, R1, E1 >= 100, E1 < 1000}
    end);
run(migrate_shorter) ->
    on(fun() ->
        to(1), park(5000),
        to(2), T0 = now_ms(), R = receive x -> got after 50 -> timeout end, E = ms(T0),
        to(1), park(5000), to(2), park(5000), to(1),
        P = self(), true = erlang:is_process_alive(P),
        {R, E >= 50, E < 1000}
    end);
%% Messages arrive about when the timer comes up on the other scheduler.
run(migrate_race) ->
    Me = self(),
    Ps = [spawn_monitor(fun() -> exit(race(I, 400, 0)) end) || I <- lists:seq(1, 40)],
    Rs = [receive {'DOWN', M, process, P, R} -> R after 60000 -> {stuck, process_info(P)} end
          || {P, M} <- Ps],
    Stray = receive X -> X after 0 -> none end,
    {lists:usort(Rs), Stray, Me =:= self()};
%% A wait not shorter than the one the timer was set for reads no clock when it begins.
run(longer) ->
    on(fun() ->
        to(1),
        [begin
             park(T), T0 = erlang:monotonic_time(),
             R = receive x -> got after 2 * T -> timeout end,
             {R, late(T0, 2 * T)}
         end || T <- [20, 50, 100]]
    end);
run(longer_then_shorter) ->
    on(fun() ->
        to(1), park(100), park(200), park(400),
        T0 = now_ms(), R = receive x -> got after 50 -> timeout end, E = ms(T0),
        {R, E >= 50, E < 1000}
    end);
%% More waits begin on the scheduler between two rounds of its duties than it keeps a list for.
run(crowd) ->
    crowd(100, fun(_) -> wait_again(20, 30) end);
run(crowd_messages) ->
    crowd(100, fun(I) ->
        case I rem 3 of
            0 -> wait_again(20, 30);
            1 -> [park(20) || _ <- lists:seq(1, 20)], wait_again(20, 20);
            2 -> [park(20) || _ <- lists:seq(1, 10)], wait_again(20, 5)
        end
    end);
%% The other process on the scheduler uses up its time slices while the wait begins and ends.
run(busy) ->
    on(fun() ->
        to(1), Me = self(),
        B = spawn_opt(fun() -> to(1), Me ! go, burn(0) end, [link]),
        receive go -> ok end,
        R = [wait_again(20, 25) || _ <- lists:seq(1, 10)],
        unlink(B), exit(B, kill), lists:usort(R)
    end);
%% The process is killed right after its wait began.
run(exit_armed) ->
    on(fun() ->
        to(1),
        lists:usort([begin
            {P, M} = armed(), exit(P, kill),
            receive {'DOWN', M, _, _, R} -> R after 5000 -> no_down end
        end || _ <- lists:seq(1, 200)])
    end);
run(suspend_armed) ->
    on(fun() ->
        to(1),
        lists:usort([begin
            {P, M} = armed(),
            true = erlang:suspend_process(P), true = erlang:resume_process(P),
            P ! x,
            receive {'DOWN', M, _, _, R} -> R after 5000 -> no_down end
        end || _ <- lists:seq(1, 200)])
    end).

late(T0, T) -> erlang:monotonic_time() - T0 >= erlang:convert_time_unit(T, millisecond, native).
wait_again(Before, T) ->
    park(Before), T0 = erlang:monotonic_time(),
    R = receive x -> got after T -> timeout end,
    {R, late(T0, T)}.
crowd(N, Fun) ->
    Ps = [element(2, spawn_monitor(fun() -> to(1), exit(Fun(I)) end)) || I <- lists:seq(1, N)],
    lists:usort([receive {'DOWN', M, _, _, R} -> R after 20000 -> lost end || M <- Ps]).
burn(N) -> burn(N + 1).
armed() ->
    Me = self(),
    PM = {P, _} = spawn_monitor(fun() ->
        to(1), Me ! {self(), up}, receive one -> ok after 5000 -> exit(early) end,
        Me ! {self(), ready}, receive x -> exit(got) after 5000 -> exit(early) end
    end),
    receive {P, up} -> ok end, P ! one,
    receive {P, ready} -> ok end,
    PM.

on(Fun) ->
    {_, M} = spawn_monitor(fun() -> exit(Fun()) end),
    receive {'DOWN', M, _, _, R} -> R after 20000 -> timeout end.
to(S) -> process_flag(scheduler, S), S = erlang:system_info(scheduler_id).

race(_, 0, _) -> done;
race(I, N, Early) ->
    to(1 + N rem 2),
    T = 1 + (N + I) rem 3,
    S = self(),
    Ref = make_ref(),
    case N rem 4 of
        0 -> ok;
        _ -> erlang:send_after((N + I) rem 4, S, Ref)
    end,
    T0 = erlang:monotonic_time(),
    Got = receive Ref -> true after T -> false end,
    E = erlang:monotonic_time() - T0,
    case Got orelse E >= erlang:convert_time_unit(T, millisecond, native) of
        true -> ok;
        false -> exit({early, T, E})
    end,
    case N rem 4 =/= 0 andalso not Got of
        true -> receive Ref -> ok after 5000 -> exit(lost) end;
        false -> ok
    end,
    race(I, N - 1, Early).
"#;

#[test]
fn parked_receive_timer_times_out_like_erl() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping receive timer park differential test");
        return;
    };
    let beam = reference
        .compile_named(MODULE, SOURCE, &[])
        .expect("compile receive_timer_park_differential");
    reference.load(MODULE, &beam).expect("load into erl");
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load into arinsal");
    for case in CASES {
        let want: OwnedTerm =
            match reference.call(MODULE, "run", &[OwnedTerm::Atom((*case).into())]) {
                CallResult::Ok(term) => term,
                other => panic!("{MODULE}:run({case}) on erl: {other:?}"),
            };
        let arg = Term::atom(global_atoms().intern(case).unwrap());
        let actual = vm
            .eval_scheduled(MODULE, "run", &[arg], 2)
            .unwrap_or_else(|error| panic!("{MODULE}:run({case}): {error}"));
        similar_asserts::assert_eq!(actual.term, want, "{MODULE}:run({case})");
    }
}
