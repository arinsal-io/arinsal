use crate::common::EvalError;
use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::Term;
use similar_asserts::assert_eq;

const MODULE: &str = "vm_map_update_exact";
const SOURCE: &str = r#"
-module(vm_map_update_exact).
-export([run/1, run_size/2, missing/0, copy_and_reuse/0]).

run(N) -> loop(N, #{count => 0}).
run_size(N, Size) -> maps:get(count, loop(N, initial(Size))).
initial(1) -> #{count => 0};
initial(Size) -> maps:from_list([{count, 0} | [{I, I} || I <- lists:seq(1, Size - 1)]]).
loop(0, Map) -> Map;
loop(N, Map) ->
    #{count := Count} = Map,
    loop(N - 1, Map#{count := Count + 1}).
missing() ->
    replace(#{}, count, 1).
copy_and_reuse() ->
    Map = #{0 => zero, {key} => original, done => tail},
    Missing = try replace(Map, count, 1) catch error:Reason -> Reason end,
    {Map, replace(Map, {key}, changed), replace(Map, {key}, original), Missing}.
replace(Map, Key, Value) ->
    Map#{Key := Value}.
"#;

#[test]
fn atom_key_single_exact_updates_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping exact map update differential test");
        return;
    };
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let input = OwnedTerm::Int(100_000);
    let expected = reference.call(MODULE, "run", std::slice::from_ref(&input));
    let actual = vm
        .eval_exported(MODULE, "run", &[Term::small(100_000).unwrap()])
        .map(|outcome| arinsal_term::to_owned(outcome.term).unwrap());

    match (expected, actual) {
        (CallResult::Ok(expected), Ok(actual)) => assert_eq!(actual, expected),
        (expected, actual) => panic!("reference {expected:?}, VM {actual:?}"),
    }

    for size in [8, 32, 1_000] {
        let iterations = OwnedTerm::Int(100);
        let size_arg = OwnedTerm::Int(size);
        let expected = reference.call(MODULE, "run_size", &[iterations.clone(), size_arg]);
        let actual = vm
            .eval_exported(
                MODULE,
                "run_size",
                &[Term::small(100).unwrap(), Term::small(size).unwrap()],
            )
            .map(|outcome| arinsal_term::to_owned(outcome.term).unwrap());
        match (expected, actual) {
            (CallResult::Ok(expected), Ok(actual)) => {
                assert_eq!(actual, expected, "map size {size}")
            }
            (expected, actual) => panic!("map size {size}: reference {expected:?}, VM {actual:?}"),
        }
    }

    let expected = reference.call(MODULE, "copy_and_reuse", &[]);
    let actual = vm
        .eval_exported(MODULE, "copy_and_reuse", &[])
        .map(|outcome| arinsal_term::to_owned(outcome.term).unwrap());
    match (expected, actual) {
        (CallResult::Ok(expected), Ok(actual)) => assert_eq!(actual, expected),
        (expected, actual) => panic!("reference {expected:?}, VM {actual:?}"),
    }

    let expected = reference.call(MODULE, "missing", &[]);
    let actual = vm.eval_exported(MODULE, "missing", &[]);
    let CallResult::Exception { reason, .. } = expected else {
        panic!("missing-key update unexpectedly succeeded in OTP: {expected:?}");
    };
    let raised = match actual {
        Err(EvalError::Raised(raised)) => raised,
        Err(error) => panic!("missing-key update raised the wrong error: {error:?}"),
        Ok(_) => panic!("missing-key update unexpectedly succeeded in Arinsal"),
    };
    assert_eq!(raised.reason, reason);
}
