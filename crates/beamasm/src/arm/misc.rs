//! Miscellaneous BeamAsm instructions for messaging, apply, and match positions.

use arinsal_a64::enc::Gpr;

use crate::module::{ArgVal, BeamModuleAssembler, ModuleError};
use crate::rt::{addr, apply, fixed_apply};
use crate::{Update, emit_enter_runtime, emit_leave_runtime};

const C_P: Gpr = Gpr::x(21);
const ACTIVE_CODE_IX: Gpr = Gpr::x(24);

impl BeamModuleAssembler {
    /// `send`: `call_light_bif_shared` with `BIF_TRAP_EXPORT(BIF_send_2)` and `send_2`.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:612-624 (emit_send), OTP-29.1.1.
    pub fn emit_send(
        &mut self,
        fragment: usize,
        send_export: usize,
        send_2: usize,
    ) -> Result<(), ModuleError> {
        self.dispatch_light_bif_export(fragment, send_export, send_2)
    }

    /// Restores the saved bit offset in an `ErlSubBits` match context.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:371-384, OTP-29.1.1
    pub fn emit_bs_set_position(&mut self, ctx: ArgVal, pos: ArgVal) -> Result<(), ModuleError> {
        let ctx = self.source_reg(ctx)?;
        self.code.emit(|e| e.and_imm(Gpr::x(9), ctx, !7))?;
        let pos = self.source_reg_into(pos, Gpr::x(17))?;
        self.code.emit(|e| {
            e.asr_imm(Gpr::x(10), pos, 4)?;
            e.str_uoff(Gpr::x(10), Gpr::x(9), 16)
        })?;
        Ok(())
    }
}

/// Which apply form an instruction implements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplyKind {
    /// `apply Arity`: arguments in X0.., module and function in `x[Arity]`, `x[Arity+1]`.
    Fixed(u32),
    /// `apply/3` (`i_apply`): module, function and argument list in X0..X2.
    Apply3,
    /// `apply/2` (`i_apply_fun`): fun and argument list in X0, X1.
    Apply2,
}

/// Runtime entry points used by `apply/2`. `apply` / `fixed_apply` are the erts C
/// symbols the emitters `runtime_call`, as x86 does.
#[derive(Clone, Copy, Debug)]
pub struct ApplyRuntime {
    /// Shared fragment unpacking the `apply/2` argument list (`apply_fun_shared`).
    pub apply_fun_shared: usize,
    /// Resolves the fun of an `apply/2` that misses the local fun fast path.
    pub fun_resolver: crate::fun::FunResolver,
}

/// Calls the target of an apply form.
// Port of erts/emulator/beam/jit/arm/instr_call.cpp:246-249,263-266, OTP-29.1.1
pub fn emit_apply_call(
    asm: &mut BeamModuleAssembler,
    kind: ApplyKind,
    runtime: ApplyRuntime,
) -> Result<(), ModuleError> {
    emit_apply_common(asm, kind, runtime, false)
}

/// Tail-calls the target of an apply form after releasing `deallocate` Y slots.
// Port of erts/emulator/beam/jit/arm/instr_call.cpp:251-260,301-309, OTP-29.1.1
pub fn emit_apply_tail(
    asm: &mut BeamModuleAssembler,
    kind: ApplyKind,
    runtime: ApplyRuntime,
    deallocate: u32,
) -> Result<(), ModuleError> {
    asm.deallocate(deallocate)?;
    emit_apply_common(asm, kind, runtime, true)
}

fn emit_apply_common(
    asm: &mut BeamModuleAssembler,
    kind: ApplyKind,
    runtime: ApplyRuntime,
    tail: bool,
) -> Result<(), ModuleError> {
    match kind {
        ApplyKind::Apply2 => emit_apply_fun(asm, runtime, tail),
        // Port of erts/emulator/beam/jit/arm/instr_call.cpp:246-260 (emit_i_apply,
        // emit_i_apply_last), OTP-29.1.1.
        ApplyKind::Apply3 if tail => asm.emit_i_apply_only(),
        ApplyKind::Apply3 => {
            asm.emit_variable_apply(false)?;
            asm.emit_dispatch_call()
        }
        // Port of erts/emulator/beam/jit/arm/instr_call.cpp:302-316 (emit_apply,
        // emit_apply_last), OTP-29.1.1.
        ApplyKind::Fixed(arity) => {
            asm.emit_fixed_apply(arity, tail)?;
            if tail {
                asm.emit_dispatch_branch()
            } else {
                asm.emit_dispatch_call()
            }
        }
    }
}

