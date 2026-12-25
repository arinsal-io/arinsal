//! Rare turns of the parked receive timer and of the direct unlink that random programs
//! (sig_fuzz.rs) do not take: a receive arms its timer again at the moment the wheel of another
//! scheduler frees it, a suspend finds a receive that has just begun to wait, and an unlink finds
//! only one half of the link. `rearm` and `halves` give `true` on `erl` 29.1.1; `pause` stops
//! there, see suspend_due_receive_timer.rs.

const MODULE: &str = "timer_unlink_races";

const SOURCE: &str = r#"-module(timer_unlink_races).
-export([rearm/1, pause/1, halves/1]).

%% A receive parks its timer in the wheel of scheduler 1 and its process moves to scheduler 2,
%% where each receive arms the timer again, until the wheel frees it at that moment. Every
%% timeout comes, none early.
rearm(Rounds) ->
    Me = self(),
    Ps = [spawn_monitor(fun() -> rearm_rounds(Rounds), Me ! {done, self()} end) || _ <- lists:seq(1, 2)],
    [receive {'DOWN', M, process, P, R} -> normal = R after 60000 -> exit({stuck, process_info(P)}) end || {P, M} <- Ps],
    true.

rearm_rounds(0) -> ok;
rearm_rounds(N) ->
    on(1),
    Me = self(),
    Echo = spawn_opt(fun() -> echo(Me) end, [link, {scheduler, 2}]),
    self() ! {pong, 0},
    receive {pong, 0} -> ok end,
    Echo ! {ping, 1},
    receive {pong, 1} -> ok after 1 -> receive {pong, 1} -> ok end end,
    on(2),
    rearm_until(Echo, erlang:monotonic_time(microsecond) + 2500, 2),
    T0 = erlang:monotonic_time(),
    receive never -> ok after 1 -> ok end,
    true = erlang:monotonic_time() - T0 >= erlang:convert_time_unit(1, millisecond, native),
    unlink(Echo), exit(Echo, kill),
    rearm_rounds(N - 1).

rearm_until(Echo, End, I) ->
    Echo ! {ping, I},
    receive {pong, I} -> ok after 1 -> receive {pong, I} -> ok end end,
    case erlang:monotonic_time(microsecond) < End of
        true -> rearm_until(Echo, End, I + 1);
        false -> ok
    end.

echo(P) -> receive {ping, I} -> P ! {pong, I}, echo(P) end.

on(Scheduler) -> process_flag(scheduler, Scheduler), erlang:yield().

%% Suspends that hit a receive that has just begun to wait on another scheduler. The timeout
%% comes, and not early.
pause(Ms) ->
    Ps = [spawn_opt(fun() -> pause_waits(0, 0) end, [{scheduler, 1}]) || _ <- lists:seq(1, 4)],
    Ss = [spawn_opt(fun() -> pause_suspend(P, 1) end, [monitor, {scheduler, 2}]) || P <- Ps],
    receive after Ms -> ok end,
    [exit(S, kill) || {S, _} <- Ss],
    [receive {'DOWN', M, _, _, _} -> ok end || {_, M} <- Ss],
    Before = [counted(P) || P <- Ps],
    lists:all(fun({P, C}) -> goes_on(P, C, 200) end, lists:zip(Ps, Before)).

pause_waits(I, N) ->
    put(n, N),
    T0 = erlang:monotonic_time(),
    receive
        {go, J} -> pause_waits(J, N)
    after 3 ->
        true = erlang:monotonic_time() - T0 >= erlang:convert_time_unit(3, millisecond, native),
        pause_waits(I, N + 1)
    end.

pause_suspend(P, I) ->
    P ! {go, I},
    spin(rand:uniform(300)),
    erlang:suspend_process(P),
    erlang:resume_process(P),
    case I rem 50 of 0 -> receive after 5 -> ok end; _ -> ok end,
    pause_suspend(P, I + 1).

spin(0) -> ok;
spin(N) -> spin(N - 1).

counted(P) -> {dictionary, D} = process_info(P, dictionary), proplists:get_value(n, D).

goes_on(_, _, 0) -> false;
goes_on(P, N, Looks) ->
    receive after 50 -> ok end,
    counted(P) > N orelse goes_on(P, N, Looks - 1).

%% Unlinks that find one half, none, or a half with priority at a process that waits.
halves(0) -> true;
halves(N) ->
    process_flag(trap_exit, true),
    Me = self(),
    P = spawn(fun() -> peer(Me) end),
    [begin
         _ = [case L of
                  mine -> link(P);
                  mine_prio -> link(P, [priority]);
                  theirs -> ask(P, link, []);
                  theirs_prio -> ask(P, link, [priority]);
                  taken -> ask(P, unlink, [])
              end || L <- Links],
         settle(N),
         true = erlang:unlink(P),
         [] = [x || {links, Ls} <- [process_info(Me, links)], lists:member(P, Ls)],
         sync = ask(P, sync, []),
         [] = [x || {links, Ls} <- [process_info(P, links)], lists:member(Me, Ls)]
     end || Links <- [[], [mine], [mine_prio], [theirs], [theirs_prio], [mine, taken],
                      [mine_prio, theirs], [theirs_prio, mine], [mine, theirs_prio],
                      [mine, taken, theirs], [mine_prio, theirs_prio]]],
    M = monitor(process, P),
    exit(P, kill),
    receive {'DOWN', M, process, P, killed} -> ok end,
    receive {'EXIT', P, _} = E -> exit(E) after 0 -> ok end,
    halves(N - 1).

%% The peer waits already, or not yet.
settle(N) when N rem 2 =:= 0 -> receive after 1 -> ok end;
settle(_) -> ok.

ask(P, What, Opts) -> P ! {What, Opts}, receive {P, Answer} -> Answer end.

peer(Me) ->
    receive
        {link, Opts} -> true = link(Me, Opts), Me ! {self(), ok};
        {unlink, _} -> true = erlang:unlink(Me), Me ! {self(), ok};
        {sync, _} -> Me ! {self(), sync}
    end,
    peer(Me).
"#;

#[test]
fn rare_turns_of_receive_timers_and_unlinks_keep_the_rules() {
    let beam = crate::common::erl_beam(MODULE, SOURCE).expect("erlc");
    for call in ["rearm(500)", "pause(3000)", "halves(20)"] {
        let result =
            crate::common::arinsal_once(MODULE, &beam, &format!("timer_unlink_races:{call}"));
        assert_eq!(
            result,
            arinsal_etf::OwnedTerm::Atom("true".into()),
            "{call}"
        );
    }
}
