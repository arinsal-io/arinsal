//! Port of erts/emulator/beam/jit/arm/instr_float.cpp, OTP-29.1.1.

use super::beam_asm::{F_REG_ARRAY_REF, NUM_REGISTER_BACKED_XREGS, lea_sched_ref, tmp_mem_ref};
use super::beam_asm_global::{BeamGlobalAssembler, GlobalLabels, runtime_call};
use super::raise_frag::{enter_runtime_frame, leave_runtime_frame};
use crate::common::args::{ArgFRegister, ArgRegister, ArgSource};
use crate::common::process;
use crate::module::BeamModuleAssembler;
use crate::types::{BeamModuleAssemblerCommon, type_id};
use crate::{Update, emit_enter_runtime, emit_leave_runtime};
use arinsal_a64::enc::{Cond, Gpr, Shift, Shifted, VecReg};

const ARG1: Gpr = Gpr::x(0);
const ARG2: Gpr = Gpr::x(1);
const ARG4: Gpr = Gpr::x(3);
const TMP1: Gpr = Gpr::x(8);
const TMP2: Gpr = Gpr::x(9);
const SCHEDULER_REGS: Gpr = Gpr::x(19);
const C_P: Gpr = Gpr::x(21);
const HTOP: Gpr = Gpr::x(23);
const D0: VecReg = VecReg(0);
const D1: VecReg = VecReg(1);
const D2: VecReg = VecReg(2);
const TAG_PRIMARY_BOXED: u16 = 2;
const TAG_PTR_MASK: u64 = 7;
const TAG_IMMED1_MASK: u16 = 0x0f;
const TAG_IMMED1_SIZE: u8 = 4;
const TAG_HEADER_MASK: u64 = 0x3f;
const BIG_SIGN_BIT: u64 = 0x04;
const TAG_HEADER_POS_BIG: u16 = 0x08;
const HEADER_FLONUM: u16 = (1 << 6) | 0x18;

/// `int big_to_double(Eterm x, double *resp)` from `big.h`.
pub use crate::raw::BigToFloat;

/// The operation to emit before checking the floating-point result.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FloatOp {
    /// IEEE-754 addition.
    Add,
    /// IEEE-754 subtraction.
    Sub,
    /// IEEE-754 multiplication.
    Mul,
    /// IEEE-754 division.
    Div,
}

/// `Variable<a64::Vec>`: a machine register and an optional scheduler slot to flush.
// Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1469–1502, OTP-29.1.1.
#[derive(Clone, Copy)]
struct FloatVar {
    reg: VecReg,
    slot: Option<u32>,
}

impl FloatVar {
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1494–1502 (init_destination), OTP-29.1.1.
    fn destination(dst: ArgFRegister, tmp: VecReg) -> Self {
        let index = dst.get();
        if index < 8 {
            Self {
                reg: VecReg(u8::try_from(index).expect("register-backed float index") + 8),
                slot: None,
            }
        } else {
            Self {
                reg: tmp,
                slot: Some(F_REG_ARRAY_REF + index * 8),
            }
        }
    }
}

impl BeamGlobalAssembler {
    // Port of erts/emulator/beam/jit/arm/instr_float.cpp:33–52, OTP-29.1.1.
    pub(super) fn emit_check_float_error(&mut self) {
        let entry = self.label(GlobalLabels::CheckFloatError);
        let raise = self.label(GlobalLabels::RaiseException);
        let double_max = self.code.new_label();
        let error = self.code.new_label();
        self.code.emit(|e| e.align(2));
        self.code.bind(entry);
        self.code.emit(|e| e.fabs(VecReg(30), D0));
        self.code.ldr_d_label(VecReg(31), double_max);
        self.code.emit(|e| e.fcmp(VecReg(30), VecReg(31)));
        self.code.b_cond(Cond::Hi, error);
        self.code.emit(|e| e.ret(Gpr::x(30)));

        self.code.emit(|e| e.align(2));
        self.code.bind(double_max);
        self.code.data_u64(f64::MAX.to_bits());

        self.code.bind(error);
        self.code.emit(|e| {
            e.mov_reg(ARG4, Gpr::xzr())?;
            e.mov_const(TMP1, crate::exc::EXC_BADARITH)?;
            e.str_uoff(TMP1, C_P, process::FREASON as u32)
        });
        self.code.b(raise);
    }

