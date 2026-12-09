//! Miscellaneous BeamAsm instructions for messaging, apply, and match positions.

use arinsal_a64::enc::Gpr;

use super::beam_asm::{SUPER_TMP, TMP1};
use crate::module::{ArgVal, BeamModuleAssembler, ModuleError};
use crate::rt::{addr, apply, fixed_apply};
use crate::{Update, emit_enter_runtime, emit_leave_runtime};

const C_P: Gpr = Gpr::x(21);
const ACTIVE_CODE_IX: Gpr = Gpr::x(24);

impl BeamModuleAssembler {
    /// `send`: `call_light_bif_shared` with `BIF_TRAP_EXPORT(BIF_send_2)` and `send_2`.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:612-624 (emit_send), OTP-29.1.1.
    pub fn emit_send(&mut self) -> Result<(), ModuleError> {
        let (send_export, send_2) = self.take_send_target()?;
        let fragment = self.ga(crate::beam_asm_global::GlobalLabels::CallLightBifShared);
        self.dispatch_light_bif_export(fragment, send_export, send_2)
    }

    /// Restores the saved bit offset (`ErlSubBits.start`) of a match context.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:371-384 (emit_bs_set_position),
    // OTP-29.1.1.
    pub fn emit_bs_set_position(&mut self, ctx: ArgVal, pos: ArgVal) -> Result<(), ModuleError> {
        const TMP2: Gpr = Gpr::x(9);
        let ctx = self.source_reg_into(ctx, TMP1)?;
        let pos = self.source_reg_into(pos, TMP2)?;
        self.code.emit(|e| {
            // `_TAG_IMMED1_SIZE`; `emit_boxed_val(ctx, offsetof(ErlSubBits, start))`.
            e.lsr_imm(TMP2, pos, 4)?;
            e.stur(TMP2, ctx, 14)
        })?;
        Ok(())
    }
}

/// `apply3_mfa`: the MFA an `apply` that cannot resolve its target raises with.
// Port of erts/emulator/beam/jit/arm/instr_call.cpp:210 (apply3_mfa), OTP-29.1.1.
static APPLY3_MFA: crate::bif::ErtsCodeMfa = crate::bif::ErtsCodeMfa {
    module: arinsal_term::Term::atom(arinsal_term::atoms::ERLANG).word(),
    function: arinsal_term::Term::atom(arinsal_term::atoms::APPLY).word(),
    arity: 3,
};

const APPLY_UPDATE: Update = Update::HEAP_ALLOC
    .union(Update::REDUCTIONS)
    .union(Update::X_REGS);

impl BeamModuleAssembler {
    /// `i_apply_only`: `apply/3` on X0..X2, then a tail call of the resolved export. It is
    /// also `run_process/3` of the `erts_beamasm` module (`beam_run_process`).
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:256-262 (emit_i_apply_only),
    // OTP-29.1.1.
    pub fn emit_i_apply_only(&mut self) -> Result<(), ModuleError> {
        self.emit_variable_apply(true)?;
        self.emit_dispatch_branch()
    }

    /// `i_apply`: `apply/3` with module, function and argument list in X0..X2.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:246-249 (emit_i_apply), OTP-29.1.1.
    pub fn emit_i_apply(&mut self) -> Result<(), ModuleError> {
        self.emit_variable_apply(false)?;
        self.emit_dispatch_call()
    }

    /// `i_apply_last Deallocate`.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:251-254 (emit_i_apply_last), OTP-29.1.1.
    pub fn emit_i_apply_last(&mut self, deallocate: ArgVal) -> Result<(), ModuleError> {
        self.deallocate(deallocate.val as u32)?;
        self.emit_i_apply_only()
    }

    /// `apply Arity`: arguments in X0.., module and function in `x[Arity]`, `x[Arity+1]`.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:302-305 (emit_apply), OTP-29.1.1.
    pub fn emit_apply(&mut self, arity: ArgVal) -> Result<(), ModuleError> {
        self.emit_fixed_apply(arity.val as u32, false)?;
        self.emit_dispatch_call()
    }

    /// `apply_last Arity Deallocate`.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:307-316 (emit_apply_last), OTP-29.1.1.
    pub fn emit_apply_last(
        &mut self,
        arity: ArgVal,
        deallocate: ArgVal,
    ) -> Result<(), ModuleError> {
        self.deallocate(deallocate.val as u32)?;
        self.emit_fixed_apply(arity.val as u32, true)?;
        self.emit_dispatch_branch()
    }

    /// `i_apply_fun`: `apply/2` with the fun and the argument list in X0, X1.
    // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:330-333 (emit_i_apply_fun), OTP-29.1.1.
    pub fn emit_i_apply_fun(&mut self) -> Result<(), ModuleError> {
        emit_apply_fun(self, false)
    }

    /// `i_apply_fun_last Deallocate`.
    // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:335-338 (emit_i_apply_fun_last),
    // OTP-29.1.1.
    pub fn emit_i_apply_fun_last(&mut self, deallocate: ArgVal) -> Result<(), ModuleError> {
        self.deallocate(deallocate.val as u32)?;
        self.emit_i_apply_fun_only()
    }

    /// `i_apply_fun_only`.
    // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:340-344 (emit_i_apply_fun_only),
    // OTP-29.1.1.
    pub fn emit_i_apply_fun_only(&mut self) -> Result<(), ModuleError> {
        emit_apply_fun(self, true)
    }

