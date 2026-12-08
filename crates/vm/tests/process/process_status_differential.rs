//! The status of another process (erl_process.c, erts_process_state2status and
//! erts_process_status) in states that hold still long enough to observe, through both
//! `process_info/2` and `{process_status, Pid}`.

use arinsal_difftest::{CallResult, RefErl};

const SOURCE: &str = r#"
-module(vm_process_status).
-export([run/0]).

run() ->
    erts_debug:set_internal_state(available_internal_state, true),
    Waiting = spawn(fun() -> receive stop -> ok end end),
    Suspended = spawn(fun() -> receive stop -> ok end end),
    DirtyCpu = spawn(fun() -> erts_debug:dirty_cpu(wait, 1000) end),
    DirtyIo = spawn(fun() -> erts_debug:dirty_io(wait, 1000) end),
    Spinning = spawn(fun spin/0),
    {Dead, Down} = spawn_monitor(fun() -> ok end),
    receive {'DOWN', Down, process, Dead, normal} -> ok end,
    true = erlang:suspend_process(Suspended),
    await(fun() -> status(Waiting) =:= {waiting, waiting} end),
    await(fun() -> erts_internal:is_process_executing_dirty(DirtyCpu) end),
    await(fun() -> erts_internal:is_process_executing_dirty(DirtyIo) end),
    Dirty = {status(DirtyCpu), status(DirtyIo)},
    %% A spinning process is running most of the time and runnable between its slices.
    await(fun() -> internal(Spinning) =:= running end),
    Result = [{waiting, status(Waiting)},
              {suspended, status(Suspended)},
              {dirty, Dirty},
              {self, status(self())},
              {dead, internal(Dead)}],
    true = erlang:resume_process(Suspended),
    [exit(P, kill) || P <- [Waiting, Suspended, DirtyCpu, DirtyIo, Spinning]],
    Result.

status(P) ->
    {status, Status} = process_info(P, status),
    {internal(P), Status}.

internal(P) -> erts_debug:get_internal_state({process_status, P}).

spin() -> spin().

%% Bounded by the test harness's call deadline.
await(Condition) ->
    case Condition() of
        true -> ok;
        false -> erlang:yield(), await(Condition)
    end.
"#;

#[test]
fn process_status_matches_otp() {
    matches_otp("vm_process_status", SOURCE);
}

/// Compare `Module:run()` on four schedulers with the reference.
fn matches_otp(module: &str, source: &str) {
    let reference = RefErl::start().expect("OTP 29.1.1");
    let beam = reference
        .compile_named(module, source, &[])
        .expect("compile differential");
    reference
        .load(module, &beam)
        .expect("load reference module");
    let expected = reference.call(module, "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load VM module");
    let actual = vm
        .eval_scheduled(module, "run", &[], 4)
        .expect("run on Arinsal");
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

/// `esdp->free_process`: an exited process is `free` from the end of its exit until its
/// schedule-out. delete_process runs inside that window, so a target that owns many magic
/// references holds it open for milliseconds.
const FREE_SOURCE: &str = r#"
-module(vm_process_status_free).
-export([run/0]).

run() ->
    erts_debug:set_internal_state(available_internal_state, true),
    Self = self(),
    %% Poller and target on their own schedulers, so the poller runs while the target exits.
    process_flag(scheduler, 1),
    Target = spawn_opt(fun() ->
                               Refs = [atomics:new(1, []) || _ <- lists:seq(1, 300000)],
                               Self ! {ready, self()},
                               receive go -> ok end,
                               keep(Refs)
                       end, [{scheduler, 2}]),
    receive {ready, Target} -> ok end,
    Target ! go,
    ok = await(Target, free),
    ok = await(Target, undefined),
    {free, undefined, process_info(Target, status), is_process_alive(Target)}.

keep(Refs) -> length(Refs).

await(P, Status) -> await(P, Status, erlang:monotonic_time(millisecond) + 20000).

await(P, Status, Deadline) ->
    case erts_debug:get_internal_state({process_status, P}) of
        Status ->
            ok;
        Other ->
            case erlang:monotonic_time(millisecond) < Deadline of
                true -> await(P, Status, Deadline);
                false -> {never, Status, last_seen, Other}
            end
    end.
"#;

#[test]
fn exited_process_is_free_until_scheduled_out() {
    matches_otp("vm_process_status_free", FREE_SOURCE);
}
