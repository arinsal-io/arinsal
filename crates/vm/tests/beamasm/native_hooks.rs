use arinsal_a64::enc::Gpr;
use arinsal_beamasm::{
    ExitReason, SchedulerRegisters, enter_native_raw,
    module::{ArgVal, BeamModuleAssembler},
    types::{ArgType, TypedArg},
};
use arinsal_difftest::RefErl;
use arinsal_term::{ProcessHeap, Term, TermBuilder, TermKind, raw::bignum_to_i128};
use arinsal_vm::Process;
use similar_asserts::assert_eq;

fn run(
    process: &mut Process,
    registers: &mut SchedulerRegisters,
    emit: impl FnOnce(&mut BeamModuleAssembler),
) -> ExitReason {
    let mut asm = BeamModuleAssembler::new();
    asm.set_bif_fragments(global_assembler().bif_fragments());
    asm.set_yield_fragments(global_assembler().yield_entries());
    asm.emit_i_func_label(1).unwrap();
    // Fragment calls clobber LR; keep the return address in scratch memory (a stack word
    // would be scanned by the GC cases).
    let cp_slot = std::mem::offset_of!(SchedulerRegisters, extra_tmp) as u32 + 2 * 8;
    asm.emit_raw(|e| e.str_uoff(Gpr::x(30), Gpr::x(19), cp_slot))
        .unwrap();
    emit(&mut asm);
    asm.emit_raw(|e| {
        e.mov_reg(Gpr::x(0), Gpr::xzr())?;
        e.ldr_uoff(Gpr::x(30), Gpr::x(19), cp_slot)?;
        e.ret(Gpr::x(30))
    })
    .unwrap();
    let module = asm.finalize().unwrap();
    let saved = process.heap.abi.arity;
    // copy_in_registers / copy_out_registers around the slice, as process_main does.
    process.copy_in_registers(&mut registers.x_reg_array);
    // SAFETY: The code follows the BeamAsm ABI and the process plus register
    // storage remain exclusively borrowed for this synchronous native call.
    let result = unsafe {
        enter_native_raw(
            process.native_header(),
            registers,
            module.entries[&1].cast(),
        )
    };
    process.heap.abi.arity = saved;
    process.copy_out_registers(&registers.x_reg_array);
    result
}

// The VM's `erts_garbage_collect_nobump` (erl_gc.rs), the function the VM's own
// `garbage_collect` fragment calls.
unsafe extern "C" {
    safe fn erts_garbage_collect_nobump(
        c_p: *mut arinsal_beamasm::ProcessHeader,
        need: usize,
        objv: *mut u64,
        nobj: i32,
        fcalls: i32,
    ) -> i32;
}

/// The process-wide `ga` fragments, built as the VM builds them. The arithmetic ones call the
/// VM's erts runtime symbols (erl_arith.rs). No case here raises, so the exception resolver
/// is never entered.
fn global_assembler() -> &'static arinsal_beamasm::beam_asm_global::BeamGlobalAssembler {
    use arinsal_beamasm::beam_asm_global::{BeamGlobalAssembler, ProcessOffsets};
    static GLOBAL: std::sync::OnceLock<BeamGlobalAssembler> = std::sync::OnceLock::new();
    extern "C" fn unused() {
        unreachable!("no case raises")
    }
    GLOBAL.get_or_init(|| {
        BeamGlobalAssembler::new(
            ProcessOffsets {
                state: arinsal_vm::PROCESS_STATE_OFFSET as u32,
                sig_qs_save: arinsal_vm::PROCESS_SIGQ_SAVE_OFFSET as u32,
                message_term: arinsal_vm::ERTS_MESSAGE_TERM_OFFSET as u32,
                def_arg_reg5: arinsal_vm::PROCESS_DEF_ARG_REG5_OFFSET as u32,
            },
            erts_garbage_collect_nobump as *const () as usize,
            unused as *const () as usize,
            unused as *const () as usize,
            unused_receive_helper,
            unused_decode_dist,
            unused_wait,
            unused_wait,
            Default::default(),
            Default::default(),
        )
        .unwrap()
    })
}

extern "C" fn unused_receive_helper(
    _: *mut arinsal_beamasm::ProcessHeader,
    _: i32,
    _: i32,
    _: *mut u64,
    _: *mut i32,
) -> i32 {
    unreachable!("no case loops a mailbox")
}

