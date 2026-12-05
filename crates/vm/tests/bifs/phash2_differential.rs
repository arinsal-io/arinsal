use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;

const MODULE: &str = "phash2_mixed_test";
const SOURCE: &str = r#"
-module(phash2_mixed_test).
-export([hashes/0]).

hashes() ->
    Small = {ok, 42, [a, b]},
    Flat = #{alpha => -(1 bsl 170), 42 => -0.0, <<1, 2, 3>> => [17, 18 | tail]},
    Hamt = maps:from_list([{I, {I / 7, I bsl 100, <<I:16>>}}
                           || I <- lists:seq(1, 100)]),
    Long = list_to_tuple(lists:duplicate(50000, {Small, Flat, <<5:3>>})),
    [{erlang:phash2(T), erlang:phash2(T, 1 bsl 32), erlang:phash2(T, 1009)}
     || T <- [Small, Flat, Hamt, Long]].
"#;

#[test]
fn phash2_mixed_terms_and_trapped_tuple_match_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let CallResult::Ok(expected) = reference.call(MODULE, "hashes", &[]) else {
        panic!("OTP phash2 failed");
    };

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled(MODULE, "hashes", &[], 1).unwrap();
    assert_eq!(expected, actual.term);
}
