//! Selective receive, mailbox markers, and receive timeout emitters.
//!
//! Port of erts/emulator/beam/jit/arm/instr_msg.cpp, OTP-29.1.1: the runtime functions are
//! called by address (`runtime_call`), the shared fragments through the global assembler.

use crate::beam_asm_global::GlobalLabels;
use crate::common::args::{ArgLabel, ArgRegister, ArgSource};
use arinsal_a64::enc::{Cond, Gpr};

use crate::arm::rt::{self, addr};
use crate::module::BeamModuleAssembler;
use crate::{Update, emit_enter_runtime, emit_leave_runtime};

const ARG1: Gpr = Gpr::x(0);
const ARG2: Gpr = Gpr::x(1);
const ARG3: Gpr = Gpr::x(2);
const ARG4: Gpr = Gpr::x(3);
const ARG5: Gpr = Gpr::x(4);
const C_P: Gpr = Gpr::x(21);
const FCALLS: Gpr = Gpr::w(22);
const HTOP: Gpr = Gpr::x(23);
const E: Gpr = Gpr::x(20);
const ACTIVE_CODE_IX: Gpr = Gpr::x(24);
const NUM_XREGS: usize = super::beam_asm::NUM_REGISTER_BACKED_XREGS as usize;

impl BeamModuleAssembler {
    /// Reserves a receive marker and writes its reference term to the destination.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:35-44, OTP-29.1.1.
    pub fn emit_recv_marker_reserve(&mut self, dst: ArgRegister) {
        self.emit_receive_runtime_call(
            addr(rt::erts_msgq_recv_marker_insert as *const ()),
            NUM_XREGS,
            Update::HEAP_ALLOC,
        );
        self.store_operand(dst.into(), ARG1);
    }

    /// Binds a receive marker to a reference.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:46-60, OTP-29.1.1.
    pub fn emit_recv_marker_bind(&mut self, marker: ArgRegister, reference: ArgRegister) {
        let (marker, reference) =
            self.load_two_sources(marker.into(), ARG2, reference.into(), ARG3);
        if marker != ARG2 {
            self.code.emit(|e| e.mov_reg(ARG2, marker));
        }
        if reference != ARG3 {
            self.code.emit(|e| e.mov_reg(ARG3, reference));
        }
        self.emit_receive_runtime_call(
            addr(rt::erts_msgq_recv_marker_bind as *const ()),
            NUM_XREGS,
            Update::NONE,
        );
    }

    /// Clears the receive marker associated with a reference.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:62-71, OTP-29.1.1.
    pub fn emit_recv_marker_clear(&mut self, reference: ArgRegister) {
        self.mov_arg_to_reg(ARG2, reference.into());
        self.emit_receive_runtime_call(
            addr(rt::erts_msgq_recv_marker_clear as *const ()),
            NUM_XREGS,
            Update::NONE,
        );
    }

    /// Restores the saved receive position associated with a reference.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:73-82, OTP-29.1.1.
    pub fn emit_recv_marker_use(&mut self, reference: ArgRegister) {
        self.mov_arg_to_reg(ARG2, reference.into());
        self.emit_receive_runtime_call(
            addr(rt::erts_msgq_recv_marker_set_save as *const ()),
            NUM_XREGS,
            Update::NONE,
        );
    }

    /// Peeks the next message and branches to the wait label when the queue is empty.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:232-240, OTP-29.1.1. Beyond erts
    // (docs/runtime/receive-returns.md), which passes the wait address: the fragment returns
    // when the queue is empty, too, so that the processor's return stack stays in step.
    pub fn emit_i_loop_rec(&mut self, wait: ArgLabel) {
        let entry = self.code.new_label();
        self.code.bind(entry);
        self.code.adr(ARG1, entry);
        self.fragment_call(self.ga(GlobalLabels::ILoopRecShared));
        let wait = self.resolve_beam_label(wait);
        self.code.cbz(ARG1, wait);
    }

    /// Removes the current message and updates the reduction count.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:242-256, OTP-29.1.1.
    pub fn emit_remove_message(&mut self) {
        self.code.emit(|e| {
            e.mov_reg(ARG3, HTOP)?;
            e.mov_reg(ARG4, E)
        });
        emit_enter_runtime(&mut self.code, NUM_XREGS, Update::NONE);
        self.code.emit(|e| {
            e.mov_reg(ARG1, C_P)?;
            e.mov_reg(Gpr::w(1), FCALLS)?;
            e.mov_reg(ARG5, ACTIVE_CODE_IX)
        });
        self.fragment_call(addr(rt::beam_jit_remove_message as *const ()));
        self.code.emit(|e| e.mov_reg(FCALLS, Gpr::w(0)));
        emit_leave_runtime(&mut self.code, NUM_XREGS, Update::NONE);
    }

