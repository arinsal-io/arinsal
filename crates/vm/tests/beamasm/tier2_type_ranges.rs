//! Beyond erts: nothing in the `Type` chunk is a fact for a region.
//!
//! The compiler of OTP 29.1.1 writes wrong ranges: `beam_bounds:bounds('bor', {-17,-15}, {16,16})`
//! is `{'-inf',-15}`, but `-17 bor 16` is -1. Wrong types follow from them. erl tests such a value
//! at run time and answers right; a region that takes the entry for a fact leaves the test out.

const CALL: &str = include_str!("../fixtures/tier2/tier2_call.erl");
const LOOPS: &str = include_str!("../fixtures/tier2/tier2_type_ranges.erl");
const DRIVER: &str = include_str!("../fixtures/tier2/tier2_type_ranges_run.erl");
const CALLER_RANGES: &str = include_str!("../fixtures/tier2/tier2_caller_ranges.erl");
const RANGED_LOOPS: &str = include_str!("../fixtures/tier2/tier2_ranged_loops.erl");
const CLAIMS: &str = include_str!("../fixtures/tier2/tier2_type_claims.erl");
const CLAIMS_DRIVER: &str = include_str!("../fixtures/tier2/tier2_type_claims_run.erl");
const CLAIMED_ANSWERS: &str = include_str!("../fixtures/tier2/tier2_claimed_answers.erl");
const CLAIMED_TERMS: &str = include_str!("../fixtures/tier2/tier2_claimed_terms.erl");
const SHARED_TYPES: &str = include_str!("../fixtures/tier2/tier2_shared_types.erl");
const FALSE_TYPES: &str = include_str!("../fixtures/tier2/tier2_false_types.erl");
const FALSE_TYPES_DRIVER: &str = include_str!("../fixtures/tier2/tier2_false_types_run.erl");
const FALSE_RANGES: &str = include_str!("../fixtures/tier2/tier2_false_ranges.erl");
const FALSE_DRIVER: &str = include_str!("../fixtures/tier2/tier2_false_ranges_run.erl");

fn wrong_ranges<'a>(hot: &'a str, expr: &'a str) -> crate::tier2_erl::Tier2Diff<'a> {
    crate::tier2_erl::Tier2Diff {
        sources: &[
            ("tier2_type_ranges", LOOPS),
            ("tier2_type_ranges_run", DRIVER),
            ("tier2_call", CALL),
        ],
        flags: &[],
        hot,
        expr,
    }
}

/// Values of a wrong range in comparisons, switches, loop arguments, joins, tuples, maps and
/// arithmetic, in installed regions: results, exceptions and reductions equal erl.
#[test]
fn tier2_values_outside_their_type_chunk_range_match_erl() {
    wrong_ranges("[tier2_type_ranges]", "tier2_type_ranges_run:run()").assert_matches_erl(&[
        "tier2_type_ranges:eq/3",
        "tier2_type_ranges:gt/2",
        "tier2_type_ranges:switch/2",
        "tier2_type_ranges:argument/3",
        "tier2_type_ranges:phi/2",
        "tier2_type_ranges:tuple/3",
        "tier2_type_ranges:derived/2",
        "tier2_type_ranges:bits/2",
        "tier2_type_ranges:clip/2",
        "tier2_type_ranges:swapped/2",
        "tier2_type_ranges:count/2",
    ]);
}

/// The same calls give the same before a function has a region and with it.
#[test]
fn tier2_install_changes_no_result_of_a_wrong_range() {
    wrong_ranges("[]", "tier2_type_ranges_run:before_and_after()").assert_matches_erl(&[]);
}

/// An integer that the file calls a tuple or a list in comparisons, and one below zero that it
/// calls positive in what the baseline computes by the sign: a region gives erl's result also
/// where the baseline goes on with the region's values, and no binary has the width -5.
#[test]
fn tier2_wrong_types_and_signs_of_the_type_chunk_match_erl() {
    crate::tier2_erl::Tier2Diff {
        sources: &[
            ("tier2_type_claims", CLAIMS),
            ("tier2_type_claims_run", CLAIMS_DRIVER),
        ],
        flags: &[],
        hot: "[]",
        expr: "tier2_type_claims_run:run()",
    }
    .assert_matches_erl(&[]);
}

/// A module whose integer types all have a false range (too low, too high, one wrong value, no
/// value at all) computes in regions what erl computes from it. The driver fails when one of its
/// loops has no region.
#[test]
fn tier2_false_type_chunk_ranges_match_erl() {
    crate::tier2_erl::Tier2Diff {
        sources: &[
            ("tier2_false_ranges", FALSE_RANGES),
            ("tier2_false_ranges_run", FALSE_DRIVER),
            ("tier2_call", CALL),
        ],
        flags: &[],
        hot: "[]",
        expr: "tier2_false_ranges_run:run()",
    }
    .assert_matches_erl(&[]);
}

