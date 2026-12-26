//! Random match specifications: each case runs one program over a table, a list or the arguments
//! of a traced call and gives what erl 29.1.1 gives.

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::Term;

const MODULE: &str = "ets_random_specs";
const CASES: i64 = 3_000;
const STEP: i64 = 250;

fn cases(result: &CallResult) -> &[OwnedTerm] {
    match result {
        CallResult::Ok(OwnedTerm::List { elems, .. }) => elems,
        other => panic!("not a list of cases: {other:?}"),
    }
}

#[test]
fn random_match_specs_give_the_results_of_otp_29() {
    let reference = RefErl::start().expect("OTP 29 reference runtime");
    let beam = reference
        .compile_named(MODULE, include_str!("ets_random_specs.erl"), &[])
        .unwrap();
    reference.load(MODULE, &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    for from in (1..=CASES).step_by(STEP as usize) {
        let range = [from, from + STEP - 1];
        let expected = reference.call(MODULE, "run", &range.map(OwnedTerm::Int));
        let actual = vm
            .eval_scheduled(MODULE, "run", &range.map(Term::make_small), 2)
            .unwrap();
        let actual = CallResult::Ok(actual.term);
        let (expected, actual) = (cases(&expected), cases(&actual));
        assert_eq!(expected.len(), actual.len());
        for (expected, actual) in expected.iter().zip(actual) {
            // The first element of a case is its seed.
            assert!(expected == actual, "erl: {expected}\nArinsal: {actual}");
        }
    }
}
