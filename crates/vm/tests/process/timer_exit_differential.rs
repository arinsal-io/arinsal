use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;

const SOURCE: &str = r#"
-module(timer_exit_diff).
-export([run/0, remote_cancel/0, exit_paused/0, dirty_suspend/0, paused_receive/0,
         exit_paused_receive/0]).

run() ->
    Pid = spawn(fun() -> receive stop -> ok end end),
    Timers = [erlang:send_after(60000, Pid, late) || _ <- lists:seq(1, 100)],
    Monitor = erlang:monitor(process, Pid),
    exit(Pid, kill),
    Down = receive {'DOWN', Monitor, process, Pid, killed} -> ok after 5000 -> timeout end,
    Canceled = lists:all(fun(Timer) -> erlang:read_timer(Timer) =:= false end, Timers),
    {Down, Canceled}.

remote_cancel() ->
    Parent = self(),
    Target = spawn_opt(fun() -> receive stop -> ok end end, [{scheduler, 2}]),
    _ = spawn_opt(fun() ->
        Timer = erlang:send_after(60000, Target, late),
        Monitor = erlang:monitor(process, Target),
        exit(Target, kill),
        Down = receive {'DOWN', Monitor, process, Target, killed} -> ok
               after 5000 -> timeout end,
        Parent ! {remote_cancel, Down, erlang:read_timer(Timer)}
    end, [{scheduler, 1}]),
    receive Result -> Result after 6000 -> timeout end.

paused_receive() ->
    Parent = self(),
    Pid = spawn(fun() -> receive never -> ok after 200 -> Parent ! {self(), fired} end end),
    erlang:yield(),
    receive after 20 -> ok end,
    true = erlang:suspend_process(Pid),
    true = erlang:suspend_process(Pid),
    receive after 400 -> ok end,
    true = erlang:resume_process(Pid),
    Held = receive {Pid, fired} -> fired_while_suspended after 300 -> held end,
    true = erlang:resume_process(Pid),
    Fired = receive {Pid, fired} -> fired after 2000 -> timeout end,
    {Held, Fired}.

exit_paused_receive() ->
    Pid = spawn(fun() -> receive never -> ok after 60000 -> ok end end),
    erlang:yield(),
    receive after 20 -> ok end,
    Monitor = erlang:monitor(process, Pid),
    true = erlang:suspend_process(Pid),
    exit(Pid, kill),
    receive {'DOWN', Monitor, process, Pid, killed} -> ok after 5000 -> timeout end.

exit_paused() ->
    Pid = spawn(fun() -> receive stop -> ok end end),
    Monitor = erlang:monitor(process, Pid),
    Before = erlang:send_after(60000, Pid, before_suspend),
    true = erlang:suspend_process(Pid),
    During = erlang:send_after(60000, Pid, during_suspend),
    false = erlang:read_timer(Before),
    false = erlang:read_timer(During),
    exit(Pid, kill),
    receive {'DOWN', Monitor, process, Pid, killed} -> ok after 5000 -> timeout end.

dirty_suspend() ->
    Parent = self(),
    Pid = spawn(fun() ->
        receive go ->
            Parent ! ready,
            erts_debug:dirty_cpu(wait, 800),
            Parent ! continued
        end
    end),
    Timer = erlang:send_after(60000, Pid, late),
    Pid ! go,
    receive ready -> ok end,
    receive after 50 -> ok end,
    true = erlang:suspend_process(Pid),
    false = erlang:read_timer(Timer),
    true = erlang:resume_process(Pid),
    receive continued -> ok after 5000 -> timeout end.
"#;

#[test]
fn process_exit_cancels_targeted_bif_timers() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping process-exit timer differential");
        return;
    };
    let beam = reference
        .compile_named("timer_exit_diff", SOURCE, &[])
        .expect("compile process-exit timer differential");
    reference
        .load("timer_exit_diff", &beam)
        .expect("load process-exit timer differential");
    let expected = reference.call("timer_exit_diff", "run", &[]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load process-exit timer differential");
    let actual = vm
        .eval_scheduled("timer_exit_diff", "run", &[], 2)
        .expect("run process-exit timer differential")
        .term;

    let result = OwnedTerm::Tuple(vec![OwnedTerm::atom("ok"), OwnedTerm::atom("true")]);
    similar_asserts::assert_eq!(expected, CallResult::Ok(result.clone()));
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual), "process exit timers");
}

#[test]
fn remote_scheduler_exit_cancels_timer_owned_by_another_scheduler() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping remote-scheduler timer differential");
        return;
    };
    let beam = reference
        .compile_named("timer_exit_diff", SOURCE, &[])
        .expect("compile remote-scheduler timer differential");
    reference
        .load("timer_exit_diff", &beam)
        .expect("load remote-scheduler timer differential");
    let expected = reference.call("timer_exit_diff", "remote_cancel", &[]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load remote-scheduler timer differential");
    let actual = vm
        .eval_scheduled("timer_exit_diff", "remote_cancel", &[], 2)
        .expect("run remote-scheduler timer differential")
        .term;

    let result = OwnedTerm::Tuple(vec![
        OwnedTerm::atom("remote_cancel"),
        OwnedTerm::atom("ok"),
        OwnedTerm::atom("false"),
    ]);
    similar_asserts::assert_eq!(expected, CallResult::Ok(result.clone()));
    similar_asserts::assert_eq!(
        expected,
        CallResult::Ok(actual),
        "remote timer cancellation"
    );
}

