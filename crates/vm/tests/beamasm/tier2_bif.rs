//! Beyond erts: guard BIFs and `element/2` inside tier-2 regions.
//!
//! Runs functions that call BIFs in installed regions and compares, against erl
//! 29.1.1, results, exceptions with stack traces and the reductions each call charges, for: guard
//! BIFs failing to their fail label (`badarg` inside a guard), body BIFs raising (`binary_part/3`,
//! `float/1`, `element/2` out of range or on a non-tuple) with the baseline's stack trace, loops
//! calling BIFs over many reduction slices (the loop head yields mid-region), loops whose BIF
//! results fill the heap until it collects (guard BIFs build in heap fragments), and a region
//! reading only literals of the module's literal area (`element/2` of a literal tuple). The compiler
//! thread installs the regions (`tier2_sync`).

const BIF_SOURCE: &str = r#"
-module(tier2_bif).
-export([run/0, parts/3, gpart/2, glit/2, sumel/3, lit/2, fl/2, gel/2,
         sizes/2, cached/2, typed/2, typedb/2]).

%% A body `binary_part/3` (`i_bif3`, no fail label) per iteration: a bad length raises from
%% the baseline at its own instruction.
parts(Bin, N, Acc) when N > 0 -> parts(Bin, N - 1, [binary_part(Bin, N, -1) | Acc]);
parts(_, _, Acc) -> Acc.

%% A guard `binary_part/3`: `badarg` (a binary shorter than 2) takes the clause's fail label.
gpart([B | Bs], N) when is_binary(B), binary_part(B, 0, 2) =:= <<"ab">> -> gpart(Bs, N + 1);
gpart([B | Bs], N) when is_binary(B) -> gpart(Bs, N + 2);
gpart([_ | Bs], N) -> gpart(Bs, N + 3);
gpart([], N) -> N.

%% Guard `element/2` and `tuple_size/1` on terms that may be no tuple.
glit([T | Ts], N) when element(2, T) =:= x -> glit(Ts, N + 1);
glit([_ | Ts], N) -> glit(Ts, N);
glit([], N) -> N.

%% `element/2` with a dynamic index into a tuple whose arity the region knows only at run time.
sumel(T, I, S) when I > 0 -> sumel(T, I - 1, S + element(I, T));
sumel(_, _, S) -> S.

