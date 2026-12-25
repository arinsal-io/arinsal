//! `erlang:suspend_process/1` of a process whose `erlang:send_after/3` timers fire meanwhile. A
//! timer that has sent its message stays in the process's tree a moment longer; the suspend must
//! not hold it and send it again. `erl` 29.1.1 does (erl_hl_timer.c, erts_pause_bif_timers), and
//! copies the message from a buffer the receiver may have freed, so there is no reference to
//! compare with.

const MODULE: &str = "suspend_fired_timer";

const SOURCE: &str = r#"-module(suspend_fired_timer).
-export([run/1]).

%% How many of the messages came whole and once: all until the time is over.
run(Ms) ->
    Me = self(),
    End = erlang:monotonic_time(millisecond) + Ms,
    {P, Ref} = spawn_monitor(fun() ->
                                 [arm(I) || I <- lists:seq(1, 300)],
                                 Me ! {done, take(301, End)}
                             end),
    S = spawn(fun() -> suspender(P) end),
    R = receive {done, X} -> X; {'DOWN', Ref, _, _, Why} -> Why after 60000 + Ms -> hang end,
    exit(S, kill),
    R.

suspender(P) ->
    erlang:suspend_process(P),
    erlang:resume_process(P),
    [erlang:yield() || _ <- lists:seq(1, rand:uniform(30))],
    suspender(P).

arm(I) -> erlang:send_after(1, self(), {tm, I, [I, {I}, "some text"]}).

take(N, End) ->
    receive
        {tm, I, [I, {I}, "some text"]} ->
            case put(I, true) of
                undefined -> erase(I - 20000), arm(N), take(N + 1, End);
                true -> {twice, I}
            end;
        Other -> {not_whole, Other}
    after 0 ->
        case erlang:monotonic_time(millisecond) > End of
            true -> once;
            false -> take(N, End)
        end
    end.
"#;

#[test]
fn a_timer_that_fires_during_a_suspend_sends_its_message_once() {
    let beam = crate::common::erl_beam(MODULE, SOURCE).expect("erlc");
    let result = crate::common::arinsal_once(MODULE, &beam, "suspend_fired_timer:run(8000)");
    assert_eq!(result, arinsal_etf::OwnedTerm::Atom("once".into()));
}