    // Port of erts/emulator/beam/jit/arm/instr_float.cpp:96–136, OTP-29.1.1.
    pub(super) fn emit_fconv_shared(&mut self) {
        let entry = self.label(GlobalLabels::FconvShared);
        let raise = self.label(GlobalLabels::RaiseException);
        let error = self.code.new_label();
        self.code.emit(|e| e.align(2));
        self.code.bind(entry);
        self.code.tbnz(ARG1, 0, error);
        self.code.emit(|e| {
            e.and_imm(TMP1, ARG1, !TAG_PTR_MASK)?;
            e.ldr_uoff(TMP1, TMP1, 0)?;
            e.mov_const(TMP2, TAG_HEADER_MASK - BIG_SIGN_BIT)?;
            e.and_reg(
                TMP2,
                TMP1,
                Shifted {
                    reg: TMP2,
                    shift: Shift::Lsl,
                    amount: 0,
                },
            )?;
            e.cmp_imm(TMP2, TAG_HEADER_POS_BIG, false)
        });
        self.code.b_cond(Cond::Ne, error);

        let update = Update::NONE;
        let live = NUM_REGISTER_BACKED_XREGS as usize;
        let tmp_mem1 = tmp_mem_ref(0);
        enter_runtime_frame(&mut self.code);
        emit_enter_runtime(&mut self.code, live, update);
        self.code.emit(|e| {
            lea_sched_ref(e, ARG2, tmp_mem1)?;
            runtime_call(e, crate::raw::big_to_double as BigToFloat as usize)
        });
        emit_leave_runtime(&mut self.code, live, update);
        leave_runtime_frame(&mut self.code);

        self.code.tbnz(Gpr::w(0), 31, error);
        self.code.emit(|e| {
            e.ldr_d_uoff(D0, SCHEDULER_REGS, tmp_mem1)?;
            e.ret(Gpr::x(30))
        });

        self.code.bind(error);
        self.code.emit(|e| {
            e.mov_reg(ARG4, Gpr::xzr())?;
            e.mov_const(TMP1, crate::exc::EXC_BADARITH)?;
            e.str_uoff(TMP1, C_P, process::FREASON as u32)
        });
        self.code.b(raise);
    }
}

impl BeamModuleAssembler {
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1608–1616 (load_source), OTP-29.1.1.
    fn load_float_source(&mut self, src: ArgFRegister, tmp: VecReg) -> VecReg {
        let source = FloatVar::destination(src, tmp);
        if let Some(slot) = source.slot {
            self.code
                .emit(|e| e.ldr_d_uoff(source.reg, SCHEDULER_REGS, slot));
        }
        source.reg
    }

    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1667–1673 (flush_var), OTP-29.1.1.
    fn flush_float_var(&mut self, dst: FloatVar) {
        if let Some(slot) = dst.slot {
            self.code
                .emit(|e| e.str_d_uoff(dst.reg, SCHEDULER_REGS, slot));
        }
    }

    /// Loads the payload of a boxed float.
    // Port of erts/emulator/beam/jit/arm/instr_float.cpp:71–79, OTP-29.1.1.
    pub fn emit_fload(&mut self, src: ArgSource, dst: ArgFRegister) {
        let src = self.source_reg_into(src.into(), TMP1);
        let dst = FloatVar::destination(dst, D0);
        // `emit_ptr_val` is the identity with address-range literal tagging.
        self.code
            .emit(|e| e.ldur_d(dst.reg, src, 8 - TAG_PRIMARY_BOXED as i16));
        self.flush_float_var(dst);
    }

    /// Boxes a floating-point register in the process young heap.
    // Port of erts/emulator/beam/jit/arm/instr_float.cpp:81–94, OTP-29.1.1.
    pub fn emit_fstore(&mut self, src: ArgFRegister, dst: ArgRegister) {
        let src = self.load_float_source(src, D0);
        let dst = self.pair_destination(dst.into(), TMP1);
        self.code.emit(|e| {
            e.add_imm(dst.reg, HTOP, TAG_PRIMARY_BOXED, false)?;
            e.mov_const(TMP2, u64::from(HEADER_FLONUM))?;
            e.str_post(TMP2, HTOP, 8)?;
            e.str_d_post(src, HTOP, 8)
        });
        self.flush_var(dst);
    }

