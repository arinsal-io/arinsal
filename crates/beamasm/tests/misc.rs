#![cfg(target_arch = "aarch64")]
use arinsal_term_test_symbols as _;

use arinsal_a64::enc::Gpr;
use arinsal_beamasm::{
    ExitReason, ProcessHeader, SchedulerRegisters, enter_native,
    misc::{self, ApplyKind},
    module::{ArgVal, BeamModuleAssembler, FinalizedModule},
};
use similar_asserts::assert_eq;

mod common;

/// The process-wide fragments (`ga`), built once with zero runtime helpers.
fn fragments() -> &'static arinsal_beamasm::beam_asm_global::BeamGlobalAssembler {
    static GLOBAL: std::sync::OnceLock<arinsal_beamasm::beam_asm_global::BeamGlobalAssembler> =
        std::sync::OnceLock::new();
    GLOBAL.get_or_init(|| common::global_assembler(0))
}

/// Export whose `addresses[*]` is `target`, returned by the test `fixed_apply` stub via `c_p->id`.
fn apply_export(target: usize) -> u64 {
    let export = Box::leak(Box::new(arinsal_beamasm::bif::ExportEntry::with_addresses(
        arinsal_term::atoms::ERLANG,
        arinsal_term::atoms::APPLY,
        1,
        target,
        target,
    )));
    std::ptr::from_ref(export) as u64
}

fn target(asm: &mut BeamModuleAssembler) {
    asm.emit_i_func_label(2).unwrap();
    asm.emit_raw(|e| {
        e.mov_const(Gpr::x(25), 0xabc)?;
        e.mov_reg(Gpr::x(0), Gpr::xzr())?;
        e.ret(Gpr::x(30))
    })
    .unwrap();
}

fn execute(
    module: &FinalizedModule,
    mut header: ProcessHeader,
    values: [u64; 3],
) -> (ProcessHeader, SchedulerRegisters, ExitReason) {
    let mut regs = SchedulerRegisters::default();
    arinsal_beamasm::rt::set_fixture_words(&mut regs.x_reg_array[..3], &values);
    let mut stack = [0_u64; 64];
    header.stop = stack.as_mut_ptr().wrapping_add(stack.len());
    header.fcalls = 100;
    let result = enter_native(&mut header, &mut regs, &module.entry(1).unwrap());
    (header, regs, result)
}

fn tagged(value: u64) -> u64 {
    (value << 4) | 15
}

/// The term `send_2` returns: a tagged small, so the fragment takes its success path.
const SENT: u64 = (0x789 << 4) | 15;

/// `bif_table[BIF_send_2].f` for the test: `(c_p, reg, I)`.
extern "C" fn send_2(_: *mut ProcessHeader, _: *mut u64, _: u64) -> u64 {
    SENT
}

