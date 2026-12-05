//! Differential test: `catch`, `try`/`try_case`, `i_raise`, `raw_raise` (`erlang:raise/3`),
//! `build_stacktrace` and the error instructions compiled as native code raise through the
//! global `raise_exception_shared` / `raise_shared` fragments into the VM's `handle_error`
//! and `erts_sanitize_freason`, and behave like erts.
// Port of the catch/raise paths of erts/emulator/beam/jit/arm/instr_common.cpp and
// beam_asm_global.cpp (emit_raise_exception_shared, emit_raise_shared), OTP-29.1.1.

use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;
use std::fmt::Write;

const SOURCE: &str = r#"-module(jit_catch).
-export([run/0, thrower/1, erroring/1]).
-record(r, {a}).
thrower(V) -> throw(V).
erroring(V) -> error(V).
top([{M, F, A, _} | _]) when is_list(A) -> {M, F, length(A)};
top([{M, F, A, _} | _]) -> {M, F, A}.
c1() -> catch throw(77).
c2() -> catch exit(9).
c3() -> {'EXIT', {R, S}} = (catch error(99)), {R, top(S)}.
t1() -> try throw(77) catch X -> X end.
t2() -> try erroring(99) catch error:R:S -> {R, top(S)} end.
t3() -> try thrower(5) of V -> {value, V} catch C:R -> {C, R} end.
t4(X) -> try X of 1 -> one catch _:_ -> caught end.
t5() -> try exit(normal) after put(after_ran, true) end.
r1() -> try erlang:raise(throw, t, []) catch C:R -> {C, R} end.
r2() -> try erlang:raise(exit, e, [{m, f, 1, []}]) catch C:R:S -> {C, R, S} end.
r3() -> erlang:raise(nonclass, x, []).
s1() -> try erroring(s) catch _:_:S -> length(S) > 0 end.
bm(X) -> {ok, _} = X.
ce(X) -> case X of a -> a end.
ie(X) -> if X =:= a -> a end.
br(X) -> X#r.a.
r(F) -> try F() of V -> {ok, V} catch C:R:S -> {C, R, top(S)} end.
run() ->
    Tests = [
      fun c1/0, fun c2/0, fun c3/0,
      fun t1/0, fun t2/0, fun t3/0,
      fun() -> t4(1) end, fun() -> t4(2) end,
      fun() -> {catch t5(), get(after_ran)} end,
      fun r1/0, fun r2/0, fun r3/0, fun s1/0,
      fun() -> bm(x) end, fun() -> ce(b) end, fun() -> ie(b) end, fun() -> br(x) end,
      fun() -> {'EXIT', {R, S}} = (catch bm(y)), {R, top(S)} end
    ],
    [r(T) || T <- Tests].
"#;

#[test]
fn catch_try_and_raise_instructions_match_erts() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference.compile_named("jit_catch", SOURCE, &[]).unwrap();
    reference.load("jit_catch", &beam).unwrap();
    let CallResult::Ok(expected) = reference.call("jit_catch", "run", &[]) else {
        panic!("reference run failed");
    };
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled("jit_catch", "run", &[], 1).unwrap();
    assert_eq!(actual.term, expected);
}

#[test]
fn catches_survive_table_growth_and_code_index_rotation() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let small = reference.compile_named("jit_catch", SOURCE, &[]).unwrap();
    reference.load("jit_catch", &small).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &small).unwrap();

    let mut source =
        String::from("-module(jit_catch_growth).\n-compile(nowarn_deprecated_catch).\n");
    let exports = (0..1100)
        .map(|i| format!("f{i}/0"))
        .collect::<Vec<_>>()
        .join(",");
    writeln!(source, "-export([{exports}]).").unwrap();
    for i in 0..1100 {
        writeln!(source, "f{i}() -> catch throw({i}).").unwrap();
    }
    let large = reference
        .compile_named("jit_catch_growth", &source, &[])
        .unwrap();
    reference.load("jit_catch_growth", &large).unwrap();
    crate::common::load_fixture(&mut vm, &large).unwrap();

    // Publish more generations so the indexes that still hold the earlier table are reused.
    for module in ["jit_catch_index_one", "jit_catch_index_two"] {
        let source = format!("-module({module}).\n-export([ready/0]).\nready() -> ok.\n");
        let beam = reference.compile_named(module, &source, &[]).unwrap();
        reference.load(module, &beam).unwrap();
        crate::common::load_fixture(&mut vm, &beam).unwrap();
    }

    for (module, function) in [
        ("jit_catch", "run"),
        ("jit_catch_growth", "f0"),
        ("jit_catch_growth", "f1024"),
        ("jit_catch_growth", "f1099"),
    ] {
        let CallResult::Ok(expected) = reference.call(module, function, &[]) else {
            panic!("reference run failed for {module}:{function}/0");
        };
        let actual = vm.eval_scheduled(module, function, &[], 1).unwrap();
        assert_eq!(actual.term, expected);
    }
}
