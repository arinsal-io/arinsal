//! A process that is suspended while a BIF of it handles the signals it sent before (a flush,
//! `process_info(self(), _)` here) goes on after the resume. In `erl` 29.1.1 it never does when the
//! flush ends in a later slice than it began (erl_process.c, erl_proc_sig_queue.c:
//! `FS_FLUSHING_SIGS`), and one scheduler does nothing else from then on, so there is no reference to
//! compare with.

const MODULE: &str = "suspend_in_flush";

const SOURCE: &str = r#"-module(suspend_in_flush).
-export([run/1]).

%% A process that asks about itself while it has many signals to handle first, which takes it
%% more than one slice, is suspended and resumed again and again. Then it goes on.
run(Ms) ->
    C = counters:new(1, []),
    P = spawn(fun() -> process_flag(trap_exit, true), asks(C) end),
    Fs = [spawn_monitor(fun() -> flood(P) end) || _ <- lists:seq(1, 3)],
    S = spawn_monitor(fun() -> suspends(P) end),
    receive after Ms -> ok end,
    [exit(F, kill) || {F, _} <- [S | Fs]],
    [receive {'DOWN', M, process, _, _} -> ok end || {_, M} <- [S | Fs]],
    goes_on(C, counters:get(C, 1), 200).

goes_on(_, _, 0) -> stuck;
goes_on(C, Before, Looks) ->
    receive after 50 -> ok end,
    counters:get(C, 1) > Before + 10 orelse goes_on(C, Before, Looks - 1).

asks(C) ->
    spin(300000),
    self() ! ping,
    unalias(alias([reply])),
    {message_queue_len, _} = process_info(self(), message_queue_len),
    receive ping -> ok end,
    counters:add(C, 1, 1),
    asks(C).

flood(P) ->
    Refs = [monitor(process, P) || _ <- lists:seq(1, 10000)],
    [demonitor(R) || R <- Refs],
    %% Not more than P handles.
    true = is_process_alive(P),
    flood(P).

suspends(P) ->
    erlang:suspend_process(P, [asynchronous]),
    receive after rand:uniform(3) - 1 -> ok end,
    erlang:resume_process(P),
    receive after rand:uniform(3) -> ok end,
    suspends(P).

spin(0) -> ok;
spin(N) -> spin(N - 1).
"#;

#[test]
fn a_process_suspended_while_it_flushes_signals_goes_on_after_the_resume() {
    let beam = crate::common::erl_beam(MODULE, SOURCE).expect("erlc");
    let result = crate::common::arinsal_once(MODULE, &beam, "suspend_in_flush:run(3000)");
    assert_eq!(result, arinsal_etf::OwnedTerm::Atom("true".into()));
}
