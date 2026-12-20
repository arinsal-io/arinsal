//! Beyond erts: tier-2 list and tuple access and construction.
//!
//! Every list and tuple kernel runs in an installed region of a loop of its own
//! (`fixtures/tier2/tier2_lists.erl`): list and tuple tests, `get_list`/`get_hd`/`get_tl`,
//! `get_tuple_element`, `put_list`, `put_tuple2`, `test_heap`, `allocate_heap` and
//! `select_tuple_arity`, over empty, proper and improper lists, tuples of arity 0..8, records
//! and non-container terms. `lists:sum/2`, `lists:seq_loop/3` and `lev:row_body/5` run with
//! their regions installed too. Each case runs in a fresh process with the default heap, so
//! long inputs fill the heap at every allocation site and the region exits to the baseline
//! `test_heap` collection. Values, exceptions with stack traces and reductions (fewer allowed)
//! are compared against erl 29.1.1.

const LOOPS: &str = include_str!("../fixtures/tier2/tier2_lists.erl");
const DRIVER: &str = include_str!("../fixtures/tier2/tier2_lists_run.erl");
const MHS: &str = include_str!("../fixtures/tier2/tier2_lists_mhs.erl");
const KILL: &str = include_str!("../fixtures/tier2/tier2_lists_kill.erl");
const CALL: &str = include_str!("../fixtures/tier2/tier2_call.erl");
/// The Levenshtein kernel of the application benchmarks (`lev:row_body/5` and its drivers).
const LEV: &str = include_str!("../fixtures/lev.erl");

/// The list and tuple kernels of every installed loop equal erl's on values, exceptions with
/// stack traces and reductions, on short inputs and on long ones that exit each region to its
/// baseline collection; so do the installed `lists:sum/2`, `lists:seq_loop/3` and
/// `lev:row_body/5`.
#[test]
fn tier2_lists_matches_erl() {
    crate::tier2_erl::Tier2Diff {
        sources: &[
            ("tier2_lists", LOOPS),
            ("tier2_lists_run", DRIVER),
            ("tier2_call", CALL),
            ("lev", LEV),
        ],
        flags: &[],
        hot: "[tier2_lists, {lists, sum, 2}, {lists, seq, 2}, {lists, seq_loop, 3}, \
              {lev, row_body, 5}]",
        expr: "tier2_lists_run:run()",
    }
    .assert_matches_erl(&[
        "tier2_lists:rev/2",
        "tier2_lists:len/2",
        "tier2_lists:heads/1",
        "tier2_lists:pairs/2",
        "tier2_lists:zip/3",
        "tier2_lists:nest/2",
        "tier2_lists:tl_loop/2",
        "tier2_lists:swap/2",
        "tier2_lists:tag/2",
        "tier2_lists:arity/2",
        "tier2_lists:mk/2",
        "tier2_lists:mk8/2",
        "tier2_lists:px/2",
        "tier2_lists:mkpt/2",
        "lists:sum/2",
        "lists:seq_loop/3",
        "lev:row_body/5",
    ]);
}

/// A `max_heap_size` kill started from each allocation site of an installed region (`put_list`
/// in `dup/2`, `put_tuple2` in `tup/2`, `allocate` + `put_list` of a body recursion in
/// `body/1`) kills the process and reports the same error_logger stack trace as erl: the
/// collection that kills starts from the baseline `test_heap` the region exited to.
#[test]
fn tier2_lists_max_heap_size_kill_matches_erl() {
    crate::tier2_erl::Tier2Diff {
        sources: &[("tier2_lists_mhs", MHS), ("tier2_lists_kill", KILL)],
        flags: &[],
        hot: "[tier2_lists_mhs]",
        expr: "tier2_lists_kill:run()",
    }
    .assert_matches_erl(&[
        "tier2_lists_mhs:dup/2",
        "tier2_lists_mhs:tup/2",
        "tier2_lists_mhs:body/1",
    ]);
}
