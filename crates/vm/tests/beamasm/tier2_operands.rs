//! Beyond erts: a region reads the operands of an operation as the baseline instruction does.
//!
//! - A `-` that overflows the small range exits to the baseline, which runs the instruction
//!   again from the operands the region hands back. `sub/3` and `sub_low/3` keep the right
//!   operand in the register the difference is built in, and its only other copy is that
//!   register: the exit must hand back the operand, not the wrapped difference.
//! - `put_list2` (the AArch64 loader fuses `put_list y0, X, X | put_list y1, X, X`) conses its
//!   first head onto the tail and its second head onto that cell. `cons_ys/2` builds such a
//!   pair of cells from two Y registers after a call; `cons_sy/2` builds them in the other
//!   order, which stays two `put_list`.
//!
//! Each operation runs in a self tail-recursive loop, the shape whose region the install rule
//! admits (the `-` loops remove their back edge's jump and loads, the cons loops their binary
//! matching). Compared against erl 29.1.1.

const SOURCE: &str = r#"
-module(tier2_operands).
-export([run/0, subs/2, sub_lows/2, cons_ys/2, cons_sy/2, size_of/1]).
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

%% `A` and `B` live across the call in `y1` and `y0`: `[A, B | V]` is `put_list y0` then
%% `put_list y1` on the same cell, `[B, A | V]` the other order.
cons_ys(<<A, B, R/binary>>, Acc) -> V = size_of(R), cons_ys(R, [[A, B | V] | Acc]);
cons_ys(<<>>, Acc) -> Acc.

cons_sy(<<A, B, R/binary>>, Acc) -> V = size_of(R), cons_sy(R, [[B, A | V] | Acc]);
cons_sy(<<>>, Acc) -> Acc.

size_of(R) -> byte_size(R).

run() ->
    Max = (1 bsl 59) - 1,
    Min = -(1 bsl 59),
    Subs = [{X, Y, Z}
            || {X, Y} <- [{Max - 1, -2}, {Max - 2, Min + 2}, {Min, 5}, {Min + 2, Max - 2},
                          {3, 9}, {9, 3}, {Max - 1, Max - 1}, {Min + 1, Min + 1}],
               Z <- [0, 1]],
    Bin = <<1, 2, 3, 4, 5, 6, 7, 8>>,
    {subs(Subs, []), sub_lows(Subs, []), cons_ys(Bin, []), cons_sy(Bin, [])}.
"#;

/// The differences that leave the small range and the lists of two heads match erl, with the
/// regions of the four loops installed by the compiler thread.
#[test]
fn tier2_region_operands_match_erl() {
    crate::tier2_erl::Tier2Diff {
        sources: &[("tier2_operands", SOURCE)],
        flags: &[],
        hot: "[tier2_operands]",
        expr: "tier2_operands:run()",
    }
    .assert_matches_erl(&[
        "tier2_operands:subs/2",
        "tier2_operands:sub_lows/2",
        "tier2_operands:cons_ys/2",
        "tier2_operands:cons_sy/2",
    ]);
}
