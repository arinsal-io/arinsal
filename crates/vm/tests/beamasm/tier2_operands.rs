//! Beyond erts: a region reads the operands of an operation as the baseline instruction does.
//!
//! - A `-` that overflows the small range exits to the baseline, which runs the instruction
//!   again from the operands the region hands back. `sub/3` and `sub_low/3` keep the right
//!   operand in the register the difference is built in, and its only other copy is that
//!   register: the exit must hand back the operand, not the wrapped difference.
//!
//! Each subtraction runs in a self tail-recursive loop whose region removes the back edge's
//! jump and loads. Compared against erl 29.1.1.

const SOURCE: &str = r#"
-module(tier2_operands).
-export([run/0, subs/2, sub_lows/2]).
-compile({inline, [sub/3, sub_low/3]}).

%% The merge after the `case` starts a re-execution point that holds `A` and `B` in registers;
%% `B` dies at the `-`, and the comparisons of `C` exit nowhere.
sub(X, Y, Z) ->
    B = Y + 1,
    A = X + 1,
    T = case Z of 0 -> []; _ -> [Z] end,
    C = A - B,
    if C > 576460752303423487 -> T; C < -576460752303423488 -> low; true -> mid end.

sub_low(X, Y, Z) ->
    B = Y - 1,
    A = X - 1,
    T = case Z of 0 -> []; _ -> [Z] end,
    C = A - B,
    if C > 576460752303423487 -> {big, T}; C < -576460752303423488 -> low; true -> mid end.

subs([{X, Y, Z} | Rest], Acc) -> subs(Rest, [sub(X, Y, Z) | Acc]);
subs([], Acc) -> Acc.

sub_lows([{X, Y, Z} | Rest], Acc) -> sub_lows(Rest, [sub_low(X, Y, Z) | Acc]);
sub_lows([], Acc) -> Acc.

run() ->
    Max = (1 bsl 59) - 1,
    Min = -(1 bsl 59),
    Subs = [{X, Y, Z}
            || {X, Y} <- [{Max - 1, -2}, {Max - 2, Min + 2}, {Min, 5}, {Min + 2, Max - 2},
                          {3, 9}, {9, 3}, {Max - 1, Max - 1}, {Min + 1, Min + 1}],
               Z <- [0, 1]],
    {subs(Subs, []), sub_lows(Subs, [])}.
"#;

/// The differences that leave the small range match erl with both regions installed.
#[test]
fn tier2_region_operands_match_erl() {
    crate::tier2_erl::Tier2Diff {
        sources: &[("tier2_operands", SOURCE)],
        flags: &[],
        hot: "[tier2_operands]",
        expr: "tier2_operands:run()",
    }
    .assert_matches_erl(&["tier2_operands:subs/2", "tier2_operands:sub_lows/2"]);
}