#[cfg(target_arch = "aarch64")]
#[test]
fn native_send() {
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:612-624 (emit_send), OTP-29.1.1:
    // `call_light_bif_shared` with ARG4 = the send/2 export and ARG8 = bif_table[send_2].f.
    let fragments = fragments();
    let export = Box::leak(Box::new(arinsal_beamasm::bif::ExportEntry::with_addresses(
        arinsal_term::atoms::ERLANG,
        arinsal_term::atoms::ERLANG,
        2,
        0,
        0,
    )));
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(arinsal_beamasm::test_sched::yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.emit_enter_frame().unwrap();
    asm.emit_send(
        fragments.call_light_bif(),
        std::ptr::from_ref(export) as usize,
        send_2 as *const () as usize,
    )
    .unwrap();
    asm.emit_leave_frame().unwrap();
    asm.emit_raw(|e| {
        e.mov_reg(Gpr::x(0), Gpr::xzr())?;
        e.ret(Gpr::x(30))
    })
    .unwrap();
    let module = asm.finalize().unwrap();
    let (_, regs, outcome) = execute(&module, ProcessHeader::default(), [0x123, 0x456, 0]);
    assert_eq!(outcome, ExitReason::Returned);
    assert_eq!(regs.x_reg_array[0], arinsal_beamasm::rt::fixture_term(SENT));
}

#[cfg(target_arch = "aarch64")]
#[test]
fn native_apply() {
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(arinsal_beamasm::test_sched::yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.emit_enter_frame().unwrap();
    misc::emit_apply_call(&mut asm, ApplyKind::Fixed(1)).unwrap();
    asm.emit_leave_frame().unwrap();
    asm.emit_raw(|e| e.ret(Gpr::x(30))).unwrap();
    target(&mut asm);
    let module = asm.finalize().unwrap();
    let header = ProcessHeader {
        self_pid: apply_export(module.entries[&2] as usize),
        ..ProcessHeader::default()
    };
    let (header, regs, outcome) = execute(&module, header, [0x44, 1, 0]);
    assert_eq!(outcome, ExitReason::Returned);
    assert_eq!(
        regs.x_reg_array[0],
        arinsal_beamasm::rt::fixture_term(0xabc)
    );
    assert_eq!(header.exc.fvalue, 1);
}

#[cfg(target_arch = "aarch64")]
#[test]
fn native_apply_last() {
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(arinsal_beamasm::test_sched::yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.emit_enter_frame().unwrap();
    asm.allocate(2, 0).unwrap();
    misc::emit_apply_tail(&mut asm, ApplyKind::Fixed(1), 2).unwrap();
    target(&mut asm);
    let module = asm.finalize().unwrap();
    let header = ProcessHeader {
        self_pid: apply_export(module.entries[&2] as usize),
        ..ProcessHeader::default()
    };
    let (_, regs, outcome) = execute(&module, header, [0x55, 1, 0]);
    assert_eq!(outcome, ExitReason::Returned);
    assert_eq!(
        regs.x_reg_array[0],
        arinsal_beamasm::rt::fixture_term(0xabc)
    );
}

#[cfg(target_arch = "aarch64")]
#[test]
fn native_bs_set_position() {
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(arinsal_beamasm::test_sched::yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.emit_bs_set_position(ArgVal::X(0), ArgVal::X(1))
        .unwrap();
    asm.emit_raw(|e| {
        e.mov_reg(Gpr::x(0), Gpr::xzr())?;
        e.ret(Gpr::x(30))
    })
    .unwrap();
    let module = asm.finalize().unwrap();
    let mut context = [0_u64; 4];
    context[2] = 99;
    let ctx = context.as_mut_ptr() as u64 | 2;
    let (_, _, outcome) = execute(&module, ProcessHeader::default(), [ctx, tagged(7), 0]);
    assert_eq!(outcome, ExitReason::Returned);
    assert_eq!(context[2], 7);
}

fn apply_fun_module(
    fragments: &arinsal_beamasm::beam_asm_global::BeamGlobalAssembler,
) -> FinalizedModule {
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(fragments.yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.emit_enter_frame().unwrap();
    misc::emit_apply_call(&mut asm, ApplyKind::Apply2).unwrap();
    asm.emit_leave_frame().unwrap();
    asm.emit_raw(|e| {
        e.mov_reg(Gpr::x(0), Gpr::xzr())?;
        e.ret(Gpr::x(30))
    })
    .unwrap();
    // The applied function returns its arguments untouched.
    asm.emit_i_func_label(2).unwrap();
    asm.emit_raw(|e| {
        e.mov_reg(Gpr::x(0), Gpr::xzr())?;
        e.ret(Gpr::x(30))
    })
    .unwrap();
    asm.finalize().unwrap()
}

// `apply/2` unpacks its argument list into X0.. and calls the fun with that arity.
#[cfg(target_arch = "aarch64")]
#[test]
fn native_apply_fun_unpacks_arguments() {
    let fragments = fragments();
    let module = apply_fun_module(fragments);
    let header = ProcessHeader::default();
    // [7, 8, 9] as three cons cells.
    let mut cells = [0_u64; 6];
    let base = cells.as_mut_ptr() as u64;
    cells[0] = tagged(7);
    cells[1] = (base + 16) | 1;
    cells[2] = tagged(8);
    cells[3] = (base + 32) | 1;
    cells[4] = tagged(9);
    cells[5] = 0x3b;
    // Native code reads the cells through `base`.
    std::hint::black_box(&cells);
    let (header, regs, outcome) = execute(&module, header, [tagged(1), base | 1, 0]);
    // X0 is no fun: `handle_call_fun_error` raises badfun (instr_fun.cpp:79-90); no catch
    // takes it, so the process leaves through `do_schedule`.
    assert_eq!(outcome, ExitReason::Yield);
    assert_eq!(header.exc.freason, arinsal_beamasm::exc::EXC_BADFUN);
    assert_eq!(header.exc.fvalue, tagged(1));
    for (index, value) in [7, 8, 9].into_iter().enumerate() {
        assert_eq!(
            regs.x_reg_array[index],
            arinsal_beamasm::rt::fixture_term(tagged(value))
        );
    }
}

// An improper argument list raises badarg with X0/X1 intact (erts emit_apply_fun_shared,
// `raise_error`); `c_p->current` is not touched. The `ARG4 = &apply_mfa` that
// `handle_error` turns into the `{erlang,apply,2}` frame is checked against erts by the VM's
// `jit_apply` differential (`a2(Clo, [1 | 2])`), which runs the real `handle_error`.
#[cfg(target_arch = "aarch64")]
#[test]
fn native_apply_fun_improper_list_raises_badarg() {
    let fragments = fragments();
    let module = apply_fun_module(fragments);
    let cells = [tagged(7), tagged(8)];
    let list = cells.as_ptr() as u64 | 1;
    let (header, regs, _) = execute(&module, ProcessHeader::default(), [tagged(1), list, 0]);
    assert_eq!(header.exc.freason, arinsal_beamasm::exc::EXC_BADARG);
    assert!(header.current.is_null());
    assert_eq!(
        regs.x_reg_array[0],
        arinsal_beamasm::rt::fixture_term(tagged(1))
    );
    assert_eq!(regs.x_reg_array[1], arinsal_beamasm::rt::fixture_term(list));
    assert_eq!(cells, [tagged(7), tagged(8)]);
}

/// `beamasm_emit_call_nif` lays the stub out as erts: the MFA in the `ErtsCodeInfo`, the
/// trampoline, `b dispatch` over `func`/`m`/`dfunc` at the `call_nif_shared` offsets, then
/// `adr x2, entry` and the absolute jump to `call_nif_yield_helper`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:542-575 and instr_bif.cpp:956-992,
// OTP-29.1.1.
#[test]
fn call_nif_stub_layout() {
    use arinsal_beamasm::common::beam_asm_h::{
        BEAM_ASM_FUNC_PROLOGUE_SIZE, BEAM_ASM_NFUNC_SIZE, FUNC_INFO_BYTES, NIF_STUB_CODE_BYTES,
    };
    use arinsal_beamasm::module::beamasm_emit_call_nif;
    let mut buf = [0u8; FUNC_INFO_BYTES + NIF_STUB_CODE_BYTES];
    let helper = 0x1234_5678_9abc_usize;
    beamasm_emit_call_nif(
        (0x11, 0x22, 3),
        0xaaaa_0000,
        0xbbbb_0000,
        0xcccc_0000,
        helper,
        &mut buf,
    )
    .expect("stub");
    let word = |offset: usize| u64::from_le_bytes(buf[offset..offset + 8].try_into().unwrap());
    let insn = |offset: usize| u32::from_le_bytes(buf[offset..offset + 4].try_into().unwrap());
    // ErtsCodeInfo: flag word clear, MFA at 16/24/32.
    assert_eq!(insn(0), 0xF1F0);
    assert_eq!(insn(4), 0);
    assert_eq!((word(16), word(24), word(32)), (0x11, 0x22, 3));
    let code = FUNC_INFO_BYTES;
    // Trampoline: `str x30, [x20, #-8]!`, `b next`, `udf #0xB1F`.
    assert_eq!(insn(code + 4), 0x1400_0002);
    assert_eq!(insn(code + 8), 0x0000_0B1F);
    // `b dispatch` skips the three words; call_nif_shared reads them at I + 16/24/32.
    let b = code + BEAM_ASM_FUNC_PROLOGUE_SIZE;
    assert_eq!(insn(b), 0x1400_0007);
    assert_eq!(
        (word(b + 4), word(b + 12), word(b + 20)),
        (0xaaaa_0000, 0xbbbb_0000, 0xcccc_0000)
    );
    // dispatch = entry + BEAM_ASM_NFUNC_SIZE + 24: `adr x2, entry`.
    let dispatch = code + BEAM_ASM_NFUNC_SIZE + 24;
    let adr = insn(dispatch);
    assert_eq!(adr & 0x9f00_001f, 0x1000_0002);
    let immlo = (adr >> 29) & 3;
    let immhi = (adr >> 5) & 0x7_ffff;
    let imm = (((immhi << 2) | immlo) << 11) as i32 >> 11;
    assert_eq!(imm, -((BEAM_ASM_NFUNC_SIZE + 24) as i32));
    // Then `br x14` (SUPER_TMP, beam_asm.hpp:172) ends the sequence within the 64 code bytes.
    let br = (dispatch + 4..code + NIF_STUB_CODE_BYTES)
        .step_by(4)
        .find(|&offset| insn(offset) == 0xd61f_01c0);
    assert!(br.is_some());
}
