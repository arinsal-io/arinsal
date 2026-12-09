//! Closure allocation, lambda entry trampolines, and fun calls.
//! Port of erts/emulator/beam/jit/arm/instr_fun.cpp, OTP-29.1.1.

use crate::common::args::Type;
use arinsal_a64::enc::{Cond, Gpr};

use arinsal_a64::exec::ExecError;

use super::beam_asm::TMP1;
use crate::arm::raise_frag::{enter_runtime_frame, leave_runtime_frame};
use crate::arm::rt::{self, addr};
use crate::beam_asm_global::{BeamGlobalAssembler, GlobalLabels, fail, runtime_call};
use crate::common::process;
use crate::module::{ArgVal, BeamModuleAssembler, ModuleError};
use crate::{Update, emit_enter_runtime, emit_leave_runtime};

const XREGS: [Gpr; 6] = [
    Gpr::x(25),
    Gpr::x(26),
    Gpr::x(27),
    Gpr::x(28),
    logical_xreg(15),
    logical_xreg(16),
];
const FUN_SUBTAG: u64 = 0x14;
const ACTIVE_CODE_IX: Gpr = Gpr::x(24);

// These entries map logical XREG4/5 to their caller-saved hardware registers.
const fn logical_xreg(index: u8) -> Gpr {
    Gpr::x(index)
}

/// Identifies a statically known lambda trampoline or a dynamically resolved fun.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FunCallTag {
    /// `unsafe`: test that the operand is a fun of the right arity before calling it.
    Dynamic,
    /// `safe`: the compiler proved the operand is a fun of the right arity, so the call skips
    /// the fun and arity tests.
    // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:402-423 (`Tag == am_safe`), OTP-29.1.1.
    DynamicSafe,
    /// Call the lambda trampoline registered with this identifier.
    Lambda(u32),
}

/// `i_call_fun2`'s `Tag`: the lambda's fun entry (`'F'`), or `am_safe`/`am_unsafe` (`'a'`).
// Port of erts/emulator/beam/jit/arm/instr_fun.cpp:402-455 (`Tag.isLambda()`,
// `Tag.as<ArgImmed>().get() == am_safe`), OTP-29.1.1.
fn fun_call_tag(tag: ArgVal) -> Result<FunCallTag, ModuleError> {
    const SAFE: u64 = arinsal_term::Term::atom(arinsal_term::atoms::SAFE).word();
    const UNSAFE: u64 = arinsal_term::Term::atom(arinsal_term::atoms::UNSAFE).word();
    match tag {
        ArgVal {
            ty: Type::FunEntry,
            val,
        } => Ok(FunCallTag::Lambda(val as u32)),
        ArgVal {
            ty: Type::Immediate,
            val: SAFE,
        } => Ok(FunCallTag::DynamicSafe),
        ArgVal {
            ty: Type::Immediate,
            val: UNSAFE,
        } => Ok(FunCallTag::Dynamic),
        _ => Err(ModuleError::InvalidOperand(
            "call_fun2 tag must be safe, unsafe or a fun entry",
        )),
    }
}

/// The register holding the fun of an `i_call_fun`: X registers above the register cache
/// live in the scheduler's X array.
fn fun_register(arity: u8) -> ArgVal {
    ArgVal::xreg(u32::from(arity))
}

impl BeamModuleAssembler {
    /// Register that receives a new fun term; memory destinations go through a scratch register.
    fn fun_destination(&self, dst: ArgVal) -> Result<(Gpr, bool), ModuleError> {
        match dst {
            ArgVal {
                ty: Type::XReg,
                val: index,
            } if index < 6 => Ok((XREGS[index as usize], false)),
            ArgVal { ty: Type::YReg, .. } | ArgVal { ty: Type::XReg, .. } => Ok((Gpr::x(8), true)),
            _ => Err(ModuleError::InvalidOperand(
                "fun destination must be an X or Y register",
            )),
        }
    }

    fn finish_fun_destination(&mut self, dst: ArgVal, spill: bool) -> Result<(), ModuleError> {
        if spill {
            self.store_register(dst, Gpr::x(8))?;
        }
        Ok(())
    }

