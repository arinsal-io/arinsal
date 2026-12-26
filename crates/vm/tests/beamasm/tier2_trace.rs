//! Trace events of a process whose loops run in regions of the optimizing compiler: garbage
//! collections, calls and exceptions of traced functions around the loops, and messages.

/// A breakpoint removes the region of its own function, so the traced functions are those that
/// call the hot loops or that the loops call. Every event equals erl's: the sizes of each
/// collection, `{caller}`, `{caller_line}`, `{current_stacktrace}`, returns and exceptions.
#[test]
fn trace_events_around_regions_match_erl() {
    crate::tier2_erl::Tier2Diff {
        sources: &[(
            "tier2_trace",
            include_str!("../fixtures/tier2/tier2_trace.erl"),
        )],
        flags: &[],
        hot: "[{tier2_trace, tuples, 2}, {tier2_trace, bins, 3}, {tier2_trace, sum, 2}]",
        expr: "tier2_trace:run()",
    }
    .assert_matches_erl(&[
        "tier2_trace:tuples/2",
        "tier2_trace:bins/3",
        "tier2_trace:sum/2",
    ]);
}
