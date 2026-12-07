use crate::common::EvalError;
use arinsal_difftest::{CallResult, CompareMode, RefErl, compare};
use arinsal_etf::OwnedTerm;
use arinsal_term::{VecHeap, from_owned};

const SOURCE: &str = r#"
-module(vm_subtract_trap_diff).
-export([result/1]).
result(N) ->
    Lhs = lists:seq(1, N),
    Rhs = lists:seq(1, N, 2),
    Cases = [
        {keys(16), keys(40)},
        {keys(70), keys(16)},
        {keys(70), keys(17)},
        {[-(1 bsl 59), (1 bsl 59) - 1 | keys(70)], [(1 bsl 59) - 1 | keys(17)]},
        {[-1 | keys(97) ++ lists:reverse(keys(96))] ++ [tail], keys(96) ++ keys(96)},
        {keys(96), [never | keys(96)]}
    ],
    {length(Lhs -- Rhs), [{A -- B, erlang:subtract(A, B)} || {A, B} <- Cases]}.

keys(N) ->
    [case I rem 8 of
         0 -> I;
         1 -> same_atom;
         2 -> {item, I};
         3 -> [I];
         4 -> <<I>>;
         5 -> 12.0;
         6 -> 0.0;
         7 -> -0.0
     end || I <- lists:seq(1, N)].
"#;

#[test]
fn large_subtract_continuation_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping subtract continuation differential test");
        return;
    };
    let beam = reference
        .compile_named("vm_subtract_trap_diff", SOURCE, &[])
        .unwrap();
    reference.load("vm_subtract_trap_diff", &beam).unwrap();
    let args = [OwnedTerm::Int(50_000)];
    let expected = reference.call("vm_subtract_trap_diff", "result", &args);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let mut heap = VecHeap::new();
    let term = from_owned(&args[0], &mut heap).unwrap();
    let actual = match vm.eval_scheduled("vm_subtract_trap_diff", "result", &[term], 1) {
        Ok(outcome) => CallResult::Ok(outcome.term),
        Err(EvalError::Raised(raised)) => CallResult::Exception {
            class: format!("{:?}", raised.class).to_lowercase(),
            reason: raised.reason,
            stack_top: Some(raised.stack),
        },
        Err(error) => CallResult::TransportError(error.to_string()),
    };
    compare(&expected, &actual, CompareMode::Exact)
        .unwrap_or_else(|error| panic!("large subtract continuation mismatch: {error}"));
}