    /// Allocates a local fun with an `ArgLambda` slot resolved by the loader.
    // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:211-251 (emit_i_make_fun3), OTP-29.1.1.
    pub fn emit_i_make_fun3(
        &mut self,
        lambda: ArgVal,
        dst: ArgVal,
        arity: ArgVal,
        num_free: ArgVal,
        env: &[ArgVal],
    ) -> Result<(), ModuleError> {
        debug_assert_eq!(num_free.val as usize, env.len());
        let (lambda, arity) = (lambda.val as u32, arity.val as u8);
        if env.len() > u8::MAX as usize || arity as usize + env.len() >= 64 {
            return Err(ModuleError::InvalidOperand(
                "invalid fun arity or environment size",
            ));
        }
        let (destination, spill) = self.fun_destination(dst)?;
        let header = FUN_SUBTAG | (u64::from(arity) << 8) | ((env.len() as u64) << 16);
        self.code.emit(|e| {
            e.mov_const(Gpr::x(9), header)?;
            e.str_uoff(Gpr::x(9), Gpr::x(23), 0)
        })?;
        if let Some(relocation) =
            self.code
                .ldr_patched_constant(Gpr::x(9), Type::FunEntry as u8, u64::from(lambda))?
        {
            self.lambdas.entry(lambda).or_default().push(relocation);
        }
        self.code.emit(|e| e.str_uoff(Gpr::x(9), Gpr::x(23), 8))?;
        for (index, source) in env.iter().copied().enumerate() {
            let value = self.source_reg(source)?;
            let offset = 16 + index as u32 * 8;
            self.code.emit(|e| e.str_uoff(value, Gpr::x(23), offset))?;
        }
        self.code.emit(|e| {
            e.add_imm(destination, Gpr::x(23), 2, false)?;
            e.add_imm(
                Gpr::x(23),
                Gpr::x(23),
                ((2 + env.len() as u32) * 8) as u16,
                false,
            )
        })?;
        self.finish_fun_destination(dst, spill)
    }

    /// Emits an environment-unpacking entry for a statically known lambda.
    // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:167-205 (emit_i_lambda_trampoline),
    // OTP-29.1.1.
    pub fn emit_i_lambda_trampoline(
        &mut self,
        lambda: ArgVal,
        lbl: ArgVal,
        arity: ArgVal,
        num_free: ArgVal,
    ) -> Result<(), ModuleError> {
        self.lambda_trampoline(
            lambda.val as u32,
            lbl.val as u32,
            arity.val.min(u64::from(u8::MAX)) as u8,
            num_free.val.min(u64::from(u8::MAX)) as u8,
        )
    }

    /// The trampoline of lambda `lambda`: unpacks its `num_free` environment values, then
    /// jumps to `target`.
    // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:167-205 (emit_i_lambda_trampoline),
    // OTP-29.1.1.
    fn lambda_trampoline(
        &mut self,
        lambda: u32,
        target: u32,
        total_arity: u8,
        num_free: u8,
    ) -> Result<(), ModuleError> {
        if self.defined_lambdas.insert(lambda, ()).is_some() {
            return Err(ModuleError::DuplicateLabel(lambda));
        }
        let trampoline = self.lambda_label(lambda);
        self.code.bind(trampoline)?;
        if num_free != 0 {
            self.code.emit(|e| {
                e.and_imm(Gpr::x(9), Gpr::x(3), !7)?;
                e.add_imm(Gpr::x(9), Gpr::x(9), 16, false)
            })?;
            let start = usize::from(total_arity - num_free);
            for i in 0..usize::from(num_free) {
                let index = start + i;
                let offset = (i as u32) * 8;
                if index < XREGS.len() {
                    self.code
                        .emit(|e| e.ldr_uoff(XREGS[index], Gpr::x(9), offset))?;
                } else {
                    // X registers above the register cache live in the X register array.
                    self.code.emit(|e| {
                        e.ldr_uoff(Gpr::x(10), Gpr::x(9), offset)?;
                        e.str_uoff(
                            Gpr::x(10),
                            Gpr::x(19),
                            crate::arm::beam_asm::x_ref(index as u32),
                        )
                    })?;
                }
            }
        }
        let label = self.label(target);
        self.code.b(label)?;
        self.code.mark_unreachable();
        Ok(())
    }

