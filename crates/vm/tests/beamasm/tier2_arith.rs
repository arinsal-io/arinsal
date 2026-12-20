//! Beyond erts: tier-2 small-integer arithmetic.
//!
//! Every arithmetic operation runs in an installed region of a self tail-call loop of its own
//! (`fixtures/tier2/tier2_arith.erl`), in body and guard context, over small, small-edge,
//! bignum, float and non-number operands; with constant operands; in chains whose later tag
//! tests are removed by speculation (each operand within its own range); and in a counting loop
//! whose accumulator leaves the small range. `lists:sum/2`, `lists:seq/2` and
//! `lev:row_body/5` run with their regions installed too. Each case runs in a fresh process:
//! values, exceptions with stack traces and reductions (fewer allowed) are compared against
//! erl 29.1.1.

const LOOPS: &str = include_str!("../fixtures/tier2/tier2_arith.erl");
const DRIVER: &str = include_str!("../fixtures/tier2/tier2_arith_run.erl");
const CALL: &str = include_str!("../fixtures/tier2/tier2_call.erl");
/// The Levenshtein kernel of the application benchmarks (`lev:row_body/5` and its drivers).
const LEV: &str = include_str!("../fixtures/lev.erl");

/// Every function of `tier2_arith`: one loop per operation, all installed.
const ARITH_LOOPS: &[&str] = &[
    "add/2",
    "sub/2",
    "mul/2",
    "idiv/2",
    "irem/2",
    "band_/2",
    "bor_/2",
    "bxor_/2",
    "bsl_/2",
    "bsr_/2",
    "neg/2",
    "bnot_/2",
    "g_add/2",
    "g_sub/2",
    "g_mul/2",
    "g_div/2",
    "g_rem/2",
    "g_band/2",
    "g_bor/2",
    "g_bxor/2",
    "g_bsl/2",
    "g_bsr/2",
    "g_neg/2",
    "g_bnot/2",
    "add_c/2",
    "sub_c/2",
    "mul_c/2",
    "div_c/2",
    "rem_c/2",
    "band_c/2",
    "bor_c/2",
    "bxor_c/2",
    "bsl_c/2",
    "bsr_c/2",
    "div_m1/2",
    "bsl_60/2",
    "c_sub/2",
    "chain/2",
    "chain2/2",
    "cmp_after/2",
    "range_l/2",
    "range_r/2",
    "cmp_rhs_after/2",
    "loop/2",
];

/// The arithmetic of every installed loop equals erl's on values, exceptions with stack traces
/// and reductions, and so do the installed `lists:sum/2`, `lists:seq_loop/3` and
/// `lev:row_body/5`.
#[test]
fn tier2_arith_matches_erl() {
    let installed: Vec<String> = ARITH_LOOPS
        .iter()
        .map(|f| format!("tier2_arith:{f}"))
        .chain(["lists:sum/2", "lists:seq_loop/3", "lev:row_body/5"].map(String::from))
        .collect();
    crate::tier2_erl::Tier2Diff {
        sources: &[
            ("tier2_arith", LOOPS),
            ("tier2_arith_run", DRIVER),
            ("tier2_call", CALL),
            ("lev", LEV),
        ],
        flags: &[],
        hot: "[tier2_arith, {lists, sum, 2}, {lists, seq, 2}, {lists, seq_loop, 3}, \
              {lev, row_body, 5}]",
        expr: "tier2_arith_run:run()",
    }
    .assert_matches_erl(&installed.iter().map(String::as_str).collect::<Vec<_>>());
}
