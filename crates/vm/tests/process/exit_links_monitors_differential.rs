//! An exiting process with more links and monitors than one reduction slice: the LINKS,
//! MONITORS and LT_MONITORS exit phases yield and resume (erl_process.c
//! erts_continue_exit_process), and every link, watcher and watched process is reached.

use arinsal_difftest::{CallResult, RefErl};

const SOURCE: &str = r#"
-module(exit_lm_diff).
-export([tuple_reason/0, atom_reason/0]).

tuple_reason() -> run({reason, lists:seq(1, 10)}).

atom_reason() -> run(shutdown).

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

fn compare(function: &str) {
    let Ok(reference) = RefErl::start() else {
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
    vm.load_bytes(&beam)
        .expect("load exit links/monitors differential");
    let actual = vm
        .eval_scheduled("exit_lm_diff", function, &[], 2)
        .expect("run exit links/monitors differential")
        .term;
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual), "{function}");
}

#[test]
fn exit_with_many_links_and_monitors_tuple_reason() {
    compare("tuple_reason");
}

#[test]
fn exit_with_many_links_and_monitors_atom_reason() {
    compare("atom_reason");
}