    /// Calls a fun with arity taken from the `i_call_fun` operand.
    // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:457-462 (emit_i_call_fun), OTP-29.1.1.
    pub fn emit_i_call_fun(&mut self, arity: ArgVal) -> Result<(), ModuleError> {
        let arity = arity.val.min(u64::from(u8::MAX)) as u8;
        self.emit_fun_call(FunCallTag::Dynamic, arity, fun_register(arity), false, 0)
    }

    /// Tail-calls a fun with arity taken from the `i_call_fun` operand.
    // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:464-470 (emit_i_call_fun_last),
    // OTP-29.1.1.
    pub fn emit_i_call_fun_last(
        &mut self,
        arity: ArgVal,
        deallocate: ArgVal,
    ) -> Result<(), ModuleError> {
        let arity = arity.val.min(u64::from(u8::MAX)) as u8;
        let deallocate = deallocate.val as u32;
        self.emit_fun_call(
            FunCallTag::Dynamic,
            arity,
            fun_register(arity),
            true,
            deallocate,
        )
    }

    /// Calls a statically tagged lambda or dynamically resolved fun.
    // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:402-423 (emit_i_call_fun2), OTP-29.1.1.
    pub fn emit_i_call_fun2(
        &mut self,
        tag: ArgVal,
        arity: ArgVal,
        func: ArgVal,
    ) -> Result<(), ModuleError> {
        let tag = fun_call_tag(tag)?;
        let arity = arity.val.min(u64::from(u8::MAX)) as u8;
        self.emit_fun_call(tag, arity, func, false, 0)
    }

    /// Deallocates the frame and tail-calls a statically tagged or dynamic fun.
    // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:425-455 (emit_i_call_fun2_last),
    // OTP-29.1.1.
    pub fn emit_i_call_fun2_last(
        &mut self,
        tag: ArgVal,
        arity: ArgVal,
        func: ArgVal,
        deallocate: ArgVal,
    ) -> Result<(), ModuleError> {
        let tag = fun_call_tag(tag)?;
        let arity = arity.val.min(u64::from(u8::MAX)) as u8;
        self.emit_fun_call(tag, arity, func, true, deallocate.val as u32)
    }

    /// `i_lambda_error Dummy`: a pseudo-instruction that signals a lambda load error and
    /// never runs.
    // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:473-475 (emit_i_lambda_error),
    // OTP-29.1.1.
    pub fn emit_i_lambda_error(&mut self, _dummy: ArgVal) -> Result<(), ModuleError> {
        self.emit_nyi(c"emit_i_lambda_error")
    }

    // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:402-455 (emit_i_call_fun2,
    // emit_i_call_fun2_last), OTP-29.1.1.
    fn emit_fun_call(
        &mut self,
        tag: FunCallTag,
        arity: u8,
        func: ArgVal,
        tail: bool,
        deallocate: u32,
    ) -> Result<(), ModuleError> {
        let source = self.source_reg(func)?;
        self.code.emit(|e| e.mov_reg(Gpr::x(3), source))?;
        match tag {
            FunCallTag::Lambda(id) => {
                let trampoline = self.lambda_label(id);
                if tail {
                    self.deallocate(deallocate)?;
                    self.emit_leave_frame()?;
                    self.code.b(trampoline)?;
                    self.code.mark_unreachable();
                } else {
                    // erlang_call (beam_asm.hpp:310-332): `bl` keeps the return-address
                    // predictor paired with the callee's `ret`.
                    self.code.bl(trampoline)?;
                }
                Ok(())
            }
            FunCallTag::Dynamic | FunCallTag::DynamicSafe => {
                // Make the lower 16 bits of x2 equal those of the header word of all funs
                // with this arity (erts ARG3).
                self.code
                    .emit(|e| e.mov_const(Gpr::x(2), FUN_SUBTAG | (u64::from(arity) << 8)))?;
                self.emit_call_fun(tag == FunCallTag::DynamicSafe, tail, deallocate)?;
                if tail {
                    // instr_fun.cpp:446 (emit_i_call_fun2_last).
                    self.code.mark_unreachable();
                }
                Ok(())
            }
        }
    }

