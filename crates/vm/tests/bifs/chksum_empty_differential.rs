use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;

/// erl_bif_chksum.c calls the zlib sum function for every piece, an empty one included: a seed
/// above BASE is reduced by `adler32(sum, buf, 0)`.
#[test]
fn zlib_sums_of_empty_pieces_match_otp() {
    let reference = RefErl::start().expect("OTP 29 reference");
    let source = r#"
-module(chksum_empty_differential).
-export([run/0]).
f(F) -> try F() catch C:R -> {C, R} end.
run() ->
    Seeds = [0, 1, 65520, 65521, 65535, 65536, 1114111, 16#ffffffff, 16#fffffffe, 16#10000, 1 bsl 32, -1, a],
    Data = [<<>>, [], [<<>>], [[], <<>>], <<"a">>, [<<>>, <<"abc">>, <<>>], [<<>> | <<>>], <<1:3>>, a, [1, <<>>]],
    [{S, D, f(fun() -> erlang:adler32(S, D) end), f(fun() -> erlang:crc32(S, D) end)}
     || S <- Seeds, D <- Data] ++
    [{D, f(fun() -> erlang:adler32(D) end), f(fun() -> erlang:crc32(D) end)} || D <- Data].
"#;
    let beam = reference
        .compile_named("chksum_empty_differential", source, &[])
        .unwrap();
    reference.load("chksum_empty_differential", &beam).unwrap();
    let expected = reference.call("chksum_empty_differential", "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("chksum_empty_differential", "run", &[], 1)
        .unwrap();
    assert_eq!(expected, CallResult::Ok(actual.term));
}