%% `element/2` of a literal tuple (the module's literal area): the index range alone decides.
lit(0, S) -> S;
lit(N, S) -> lit(N - 1, S + element(N rem 8 + 1, {1, 2, 3, 5, 8, 13, 21, 34})).

%% A body `float/1` (`i_bif1`): a non-number raises `badarg`.
fl([X | Xs], Acc) -> fl(Xs, [float(X) | Acc]);
fl([], Acc) -> Acc.

%% A guard element out of range is a guard failure.
gel([T | Ts], N) when element(3, T) > 0 -> gel(Ts, N + 1);
gel([_ | Ts], N) -> gel(Ts, N);
gel([], N) -> N.

%% Guard BIFs that never fail (`nofail_bif`) and sizes. `byte_size/1` and `bit_size/1` leave
%% the region for the baseline on every iteration, so the loop removes no work and stays
%% baseline.
sizes([B | Bs], S) -> sizes(Bs, S + byte_size(B) + bit_size(B));
sizes([], S) -> S.

%% Two body BIFs whose result the next baseline instruction reads from the machine register
%% the baseline's register cache left it in: an exit at the type test re-enters there.
cached([{X, Y} | Xs], N) when (X /= -7) xor false, is_binary(Y) -> cached(Xs, N + 1);
cached([_ | Xs], N) -> cached(Xs, N + 2);
cached([], N) -> N.

%% BIF results typed from the BIF's name (`ubif2mfa`): `abs/1` of an integer, `round/1` and
%% `tuple_size/1` are integers, so the additions after them start from known types; a bignum or
%% a float still takes the generic path.
typed([X | Xs], S) when is_integer(X) -> typed(Xs, S + abs(X) - 1);
typed([X | Xs], S) when is_float(X) -> typed(Xs, S + round(X) + tuple_size({X, S}));
typed([], S) -> S.

%% `binary_part/3` typed as a binary before `byte_size/1`, which keeps the loop baseline.
typedb([X | Xs], S) -> typedb(Xs, S + byte_size(binary_part(X, 1, 2)));
typedb([], S) -> S.

strip(St) -> [{M, F, A, proplists:get_value(line, Loc)} || {M, F, A, Loc} <- St].

%% One call in a fresh process: its result or exception and the reductions it charged.
call(F, Args) ->
    Self = self(),
    {Pid, Ref} = spawn_opt(fun() ->
        {reductions, R0} = process_info(self(), reductions),
        Res = try {ok, apply(?MODULE, F, Args)}
              catch C:E:St -> {C, E, strip(St)}
              end,
        {reductions, R1} = process_info(self(), reductions),
        Self ! {self(), Res, {reductions, R1 - R0}}
    end, [monitor]),
    receive
        {Pid, Res, Reds} ->
            receive {'DOWN', Ref, _, _, _} -> ok end,
            {F, Res, Reds};
        {'DOWN', Ref, _, _, Why} ->
            {F, down, Why}
    end.

run() ->
    B = list_to_binary([X rem 256 || X <- lists:seq(1, 3000)]),
    Abs = [binary:part(<<"abxab">>, I rem 5, 5 - I rem 5) || I <- lists:seq(1, 10000)],
    T = list_to_tuple(lists:seq(1, 500)),
    Ts = [{a, x}, {b, y}, foo, {c}, {d, x, 1}, [], {e, x} | lists:duplicate(5000, {f, x})],
    Cases = [{parts, [B, 2999, []]}, {parts, [B, 3000, []]}, {parts, [B, 10, []]},
             {parts, [<<>>, 1, []]}, {parts, [foo, 3, []]}, {parts, [B, 0, []]},
             {gpart, [[<<"ab">>, <<"a">>, <<>>, x, <<"abx">>, <<"xab">> | Abs], 0]},
             {gpart, [[<<"ab">> | x], 0]},
             {glit, [Ts, 0]}, {glit, [[{a, x}, 3, {}, "ab"], 0]},
             {sumel, [T, 500, 0]}, {sumel, [T, 501, 0]}, {sumel, [{1, 2, 3}, 3, 0]},
             {sumel, [foo, 2, 0]}, {sumel, [T, 600, 0]}, {sumel, [{a}, 1, 0]},
             {lit, [100000, 0]}, {lit, [7, 0]},
             {fl, [lists:seq(1, 20000), []]}, {fl, [[1, 2.5, 3], []]}, {fl, [[1, a, 3], []]},
             {fl, [[1 bsl 80, 1], []]},
             {gel, [[{1, 2, 3}, {1, 2}, x, {1, 2, -1}, {1, 2, a} | lists:duplicate(3000, {0, 0, 1})], 0]},
             {sizes, [[B, <<1:3>>, <<>>, B], 0]}, {sizes, [[B, x], 0]},
             {cached, [[{B, B}, {-7, B}, x, {<<"ab">>, 3}, {3, <<"ab">>}
                        | lists:duplicate(3000, {<<"c">>, <<"c">>})], 0]},
             {cached, [[{<<"c">>, <<"c">>} | y], 0]},
             {typed, [lists:seq(-3000, 3000) ++ [1.5, -2.5, 1 bsl 70, -(1 bsl 64), B], 0]},
             {typed, [[2.0e18, 3.7, 1 bsl 59, (1 bsl 59) - 1, -(1 bsl 59)], 1 bsl 58]},
             {typed, [[atom], 0]},
             {typedb, [[<<"abcd">>, <<"x">>], 0]}, {typedb, [[atom], 0]}],
    [call(F, Args) || {F, Args} <- Cases].
"#;

/// Region BIF calls equal erl on results, exceptions, stack traces and reductions.
#[test]
fn tier2_bif_matches_erl() {
    crate::tier2_erl::Tier2Diff {
        sources: &[("tier2_bif", BIF_SOURCE)],
        flags: &[],
        hot: "[{tier2_bif, F, A} || {F, A} <- [{parts, 3}, {gpart, 2}, {glit, 2}, {sumel, 3}, \
              {lit, 2}, {fl, 2}, {gel, 2}, {sizes, 2}, {cached, 2}, {typed, 2}, {typedb, 2}]]",
        expr: "tier2_bif:run()",
    }
    .assert_matches_erl(&[
        "tier2_bif:parts/3",
        "tier2_bif:gpart/2",
        "tier2_bif:glit/2",
        "tier2_bif:sumel/3",
        "tier2_bif:lit/2",
        "tier2_bif:fl/2",
        "tier2_bif:gel/2",
        "tier2_bif:cached/2",
        "tier2_bif:typed/2",
    ]);
}