/// The install rule compares a region's checks with those the baseline has, and the baseline has
/// none where a range of the chunk saves it one: only `sum/3` has a region.
#[test]
fn tier2_install_rule_knows_the_checks_a_range_saves_the_baseline() {
    crate::tier2_erl::Tier2Diff {
        sources: &[("tier2_caller_ranges", CALLER_RANGES)],
        flags: &[],
        hot: "[tier2_caller_ranges]",
        expr: "tier2_caller_ranges:run()",
    }
    .assert_matches_erl(&["tier2_caller_ranges:sum/3"]);
}

/// Tests that erl answers by a type or a range of the file without a look at the value: a region
/// gives the same answer, so that it never goes a way that erl does not go. On one of these ways
/// the baseline adds to a pointer.
#[test]
fn tier2_tests_that_erl_answers_by_a_claim_match_erl() {
    crate::tier2_erl::Tier2Diff {
        sources: &[("tier2_claimed_answers", CLAIMED_ANSWERS)],
        flags: &[],
        hot: "[]",
        expr: "tier2_claimed_answers:run()",
    }
    .assert_matches_erl(&[]);
}

/// A tuple and a list that the compiler took out of a union by a wrong range of their elements:
/// a region answers `is_map({-1})` and `is_atom([-1])` as erl does.
#[test]
fn tier2_tuples_and_lists_of_a_wrong_type_match_erl() {
    crate::tier2_erl::Tier2Diff {
        sources: &[("tier2_claimed_terms", CLAIMED_TERMS)],
        flags: &[],
        hot: "[tier2_claimed_terms]",
        expr: "tier2_claimed_terms:run()",
    }
    .assert_matches_erl(&[
        "tier2_claimed_terms:tuples/4",
        "tier2_claimed_terms:lists/4",
    ]);
}

/// A float that the compiler calls an integer after it merged two arms: `3.0 == 3` in a region is
/// what erl makes of it.
#[test]
fn tier2_equality_of_a_wrong_shared_type_matches_erl() {
    crate::tier2_erl::Tier2Diff {
        sources: &[("tier2_shared_types", SHARED_TYPES)],
        flags: &[],
        hot: "[tier2_shared_types]",
        expr: "tier2_shared_types:run()",
    }
    .assert_matches_erl(&["tier2_shared_types:loop/5"]);
}

/// Every test that erl answers by a type, on a value of each type, with each type and each two
/// types in the file. The driver fails when one of the loops has no region.
#[test]
fn tier2_every_test_by_every_wrong_type_matches_erl() {
    crate::tier2_erl::Tier2Diff {
        sources: &[
            ("tier2_false_types", FALSE_TYPES),
            ("tier2_false_types_run", FALSE_TYPES_DRIVER),
        ],
        flags: &[],
        hot: "[]",
        expr: "tier2_false_types_run:run()",
    }
    .assert_matches_erl(&[]);
}

/// Loops that test the range of an index offset or of a counter once before the loop, and shifts
/// of a known integer, on values at both sides of each bound and on terms that are no small
/// integers: every result and every exception is erl's.
#[test]
fn tier2_loops_with_a_range_tested_before_them_match_erl() {
    crate::tier2_erl::Tier2Diff {
        sources: &[("tier2_ranged_loops", RANGED_LOOPS)],
        flags: &[],
        hot: "[tier2_ranged_loops]",
        expr: "tier2_ranged_loops:run()",
    }
    .assert_matches_erl(&[
        "tier2_ranged_loops:add_l/3",
        "tier2_ranged_loops:add_r/3",
        "tier2_ranged_loops:sub_l/3",
        "tier2_ranged_loops:sub_r/3",
        "tier2_ranged_loops:own/3",
        "tier2_ranged_loops:full/3",
        "tier2_ranged_loops:two/4",
        "tier2_ranged_loops:down/2",
        "tier2_ranged_loops:skip/2",
        "tier2_ranged_loops:up/2",
        "tier2_ranged_loops:one/2",
        "tier2_ranged_loops:three/2",
        "tier2_ranged_loops:minus/2",
        "tier2_ranged_loops:none/2",
        "tier2_ranged_loops:large/2",
        "tier2_ranged_loops:bucket/3",
        "tier2_ranged_loops:by1/2",
        "tier2_ranged_loops:by6/2",
        "tier2_ranged_loops:by18/2",
        "tier2_ranged_loops:by27/2",
        "tier2_ranged_loops:by28/2",
        "tier2_ranged_loops:by58/2",
        "tier2_ranged_loops:left/2",
        "tier2_ranged_loops:mixed/2",
        "tier2_ranged_loops:sum/2",
        "tier2_ranged_loops:pick/2",
        "tier2_ranged_loops:-call/2-lc$^0/1-0-/1",
    ]);
}
