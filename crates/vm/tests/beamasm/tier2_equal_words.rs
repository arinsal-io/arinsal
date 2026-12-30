//! `=:=` and `=/=` in a region on two equal boxed integers, pids and ports.

/// The region knows one side to be "a list or an integer" from its own tests, without a type in the
/// file: two equal terms in words of their own are equal.
#[test]
fn tier2_equal_boxed_words_are_equal() {
    crate::tier2_erl::Tier2Diff {
        sources: &[(
            "tier2_equal_words",
            include_str!("../fixtures/tier2/tier2_equal_words.erl"),
        )],
        flags: &[],
        hot: "[]",
        expr: "tier2_equal_words:run()",
    }
    .assert_matches_erl(&[]);
}
