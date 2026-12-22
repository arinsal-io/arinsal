//! A receive timer parked when its receive takes a message and re-armed in place by the next
//! receive (beyond erts, `erts_park_proc_timer`) times out exactly as erl's freshly created
//! one: shorter and equal timeouts after a park, many re-arms, a message during a re-armed
//! wait, exit, suspend and resume with a set or parked timer, a gen-style alias call that times
//! out with its late reply dropped, and parked timers on every scheduler. Elapsed times are
//! compared as bounds.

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
    lists:usort([receive {P, R, Ok} -> {R, Ok} after 3000 -> lost end || P <- Ps]).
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
