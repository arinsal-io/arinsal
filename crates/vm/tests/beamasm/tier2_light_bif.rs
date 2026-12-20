//! Beyond erts: light BIF calls inside tier-2 regions.
//!
//! A region calls a light BIF with the frame of the baseline instruction: a value comes back to
//! the region, every other path (trap, yield, raise, collection after the call, traced or
//! `save_calls` dispatch) uses the same emitted tail as the baseline fragment. Compares
//! against erl 29.1.1, per call in a fresh process: results, exceptions with stack traces,
//! reductions and collections, for BIFs that trap on long inputs (`lists:member/2`,
//! `lists:reverse/2`), raise (`atom_to_list/1`, `list_to_binary/1`), build large results that
//! ask for a collection after the call (`list_to_binary/1`, `integer_to_list/1`), loops over
//! many reduction slices (the call yields), and `call_count` on a BIF the region calls.
//!
//! Each loop walks a binary (the indices of its elements in a tuple, or the integers
//! themselves): a list walk around a light BIF call removes no work and stays baseline, a
//! binary match does. The compiler thread installs the regions (`tier2_sync`).

const SOURCE: &str = r#"
-module(tier2_light_bif).
-export([run/0, mem/4, rev/3, a2l/3, l2b/3, i2l/2, keep/2]).

%% `lists:member/2` traps on a long list.
mem(<<I:16, R/binary>>, T, L, N) ->
    mem(R, T, L, case lists:member(element(I, T), L) of true -> N + 1; false -> N end);
mem(<<>>, _, _, N) -> N.

%% `lists:reverse/2` traps on a long list; the accumulator stays in a Y register.
rev(<<N:16, R/binary>>, L, Acc) -> rev(R, L, Acc + hd(lists:reverse(L, [N])));
rev(<<>>, _, Acc) -> Acc.

%% `atom_to_list/1` raises `badarg` on a non-atom, with the caller's stack trace.
a2l(<<I:16, R/binary>>, T, Acc) -> a2l(R, T, [atom_to_list(element(I, T)) | Acc]);
a2l(<<>>, _, Acc) -> erlang:phash2(Acc).

%% `list_to_binary/1` builds off-heap or in a heap fragment; a large one asks for a collection.
l2b(<<_, R/binary>>, L, Acc) -> l2b(R, L, Acc + byte_size(list_to_binary(L)));
l2b(<<>>, _, Acc) -> Acc.

%% `integer_to_list/1` results kept in a list: the heap grows until it collects.
i2l(<<X:32, R/binary>>, Acc) -> i2l(R, [integer_to_list(X) | Acc]);
i2l(<<>>, Acc) -> erlang:phash2(Acc).

%% A value kept across the call in a Y register.
keep(<<X:32, R/binary>>, Acc) -> keep(R, [{X, erlang:phash2(X)} | Acc]);
keep(<<>>, Acc) -> lists:sum([H || {_, H} <- Acc]).

strip(St) ->
    [{M, F, A, proplists:get_value(line, Loc), proplists:get_value(error_info, Loc)}
     || {M, F, A, Loc} <- St].

call(F, Args) ->
    Self = self(),
    {Pid, Ref} = spawn_opt(fun() ->
        {reductions, R0} = process_info(self(), reductions),
        Res = try {ok, apply(?MODULE, F, Args)}
              catch C:E:St -> {C, E, strip(St)}
              end,
        {reductions, R1} = process_info(self(), reductions),
        {garbage_collection, G} = process_info(self(), garbage_collection),
        Self ! {self(), Res, {reductions, R1 - R0}, proplists:get_value(minor_gcs, G)}
    end, [monitor]),
    receive
        {Pid, Res, Reds, Gcs} ->
            receive {'DOWN', Ref, _, _, _} -> ok end,
            {F, Res, Reds, Gcs};
        {'DOWN', Ref, _, _, Why} ->
            {F, down, Why}
    end.

%% The indices of `Xs` in `list_to_tuple(Xs)`, as the binary the loops walk.
idx(Xs) -> << <<I:16>> || I <- lists:seq(1, length(Xs)) >>.

%% Integers as the binary the loops walk.
ints(Xs) -> << <<X:32>> || X <- Xs >>.

elems(Xs) -> [idx(Xs), list_to_tuple(Xs)].

%% `call_count` on `atom_to_list/1` while the region calls it (the traced dispatch).
counted() ->
    MFA = {erlang, atom_to_list, 1},
    1 = erlang:trace_pattern(MFA, true, [call_count]),
    R = call(a2l, elems(lists:duplicate(5000, abc)) ++ [[]]),
    {call_count, C} = erlang:trace_info(MFA, call_count),
    erlang:trace_pattern(MFA, false, [call_count]),
    {R, C}.

run() ->
    Long = lists:seq(1, 20000),
    Short = lists:seq(1, 50),
    Down = fun(N) -> << <<I:16>> || I <- lists:seq(N, 1, -1) >> end,
    Cases = [{mem, elems(lists:seq(1, 300, 7)) ++ [Long, 0]},
             {mem, elems([a, 3, b]) ++ [Short, 0]},
             {mem, elems(lists:seq(1, 20000)) ++ [Short, 0]},
             {rev, [Down(50), lists:seq(1, 5000), 0]}, {rev, [Down(20000), Short, 0]},
             {rev, [Down(3), foo, 0]},
             {a2l, elems([a, b, 1, c]) ++ [[]]},
             {l2b, [binary:copy(<<0>>, 300), lists:duplicate(3000, $x), 0]},
             {l2b, [binary:copy(<<0>>, 20000), "ab", 0]}, {l2b, [<<0, 0, 0>>, [a], 0]},
             {i2l, [ints(lists:seq(1, 10000)), []]},
             %% A truncated element ends the walk with `function_clause`.
             {i2l, [<<1:32, 2:32, 3:8>>, []]},
             {keep, [ints(lists:seq(1, 20000)), []]}],
    Calls = [call(F, Args) || {F, Args} <- Cases],
    %% The long call reaches dirty GC. beam_common.c::erts_dirty_process_main charges
    %% those reductions from elapsed time.
    {a2l, A2l, _Reds, Gcs} = call(a2l, elems(lists:duplicate(20000, abc)) ++ [[]]),
    {Calls, {a2l, A2l, Gcs}, counted()}.
"#;

/// Region light BIF calls match erl on results, exceptions, deterministic reductions,
/// and collections.
#[test]
fn tier2_light_bif_matches_erl() {
    crate::tier2_erl::Tier2Diff {
        sources: &[("tier2_light_bif", SOURCE)],
        flags: &[],
        hot: "[{tier2_light_bif, F, A} || {F, A} <- [{mem, 4}, {rev, 3}, {a2l, 3}, {l2b, 3}, \
              {i2l, 2}, {keep, 2}]]",
        expr: "tier2_light_bif:run()",
    }
    .assert_matches_erl(&[
        "tier2_light_bif:mem/4",
        "tier2_light_bif:rev/3",
        "tier2_light_bif:a2l/3",
        "tier2_light_bif:l2b/3",
        "tier2_light_bif:i2l/2",
        "tier2_light_bif:keep/2",
    ]);
}
