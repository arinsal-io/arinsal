#![cfg(target_arch = "aarch64")]
use arinsal_term_test_symbols as _;

use arinsal_a64::enc::Gpr;
use arinsal_beamasm::{
    ExitReason, ProcessHeader, SchedulerRegisters, enter_native,
    fun::{FunCallTag, FunResolver},
    module::{ArgVal, BeamModuleAssembler, FinalizedModule},
};
use arinsal_term::{ERTS_ADDRESSV_SIZE, export_get_or_make_stub, export_lambda, global_atoms};
use similar_asserts::assert_eq;

extern "C" fn resolve_normal(
    process: *mut ProcessHeader,
    fun: u64,
    arity: u32,
    _: *mut u64,
) -> usize {
    let target =
        arinsal_beamasm::rt::process_header_mut(process, |header| header.self_pid as usize);
    resolve(fun, arity, target)
}

extern "C" fn resolve_tail(
    process: *mut ProcessHeader,
    fun: u64,
    arity: u32,
    _: *mut u64,
) -> usize {
    let target =
        arinsal_beamasm::rt::process_header_mut(process, |header| header.self_pid as usize);
    resolve(fun, arity, target)
}

extern "C" fn resolve_export(
    process: *mut ProcessHeader,
    fun: u64,
    arity: u32,
    _: *mut u64,
) -> usize {
    let (expected, target) = arinsal_beamasm::rt::process_header_mut(process, |header| {
        (header.exc.fvalue, header.self_pid as usize)
    });
    if arity == 1 && fun == expected {
        target
    } else {
        0
    }
}

fn resolve(fun: u64, arity: u32, target: usize) -> usize {
    if fun & 7 != 2 {
        return 0;
    }
    if arity != 1 {
        return 0;
    }
    target
}

fn target_code(asm: &mut BeamModuleAssembler, label: u32, pop_frame: bool, sum_captures: bool) {
    asm.emit_i_func_label(label).unwrap();
    if pop_frame {
        asm.emit_leave_frame().unwrap();
    }
    if sum_captures {
        asm.emit_raw(|e| {
            e.asr_imm(Gpr::x(10), Gpr::x(25), 4)?;
            e.asr_imm(Gpr::x(11), Gpr::x(26), 4)?;
            e.asr_imm(Gpr::x(12), Gpr::x(27), 4)?;
            e.add_reg(
                Gpr::x(10),
                Gpr::x(10),
                Gpr::x(11),
                arinsal_a64::enc::Shift::Lsl,
                0,
            )?;
            e.add_reg(
                Gpr::x(10),
                Gpr::x(10),
                Gpr::x(12),
                arinsal_a64::enc::Shift::Lsl,
                0,
            )?;
            e.lsl_imm(Gpr::x(25), Gpr::x(10), 4)?;
            e.orr_imm(Gpr::x(25), Gpr::x(25), 15)?;
            e.mov_reg(Gpr::x(0), Gpr::xzr())?;
            e.ret(Gpr::x(30))
        })
        .unwrap();
    } else {
        asm.emit_raw(|e| {
            e.mov_reg(Gpr::x(0), Gpr::xzr())?;
            e.ret(Gpr::x(30))
        })
        .unwrap();
    }
}

fn execute(
    module: &FinalizedModule,
    header: &mut ProcessHeader,
    regs: &mut SchedulerRegisters,
    stack: &mut [u64; 64],
) {
    execute_to(module, header, regs, stack, ExitReason::Returned);
}

/// [`execute`] for a function leaving with `exit`: an exception no catch takes leaves
/// through `do_schedule` (handle_error returned NULL).
fn execute_to(
    module: &FinalizedModule,
    header: &mut ProcessHeader,
    regs: &mut SchedulerRegisters,
    stack: &mut [u64; 64],
    exit: ExitReason,
) {
    header.stop = stack.as_mut_ptr().wrapping_add(stack.len());
    header.fcalls = 100;
    assert_eq!(enter_native(header, regs, &module.entry(1).unwrap()), exit);
}

