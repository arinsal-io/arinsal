use arinsal_difftest::{CallResult, RefErl};

#[test]
fn allocating_guard_bifs_match_erts_without_young_heap_updates() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference
        .compile_named(
            "guard_fragment_results",
            r#"-module(guard_fragment_results).
               -export([run/0]).
               abs_guard(X) when abs(X) > 0 -> true;
               abs_guard(_) -> false.
               float_guard(X) when float(X) > 0.0 -> true;
               float_guard(_) -> false.
               trunc_guard(X) when trunc(X) > 0 -> true;
               trunc_guard(_) -> false.
               round_guard(X) when round(X) > 0 -> true;
               round_guard(_) -> false.
               ceil_guard(X) when ceil(X) > 0 -> true;
               ceil_guard(_) -> false.
               floor_guard(X) when floor(X) > 0 -> true;
               floor_guard(_) -> false.
               run() ->
                   Big = trunc(1.7e308),
                   NegBig = -Big,
                   {abs_guard(NegBig), float_guard(Big), trunc_guard(1.7e308),
                    round_guard(1.7e308), ceil_guard(1.7e308), floor_guard(1.7e308)}."#,
            &[],
        )
        .unwrap();
    reference.load("guard_fragment_results", &beam).unwrap();
    let expected = reference.call("guard_fragment_results", "run", &[]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("guard_fragment_results", "run", &[], 1)
        .unwrap();

    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

/// Relative compares and `min`/`max` of an operand the compiler types as always boxed against a
/// small: BeamAsm keeps the boxed test (`emit_bif_is_ge_lt`, `emit_bif_min_max`), so the boxed
/// operand reaches the generic compare instead of a raw word compare.
#[test]
fn typed_boxed_operand_compares_match_erts() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference
        .compile_named(
            "typed_boxed_compare",
            r#"-module(typed_boxed_compare).
               -export([run/0]).
               bin(V) ->
                   B = binary_part(V, 0, 1),
                   {B < 576460752303423486, B >= 5, 3 < B, 7 >= B,
                    min(B, 5), max(B, 5), min(5, B), max(5, B)}.
               tup(T) when is_tuple(T) -> {T < 1, 1 >= T, min(T, 1), max(1, T)}.
               flt(F) when is_float(F) -> {F < 2, F >= 2, 2 < F, min(F, 2), max(2, F)}.
               run() -> {bin(<<"ab">>), tup({a}), flt(1.5), flt(2.5)}."#,
            &[],
        )
        .unwrap();
    reference.load("typed_boxed_compare", &beam).unwrap();
    let expected = reference.call("typed_boxed_compare", "run", &[]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("typed_boxed_compare", "run", &[], 1)
        .unwrap();

    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}
