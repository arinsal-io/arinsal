//! Native loader and scheduler fixtures for erts/emulator/beam/jit/beam_jit_main.cpp
//! and asm_load.c, OTP-29.1.1.

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::{VecHeap, from_owned};
use similar_asserts::assert_eq;

fn assert_scheduled_calls(module: &str, source: &str, calls: &[(&str, &[OwnedTerm], OwnedTerm)]) {
    let beam = crate::common::erl_beam(module, source).expect("compile fixture with OTP 29.1.1");
    let reference = RefErl::start().expect("OTP 29.1.1");
    reference.load(module, &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();

    for (function, args, expected) in calls {
        let mut heap = VecHeap::new();
        let regs: Vec<_> = args
            .iter()
            .map(|arg| from_owned(arg, &mut heap).unwrap())
            .collect();
        let actual = vm.eval_scheduled(module, function, &regs, 1).unwrap().term;
        assert_eq!(&actual, expected, "{module}:{function}");
        assert_eq!(
            reference.call(module, function, args),
            CallResult::Ok(actual)
        );
    }
}

#[test]
fn erlc_add_function_runs_through_native_bridge() {
    use OwnedTerm::Int;
    assert_scheduled_calls(
        "native_add",
        "-module(native_add). -export([add/2]). add(A, B) -> A + B.",
        &[("add", &[Int(19), Int(23)], Int(42))],
    );
}

#[test]
fn erlc_list_tuple_guards_run_natively() {
    use OwnedTerm::{Int, Tuple};
    assert_scheduled_calls(
        "native_collections",
        "-module(native_collections).
        -export([first_integer/2, tuple_list/2]).
        first_integer(_Ignored, [Value|_]) when is_integer(Value) -> Value.
        tuple_list(_Ignored, {Value, _}) when is_integer(Value) -> [Value].",
        &[
            (
                "first_integer",
                &[Int(0), OwnedTerm::list(vec![Int(77)])],
                Int(77),
            ),
            (
                "tuple_list",
                &[Int(0), Tuple(vec![Int(99), Int(1)])],
                OwnedTerm::list(vec![Int(99)]),
            ),
        ],
    );
}

#[test]
fn recursive_sum_and_fib_run_natively() {
    use OwnedTerm::Int;
    assert_scheduled_calls(
        "native_recursive",
        "-module(native_recursive).
        -export([sum/2, fib/1]).
        sum(0, Acc) -> Acc;
        sum(N, Acc) -> sum(N - 1, Acc + N).
        fib(N) -> fib_loop(N, 0, 1).
        fib_loop(0, A, _B) -> A;
        fib_loop(N, A, B) -> fib_loop(N - 1, B, A + B).",
        &[
            ("sum", &[Int(10_000_000), Int(0)], Int(50_000_005_000_000)),
            ("fib", &[Int(25)], Int(75_025)),
        ],
    );
}

#[test]
fn otp_logger_reply_return_returns_the_reply_map() {
    use OwnedTerm::{Int, Map, Tuple};
    let atom = OwnedTerm::atom;
    let reply = Int(77);
    let idle = Map(vec![(atom("idle"), atom("true"))]);
    let busy = Map(vec![(atom("idle"), atom("false"))]);
    assert_scheduled_calls(
        "jit_reply_return",
        include_str!("../../../beamjit/tests/fixtures/jit_reply_return.erl"),
        &[
            (
                "reply_return",
                &[reply.clone(), idle.clone()],
                Tuple(vec![atom("reply"), reply.clone(), idle]),
            ),
            (
                "reply_return",
                &[reply.clone(), busy.clone()],
                Tuple(vec![atom("reply"), reply, busy, Int(300)]),
            ),
        ],
    );
}

/// Compare the emitted metadata with the BEAM instructions, including `nif_start` and `on_load`.
#[test]
fn emitter_reports_functions_entry_labels_nif_stubs_and_on_load() {
    use arinsal_spec::Opcode;

    let bytes = crate::common::erl_beam(
        "emit_facts",
        include_str!("../../../beamjit/tests/fixtures/emit_facts.erl"),
    )
    .expect("compile emit_facts with OTP 29.1.1");
    let _node = crate::common::node();
    let (mut stp, _code) =
        arinsal_beamjit::compile_module(&bytes, super::asm_corpus::global_assembler()).unwrap();
    let beam = arinsal_beamops::disasm::read(&bytes).unwrap();
    let mut expected: Vec<(String, u32, u32, bool)> = Vec::new();
    let mut on_load = None;
    let mut after_info = false;
    for instruction in &beam.code {
        match instruction.op {
            Opcode::FuncInfo => {
                let (
                    Some(arinsal_beam::Operand::Atom(name)),
                    Some(arinsal_beam::Operand::U(arity)),
                ) = (instruction.args.get(1), instruction.args.get(2))
                else {
                    panic!("func_info operands");
                };
                expected.push((
                    beam.atom(*name).unwrap().to_owned(),
                    *arity as u32,
                    0,
                    false,
                ));
                after_info = true;
            }
            Opcode::Label if after_info => {
                if let Some(arinsal_beam::Operand::U(label)) = instruction.args.first() {
                    expected.last_mut().unwrap().2 = *label as u32;
                }
                after_info = false;
            }
            Opcode::NifStart => expected.last_mut().unwrap().3 = true,
            Opcode::OnLoad => on_load = expected.len().checked_sub(1),
            _ => {}
        }
    }
    // Each function's entry label follows its `ErtsCodeInfo`.
    let ba = arinsal_beamjit::beamasm_ba(&stp).expect("stp->ba");
    let code = |label| arinsal_beamjit::beamasm_get_code(ba, label).expect("bound label");
    let info_bytes = arinsal_beamasm::common::beam_asm_h::FUNC_INFO_BYTES;
    let found: Vec<_> = ba.functions().iter().map(|&label| code(label)).collect();
    let entries: Vec<_> = expected
        .iter()
        .map(|&(_, _, label, _)| code(label) - info_bytes)
        .collect();
    assert_eq!(found, entries);
    let has_nif_stub = expected.iter().any(|function| function.3);
    assert_eq!(
        arinsal_beamjit::beamasm_get_on_load(ba),
        on_load.map(|index: usize| entries[index])
    );
    assert!(on_load.is_some(), "the fixture has an on_load function");
    assert!(has_nif_stub, "the fixture has a NIF stub");
    arinsal_beamjit::beamasm_delete_assembler(&mut stp);
}
