//! Maps built by match specifications whose keys are equal or change their order when they are
//! evaluated: in results, guards and trace messages, compared with a model.

use crate::common::{load_fixture, node};
use arinsal_difftest::RefErl;
use arinsal_etf::OwnedTerm;
use arinsal_term::Term;

const MODULE: &str = "ets_map_expressions";
const CASES: i64 = 600;

fn failed(function: &str, args: &[i64]) -> OwnedTerm {
    let beam = RefErl::start()
        .expect("OTP 29 reference compiler")
        .compile_named(MODULE, include_str!("ets_map_expressions.erl"), &[])
        .unwrap();
    let mut vm = node();
    load_fixture(&mut vm, &beam).unwrap();
    let args: Vec<Term> = args.iter().map(|&n| Term::make_small(n)).collect();
    vm.eval_scheduled(MODULE, function, &args, 2).unwrap().term
}

#[test]
fn map_expressions_give_the_map_of_their_evaluated_keys() {
    let failed = failed("run", &[1, CASES]);
    assert!(failed == OwnedTerm::Nil, "{failed}");
}

/// A large map has its keys in the order of their hashes, and the hash of `{const, {a}}` is not
/// that of `{a}`. erl 29.1.1 returns a map in which `maps:find/2` does not find such keys.
#[test]
fn large_maps_of_constants_find_their_keys() {
    let failed = failed("large", &[]);
    assert!(failed == OwnedTerm::Nil, "{failed}");
}