    /// Calls the fun in ARG4 (x3) whose expected header bits (`FUN_SUBTAG` and arity) are in
    /// ARG3 (x2). `skip_header_test` is the `safe` tag; otherwise a non-fun or a fun of another
    /// arity lands in the module's `call_fun` error handler through the same call instruction.
    /// The entry (an `ErlFunEntry` or an `Export`) is loaded into ARG1 (x0) and its address for
    /// the active code index into TMP1 (x8), so the code, the export trampoline, the
    /// `unloaded_fun` and the `save_calls_fun` fragments all start from ARG1 like erts.
    // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:346-400 (emit_call_fun), OTP-29.1.1.
    pub(crate) fn emit_call_fun(
        &mut self,
        skip_header_test: bool,
        tail: bool,
        deallocate: u32,
    ) -> Result<(), ModuleError> {
        let next = self.code.new_label();
        // Speculatively untag the ErlFunThing.
        self.code.emit(|e| e.and_imm(Gpr::x(9), Gpr::x(3), !7))?;
        if !skip_header_test {
            // Load the error fragment into TMP1 so that any failed test lands there.
            let error = self.fragment_label(self.ga(GlobalLabels::HandleCallFunError));
            self.code.adr(TMP1, error)?;
        }
        // The `handle_call_fun_error` and `unloaded_fun` fragments expect the current pc in
        // ARG5 (x4); LR points elsewhere for tail calls.
        self.code.adr(Gpr::x(4), next)?;
        if skip_header_test {
            self.code.emit(|e| e.ldr_uoff(Gpr::x(0), Gpr::x(9), 8))?;
        } else {
            // As emit_is_boxed(): anything but a boxed term has bit 0 set.
            self.code.emit(|e| e.tst_imm(Gpr::x(3), 1))?;
            self.code.b_cond(Cond::Ne, next)?;
            // Header word and `ErlFunThing->entry`: boxed terms are at least two words.
            self.code
                .emit(|e| e.ldp(Gpr::x(9), Gpr::x(0), Gpr::x(9), 0))?;
            // Combined fun type and arity test.
            self.code.emit(|e| {
                e.cmp_ext(
                    Gpr::x(2),
                    arinsal_a64::enc::Extended {
                        reg: Gpr::w(9),
                        extend: arinsal_a64::enc::Extend::Uxth,
                        amount: 0,
                    },
                )
            })?;
            self.code.b_cond(Cond::Ne, next)?;
        }
        // emit_setup_dispatchable_call: `addresses[active_code_ix]` of the fun or export entry.
        self.code
            .emit(|e| e.ldr_regoff(TMP1, Gpr::x(0), ACTIVE_CODE_IX, 3))?;
        self.code.bind(next)?;
        crate::emit_validate_native_cursor(&mut self.code)?;
        if tail {
            self.deallocate(deallocate)?;
            self.emit_leave_frame()?;
            self.code.emit(|e| e.br(TMP1))?;
        } else {
            // erlang_call (beam_asm.hpp:310-332): `blr` keeps the return-address
            // predictor paired with the callee's `ret`.
            self.code.emit(|e| e.blr(TMP1))?;
            crate::emit_validate_native_cursor(&mut self.code)?;
        }
        Ok(())
    }

