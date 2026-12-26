//! `=:=`, `==`, the term order and the hashes against erl 29.1.1 for every pair of a catalogue
//! of terms of every kind, each of them three times as objects of its own: the pair as it is and
//! as parts of two containers of one shape, asked through every user of the relation (operators,
//! guards, patterns, BIFs, literals of an instruction, small and large maps on every lookup and
//! update path, tables, match specifications, `persistent_term`, lists, `receive`). The fixture
//! checks that all users give one answer and returns the relations as rows of bits.

use super::common;
use similar_asserts::assert_eq;

const MODULE: &str = "term_relation_matrix";
const SOURCE: &str = include_str!("../fixtures/term_relation_matrix.erl");

fn same_as_erl(expr: &str) {
    let Some((expected, beam)) = common::erl_reference(MODULE, SOURCE, expr) else {
        eprintln!("skipped: OTP is not installed");
        return;
    };
    assert_eq!(common::arinsal_once(MODULE, &beam, expr), expected);
}

#[test]
fn every_pair_of_the_catalogue_is_related_as_in_erl() {
    same_as_erl("term_relation_matrix:run(1)");
}

#[test]
fn every_pair_of_the_catalogue_is_related_as_in_erl_in_other_containers() {
    same_as_erl("term_relation_matrix:run(2)");
}

/// The work stack of a comparison that outgrows its frame is released on every return.
#[test]
fn deep_terms_are_compared_many_times_in_the_same_memory() {
    same_as_erl("term_relation_matrix:deep(300)");
}
