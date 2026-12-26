//! `=:=` against erl 29.1.1 on pairs of terms whose answer is known when they are made: a copy
//! that shares no object, or one that is changed in one place. Everything that uses the relation
//! is asked: comparisons, patterns, small and large maps, tables, lists, `receive`. The kinds
//! include funs of two builds of one module, and pids, ports and references of other nodes.

use super::common;
use similar_asserts::assert_eq;

const MODULE: &str = "term_identity_random";
const SOURCE: &str = include_str!("../fixtures/term_identity_random.erl");

fn same_as_erl(expr: &str) {
    let Some((expected, beam)) = common::erl_reference(MODULE, SOURCE, expr) else {
        eprintln!("skipped: OTP is not installed");
        return;
    };
    assert_eq!(common::arinsal_once(MODULE, &beam, expr), expected);
}

#[test]
fn a_term_is_identical_to_its_copy_and_to_no_changed_one() {
    same_as_erl("[term_identity_random:run(S, 1500) || S <- [1, 2, 3]]");
}

#[test]
fn deep_terms_empty_maps_and_short_references_are_identical_as_in_erl() {
    same_as_erl("term_identity_random:fixed()");
}