    /// Converts small integers and floats inline, with a shared bignum conversion.
    // Port of erts/emulator/beam/jit/arm/instr_float.cpp:138–195, OTP-29.1.1.
    pub fn emit_fconv(&mut self, src: ArgSource, dst: ArgFRegister) {
        let dst = FloatVar::destination(dst, D0);
        let source = self.source_reg_into(src.into(), ARG1);

        if self.always_small(src.into()) {
            self.code.emit(|e| {
                e.asr_imm(TMP1, source, TAG_IMMED1_SIZE)?;
                e.scvtf_d_x(dst.reg, TMP1)
            });
            self.flush_float_var(dst);
            return;
        }

        let next = self.code.new_label();
        let not_small = self.code.new_label();
        let fallback = self.code.new_label();
        self.code.emit(|e| {
            e.and_imm(TMP1, source, u64::from(TAG_IMMED1_MASK))?;
            e.cmp_imm(TMP1, TAG_IMMED1_MASK, false)
        });
        self.code.b_cond(Cond::Ne, not_small);
        self.code.emit(|e| {
            e.asr_imm(TMP1, source, TAG_IMMED1_SIZE)?;
            e.scvtf_d_x(dst.reg, TMP1)
        });
        self.code.b(next);

        self.code.bind(not_small);
        if !self.never_one_of(src.into(), type_id::FLOAT) {
            if !self.always_one_of(src.into(), type_id::NUMBER) {
                self.emit_is_boxed_arg(fallback, src.into(), source);
            }
            self.code.emit(|e| {
                e.and_imm(TMP1, source, !TAG_PTR_MASK)?;
                // Every boxed term has at least two words, so the load can precede the test.
                e.ldr_d_uoff(dst.reg, TMP1, 8)?;
                e.ldr_uoff(TMP1, TMP1, 0)?;
                e.cmp_imm(TMP1, HEADER_FLONUM, false)
            });
            self.code.b_cond(Cond::Eq, next);
        }

        self.code.bind(fallback);
        if source != ARG1 {
            self.code.emit(|e| e.mov_reg(ARG1, source));
        }
        self.fragment_call(self.ga(GlobalLabels::FconvShared));
        if dst.reg != D0 {
            self.code.emit(|e| e.mov_d(dst.reg, D0));
        }
        self.code.bind(next);
        self.flush_float_var(dst);
    }

    // Port of erts/emulator/beam/jit/arm/instr_float.cpp:55–69, OTP-29.1.1.
    fn emit_float_instr(
        &mut self,
        op: FloatOp,
        lhs: ArgFRegister,
        rhs: ArgFRegister,
        dst: ArgFRegister,
    ) {
        let lhs = self.load_float_source(lhs, D0);
        let rhs = self.load_float_source(rhs, D1);
        let dst = FloatVar::destination(dst, D2);
        self.code.emit(|e| match op {
            FloatOp::Add => e.fadd(D0, lhs, rhs),
            FloatOp::Sub => e.fsub(D0, lhs, rhs),
            FloatOp::Mul => e.fmul(D0, lhs, rhs),
            FloatOp::Div => e.fdiv(D0, lhs, rhs),
        });
        self.fragment_call(self.ga(GlobalLabels::CheckFloatError));
        self.code.emit(|e| e.mov_d(dst.reg, D0));
        self.flush_float_var(dst);
    }

    /// Emits floating-point addition.
    // Port of erts/emulator/beam/jit/arm/instr_float.cpp:198–202, OTP-29.1.1.
    pub fn emit_i_fadd(&mut self, lhs: ArgFRegister, rhs: ArgFRegister, dst: ArgFRegister) {
        self.emit_float_instr(FloatOp::Add, lhs, rhs, dst);
    }

    /// Emits floating-point subtraction.
    // Port of erts/emulator/beam/jit/arm/instr_float.cpp:204–208, OTP-29.1.1.
    pub fn emit_i_fsub(&mut self, lhs: ArgFRegister, rhs: ArgFRegister, dst: ArgFRegister) {
        self.emit_float_instr(FloatOp::Sub, lhs, rhs, dst);
    }

    /// Emits floating-point multiplication.
    // Port of erts/emulator/beam/jit/arm/instr_float.cpp:210–214, OTP-29.1.1.
    pub fn emit_i_fmul(&mut self, lhs: ArgFRegister, rhs: ArgFRegister, dst: ArgFRegister) {
        self.emit_float_instr(FloatOp::Mul, lhs, rhs, dst);
    }

    /// Emits floating-point division.
    // Port of erts/emulator/beam/jit/arm/instr_float.cpp:216–220, OTP-29.1.1.
    pub fn emit_i_fdiv(&mut self, lhs: ArgFRegister, rhs: ArgFRegister, dst: ArgFRegister) {
        self.emit_float_instr(FloatOp::Div, lhs, rhs, dst);
    }

    /// Negates a finite float, which cannot produce an arithmetic error.
    // Port of erts/emulator/beam/jit/arm/instr_float.cpp:222–232, OTP-29.1.1.
    pub fn emit_i_fnegate(&mut self, src: ArgFRegister, dst: ArgFRegister) {
        let src = self.load_float_source(src, D0);
        let dst = FloatVar::destination(dst, D1);
        self.code.emit(|e| {
            e.fneg(D0, src)?;
            e.mov_d(dst.reg, D0)
        });
        self.flush_float_var(dst);
    }
}
