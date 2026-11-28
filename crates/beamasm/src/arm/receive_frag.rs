//! The receive fragments of the global assembler: port of
//! erts/emulator/beam/jit/arm/instr_msg.cpp (emit_i_loop_rec_shared, emit_wait_unlocked,
//! emit_wait_locked), OTP-29.1.1.

use arinsal_a64::{
    buf::{BufferError, CodeBuffer},
    enc::{Cond, Gpr},
    exec::ExecError,
};

use crate::{
    Update,
    arm::beam_asm::tmp_mem_ref,
    arm::rt::{self, addr},
    beam_asm_global::{BeamGlobalAssembler, GlobalLabels, fail},
    emit_enter_runtime, emit_leave_runtime,
};

const SCHEDULER_REGS: Gpr = Gpr::x(19);
const C_P: Gpr = Gpr::x(21);
const FCALLS: Gpr = Gpr::w(22);
const XREG0: Gpr = Gpr::x(25);
const XREG1: Gpr = Gpr::x(26);
const XREG2: Gpr = Gpr::x(27);
const ARG1: Gpr = Gpr::x(0);
const ARG2: Gpr = Gpr::x(1);
const ARG3: Gpr = Gpr::x(2);
const ARG4: Gpr = Gpr::x(3);
const TMP1: Gpr = Gpr::x(8);
const TMP2: Gpr = Gpr::x(9);
const SUPER_TMP: Gpr = Gpr::x(17);
const PROCESS_I: u32 = crate::common::process::I as u32;
const PROCESS_ARITY: u16 = crate::common::process::ARITY as u16;
const PROCESS_CURRENT: u32 = core::mem::offset_of!(crate::ProcessHeader, current) as u32;
/// `message_ptr` (TMP_MEM2q): where the receive helper leaves the message it made available.
const MESSAGE_PTR: u32 = tmp_mem_ref(1);
/// `get_out` (TMP_MEM3q): nonzero when the process must schedule out.
const GET_OUT: u32 = tmp_mem_ref(2);

/// `offsetof(Process, flags)`: part of the fixed native prefix.
const PROCESS_FLAGS: u32 = core::mem::offset_of!(crate::ProcessHeader, flags) as u32;

/// `c_p->flags &= ~F_DELAY_GC` (instr_msg.cpp: ldr w / and / str w).
fn clear_delay_gc(code: &mut CodeBuffer, flags: u32) -> Result<(), BufferError> {
    code.emit(|e| {
        e.ldr_uoff(Gpr::w(8), C_P, flags)?;
        e.and_imm(
            Gpr::w(8),
            Gpr::w(8),
            u64::from(!arinsal_term::pflags::F_DELAY_GC),
        )?;
        e.str_uoff(Gpr::w(8), C_P, flags)
    })
}

