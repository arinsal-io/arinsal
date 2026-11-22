//! Modified timing results across all OTP profiles and successful spawn-family trap paths.
// Port of erts/emulator/beam/erl_init.c (modified timing table), bif.c (spawn-family traps),
// erl_process.c (erts_schedule context_reds), and erlang.erl (delay_trap/2), OTP-29.1.1.

use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;

const MODULE: &str = "modified_timing_differential";
const SOURCE: &str = r#"
-module(modified_timing_differential).
-export([run/0]).
run() ->
    Parent = self(),
    Level = erlang:system_info(modified_timing_level),
    Pid1 = spawn(erlang, send, [Parent, spawned]),
    Spawn = receive spawned -> is_pid(Pid1) after 2000 -> false end,
    Pid2 = spawn_link(erlang, send, [Parent, spawn_linked]),
    SpawnLink = receive spawn_linked -> is_pid(Pid2) after 2000 -> false end,
    {Pid3, Mon3} = spawn_opt(erlang, send, [Parent, spawn_opted], [monitor]),
    SpawnOpt = receive spawn_opted -> is_pid(Pid3) after 2000 -> false end,
    Down3 = receive {'DOWN', Mon3, process, Pid3, normal} -> true
            after 2000 -> false end,
    {Pid4, Mon4} = spawn_monitor(erlang, send, [Parent, spawn_monitored]),
    SpawnMonitor = receive spawn_monitored -> is_pid(Pid4) after 2000 -> false end,
    Down4 = receive {'DOWN', Mon4, process, Pid4, normal} -> true
            after 2000 -> false end,
    LinkedPid = spawn(fun() -> receive stop -> ok end end),
    Link = link(LinkedPid),
    Unlink = unlink(LinkedPid),
    LinkedPid ! stop,
    MonitoredPid = spawn(fun() -> receive stop -> Parent ! monitored_stop end end),
    Mon5 = monitor(process, MonitoredPid),
    MonitoredPid ! stop,
    MonitorMessage = receive monitored_stop -> true after 2000 -> false end,
    Down5 = receive {'DOWN', Mon5, process, MonitoredPid, normal} -> true
            after 2000 -> false end,
    Req = erlang:spawn_request(erlang, send, [Parent, spawn_requested]),
    SpawnRequest = receive {spawn_reply, Req, ok, ReqPid} -> is_pid(ReqPid)
                   after 2000 -> false end,
    {Level, Spawn, SpawnLink, SpawnOpt, Down3, SpawnMonitor, Down4,
     Link, Unlink, MonitorMessage, Down5, is_reference(Req), SpawnRequest}.
"#;

#[test]
fn modified_timing_levels_match_erts() {
    let mut beam = None;
    for level in 0..10 {
        let level = level.to_string();
        let flags = ["+T", level.as_str(), "+S", "1:1"];
        let reference = RefErl::start_with_erl_args(&flags).expect("OTP 29.1.1 reference erl");
        let module_beam = beam.get_or_insert_with(|| {
            reference
                .compile_named(MODULE, SOURCE, &[])
                .expect("compile test module")
        });
        reference
            .load(MODULE, module_beam)
            .expect("load test module");
        let expected = reference.call(MODULE, "run", &[]);
        let actual =
            crate::common::peer_eval(&flags, &[module_beam], "modified_timing_differential:run()");
        assert_eq!(
            expected,
            CallResult::Ok(actual),
            "modified timing level {level}"
        );
    }
}
