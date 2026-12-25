//! `erlang:suspend_process/1` of a process whose `receive ... after` is just due. The timeout
//! comes after the resume. In `erl` 29.1.1 it never does when no time was left
//! (erl_hl_timer.c, erts_resume_paused_proc_timer), so there is no reference to compare with.

const MODULE: &str = "suspend_due_receive_timer";

const SOURCE: &str = r#"-module(suspend_due_receive_timer).
-export([run/1]).

%% Suspends hit the last millisecond of a timeout again and again. When they are over, every
%% process still counts its timeouts.
run(Ms) ->
    Ps = [spawn(fun() -> count(0) end) || _ <- lists:seq(1, 8)],
    Ss = [spawn_monitor(fun() -> suspender(P) end) || P <- Ps],
    receive after Ms -> ok end,
    [exit(S, kill) || {S, _} <- Ss],
    [receive {'DOWN', M, _, _, _} -> ok end || {_, M} <- Ss],
    Before = [counted(P) || P <- Ps],
    lists:all(fun({P, N}) -> goes_on(P, N, 200) end, lists:zip(Ps, Before)).

count(N) -> put(n, N), receive never -> ok after 5 -> count(N + 1) end.

counted(P) -> {dictionary, D} = process_info(P, dictionary), proplists:get_value(n, D).

goes_on(_, _, 0) -> false;
goes_on(P, N, Looks) ->
    receive after 50 -> ok end,
    counted(P) > N orelse goes_on(P, N, Looks - 1).

suspender(P) ->
    erlang:suspend_process(P),
    erlang:resume_process(P),
    receive after 9 + rand:uniform(4) -> suspender(P) end.
"#;

#[test]
fn a_receive_that_is_due_when_suspended_times_out_after_the_resume() {
    let beam = crate::common::erl_beam(MODULE, SOURCE).expect("erlc");
    let result = crate::common::arinsal_once(MODULE, &beam, "suspend_due_receive_timer:run(3000)");
    assert_eq!(result, arinsal_etf::OwnedTerm::Atom("true".into()));
}