impl BeamGlobalAssembler {
    /// Emits `i_loop_rec_shared`, `wait_unlocked_shared` and `wait_locked_shared`.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp (emit_i_loop_rec_shared,
    // emit_wait_unlocked, emit_wait_locked), OTP-29.1.1.
    pub(super) fn emit_receive_fragments(&mut self) -> Result<(), ExecError> {
        let loop_rec_label = self.label(GlobalLabels::ILoopRecShared);
        let wait_unlocked_label = self.label(GlobalLabels::WaitUnlockedShared);
        let wait_locked_label = self.label(GlobalLabels::WaitLockedShared);
        let do_schedule = self.label(GlobalLabels::DoSchedule);
        let offsets = self.offsets;
        let receive_helper = addr(rt::erts_proc_sig_receive_helper as *const ());
        let decode_dist = addr(rt::beam_jit_decode_dist as *const ());
        let wait_unlocked = addr(rt::beam_jit_wait_unlocked as *const ());
        let wait_locked = addr(rt::beam_jit_wait_locked as *const ());
        let code = &mut self.code;
        let schedule_out = code.new_label();
        let restart = code.new_label();
        let check_is_distributed = code.new_label();
        let done = code.new_label();

        // Port of erts/emulator/beam/jit/arm/instr_msg.cpp (emit_i_loop_rec_shared),
        // OTP-29.1.1. The wait address erts keeps in TMP_MEM1q stays in XREG2, which no
        // runtime call clobbers; the loop_rec has no live X registers.
        code.bind(loop_rec_label).map_err(fail)?;
        code.emit(|e| {
            e.mov_reg(XREG1, Gpr::x(30))?;
            e.ldr_uoff(Gpr::w(8), C_P, PROCESS_FLAGS)?;
            e.orr_imm(
                Gpr::w(8),
                Gpr::w(8),
                u64::from(arinsal_term::pflags::F_DELAY_GC),
            )?;
            e.str_uoff(Gpr::w(8), C_P, PROCESS_FLAGS)?;
            e.str_uoff(ARG1, C_P, PROCESS_I)?;
            e.mov_reg(XREG2, ARG2)
        })
        .map_err(fail)?;
        code.bind(restart).map_err(fail)?;
        code.emit(|e| e.cmp_imm(FCALLS, 0, false)).map_err(fail)?;
        code.b_cond(Cond::Le, schedule_out).map_err(fail)?;

        // "Peek next message".
        code.emit(|e| {
            e.ldr_uoff(TMP1, C_P, offsets.sig_qs_save)?;
            e.ldr_uoff(ARG1, TMP1, 0)
        })
        .map_err(fail)?;
        code.cbnz(ARG1, check_is_distributed).map_err(fail)?;
        // Inner queue empty, fetch more from the outer and middle queues.
        emit_enter_runtime(code, 0, Update::REDUCTIONS.union(Update::HEAP_ALLOC)).map_err(fail)?;
        code.emit(|e| {
            e.str_uoff(Gpr::xzr(), SCHEDULER_REGS, MESSAGE_PTR)?;
            e.mov_reg(ARG1, C_P)?;
            e.mov_reg(Gpr::w(1), FCALLS)?;
            e.mov_const(ARG3, 0)?;
            // `lea(ARG4, TMP_MEM2q); lea(ARG5, TMP_MEM3q)`
            e.add_imm(ARG4, SCHEDULER_REGS, MESSAGE_PTR as u16, false)?;
            e.add_imm(Gpr::x(4), SCHEDULER_REGS, GET_OUT as u16, false)?;
            e.mov_const(SUPER_TMP, receive_helper as u64)?;
            e.blr(SUPER_TMP)
        })
        .map_err(fail)?;
        // The helper only inspects FCALLS; the consumed reductions come back in ARG1.
        emit_leave_runtime(code, 0, Update::HEAP_ALLOC).map_err(fail)?;
        code.emit(|e| {
            e.sub_reg(FCALLS, FCALLS, Gpr::w(0), arinsal_a64::enc::Shift::Lsl, 0)?;
            e.ldr_uoff(ARG1, SCHEDULER_REGS, MESSAGE_PTR)
        })
        .map_err(fail)?;
        code.cbnz(ARG1, check_is_distributed).map_err(fail)?;
        // Did we receive a signal or run out of reductions?
        code.emit(|e| e.ldr_uoff(Gpr::w(8), SCHEDULER_REGS, GET_OUT))
            .map_err(fail)?;
        code.cbnz(Gpr::w(8), schedule_out).map_err(fail)?;
        // The queue is empty and the process neither yields nor exits: on to the wait.
        clear_delay_gc(code, PROCESS_FLAGS).map_err(fail)?;
        code.emit(|e| e.br(XREG2)).map_err(fail)?;

        // Out of reductions or a signal to act on: schedule out at the `loop_rec`, whose
        // address (`c_p->i`) was set on entry.
        code.bind(schedule_out).map_err(fail)?;
        clear_delay_gc(code, PROCESS_FLAGS).map_err(fail)?;
        // instr_msg.cpp:193-194: `strb ZERO, arity; str ZERO, current`.
        code.emit(|e| {
            e.mov_const(TMP2, 0)?;
            e.strb_uoff(TMP2, C_P, PROCESS_ARITY)?;
            e.str_uoff(Gpr::xzr(), C_P, PROCESS_CURRENT)
        })
        .map_err(fail)?;
        code.b(do_schedule).map_err(fail)?;

        // ARG1 holds the message node. "Check if message is distributed": its tag (`m[0]`) is
        // THE_NON_VALUE (0) until `beam_jit_decode_dist` decodes it; a corrupt one was removed
        // and the loop restarts.
        code.bind(check_is_distributed).map_err(fail)?;
        code.emit(|e| e.ldr_uoff(TMP1, ARG1, offsets.message_term))
            .map_err(fail)?;
        code.cbnz(TMP1, done).map_err(fail)?;
        code.emit(|e| e.sub_imm(FCALLS, FCALLS, 10, false))
            .map_err(fail)?;
        emit_enter_runtime(code, 0, Update::NONE).map_err(fail)?;
        code.emit(|e| {
            e.mov_reg(ARG2, ARG1)?;
            e.mov_reg(ARG1, C_P)?;
            e.mov_const(SUPER_TMP, decode_dist as u64)?;
            e.blr(SUPER_TMP)
        })
        .map_err(fail)?;
        emit_leave_runtime(code, 0, Update::NONE).map_err(fail)?;
        code.cbz(ARG1, restart).map_err(fail)?;
        // !! FALL THROUGH !!

        code.bind(done).map_err(fail)?;
        code.emit(|e| {
            e.ldr_uoff(XREG0, ARG1, offsets.message_term)?;
            e.ret(XREG1)
        })
        .map_err(fail)?;

        for (label, hook) in [
            (wait_unlocked_label, wait_unlocked),
            (wait_locked_label, wait_locked),
        ] {
            code.bind(label).map_err(fail)?;
            emit_enter_runtime(code, 0, Update::NONE).map_err(fail)?;
            code.emit(|e| {
                e.mov_reg(XREG2, ARG1)?;
                e.mov_reg(ARG2, ARG1)?;
                e.mov_reg(ARG1, C_P)?;
                e.mov_const(SUPER_TMP, hook as u64)?;
                e.blr(SUPER_TMP)
            })
            .map_err(fail)?;
            emit_leave_runtime(code, 0, Update::NONE).map_err(fail)?;
            // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:271-294 (emit_wait_unlocked,
            // emit_wait_locked: `b do_schedule`), OTP-29.1.1: the wait helper set
            // `c_p->i` (the wait target in XREG2 here) and nothing is live.
            code.emit(|e| {
                e.str_uoff(XREG2, C_P, PROCESS_I)?;
                e.mov_const(TMP2, 0)?;
                e.strb_uoff(TMP2, C_P, PROCESS_ARITY)
            })
            .map_err(fail)?;
            code.b(do_schedule).map_err(fail)?;
        }

        Ok(())
    }
}
