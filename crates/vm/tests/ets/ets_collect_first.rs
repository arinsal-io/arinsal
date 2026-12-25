//! Lookups on nearly full heaps, which collect before they copy the rows
//! (docs/runtime/ets-collect-first.md): every case runs on `erl` too, with 4 schedulers. The long
//! run is `erl -run ets_collect_first main Minutes Seed`.
use super::ets_lock_free_reads::{compare_module, options};
use arinsal_etf::OwnedTerm;

fn compare(function: &str, calls: &[Vec<OwnedTerm>]) {
    let source = include_str!("ets_collect_first.erl");
    compare_module("ets_collect_first", source, function, calls);
}

const TABLES: [&[&str]; 9] = [
    &["set"],
    &["set", "write_concurrency=true"],
    &["set", "compressed"],
    &["bag"],
    &["duplicate_bag", "write_concurrency=true"],
    &["duplicate_bag", "compressed"],
    &["ordered_set"],
    &["ordered_set", "write_concurrency=true"],
    &["ordered_set", "compressed"],
];

fn tables() -> Vec<OwnedTerm> {
    TABLES.map(options).to_vec()
}

#[test]
fn random_rows_read_on_a_tiny_heap_match_erl() {
    let calls: Vec<_> = tables()
        .into_iter()
        .flat_map(|table| (1..=2).map(move |seed| vec![table.clone(), OwnedTerm::Int(seed)]))
        .collect();
    compare("model", &calls);
}

#[test]
fn readers_with_all_kinds_of_heaps_beside_writers() {
    let calls: Vec<_> = tables()
        .into_iter()
        .map(|table| vec![table, OwnedTerm::Int(1)])
        .collect();
    compare("storm", &calls);
}

#[test]
fn a_table_is_deleted_during_the_collection() {
    compare(
        "deleted",
        &[vec![options(&["set"])], vec![options(&["ordered_set"])]],
    );
}

#[test]
fn a_table_is_renamed_during_the_collection() {
    compare("renamed", &[vec![options(&["set", "named_table"])]]);
}

#[test]
fn a_table_becomes_private_during_the_collection() {
    compare(
        "closed",
        &[vec![options(&["set"])], vec![options(&["ordered_set"])]],
    );
}

#[test]
fn a_table_changes_its_owner_during_the_collection() {
    compare(
        "inherited",
        &[vec![options(&["set"])], vec![options(&["ordered_set"])]],
    );
}

#[test]
fn the_limits_of_the_heap_match_erl() {
    compare("limits", &[vec![]]);
}

#[test]
fn a_deep_stack_is_moved_by_the_collection() {
    compare("deep", &[vec![options(&["bag"])], vec![options(&["set"])]]);
}

#[test]
fn a_heap_that_is_collected_on_a_dirty_scheduler() {
    compare("dirty", &[vec![options(&["set"])]]);
}

#[test]
fn the_collections_free_what_those_of_erl_free() {
    compare("collections", &[vec![]]);
}

#[test]
fn a_traced_lookup_matches_erl() {
    compare("traced", &[vec![]]);
}