    /// `apply(c_p, reg, I, 0)` on X0..X2; a null Export* raises with `apply3_mfa` at the
    /// instruction, otherwise ARG1 holds the Export* for `emit_setup_dispatchable_call`.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:211-244 (emit_variable_apply),
    // OTP-29.1.1.
    fn emit_variable_apply(&mut self, include_i: bool) -> Result<(), ModuleError> {
        let dispatch = self.code.new_label();
        let entry = self.code.new_label();
        self.code.bind(entry)?;
        emit_enter_runtime(&mut self.code, 3, APPLY_UPDATE)?;
        self.code.emit(|e| {
            e.mov_reg(Gpr::x(0), C_P)?;
            crate::arm::beam_asm::load_x_reg_array(e, Gpr::x(1))
        })?;
        if include_i {
            self.code.adr(Gpr::x(2), entry)?;
        } else {
            self.code.emit(|e| e.mov_const(Gpr::x(2), 0))?;
        }
        self.code.emit(|e| e.mov_const(Gpr::x(3), 0))?;
        self.fragment_call(addr(apply as *const ()))?;
        // Any number of X registers can be live at this point.
        emit_leave_runtime(&mut self.code, 6, APPLY_UPDATE)?;
        self.code.cbnz(Gpr::x(0), dispatch)?;
        self.emit_raise_exception(entry, &APPLY3_MFA)?;
        self.code.bind(dispatch)?;
        Ok(())
    }

    /// `fixed_apply(c_p, reg, Arity, I, 0)`: arguments in X0.., module and function in
    /// `x[Arity]`, `x[Arity+1]`; ARG1 holds the Export* afterwards, as in
    /// [`Self::emit_variable_apply`].
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:264-300 (emit_fixed_apply),
    // OTP-29.1.1.
    fn emit_fixed_apply(&mut self, arity: u32, include_i: bool) -> Result<(), ModuleError> {
        let dispatch = self.code.new_label();
        let entry = self.code.new_label();
        self.code.bind(entry)?;
        self.code
            .emit(|e| e.mov_const(Gpr::x(2), u64::from(arity)))?;
        emit_enter_runtime(&mut self.code, arity as usize + 2, APPLY_UPDATE)?;
        self.code.emit(|e| {
            e.mov_reg(Gpr::x(0), C_P)?;
            crate::arm::beam_asm::load_x_reg_array(e, Gpr::x(1))
        })?;
        if include_i {
            self.code.adr(Gpr::x(3), entry)?;
        } else {
            self.code.emit(|e| e.mov_const(Gpr::x(3), 0))?;
        }
        self.code.emit(|e| e.mov_const(Gpr::x(4), 0))?;
        self.fragment_call(addr(fixed_apply as *const ()))?;
        // All X registers are reloaded in case there has been an error.
        emit_leave_runtime(&mut self.code, 6, APPLY_UPDATE)?;
        self.code.cbnz(Gpr::x(0), dispatch)?;
        self.emit_raise_exception(entry, &APPLY3_MFA)?;
        self.code.bind(dispatch)?;
        Ok(())
    }

    /// `erlang_call(emit_setup_dispatchable_call(ARG1))`: calls
    /// `Export.dispatch.addresses[active_code_ix]`.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:310-313,388-403 (erlang_call,
    // emit_setup_dispatchable_call), OTP-29.1.1.
    fn emit_dispatch_call(&mut self) -> Result<(), ModuleError> {
        self.code.emit(|e| {
            e.ldr_regoff(TMP1, Gpr::x(0), ACTIVE_CODE_IX, 3)?;
            e.blr(TMP1)
        })?;
        Ok(())
    }

    /// `emit_leave_erlang_frame(); branch(emit_setup_dispatchable_call(ARG1))`: tail-calls
    /// `Export.dispatch.addresses[active_code_ix]`.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:256-262 and beam_asm.hpp:315-318
    // (branch), OTP-29.1.1.
    fn emit_dispatch_branch(&mut self) -> Result<(), ModuleError> {
        self.emit_leave_frame()?;
        self.code.emit(|e| {
            e.ldr_regoff(SUPER_TMP, Gpr::x(0), ACTIVE_CODE_IX, 3)?;
            e.br(SUPER_TMP)
        })?;
        // instr_call.cpp:261,315 (emit_i_apply_only, emit_apply_last).
        self.code.mark_unreachable();
        Ok(())
    }
}

// Port of erts/emulator/beam/jit/arm/instr_fun.cpp:330-344 (emit_i_apply_fun,
// emit_i_apply_fun_only), OTP-29.1.1: the shared fragment unpacks the argument list into the
// X registers and leaves the arity in x2 and the fun in x4 for `call_fun`. A malformed or too
// long list raises with erlang:apply/2 as the current MFA.
fn emit_apply_fun(asm: &mut BeamModuleAssembler, tail: bool) -> Result<(), ModuleError> {
    let apply_fun_shared = asm.ga(crate::beam_asm_global::GlobalLabels::ApplyFunShared);
    let unpacked = asm.code.new_label();
    asm.fragment_call(apply_fun_shared)?;
    asm.code.cbz(Gpr::x(0), unpacked)?;
    // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:300-316 (emit_apply_fun_shared,
    // `raise_error`: `ARG4 = &apply_mfa`), OTP-29.1.1.
    static APPLY2_MFA: std::sync::OnceLock<crate::bif::ErtsCodeMfa> = std::sync::OnceLock::new();
    let mfa = APPLY2_MFA.get_or_init(|| crate::bif::ErtsCodeMfa {
        module: arinsal_term::Term::atom(arinsal_term::atoms::ERLANG).word(),
        function: arinsal_term::Term::atom(arinsal_term::atoms::APPLY).word(),
        arity: 2,
    });
    asm.branch_error_with_mfa(std::ptr::from_ref(mfa) as usize)?;
    asm.code.bind(unpacked)?;
    asm.emit_dynamic_fun_call(tail, 0)?;
    Ok(())
}
