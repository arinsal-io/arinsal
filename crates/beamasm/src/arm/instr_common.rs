//! Process-exit instructions of the `erts_beamasm` stub module.
//!
//! Port of erts/emulator/beam/jit/arm/instr_common.cpp, OTP-29.1.1.

use arinsal_a64::enc::Gpr;

use super::module::{BeamModuleAssembler, ModuleError};
use crate::{Update, emit_enter_runtime, emit_leave_runtime};

const C_P: Gpr = Gpr::x(21);
const ARG1: Gpr = Gpr::x(0);
const ARG2: Gpr = Gpr::x(1);
const TMP1: Gpr = Gpr::x(8);
const SUPER_TMP: Gpr = Gpr::x(17);

impl BeamModuleAssembler {
    /// `normal_exit`: the CP at the bottom of every process's stack (`beam_normal_exit`).
    /// The process's first function returned to it: the process exits with reason `normal`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:236-256 (emit_normal_exit),
    // OTP-29.1.1.
    pub fn emit_normal_exit(&mut self) -> Result<(), ModuleError> {
        let update = Update::HEAP_ALLOC
            .union(Update::X_REGS)
            .union(Update::REDUCTIONS);
        emit_enter_runtime(&mut self.code, 6, update)?;
        // emit_proc_lc_unrequire / emit_proc_lc_require compile to nothing without
        // ERTS_ENABLE_LOCK_CHECK.
        let do_exit_process = crate::rt::addr(crate::raw::erts_do_exit_process as *const ()) as u64;
        self.code.emit(|e| {
            // `EXC_NORMAL` (error.h): EXC_EXIT with the `normal` index.
            e.mov_const(
                TMP1,
                arinsal_term::exc::EXC_EXIT | (1 << arinsal_term::exc::EXC_OFFSET),
            )?;
            e.str_uoff(TMP1, C_P, crate::common::process::FREASON as u32)?;
            e.strb_uoff(Gpr::wzr(), C_P, crate::common::process::ARITY as u16)?;
            e.mov_reg(ARG1, C_P)?;
            e.mov_const(
                ARG2,
                arinsal_term::Term::atom(arinsal_term::atoms::NORMAL).tagged_word(),
            )?;
            e.mov_const(SUPER_TMP, do_exit_process)?;
            e.blr(SUPER_TMP)
        })?;
        emit_leave_runtime(&mut self.code, 6, update)?;
        self.fragment_branch(self.yield_fragments.do_schedule)
    }

    /// `continue_exit`: where an exit that yielded (`p->u.terminate`) resumes
    /// (`beam_continue_exit`).
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:258-272 (emit_continue_exit),
    // OTP-29.1.1.
    pub fn emit_continue_exit(&mut self) -> Result<(), ModuleError> {
        let update = Update::REDUCTIONS.union(Update::HEAP_ALLOC);
        emit_enter_runtime(&mut self.code, 0, update)?;
        let continue_exit_process =
            crate::rt::addr(crate::raw::erts_continue_exit_process as *const ()) as u64;
        self.code.emit(|e| {
            e.mov_reg(ARG1, C_P)?;
            e.mov_const(SUPER_TMP, continue_exit_process)?;
            e.blr(SUPER_TMP)
        })?;
        emit_leave_runtime(&mut self.code, 0, update)?;
        self.fragment_branch(self.yield_fragments.do_schedule)
    }
}