#[cfg(target_arch = "aarch64")]
#[test]
fn native_i_make_fun3() {
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(arinsal_beamasm::test_sched::yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.emit_i_make_fun3(
        ArgVal::X(1),
        0,
        3,
        &[ArgVal::Immediate(79), ArgVal::Immediate(111)],
    )
    .unwrap();
    asm.emit_raw(|e| {
        e.mov_reg(Gpr::x(0), Gpr::xzr())?;
        e.ret(Gpr::x(30))
    })
    .unwrap();
    let mut module = asm.finalize().unwrap();
    FinalizedModule::patch_lambda(&mut module.memory, &module.lambda_patches[&0], 0x1234).unwrap();
    let mut heap = [0u64; 16];
    let mut header = ProcessHeader {
        htop: heap.as_mut_ptr(),
        heap: heap.as_mut_ptr(),
        hend: heap.as_mut_ptr().wrapping_add(heap.len()),
        ..ProcessHeader::default()
    };
    let mut regs = SchedulerRegisters::default();
    let mut stack = [0u64; 64];
    execute(&module, &mut header, &mut regs, &mut stack);
    assert_eq!(regs.x_reg_array[1].tagged_word() & !7, heap.as_ptr() as u64);
    assert_eq!(&heap[..4], &[3 << 8 | 2 << 16 | 0x14, 0x1234, 79, 111]);
}

#[cfg(target_arch = "aarch64")]
#[test]
fn native_i_make_fun3_entry_matches_interpreter_layout() {
    let entry = std::sync::Arc::new(arinsal_term::FunEntry {
        dispatch_target: Default::default(),
        pend_purge_address: Default::default(),
        module: arinsal_term::Atom(1),
        arity: 1,
        index: 0,
        uniq: [0; 16],
        old_uniq: 0,
        old_index: 0,
        pid: arinsal_term::Term::pid(0, 0).unwrap(),
        dispatch: Default::default(),
        dispatch_epoch: Default::default(),
    });
    let entry_ptr = std::sync::Arc::as_ptr(&entry) as u64;
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(arinsal_beamasm::test_sched::yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.emit_enter_frame().unwrap();
    asm.emit_i_make_fun3(
        ArgVal::X(1),
        0,
        1,
        &[ArgVal::Immediate(79), ArgVal::Immediate(111)],
    )
    .unwrap();
    asm.emit_leave_frame().unwrap();
    asm.emit_raw(|e| {
        e.mov_reg(Gpr::x(0), Gpr::xzr())?;
        e.ret(Gpr::x(30))
    })
    .unwrap();
    let mut module = asm.finalize().unwrap();
    FinalizedModule::patch_lambda(
        &mut module.memory,
        &module.lambda_patches[&0],
        entry_ptr as usize,
    )
    .unwrap();
    let mut heap = [0u64; 16];
    let mut header = ProcessHeader {
        htop: heap.as_mut_ptr(),
        heap: heap.as_mut_ptr(),
        hend: heap.as_mut_ptr().wrapping_add(heap.len()),
        ..ProcessHeader::default()
    };
    let mut regs = SchedulerRegisters::default();
    let mut stack = [0u64; 64];
    execute(&module, &mut header, &mut regs, &mut stack);
    assert_eq!(regs.x_reg_array[1].tagged_word() & !7, heap.as_ptr() as u64);
    assert_eq!(&heap[..4], &[1 << 8 | 2 << 16 | 0x14, entry_ptr, 79, 111]);
}

#[cfg(target_arch = "aarch64")]
#[test]
fn native_i_lambda_trampoline() {
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(arinsal_beamasm::test_sched::yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.emit_enter_frame().unwrap();
    asm.emit_i_make_fun3(
        ArgVal::X(1),
        0,
        3,
        &[ArgVal::Immediate(79), ArgVal::Immediate(111)],
    )
    .unwrap();
    asm.emit_i_call_fun2(FunCallTag::Lambda(2), 1, ArgVal::X(1), unused_resolver)
        .unwrap();
    asm.emit_leave_frame().unwrap();
    asm.emit_raw(|e| {
        e.mov_reg(Gpr::x(0), Gpr::xzr())?;
        e.ret(Gpr::x(30))
    })
    .unwrap();
    asm.emit_i_lambda_trampoline(2, 3, 3, 2).unwrap();
    target_code(&mut asm, 3, true, true);
    let module = asm.finalize().unwrap();
    let mut heap = [0u64; 16];
    let mut header = ProcessHeader {
        htop: heap.as_mut_ptr(),
        heap: heap.as_mut_ptr(),
        hend: heap.as_mut_ptr().wrapping_add(heap.len()),
        ..ProcessHeader::default()
    };
    let mut regs = SchedulerRegisters::default();
    regs.x_reg_array[0] = arinsal_beamasm::rt::fixture_term(31);
    let mut stack = [0u64; 64];
    execute(&module, &mut header, &mut regs, &mut stack);
    assert_eq!(regs.x_reg_array[0], arinsal_beamasm::rt::fixture_term(191));
}

extern "C" fn unused_resolver(_: *mut ProcessHeader, _: u64, _: u32, _: *mut u64) -> usize {
    0
}

#[cfg(target_arch = "aarch64")]
#[test]
fn native_i_call_fun() {
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(arinsal_beamasm::test_sched::yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.emit_enter_frame().unwrap();
    asm.emit_i_call_fun(1, resolve_normal).unwrap();
    asm.emit_leave_frame().unwrap();
    asm.emit_raw(|e| {
        e.mov_reg(Gpr::x(0), Gpr::xzr())?;
        e.ret(Gpr::x(30))
    })
    .unwrap();
    target_code(&mut asm, 2, true, false);
    let module = asm.finalize().unwrap();
    let mut header = ProcessHeader {
        self_pid: module.entries[&2] as usize as u64,
        ..ProcessHeader::default()
    };
    let mut thing = [0u64; 2];
    let mut dispatch = [0u64; 1];
    let fun = local_fun_words(&mut thing, &mut dispatch, module.entries[&2] as usize, 1);
    let mut regs = SchedulerRegisters::default();
    regs.x_reg_array[0] = arinsal_beamasm::rt::fixture_term(31);
    regs.x_reg_array[1] = arinsal_beamasm::rt::fixture_term(fun);
    let mut stack = [0u64; 64];
    execute(&module, &mut header, &mut regs, &mut stack);
    assert_eq!(regs.x_reg_array[0], arinsal_beamasm::rt::fixture_term(31));
}

#[cfg(target_arch = "aarch64")]
#[test]
fn native_i_call_fun_last() {
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(arinsal_beamasm::test_sched::yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.emit_enter_frame().unwrap();
    asm.emit_i_call_fun_last(1, 0, resolve_tail).unwrap();
    target_code(&mut asm, 2, false, false);
    let module = asm.finalize().unwrap();
    let mut header = ProcessHeader {
        self_pid: module.entries[&2] as usize as u64,
        ..ProcessHeader::default()
    };
    let mut thing = [0u64; 2];
    let mut dispatch = [0u64; 1];
    let fun = local_fun_words(&mut thing, &mut dispatch, module.entries[&2] as usize, 1);
    let mut regs = SchedulerRegisters::default();
    regs.x_reg_array[0] = arinsal_beamasm::rt::fixture_term(31);
    regs.x_reg_array[1] = arinsal_beamasm::rt::fixture_term(fun);
    let mut stack = [0u64; 64];
    execute(&module, &mut header, &mut regs, &mut stack);
    assert_eq!(regs.x_reg_array[0], arinsal_beamasm::rt::fixture_term(31));
}

#[cfg(target_arch = "aarch64")]
#[test]
fn native_i_call_fun2() {
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(arinsal_beamasm::test_sched::yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.emit_enter_frame().unwrap();
    asm.emit_i_call_fun2(FunCallTag::Dynamic, 1, ArgVal::X(1), resolve_normal)
        .unwrap();
    asm.emit_leave_frame().unwrap();
    asm.emit_raw(|e| {
        e.mov_reg(Gpr::x(0), Gpr::xzr())?;
        e.ret(Gpr::x(30))
    })
    .unwrap();
    target_code(&mut asm, 2, true, false);
    let module = asm.finalize().unwrap();
    let mut header = ProcessHeader {
        self_pid: module.entries[&2] as usize as u64,
        ..ProcessHeader::default()
    };
    let mut thing = [0u64; 2];
    let mut dispatch = [0u64; 1];
    let fun = local_fun_words(&mut thing, &mut dispatch, module.entries[&2] as usize, 1);
    let mut regs = SchedulerRegisters::default();
    regs.x_reg_array[0] = arinsal_beamasm::rt::fixture_term(31);
    regs.x_reg_array[1] = arinsal_beamasm::rt::fixture_term(fun);
    let mut stack = [0u64; 64];
    execute(&module, &mut header, &mut regs, &mut stack);
    assert_eq!(regs.x_reg_array[0], arinsal_beamasm::rt::fixture_term(31));
}

#[cfg(target_arch = "aarch64")]
#[test]
fn native_i_call_fun2_exported_fun_m_f_1() {
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(arinsal_beamasm::test_sched::yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.emit_enter_frame().unwrap();
    asm.emit_i_call_fun2(FunCallTag::Dynamic, 1, ArgVal::X(1), resolve_export)
        .unwrap();
    asm.emit_leave_frame().unwrap();
    asm.emit_raw(|e| {
        e.mov_reg(Gpr::x(0), Gpr::xzr())?;
        e.ret(Gpr::x(30))
    })
    .unwrap();
    target_code(&mut asm, 2, true, false);
    let module = asm.finalize().unwrap();

    let module_atom = global_atoms().intern("m").unwrap();
    let function_atom = global_atoms().intern("f").unwrap();
    // A node-owned export entry: its addresses enter the target in every code index, like
    // erts' `Export.dispatch`, and a fun of it is called through them.
    let target = module.entries[&2] as usize;
    let entry = export_get_or_make_stub(module_atom, function_atom, 1);
    for ix in 0..ERTS_ADDRESSV_SIZE {
        entry.set_address(ix, target);
    }
    let export_term = export_lambda(module_atom, function_atom, 1);
    let export_bits = arinsal_beamasm::rt::term_bits(export_term);

    let mut header = ProcessHeader {
        self_pid: module.entries[&2] as usize as u64,
        exc: arinsal_beamasm::ExcFields {
            fvalue: export_bits,
            ..Default::default()
        },
        ..ProcessHeader::default()
    };
    let mut regs = SchedulerRegisters::default();
    regs.x_reg_array[0] = arinsal_beamasm::rt::fixture_term(31);
    regs.x_reg_array[1] = arinsal_beamasm::rt::fixture_term(export_bits);
    let mut stack = [0u64; 64];
    execute(&module, &mut header, &mut regs, &mut stack);
    assert_eq!(regs.x_reg_array[0], arinsal_beamasm::rt::fixture_term(31));
}

#[cfg(target_arch = "aarch64")]
#[test]
fn native_i_call_fun2_last() {
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(arinsal_beamasm::test_sched::yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.emit_enter_frame().unwrap();
    asm.emit_i_call_fun2_last(FunCallTag::Dynamic, 1, ArgVal::X(1), 0, resolve_tail)
        .unwrap();
    target_code(&mut asm, 2, false, false);
    let module = asm.finalize().unwrap();
    let mut header = ProcessHeader {
        self_pid: module.entries[&2] as usize as u64,
        ..ProcessHeader::default()
    };
    let mut thing = [0u64; 2];
    let mut dispatch = [0u64; 1];
    let fun = local_fun_words(&mut thing, &mut dispatch, module.entries[&2] as usize, 1);
    let mut regs = SchedulerRegisters::default();
    regs.x_reg_array[0] = arinsal_beamasm::rt::fixture_term(31);
    regs.x_reg_array[1] = arinsal_beamasm::rt::fixture_term(fun);
    let mut stack = [0u64; 64];
    execute(&module, &mut header, &mut regs, &mut stack);
    assert_eq!(regs.x_reg_array[0], arinsal_beamasm::rt::fixture_term(31));
}

#[cfg(target_arch = "aarch64")]
#[test]
fn native_call_fun_errors_badfun_and_badarity() {
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(arinsal_beamasm::test_sched::yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.emit_i_call_fun(1, resolve_badfun).unwrap();
    let module = asm.finalize().unwrap();
    let mut header = ProcessHeader::default();
    let mut regs = SchedulerRegisters::default();
    regs.x_reg_array[1] = arinsal_beamasm::rt::fixture_term(15);
    let mut stack = [0u64; 64];
    execute_to(
        &module,
        &mut header,
        &mut regs,
        &mut stack,
        ExitReason::Yield,
    );
    assert_eq!(
        header.exc.freason,
        arinsal_beamasm::exc::EXC_ERROR,
        "badfun"
    );

    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(arinsal_beamasm::test_sched::yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.emit_i_call_fun(2, resolve_badfun).unwrap();
    let module = asm.finalize().unwrap();
    header = ProcessHeader {
        exc: arinsal_beamasm::ExcFields {
            fvalue: 2,
            ..Default::default()
        },
        ..ProcessHeader::default()
    };
    regs = SchedulerRegisters::default();
    let mut thing = [0u64; 2];
    let mut dispatch = [0u64; 1];
    regs.x_reg_array[2] =
        arinsal_beamasm::rt::fixture_term(local_fun_words(&mut thing, &mut dispatch, 0, 1));
    stack = [0u64; 64];
    execute_to(
        &module,
        &mut header,
        &mut regs,
        &mut stack,
        ExitReason::Yield,
    );
    assert_eq!(
        header.exc.freason,
        arinsal_beamasm::exc::EXC_EXIT,
        "badarity"
    );
}

extern "C" fn resolve_badfun(
    process: *mut ProcessHeader,
    fun: u64,
    arity: u32,
    _: *mut u64,
) -> usize {
    if fun & 7 != 2 {
        arinsal_beamasm::rt::process_header_mut(process, |header| {
            header.exc.freason = arinsal_beamasm::exc::EXC_ERROR;
            header.exc.fvalue = fun;
        });
        return 0;
    }
    let badarity =
        arinsal_beamasm::rt::process_header_mut(process, |header| header.exc.fvalue == 2);
    if arity != 1 || badarity {
        arinsal_beamasm::rt::process_header_mut(process, |header| {
            header.exc.freason = arinsal_beamasm::exc::EXC_EXIT;
            header.exc.fvalue = fun;
        });
        return 0;
    }
    0
}

fn local_fun_words(thing: &mut [u64; 2], dispatch: &mut [u64; 1], target: usize, arity: u8) -> u64 {
    dispatch[0] = target as u64;
    thing[0] = (u64::from(arity) << 8) | 0x14;
    thing[1] = dispatch.as_ptr() as u64;
    thing.as_ptr() as u64 | 2
}

#[allow(dead_code)]
fn _resolver_contract(_: FunResolver) {}
