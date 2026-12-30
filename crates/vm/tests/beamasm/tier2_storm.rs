//! Beyond erts: exit-storm control of tier-2 regions.
//!
//! Three self loops whose region exits on every element once the data stops fitting its
//! speculation: a sum over floats and one over bignums (the shape of `lists:sum/2`: the typed
//! loop head's entry test fails on every call) and an integer loop fed a bignum mid-run (the
//! small addition traps, then the entry test). Each is driven until its region's traps cross
//! the limit: the region is unlinked, recompiled with less speculation, and when the region
//! without any storms too (its additions still trap) the function stays baseline. In two loops only
//! the range that the region assumed is wrong: they lose it and keep a region. Results equal
//! erl 29.1.1 all the way; on Arinsal the run also asserts the unlink and skip counters and
//! that no region is left installed. Waits are counter progress and `tier2_idle`, never time.

const STORM_SOURCE: &str = r#"
-module(tier2_storm).
-export([run/0, fsum/2, bsum/2, mix/2, below/2, wide/3]).

fsum([H | T], S) -> fsum(T, S + H);
fsum([], S) -> S.

bsum([H | T], S) -> bsum(T, S + H);
bsum([], S) -> S.

mix(0, Acc) -> Acc;
mix(N, Acc) when N =:= 5000 -> mix(N - 1, Acc + (1 bsl 70));
mix(N, Acc) -> mix(N - 1, Acc + N).

%% A counter that ends at zero, started below it: the loop ends at its second clause.
below(0, S) -> S;
below(N, S) when S > 60 -> {N, S};
below(N, S) -> below(N - 1, S + 1).

%% An offset with which some indexes are past the table: the guard fails for them.
wide([X | T], P, S)
  when element((X band 7) + P, {1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16}) > 3 ->
    wide(T, P, S + 1);
wide([_ | T], P, S) -> wide(T, P, S);
wide([], _, S) -> S.

arity(F) ->
    element(2, lists:keyfind(F, 1, [{fsum, 2}, {bsum, 2}, {mix, 2}, {below, 2}, {wide, 3}])).

tier2() ->
    try erts_debug:get_internal_state(tier2) of _ -> true catch error:badarg -> false end.

%% `{ExitStormUnlinks, ExitStormSkips, RemovesNoWorkSkips}`, node-wide.
counters() ->
    {_, _, _, _, Skips, Unlinks} = erts_debug:get_internal_state(tier2_regions),
    {proplists:get_value(exit_storm, Unlinks), proplists:get_value(exit_storm, Skips),
     proplists:get_value(removes_no_work, Skips)}.

installed(F) -> erts_debug:get_internal_state({tier2_installed, ?MODULE, F, arity(F)}).

%% Calls `F` until its storms ended: on Arinsal its region stormed and was unlinked, was
%% recompiled with less speculation, which stormed too, until the one without any left the
%% function baseline (one `exit_storm` skip): `Unlinks` storms in all. Each storm needs calls only: the recompile installs while
%% `F` keeps being called. Returns the result of one call, the same on every call; on Arinsal
%% it asserts the storm counts and that `F` stays baseline.
drive(false, F, Args, _) ->
    {F, apply(?MODULE, F, Args)};
drive(true, F, Args, Unlinks) ->
    true = installed(F),
    C0 = counters(),
    R = apply(?MODULE, F, Args),
    {F, drive(F, Args, R, C0, Unlinks, 0)}.

drive(F, _Args, _R, _C0, _, 4000) -> exit({budget_spent, F});
drive(F, Args, R, {U0, S0, N0} = C0, Unlinks, K) ->
    R = apply(?MODULE, F, Args),
    case counters() of
        {_, S, _} when S > S0 ->
            %% The skip is recorded under modification permission before the finisher releases
            %% it. Wait for that handoff before exercising the settled baseline.
            true = erts_debug:set_internal_state(code_mod_permission, true),
            true = erts_debug:set_internal_state(code_mod_permission, false),
            settled = settled(F, Args, R, 50),
            {U, FinalS, N} = counters(),
            {Unlinks, 1, 0} = {U - U0, FinalS - S0, N - N0},
            R;
        _ ->
            drive(F, Args, R, C0, Unlinks, K + 1)
    end.

%% After its storms the function stays baseline: more calls (enough to make it hot again)
%% install no region for it, once the compiler thread served what they queued.
settled(F, _Args, _R, 0) ->
    ok = erts_debug:get_internal_state(tier2_idle),
    case installed(F) of
        false -> settled;
        true -> {unsettled, F}
    end;
settled(F, Args, R, K) ->
    R = apply(?MODULE, F, Args),
    settled(F, Args, R, K - 1).

%% Calls `F` until the region whose range failed is unlinked, and again until the one that keeps
%% the types is installed: that one does not storm however often `F` is called.
lowered(false, F, Args) ->
    {F, apply(?MODULE, F, Args)};
lowered(true, F, Args) ->
    true = installed(F),
    {U0, S0, N0} = counters(),
    R = apply(?MODULE, F, Args),
    ok = until(F, Args, R, fun() -> element(1, counters()) =:= U0 + 1 end, 400000),
    ok = until(F, Args, R, fun() -> installed(F) end, 400000),
    [R = apply(?MODULE, F, Args) || _ <- lists:seq(1, 20000)],
    ok = erts_debug:get_internal_state(tier2_idle),
    {1, 0, 0} = begin {U, S, N} = counters(), {U - U0, S - S0, N - N0} end,
    true = installed(F),
    {F, R}.

until(F, _, _, _, 0) -> exit({budget_spent, F});
until(F, Args, R, Done, K) ->
    R = apply(?MODULE, F, Args),
    case Done() of
        true -> ok;
        false -> until(F, Args, R, Done, K - 1)
    end.

run() ->
    Tier2 = tier2(),
    Floats = [float(X) / 4 || X <- lists:seq(1, 20000)],
    Bigs = [(1 bsl 70) + X || X <- lists:seq(1, 20000)],
    [drive(Tier2, fsum, [Floats, 0], 2), drive(Tier2, bsum, [Bigs, 0], 2),
     drive(Tier2, mix, [20000, 0], 3),
     lowered(Tier2, below, [-3, 0]), lowered(Tier2, wide, [lists:seq(0, 63), 12, 0])].
"#;

/// The loops get their regions through the compiler thread. Three are driven until no region of
/// theirs is left, two until they have one that does not storm (asserted on Arinsal inside the
/// run), and every result equals erl's.
#[test]
fn tier2_exit_storms_unlink_then_recompile_with_less_speculation() {
    crate::tier2_erl::Tier2Diff {
        sources: &[("tier2_storm", STORM_SOURCE)],
        flags: &[],
        hot: "[{tier2_storm, fsum, 2}, {tier2_storm, bsum, 2}, {tier2_storm, mix, 2}, \
              {tier2_storm, below, 2}, {tier2_storm, wide, 3}]",
        expr: "tier2_storm:run()",
    }
    .assert_matches_erl(&[
        "tier2_storm:fsum/2",
        "tier2_storm:bsum/2",
        "tier2_storm:mix/2",
        "tier2_storm:below/2",
        "tier2_storm:wide/3",
    ]);
}
