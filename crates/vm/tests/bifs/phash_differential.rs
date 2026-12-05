use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;

const MODULE: &str = "phash_differential";
const SOURCE: &str = r#"
-module(phash_differential).
-export([hashes/0]).
-compile(nowarn_deprecated_function).

hashes() ->
    Record = records:create(erlang, ok, [{error, 9}, {false, 2}], #{is_exported => true}),
    ExtRef = binary_to_term(<<131, 90, 2:16, 119, 3, "ref", 1:32, 7:32, 9:32>>),
    Terms = [ordinary_atom, 'áλ', [], 0, 50, -50, 1 bsl 32, -(1 bsl 50),
             (1 bsl 59) - 1, -(1 bsl 59), 1 bsl 59, -(1 bsl 59) - 1,
             (1 bsl 130) + 99, -((1 bsl 101) + 17), 4505004578,
             0.0, -0.0, 17.25, -5.75, {}, {a, {1, 2}, 3},
             list_to_tuple(lists:seq(1, 1024)), deep(48),
             [0, 1, 255, 256, -1, a, {b, 9}], [1, 2 | tail], [{a} | tail],
             <<>>, <<0, 1, 255>>, <<5:3>>, slice(3, 5), slice(3, 7), slice(3, 13),
             #{}, #{a => [1, 2], b => {3, 4}},
             maps:from_list([{I, {k, I}} || I <- lists:seq(1, 64)]),
             fun erlang:length/1, closure(7, label, {a, b}),
             Record, ExtRef, #{ref => ExtRef, record => Record}],
    Ranges = [1, 16, 97, 1 bsl 31, (1 bsl 32) - 1, 1 bsl 32],
    Invalid = [0, -1, 1 bsl 32 bor 1, 1 bsl 59, 1 bsl 130, -(1 bsl 100),
               1.0, (1 bsl 32) * 1.0, bad, <<1>>, []],
    {[[erlang:phash(Term, Range) || Range <- Ranges] || Term <- Terms],
     [invalid_range(Range) || Range <- Invalid]}.

deep(0) -> end_of_tuple;
deep(N) -> {N, [a | deep(N - 1)]}.

slice(Offset, Size) ->
    Bytes = binary:copy(<<16#AB, 16#CD, 16#EF>>, 32),
    <<_:Offset, Bits:Size/bitstring, _/bitstring>> = Bytes,
    Bits.

closure(A, B, C) ->
    fun(X) -> {A, B, C, X} end.

invalid_range(Range) ->
    try erlang:phash(50, Range) of
        Value -> {ok, Value}
    catch
        error:Reason -> {error, Reason}
    end.
"#;

#[test]
fn phash_values_and_ranges_match_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let CallResult::Ok(expected) = reference.call(MODULE, "hashes", &[]) else {
        panic!("OTP phash failed");
    };

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled_reductions(MODULE, "hashes", &[], 1, 4_000)
        .unwrap();
    assert_eq!(expected, actual.term);
}