extern "C" fn unused_decode_dist(
    _: *mut arinsal_beamasm::ProcessHeader,
    _: *mut arinsal_beamasm::ErtsMessage,
) -> *mut arinsal_beamasm::ErtsMessage {
    unreachable!("no case loops a mailbox")
}

extern "C" fn unused_wait(_: *mut arinsal_beamasm::ProcessHeader, _: usize) {
    unreachable!("no case waits")
}

fn bits(term: Term) -> u64 {
    // SAFETY: Each test keeps the owning process heap alive through execution.
    unsafe { term.raw_bits() }
}

fn from_bits(bits: u64) -> Term {
    // SAFETY: Native X values contain tagged BEAM terms.
    unsafe { Term::from_raw_bits(bits) }
}

fn make_big(heap: &mut ProcessHeap, value: i128) -> Term {
    TermBuilder::new(heap).int_from_i128(value)
}

#[test]
fn arith_overflow_makes_bignum() {
    let mut process = crate::common::node().new_process();
    let lhs = make_big(&mut process.heap, (1_i128 << 59) - 1);
    let rhs = Term::small(1).unwrap();
    process.set_arity_arg_reg(2);
    process.arg_reg_mut()[0] = lhs;
    process.arg_reg_mut()[1] = rhs;
    let mut registers = SchedulerRegisters::default();
    registers.x_reg_array[0] = arinsal_beamasm::rt::fixture_term(bits(lhs));
    registers.x_reg_array[1] = arinsal_beamasm::rt::fixture_term(bits(rhs));
    assert_eq!(
        run(&mut process, &mut registers, |asm| {
            asm.emit_i_plus(
                TypedArg::new(ArgVal::X(0), ArgType::ANY),
                TypedArg::new(ArgVal::X(1), ArgType::ANY),
                ArgVal::X(1),
            )
            .unwrap();
        }),
        ExitReason::Returned
    );
    let result = from_bits(registers.x_reg_array[1].tagged_word());
    assert_eq!(result.classify(), TermKind::Number);
    // Observe the boxed result before the owned ETF conversion narrows it to i64.
    assert_eq!(bignum_to_i128(result), Some(1_i128 << 59));
}

// erts emit_i_plus with a failure label: `erts_mixed_plus` returns THE_NON_VALUE with
// `c_p->freason` BADARITH and the code branches to the label, the destination untouched.
#[test]
fn guard_badarith_branches_to_the_fail_label() {
    let mut process = crate::common::node().new_process();
    let lhs = Term::atom(arinsal_term::atoms::TRUE);
    let rhs = Term::small(1).unwrap();
    process.set_arity_arg_reg(2);
    process.arg_reg_mut()[0] = lhs;
    process.arg_reg_mut()[1] = rhs;
    let mut registers = SchedulerRegisters::default();
    registers.x_reg_array[0] = arinsal_beamasm::rt::fixture_term(bits(lhs));
    registers.x_reg_array[1] = arinsal_beamasm::rt::fixture_term(bits(rhs));
    assert_eq!(
        run(&mut process, &mut registers, |asm| {
            asm.emit_i_plus_with_fail(
                TypedArg::new(ArgVal::X(0), ArgType::ANY),
                TypedArg::new(ArgVal::X(1), ArgType::ANY),
                ArgVal::X(1),
                2,
            )
            .unwrap();
            asm.emit_label(2).unwrap();
        }),
        ExitReason::Returned
    );
    assert_eq!(registers.x_reg_array[1].tagged_word(), bits(rhs));
    assert_eq!(
        process.native_header().exc.freason,
        arinsal_beamasm::exc::EXC_BADARITH
    );
    let badarith = arinsal_term::global_atoms().intern("badarith").unwrap();
    assert_eq!(
        from_bits(process.native_header().exc.fvalue).as_atom(),
        Some(badarith)
    );

    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping interpreted try portion");
        return;
    };
    let beam = reference
        .compile_named(
            "native_hook_try",
            "-module(native_hook_try). -export([caught/0]). caught() -> try 1 div 0 catch error:badarith -> caught end.",
            &[],
        )
        .unwrap();
    let mut vm = crate::common::node();
    vm.load_bytes(&beam).unwrap();
    let result = vm.eval_exported("native_hook_try", "caught", &[]).unwrap();
    let atom = result.term.as_atom().unwrap();
    assert_eq!(arinsal_term::global_atoms().text(atom), Some("caught"));
}
