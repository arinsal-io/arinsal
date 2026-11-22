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
