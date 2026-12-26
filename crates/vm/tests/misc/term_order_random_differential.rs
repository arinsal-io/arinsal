//! The term order against erl 29.1.1 on random terms: small maps with numbers, atoms and other
//! terms as keys, large maps, and terms that differ after equal parts of many kinds
//! (crates/term/src/cmp.rs).

use super::common;
use similar_asserts::assert_eq;

const MODULE: &str = "term_order_random";
const SOURCE: &str = include_str!("../fixtures/term_order_random.erl");

#[test]
fn random_terms_are_in_the_order_of_erl() {
    const EXPR: &str = "[{S, term_order_random:run(S, 2000)} || S <- [1, 2, 3]]";
    let Some((expected, beam)) = common::erl_reference(MODULE, SOURCE, EXPR) else {
        eprintln!("skipped: OTP is not installed");
        return;
    };
    assert_eq!(common::arinsal_once(MODULE, &beam, EXPR), expected);
}
