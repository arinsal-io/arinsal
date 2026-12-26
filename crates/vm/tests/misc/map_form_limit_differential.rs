//! A map has the form of erl 29.1.1 for its size, whatever made it, and maps made in different
//! ways are ordered as there: `erts_cmp_compound` (crates/term/src/cmp/stack.rs) takes two maps of
//! one size to be of one form.

use super::common;
use similar_asserts::assert_eq;

const MODULE: &str = "map_form_limit";
const SOURCE: &str = include_str!("../fixtures/map_form_limit.erl");

#[test]
fn maps_around_the_limit_of_a_small_map_have_the_form_and_order_of_erl() {
    const EXPR: &str = "map_form_limit:run()";
    let Some((expected, beam)) = common::erl_reference(MODULE, SOURCE, EXPR) else {
        eprintln!("skipped: OTP is not installed");
        return;
    };
    assert_eq!(common::arinsal_once(MODULE, &beam, EXPR), expected);
}
