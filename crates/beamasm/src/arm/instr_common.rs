//! Process-exit instructions of the `erts_beamasm` stub module.
//!
//! Port of erts/emulator/beam/jit/arm/instr_common.cpp, OTP-29.1.1.

use crate::beam_asm_global::GlobalLabels;
use arinsal_a64::enc::Gpr;

use super::module::{ArgVal, BeamModuleAssembler, ModuleError};
use crate::{Update, emit_enter_runtime, emit_leave_runtime};

const C_P: Gpr = Gpr::x(21);
const ARG1: Gpr = Gpr::x(0);
const ARG2: Gpr = Gpr::x(1);
const TMP1: Gpr = Gpr::x(8);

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
            )
        })?;
        self.fragment_call(crate::rt::addr(
            crate::raw::erts_do_exit_process as *const (),
        ))?;
        emit_leave_runtime(&mut self.code, 6, update)?;
        self.fragment_branch(self.ga(GlobalLabels::DoSchedule))
    }

    /// `continue_exit`: where an exit that yielded (`p->u.terminate`) resumes
    /// (`beam_continue_exit`).
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:258-272 (emit_continue_exit),
    // OTP-29.1.1.
    pub fn emit_continue_exit(&mut self) -> Result<(), ModuleError> {
        let update = Update::REDUCTIONS.union(Update::HEAP_ALLOC);
        emit_enter_runtime(&mut self.code, 0, update)?;
        self.code.emit(|e| e.mov_reg(ARG1, C_P))?;
        self.fragment_call(crate::rt::addr(
            crate::raw::erts_continue_exit_process as *const (),
        ))?;
        emit_leave_runtime(&mut self.code, 0, update)?;
        self.fragment_branch(self.ga(GlobalLabels::DoSchedule))
    }

    /// `emit_nyi(msg)`: a call to `i_emit_nyi`, which halts the emulator.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:437-444 (emit_nyi), OTP-29.1.1.
    pub(crate) fn emit_nyi(&mut self, msg: &'static core::ffi::CStr) -> Result<(), ModuleError> {
        emit_enter_runtime(&mut self.code, 0, Update::NONE)?;
        self.code.emit(|e| e.mov_const(ARG1, msg.as_ptr() as u64))?;
        self.fragment_call(crate::rt::addr(crate::raw::i_emit_nyi as *const ()))
        // Never returns.
    }

    /// `i_debug_breakpoint`: only ever used as an address, never executed.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:634-636 (emit_i_debug_breakpoint),
    // OTP-29.1.1.
    pub fn emit_i_debug_breakpoint(&mut self) -> Result<(), ModuleError> {
        self.emit_nyi(c"i_debug_breakpoint should never be called")
    }

    /// `i_generic_breakpoint`: only ever used as an address, never executed.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:638-640
    // (emit_i_generic_breakpoint), OTP-29.1.1.
    pub fn emit_i_generic_breakpoint(&mut self) -> Result<(), ModuleError> {
        self.emit_nyi(c"i_generic_breakpoint should never be called")
    }

    /// `trace_jump`: only ever used as an address, never executed.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:642-644 (emit_trace_jump),
    // OTP-29.1.1.
    pub fn emit_trace_jump(&mut self, _arg: ArgVal) -> Result<(), ModuleError> {
        self.emit_nyi(c"trace_jump should never be called")
    }

    /// `call_error_handler`: only ever used as an address, never executed.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:646-648
    // (emit_call_error_handler), OTP-29.1.1.
    pub fn emit_call_error_handler(&mut self) -> Result<(), ModuleError> {
        self.emit_nyi(c"call_error_handler should never be called")
    }
}
