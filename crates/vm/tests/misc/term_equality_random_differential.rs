//! `=:=`, `==`, the term order, and the search for a key in a small map, against erl 29.1.1 on
//! random terms: equal terms that share no object, terms that differ in one place, and keys of
//! one shape, for which `key_position` (crates/term/src/eq.rs) looks at a few words.

use super::common;
use similar_asserts::assert_eq;

const MODULE: &str = "term_equality_random";
const SOURCE: &str = include_str!("../fixtures/term_equality_random.erl");

#[test]
fn random_terms_compare_and_are_found_as_in_erl() {
    const EXPR: &str = "[{S, term_equality_random:run(S, 2000)} || S <- [1, 2, 3]]";
    let Some((expected, beam)) = common::erl_reference(MODULE, SOURCE, EXPR) else {
        eprintln!("skipped: OTP is not installed");
        return;
    };
    assert_eq!(common::arinsal_once(MODULE, &beam, EXPR), expected);
}