    /// Calls the fun in x3 with the argument count in x2 (`apply/2`).
    // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:253-344 (emit_apply_fun_shared sets
    // ARG3 to the fun header of that arity, then emit_i_apply_fun), OTP-29.1.1.
    pub(crate) fn emit_dynamic_fun_call(
        &mut self,
        tail: bool,
        deallocate: u32,
    ) -> Result<(), ModuleError> {
        self.code.emit(|e| {
            e.lsl_imm(Gpr::x(2), Gpr::x(2), 8)?;
            e.add_imm(Gpr::x(2), Gpr::x(2), FUN_SUBTAG as u16, false)
        })?;
        self.emit_call_fun(false, tail, deallocate)
    }
}

const C_P: Gpr = Gpr::x(21);
const E: Gpr = Gpr::x(20);
const HTOP: Gpr = Gpr::x(23);
const SCHEDULER_REGS: Gpr = Gpr::x(19);
const ARG1: Gpr = Gpr::x(0);
const ARG2: Gpr = Gpr::x(1);
const ARG3: Gpr = Gpr::x(2);
const ARG4: Gpr = Gpr::x(3);
const ARG5: Gpr = Gpr::x(4);
const XREG0: Gpr = Gpr::x(25);
const XREG1: Gpr = Gpr::x(26);
const TMP_MEM1: u32 = crate::arm::beam_asm::tmp_mem_ref(0);
const TMP_MEM2: u32 = crate::arm::beam_asm::tmp_mem_ref(1);
const PROCESS_FREASON: u32 = process::FREASON as u32;
const _: () = assert!(process::FVALUE == process::FREASON + 8);
/// `FUN_HEADER_ARITY_OFFS`.
const FUN_HEADER_ARITY_OFFS: u8 = 8;

impl BeamGlobalAssembler {
    /// `unloaded_fun`: the address of every code index of a fun entry without code. Entered
    /// from a `call_fun` site: ARG3 = expected header bits, ARG4 = fun, ARG5 = the call site
    /// (LR points elsewhere for tail calls).
    // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:34-62 (emit_unloaded_fun), OTP-29.1.1.
    pub(super) fn emit_unloaded_fun(&mut self) -> Result<(), ExecError> {
        let raise_exception_shared = self.label(GlobalLabels::RaiseExceptionShared);
        let update = Update::HEAP_ALLOC
            .union(Update::X_REGS)
            .union(Update::REDUCTIONS);
        let code = &mut self.code;
        let error = code.new_label();
        code.emit(|e| e.str_uoff(ARG5, SCHEDULER_REGS, TMP_MEM1))
            .map_err(fail)?;
        enter_runtime_frame(code).map_err(fail)?;
        emit_enter_runtime(code, 6, update).map_err(fail)?;
        code.emit(|e| {
            e.mov_reg(ARG1, C_P)?;
            crate::arm::beam_asm::load_x_reg_array(e, ARG2)?;
            e.lsr_imm(ARG3, ARG3, FUN_HEADER_ARITY_OFFS)?;
            // ARG4 has already been set.
            e.mov_reg(ARG5, ACTIVE_CODE_IX)?;
            runtime_call(e, addr(rt::beam_jit_handle_unloaded_fun as *const ()))
        })
        .map_err(fail)?;
        emit_leave_runtime(code, 6, update.union(Update::CODE_INDEX)).map_err(fail)?;
        leave_runtime_frame(code).map_err(fail)?;
        code.cbz(ARG1, error).map_err(fail)?;
        code.emit(|e| {
            // emit_setup_dispatchable_call(ARG1).
            e.ldr_regoff(TMP1, ARG1, ACTIVE_CODE_IX, 3)?;
            e.br(TMP1)
        })
        .map_err(fail)?;
        code.bind(error).map_err(fail)?;
        code.emit(|e| {
            e.ldr_uoff(ARG2, SCHEDULER_REGS, TMP_MEM1)?;
            e.mov_reg(ARG4, Gpr::xzr())
        })
        .map_err(fail)?;
        code.b(raise_exception_shared).map_err(fail)
    }

