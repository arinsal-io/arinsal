//! Scheduled root and float-conversion cases for OTP-29.1.1
//! `jit/arm/instr_common.cpp` (test_heap) and `jit/arm/instr_float.cpp` (fconv).

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::{VecHeap, from_owned};
use arinsal_test_child::CommandExt;
use similar_asserts::assert_eq;
use std::{path::Path, process::Command};

const MODULE: &str = "jit_register_roots";
const COLLECT_MODULE: &str = "jit_register_roots_collect";
const COLLECT_SOURCE: &str = r#"
-module(jit_register_roots_collect).
-export([run/7]).

run(A, B, C, D, E, F, G) ->
    Pid = self(),
    Tracer = spawn(fun() -> collect_events(Pid) end),
    1 = erlang:trace(Pid, true, [garbage_collection, {tracer, Tracer}]),
    Roots = jit_register_roots:collect(A, B, C, D, E, F, G),
    1 = erlang:trace(Pid, false, [garbage_collection]),
    Tracer ! done,
    receive {collections, Tracer, Count} ->
        {Roots, erts_debug:same(element(1, Roots), element(8, Roots)), Count}
    end.

collect_events(Pid) ->
    receive done -> ok end,
    Ref = erlang:trace_delivered(Pid),
    Pid ! {collections, self(), count_events(Pid, Ref, false, 0)}.

%% A minor attempt can lead to major GC for the same request (erl_gc.c, garbage_collect).
%% Count completion of the heap growth, including when a minor attempt escalates to a major GC.
count_events(Pid, Ref, Requested, Count) ->
    receive
        {trace, Pid, Tag, [{wordsize, 32768} | _]}
                when Tag =:= gc_minor_start; Tag =:= gc_major_start ->
            count_events(Pid, Ref, true, Count);
        {trace, Pid, Tag, Info} when Requested,
                (Tag =:= gc_minor_end orelse Tag =:= gc_major_end) ->
            case proplists:get_value(heap_block_size, Info) >= 32768 of
                true -> count_events(Pid, Ref, false, Count + 1);
                false -> count_events(Pid, Ref, true, Count)
            end;
        {trace_delivered, Pid, Ref} -> Count
    end.
"#;

fn compile() -> Vec<u8> {
    let output_dir =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{MODULE}-{}", std::process::id()));
    std::fs::create_dir_all(&output_dir).unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/jit_register_roots.S");
    let output = Command::new("erlc")
        .arg("-o")
        .arg(&output_dir)
        .arg(source)
        .output_polled()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let beam = std::fs::read(output_dir.join(format!("{MODULE}.beam"))).unwrap();
    std::fs::remove_dir_all(output_dir).unwrap();
    beam
}

fn run(
    module: &str,
    function: &str,
    args: &[OwnedTerm],
    expected: OwnedTerm,
    driver: Option<&str>,
) {
    let beam = compile();
    let reference = RefErl::start().expect("OTP 29.1.1");
    reference.load(MODULE, &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    if let Some(source) = driver {
        let beam = reference.compile_named(module, source, &[]).unwrap();
        reference.load(module, &beam).unwrap();
        crate::common::load_fixture(&mut vm, &beam).unwrap();
    }
    assert_eq!(
        reference.call(module, function, args),
        CallResult::Ok(expected.clone())
    );

    let mut heap = VecHeap::new();
    let args: Vec<_> = args
        .iter()
        .map(|arg| from_owned(arg, &mut heap).unwrap())
        .collect();
    let actual = vm.eval_scheduled(module, function, &args, 1).unwrap();
    assert_eq!(actual.term, expected);
}

#[test]
fn tuple_pointer_operation_preserves_y_root_across_moving_gc() {
    use OwnedTerm::{Int, Tuple};
    let args: Vec<_> = (0..7)
        .map(|reg| Tuple(vec![Int(reg), Int(reg + 42)]))
        .collect();
    let mut roots = args.clone();
    roots.extend([args[0].clone(), Int(0), Int(42)]);
    run(
        COLLECT_MODULE,
        "run",
        &args,
        Tuple(vec![Tuple(roots), OwnedTerm::atom("true"), Int(1)]),
        Some(COLLECT_SOURCE),
    );
}

#[test]
fn float_runtime_preserves_register_backed_values() {
    use OwnedTerm::{BigInt, Float, Int, Tuple};
    let bignum = BigInt(arinsal_etf::BigInt::from(1i128 << 80));
    let regs = [Int(11), Int(22), Int(33), Int(44), Int(55)];
    let mut args = vec![bignum];
    args.extend_from_slice(&regs);
    let mut expected = vec![Float((1u128 << 80) as f64)];
    expected.extend(regs);
    run(MODULE, "convert", &args, Tuple(expected), None);
}
