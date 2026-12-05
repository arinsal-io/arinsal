use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;

const MODULE: &str = "phash2_unaligned_test";
const SOURCE: &str = r#"
-module(phash2_unaligned_test).
-export([hash/0]).

hash() ->
    Size = 5_000_000,
    Binary = binary:copy(<<16#A5>>, Size),
    <<_:1, Unaligned:Size/binary, _:7>> = <<0:1, Binary/binary, 0:7>>,
    erlang:phash2(Unaligned).
"#;

#[test]
fn unaligned_sub_binary_phash2_matches_otp_while_trapping() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();

    let CallResult::Ok(expected) = reference.call(MODULE, "hash", &[]) else {
        panic!("OTP phash2 failed");
    };
    let actual = vm
        .eval_scheduled_reductions(MODULE, "hash", &[], 1, 4_000)
        .unwrap();
    assert_eq!(expected, actual.term);
}

const TAIL_MODULE: &str = "phash2_unaligned_tail_test";
const TAIL_SOURCE: &str = r#"
-module(phash2_unaligned_tail_test).
-export([hash/0]).

%% Sizes whose last 3072-byte copy window holds fewer than 12 whole bytes: erts copies that window
%% too (`while (!ctx.done)`), although no 12-byte block of it is left to hash.
hash() ->
    [erlang:phash2(unaligned(Size, Off, Tail), 1 bsl 32)
     || Size <- [3072 * 1300, 3072 * 1300 + 1, 3072 * 1300 + 5, 3072 * 1300 + 11,
                 3072 * 1300 + 12, 3072 * 1300 + 3071],
        Off <- [0, 1, 5], Tail <- [0, 3]].

unaligned(Size, Off, Tail) ->
    Bytes = << <<(I rem 251):8>> || I <- lists:seq(1, 4096) >>,
    Data = binary:part(binary:copy(Bytes, Size div 4096 + 1), 0, Size),
    <<_:Off, Rest/bitstring>> = <<0:Off, Data/binary, 5:Tail>>,
    Rest.
"#;

#[test]
fn unaligned_phash2_short_last_window_matches_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference
        .compile_named(TAIL_MODULE, TAIL_SOURCE, &[])
        .unwrap();
    reference.load(TAIL_MODULE, &beam).unwrap();

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();

    let CallResult::Ok(expected) = reference.call(TAIL_MODULE, "hash", &[]) else {
        panic!("OTP phash2 failed");
    };
    let actual = vm
        .eval_scheduled_reductions(TAIL_MODULE, "hash", &[], 1, 4_000)
        .unwrap();
    assert_eq!(expected, actual.term);
}
