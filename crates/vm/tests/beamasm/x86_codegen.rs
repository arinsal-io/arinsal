//! Scheduled execution of OTP-29.1.1 instructions used by the x86 codegen fixtures.
//! See jit/x86/instr_common.cpp, instr_call.cpp and instr_select.cpp.

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use similar_asserts::assert_eq;

const SOURCE: &str = include_str!("../../../beamasm/tests/fixtures/x86_first.erl");
const DRIVER: &str = r#"
-module(x86_codegen_driver).
-export([run/0]).

run() ->
    {stack_size, StackBefore} = process_info(self(), stack_size),
    {reductions, RedsBefore} = process_info(self(), reductions),
    Results = results(),
    {stack_size, StackAfter} = process_info(self(), stack_size),
    {reductions, RedsAfter} = process_info(self(), reductions),
    {Results, StackBefore =:= StackAfter, RedsAfter > RedsBefore}.

results() ->
    List = [a, b | c],
    Tail = x86_first:tail(List),
    {
        x86_first:id(a), x86_first:second(a, b), x86_first:swap(a, b),
        x86_first:sel(a), x86_first:sel(b), x86_first:sel(c), x86_first:sel(d),
        x86_first:sel(7), x86_first:same(a, a), x86_first:same(a, b),
        x86_first:same(a, 1), x86_first:head(List), Tail, x86_first:tail(Tail),
        x86_first:elem2({c, d})
    }.
"#;

#[test]
fn erlc_module_runs_as_x86_native_code() {
    let reference = RefErl::start().expect("OTP 29.1.1");
    let fixture = reference.compile_named("x86_first", SOURCE, &[]).unwrap();
    let driver = reference
        .compile_named("x86_codegen_driver", DRIVER, &[])
        .unwrap();
    reference.load("x86_first", &fixture).unwrap();
    reference.load("x86_codegen_driver", &driver).unwrap();
    let expected = reference.call("x86_codegen_driver", "run", &[]);
    let CallResult::Ok(arinsal_etf::OwnedTerm::Tuple(fields)) = &expected else {
        panic!("OTP call failed: {expected:?}");
    };
    assert_eq!(
        fields[1..],
        [
            arinsal_etf::OwnedTerm::atom("true"),
            arinsal_etf::OwnedTerm::atom("true")
        ]
    );

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &fixture).unwrap();
    crate::common::load_fixture(&mut vm, &driver).unwrap();
    let actual = vm
        .eval_scheduled("x86_codegen_driver", "run", &[], 1)
        .unwrap();
    assert_eq!(CallResult::Ok(actual.term), expected);
}

#[test]
fn is_function2_uses_otp_unsigned_arity() {
    let reference = RefErl::start().expect("OTP 29.1.1");
    let driver = reference
        .compile_named(
            "x86_fun_arity_driver",
            r#"
-module(x86_fun_arity_driver).
-export([fixture/0, run/0]).

fixture() ->
    %% Retain the BEAM operand that the Erlang source optimizer folds away.
    M = x86_fun_arity_probe,
    Code = [{label,1}, {line,[]}, {func_info,{atom,M},{atom,check},1},
            {label,2}, {test,is_function2,{f,3},[{x,0},{integer,4294967296}]},
            {move,{atom,yes},{x,0}}, return,
            {label,3}, {move,{atom,no},{x,0}}, return],
    {ok, M, Beam} = compile:forms(
        {M,[{check,1}],[],#{},[{function,check,1,2,Code}],4}, [from_asm,binary]),
    Beam.

run() ->
    {x86_fun_arity_probe:check(fun() -> ok end),
     x86_fun_arity_probe:check(fun(_) -> ok end),
     x86_fun_arity_probe:check(no_fun)}.
"#,
            &[],
        )
        .unwrap();
    reference.load("x86_fun_arity_driver", &driver).unwrap();
    let compiled = reference.call("x86_fun_arity_driver", "fixture", &[]);
    let CallResult::Ok(OwnedTerm::Binary(fixture)) = &compiled else {
        panic!("OTP did not assemble is_function2 fixture: {compiled:?}");
    };
    reference.load("x86_fun_arity_probe", fixture).unwrap();
    let expected = reference.call("x86_fun_arity_driver", "run", &[]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, fixture).unwrap();
    crate::common::load_fixture(&mut vm, &driver).unwrap();
    let actual = vm
        .eval_scheduled("x86_fun_arity_driver", "run", &[], 1)
        .unwrap();
    assert_eq!(CallResult::Ok(actual.term), expected);
}
