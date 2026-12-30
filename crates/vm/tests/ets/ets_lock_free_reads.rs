//! Lookups without the table lock beside writers: every case runs on `erl` too, with 4 schedulers.
use arinsal_difftest::{CallOptions, CallResult, RefErl, timeout_scale};
use arinsal_etf::OwnedTerm;
use arinsal_term::{VecHeap, from_owned};
use similar_asserts::assert_eq;

const SCHEDULERS: usize = 4;

pub(super) fn options(entries: &[&str]) -> OwnedTerm {
    OwnedTerm::list(
        entries
            .iter()
            .map(|entry| match entry.split_once('=') {
                Some((name, value)) => {
                    OwnedTerm::Tuple(vec![OwnedTerm::atom(name), OwnedTerm::atom(value)])
                }
                None => OwnedTerm::atom(*entry),
            })
            .collect(),
    )
}

fn sets() -> Vec<Vec<OwnedTerm>> {
    [
        &[][..],
        &["read_concurrency=true"],
        &["write_concurrency=true"],
        &["write_concurrency=auto", "read_concurrency=true"],
    ]
    .map(|entries| vec![options(entries)])
    .to_vec()
}

fn bags() -> Vec<Vec<OwnedTerm>> {
    [
        &["bag"][..],
        &["duplicate_bag"],
        &["bag", "write_concurrency=true"],
        &["duplicate_bag", "write_concurrency=true"],
    ]
    .map(|entries| vec![options(entries)])
    .to_vec()
}

fn compare(function: &str, calls: &[Vec<OwnedTerm>]) {
    let source = include_str!("ets_lock_free_reads.erl");
    compare_module("ets_lock_free_reads", source, function, calls);
}

fn soak(function: &str, calls: &[Vec<OwnedTerm>]) {
    let source = include_str!("ets_lockless_soak.erl");
    compare_module("ets_lockless_soak", source, function, calls);
}

/// What broke when random writers ran beside lookups for a moment. The long run is
/// `erl -run ets_lockless_soak main Minutes Seed`.
fn scene(name: &str) {
    soak("short", &[vec![OwnedTerm::atom(name)]]);
}

pub(super) fn compare_module(module: &str, source: &str, function: &str, calls: &[Vec<OwnedTerm>]) {
    let calls: Vec<_> = calls
        .iter()
        .map(|args| [args.clone(), args.clone()])
        .collect();
    compare_calls(module, source, function, &calls);
}

/// Each call is the arguments of the run on `erl` and those of the run on arinsal.
pub(super) fn compare_calls(
    module: &str,
    source: &str,
    function: &str,
    calls: &[[Vec<OwnedTerm>; 2]],
) {
    crate::common::Vm::request_eval_plus_s(SCHEDULERS);
    let erl = RefErl::start_with_erl_args(&["+S", "4"]).expect("OTP 29 reference runtime");
    let beam = erl.compile_named(module, source, &[]).unwrap();
    erl.load(module, &beam).unwrap();
    crate::common::load_fixture(&mut crate::common::node(), &beam).unwrap();
    // Many processes on few cores: a loaded machine needs longer than the usual limit.
    let limit = CallOptions {
        timeout_ms: Some(120_000 * timeout_scale()),
        ..CallOptions::default()
    };
    for [erl_args, args] in calls {
        let expected = erl.call_opts(module, function, erl_args, &limit).result;
        let mut heap = VecHeap::new();
        let terms: Vec<_> = args
            .iter()
            .map(|arg| from_owned(arg, &mut heap).unwrap())
            .collect();
        let actual = crate::common::node()
            .eval_scheduled(module, function, &terms, SCHEDULERS)
            .unwrap_or_else(|error| panic!("{function}({args:?}): {error}"));
        assert_eq!(
            expected,
            CallResult::Ok(actual.term),
            "{function}({args:?})"
        );
    }
}

fn model(tables: Vec<Vec<OwnedTerm>>) {
    let calls: Vec<_> = tables
        .into_iter()
        .flat_map(|args| (1..=2).map(move |seed| [&args[..], &[OwnedTerm::Int(seed)]].concat()))
        .collect();
    compare("model", &calls);
}

#[test]
fn operations_on_shared_sets_match_erl() {
    model(sets());
}

#[test]
fn operations_on_shared_bags_match_erl() {
    model(bags());
}

#[test]
fn a_lookup_sees_one_state_of_a_row() {
    compare("rows", &sets());
}

#[test]
fn a_lookup_sees_counters_grow() {
    compare("counters", &sets());
}

#[test]
fn rows_stay_visible_while_the_table_resizes() {
    compare("resize", &[sets(), bags()].concat());
}

#[test]
fn a_lookup_sees_one_state_of_a_bag_key() {
    compare("bag", &bags());
}

#[test]
fn a_long_bag_key_is_read_under_the_lock() {
    compare("long_bag", &[vec![]]);
}

#[test]
fn a_list_insert_is_one_change_for_lookups() {
    compare("batch", &sets());
}

#[test]
fn a_table_is_deleted_beside_lookups() {
    compare("delete_table", &[vec![]]);
}

#[test]
fn a_renamed_table_is_not_found_by_its_old_name() {
    compare("named", &[vec![]]);
}

#[test]
fn a_lookup_does_not_see_what_was_written_after_the_table_became_private() {
    compare("protection", &[vec![]]);
}

#[test]
fn a_private_table_follows_its_owner() {
    compare("owners", &[vec![]]);
}

#[test]
fn lookups_beside_fixation() {
    compare("fixed", &sets());
}

#[test]
fn lookups_beside_select_replace_and_select_delete() {
    compare("traversal_writers", &sets());
}

#[test]
fn a_traversing_write_is_one_change_for_lookups() {
    compare("traversal_steps", &sets()[..2]);
}

#[test]
fn compressed_tables_are_read_under_the_lock() {
    compare("compressed", &[vec![]]);
}

#[test]
fn lookup_errors_match_erl() {
    compare("errors", &[vec![]]);
}

#[test]
fn a_row_version_is_never_used_twice() {
    compare(
        "versions",
        &["counter", "insert"].map(|writer| vec![OwnedTerm::atom(writer)]),
    );
}

#[test]
fn unlinked_rows_are_freed_beside_readers() {
    compare("reclaim", &[vec![]]);
}

#[test]
fn a_table_counted_below_zero_does_not_shrink() {
    soak("count_below_zero", &sets());
}

#[test]
fn each_change_of_a_key_is_seen_in_order() {
    scene("keys");
}

#[test]
fn changes_of_all_keys_are_seen_in_order() {
    scene("wide");
}

#[test]
fn the_objects_of_a_bag_key_come_and_go_as_one() {
    scene("bags");
}

#[test]
fn counters_of_a_row_change_together() {
    scene("counters");
}

#[test]
fn no_key_is_lost_while_random_writes_resize_the_table() {
    scene("resize");
}

#[test]
fn a_part_of_a_list_or_a_failed_default_is_never_seen() {
    scene("batch");
}

#[test]
fn a_name_leads_to_rows_written_under_it() {
    scene("names");
}

#[test]
fn rows_of_a_private_time_are_never_seen() {
    scene("owners");
}

#[test]
fn a_part_of_a_list_for_one_key_is_never_seen() {
    scene("whole");
}

#[test]
fn a_value_of_any_kind_replaces_one_of_any_other_beside_lookups() {
    compare("values", &sets());
}
