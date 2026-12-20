//! Beyond erts: the tier-2 register file. A self-recursive loop keeps eleven values live across a
//! `=:=` whose slow path calls out (the values stay in registers and the call saves them), across a
//! heap test whose collection runs with the values as roots, and across arithmetic whose overflow
//! exits to the baseline. Compared against erl 29.1.1, per call in a fresh process: the result, the
//! reductions charged, `heap_size`, `stack_size` and `minor_gcs` after it. A second loop keeps them
//! live across `element/2`, whose emitter writes the scratch registers it declares
//! (`TIER2_ELEMENT_CLOBBER`).

const SOURCE: &str = r#"
-module(tier2_regfile).
-export([run/0, wide/11, welt/11]).

%% Eleven values live across `X =:= K` (K a tuple or a binary: the comparison calls out when X
%% is boxed too), across the tuple and cons the heap test covers, and across the `+ 1`s that
%% leave the small range near `1 bsl 59`.
wide([], _K, A, B, C, D, E, F, G, H, Acc) -> {A, B, C, D, E, F, G, H, Acc};
wide([X | T], K, A, B, C, D, E, F, G, H, Acc) ->
    Eq = if X =:= K -> 1; true -> 0 end,
    wide(T, K, B + 1, C + 1, D + 1, E + 1, F + 1, G + 1, H + Eq, A + 1, [{X, Eq} | Acc]).

%% Ten values held in registers across `element/2` of a tuple from the list (a position out of range or
%% no tuple fails to the baseline's `badarg`).
welt([], _K, A, B, C, D, E, F, G, H, Acc) -> {A, B, C, D, E, F, G, H, Acc};
welt([X | T], K, A, B, C, D, E, F, G, H, Acc) ->
    S = A + B + C + D + E + F + G + H,
    El = element(K + (A band 1), X),
    welt(T, K, B + 1, C + 1, D + 1, E + 1, F + 1, G + 1, H + 1, A + 1, Acc + El + (S band 7)).

shape({ok, T}) -> {ok, setelement(9, T, erlang:phash2(element(9, T)))};
shape(Res) -> Res.

call(Args) -> call(wide, Args).
call(Fun, Args) ->
    Self = self(),
    {Pid, Ref} = spawn_opt(fun() ->
        {reductions, R0} = process_info(self(), reductions),
        Res = try {ok, apply(?MODULE, Fun, Args)} catch C:E -> {C, E} end,
        [{reductions, R1}, {heap_size, Hs}, {stack_size, S}, {garbage_collection, G}] =
            process_info(self(), [reductions, heap_size, stack_size, garbage_collection]),
        %% The accumulator's hash after the measurement: `phash2/1` of a long list traps on
        %% the slice's remaining reductions, which erl does not make deterministic.
        Self ! {self(), shape(Res), {reductions, R1 - R0}, Hs, S, proplists:get_value(minor_gcs, G)}
    end, [monitor]),
    receive
        {Pid, Res, Reds, Hs, S, Gcs} ->
            receive {'DOWN', Ref, _, _, _} -> ok end,
            {Res, Reds, Hs, S, Gcs};
        {'DOWN', Ref, _, _, Why} -> {down, Why}
    end.

run() ->
    Max = (1 bsl 59) - 1,
    K = {key, 7},
    Bin = <<"key">>,
    Mixed = [case I rem 5 of
                 0 -> {key, 7};
                 1 -> {key, I};
                 2 -> I;
                 3 -> <<"key">>;
                 _ -> [I]
             end || I <- lists:seq(1, 4000)],
    Small = lists:seq(1, 4000),
    Z = [0, 0, 0, 0, 0, 0, 0, 0],
    Cases = [[Mixed, K | Z], [Mixed, Bin | Z], [Small, K | Z], [Small, 17 | Z],
             %% The `+ 1`s overflow mid-loop: the region exits, the baseline goes on in bignums.
             [Mixed, K | [Max - 2000, 1, Max - 100, 2, 3, 4, 5, Max - 3990]],
             [Mixed, K, a, 0, 0, 0, 0, 0, 0, 0],
             [[{key, 7} | foo], K | Z]],
    Tuples = [{I, I * 2, I * 3} || I <- lists:seq(1, 4000)],
    Welt = [call(welt, A ++ [0]) || A <- [[Tuples, 1 | Z], [Tuples, 2 | Z], [Tuples, 3 | Z],
                                          [Tuples ++ [foo], 1 | Z]]],
    %% The accumulator, `[]`, is the eleventh argument.
    [call(A ++ [[]]) || A <- Cases] ++ Welt.
"#;

/// The loops, installed by the compiler thread, equal erl on results, exceptions, reductions,
/// heap and stack sizes and collections.
#[test]
fn tier2_register_file_loop_matches_erl() {
    crate::tier2_erl::Tier2Diff {
        sources: &[("tier2_regfile", SOURCE)],
        flags: &[],
        hot: "[{tier2_regfile, wide, 11}, {tier2_regfile, welt, 11}]",
        expr: "tier2_regfile:run()",
    }
    .assert_matches_erl(&["tier2_regfile:wide/11", "tier2_regfile:welt/11"]);
}