// erl_process.c (erts_continue_exit_process): the paused root is destroyed even when the
// active tree is empty.
#[test]
fn process_exit_destroys_paused_bif_timers() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping paused process-exit timer differential");
        return;
    };
    let beam = reference
        .compile_named("timer_exit_diff", SOURCE, &[])
        .expect("compile paused process-exit timer differential");
    reference
        .load("timer_exit_diff", &beam)
        .expect("load paused process-exit timer differential");
    let expected = reference.call("timer_exit_diff", "exit_paused", &[]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam)
        .expect("load paused process-exit timer differential");
    let actual = vm
        .eval_scheduled("timer_exit_diff", "exit_paused", &[], 2)
        .expect("run paused process-exit timer differential")
        .term;

    similar_asserts::assert_eq!(CallResult::Ok(OwnedTerm::atom("ok")), expected);
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual));
}

// erl_hl_timer.c (queue_canceled_timer): a dirty scheduler queues BIF timer cancellation
// with esdp->no == 0 when it applies a suspend deferred during the dirty BIF.
#[test]
fn dirty_suspend_queues_bif_timer_cancellation() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping dirty suspend timer differential");
        return;
    };
    let beam = reference
        .compile_named("timer_exit_diff", SOURCE, &[])
        .expect("compile dirty suspend timer differential");
    reference
        .load("timer_exit_diff", &beam)
        .expect("load dirty suspend timer differential");
    let expected = reference.call("timer_exit_diff", "dirty_suspend", &[]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load dirty suspend timer differential");
    let actual = vm
        .eval_scheduled("timer_exit_diff", "dirty_suspend", &[], 2)
        .expect("run dirty suspend timer differential")
        .term;

    similar_asserts::assert_eq!(CallResult::Ok(OwnedTerm::atom("ok")), expected);
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual));
}

const RESUME_SOURCE: &str = r#"
-module(timer_resume_diff).
-export([run/0]).

run() ->
    Pid = spawn(fun() -> receive {timeout, _, M} -> exit({got, M}) end end),
    Monitor = erlang:monitor(process, Pid),
    Timer = erlang:start_timer(200, Pid, hi),
    true = erlang:suspend_process(Pid),
    Paused = erlang:read_timer(Timer),
    true = erlang:resume_process(Pid),
    % The target resumes its timers when it handles the suspend monitor's demonitor; this
    % request is handled after it.
    {status, _} = erlang:process_info(Pid, status),
    Resumed = erlang:read_timer(Timer),
    Canceled = erlang:cancel_timer(Timer),
    Down = receive {'DOWN', Monitor, process, Pid, Reason} -> Reason after 5000 -> timeout end,
    {Paused, Resumed, Canceled, Down}.
"#;

// erl_hl_timer.c (erts_resume_paused_bif_timers): the re-created timer gets a new reference,
// so the reference it was started with no longer reaches it, while the message it sends still
// carries that first reference.
#[test]
fn resumed_bif_timer_is_not_reached_by_its_first_reference() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping resumed timer differential");
        return;
    };
    let beam = reference
        .compile_named("timer_resume_diff", RESUME_SOURCE, &[])
        .expect("compile resumed timer differential");
    reference
        .load("timer_resume_diff", &beam)
        .expect("load resumed timer differential");
    let expected = reference.call("timer_resume_diff", "run", &[]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load resumed timer differential");
    let actual = vm
        .eval_scheduled("timer_resume_diff", "run", &[], 2)
        .expect("run resumed timer differential")
        .term;

    similar_asserts::assert_eq!(expected, CallResult::Ok(actual), "resumed timer reference");
}

fn run_diff(function: &str) {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping {function} differential");
        return;
    };
    let beam = reference
        .compile_named("timer_exit_diff", SOURCE, &[])
        .expect("compile timer differential");
    reference
        .load("timer_exit_diff", &beam)
        .expect("load timer differential");
    let expected = reference.call("timer_exit_diff", function, &[]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load timer differential");
    let actual = vm
        .eval_scheduled("timer_exit_diff", function, &[], 2)
        .expect("run timer differential")
        .term;
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual), "{function}");
}

// erl_hl_timer.c (erts_pause_proc_timer, erts_resume_paused_proc_timer): nested suspends hold
// the receive timeout in a paused timer; the last resume sets it again with the time it had left.
#[test]
fn suspend_pauses_receive_timer() {
    run_diff("paused_receive");
}

// erl_process.c (erts_do_exit_process: ERTS_PTMR_IS_SET -> erts_cancel_proc_timer): a process
// killed while its receive timer is paused releases the paused timer.
#[test]
fn exit_releases_paused_receive_timer() {
    run_diff("exit_paused_receive");
}
