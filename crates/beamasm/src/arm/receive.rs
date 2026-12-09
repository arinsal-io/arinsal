//! Selective receive, mailbox markers, and receive timeout emitters.
//!
//! Port of erts/emulator/beam/jit/arm/instr_msg.cpp, OTP-29.1.1: the runtime functions are
//! called by address (`runtime_call`), the shared fragments through the global assembler.

use crate::beam_asm_global::GlobalLabels;
use arinsal_a64::enc::{Cond, Gpr};

use crate::arm::rt::{self, addr};
use crate::module::{ArgVal, BeamModuleAssembler, ModuleError};

const FCALLS: Gpr = Gpr::w(22);

impl BeamModuleAssembler {
    /// Reserves a receive marker and writes its reference term to the destination.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:25-34, OTP-29.1.1
    pub fn emit_recv_marker_reserve(&mut self, dst: ArgVal) -> Result<(), ModuleError> {
        self.emit_runtime_hook(
            addr(rt::erts_msgq_recv_marker_insert as *const ()),
            &[],
            6,
            crate::Update::HEAP_ALLOC,
        )?;
        self.store_operand(dst, Gpr::x(0))
    }

    /// Binds a receive marker to a reference.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:36-49, OTP-29.1.1
    pub fn emit_recv_marker_bind(
        &mut self,
        marker: ArgVal,
        reference: ArgVal,
    ) -> Result<(), ModuleError> {
        let marker = self.source_reg(marker)?;
        self.code.emit(|e| e.mov_reg(Gpr::x(12), marker))?;
        let reference = self.source_reg_into(reference, Gpr::x(17))?;
        self.code.emit(|e| e.mov_reg(Gpr::x(10), reference))?;
        self.emit_runtime_hook(
            addr(rt::erts_msgq_recv_marker_bind as *const ()),
            &[Gpr::x(12), Gpr::x(10)],
            6,
            crate::Update::NONE,
        )
    }

    /// Clears the receive marker associated with a reference.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:51-60, OTP-29.1.1
    pub fn emit_recv_marker_clear(&mut self, reference: ArgVal) -> Result<(), ModuleError> {
        let reference = self.source_reg(reference)?;
        self.emit_runtime_hook(
            addr(rt::erts_msgq_recv_marker_clear as *const ()),
            &[reference],
            6,
            crate::Update::NONE,
        )
    }

    /// Restores the saved receive position associated with a reference.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:62-71, OTP-29.1.1
    pub fn emit_recv_marker_use(&mut self, reference: ArgVal) -> Result<(), ModuleError> {
        let reference = self.source_reg(reference)?;
        self.emit_runtime_hook(
            addr(rt::erts_msgq_recv_marker_set_save as *const ()),
            &[reference],
            6,
            crate::Update::NONE,
        )
    }

    /// Peeks the next message and branches to the wait label when the queue is empty.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:106-238 (emit_i_loop_rec_shared,
    // emit_i_loop_rec), OTP-29.1.1. The reduction test, the receive helper, the four-reduction
    // charge per fetch and the schedule-out live in the process-wide fragment.
    pub fn emit_i_loop_rec(&mut self, wait: ArgVal) -> Result<(), ModuleError> {
        let entry = self.code.new_label();
        self.code.bind(entry)?;
        self.code.adr(Gpr::x(0), entry)?;
        let wait = self.label(wait.val as u32);
        self.code.adr(Gpr::x(1), wait)?;
        self.fragment_call(self.ga(GlobalLabels::ILoopRecShared))
    }

    /// Removes the current message and updates the reduction count.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:135-149, OTP-29.1.1
    pub fn emit_remove_message(&mut self) -> Result<(), ModuleError> {
        self.emit_runtime_hook(
            addr(rt::beam_jit_remove_message as *const ()),
            // `beam_jit_remove_message(c_p, FCALLS, HTOP, E, active_code_ix)`
            &[Gpr::x(22), Gpr::x(23), Gpr::x(20), Gpr::x(24)],
            6,
            // erts passes HTOP/E by value; the hook runs process-heap code (message
            // accounting, seq_trace), so the cursors are published and reloaded around it.
            crate::Update::HEAP_ALLOC,
        )?;
        self.code.emit(|e| e.mov_reg(FCALLS, Gpr::w(0)))?;
        Ok(())
    }

    /// Advances the saved position and branches to the next receive loop pass.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:151-164, OTP-29.1.1
    pub fn emit_loop_rec_end(&mut self, dest: ArgVal) -> Result<(), ModuleError> {
        self.emit_runtime_hook(
            addr(rt::erts_msgq_set_save_next as *const ()),
            &[],
            0,
            crate::Update::NONE,
        )?;
        self.code.emit(|e| e.sub_imm(FCALLS, FCALLS, 1, false))?;
        let dest = self.label(dest.val as u32);
        self.code.b(dest)?;
        self.code.mark_unreachable();
        Ok(())
    }

