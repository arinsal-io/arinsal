use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::{ProcessHeap, from_owned};
use similar_asserts::assert_eq;

const MODULE: &str = "float_format_differential";
const SOURCE: &str = r#"
-module(float_format_differential).
-export([formats/1, unaligned/0]).

capture(Fun) ->
    try Fun() of
        Value -> {ok, Value}
    catch
        error:Reason -> {error, Reason}
    end.

round_trip(F) when is_float(F) ->
    Encoded = term_to_binary(F),
    lists:foreach(fun(Opts) ->
        Encoded = term_to_binary(binary_to_float(float_to_binary(F, Opts))),
        Encoded = term_to_binary(list_to_float(float_to_list(F, Opts)))
    end, [[], [short], [{scientific,20}]]);
round_trip(_) ->
    ok.

formats(Values) ->
    Options = [[], [short], [compact], [compact,short],
               [{scientific,0}], [{scientific,20},compact], [{scientific,-1}],
               [{scientific,248}], [{scientific,249}], [{scientific,250}],
               [{scientific,1024}],
               [{decimals,0}], [{decimals,0},compact],
               [{decimals,4}], [compact,{decimals,4}],
               [{decimals,18}], [{decimals,19},compact],
               [{decimals,62}], [{decimals,63}], [{decimals,64}],
               [{decimals,253},compact], [{decimals,254}],
               [{decimals,1024},compact],
               [{decimals,-1}], [{decimals,-1},short],
               [short,{scientific,1}], [{scientific,255},{decimals,3}],
               [{decimals,4},{decimals,2},compact],
               [{decimals,4294967296}], [{scientific,-4294967294}],
               [{decimals,1 bsl 80}], [{decimals,1.0}], [{short,1}],
               [unknown], [{unknown,2}], [short|improper], short],
    [{round_trip(F), capture(fun() -> float_to_binary(F) end),
      capture(fun() -> float_to_list(F) end),
      [{capture(fun() -> float_to_binary(F, O) end),
        capture(fun() -> float_to_list(F, O) end)} || O <- Options]} || F <- Values].

%% binary_to_float/1 of sub-binaries that start inside a byte (heap and off-heap sizes),
%% with a NUL after the number, and with tail bits.
unaligned() ->
    Texts = [<<"1.5">>, <<"1.5", 0>>, <<"-2.25e3", 0, "junk">>, <<"1,5">>, <<"1.5x">>],
    Pads = [0, 76, 200],
    [{Off, size(T) + Pad,
      capture(fun() ->
          P = <<T/binary, (binary:copy(<<"x">>, Pad))/binary>>,
          N = size(P),
          <<_:Off, S:N/binary, _/bitstring>> = <<0:Off, P/binary, 0:8>>,
          binary_to_float(S)
      end),
      capture(fun() ->
          <<_:Off, S:12/bitstring, _/bitstring>> = <<0:Off, "1.5", 0:8>>,
          binary_to_float(S)
      end)} || T <- Texts, Pad <- Pads, Off <- [0, 1, 3, 7]].
"#;

#[test]
fn float_format_bifs_match_erts() {
    let reference = RefErl::start().expect("OTP 29.1.1 reference");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();

    let mut edges = vec![
        0,
        1,
        2,
        f64::MIN_POSITIVE.to_bits() - 1,
        f64::MIN_POSITIVE.to_bits(),
        f64::MAX.to_bits(),
        0.5f64.to_bits(),
        1.99995f64.to_bits(),
        1.0e25f64.to_bits(),
    ];
    for boundary in [
        1.0e-7f64,
        1.0e-4,
        1.0e2,
        1.0e3,
        9_007_199_254_740_992.0,
        1.0e21,
    ] {
        let bits = boundary.to_bits();
        edges.extend([bits - 1, bits, bits + 1]);
    }
    let mut values: Vec<_> = edges
        .into_iter()
        .flat_map(|bits| [bits, bits | (1 << 63)])
        .map(|bits| OwnedTerm::Float(f64::from_bits(bits)))
        .collect();

    let mut random = 0x9e37_79b9_7f4a_7c15_u64;
    for _ in 0..256 {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        let value = f64::from_bits(random);
        if value.is_finite() {
            values.push(OwnedTerm::Float(value));
        }
    }
    values.extend([OwnedTerm::Int(42), OwnedTerm::atom("not_a_float")]);

    for batch in values.chunks(8) {
        let input = OwnedTerm::list(batch.to_vec());
        let expected = reference.call(MODULE, "formats", std::slice::from_ref(&input));
        let CallResult::Ok(expected) = expected else {
            panic!("OTP float formatting failed for {batch:?}: {expected:?}");
        };
        let mut heap = ProcessHeap::with_words(128);
        let input = from_owned(&input, &mut heap).expect("allocate float test inputs");
        let actual = vm.eval_scheduled(MODULE, "formats", &[input], 1).unwrap();
        assert_eq!(actual.term, expected, "inputs: {batch:?}");
    }
}

#[test]
fn binary_to_float_of_unaligned_sub_binaries_matches_erts() {
    let reference = RefErl::start().expect("OTP 29.1.1 reference");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let CallResult::Ok(expected) = reference.call(MODULE, "unaligned", &[]) else {
        panic!("OTP unaligned binary_to_float failed");
    };
    let actual = vm.eval_scheduled(MODULE, "unaligned", &[], 1).unwrap();
    assert_eq!(actual.term, expected);
}
