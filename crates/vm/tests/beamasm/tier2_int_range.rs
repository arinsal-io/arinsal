//! Beyond erts: relational tests the loader fuses (`is_ge_lt`, `is_ge_ge`, `is_in_range`,
//! `is_int_in_range`, `is_int_ge`) and `rem` on operands of a known integer range, inside
//! installed regions of loops (`fixtures/tier2/tier2_int_range.erl`).
//!
//! Compares values, exceptions with stack traces and reductions (fewer allowed) against erl
//! 29.1.1 for values on both sides of every bound and of every other type. A region that reads
//! `is_ge_lt`'s second test with its operands swapped, or gives `N rem K` the range of a
//! positive `N` (which has no zero), answers differently from erl here.

const LOOPS: &str = include_str!("../fixtures/tier2/tier2_int_range.erl");
const DRIVER: &str = include_str!("../fixtures/tier2/tier2_int_range_run.erl");
const CALL: &str = include_str!("../fixtures/tier2/tier2_call.erl");

/// Fused relational tests and `rem` on ranged integers in installed regions equal erl on
/// values, exceptions and reductions.
#[test]
fn tier2_int_range_fused_tests_and_rem_matches_erl() {
    crate::tier2_erl::Tier2Diff {
        sources: &[
            ("tier2_int_range", LOOPS),
            ("tier2_int_range_run", DRIVER),
            ("tier2_call", CALL),
        ],
        flags: &[],
        hot: "[tier2_int_range]",
        expr: "tier2_int_range_run:run()",
    }
    .assert_matches_erl(&[
        "tier2_int_range:ge_lt/2",
        "tier2_int_range:ge_ge/2",
        "tier2_int_range:in_range/2",
        "tier2_int_range:int_in_range/2",
        "tier2_int_range:int_ge/2",
        "tier2_int_range:lt_ge/2",
        "tier2_int_range:count_ge_lt/2",
        "tier2_int_range:count_in_range/2",
        "tier2_int_range:even/2",
        "tier2_int_range:rem3/2",
        "tier2_int_range:rem_neg/2",
        "tier2_int_range:rem_var/2",
        "tier2_int_range:rem_small_dividend/2",
        "tier2_int_range:count_even/2",
    ]);
}
