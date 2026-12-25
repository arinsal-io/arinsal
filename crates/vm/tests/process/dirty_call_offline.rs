//! A dirty CPU call made while dirty CPU schedulers go offline runs. In `erl` 29.1.1 it may wait
//! for the next dirty call: its wake-up went to a scheduler that was just being suspended
//! (erl_process.c, wake_dirty_scheduler and suspend_scheduler), so there is no reference to
//! compare with.

const MODULE: &str = "dirty_call_offline";

const SOURCE: &str = r#"-module(dirty_call_offline).
-export([run/1]).

run(0) -> true;
run(N) ->
    erlang:system_flag(schedulers_online, erlang:system_info(schedulers)),
    receive after 1 -> ok end,
    {P, M} = spawn_monitor(fun() -> erts_debug:dirty_cpu(wait, 0) end),
    erlang:system_flag(schedulers_online, 1),
    receive
        {'DOWN', M, process, P, normal} -> run(N - 1)
    after 20000 -> {stuck, N, process_info(P, status)}
    end.
"#;

#[test]
fn a_dirty_call_made_while_schedulers_go_offline_runs() {
    let beam = crate::common::erl_beam(MODULE, SOURCE).expect("erlc");
    let result = crate::common::arinsal_once(MODULE, &beam, "dirty_call_offline:run(500)");
    assert_eq!(result, arinsal_etf::OwnedTerm::Atom("true".into()));
}
