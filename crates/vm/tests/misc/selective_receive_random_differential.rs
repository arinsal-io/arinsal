//! Selective receive against erl 29.1.1: random scripts of sends, priority messages, receives by
//! value, with a reference, with `after 0` and inside of one another, over queues of many
//! messages, some of which arrive meanwhile. What each took and what was left must be the same,
//! and for a traced process also the trace.

use super::common;
use similar_asserts::assert_eq;

const MODULE: &str = "selective_receive_random";
const SOURCE: &str = include_str!("../fixtures/selective_receive_random.erl");

#[test]
fn random_receives_take_the_messages_that_erl_takes() {
    const EXPR: &str = "{[selective_receive_random:run(S, 400) || S <- lists:seq(1, 12)], \
         [selective_receive_random:traced(S, 200) || S <- lists:seq(1, 4)]}";
    let Some((expected, beam)) = common::erl_reference(MODULE, SOURCE, EXPR) else {
        eprintln!("skipped: OTP is not installed");
        return;
    };
    assert_eq!(common::arinsal_once(MODULE, &beam, EXPR), expected);
}
