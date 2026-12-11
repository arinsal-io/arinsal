//! Loader and scheduled execution for the ARM instruction fixtures. OTP-29.1.1
//! jit/asm_load.c publishes the module and jit/arm/process_main.cpp enters it.

use arinsal_difftest::{CallResult, RefErl, child::CommandExt as _};
use arinsal_etf::OwnedTerm::{self, Float, Int, Tuple};
use arinsal_term::{VecHeap, from_owned};
use similar_asserts::assert_eq;
use std::path::Path;

fn cons(head: OwnedTerm, tail: OwnedTerm) -> OwnedTerm {
    OwnedTerm::List {
        elems: vec![head],
        tail: Box::new(tail),
    }
}

fn assert_calls(
    reference: &RefErl,
    module: &str,
    beam: &[u8],
    calls: &[(&str, &[OwnedTerm], OwnedTerm)],
) {
    reference.load(module, beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, beam).unwrap();
    for (function, args, expected) in calls {
        assert_eq!(
            reference.call(module, function, args),
            CallResult::Ok(expected.clone())
        );
        let mut heap = VecHeap::new();
        let regs: Vec<_> = args
            .iter()
            .map(|arg| from_owned(arg, &mut heap).unwrap())
            .collect();
        let result = vm.eval_scheduled(module, function, &regs, 1).unwrap();
        assert_eq!(&result.term, expected, "{module}:{function}");
    }
}

fn compile_assembly() -> Vec<u8> {
    let output_dir =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("arm_codegen-{}", std::process::id()));
    std::fs::create_dir_all(&output_dir).unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/arm_codegen.S");
    let output = arinsal_difftest::child::timeout()
        .args(["120", "erlc", "-o"])
        .arg(&output_dir)
        .arg(source)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let beam = std::fs::read(output_dir.join("arm_codegen.beam")).unwrap();
    std::fs::remove_dir_all(output_dir).unwrap();
    beam
}

#[test]
fn jit_paired_moves_trims_and_tail_calls_preserve_registers() {
    let beam = compile_assembly();
    let reference = RefErl::start().expect("OTP 29.1.1");
    let regs = [Int(11), Int(22), Int(33), Int(44), Int(55), Int(66)];
    assert_calls(
        &reference,
        "arm_codegen",
        &beam,
        &[
            (
                "pairs",
                &regs,
                Tuple(vec![
                    Int(22),
                    Int(33),
                    Int(44),
                    Int(11),
                    Int(55),
                    Int(66),
                    Int(44),
                    Int(11),
                ]),
            ),
            ("trim_pair", &regs[..3], Tuple(regs[..3].to_vec())),
            ("trim_one", &regs[..2], Tuple(regs[..2].to_vec())),
            ("trim_store", &regs[..2], cons(Int(22), Int(11))),
            ("tail_one", &regs[..2], Int(11)),
            ("tail_last", &regs[..2], Int(11)),
            ("tail_middle", &regs[..2], Int(11)),
            ("tail_first", &regs[..2], Int(11)),
            ("tail_wide", &[Int(11), OwnedTerm::atom("local")], Int(11)),
            (
                "tail_wide",
                &[Int(11), OwnedTerm::atom("external")],
                Int(11),
            ),
            ("return_one", &[Int(11), OwnedTerm::atom("return")], Int(11)),
            ("subtract", &[Int(10), Int(3)], Tuple(vec![Int(7), Int(-7)])),
        ],
    );
}

#[test]
fn jit_boxed_comparison_preserves_caller_saved_x_registers() {
    let beam = compile_assembly();
    let reference = RefErl::start().expect("OTP 29.1.1");
    let left = Tuple(vec![Int(1), Int(2)]);
    let same_value = left.clone();
    let right = Tuple(vec![Int(1), Int(3)]);
    let suffix = [Int(22), Int(33), Int(44), Int(55)];
    let args = |right: &OwnedTerm| [vec![left.clone(), right.clone()], suffix.to_vec()].concat();
    let result = |tag, right: &OwnedTerm| {
        Tuple([vec![OwnedTerm::atom(tag), right.clone()], suffix.to_vec()].concat())
    };
    assert_calls(
        &reference,
        "arm_codegen",
        &beam,
        &[
            ("exact", &args(&same_value), result("equal", &same_value)),
            ("exact", &args(&right), result("different", &right)),
        ],
    );
}

