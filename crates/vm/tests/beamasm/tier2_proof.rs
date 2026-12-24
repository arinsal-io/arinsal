//! Beyond erts: the differences from erl `tools/tier2_fuzz` found, each as the shortest program
//! that shows it, run in an installed region.

/// Outcome of a call, exceptions with their stack traces down to the module's own frames.
const HELPER: &str = r#"
-module(tier2_proof_call).
-export([each/3]).
each(M, F, Calls) ->
    [try {ok, apply(M, F, As)}
     catch C:R:St -> {C, R, [Fr || {X, _, _, _} = Fr <- St, X =:= M orelse X =:= erlang]}
     end || As <- Calls].
"#;

fn assert_region_matches_erl(name: &str, source: &str, expr: &str, regions: &[&str]) {
    crate::tier2_erl::Tier2Diff {
        sources: &[(name, source), ("tier2_proof_call", HELPER)],
        flags: &[],
        hot: &format!("[{name}]"),
        expr,
    }
    .assert_matches_erl(regions);
}

/// `X * X + X`: erlc annotates the addend as a number because the multiplication did not raise.
/// The loader fuses both into `i_mul_add`; the region took the annotation for a fact before the
/// multiplication and computed with an atom instead of raising `badarith`.
#[test]
fn tier2_mul_add_type_of_the_addend_is_no_fact_before_the_multiply() {
    assert_region_matches_erl(
        "tier2_mul_add",
        r"
-module(tier2_mul_add).
-export([f/2]).
f([], A) -> A;
f([H | T], A) -> B = (H * H + H) rem 3, f(T, {B, H, A}).
",
        "tier2_proof_call:each(tier2_mul_add, f, [[[1, 2, 3], 0], [[undefined, 2], 0], \
         [[1, a, 2], 0], [[1, 2.5], 0], [[1, {}, 2], 0], [[1 bsl 59, 1 bsl 80], 0]])",
        &["tier2_mul_add:f/2"],
    );
}

/// Two clauses with one body: the guard's `band` fails on to the block it succeeds on to. The type
/// propagation recorded two states for that one edge in turn and never settled: the compiler
/// thread ran for ever, and no function got a region any more.
#[test]
fn tier2_guard_that_fails_on_to_its_success_block_compiles() {
    assert_region_matches_erl(
        "tier2_same_body",
        r"
-module(tier2_same_body).
-export([f/2]).
f([H | T], A) when H band 4 =:= 0 -> f(T, A);
f([_ | T], A) -> f(T, A);
f([], A) -> A.
",
        "tier2_proof_call:each(tier2_same_body, f, [[[1, 4, a, 2.5], 7], [[1 bsl 70, 4], b], \
         [[4 | 5], 1], [x, 1], [[], 1]])",
        &["tier2_same_body:f/2"],
    );
}