    /// `handle_call_fun_error`: raises `badfun` or `badarity` for a failed `call_fun` test.
    /// Runs on the Erlang stack with ARG3 = expected header bits, ARG4 = fun and ARG5 = the
    /// call site.
    // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:64-131 (emit_handle_call_fun_error),
    // OTP-29.1.1.
    pub(super) fn emit_handle_call_fun_error(&mut self) -> Result<(), ExecError> {
        let raise_exception_shared = self.label(GlobalLabels::RaiseExceptionShared);
        let garbage_collect = self.label(GlobalLabels::GarbageCollect);
        let code = &mut self.code;
        let bad_arity = code.new_label();
        let bad_fun = code.new_label();
        // emit_is_boxed(bad_fun, ARG4).
        code.emit(|e| e.tst_imm(ARG4, 1)).map_err(fail)?;
        code.b_cond(Cond::Ne, bad_fun).map_err(fail)?;
        code.emit(|e| {
            // emit_boxed_val(emit_ptr_val(ARG4)): the low header byte.
            e.ldurb(Gpr::w(8), ARG4, -2)?;
            e.cmp_imm(TMP1, FUN_SUBTAG as u16, false)
        })
        .map_err(fail)?;
        code.b_cond(Cond::Eq, bad_arity).map_err(fail)?;

        code.bind(bad_fun).map_err(fail)?;
        code.emit(|e| {
            e.mov_const(TMP1, arinsal_term::exc::EXC_BADFUN)?;
            e.stp(TMP1, ARG4, C_P, PROCESS_FREASON as i16)?;
            e.mov_reg(ARG2, ARG5)?;
            e.mov_reg(ARG4, Gpr::xzr())
        })
        .map_err(fail)?;
        code.b(raise_exception_shared).map_err(fail)?;

        code.bind(bad_arity).map_err(fail)?;
        code.emit(|e| e.stp(ARG4, ARG5, SCHEDULER_REGS, TMP_MEM1 as i16))
            .map_err(fail)?;
        emit_enter_runtime(code, 6, Update::HEAP_ALLOC.union(Update::X_REGS)).map_err(fail)?;
        code.emit(|e| {
            e.mov_reg(ARG1, C_P)?;
            crate::arm::beam_asm::load_x_reg_array(e, ARG2)?;
            e.lsr_imm(ARG3, ARG3, FUN_HEADER_ARITY_OFFS)?;
            runtime_call(e, addr(rt::beam_jit_build_argument_list as *const ()))
        })
        .map_err(fail)?;
        emit_leave_runtime(code, 6, Update::HEAP_ALLOC.union(Update::X_REGS)).map_err(fail)?;
        code.emit(|e| {
            e.ldr_uoff(XREG0, SCHEDULER_REGS, TMP_MEM1)?;
            e.mov_reg(XREG1, ARG1)
        })
        .map_err(fail)?;
        // Create the {Fun, Args} tuple.
        let after_gc = code.new_label();
        code.emit(|e| {
            e.add_imm(
                ARG3,
                HTOP,
                ((3 + arinsal_term::S_RESERVED) * 8) as u16,
                false,
            )?;
            e.cmp_reg(ARG3, E, arinsal_a64::enc::Shift::Lsl, 0)
        })
        .map_err(fail)?;
        code.b_cond(Cond::Ls, after_gc).map_err(fail)?;
        code.emit(|e| e.mov_const(ARG4, 2)).map_err(fail)?;
        code.bl(garbage_collect).map_err(fail)?;
        code.bind(after_gc).map_err(fail)?;
        code.emit(|e| {
            e.add_imm(ARG1, HTOP, 2, false)?;
            // make_arityval(2).
            e.mov_const(TMP1, 2 << 6)?;
            e.str_post(TMP1, HTOP, 8)?;
            e.stp_post(XREG0, XREG1, HTOP, 16)?;
            e.mov_const(TMP1, arinsal_term::exc::EXC_BADARITY)?;
            e.stp(TMP1, ARG1, C_P, PROCESS_FREASON as i16)?;
            e.ldr_uoff(ARG2, SCHEDULER_REGS, TMP_MEM2)?;
            e.mov_reg(ARG4, Gpr::xzr())
        })
        .map_err(fail)?;
        code.b(raise_exception_shared).map_err(fail)
    }
}