    /// Advances the saved position and branches to the next receive loop pass.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:258-269, OTP-29.1.1.
    pub fn emit_loop_rec_end(&mut self, dest: ArgLabel) {
        self.emit_receive_runtime_call(
            addr(rt::erts_msgq_set_save_next as *const ()),
            0,
            Update::NONE,
        );
        self.code.emit(|e| e.sub_imm(FCALLS, FCALLS, 1, false));
        let dest = self.resolve_beam_label(dest);
        self.code.b(dest);
        self.code.mark_unreachable();
    }

    /// Waits, then returns to the scheduler.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:271-282, OTP-29.1.1.
    pub fn emit_wait_unlocked(&mut self, dest: ArgLabel) {
        self.emit_wait(addr(rt::beam_jit_wait_unlocked as *const ()), dest);
        self.code.mark_unreachable();
    }

    /// Waits after a receive that found nothing, then returns to the scheduler.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:284-298, OTP-29.1.1.
    pub fn emit_wait_locked(&mut self, dest: ArgLabel) {
        self.emit_wait(addr(rt::beam_jit_wait_locked as *const ()), dest);
        self.mark_unreachable_check_pending_stubs()
    }

    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:271-298, OTP-29.1.1.
    fn emit_wait(&mut self, helper: usize, dest: ArgLabel) {
        emit_enter_runtime(&mut self.code, 0, Update::NONE);
        self.code.emit(|e| e.mov_reg(ARG1, C_P));
        self.mov_arg_to_reg(ARG2, dest.into());
        self.fragment_call(helper);
        emit_leave_runtime(&mut self.code, 0, Update::NONE);
        self.fragment_branch(self.ga(GlobalLabels::DoSchedule));
    }

    /// Waits for a message or timeout with no receive before it.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:300-310, OTP-29.1.1. Beyond erts
    // (docs/runtime/process-locks.md): no lock is taken.
    pub fn emit_wait_timeout_unlocked(&mut self, src: ArgSource, dest: ArgLabel) {
        let wait = addr(rt::beam_jit_wait_unlocked as *const ());
        self.emit_wait_timeout(src, dest, wait);
    }

    /// Waits for a message or timeout after a receive that found nothing.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:312-334, OTP-29.1.1.
    pub fn emit_wait_timeout_locked(&mut self, timeout: ArgSource, dest: ArgLabel) {
        let wait = addr(rt::beam_jit_wait_locked as *const ());
        self.emit_wait_timeout(timeout, dest, wait);
    }

    /// Both timed waits: `wait_helper` is the runtime function that starts the wait.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:312-334, OTP-29.1.1.
    fn emit_wait_timeout(&mut self, timeout: ArgSource, dest: ArgLabel, wait_helper: usize) {
        let wait = self.code.new_label();
        let next = self.code.new_label();
        self.mov_arg_to_reg(ARG2, timeout.into());
        emit_enter_runtime(&mut self.code, 0, Update::NONE);
        self.code.emit(|e| e.mov_reg(ARG1, C_P));
        self.code.adr(ARG3, next);
        self.fragment_call(addr(rt::beam_jit_wait_timeout as *const ()));
        emit_leave_runtime(&mut self.code, 0, Update::NONE);
        self.code.emit(|e| e.cmp_imm(ARG1, 1, false));
        self.code.b_cond(Cond::Eq, wait);
        // RET_next < RET_wait < RET_badarg, so one compare distinguishes all three.
        self.code.b_cond(Cond::Lt, next);
        let instruction = self
            .current_label
            .expect("wait_timeout outside a BEAM label");
        self.code.adr(ARG2, instruction);
        self.fragment_branch(self.ga(GlobalLabels::RaiseExceptionNullExp));
        self.code.bind(wait);
        self.emit_wait(wait_helper, dest);
        // Must check stubs here because this branch is followed by a label.
        self.mark_unreachable_check_pending_stubs();
        self.code.bind(next);
    }

    /// Clears a receive timeout after a receive that found nothing.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:336-344, OTP-29.1.1.
    pub fn emit_timeout_locked(&mut self) {
        self.emit_timeout()
    }

    /// Clears a receive timeout.
    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:346-354, OTP-29.1.1.
    pub fn emit_timeout(&mut self) {
        self.emit_receive_runtime_call(addr(rt::beam_jit_timeout as *const ()), 0, Update::NONE)
    }

    // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:35-81,258-269,336-354, OTP-29.1.1.
    fn emit_receive_runtime_call(&mut self, helper: usize, live: usize, update: Update) {
        emit_enter_runtime(&mut self.code, live, update);
        self.code.emit(|e| e.mov_reg(ARG1, C_P));
        self.fragment_call(helper);
        emit_leave_runtime(&mut self.code, live, update);
    }
}
