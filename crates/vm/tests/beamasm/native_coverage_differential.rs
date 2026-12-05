use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::{Term, global_atoms};
use similar_asserts::assert_eq;

const TARGET: &str = "native_coverage_differential_target";
const DRIVER: &str = "native_coverage_differential_driver";

const TARGET_SOURCE: &str = "-module(native_coverage_differential_target). -export([fact/1,fib/1]). fact(N) when is_integer(N), N >= 0 -> fact(N, 1). fact(0, P) -> P; fact(N, P) -> fact(N - 1, P * N). fib(N) -> fib(N, 0, 1). fib(0, _, B) -> B; fib(N, A, B) -> fib(N - 1, B, A + B).";
const DRIVER_SOURCE: &str = "-module(native_coverage_differential_driver). -export([set_mode/1,coverage/1]). set_mode(Mode) -> code:set_coverage_mode(Mode). coverage(Kind) -> code:get_coverage(Kind, native_coverage_differential_target).";

#[test]
fn native_coverage_modes_match_otp() {
    for (mode, kind, with_lines) in [
        ("function", "function", false),
        ("function_counters", "function", false),
        ("line", "line", true),
        ("line_counters", "line", true),
    ] {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping native coverage differential test");
            return;
        };
        let options = if with_lines {
            vec![OwnedTerm::Atom("line_coverage".into())]
        } else {
            Vec::new()
        };
        let target = reference
            .compile_named(TARGET, TARGET_SOURCE, &options)
            .unwrap();
        let driver = reference.compile_named(DRIVER, DRIVER_SOURCE, &[]).unwrap();
        reference.load(DRIVER, &driver).unwrap();
        reference
            .eval(&format!("code:set_coverage_mode({mode})"))
            .unwrap();
        reference.load(TARGET, &target).unwrap();
        let expected_result = reference.call(TARGET, "fib", &[OwnedTerm::Int(5)]);
        let expected_coverage = reference
            .eval(&format!("code:get_coverage({kind}, {TARGET})"))
            .unwrap();

        let mut vm = crate::common::node();
        crate::common::load_fresh(&mut vm, &driver);
        let mode_term = Term::atom(global_atoms().intern(mode).unwrap());
        vm.eval_scheduled(DRIVER, "set_mode", &[mode_term], 1)
            .unwrap();
        crate::common::load_fresh(&mut vm, &target);
        let actual_result = vm
            .eval_scheduled(TARGET, "fib", &[Term::small(5).unwrap()], 1)
            .unwrap()
            .term;
        let actual_coverage = vm
            .eval_scheduled(
                DRIVER,
                "coverage",
                &[Term::atom(global_atoms().intern(kind).unwrap())],
                1,
            )
            .unwrap()
            .term;

        assert_eq!(CallResult::Ok(actual_result), expected_result);
        assert_eq!(actual_coverage, expected_coverage, "mode={mode}");
    }
}

#[test]
fn native_line_header_function_and_line_coverage_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping native line-header coverage differential test");
        return;
    };
    let target = reference
        .compile_named(
            TARGET,
            TARGET_SOURCE,
            &[OwnedTerm::Atom("line_coverage".into())],
        )
        .unwrap();
    let driver = reference.compile_named(DRIVER, DRIVER_SOURCE, &[]).unwrap();
    reference.load(DRIVER, &driver).unwrap();
    reference
        .eval("code:set_coverage_mode(line_counters)")
        .unwrap();
    reference.load(TARGET, &target).unwrap();
    reference.eval(&format!("{TARGET}:fib(5)")).unwrap();
    let expected_function = reference
        .eval(&format!("code:get_coverage(function, {TARGET})"))
        .unwrap();
    let expected_line = reference
        .eval(&format!("code:get_coverage(line, {TARGET})"))
        .unwrap();

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &driver).unwrap();
    vm.eval_scheduled(
        DRIVER,
        "set_mode",
        &[Term::atom(global_atoms().intern("line_counters").unwrap())],
        1,
    )
    .unwrap();
    crate::common::load_fresh(&mut vm, &target);
    vm.eval_scheduled(TARGET, "fib", &[Term::small(5).unwrap()], 1)
        .unwrap();
    let actual_function = vm
        .eval_scheduled(
            DRIVER,
            "coverage",
            &[Term::atom(global_atoms().intern("function").unwrap())],
            1,
        )
        .unwrap()
        .term;
    let actual_line = vm
        .eval_scheduled(
            DRIVER,
            "coverage",
            &[Term::atom(global_atoms().intern("line").unwrap())],
            1,
        )
        .unwrap()
        .term;

    assert_eq!(actual_function, expected_function);
    assert_eq!(actual_line, expected_line);
}
