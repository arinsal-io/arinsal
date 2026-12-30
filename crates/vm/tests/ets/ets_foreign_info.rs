//! `ets:info(Tab, binary)` of a private table from another process: the table stays one that only
//! its owner looks up in (`handle_lacking_permission`, `HashWriter::unfixing`), so its deleted rows
//! are freed at once as in OTP. Every case runs on `erl` too.
use super::ets_lock_free_reads::{compare_module, options};
use arinsal_etf::OwnedTerm;

const TABLES: [&[&str]; 6] = [
    &["set", "private"],
    &["bag", "private"],
    &["duplicate_bag", "private"],
    &["ordered_set", "private"],
    &["set", "private", "compressed"],
    &["set", "protected"],
];

fn compare(function: &str, calls: &[Vec<OwnedTerm>]) {
    let source = include_str!("ets_foreign_info.erl");
    compare_module("ets_foreign_info", source, function, calls);
}

#[test]
fn a_deleted_row_gives_up_its_references_at_once() {
    let calls: Vec<_> = TABLES.map(|table| vec![options(table)]).to_vec();
    compare("references", &calls);
}

#[test]
fn the_owner_looks_up_beside_foreign_walks() {
    let calls: Vec<_> = [TABLES[0], TABLES[4], TABLES[5]]
        .map(|table| vec![options(table), OwnedTerm::Int(400_000)])
        .to_vec();
    compare("storm", &calls);
}

/// Tables whose deleted rows a lookup of the owner reads: it compares their long key in a bag
/// and passes them in a set. A debug build fills a freed row with what such a lookup cannot
/// follow (`FREE_PATTERN`).
const CHAINS: [&[&str]; 3] = [
    &["bag", "private"],
    &["duplicate_bag", "private"],
    &["set", "private"],
];

fn chains(rounds: i64) -> Vec<Vec<OwnedTerm>> {
    CHAINS
        .map(|table| vec![options(table), OwnedTerm::Int(rounds)])
        .to_vec()
}

#[test]
fn another_process_ends_its_fixation_beside_lookups_of_the_owner() {
    let calls: Vec<_> = ["unfix", "exit"]
        .into_iter()
        .flat_map(|how| {
            CHAINS.map(|table| vec![options(table), OwnedTerm::atom(how), OwnedTerm::Int(60)])
        })
        .collect();
    compare("unfix", &calls);
}

#[test]
fn the_fixation_of_the_first_owner_ends_beside_lookups_of_the_next() {
    compare("given", &chains(60));
}

#[test]
fn the_fixation_of_a_dead_owner_ends_beside_lookups_of_its_heir() {
    compare("inherited", &chains(60));
}

#[test]
fn the_owner_looks_up_deleted_keys_beside_foreign_walks() {
    compare("walked", &chains(60));
}

#[test]
fn a_super_user_writes_beside_lookups_of_the_owner() {
    let calls: Vec<_> = [CHAINS[0], CHAINS[1]]
        .map(|table| vec![options(table), OwnedTerm::Int(300)])
        .to_vec();
    compare("written", &calls);
}
