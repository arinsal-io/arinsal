mod support;

use arinsal_difftest::RefErl;
use arinsal_etf::OwnedTerm as O;
use similar_asserts::assert_eq;
use support::{call, equivalent};

#[test]
fn os_getenv_bif_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping os BIF differential test");
        return;
    };
    let expected = reference.call("os", "getenv", &[O::charlist("HOME")]);
    let actual = call("os", "getenv", &[O::charlist("HOME")]);
    assert!(
        equivalent(&actual, &expected),
        "os:getenv: {actual:?} != {expected:?}"
    );
    assert_eq!(actual, expected, "os:getenv");
    let invalid = [O::Int(2)];
    let expected = reference.call("os", "getenv", &invalid);
    let actual = call("os", "getenv", &invalid);
    assert!(equivalent(&actual, &expected), "os:getenv error class");
}
