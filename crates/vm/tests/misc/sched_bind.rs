use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::{EncodeOptions, decode, encode};
use similar_asserts::assert_eq;

#[test]
fn scheduler_binding_and_errors_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping scheduler-binding differential test");
        return;
    };
    let source = r#"
-module(sched_bind_probe).
-export([run/0]).

caught(Fun) ->
    try {ok, Fun()}
    catch Class:Reason -> {Class, Reason}
    end.

spin(0, Acc) -> Acc;
spin(N, Acc) -> spin(N - 1, Acc + 1).

observe() ->
    Before = erlang:system_info(scheduler_id),
    _ = spin(20000, 0),
    receive after 0 -> ok end,
    After = erlang:system_info(scheduler_id),
    {Before, After}.

run() ->
    Count = erlang:system_info(schedulers),
    Parent = self(),
    Targets = lists:seq(1, min(2, Count)),
    [spawn_opt(fun() -> Parent ! {bound, N, observe()} end,
               [{scheduler, N}]) || N <- Targets],
    Bound = lists:sort([receive {bound, N, Seen} -> {N, Seen}
                        after 5000 -> timeout end || _ <- Targets]),
    Previous1 = process_flag(scheduler, 1),
    First = observe(),
    Previous2 = process_flag(scheduler, 2),
    Second = observe(),
    Previous0 = process_flag(scheduler, 0),
    {Bound, {Previous1, First, Previous2, Second, Previous0},
     caught(fun() -> is_pid(spawn_opt(fun() -> ok end, [{scheduler, 0}])) end),
     caught(fun() -> spawn_opt(fun() -> ok end, [{scheduler, Count + 1}]) end),
     caught(fun() -> spawn_opt(fun() -> ok end, [{scheduler, -1}]) end),
     caught(fun() -> spawn_opt(fun() -> ok end, [{scheduler, 1.0}]) end),
     caught(fun() -> process_flag(scheduler, Count + 1) end),
     caught(fun() -> process_flag(scheduler, -1) end),
     caught(fun() -> process_flag(scheduler, 1.0) end),
     caught(fun() -> process_info(self(), scheduler) end)}.
"#;
    let beam = reference
        .compile_named("sched_bind_probe", source, &[])
        .expect("compile scheduler binding probe");
    reference.load("sched_bind_probe", &beam).unwrap();
    let expected = reference.call("sched_bind_probe", "run", &[]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("sched_bind_probe", "run", &[], 2)
        .unwrap_or_else(|error| panic!("scheduler binding VM error: {error:?}"));
    let canonical = decode(&encode(&actual.term, EncodeOptions::default())).unwrap();
    similar_asserts::assert_eq!(expected, CallResult::Ok(canonical));
}

/// A process bound to a scheduler that goes offline stays on that scheduler's run queue
/// (erl_process.c evacuate_run_queue: "Bound processes get stuck here") and runs there once
/// the scheduler is back online.
#[test]
fn bound_process_stays_on_offline_scheduler_like_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping stuck-bound-process differential test");
        return;
    };
    let source = r#"
-module(sched_bind_stuck_probe).
-export([run/0]).

run() ->
    Self = self(),
    Online = erlang:system_info(schedulers_online),
    P = spawn_opt(fun() ->
                          receive go -> Self ! {ran, erlang:system_info(scheduler_id)} end
                  end, [{scheduler, 2}]),
    receive after 50 -> ok end,
    _ = erlang:system_flag(schedulers_online, 1),
    P ! go,
    Offline = receive {ran, S1} -> {ran, S1} after 300 -> stuck end,
    _ = erlang:system_flag(schedulers_online, Online),
    Back = receive {ran, S2} -> {ran, S2} after 5000 -> lost end,
    {Offline, Back}.
"#;
    let beam = reference
        .compile_named("sched_bind_stuck_probe", source, &[])
        .expect("compile stuck bound process probe");
    reference.load("sched_bind_stuck_probe", &beam).unwrap();
    let expected = reference.call("sched_bind_stuck_probe", "run", &[]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("sched_bind_stuck_probe", "run", &[], 2)
        .unwrap_or_else(|error| panic!("stuck bound process VM error: {error:?}"));
    let canonical = decode(&encode(&actual.term, EncodeOptions::default())).unwrap();
    similar_asserts::assert_eq!(expected, CallResult::Ok(canonical));
}

/// A bound caller of `system_flag(schedulers_online, _)` returns on its own scheduler.
// Port of erts/emulator/beam/erl_process.c (erts_set_schedulers_online, suspend_scheduler), OTP-29.1.1.
#[test]
fn schedulers_online_waits_for_bound_caller_to_resume() {
    let flags = ["+S", "4:4", "+SDcpu", "2:2", "+SDio", "1"];
    let reference = RefErl::start_with_erl_args(&flags).expect("start OTP 29.1.1");
    let source = r#"
-module(sched_online_handoff_probe).
-export([run/0]).

run() ->
    Parent = self(),
    spawn_opt(fun() ->
        Parent ! {started, erlang:system_info(scheduler_id)},
        Old = erlang:system_flag(schedulers_online, 1),
        Parent ! {done, Old, erlang:system_info(scheduler_id)}
    end, [{scheduler, 4}]),
    Started = receive {started, Id} -> Id end,
    Early = receive {done, A, B} -> {A, B} after 250 -> waited end,
    Previous = erlang:system_flag(schedulers_online, 4),
    Back = case Early of
        waited -> receive {done, C, D} -> {C, D} after 5000 -> timed_out end;
        _ -> already_returned
    end,
    {Started, Early, Previous, Back}.
"#;
    let module = "sched_online_handoff_probe";
    let beam = reference.compile_named(module, source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let expected = reference.call(module, "run", &[]);
    assert_eq!(
        expected,
        CallResult::Ok(arinsal_etf::OwnedTerm::Tuple(vec![
            arinsal_etf::OwnedTerm::Int(4),
            arinsal_etf::OwnedTerm::atom("waited"),
            arinsal_etf::OwnedTerm::Int(1),
            arinsal_etf::OwnedTerm::Tuple(vec![
                arinsal_etf::OwnedTerm::Int(4),
                arinsal_etf::OwnedTerm::Int(4),
            ]),
        ]))
    );
    let actual = crate::common::peer_eval(&flags, &[&beam], "sched_online_handoff_probe:run()");
    assert_eq!(expected, CallResult::Ok(actual));
}
