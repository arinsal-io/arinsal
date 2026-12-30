//! List inserts that stop in the middle of a loop, against erl 29.1.1: the rows in the table, the
//! result and the reductions, alone and with another process that acts between two slices.
// Reference: erts/emulator/beam/erl_db.c (ets_insert_2_list, ets_insert_2_list_driver), OTP-29.1.1.

use super::common;
use arinsal_difftest::RefErl;
use arinsal_etf::OwnedTerm;
use similar_asserts::assert_eq;

const MODULE: &str = "ets_insert_slices";
const SOURCE: &str = include_str!("ets_insert_slices.erl");

/// A row that differs is found by its first elements: table options, list and place in the slice.
fn matches_otp(expr: &str) {
    let Some((expected, beam)) = common::erl_reference(MODULE, SOURCE, expr) else {
        eprintln!("skipped: OTP is not installed");
        return;
    };
    assert_eq!(common::arinsal_once(MODULE, &beam, expr), expected);
}

/// Where erl has a fault, there is nothing to compare with: `expr` gives `expected`.
fn arinsal_gives(expr: &str, expected: OwnedTerm) {
    let erl = RefErl::start().expect("OTP 29 reference runtime");
    let beam = erl.compile_named(MODULE, SOURCE, &[]).unwrap();
    assert_eq!(common::arinsal_once(MODULE, &beam, expr), expected);
}

#[test]
fn ets_insert_random_lists_leave_the_rows_of_erl() {
    matches_otp("ets_insert_slices:random(1, 300)");
}

/// The iterations before the object that does not fit are paid for.
#[test]
fn ets_insert_list_that_fails_costs_what_it_does_in_erl() {
    matches_otp("ets_insert_slices:failing()");
}

#[test]
fn ets_insert_list_when_the_inserter_is_killed_between_slices() {
    matches_otp("ets_insert_slices:between([kill, kill_and_look])");
}

/// The copies of a list whose table is gone are released and paid for in slices too.
#[test]
fn ets_insert_list_when_the_table_goes_between_slices() {
    matches_otp("ets_insert_slices:between([delete, delete_owner, rename, clear])");
}

#[test]
fn ets_insert_list_when_another_process_uses_the_table_between_slices() {
    matches_otp("ets_insert_slices:between([look, insert, insert_new])");
}

/// Lists of 33,000 objects: the busy table is continued several times, and so is the release.
#[test]
fn ets_insert_list_of_many_slices_leaves_the_rows_of_erl() {
    matches_otp("ets_insert_slices:long()");
}

#[test]
fn ets_insert_lists_of_many_writers_are_in_the_table_as_a_whole_or_not_at_all() {
    matches_otp("ets_insert_slices:writers(2)");
}

/// erl names the reference of its trap state in place of the list, and no cause.
#[test]
fn ets_insert_list_whose_table_goes_with_its_owner_names_its_own_arguments() {
    arinsal_gives("ets_insert_slices:owner_dies()", OwnedTerm::Nil);
}

/// erl loses the copies that are left when it is killed while it releases them.
#[test]
fn ets_insert_list_killed_while_it_releases_its_copies_loses_none() {
    arinsal_gives(
        "ets_insert_slices:killed_in_release()",
        OwnedTerm::atom("ok"),
    );
}
