use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;

const SOURCE: &str = r#"
-module(timer_exit_diff).
-export([run/0]).

run() ->
    Pid = spawn(fun() -> receive stop -> ok end end),
    Timers = [erlang:send_after(60000, Pid, late) || _ <- lists:seq(1, 100)],
    Monitor = erlang:monitor(process, Pid),
    exit(Pid, kill),
    Down = receive {'DOWN', Monitor, process, Pid, killed} -> ok after 5000 -> timeout end,
    Canceled = lists:all(fun(Timer) -> erlang:read_timer(Timer) =:= false end, Timers),
    {Down, Canceled}.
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
    vm.load_bytes(&beam)
        .expect("load process-exit timer differential");
    let actual = vm
        .eval_scheduled("timer_exit_diff", "run", &[], 2)
        .expect("run process-exit timer differential")
        .term;

    let result = OwnedTerm::Tuple(vec![OwnedTerm::atom("ok"), OwnedTerm::atom("true")]);
    similar_asserts::assert_eq!(expected, CallResult::Ok(result.clone()));
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual), "process exit timers");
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
    vm.load_bytes(&beam)
        .expect("load resumed timer differential");
    let actual = vm
        .eval_scheduled("timer_resume_diff", "run", &[], 2)
        .expect("run resumed timer differential")
        .term;

    similar_asserts::assert_eq!(expected, CallResult::Ok(actual), "resumed timer reference");
}