/// `apply3_mfa` (instr_call.cpp): the MFA an `apply` that cannot resolve its target raises
/// with.
fn apply3_mfa() -> &'static crate::bif::ErtsCodeMfa {
    static APPLY3_MFA: std::sync::OnceLock<crate::bif::ErtsCodeMfa> = std::sync::OnceLock::new();
    APPLY3_MFA.get_or_init(|| crate::bif::ErtsCodeMfa {
        module: arinsal_term::Term::atom(arinsal_term::atoms::ERLANG).word(),
        function: arinsal_term::Term::atom(arinsal_term::atoms::APPLY).word(),
        arity: 3,
    })
}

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
        self.emit_raise_exception(entry, apply3_mfa())?;
        self.code.bind(dispatch)?;
        Ok(())
    }

    /// `fixed_apply(c_p, reg, Arity, I, 0)`: arguments in X0.., module and function in
    /// `x[Arity]`, `x[Arity+1]`; ARG1 holds the Export* afterwards, as in
    /// [`Self::emit_variable_apply`].
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:264-300 (emit_fixed_apply),
    // OTP-29.1.1.
    fn emit_fixed_apply(&mut self, arity: u32, include_i: bool) -> Result<(), ModuleError> {
        if arity > 255 {
            return Err(ModuleError::InvalidOperand("apply arity exceeds 255"));
        }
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
        self.emit_raise_exception(entry, apply3_mfa())?;
        self.code.bind(dispatch)?;
        Ok(())
    }

    /// `erlang_call(emit_setup_dispatchable_call(ARG1))`: calls
    /// `Export.dispatch.addresses[active_code_ix]`.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:310-313,388-403 (erlang_call,
    // emit_setup_dispatchable_call), OTP-29.1.1.
    fn emit_dispatch_call(&mut self) -> Result<(), ModuleError> {
        self.code.emit(|e| {
            e.ldr_regoff(Gpr::x(14), Gpr::x(0), ACTIVE_CODE_IX, 3)?;
            e.blr(Gpr::x(14))
        })?;
        Ok(())
    }

    /// `emit_leave_erlang_frame(); branch(emit_setup_dispatchable_call(ARG1))`: tail-calls
    /// `Export.dispatch.addresses[active_code_ix]`.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:256-262 and beam_asm.hpp:315-318
    // (branch), OTP-29.1.1.
    fn emit_dispatch_branch(&mut self) -> Result<(), ModuleError> {
        self.code
            .emit(|e| e.ldr_regoff(Gpr::x(14), Gpr::x(0), ACTIVE_CODE_IX, 3))?;
        self.emit_leave_frame()?;
        self.code.emit(|e| e.br(Gpr::x(14)))?;
        Ok(())
    }
}

// Port of erts/emulator/beam/jit/arm/instr_fun.cpp:330-344 (emit_i_apply_fun,
// emit_i_apply_fun_only), OTP-29.1.1: the shared fragment unpacks the argument list into the
// X registers and leaves the arity in x2 and the fun in x4 for `call_fun`. A malformed or too
// long list raises with erlang:apply/2 as the current MFA.
fn emit_apply_fun(
    asm: &mut BeamModuleAssembler,
    runtime: ApplyRuntime,
    tail: bool,
) -> Result<(), ModuleError> {
    if runtime.apply_fun_shared == 0 {
        return Err(ModuleError::InvalidOperand("apply/2 fragment is missing"));
    }
    let unpacked = asm.code.new_label();
    asm.fragment_call(runtime.apply_fun_shared)?;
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
    asm.emit_dynamic_fun_call(runtime.fun_resolver, tail, 0)?;
    Ok(())
}
