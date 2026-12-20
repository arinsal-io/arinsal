//! Beyond erts: a stack trace saved while a tier-2 region raised, built after the region was
//! unlinked and freed.
//!
//! erts raises with a PC in module code (`emit_raise_exception(Label I, ...)`), so a saved
//! trace stays valid while the module is loaded. A region raises with the PC of its baseline
//! instruction in the same way, so the trace built after the region's memory is gone still has
//! every frame. `f/2` raises `badarith` from its region's arithmetic and `g/3` `badarg` from its
//! region's binary construction; `t/3` saves the trace, unlinks the region in an `after` clause
//! (a call-count breakpoint) and waits until its memory is freed, then builds the trace.
//!
//! Compared against erl 29.1.1.

const SOURCE: &str = r#"-module(region_stacktrace).
-export([run/0, f/2, g/3, t/3]).

%% `badarith` from the region's arithmetic.
f([{A, B} | Rest], Acc) -> f(Rest, [A + B | Acc]);
f([], Acc) -> Acc.

%% `badarg` from the region's binary construction (an opaque `bs_create_bin`).
g(0, _, Acc) -> Acc;
g(N, X, Acc) -> g(N - 1, X, [<<N:16, X:8>> | Acc]).

%% The live region allocations of the node (none in erl).
regions() ->
    case tier2_sync:runtime() of
        erts -> 0;
        tier2 -> element(1, erts_debug:get_internal_state(tier2_regions))
    end.

%% Until fewer regions than `Before` are allocated: the unlinked region's memory is freed.
freed(0) -> ok;
freed(Before) ->
    case regions() < Before of
        true -> ok;
        false -> receive after 1 -> freed(Before) end
    end.

t(Fun, Args, Unlink) ->
    try
        try apply(?MODULE, Fun, Args)
        after
            case Unlink of
                true ->
                    MFA = {?MODULE, Fun, length(Args)},
                    Before = case tier2_sync:runtime() of
                                 erts -> 0;
                                 tier2 ->
                                     true = erts_debug:get_internal_state(
                                         {tier2_installed, ?MODULE, Fun, length(Args)}),
                                     regions()
                             end,
                    erlang:trace_pattern(MFA, true, [call_count]),
                    erlang:trace_pattern(MFA, false, [call_count]),
                    freed(Before);
                false -> ok
            end
        end
    catch C:R:S ->
        {C, R, [{M, F, A, proplists:get_value(line, L), proplists:get_value(error_info, L)}
                || {M, F, A, L} <- S, M =:= ?MODULE orelse M =:= erlang]}
    end.

run() ->
    Live = [t(f, [[{1, 2}, {a, 1}], []], false), t(g, [3, foo, []], false)],
    Freed = [t(f, [[{1, 2}, {a, 1}], []], true), t(g, [3, foo, []], true)],
    {Live, Freed}.
"#;

/// The trace of an exception raised in a region keeps the region's frame, with its line and
/// error info, after the region is unlinked and its memory freed.
#[test]
fn region_raise_trace_survives_region_free_matches_erl() {
    crate::tier2_erl::Tier2Diff {
        sources: &[("region_stacktrace", SOURCE)],
        flags: &[],
        hot: "[{region_stacktrace, f, 2}, {region_stacktrace, g, 3}]",
        expr: "region_stacktrace:run()",
    }
    .assert_matches_erl(&["region_stacktrace:f/2", "region_stacktrace:g/3"]);
}
