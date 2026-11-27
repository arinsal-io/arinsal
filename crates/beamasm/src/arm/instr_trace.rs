//! Return-trace instructions of the `erts_beamasm` stub module.
//!
//! Port of erts/emulator/beam/jit/arm/instr_trace.cpp, OTP-29.1.1.

use arinsal_a64::enc::{Cond, Gpr};

use super::module::{BeamModuleAssembler, ModuleError};
use crate::common::beam_asm_h::ErtsCodeInfo;

const E: Gpr = Gpr::x(20);
const C_P: Gpr = Gpr::x(21);
const XREG0: Gpr = Gpr::x(25);
const ARG1: Gpr = Gpr::x(0);
const ARG2: Gpr = Gpr::x(1);
const ARG3: Gpr = Gpr::x(2);
const ARG4: Gpr = Gpr::x(3);
const ARG5: Gpr = Gpr::x(4);

/// `BEAM_RETURN_TRACE_FRAME_SZ`: `&mfa`, tracer, session weak id.
const BEAM_RETURN_TRACE_FRAME_SZ: u32 = 3;
/// `BEAM_RETURN_TO_TRACE_FRAME_SZ`: session weak id.
const BEAM_RETURN_TO_TRACE_FRAME_SZ: u32 = 1;
/// `BEAM_RETURN_CALL_ACC_TRACE_FRAME_SZ`: previous code info, breakpoint flags, session weak id.
const BEAM_RETURN_CALL_ACC_TRACE_FRAME_SZ: u32 = 3;
/// `_CPMASK`.
const CP_MASK: u64 = 3;

/// `getYRef(n)` as a byte offset from `E`.
const fn y_ref(n: u32) -> u32 {
    n * 8
}

impl BeamModuleAssembler {
    /// `return_trace` / `exception_trace`: sends the `return_from` event of the frame
    /// (`&mfa`, tracer, session) and returns past it.
    // Port of erts/emulator/beam/jit/arm/instr_trace.cpp:140-171 (return_trace,
    // emit_return_trace), OTP-29.1.1.
    pub fn emit_return_trace(&mut self) -> Result<(), ModuleError> {
        self.code.emit(|e| {
            e.ldr_uoff(ARG2, E, y_ref(0))?;
            e.mov_reg(ARG3, XREG0)?;
            e.ldr_uoff(ARG4, E, y_ref(1))?;
            e.ldr_uoff(ARG5, E, y_ref(2))
        })?;
        // `ERTS_HIGHEST_CALLEE_SAVE_XREG >= 1`: XREG0 survives the call in its register.
        crate::emit_enter_runtime(&mut self.code, 1, crate::Update::HEAP_ALLOC)?;
        // erts calls the static `return_trace` wrapper, whose main-lock unrequire/require
        // compile to nothing without ERTS_ENABLE_LOCK_CHECK: it is `erts_trace_return`.
        let target = crate::rt::addr(crate::raw::erts_trace_return as *const ()) as u64;
        self.runtime_call(target)?;
        crate::emit_leave_runtime(&mut self.code, 1, crate::Update::HEAP_ALLOC)?;
        self.deallocate(BEAM_RETURN_TRACE_FRAME_SZ)?;
        // Set `c_p->i` so no `BeamIsReturnTrace(c_p->i)` assumes the frame is still there.
        self.emit_return_do(true)
    }

    /// `call_trace_return`: accounts call time/memory of the frame and returns past it.
    // Port of erts/emulator/beam/jit/arm/instr_trace.cpp:173-199 (emit_i_call_trace_return),
    // OTP-29.1.1.
    pub fn emit_i_call_trace_return(&mut self) -> Result<(), ModuleError> {
        // Pass prev_info if present (is a CP), otherwise null.
        self.code.emit(|e| {
            e.ldr_uoff(ARG2, E, y_ref(0))?;
            e.mov_const(ARG4, 0)?;
            e.tst_imm(ARG2, CP_MASK)?;
            e.sub_imm(ARG2, ARG2, size_of::<ErtsCodeInfo>() as u16, false)?;
            e.csel(ARG2, ARG2, ARG4, Cond::Eq)?;
            e.ldr_uoff(ARG3, E, y_ref(1))?;
            e.ldr_uoff(ARG4, E, y_ref(2))
        })?;
        crate::emit_enter_runtime(&mut self.code, 1, crate::Update::HEAP_ALLOC)?;
        let target = crate::rt::addr(crate::raw::erts_call_trace_return as *const ()) as u64;
        self.runtime_call(target)?;
        crate::emit_leave_runtime(&mut self.code, 1, crate::Update::HEAP_ALLOC)?;
        self.deallocate(BEAM_RETURN_CALL_ACC_TRACE_FRAME_SZ)?;
        self.emit_return_do(true)
    }

    /// `return_to_trace`: sends the `return_to` event for the function returned to and
    /// returns past the frame.
    // Port of erts/emulator/beam/jit/arm/instr_trace.cpp:201-221 (emit_i_return_to_trace),
    // OTP-29.1.1.
    pub fn emit_i_return_to_trace(&mut self) -> Result<(), ModuleError> {
        self.code.emit(|e| {
            e.ldr_uoff(ARG2, E, y_ref(0))?;
            e.add_imm(ARG3, E, (BEAM_RETURN_TO_TRACE_FRAME_SZ * 8) as u16, false)
        })?;
        crate::emit_enter_runtime(&mut self.code, 1, crate::Update::HEAP_ALLOC)?;
        let target = crate::rt::addr(crate::raw::beam_jit_return_to_trace as *const ()) as u64;
        self.runtime_call(target)?;
        crate::emit_leave_runtime(&mut self.code, 1, crate::Update::HEAP_ALLOC)?;
        self.deallocate(BEAM_RETURN_TO_TRACE_FRAME_SZ)?;
        self.emit_return_do(true)
    }

    /// `runtime_call<..., target>()` with `ARG1..` already set: `ARG1 = c_p` then the call.
    fn runtime_call(&mut self, target: u64) -> Result<(), ModuleError> {
        self.code.emit(|e| {
            e.mov_reg(ARG1, C_P)?;
            e.mov_const(Gpr::x(17), target)?;
            e.blr(Gpr::x(17))
        })?;
        Ok(())
    }
}
