//! Calls whose module and function are known only at run time, against OTP 29.1.1: exports a
//! thread remembers, more exports than it remembers, and exports whose code or trace pattern
//! changes between two calls (docs/runtime/dynamic-apply.md).

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::{VecHeap, from_owned};

const TARGET_V1: &str = "
-module(dynamic_apply_target).
-export([value/0, value/1]).
value() -> one.
value(X) -> {one, X}.
";

const TARGET_V2: &str = "
-module(dynamic_apply_target).
-export([value/0, value/1, only_two/0]).
value() -> two.
value(X) -> {two, X}.
only_two() -> yes.
";

fn compare(case: &str) {
    let reference = RefErl::start().expect("start OTP reference");
    let literal = |source: &str| {
        let beam = reference
            .compile_named("dynamic_apply_target", source, &[])
            .expect("compile the target");
        let body: Vec<_> = beam.iter().map(u8::to_string).collect();
        format!("<<{}>>", body.join(","))
    };
    let source = include_str!("dynamic_apply_differential.erl")
        .replace("?V1", &literal(TARGET_V1))
        .replace("?V2", &literal(TARGET_V2));
    let beam = reference
        .compile_named("dynamic_apply", &source, &[])
        .expect("compile the fixture");
    reference
        .load("dynamic_apply", &beam)
        .expect("load the fixture");
    let args = [OwnedTerm::atom(case)];
    let expected = reference.call("dynamic_apply", "run", &args);
    assert!(matches!(expected, CallResult::Ok(_)), "OTP: {expected:?}");
    let mut vm = crate::common::node();
    let mut heap = VecHeap::new();
    let arg = from_owned(&args[0], &mut heap).expect("case name");
    crate::common::load_fresh(&mut vm, &beam);
    let actual = vm
        .eval_scheduled("dynamic_apply", "run", &[arg], 4)
        .expect("run the fixture");
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

macro_rules! cases {
    ($($test:ident => $case:literal,)*) => {$(
        #[test]
        fn $test() {
            compare($case);
        }
    )*};
}

cases! {
    applies_of_more_exports_than_a_thread_remembers => "many",
    applied_exports_follow_load_delete_and_purge => "reload",
    applied_exports_follow_call_trace_patterns => "traced",
    applied_error_bifs_keep_their_stacktrace => "exceptions",
    applies_of_bad_terms_match_erts => "bad_terms",
}
