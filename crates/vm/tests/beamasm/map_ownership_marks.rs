//! The map updates the loader proves owned (`crates/beamops/src/map_ownership/`) in the
//! map ownership suite (`fixtures/rt_map_ownership.erl`), read from the `+JDdump` listing,
//! where the transform rules of `ops.tab` lowered them to their owned instructions
//! (`put_map_assoc_owned`, `put_map_exact_owned`, `call_maps_put_owned`,
//! `call_maps_update_owned`) under the function's named label (`oa_fill/3:`). The positive loops are entered only with a map
//! their caller built and dropped; every other function, among them the negative `own_*`
//! loops that hand each version out before updating it and every loop seeded with a map
//! that stays reachable, must keep the stock update. The values the marked loops compute are
//! checked against erl by `rt_corpus_map_ownership_match_erl`.

use crate::listing::{arinsal, erlc, module_listing};
use similar_asserts::assert_eq;
use std::collections::BTreeMap;

/// The owned instructions, named in the listing by their specific operation.
const OWNED: [&str; 4] = [
    "put_map_assoc_owned_",
    "put_map_exact_owned_",
    "call_maps_put_owned_",
    "call_maps_update_owned_",
];

/// `function/arity` → the number of owned updates the listing logs in it.
fn owned_updates(listing: &str) -> BTreeMap<String, usize> {
    let mut marks = BTreeMap::new();
    let mut function = String::new();
    for line in listing.lines() {
        let line = line.trim_end();
        if let Some(label) = line.strip_suffix(':')
            && label.rsplit_once('/').is_some_and(|(name, arity)| {
                !name.is_empty() && arity.bytes().all(|b| b.is_ascii_digit())
            })
        {
            function = label.to_owned();
        } else if let Some(op) = line.trim_start().strip_prefix("# ")
            && OWNED.iter().any(|owned| op.starts_with(owned))
        {
            *marks.entry(function.clone()).or_insert(0) += 1;
        }
    }
    marks
}

#[test]
fn map_ownership_marks_owned_loops_only() {
    let source = include_str!("../fixtures/rt_map_ownership.erl");
    let beam = erlc("rt_map_ownership", source, &[]).expect("erlc on PATH");
    let listing = module_listing(&arinsal(), &[], "rt_map_ownership", &beam)
        .expect("arinsal +JDdump listing of rt_map_ownership");
    let expected: BTreeMap<String, usize> = [
        ("oa_fill/3", 1),
        ("oa_grow/3", 2),
        ("obp_loop/3", 1),
        ("obs_loop/3", 1),
        ("obt_loop/3", 1),
        ("obu_loop/3", 1),
        ("ob_loop/4", 2),
        ("oexc_loop/3", 2),
        ("ofi_loop/3", 1),
        ("og_loop/3", 2),
        ("ogs_loop/2", 3),
        ("oo_loop/3", 1),
        ("otr_loop/3", 2),
        ("orv_loop/1", 1),
        ("ox_loop/3", 2),
    ]
    .into_iter()
    .map(|(function, n)| (function.to_owned(), n))
    .collect();
    assert_eq!(owned_updates(&listing), expected);
}

/// The direct `maps:put/3` calls of `fixtures/rt_map_ownership_bif.erl` (compiled without type
/// optimisation, so they stay calls): the owned loops call `call_maps_put_owned`, the loop
/// that keeps every version is not.
#[test]
fn map_ownership_marks_direct_map_bif_calls() {
    let source = include_str!("../fixtures/rt_map_ownership_bif.erl");
    let beam = erlc("rt_map_ownership_bif", source, &[]).expect("erlc on PATH");
    let listing = module_listing(&arinsal(), &[], "rt_map_ownership_bif", &beam)
        .expect("arinsal +JDdump listing of rt_map_ownership_bif");
    let expected: BTreeMap<String, usize> = [("bp_loop/3", 1), ("bs_loop/3", 1), ("bt_loop/3", 1)]
        .into_iter()
        .map(|(function, n)| (function.to_owned(), n))
        .collect();
    assert_eq!(owned_updates(&listing), expected);
}

#[test]
fn map_ownership_marks_growth_from_both_empty_seeds() {
    let source = include_str!("../fixtures/empty_map_literal_probe.erl");
    let module = "empty_map_literal_probe";
    let beam = erlc(module, source, &[]).expect("erlc on PATH");
    let listing = module_listing(&arinsal(), &[], module, &beam).expect("arinsal +JDdump listing");
    assert_eq!(
        owned_updates(&listing),
        BTreeMap::from([("grow/3".to_owned(), 2)])
    );
}

/// The owned loops of the map update GC differential (`gc/map_single_update_gc_differential.rs`),
/// whose values erl decides, are the ones lowered to owned instructions.
#[test]
fn map_ownership_marks_gc_differential_loops() {
    let source = include_str!("../fixtures/map_single_update_gc.erl");
    let module = "map_single_update_gc";
    let beam = erlc(module, source, &[]).expect("erlc on PATH");
    let listing = module_listing(&arinsal(), &[], module, &beam).expect("arinsal +JDdump listing");
    assert_eq!(
        owned_updates(&listing),
        BTreeMap::from([
            ("owned_boxed/3".to_owned(), 1),
            ("owned_safe/4".to_owned(), 1)
        ])
    );
}
