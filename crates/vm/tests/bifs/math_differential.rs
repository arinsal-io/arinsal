use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::BigInt;
use arinsal_etf::OwnedTerm as O;
use arinsal_term::{VecHeap, from_owned};
use similar_asserts::assert_eq;

const MODULE: &str = "math_differential";
const SOURCE: &str = r#"
-module(math_differential).
-export([run/2]).

run(Function, Arguments) ->
    try apply(math, Function, Arguments) of
        Value -> {ok, Value}
    catch
        Class:Reason:Stack ->
            [{Module, Name, Args, Location} | _] = Stack,
            {error, Class, Reason, Module, Name, Args,
             proplists:get_value(error_info, Location, undefined)}
    end.
"#;

const UNARY: &[&str] = &[
    "cos", "cosh", "sin", "sinh", "tan", "tanh", "acos", "acosh", "asin", "asinh", "atan", "atanh",
    "erf", "erfc", "exp", "log", "log2", "log10", "sqrt", "ceil", "floor",
];
const BINARY: &[&str] = &["atan2", "pow", "fmod"];

fn atom(value: &str) -> O {
    O::atom(value)
}

fn list(values: Vec<O>) -> O {
    O::list(values)
}

fn power_of_two(bit: usize, negative: bool) -> BigInt {
    let mut digits = vec![0; bit / 64 + 1];
    digits[bit / 64] = 1_u64 << (bit % 64);
    BigInt::from_digits(digits, negative)
}

fn unary_arguments() -> Vec<O> {
    let values = vec![
        O::Float(-0.0),
        O::Float(0.0),
        O::Float(0.5),
        O::Float(-0.5),
        O::Float(1.0),
        O::Float(-1.0),
        O::Float(2.0),
        O::Float(-2.0),
        O::Float(f64::MIN_POSITIVE),
        O::Float(f64::MAX),
        O::Int(17),
        O::Int(-17),
        O::BigInt(power_of_two(100, false)),
        O::BigInt(power_of_two(100, true)),
        O::BigInt(power_of_two(1024, false)),
        atom("not_a_number"),
    ];
    values
}

fn cases() -> Vec<(&'static str, Vec<O>)> {
    let unary = unary_arguments();
    let mut calls = Vec::new();
    for function in UNARY {
        calls.extend(
            unary
                .iter()
                .cloned()
                .map(|argument| (*function, vec![argument])),
        );
    }
    let binary = [
        vec![O::Float(-0.0), O::Float(0.0)],
        vec![O::Float(1.0), O::Float(-0.0)],
        vec![O::Float(-1.0), O::Float(2.0)],
        vec![O::Float(9.0), O::Float(0.0)],
        vec![O::Int(7), O::Int(-3)],
        vec![O::BigInt(power_of_two(100, false)), O::Int(3)],
        vec![O::Int(3), O::BigInt(power_of_two(100, false))],
        vec![O::BigInt(power_of_two(1024, false)), O::Int(3)],
        vec![O::Int(3), atom("not_a_number")],
    ];
    for function in BINARY {
        calls.extend(
            binary
                .iter()
                .cloned()
                .map(|arguments| (*function, arguments)),
        );
    }
    calls
}

#[test]
fn math_bifs_match_otp_29_values_and_error_info() {
    let reference = RefErl::start().expect("OTP 29.1.1 reference");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();

    let cases = cases();
    let reference_calls = cases
        .iter()
        .map(|(function, arguments)| (MODULE, "run", vec![atom(function), list(arguments.clone())]))
        .collect::<Vec<_>>();
    let expected = reference.call_batch(&reference_calls);
    assert_eq!(expected.len(), cases.len());

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let mut heap = VecHeap::new();
    for ((function, arguments), expected) in cases.iter().zip(expected) {
        let vm_arguments = [
            from_owned(&atom(function), &mut heap).unwrap(),
            from_owned(&list(arguments.clone()), &mut heap).unwrap(),
        ];
        let actual = vm
            .eval_scheduled(MODULE, "run", &vm_arguments, 1)
            .unwrap_or_else(|error| panic!("math:{function} {arguments:?}: {error}"));
        assert_eq!(
            expected,
            CallResult::Ok(actual.term.clone()),
            "math:{function} {arguments:?}"
        );
        if let (CallResult::Ok(O::Tuple(expected)), O::Tuple(actual)) = (&expected, &actual.term)
            && let ([O::Atom(tag), O::Float(expected)], [O::Atom(actual_tag), O::Float(actual)]) =
                (expected.as_slice(), actual.as_slice())
            && tag == "ok"
            && actual_tag == "ok"
        {
            assert_eq!(
                expected.to_bits(),
                actual.to_bits(),
                "math:{function} {arguments:?}"
            );
        }
    }

    // Inf/NaN cannot be injected through ETF: erts `binary_to_term` and `enif_make_double`
    // reject them. `math_call_rejects_nonfinite_like_erts_fp_error_thorough` in `erl_math.rs`
    // exercises `ERTS_FP_ERROR_THOROUGH` with a heap float, the same way `GET_DOUBLE` does.
}
