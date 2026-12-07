//! `process_info(Pid, initial_call)` reports the spawn MFA, not the current function.

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;

const SOURCE: &str = r#"
-module(initial_call_diff).
-export([initial/0, unstarted/0, idle/0, proxy/0, proxy_child/1]).

idle() -> wait(), ok.

wait() -> receive stop -> ok end.

    initial() ->
    P1 = spawn(initial_call_diff, idle, []),
    P2 = spawn(initial_call_diff, idle, []),
    receive after 100 -> ok end,
    R = {process_info(P1, initial_call), process_info(P2, initial_call),
         process_info(P1, current_function)},
    exit(P1, kill),
    exit(P2, kill),
    R.

unstarted() ->
    P1 = spawn(initial_call_diff, idle, []),
    P2 = spawn(fun idle/0),
    R = {process_info(P1, [initial_call, current_function]),
         process_info(P2, [initial_call, current_function])},
    exit(P1, kill),
    exit(P2, kill),
    R.

proxy() ->
    process_flag(priority, max),
    P = spawn_opt(initial_call_diff, proxy_child, [self()], [{priority, low}]),
    Ref = make_ref(),
    ok = erts_internal:request_system_task(P, high, {garbage_collect, Ref, major}),
    receive {garbage_collect, Ref, true} -> ok after 3000 -> error(gc_timeout) end,
    receive {P, Initial} -> Initial after 3000 -> error(child_timeout) end.

proxy_child(Parent) ->
    Parent ! {self(), process_info(self(), initial_call)}.

"#;

fn run(reference: &RefErl, function: &str) -> (CallResult, OwnedTerm) {
    let beam = reference
        .compile_named("initial_call_diff", SOURCE, &[])
        .expect("compile fixture");
    reference
        .load("initial_call_diff", &beam)
        .expect("load reference");
    let expected = reference.call("initial_call_diff", function, &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load VM fixture");
    let actual = vm
        .eval_scheduled("initial_call_diff", function, &[], 1)
        .unwrap_or_else(|error| panic!("{function}: {error}"));
    (expected, actual.term)
}

#[test]
fn initial_call_is_the_spawn_mfa() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping initial_call test");
        return;
    };
    let (expected, actual) = run(&reference, "initial");
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual));
}

#[test]
fn unstarted_process_info_uses_initial_code_mfa() {
    let Ok(reference) = RefErl::start_with_erl_args(&["+S", "1:1"]) else {
        eprintln!("erl unavailable; skipping initial_call test");
        return;
    };
    crate::common::Vm::request_eval_plus_s(1);
    let (expected, actual) = run(&reference, "unstarted");
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual));
}

#[test]
fn run_queue_proxy_preserves_the_real_process_initial_mfa() {
    let reference =
        RefErl::start_with_erl_args(&["+S", "1:1"]).expect("OTP 29.1.1 is required for this test");
    crate::common::Vm::request_eval_plus_s(1);
    let (expected, actual) = run(&reference, "proxy");
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual));
}
