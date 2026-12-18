use arinsal_difftest::{CallResult, CompareMode, RefErl, compare};

const SOURCE: &str = r#"
-module(shift_reductions).
-export([grid/0, seeds/0, audited_ops/0, left/2, right/2]).

left(A, B) -> A bsl B.
right(A, B) -> A bsr B.

grid() ->
    Min = -(1 bsl 59), Max = (1 bsl 59) - 1,
    Values = [Min - 1, Min, Min + 1, -2, -1, 0, 1, 2, Max - 1,
              Max, Max + 1, -(1 bsl 1024) - 1, (1 bsl 1024) + 1, bad],
    Counts = [-(1 bsl 80), Min - 1, Min, -1024, -896, -64, -60, -59,
              -2, -1, 0, 1, 2, 58, 59, 60, 63, 64, 896, 1024,
              Max, Max + 1, 1 bsl 80, 1.0],
    [{Op, A, B, measure(shift_reductions, Op, [A, B])}
     || Op <- [left, right], A <- Values, B <- Counts] ++
    [measure(shift_reductions, left, [1, Count]) || Count <- [4194240, 4194816]].

seeds() ->
    [{Module, measure(Module, F, Args)}
     || Module <- [fuzz_237, fuzz_198, fuzz_1237], {F, Args} <- Module:fuzz_cases()].

audited_ops() ->
    Big = (1 bsl 959) + 63,
    Pairs = [{Big, 0}, {0, Big}, {Big, 1}, {1, Big}, {Big, -1},
             {Big, -Big}, {Big, 1 bsl 450}, {-(1 bsl 59), -1}, {Big, bad}],
    [{Op, A, B, measure(erlang, Op, [A, B])}
     || Op <- ['+', '-', '*', 'div', 'rem', 'band', 'bor', 'bxor'], {A, B} <- Pairs] ++
    [{Op, A, measure(erlang, Op, [A])} || Op <- ['-', 'bnot'], A <- [Big, -Big, 1, bad]].

measure(Module, F, Args) ->
    Parent = self(),
    Pid = spawn(fun() ->
        {reductions, Before} = process_info(self(), reductions),
        Result = try {ok, apply(Module, F, Args)} catch C:R -> {C, R} end,
        {reductions, After} = process_info(self(), reductions),
        Parent ! {self(), {Result, After - Before}}
    end),
    receive {Pid, Result} -> Result end.
"#;

#[test]
fn shift_and_bignum_reductions_match_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1");
    let mut vm = crate::common::node();
    let module = "shift_reductions";
    for (name, source) in [
        (module, SOURCE),
        ("fuzz_237", include_str!("../fixtures/fuzz_237.erl")),
        ("fuzz_198", include_str!("../fixtures/fuzz_198.erl")),
        ("fuzz_1237", include_str!("../fixtures/fuzz_1237.erl")),
    ] {
        let beam = reference.compile_named(name, source, &[]).unwrap();
        reference.load(name, &beam).unwrap();
        crate::common::load_fixture(&mut vm, &beam).unwrap();
    }
    for function in ["seeds", "grid", "audited_ops"] {
        let expected = reference.call(module, function, &[]);
        let actual = vm.eval_scheduled(module, function, &[], 1).unwrap();
        compare(&expected, &CallResult::Ok(actual.term), CompareMode::Exact)
            .unwrap_or_else(|mismatch| panic!("{function}: {mismatch}"));
    }
}
