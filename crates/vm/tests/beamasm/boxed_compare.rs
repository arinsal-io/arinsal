use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::{Term, TermBuilder};
use similar_asserts::assert_eq;
use std::fmt::Write as _;

#[test]
fn boxed_relational_guard_and_body_match_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1");
    let mut vm = crate::common::node();
    let seed = reference
        .compile_named(
            "fuzz_14349",
            include_str!("../fixtures/fuzz_14349.erl"),
            &[],
        )
        .unwrap();
    reference.load("fuzz_14349", &seed).unwrap();
    crate::common::load_fixture(&mut vm, &seed).unwrap();
    let args = [
        OwnedTerm::Int(0),
        OwnedTerm::Binary(vec![b'a']),
        OwnedTerm::Int(0),
    ];
    let expected = reference.call("fuzz_14349", "f1", &args);
    assert_eq!(expected, CallResult::Ok(OwnedTerm::Int(0)));
    let mut carrier = vm.new_process();
    let binary = TermBuilder::new(&mut carrier.heap).binary(b"a");
    let zero = Term::make_small(0);
    let actual = vm
        .eval_scheduled("fuzz_14349", "f1", &[zero, binary, zero], 1)
        .unwrap();
    assert_eq!(CallResult::Ok(actual.term), expected);

    let module = "boxed_compare";
    let mut source = format!("-module({module}).\n-export([run/1]).\n");
    let cases = [
        ("bignum", "((X band 7) + 1) bsl 80"),
        ("float", "erlang:float(X)"),
        ("tuple", "{X, X}"),
        ("binary", "<<X:8>>"),
        ("map", "#{a => X}"),
        ("closure", "fun() -> X end"),
        ("reference", "make_ref()"),
    ];
    let calls = cases.map(|(name, _)| format!("check_{name}(X)")).join(", ");
    writeln!(source, "run(X) -> [{calls}].").unwrap();
    for (name, boxed) in cases {
        writeln!(
            source,
            "check_{name}(X) -> B = {boxed}, S = 576460752303423486,"
        )
        .unwrap();
        let comparisons = ["<", ">=", "=<", ">"]
            .into_iter()
            .flat_map(|op| [format!("B {op} S"), format!("S {op} B")]);
        let min_max = ["min", "max"]
            .into_iter()
            .flat_map(|op| [format!("{op}(B, S) =:= S"), format!("{op}(S, B) =:= S")]);
        let tests = comparisons.chain(min_max).collect::<Vec<_>>();
        let body = tests.join(", ");
        let guards = tests
            .iter()
            .map(|test| format!("(if {test} -> true; true -> false end)"))
            .collect::<Vec<_>>()
            .join(", ");
        writeln!(source, "    {{{name}, [{body}], [{guards}]}}.").unwrap();
    }
    let beam = reference.compile_named(module, &source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    for value in [-7, 0, 7] {
        let args = [OwnedTerm::Int(value)];
        let expected = reference.call(module, "run", &args);
        let actual = vm
            .eval_scheduled(module, "run", &[Term::make_small(value)], 1)
            .unwrap();
        assert_eq!(CallResult::Ok(actual.term), expected, "input {value}");
    }
}

/// erl finds two equal integers beyond the small ones, external pids and ports unequal when the
/// file says "a list or such a term" of one side.
#[test]
fn equal_boxed_words_are_equal_with_a_type_of_a_list_or_an_integer() {
    let reference = RefErl::start().expect("OTP 29.1.1");
    let mut vm = crate::common::node();
    let beam = reference
        .compile_named(
            "equal_boxed_words",
            include_str!("../fixtures/equal_boxed_words.erl"),
            &[],
        )
        .unwrap();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let wrong = vm
        .eval_scheduled("equal_boxed_words", "run", &[], 1)
        .unwrap();
    assert_eq!(wrong.term, OwnedTerm::Nil);
}