#[test]
fn jit_tuple_offset_and_list_alias_use_real_heap_terms() {
    let beam = compile_assembly();
    let reference = RefErl::start().expect("OTP 29.1.1");
    let mut wide = vec![Int(0); 4096];
    let last = Int(0x1234_5678);
    wide[4095] = last.clone();
    let list = cons(Int(13), OwnedTerm::atom("tail"));
    assert_calls(
        &reference,
        "arm_codegen",
        &beam,
        &[
            ("wide_tuple", &[Tuple(wide)], last),
            (
                "tuple_pairs",
                &[Tuple(vec![Int(17), Int(19)])],
                Tuple(vec![Int(17), Int(19), Int(17), Int(19)]),
            ),
            (
                "tuple_swap",
                &[Tuple(vec![Int(17), Int(19)]), Int(23)],
                Tuple(vec![Int(19), Int(23)]),
            ),
            (
                "list_alias",
                std::slice::from_ref(&list),
                Tuple(vec![
                    Tuple(vec![Int(13), OwnedTerm::atom("tail")]),
                    list.clone(),
                ]),
            ),
        ],
    );
}

#[test]
fn jit_float_instructions_box_results_and_raise_arithmetic_errors() {
    let module = "arm_float";
    let source = r#"
-module(arm_float).
-export([run/0, add/2, subtract/2, divide/2, multiply/2, negate/1]).
add(A,B) when is_float(A), is_float(B) -> A+B.
subtract(A,B) when is_float(A), is_float(B) -> A-B.
divide(A,B) -> A/B.
multiply(A,B) when is_float(A), is_float(B) -> A*B.
negate(A) when is_float(A) -> -A.
error_result(F) -> try F() catch error:R -> R end.
run() ->
    {add(1.25,2.5), subtract(1.25,2.5), divide(42,1), divide(1 bsl 80, 1),
     divide(-(1 bsl 80), 1), negate(7.25),
     error_result(fun() -> divide(bad, 1) end),
     error_result(fun() -> divide(1 bsl 1024, 1) end),
     error_result(fun() -> divide(1.0, 0.0) end),
     error_result(fun() -> multiply(1.0e308, 1.0e308) end)}.
"#;
    let reference = RefErl::start().expect("OTP 29.1.1");
    let beam = reference.compile_named(module, source, &[]).unwrap();
    let badarith = OwnedTerm::atom("badarith");
    assert_calls(
        &reference,
        module,
        &beam,
        &[(
            "run",
            &[],
            Tuple(vec![
                Float(3.75),
                Float(-1.25),
                Float(42.0),
                Float((1u128 << 80) as f64),
                Float(-((1u128 << 80) as f64)),
                Float(-7.25),
                badarith.clone(),
                badarith.clone(),
                badarith.clone(),
                badarith,
            ]),
        )],
    );
}

#[test]
fn jit_guard_select_and_binary_match_instructions_match_otp() {
    let module = "arm_guards";
    let reference = RefErl::start().expect("OTP 29.1.1");
    let beam = reference
        .compile_named(module, include_str!("../fixtures/arm_guards.erl"), &[])
        .unwrap();
    reference.load(module, &beam).unwrap();
    let CallResult::Ok(expected) = reference.call(module, "run", &[]) else {
        panic!("OTP did not complete the guard and selection cases");
    };
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    assert_eq!(
        vm.eval_scheduled(module, "run", &[], 1).unwrap().term,
        expected
    );
}

fn assert_crash_dump_offsets<const N: usize>(dir: &Path, eval: &str, frames: [&str; N]) {
    let dump_offsets = |program: &Path| -> [usize; N] {
        let dump = dir.join("erl_crash.dump");
        let output = arinsal_difftest::child::timeout()
            .arg("120")
            .arg(program)
            .args(["+S", "1", "-noshell", "-eval", eval])
            .env("ERL_AFLAGS", "")
            .env("ERL_FLAGS", "")
            .env("ERL_ZFLAGS", "")
            .env("ERL_CRASH_DUMP", &dump)
            .env("ERL_CRASH_DUMP_SECONDS", "30")
            .output_polled()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(1),
            "{}: {}",
            program.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        let contents = std::fs::read(&dump).unwrap();
        std::fs::remove_file(dump).unwrap();
        let contents = String::from_utf8_lossy(&contents);
        frames.map(|frame| {
            contents
                .lines()
                .filter_map(|line| line.split_once("Return addr "))
                .filter_map(|(_, address)| address.split_once(" ("))
                .find_map(|(_, location)| {
                    let (mfa, offset) = location.strip_suffix(')')?.split_once(" + ")?;
                    (mfa == frame).then(|| offset.parse::<usize>().unwrap())
                })
                .unwrap_or_else(|| panic!("{} has no frame for {frame}", program.display()))
        })
    };
    let reference = dump_offsets(&super::listing::erl());
    let arinsal = dump_offsets(&super::listing::arinsal());
    assert_eq!(arinsal, reference, "{frames:?}");
}

#[test]
fn boot_crash_dump_continuations_match_otp() {
    let dir = super::listing::scratch_dir("arm-crash-dump");
    assert_crash_dump_offsets(
        &dir,
        "erlang:halt(\"ARM continuation probe\").",
        ["erl_eval:do_apply/7", "init:start_it/1", "init:do_boot/3"],
    );
    std::fs::remove_dir(dir).unwrap();
}

