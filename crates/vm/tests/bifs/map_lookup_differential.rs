//! Every position of every flatmap size, and the first HAMT sizes, through the BIFs that
//! search a map for a key.

use arinsal_difftest::{CallResult, RefErl};

const MODULE: &str = "map_lookup_differential";
const SOURCE: &str = r#"
-module(map_lookup_differential).
-export([run/0]).
run() ->
    Kinds = [fun(I) -> I end, fun(I) -> {k, I} end, fun(I) -> I * 1.5 end,
             fun(I) -> integer_to_binary(I) end, fun(I) -> (1 bsl 70) + I end],
    [[look(maps:from_list([{K(I), {v, I}} || I <- lists:seq(1, N)]),
           [K(I) || I <- lists:seq(0, N + 1)] ++ [a, 1.0, [], #{}, <<"1">>])
      || N <- lists:seq(0, 40)] || K <- Kinds]
     ++ [bad(X) || X <- [a, [], {1}, <<1>>, 1 bsl 70]].
look(M, Keys) ->
    [{maps:is_key(K, M), apply(erlang, is_map_key, [K, M]), maps:find(K, M),
      maps:get(K, M, none), map_get_of(K, M), maps:take(K, M) =:= error}
     || K <- Keys].
map_get_of(K, M) -> try apply(erlang, map_get, [K, M]) catch C:R -> {C, R} end.
bad(X) ->
    [try F(k, X) catch C:R:Stack ->
         [{Mod, Fun, A, Info} | _] = Stack,
         {C, R, Mod, Fun, A, proplists:get_value(error_info, Info)} end
     || F <- [fun maps:is_key/2, fun maps:find/2, fun maps:take/2, fun erlang:map_get/2]].
"#;

#[test]
fn map_lookups_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping map lookup differential test");
        return;
    };
    let beam = reference
        .compile_named(MODULE, SOURCE, &[])
        .expect("compile map lookup fixture");
    reference.load(MODULE, &beam).unwrap();
    let CallResult::Ok(expected) = reference.call(MODULE, "run", &[]) else {
        panic!("OTP map lookup fixture failed");
    };
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled(MODULE, "run", &[], 1)
        .expect("run map lookup fixture");
    similar_asserts::assert_eq!(expected, actual.term);
}
