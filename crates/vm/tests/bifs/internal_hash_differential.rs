//! `make_internal_hash` against OTP. The value decides the order of maps with more than 32 keys,
//! so it has to be the same for every shape of a key.
use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;

const MODULE: &str = "internal_hash_differential";
// Atoms are left out: their hash depends on their place in the atom table.
const SOURCE: &str = r#"
-module(internal_hash_differential).
-export([binaries/0, tuples/0, map_order/0]).

hash(Term) ->
    erts_debug:set_internal_state(available_internal_state, true),
    erts_debug:get_internal_state({internal_hash, Term}).

bytes(N) -> << <<((I * 151 + N * 7 + 131) band 255)>> || I <- lists:seq(1, N) >>.

%% Every length of the last block, at byte and bit offsets, with and without a partial byte.
binaries() ->
    [begin
         B = bytes(N),
         <<_:3, Shifted:N/binary, Bits/bitstring>> = <<5:3, B/binary, 9:5>>,
         <<_, Tail/binary>> = <<7, B/binary>>,
         {N, hash(B), hash(Shifted), hash(Tail), hash(<<B/binary, Bits/bitstring>>), hash({B}),
          hash({Shifted, N, B})}
     end || N <- lists:seq(0, 100)].

%% A compound element at every position, alone and followed by others.
tuples() ->
    Compound = [{}, {1, 2}, {1, {2, <<"x">>}}, [], [1, 2], "text", [[1 | 2]], 1.5, 1 bsl 70, <<"tenant">>,
                <<>>, #{}, #{1 => <<"one">>, {2} => [3]}],
    [begin
         Small = list_to_tuple([I * 977 - 5000 || I <- lists:seq(1, Arity)]),
         {Arity, hash(Small),
          [{hash(setelement(I, Small, C)), hash([setelement(I, Small, C)]),
            hash(list_to_tuple([if J >= I -> C; true -> J end || J <- lists:seq(1, Arity)]))}
           || I <- lists:seq(1, Arity), C <- Compound]}
     end || Arity <- lists:seq(0, 9) ++ [20]].

map_order() ->
    [maps:keys(maps:from_list([{Key(I), I} || I <- lists:seq(1, 200)]))
     || Key <- [fun(I) -> {I, I * 3} end, fun(I) -> {bytes(I rem 40), I} end,
                fun(I) -> <<(bytes(I rem 24))/binary, I:16>> end, fun(I) -> {{I}, 1} end]].
"#;

#[test]
fn internal_hash_of_binaries_and_tuples_matches_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    for function in ["binaries", "tuples", "map_order"] {
        let expected = reference.call(MODULE, function, &[]);
        let actual = vm
            .eval_scheduled(MODULE, function, &[], 1)
            .unwrap_or_else(|error| panic!("{function}: {error}"));
        assert_eq!(expected, CallResult::Ok(actual.term), "{function}");
    }
}
