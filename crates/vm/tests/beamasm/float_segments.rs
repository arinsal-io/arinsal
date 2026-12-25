//! Fixed-size float and integer segments read from a binary at any bit offset
//! (docs/runtime/binary-floats.md), against OTP 29.1.1: every size and byte order, NaN, infinity,
//! subnormal and rounding cases, fields that are too short, and where the match goes on after a
//! field was refused.

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::Term;

/// The segments read alone; `READS` in the source has a clause for each.
const SEGMENTS: [&str; 20] = [
    "64/float",
    "64/float-little",
    "64/float-native",
    "32/float",
    "32/float-little",
    "32/float-native",
    "16/float",
    "16/float-little",
    "16/float-native",
    "32/float-unit:2",
    "16/float-little-unit:2",
    "8/float-native-unit:4",
    // Units that share bits with the flags in the operand of `i_bs_get_float2`.
    "8/float-unit:2",
    "1/float-unit:16",
    "64/little",
    "64",
    "32/signed-little",
    "32",
    "16/native-signed",
    "64/signed",
];

const SOURCE: &str = r#"
-module(float_segments).
-compile(nowarn_deprecated_catch).
-export([run/1]).

READS
%% A refused field leaves the match where it was for the next clause.
read(20, <<F:64/float, R/bits>>) -> {f64, F, bit_size(R)};
read(20, <<F:32/float-little, R/bits>>) -> {f32, F, bit_size(R)};
read(20, <<F:16/float, R/bits>>) -> {f16, F, bit_size(R)};
read(20, <<I:9, R/bits>>) -> {int, I, bit_size(R)};
read(21, <<A:64/float-little, B:32/float, C:5, D:64/float, R/bits>>) -> {A, B, C, D, R};
read(22, <<S:3, F:S/float-unit:16, R/bits>>) -> {S, F, R};
read(23, <<F:32/float-little, G:F/binary, R/bits>>) -> {F, G, R};
read(24, B) -> loop(B, [], 0.0);
read(25, B) -> loop32(B, 1.0);
read(_, _) -> nomatch.

%% The floats are the only garbage: collections move the match context and the sum.
loop(<<F:64/float-little, R/bits>>, L, _) -> loop(R, [F | L], F);
loop(<<F:64/float, R/bits>>, L, S) -> loop(R, [{F, S} | L], S);
loop(<<_:7, R/bits>>, L, S) -> loop(R, L, S);
loop(R, L, S) -> {R, S, L}.

loop32(<<F:32/float-native, R/bits>>, S) when F < S -> loop32(R, F);
loop32(<<F:32/float-big, R/bits>>, S) -> [F | loop32(R, S)];
loop32(<<_:1, R/bits>>, S) -> loop32(R, S);
loop32(<<>>, S) -> [S].

%% Words around the edges of binary16, binary32 and binary64 in both byte orders.
edges() ->
    list_to_tuple([V || W <- [0, 1, 16#7f, 16#80, 16#3ff, 16#400, 16#7bff, 16#7c00, 16#7c01, 16#7e00, 16#7fff],
                        V <- edge(W)]).
edge(W) ->
    [<<W:16>>, <<W:16/little>>, <<(W bor 16#8000):16>>, <<W:16, 0:16>>, <<W:16, -1:16>>, <<0:16, W:16/little>>,
     <<W:16, 0:48>>, <<W:16, -1:48>>, <<0:48, W:16/little>>, <<-1:48, W:16/little>>,
     <<16#7f800000:32>>, <<16#7f7fffff:32>>, <<16#ff800000:32/little>>, <<16#7fc00000:32>>, <<16#7f800001:32/little>>,
     <<16#7ff0000000000000:64>>, <<16#7fefffffffffffff:64>>, <<16#fff0000000000000:64/little>>,
     <<16#7ff8000000000000:64>>, <<16#7ff0000000000001:64/little>>, <<16#000fffffffffffff:64>>, <<1.5:32/float>>,
     <<1.5:64/float-little>>, <<-0.0:64/float>>, <<-0.0:32/float-little>>].

run(Seed) ->
    Self = self(),
    {P, M} = spawn_monitor(fun() -> Self ! {self(), steps(5000, edges(), rand:seed_s(exsss, Seed), [])} end),
    receive {P, R} -> R; {'DOWN', M, _, _, Why} -> Why end.

steps(0, _, _, Acc) -> lists:reverse(Acc);
steps(N, Edges, S0, Acc) ->
    {Skip, S1} = rand:uniform_s(9, S0),
    {Parts, S2} = parts(4, Edges, S1),
    {Bytes, S3} = rand:bytes_s(8, S2),
    {Tail, S4} = rand:uniform_s(65, S3),
    B0 = <<0:Skip, Parts/bits, Bytes/bits>>,
    <<_:Skip, B1/bits>> = B0,
    <<Short:(bit_size(B1) - Tail + 1)/bits, _/bits>> = B1,
    %% Each of them alone, then a whole binary whose match starts at bit 0.
    Results = [catch read(Op, B) || B <- [B1, Short, <<Parts/bits>>, <<Short/bits>>], Op <- lists:seq(0, 25)],
    Shown = case N rem 64 of 0 -> Results; _ -> erlang:phash2(Results) end,
    steps(N - 1, Edges, S4, [Shown | Acc]).

parts(0, _, S) -> {<<>>, S};
parts(N, Edges, S0) ->
    {I, S1} = rand:uniform_s(tuple_size(Edges) * 2, S0),
    {Part, S2} = case I =< tuple_size(Edges) of
        true -> {element(I, Edges), S1};
        false -> {R, S} = rand:uniform_real_s(S1), {<<(R * 1000 - 500):64/float-little>>, S}
    end,
    {Rest, S3} = parts(N - 1, Edges, S2),
    {<<Part/bits, Rest/bits>>, S3}.
"#;

#[test]
fn random_fixed_size_segments() {
    let reads = SEGMENTS
        .iter()
        .enumerate()
        .map(|(n, segment)| format!("read({n}, <<F:{segment}, R/bits>>) -> {{F, bit_size(R)}};\n"));
    let source = SOURCE.replace("READS", &reads.collect::<String>());
    let reference = RefErl::start().expect("OTP");
    let beam = reference
        .compile_named("float_segments", &source, &[])
        .expect("compile");
    reference.load("float_segments", &beam).expect("load");
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load in the VM");
    for seed in [1, 29] {
        let expected = reference.call("float_segments", "run", &[OwnedTerm::integer(seed.into())]);
        let actual = vm
            .eval_scheduled("float_segments", "run", &[Term::small(seed).unwrap()], 2)
            .unwrap_or_else(|error| panic!("seed {seed}: {error}"));
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term), "seed {seed}");
    }
}
