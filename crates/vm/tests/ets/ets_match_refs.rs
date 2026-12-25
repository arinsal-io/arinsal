//! References in match patterns: `matchEqRef` compares them with `EQ`, so a magic reference (a table
//! id, an atomics array, a compiled pattern) matches every copy of itself, as in erl 29.1.1.

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use similar_asserts::assert_eq;

const MODULE: &str = "ets_match_refs";

fn module(reference: &RefErl) -> Vec<u8> {
    let beam = reference
        .compile_named(MODULE, include_str!("ets_match_refs.erl"), &[])
        .unwrap();
    reference.load(MODULE, &beam).unwrap();
    beam
}

fn run(function: &str, beam: &[u8]) -> CallResult {
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, beam).unwrap();
    let actual = vm
        .eval_scheduled(MODULE, function, &[], 2)
        .unwrap_or_else(|error| panic!("{function}: {error}"));
    CallResult::Ok(actual.term)
}

#[test]
fn ets_patterns_match_references_as_otp_29() {
    let reference = RefErl::start().expect("OTP 29 reference runtime");
    let beam = module(&reference);
    let expected = reference.call(MODULE, "calls", &[]);
    assert_eq!(expected, run("calls", &beam));
}

#[test]
fn compiled_match_specs_match_references_as_otp_29() {
    let reference = RefErl::start().expect("OTP 29 reference runtime");
    let beam = module(&reference);
    let expected = reference.call(MODULE, "compiled", &[]);
    assert_eq!(expected, run("compiled", &beam));
}

/// Not compared with `erl`: erts keeps no reference to the binary of a magic reference in a
/// compiled pattern, and there the pattern matches whatever takes the freed memory.
#[test]
fn compiled_match_spec_keeps_the_reference_it_names() {
    let reference = RefErl::start().expect("OTP 29 reference runtime");
    let beam = module(&reference);
    assert_eq!(CallResult::Ok(OwnedTerm::Nil), run("stale", &beam));
}
