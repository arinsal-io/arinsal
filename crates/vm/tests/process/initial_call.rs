//! `process_info(Pid, initial_call)` reports the spawn MFA, not the current function.

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;

const SOURCE: &str = r#"
-module(initial_call_diff).
-export([initial/0, unstarted/0, idle/0]).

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
    vm.load_bytes(&beam).expect("load VM fixture");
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
    arinsal_vm::Vm::request_eval_plus_s(1);
    let (expected, actual) = run(&reference, "unstarted");
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual));
}
