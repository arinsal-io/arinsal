//! `bs_create_bin` float, utf16 and literal string segments that BeamAsm hands to
//! `erts_bs_put_float`, `erts_bs_put_utf16` and `erts_bs_put_string` against OTP: every bit
//! offset, both byte orders, valid and invalid sizes and values, with the error_info cause.

use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;

const MODULE: &str = "bs_put_float_utf16_differential";
const SOURCE: &str = r#"
-module(bs_put_float_utf16_differential).
-export([floats/0, utf16/0, strings/0]).
id(X) -> X.
capture(Fun) ->
    try Fun() of
        Value -> {ok, Value}
    catch
        error:Reason:Stack ->
            [{_, _, _, Info} | _] = Stack,
            {error, Reason, proplists:get_value(error_info, Info)}
    end.
floats() ->
    Values = [0.0, -0.0, 1.5, -2.25, 3.0e38, 1.0e300, -1.0e-300, 65504.0, 65520.0, 1.0e-8,
              0, 7, -9, 16777217, (1 bsl 70) + 1, -(1 bsl 80), 1 bsl 1100, a, <<>>],
    [{V, Off, N,
      capture(fun() -> <<1:(id(Off)), (id(V)):(id(N))/float, 5:3>> end),
      capture(fun() -> <<1:(id(Off)), (id(V)):(id(N))/float-little, 5:3>> end),
      capture(fun() -> <<1:(id(Off)), (id(V)):(id(N))/float-native>> end)}
     || V <- Values, Off <- [0, 1, 3, 7, 8], N <- [0, 8, 16, 32, 64, 128]].
utf16() ->
    Values = [0, $a, 16#7ff, 16#d7ff, 16#d800, 16#dfff, 16#e000, 16#ffff, 16#10000, 16#1f600,
              16#10ffff, 16#110000, -1, 1 bsl 70, a, 1.0],
    [{V, Off,
      capture(fun() -> <<1:(id(Off)), (id(V))/utf16, 5:3>> end),
      capture(fun() -> <<1:(id(Off)), (id(V))/utf16-little, 5:3>> end)}
     || V <- Values, Off <- [0, 1, 3, 7, 8, 16]].
strings() ->
    [{Off, capture(fun() -> <<1:(id(Off)), "hello world", 5:3, "", "x">> end)}
     || Off <- [0, 1, 3, 7, 8, 13]].
"#;

#[test]
fn float_utf16_and_string_segments_match_erts() {
    let reference = RefErl::start().expect("OTP 29.1.1 reference");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    for function in ["floats", "utf16", "strings"] {
        let CallResult::Ok(expected) = reference.call(MODULE, function, &[]) else {
            panic!("OTP {function} failed");
        };
        let actual = vm.eval_scheduled(MODULE, function, &[], 1).unwrap();
        assert_eq!(actual.term, expected, "{function}");
    }
}
