//! The shared receive loop of the global assembler.
// Port of erts/emulator/beam/jit/arm/instr_msg.cpp, OTP-29.1.1.

use arinsal_a64::{
    buf::CodeBuffer,
    enc::{Cond, Gpr, Shift},
};

use crate::{
    Update,
    arm::beam_asm::tmp_mem_ref,
    arm::rt::{self, addr},
    beam_asm_global::{BeamGlobalAssembler, GlobalLabels, runtime_call},
    emit_enter_runtime, emit_leave_runtime,
};

const SCHEDULER_REGS: Gpr = Gpr::x(19);
const C_P: Gpr = Gpr::x(21);
const FCALLS: Gpr = Gpr::w(22);
const XREG0: Gpr = Gpr::x(25);
const XREG1: Gpr = Gpr::x(26);
const ARG1: Gpr = Gpr::x(0);
const ARG2: Gpr = Gpr::x(1);
const ARG3: Gpr = Gpr::x(2);
const ARG4: Gpr = Gpr::x(3);
const TMP1: Gpr = Gpr::x(8);
const PROCESS_I: u32 = crate::common::process::I as u32;
const PROCESS_ARITY: u16 = crate::common::process::ARITY as u16;
const PROCESS_CURRENT: u32 = core::mem::offset_of!(crate::ProcessHeader, current) as u32;
/// `await_addr` (TMP_MEM1q): the waiting path's continuation.
const AWAIT_ADDR: u32 = tmp_mem_ref(0);
/// `message_ptr` (TMP_MEM2q): where the receive helper leaves the message it made available.
const MESSAGE_PTR: u32 = tmp_mem_ref(1);
/// `get_out` (TMP_MEM3q): nonzero when the process must schedule out.
const GET_OUT: u32 = tmp_mem_ref(2);

/// `offsetof(Process, flags)`: part of the fixed native prefix.
const PROCESS_FLAGS: u32 = core::mem::offset_of!(crate::ProcessHeader, flags) as u32;

/// `c_p->flags &= ~F_DELAY_GC` (instr_msg.cpp: ldr w / and / str w).
fn clear_delay_gc(code: &mut CodeBuffer, flags: u32) {
    code.emit(|e| {
        e.ldr_uoff(Gpr::w(8), C_P, flags)?;
        e.and_imm(
            Gpr::w(8),
            Gpr::w(8),
            u64::from((!arinsal_term::pflags::F_DELAY_GC).bits()),
        )?;
        e.str_uoff(Gpr::w(8), C_P, flags)
    });
}

