use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;

#[test]
fn float_round_trunc_and_mixed_add_match_erts() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference
        .compile_named(
            "float_number_ops",
            r#"-module(float_number_ops).
               -export([run/0, convert/1, add/2, in_guard/2]).
               run() ->
                   MinSmall = -(1 bsl 59),
                   MinFloat = float(MinSmall),
                   B = 1 bsl 100,
                   Huge = 1 bsl 1024,
                   Values = [-0.0, 0.0, 0.49999999999999994, 0.5, -0.5, 1.75, -1.75,
                             MinFloat - 128.0, MinFloat, MinFloat + 128.0,
                             -MinFloat - 128.0, -MinFloat, -MinFloat + 128.0,
                             1.0e120, -1.7e308, MinSmall, B, invalid],
                   Pairs = [{1.25, 2.5}, {-0.0, -0.0}, {-0.0, 0},
                            {3, 0.25}, {0.25, 3}, {B, 0.5}, {0.5, -B},
                            {0, B}, {B, 0}, {1, B}, {B, -1},
                            {B, B}, {B, -B}, {B, 1 - B}, {1 bsl 64, -((1 bsl 64) - 1)},
                            {(1 bsl 59) - 1, 1}, {MinSmall, -1},
                            {Huge, 1.0}, {1.0, Huge}, {1.7e308, 1.7e308},
                            {1.0, invalid}, {invalid, 1.0}, {[], 1.0}, {1.0, {}}],
                   {RoundedMin, TruncatedMin, _, _} = convert(MinFloat),
                   {[convert(X) || X <- Values],
                    [attempt(fun() -> add(X, Y) end) || {X, Y} <- Pairs],
                    [in_guard(X, Y) || {X, Y} <- Pairs],
                    RoundedMin =:= MinSmall, TruncatedMin =:= MinSmall}.
               convert(X) ->
                   {attempt(fun() -> round(X) end), attempt(fun() -> trunc(X) end),
                    attempt(fun() -> floor(X) end), attempt(fun() -> ceil(X) end)}.
               add(X, Y) -> X + Y.
               in_guard(X, Y) when X + Y < 10 -> lt;
               in_guard(_, _) -> other.
               attempt(F) ->
                   try F()
                   catch error:Reason -> Reason
                   end."#,
            &[],
        )
        .unwrap();
    reference.load("float_number_ops", &beam).unwrap();
    let expected = reference.call("float_number_ops", "run", &[]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("float_number_ops", "run", &[], 1)
        .unwrap();
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term.clone()));
}

#[test]
fn bad_arithmetic_in_guard_uses_the_failure_label() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference
        .compile_named(
            "guard_arith_regression",
            r#"-module(guard_arith_regression).
               -export([run/0]).
               bad(X, Y) when X + Y < 10 -> X + Y;
               bad(_, _) -> 10.
               run() -> {bad(1, infinity), bad(infinity, 1), bad(2, 3)}."#,
            &[],
        )
        .unwrap();
    reference.load("guard_arith_regression", &beam).unwrap();
    let expected = reference.call("guard_arith_regression", "run", &[]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("guard_arith_regression", "run", &[], 1)
        .unwrap();

    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term.clone()));
    similar_asserts::assert_eq!(
        actual.term,
        OwnedTerm::tuple(vec![
            OwnedTerm::Int(10),
            OwnedTerm::Int(10),
            OwnedTerm::Int(5),
        ])
    );
}

#[test]
fn float_register_conversion_rejects_bignum_overflow_like_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference
        .compile_named(
            "float_conversion_regression",
            r#"-module(float_conversion_regression).
               -export([run/0]).
               run() ->
                   I = trunc(1.7e308),
                   {attempt(fun() -> 1 / (2 * I) end),
                    attempt(fun() -> 2 / I end),
                    attempt(fun() -> 4 / (2 * I) end)}.
               attempt(F) ->
                   try F() of Value -> Value
                   catch error:badarith -> badarith
                   end."#,
            &[],
        )
        .unwrap();
    reference
        .load("float_conversion_regression", &beam)
        .unwrap();
    let expected = reference.call("float_conversion_regression", "run", &[]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("float_conversion_regression", "run", &[], 1)
        .unwrap();

    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term.clone()));
}
