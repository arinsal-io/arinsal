//! Every function that reads a table, over rows with the terms Arinsal keeps once per node (the
//! empty map, external funs, definitions of native records). A compressed row is expanded into
//! one block, which `matchPushExpr` copies word by word: a pointer to such a literal must not be
//! in it. Every case runs on `erl` too.
use super::ets_lock_free_reads::{compare_calls, compare_module, options};
use arinsal_etf::OwnedTerm;

const SOURCE: &str = include_str!("ets_shared_literals.erl");
const TYPES: [&str; 4] = ["set", "bag", "duplicate_bag", "ordered_set"];

fn empty_maps(more: &[&str]) {
    let calls = TYPES.map(|table| vec![options(&[&[table], more].concat())]);
    compare_module("ets_shared_literals", SOURCE, "empty_maps", &calls);
}

/// `erl` 29.1.1 crashes on these rows in a compressed table (its decoder returns the literals
/// too), so what a compressed table gives is compared with what a plain one gives on `erl`.
fn compressed_as_plain(function: &str) {
    let calls = TYPES
        .map(|table| [&[table][..], &[table, "compressed"]].map(|entries| vec![options(entries)]));
    compare_calls("ets_shared_literals", SOURCE, function, &calls);
}

#[test]
fn empty_maps_in_plain_rows() {
    empty_maps(&[]);
}

#[test]
fn empty_maps_in_compressed_rows() {
    empty_maps(&["compressed"]);
}

#[test]
fn empty_maps_in_rows_with_write_concurrency() {
    empty_maps(&["public", "write_concurrency=true"]);
}

#[test]
fn external_funs_in_compressed_rows() {
    compressed_as_plain("funs");
}

#[test]
fn native_records_in_compressed_rows() {
    compressed_as_plain("records");
}

#[test]
fn shared_literals_outside_tables() {
    compare_module(
        "ets_shared_literals",
        SOURCE,
        "outside",
        &[Vec::<OwnedTerm>::new()],
    );
}
