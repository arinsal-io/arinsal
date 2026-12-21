//! `bs_create_bin` binary segments (`erts_bs_put_binary`, `erts_bs_put_binary_all`,
//! `beam_jit_bs_put_binary_all`) against OTP: aligned and unaligned destinations and sources,
//! empty sources, sized segments, unit failures, heap, off-heap and sub-binary sources.

use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;

const MODULE: &str = "bs_put_binary_differential";
const SOURCE: &str = r#"
-module(bs_put_binary_differential).
-export([run/0]).
id(X) -> X.
capture(Fun) ->
    try Fun() of
        Value -> {ok, Value}
    catch
        error:Reason:Stack ->
            [{_, _, _, Info} | _] = Stack,
            {error, Reason, proplists:get_value(error_info, Info)}
    end.
sources() ->
    Big = binary:copy(<<"0123456789">>, 20),
    <<_:3, Unaligned:40/bitstring, _/bitstring>> = <<"abcdefgh">>,
    <<_:8, Sub:100/binary, _/binary>> = Big,
    [<<>>, <<"1.5">>, <<1:5>>, Big, Unaligned, Sub, binary:copy(<<"x">>, 0),
     binary:copy(<<"y">>, 64), binary:copy(<<"z">>, 65)].
run() ->
    [{Off, N,
      capture(fun() -> <<0:Off, (id(S))/binary, 7:3>> end),
      capture(fun() -> <<0:Off, (id(S))/bitstring, (id(S))/bitstring>> end),
      capture(fun() -> <<(id(S))/binary, 0:Off>> end),
      capture(fun() -> <<0:Off, (id(S)):N/binary, 1:1>> end),
      capture(fun() -> <<(id(S)):(id(N))/bitstring-unit:1>> end),
      capture(fun() -> <<(id(S)):(id(N))/binary-unit:8>> end)}
     || S <- sources(), Off <- [0, 1, 3, 7, 8], N <- [0, 1, 3, 40]].
"#;

#[test]
fn binary_segments_match_erts() {
    let reference = RefErl::start().expect("OTP 29.1.1 reference");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let CallResult::Ok(expected) = reference.call(MODULE, "run", &[]) else {
        panic!("OTP binary segment run failed");
    };
    let actual = vm.eval_scheduled(MODULE, "run", &[], 1).unwrap();
    assert_eq!(actual.term, expected);
}