    /// Waits with the queue unlocked, then returns to the scheduler.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:166-180, OTP-29.1.1
    pub fn emit_wait_unlocked(&mut self, dest: ArgVal) -> Result<(), ModuleError> {
        self.emit_wait(self.ga(GlobalLabels::WaitUnlockedShared), dest.val as u32)?;
        self.code.mark_unreachable();
        Ok(())
    }

    /// Waits with the queue lock held, then returns to the scheduler.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:182-198, OTP-29.1.1
    pub fn emit_wait_locked(&mut self, dest: ArgVal) -> Result<(), ModuleError> {
        self.emit_wait(self.ga(GlobalLabels::WaitLockedShared), dest.val as u32)?;
        // Must check stubs here because this branch is followed by a label when part of
        // `wait_timeout_locked`.
        self.mark_unreachable_check_pending_stubs()
    }

    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:166-198 (emit_wait_unlocked,
    // emit_wait_locked), OTP-29.1.1.
    // The process-wide fragment records the wait for the scheduler; the process then leaves
    // native code as a yield that resumes at `dest` (the `loop_rec` label of the receive).
    fn emit_wait(&mut self, shared: usize, dest: u32) -> Result<(), ModuleError> {
        let dest = self.label(dest);
        self.code.adr(Gpr::x(0), dest)?;
        self.fragment_call(shared)
    }

    /// Takes the receive lock, then uses the locked timeout wait path.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:200-210, OTP-29.1.1
    pub fn emit_wait_timeout_unlocked(
        &mut self,
        src: ArgVal,
        dest: ArgVal,
    ) -> Result<(), ModuleError> {
        self.emit_receive_runtime_call(addr(rt::beam_jit_take_receive_lock as *const ()), &[])?;
        self.emit_wait_timeout_at(src, dest.val as u32)
    }

    /// Waits for a message or timeout while holding the receive lock.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:212-243, OTP-29.1.1
    pub fn emit_wait_timeout_locked(
        &mut self,
        src: ArgVal,
        dest: ArgVal,
    ) -> Result<(), ModuleError> {
        self.emit_wait_timeout_at(src, dest.val as u32)
    }

    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:312-334, OTP-29.1.1.
    fn emit_wait_timeout_at(&mut self, timeout: ArgVal, dest: u32) -> Result<(), ModuleError> {
        let timeout = self.source_reg(timeout)?;
        self.code.emit(|e| e.mov_reg(Gpr::x(9), timeout))?;
        let next = self.code.new_label();
        self.code.adr(Gpr::x(10), next)?;
        self.emit_receive_runtime_call(
            addr(rt::beam_jit_wait_timeout as *const ()),
            &[Gpr::x(9), Gpr::x(10)],
        )?;
        let wait = self.code.new_label();
        self.code.emit(|e| e.cmp_imm(Gpr::x(0), 1, false))?;
        self.code.b_cond(Cond::Eq, wait)?;
        // RET_next < RET_wait < RET_badarg, so one compare distinguishes all three.
        self.code.b_cond(Cond::Lt, next)?;
        self.branch_error()?;
        self.code.bind(wait)?;
        self.emit_wait_locked(ArgVal::label(dest))?;
        self.code.bind(next)?;
        Ok(())
    }

    /// Clears a timeout while the receive lock is held.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:245-254, OTP-29.1.1
    pub fn emit_timeout_locked(&mut self) -> Result<(), ModuleError> {
        self.emit_receive_runtime_call(addr(rt::beam_jit_timeout_locked as *const ()), &[])
    }

    /// Clears a receive timeout.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:256-265, OTP-29.1.1
    pub fn emit_timeout(&mut self) -> Result<(), ModuleError> {
        self.emit_receive_runtime_call(addr(rt::beam_jit_timeout as *const ()), &[])
    }

    /// Calls a receive helper with the same runtime frame as the direct JIT calls: no
    /// post-call process error check is needed because the opcode interprets its return value.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:200-265, OTP-29.1.1.
    fn emit_receive_runtime_call(
        &mut self,
        helper: usize,
        args: &[Gpr],
    ) -> Result<(), ModuleError> {
        crate::emit_enter_runtime(&mut self.code, 0, crate::Update::NONE)?;
        self.code.emit(|e| {
            e.mov_reg(Gpr::x(0), Gpr::x(21))?;
            for (index, arg) in args.iter().copied().enumerate() {
                e.mov_reg(Gpr::x(index as u8 + 1), arg)?;
            }
            Ok(())
        })?;
        self.fragment_call(helper)?;
        crate::emit_leave_runtime(&mut self.code, 0, crate::Update::NONE)?;
        Ok(())
    }
}
