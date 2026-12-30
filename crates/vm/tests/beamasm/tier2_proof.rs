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

/// `X rem Y` before `X div Y`: the loader fuses both into `i_rem_div`, which raises for `rem`.
#[test]
fn tier2_rem_before_div_raises_for_rem() {
    assert_region_matches_erl(
        "tier2_rem_div",
        r"
-module(tier2_rem_div).
-export([rd/3, dr/3]).
rd([H | T], D, S) -> X = H rem D, Y = H div D, rd(T, D, S + X * 7 + Y);
rd([], _, S) -> S.
dr([H | T], D, S) -> X = H div D, Y = H rem D, dr(T, D, S + X * 7 + Y);
dr([], _, S) -> S.
",
        "[tier2_proof_call:each(tier2_rem_div, F, [[[1, 20, 3], 7, 0], [[5], 0, 0], [[1, a], 3, 0], \
         [[1 bsl 70, 5], 3, 0], [[1 bsl 70, 5], 0, 0], [[-(1 bsl 59)], -1, 0], [[1, 2], [], 0], \
         [[1.5, 2], 1, 0]]) || F <- [rd, dr]]",
        &["tier2_rem_div:rd/3", "tier2_rem_div:dr/3"],
    );
}

/// `_ = X rem Y` before `X div Y`: erlc gives both results of the pair one register, for only the
/// quotient is used, and the loader keeps their order in `i_rem_div`. The region wrote the
/// remainder last, and the loop went on with it as the quotient.
#[test]
fn tier2_unused_rem_before_div_leaves_the_quotient() {
    assert_region_matches_erl(
        "tier2_unused_rem",
        r"
-module(tier2_unused_rem).
-export([two/2, seven/2, any/3, unused_div/2]).
two([X | T], A) when is_integer(X) -> _ = X rem 2, two(T, [X div 2 | A]);
two([], A) -> A.
seven([X | T], A) when is_integer(X) -> _ = X rem 7, seven(T, [X div 7 | A]);
seven([], A) -> A.
any([X | T], D, A) when is_integer(X) -> _ = X rem D, any(T, D, [X div D | A]);
any([], _, A) -> A.
unused_div([X | T], A) when is_integer(X) -> _ = X div 7, unused_div(T, [X rem 7 | A]);
unused_div([], A) -> A.
",
        "begin L = [-17, -16, -15, -3, -1, 0, 1, 2, 15, 16, 17, 1 bsl 59, 1 bsl 70], \
         [tier2_proof_call:each(tier2_unused_rem, F, [[L, []]]) || F <- [two, seven, unused_div]] ++ \
         tier2_proof_call:each(tier2_unused_rem, any, [[L, D, []] || D <- [1, -1, 3, 1000, 0, a]]) end",
        &[
            "tier2_unused_rem:two/2",
            "tier2_unused_rem:seven/2",
            "tier2_unused_rem:any/3",
            "tier2_unused_rem:unused_div/2",
        ],
    );
}

/// `P bxor H` is the next `P`, so the loop computes it last, after `Q + H`. erlc annotates the
/// operands of the `+` as integers because the `bxor` did not raise: the region tested them for a
/// number by the one bit in which `[]` equals a small integer, and computed with it. Without
/// annotations (`g/3`) it raised for the second operation.
#[test]
fn tier2_operation_run_ahead_of_one_that_fails_does_not_use_its_types() {
    assert_region_matches_erl(
        "tier2_run_ahead",
        r"
-module(tier2_run_ahead).
-export([f/3, g/3]).
f([H | T], P, Q) -> N = P bxor H, f(T, N, Q + H);
f([], P, Q) -> {P, Q}.
g([H | T], A, B) -> g(T, A + H, (B * H) bxor A);
g([], A, B) -> {A, B}.
",
        "[tier2_proof_call:each(tier2_run_ahead, F, [[[1, 2, 3], 6, 1], [[[], 7, 5], 6, 1], \
         [[1, [], 5], 6, 1], [[1, a], 6, 1], [[1, {}], 6, 1], [[1, 2.5], 6, 1], \
         [[1 bsl 59, 1 bsl 80], 6, 1], [[1, 2], [], 1], [[1, 2], 6, []]]) || F <- [f, g]]",
        &["tier2_run_ahead:f/3", "tier2_run_ahead:g/3"],
    );
}