#[test]
fn crash_dump_continuation_after_fused_return_matches_otp() {
    let dir = super::listing::scratch_dir("arm-return-crash-dump");
    let beam = dir.join("arm_codegen.beam");
    std::fs::write(&beam, compile_assembly()).unwrap();
    assert_crash_dump_offsets(
        &dir,
        &format!(
            "{{ok, Beam}} = file:read_file(\"{}\"), \
             {{module, arm_codegen}} = erlang:load_module(arm_codegen, Beam), \
             arm_codegen:return_one(\"ARM fused return probe\", halt).",
            beam.display()
        ),
        ["arm_codegen:return_one/2"],
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn jit_external_calls_follow_the_published_export() {
    let reference = RefErl::start().expect("OTP 29.1.1");
    let caller = "arm_caller";
    let callee = "arm_callee";
    let driver = reference
        .compile_named(
            caller,
            r#"
-module(arm_caller).
-export([run/1,call/1,tail/1,only/1,id/1]).
id(X) -> X.
call(X) -> {arm_callee:value(X), X}.
tail(X) -> Y = id(X), id(keep), arm_callee:value(Y).
only(X) -> arm_callee:value(X).
run(X) -> {call(X), tail(X), only(X)}.
"#,
            &[],
        )
        .unwrap();
    let versions = [41, 42].map(|version| {
        let source = format!("-module({callee}). -export([value/1]). value(X) -> {{{version},X}}.");
        reference.compile_named(callee, &source, &[]).unwrap()
    });
    reference.load(caller, &driver).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &driver).unwrap();
    for (version, beam) in [41, 42].into_iter().zip(&versions) {
        // code:load_binary/3 on erl: the previous version stays loaded as old code.
        reference.load(callee, beam).unwrap();
        crate::common::load_over(&mut vm, beam).unwrap();
        let value = Tuple(vec![Int(version), Int(99)]);
        let expected = Tuple(vec![
            Tuple(vec![value.clone(), Int(99)]),
            value.clone(),
            value,
        ]);
        assert_eq!(
            reference.call(caller, "run", &[Int(99)]),
            CallResult::Ok(expected.clone())
        );
        let result = vm
            .eval_scheduled(caller, "run", &[arinsal_term::Term::small(99).unwrap()], 1)
            .unwrap();
        assert_eq!(result.term, expected);
    }
}

#[test]
fn jit_local_and_external_funs_keep_captures_across_calls() {
    let module = "arm_funs";
    let source = r#"
-module(arm_funs).
-export([run/2, make/2, ordinary/2, tail/2, export_call/1, add/1]).
make(A, B) -> fun(X) -> {X,A,B} end.
ordinary(F, X) -> {F(X), X}.
tail(F, X) -> F(X).
add(X) -> X+1.
export_call(X) -> F = fun arm_funs:add/1, F(X).
run(A,B) ->
    F = make(A,B),
    {arity,Arity} = erlang:fun_info(F,arity),
    {env,Env} = erlang:fun_info(F,env),
    Error = try tail(not_a_fun, 10) catch error:{badfun,What} -> What end,
    {Arity,Env,ordinary(F,10),tail(F,20),export_call(30),Error}.
"#;
    let reference = RefErl::start().expect("OTP 29.1.1");
    let beam = reference.compile_named(module, source, &[]).unwrap();
    assert_calls(
        &reference,
        module,
        &beam,
        &[(
            "run",
            &[Int(7), Int(8)],
            Tuple(vec![
                Int(1),
                OwnedTerm::list(vec![Int(7), Int(8)]),
                Tuple(vec![Tuple(vec![Int(10), Int(7), Int(8)]), Int(10)]),
                Tuple(vec![Int(20), Int(7), Int(8)]),
                Int(31),
                OwnedTerm::atom("not_a_fun"),
            ]),
        )],
    );
}

#[test]
fn jit_dense_jump_table_spans_the_16_bit_offset_boundary() {
    use std::fmt::Write as _;

    let module = "arm_dense_select";
    let mut source = format!("-module({module}). -export([jump/1]).\n");
    const COUNT: i64 = 16_385;
    for value in 0..COUNT {
        writeln!(source, "jump({value}) -> {};", 100 + value).unwrap();
    }
    source.push_str("jump(_) -> miss.\n");

    let reference = RefErl::start().expect("OTP 29.1.1");
    let beam = reference.compile_named(module, &source, &[]).unwrap();
    assert_calls(
        &reference,
        module,
        &beam,
        &[
            ("jump", &[Int(0)], Int(100)),
            ("jump", &[Int(COUNT - 1)], Int(100 + COUNT - 1)),
            ("jump", &[Int(COUNT)], OwnedTerm::atom("miss")),
        ],
    );
}
