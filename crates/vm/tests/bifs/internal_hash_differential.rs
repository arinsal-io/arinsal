//! `make_internal_hash` against OTP. The value decides the order of maps with more than 32 keys,
//! so it has to be the same for every shape of a key. Exact equality decides whether a key is found.
use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;

const MODULE: &str = "internal_hash_differential";
// Atoms are left out: their hash depends on their place in the atom table.
const SOURCE: &str = r#"
-module(internal_hash_differential).
-export([binaries/0, tuples/0, map_order/0, nested/0, equality/0]).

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

%% Compound terms in every kind of parent: parts that wait at several levels, more of them than
%% the registers' array holds, and kinds of terms that continue in the walk with a stack.
nested() ->
    Leaves = [7, 1.5, -(1 bsl 70), <<"tenant">>, <<"a longer key of 26 bytes..">>, <<5:3>>, [], {}, #{},
              "text", #{1 => <<"one">>, 2 => [<<"x">>]},
              maps:from_list([{I, <<I>>} || I <- lists:seq(1, 40)])],
    [begin
         Terms = [{A, B}, {B, {A, B}}, {{A, B}, B}, {A, {B, {A, 1}}, B}, [A, B], [A | B], [[A, B] | A], {[A], [B, A]},
                  #{1 => A, 2 => B}, #{1 => {A, B}, 2 => [B | A], 3 => B}, {#{{1, A} => B}, A},
                  list_to_tuple(lists:duplicate(63, A) ++ [B]), list_to_tuple(lists:duplicate(64, B) ++ [A]),
                  list_to_tuple(lists:duplicate(80, A) ++ [B]), {A, list_to_tuple(lists:duplicate(64, B))},
                  maps:from_list([{{I, A}, B} || I <- lists:seq(1, 32)]),
                  {B, maps:from_list([{I, A} || I <- lists:seq(1, 32)])},
                  lists:foldl(fun(I, T) -> {I, B, T, A} end, A, lists:seq(1, 40)),
                  lists:foldl(fun(_, T) -> [T | B] end, A, lists:seq(1, 40))],
         [hash(T) || T <- Terms]
     end || A <- Leaves, B <- Leaves].

%% Copies are equal, and a change at one place, down to one bit, is seen.
equality() ->
    rand:seed(exsss, {24, 12, 26}),
    [begin
         Term = term(rand:uniform(5)),
         Copy = binary_to_term(term_to_binary(Term)),
         Other = change(Term),
         {Term =:= Copy, Copy =:= Other, Term == Other, Other =:= Other,
          ets_hit(Term, Copy), ets_hit(Term, Other)}
     end || _ <- lists:seq(1, 4000)].

ets_hit(Key, Lookup) ->
    Tab = ets:new(t, [set]),
    ets:insert(Tab, {Key}),
    Hit = ets:member(Tab, Lookup),
    ets:delete(Tab),
    persistent_term:put({equality, Key}, 1),
    Hit = persistent_term:get({equality, Lookup}, 0) =:= 1,
    persistent_term:erase({equality, Key}),
    Hit.

pick(L) -> lists:nth(rand:uniform(length(L)), L).

bits() ->
    N = rand:uniform(70) - 1,
    B = rand:bytes(N + 9),
    Bits = 8 * N + rand:uniform(8) - 1,
    Skip = rand:uniform(8) - 1,
    case rand:uniform(5) of
        1 -> <<X:N/binary, _/binary>> = B, X;
        2 -> <<_, X:N/binary, _/binary>> = B, X;
        3 -> <<_:Skip, X:N/binary, _/bitstring>> = B, X;
        4 -> <<_:Skip, X:Bits/bitstring, _/bitstring>> = B, X;
        5 -> binary:copy(binary:part(B, 0, N))
    end.

term(D) when D =< 0 ->
    case rand:uniform(8) of
        1 -> rand:uniform(100000);
        2 -> pick([a, b, 0.0, -0.0, 0, 1, 1.0]);
        3 -> rand:uniform();
        4 -> -rand:uniform(1 bsl 70);
        5 -> [];
        _ -> bits()
    end;
term(D) ->
    Sub = fun() -> term(D - rand:uniform(5)) end,
    Some = fun(N) -> [Sub() || _ <- lists:seq(1, rand:uniform(N))] end,
    case rand:uniform(7) of
        1 -> Some(5);
        2 -> list_to_tuple(Some(6));
        3 -> maps:from_list([{Sub(), Sub()} || _ <- lists:seq(1, rand:uniform(8))]);
        4 -> list_to_tuple([term(0) || _ <- lists:seq(1, rand:uniform(80))]);
        5 -> maps:from_list([{term(0), term(0)} || _ <- lists:seq(1, rand:uniform(50))]);
        6 -> [rand:uniform(300) - 1 || _ <- lists:seq(1, rand:uniform(12))] ++ Sub();
        7 -> {Sub(), Sub()}
    end.

change(T) when is_tuple(T), tuple_size(T) > 0 ->
    I = rand:uniform(tuple_size(T)),
    setelement(I, T, change(element(I, T)));
change([H | T]) -> case rand:uniform(2) of 1 -> [change(H) | T]; 2 -> [H | change(T)] end;
change(M) when map_size(M) > 0 -> K = pick(lists:sort(maps:keys(M))), M#{K := change(maps:get(K, M))};
change(B) when bit_size(B) > 0 ->
    P = rand:uniform(bit_size(B)) - 1,
    <<A:P/bitstring, X:1, R/bitstring>> = B,
    case rand:uniform(3) of
        1 -> <<A/bitstring, (1 - X):1, R/bitstring>>;
        2 -> <<A/bitstring, X:1>>;
        3 -> <<A/bitstring, X:1, R/bitstring>>
    end;
change(1) -> 1.0;
change(0.0) -> pick([0, 0.0, -0.0]);
change(I) when is_integer(I) -> I + rand:uniform(2) - 1;
change(X) -> X.

map_order() ->
    [maps:keys(maps:from_list([{Key(I), I} || I <- lists:seq(1, 200)]))
     || Key <- [fun(I) -> {I, I * 3} end, fun(I) -> {bytes(I rem 40), I} end,
                fun(I) -> <<(bytes(I rem 24))/binary, I:16>> end, fun(I) -> {{I}, 1} end]].
"#;

#[test]
fn internal_hash_and_equality_match_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    for function in ["binaries", "tuples", "map_order", "nested", "equality"] {
        let expected = reference.call(MODULE, function, &[]);
        let actual = vm
            .eval_scheduled(MODULE, function, &[], 1)
            .unwrap_or_else(|error| panic!("{function}: {error}"));
        assert_eq!(expected, CallResult::Ok(actual.term), "{function}");
    }
}
