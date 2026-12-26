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

fn tables_and_seeds(seeds: i64) -> Vec<Vec<OwnedTerm>> {
    tables()
        .into_iter()
        .flat_map(|table| (1..=seeds).map(move |seed| vec![table.clone(), OwnedTerm::Int(seed)]))
        .collect()
}

#[test]
fn random_rows_read_on_a_tiny_heap_match_erl() {
    compare("model", &tables_and_seeds(2));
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

/// A process is charged for what it reads as in OTP and gives its scheduler up in time; its heap has
/// the same sizes.
#[test]
fn reads_cost_the_reductions_of_erl() {
    compare("reductions", &[vec![]]);
}

#[test]
fn a_random_program_costs_the_reductions_of_erl() {
    compare("mixed", &tables_and_seeds(4));
}

fn row_lengths() -> Vec<Vec<OwnedTerm>> {
    [1, 10, 30, 100, 200, 300, 500, 1000, 3000]
        .map(|cells| vec![OwnedTerm::Int(cells)])
        .to_vec()
}

#[test]
fn the_collections_are_those_of_erl() {
    let calls: Vec<_> = row_lengths()
        .into_iter()
        .flat_map(|row| [0, 3000, 100_000].map(|bytes| vec![row[0].clone(), OwnedTerm::Int(bytes)]))
        .collect();
    compare("collections", &calls);
}

#[test]
fn call_memory_counts_the_rows() {
    compare("memory", &row_lengths());
}

#[test]
fn a_traced_lookup_matches_erl() {
    compare("traced", &[vec![]]);
}
