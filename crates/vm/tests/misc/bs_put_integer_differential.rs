//! `bs_create_bin` integer segments that BeamAsm hands to `erts_bs_put_integer_be` /
//! `erts_bs_put_integer_le` (variable sizes) against OTP: every bit offset, both byte orders,
//! sizes 0..130, small and big, positive and negative values, and non-integers.

use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;

const MODULE: &str = "bs_put_integer_differential";
const SOURCE: &str = r#"
-module(bs_put_integer_differential).
-export([run/1]).
id(X) -> X.
capture(Fun) ->
    try Fun() of
        Value -> {ok, Value}
    catch
        error:Reason -> {error, Reason}
    end.
values() ->
    [0, 1, -1, 5, -6, 127, -128, 255, 256, -257, 16#7fffffff, -16#80000000,
     (1 bsl 59) - 1, -(1 bsl 59), 1 bsl 59, -(1 bsl 59) - 1, (1 bsl 64) - 1, -(1 bsl 64),
     (1 bsl 64) + 12345, -(1 bsl 64) - 54321, (1 bsl 100) + 16#123456789abcdef,
     -(1 bsl 127) + 3, 16#123456789abcdef0123456789abcdef, a, 1.5].
run(Sizes) ->
    [{V, Off, N,
      capture(fun() -> <<1:(id(Off)), (id(V)):(id(N))/big, 3:3>> end),
      capture(fun() -> <<1:(id(Off)), (id(V)):(id(N))/little, 3:3>> end),
      capture(fun() -> <<1:(id(Off)), (id(V)):(id(N))/signed-little, 5:5>> end)}
     || V <- values(), Off <- lists:seq(0, 7), N <- Sizes].
"#;

#[test]
fn integer_segments_match_erts() {
    let reference = RefErl::start().expect("OTP 29.1.1 reference");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let sizes: Vec<i64> = (0..=20)
        .chain([
            23, 24, 31, 32, 33, 40, 57, 63, 64, 65, 72, 100, 127, 128, 130,
        ])
        .collect();
    for chunk in sizes.chunks(6) {
        let list = arinsal_etf::OwnedTerm::list(
            chunk
                .iter()
                .map(|&n| arinsal_etf::OwnedTerm::Int(n))
                .collect(),
        );
        let CallResult::Ok(expected) = reference.call(MODULE, "run", std::slice::from_ref(&list))
        else {
            panic!("OTP integer segment run failed for {chunk:?}");
        };
        let mut heap = arinsal_term::ProcessHeap::with_words(256);
        let input = arinsal_term::from_owned(&list, &mut heap).expect("sizes list");
        let actual = vm.eval_scheduled(MODULE, "run", &[input], 1).unwrap();
        assert_eq!(actual.term, expected, "sizes {chunk:?}");
    }
}
