//! An exiting process with more links and monitors than one reduction slice: the LINKS,
//! MONITORS and LT_MONITORS exit phases yield and resume (erl_process.c
//! erts_continue_exit_process), and links and monitors still queued at exit get `noproc`
//! (erl_proc_sig_queue.c erts_proc_sig_handle_exit).

use arinsal_difftest::{CallResult, RefErl};

const SOURCE: &str = r#"
-module(exit_lm_diff).
-export([tuple_reason/0, atom_reason/0, queued_after_exit/0, rejected_pending_monitors/0]).

tuple_reason() -> run({reason, lists:seq(1, 10)}).

atom_reason() -> run(shutdown).

queued_after_exit() ->
    process_flag(trap_exit, true),
    Victim = spawn(fun() -> receive stop -> ok end end),
    true = exit(Victim, kill),
    Ref = monitor(process, Victim),
    true = link(Victim),
    Down = receive {'DOWN', Ref, process, Victim, DownReason} -> DownReason end,
    Exit = receive {'EXIT', Victim, ExitReason} -> ExitReason end,
    {Down, Exit}.

rejected_pending_monitors() ->
    First = dead_process(),
    Second = dead_process(),
    FirstRef = monitor(process, First),
    SecondRef = monitor(process, Second),
    true = exit(Second, kill),
    receive {'DOWN', FirstRef, process, First, noproc} -> ok end,
    receive {'DOWN', SecondRef, process, Second, noproc} -> ok end,
    {is_process_alive(First), process_info(Second)}.

dead_process() ->
    {Pid, Ref} = spawn_monitor(fun() -> ok end),
    receive {'DOWN', Ref, process, Pid, normal} -> Pid end.

run(Reason) ->
    N = 3000,
    Parent = self(),
    Victim = spawn(fun() ->
        receive {arm, Targets} ->
            [erlang:monitor(process, T) || T <- Targets],
            Parent ! armed,
            receive fire -> exit(Reason) end
        end
    end),
    Linkers = [spawn(fun() ->
                   process_flag(trap_exit, true),
                   link(Victim),
                   Parent ! ready,
                   receive {'EXIT', Victim, R} -> Parent ! {exit, R} end
               end) || _ <- lists:seq(1, N)],
    Watchers = [spawn(fun() ->
                    M = erlang:monitor(process, Victim),
                    Parent ! ready,
                    receive {'DOWN', M, process, Victim, R} -> Parent ! {down, R} end
                end) || _ <- lists:seq(1, N)],
    [receive ready -> ok end || _ <- Linkers ++ Watchers],
    Targets = [spawn(fun() -> receive stop -> ok end end) || _ <- lists:seq(1, N)],
    Victim ! {arm, Targets},
    receive armed -> ok end,
    Armed = lists:all(fun(T) -> process_info(T, monitored_by) =:= {monitored_by, [Victim]} end,
                      Targets),
    Victim ! fire,
    Exits = [receive {exit, R} -> R end || _ <- Linkers],
    Downs = [receive {down, R} -> R end || _ <- Watchers],
    Cleared = cleared(Targets, 500),
    [T ! stop || T <- Targets],
    {Armed, lists:all(fun(R) -> R =:= Reason end, Exits),
     lists:all(fun(R) -> R =:= Reason end, Downs), Cleared}.

cleared(_, 0) -> timeout;
cleared(Targets, Tries) ->
    case lists:all(fun(T) -> process_info(T, monitored_by) =:= {monitored_by, []} end, Targets) of
        true -> true;
        false -> receive after 10 -> cleared(Targets, Tries - 1) end
    end.
"#;

fn compare(function: &str, erl_args: &[&str], schedulers: usize) {
    let Ok(reference) = RefErl::start_with_erl_args(erl_args) else {
        eprintln!("erl unavailable; skipping exit links/monitors differential");
        return;
    };
    let beam = reference
        .compile_named("exit_lm_diff", SOURCE, &[])
        .expect("compile exit links/monitors differential");
    reference
        .load("exit_lm_diff", &beam)
        .expect("load exit links/monitors differential");
    let expected = reference.call("exit_lm_diff", function, &[]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load exit links/monitors differential");
    let actual = vm
        .eval_scheduled("exit_lm_diff", function, &[], schedulers)
        .expect("run exit links/monitors differential")
        .term;
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual), "{function}");
}

#[test]
fn exit_with_many_links_and_monitors_tuple_reason() {
    compare("tuple_reason", &[], 2);
}

#[test]
fn exit_with_many_links_and_monitors_atom_reason() {
    compare("atom_reason", &[], 2);
}

#[test]
fn exit_handles_queued_monitor_and_link_with_noproc() {
    compare("queued_after_exit", &["+S", "1"], 1);
}

#[test]
fn rejected_pending_monitors_match_otp() {
    compare("rejected_pending_monitors", &["+S", "1"], 1);
}