/// After the loop `A + 1` is the last operation that can leave the region (nothing after it
/// allocates), so the match position dies there, and the join wants the sum in its register. The
/// sum was built in that register before the overflow test: the exit wrote the sum back as the
/// position of `R`, and the baseline matched on from there.
#[test]
fn tier2_sum_does_not_overwrite_the_match_position_an_exit_writes_back() {
    assert_region_matches_erl(
        "tier2_dead_cursor",
        r"
-module(tier2_dead_cursor).
-export([f/3]).
f(<<B, R/bitstring>>, A, C) -> f(R, A bxor B, C);
f(<<>>, A, C) ->
    {P, Q} = case C of [X | Y] -> {Y, X}; _ -> {A + 1, C} end,
    if P =:= Q -> eq; true -> Q end.
",
        "tier2_proof_call:each(tier2_dead_cursor, f, [[<<1, 2, 3>>, (1 bsl 59) - 1, 3], \
         [<<1, 2, 3>>, 4, 5], [<<1, 2, 3>>, 4, [1 | 2]], [<<>>, (1 bsl 59) - 1, 3], \
         [<<1, 2, 3>>, a, 3], [<<1, 2:4>>, 1, 2]])",
        &["tier2_dead_cursor:f/3"],
    );
}

/// The start of the match moves to the loop's entry, which adds a re-execution point for the
/// clause that takes what is no bitstring. The region's trap counters were made for the points
/// from before: the addition's exit in that clause had none, and the compiler thread's index
/// past the end stopped the runtime.
#[test]
fn tier2_exit_of_the_clause_after_a_binary_loop_has_a_trap_counter() {
    assert_region_matches_erl(
        "tier2_late_point",
        r"
-module(tier2_late_point).
-export([f/2]).
f(<<_:8, T/bitstring>>, _) -> f(T, 0);
f(P, Q) -> {Q + 1, P}.
",
        "tier2_proof_call:each(tier2_late_point, f, [[<<1, 2, 3>>, 7], [<<1, 2:4>>, 7], \
         [[], (1 bsl 59) - 1], [x, 7], [x, a], [<<>>, (1 bsl 59) - 1], [<<>>, 1.5]])",
        &["tier2_late_point:f/2"],
    );
}

/// A traced loop over a short binary sends its match context: `copy_struct` copies the bits of
/// the window, which take fewer words than the match context. The size check of debug builds
/// asked for the words of the match context.
#[test]
fn traced_match_context_of_a_heap_binary_is_copied_as_its_window() {
    assert_region_matches_erl(
        "tier2_traced_context",
        r"
-module(tier2_traced_context).
-export([f/2, run/0]).
f(<<B, R/bitstring>>, A) -> f(R, A bxor B);
f(<<>>, A) -> A.
run() ->
    [calls(B, 0) || B <- [<<>>, <<1>>, <<1, 2, 3>>, <<1, 2, 3, 4, 5, 6, 7, 8, 9, 10>>]].
calls(Bin, A) ->
    Self = self(),
    Tracer = spawn(fun() -> collect(Self, []) end),
    erlang:trace_pattern({?MODULE, f, 2}, true, [local]),
    erlang:trace(Self, true, [call, {tracer, Tracer}]),
    V = f(Bin, A),
    erlang:trace(Self, false, [all]),
    erlang:trace_pattern({?MODULE, f, 2}, false, [local]),
    Ref = erlang:trace_delivered(Self),
    receive {trace_delivered, Self, Ref} -> ok end,
    Tracer ! done,
    receive {calls, Calls} -> {V, Calls} end.
collect(To, Acc) ->
    receive
        {trace, To, call, {_, f, As}} -> collect(To, [As | Acc]);
        done -> To ! {calls, lists:reverse(Acc)}
    end.
",
        "tier2_traced_context:run()",
        &["tier2_traced_context:f/2"],
    );
}

/// `bs_create_bin` collects with its own live count, so it scans the registers of `B` and of the
/// dead arguments too. The liveness counted only what the instruction reads: the region left its
/// match position, a raw bit count, in the register of `B`, and the collector took it for a list
/// (the skip of an odd number of bits gives the position that tag). `E` only reuses operands
/// already tested, so the region pays for storing the registers on x86-64 and AArch64.
#[test]
fn tier2_every_register_a_binary_construction_collects_with_holds_a_term() {
    assert_region_matches_erl(
        "tier2_live_prefix",
        r"
-module(tier2_live_prefix).
-export([f/5, run/0]).
f(<<_:600001, T/bitstring>>, _, A, C, _) -> f(T, 0, 0, C, A);
f(<<B, S:3/binary, T/bitstring>>, _, A, _, C) when is_integer(C) ->
    D = A + A,
    E = (A bxor C) + (A band C),
    L = case A - C of 2 -> 1; 0 -> D * B; _ -> B - 3 end,
    f(T, 0, 0, <<S/binary, (trunc(A))>>, bnot (L + (E band 7)));
f(P, X, _, Z, _) -> case Z of -1 -> 1; _ -> X - 1 end, P.
run() -> [f(binary:copy(<<17, 8, 94, 186>>, N), 2, 57, [], -5) || N <- [1, 10, 100000]].
",
        "tier2_live_prefix:run()",
        &["tier2_live_prefix:f/5"],
    );
}