impl BeamGlobalAssembler {
    /// Emits `i_loop_rec_shared` with its fetch, schedule-out, and decode paths.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:105-230, OTP-29.1.1.
    pub(super) fn emit_i_loop_rec_shared(&mut self) {
        let loop_rec_label = self.label(GlobalLabels::ILoopRecShared);
        let do_schedule = self.label(GlobalLabels::DoSchedule);
        let offsets = self.offsets;
        let receive_helper = addr(rt::erts_proc_sig_receive_helper as *const ());
        let decode_dist = addr(rt::beam_jit_decode_dist as *const ());
        let code = &mut self.code;
        let schedule_out = code.new_label();
        let restart = code.new_label();
        let check_is_distributed = code.new_label();
        let done = code.new_label();

        code.bind(loop_rec_label);
        code.emit(|e| {
            e.mov_reg(XREG1, Gpr::x(30))?;
            e.ldr_uoff(Gpr::w(8), C_P, PROCESS_FLAGS)?;
            e.orr_imm(
                Gpr::w(8),
                Gpr::w(8),
                u64::from(arinsal_term::pflags::F_DELAY_GC.bits()),
            )?;
            e.str_uoff(Gpr::w(8), C_P, PROCESS_FLAGS)?;
            e.str_uoff(ARG1, C_P, PROCESS_I)?;
            e.str_uoff(ARG2, SCHEDULER_REGS, AWAIT_ADDR)
        });
        code.bind(restart);
        code.emit(|e| e.tst_reg(FCALLS, FCALLS, Shift::Lsl, 0));
        code.b_cond(Cond::Le, schedule_out);

        // "Peek next message".
        code.emit(|e| {
            e.ldr_uoff(TMP1, C_P, offsets.sig_qs_save)?;
            e.ldr_uoff(ARG1, TMP1, 0)
        });
        code.cbnz(ARG1, check_is_distributed);
        // Inner queue empty, fetch more from the outer and middle queues.
        emit_enter_runtime(code, 0, Update::REDUCTIONS.union(Update::HEAP_ALLOC));
        code.emit(|e| {
            e.str_uoff(Gpr::xzr(), SCHEDULER_REGS, MESSAGE_PTR)?;
            e.mov_reg(ARG1, C_P)?;
            e.mov_reg(Gpr::w(1), FCALLS)?;
            e.mov_const(ARG3, 0)?;
            // `lea(ARG4, TMP_MEM2q); lea(ARG5, TMP_MEM3q)`
            e.add_imm(ARG4, SCHEDULER_REGS, MESSAGE_PTR as u16, false)?;
            e.add_imm(Gpr::x(4), SCHEDULER_REGS, GET_OUT as u16, false)?;
            runtime_call(e, receive_helper)
        });
        // The helper only inspects FCALLS; the consumed reductions come back in ARG1.
        emit_leave_runtime(code, 0, Update::HEAP_ALLOC.union(Update::CODE_INDEX));
        code.emit(|e| {
            e.sub_reg(FCALLS, FCALLS, Gpr::w(0), arinsal_a64::enc::Shift::Lsl, 0)?;
            e.ldr_uoff(ARG1, SCHEDULER_REGS, MESSAGE_PTR)
        });
        code.cbnz(ARG1, check_is_distributed);
        // Did we receive a signal or run out of reductions?
        code.emit(|e| e.ldr_uoff(Gpr::w(8), SCHEDULER_REGS, GET_OUT));
        code.cbnz(Gpr::w(8), schedule_out);
        // The queue is empty and the process neither yields nor exits: on to the wait.
        clear_delay_gc(code, PROCESS_FLAGS);
        code.emit(|e| {
            e.ldr_uoff(TMP1, SCHEDULER_REGS, AWAIT_ADDR)?;
            e.br(TMP1)
        });

        // Out of reductions or a signal to act on: schedule out at the `loop_rec`, whose
        // address (`c_p->i`) was set on entry.
        code.bind(schedule_out);
        clear_delay_gc(code, PROCESS_FLAGS);
        // instr_msg.cpp:193-194: `strb ZERO, arity; str ZERO, current`.
        code.emit(|e| {
            e.strb_uoff(Gpr::wzr(), C_P, PROCESS_ARITY)?;
            e.str_uoff(Gpr::xzr(), C_P, PROCESS_CURRENT)
        });
        code.b(do_schedule);

        // ARG1 holds the message node. "Check if message is distributed": its tag (`m[0]`) is
        // THE_NON_VALUE (0) until `beam_jit_decode_dist` decodes it; a corrupt one was removed
        // and the loop restarts.
        code.bind(check_is_distributed);
        code.emit(|e| e.ldr_uoff(TMP1, ARG1, offsets.message_term));
        code.cbnz(TMP1, done);
        code.emit(|e| e.sub_imm(FCALLS, FCALLS, 10, false));
        emit_enter_runtime(code, 0, Update::NONE);
        code.emit(|e| {
            e.mov_reg(ARG2, ARG1)?;
            e.mov_reg(ARG1, C_P)?;
            runtime_call(e, decode_dist)
        });
        emit_leave_runtime(code, 0, Update::NONE);
        code.cbz(ARG1, restart);
        // !! FALL THROUGH !!

        code.bind(done);
        code.emit(|e| {
            e.ldr_uoff(XREG0, ARG1, offsets.message_term)?;
            e.ret(XREG1)
        });
    }
}
