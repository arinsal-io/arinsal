//! Port of erts/emulator/beam/jit/arm/instr_arith.cpp, OTP-29.1.1.

use super::beam_asm::NUM_REGISTER_BACKED_XREGS;
use crate::beam_asm_global::GlobalLabels;
use crate::common::args::{ArgLabel, Type};
use crate::module::{ArgVal, BeamModuleAssembler};
use crate::rt::addr;
use crate::types::{BeamModuleAssemblerCommon, type_id};
use arinsal_a64::buf::Label;
use arinsal_a64::enc::{Cond, Gpr, Shift, Shifted, is_logical_immediate};

// erts publishes only `Update::eReductions` around the arithmetic runtime (erl_arith.c uses
// `HeapFragOnlyAlloc`); see `raise_frag::ARITH_UPDATE` for why HTOP and E are published too.
const ARITH_UPDATE: crate::Update = crate::Update::HEAP_ALLOC.union(crate::Update::REDUCTIONS);

const ARG1: Gpr = Gpr::x(0);
const ARG2: Gpr = Gpr::x(1);
const ARG3: Gpr = Gpr::x(2);
const ARG4: Gpr = Gpr::x(3);
const TMP1: Gpr = Gpr::x(8);
const TMP: Gpr = Gpr::x(9);

const M_TMP2: Gpr = Gpr::x(9);
/// `_TAG_IMMED1_MASK` and `_TAG_IMMED1_SMALL` (erts/emulator/beam/erl_term.h).
const TAG_IMMED1_MASK: u64 = 0xf;
const TAG_IMMED1_SMALL: u16 = 0xf;
const TAG_IMMED1_SMALL_U64: u64 = 0xf;
const M_TMP3: Gpr = Gpr::x(10);
const M_TMP4: Gpr = Gpr::x(11);

/// Base and byte offset of an operand that lives in memory (not a cached X register).
fn mem_operand(arg: ArgVal) -> Option<(Gpr, i64)> {
    match arg.untyped() {
        ArgVal {
            ty: Type::XReg,
            val: index,
        } if (NUM_REGISTER_BACKED_XREGS..1024).contains(&(index as u32)) => Some((
            Gpr::x(19),
            i64::from(crate::arm::beam_asm::x_ref(index as u32)),
        )),
        ArgVal {
            ty: Type::YReg,
            val: index,
        } => (index as u32)
            .checked_mul(8)
            .map(|offset| (Gpr::x(20), i64::from(offset))),
        _ => None,
    }
}

/// Untagged small factor and its shift (`ctz`) when it is a positive power of two.
fn small_factor(src: ArgVal) -> (i64, i32) {
    if !src.is_small() {
        return (0, -1);
    }
    let factor = src.get_signed();
    if factor > 0 && factor.count_ones() == 1 {
        (factor, factor.trailing_zeros() as i32)
    } else {
        (factor, -1)
    }
}

impl BeamModuleAssembler {
    /// Emits `i_plus`.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:145-244 (emit_i_plus), OTP-29.1.1.
    pub fn emit_i_plus(
        &mut self,
        fail: ArgVal,
        _live: ArgVal,
        lhs: ArgVal,
        rhs: ArgVal,
        dst: ArgVal,
    ) {
        let fail = fail.val as u32;
        self.emit_add_sub(true, lhs, rhs, dst, fail)
    }

    /// Emits `i_minus`.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:334-456 (emit_i_minus), OTP-29.1.1.
    pub fn emit_i_minus(
        &mut self,
        fail: ArgVal,
        _live: ArgVal,
        lhs: ArgVal,
        rhs: ArgVal,
        dst: ArgVal,
    ) {
        let fail = fail.val as u32;
        self.emit_add_sub(false, lhs, rhs, dst, fail)
    }

    /// Emits `i_mul_add`: `Dst = Src1 * Src2 + Src4`, with `Src3` used for the sum type check.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:542-731 (emit_i_mul_add), OTP-29.1.1.
    pub fn emit_i_mul_add(
        &mut self,
        fail: ArgVal,
        src1: ArgVal,
        src2: ArgVal,
        src3: ArgVal,
        src4: ArgVal,
        dst: ArgVal,
    ) {
        let fail = fail.val as u32;
        self.emit_mul_add(src1, src2, src3, src4, dst, fail)
    }

    /// Emits `i_int_div`.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:1043-1076 (emit_i_int_div), OTP-29.1.1.
    pub fn emit_i_int_div(
        &mut self,
        fail: ArgVal,
        _live: ArgVal,
        lhs: ArgVal,
        rhs: ArgVal,
        quotient: ArgVal,
    ) {
        let fail = fail.val as u32;
        self.emit_div_rem(
            lhs,
            rhs,
            quotient,
            ArgVal::xreg(0),
            fail,
            true,
            false,
            &crate::bif::ERLANG_DIV_MFA,
        )
    }

    /// Emits fused `i_div_rem`: quotient and remainder from one division.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:1055-1065 (emit_i_div_rem), OTP-29.1.1.
    pub fn emit_i_div_rem(
        &mut self,
        fail: ArgVal,
        _live: ArgVal,
        lhs: ArgVal,
        rhs: ArgVal,
        quotient: ArgVal,
        remainder: ArgVal,
    ) {
        let fail = fail.val as u32;
        let need_div = quotient != remainder;
        self.emit_div_rem(
            lhs,
            rhs,
            quotient,
            remainder,
            fail,
            need_div,
            true,
            &crate::bif::ERLANG_DIV_MFA,
        )
    }

    /// Emits fused `i_rem_div`: quotient and remainder from one division.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:1043-1053 (emit_i_rem_div), OTP-29.1.1.
    pub fn emit_i_rem_div(
        &mut self,
        fail: ArgVal,
        _live: ArgVal,
        lhs: ArgVal,
        rhs: ArgVal,
        remainder: ArgVal,
        quotient: ArgVal,
    ) {
        let fail = fail.val as u32;
        let need_rem = quotient != remainder;
        self.emit_div_rem(
            lhs,
            rhs,
            quotient,
            remainder,
            fail,
            true,
            need_rem,
            &crate::bif::ERLANG_REM_MFA,
        )
    }

    /// Emits `i_m_div` (`/`): always a runtime call, like erts.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:1089-1125 (emit_i_m_div), OTP-29.1.1.
    pub fn emit_i_m_div(
        &mut self,
        fail: ArgVal,
        _live: ArgVal,
        lhs: ArgVal,
        rhs: ArgVal,
        dst: ArgVal,
    ) {
        let fail = fail.val as u32;
        let next = self.code.new_label();
        let (left, right) = self.load_sources(lhs, rhs);
        let update = crate::Update::HEAP_ALLOC;
        self.emit_runtime_hook(
            addr(crate::rt::erts_mixed_div as *const ()),
            &[left, right],
            6,
            update,
        );
        if let Some(fail) = self.arith_fail_label(fail) {
            let fail = self.resolve_beam_label(ArgLabel::new(fail));
            self.code.cbz(ARG1, fail);
        } else {
            self.code.cbnz(ARG1, next);
            // mov_arg(XREG0, LHS); mov_arg(XREG1, RHS), through scratch registers so that
            // an operand already in X0 or X1 is read before either is written.
            self.load_operand(lhs, TMP1);
            self.load_operand(rhs, TMP);
            self.code.emit(|e| {
                e.mov_reg(Gpr::x(25), TMP1)?;
                e.mov_reg(Gpr::x(26), TMP)
            });
            self.branch_error_with_mfa(std::ptr::from_ref(&crate::bif::ERLANG_DIV_2_MFA) as usize);
        }
        self.code.bind(next);
        self.store_result(dst, ARG1)
    }

    /// Emits `i_rem`.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:1043-1088 (emit_i_rem), OTP-29.1.1.
    pub fn emit_i_rem(
        &mut self,
        fail: ArgVal,
        _live: ArgVal,
        lhs: ArgVal,
        rhs: ArgVal,
        remainder: ArgVal,
    ) {
        let fail = fail.val as u32;
        self.emit_div_rem(
            lhs,
            rhs,
            ArgVal::xreg(0),
            remainder,
            fail,
            false,
            true,
            &crate::bif::ERLANG_REM_MFA,
        )
    }

    /// Emits `i_band`.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:1172-1249 (emit_i_band), OTP-29.1.1.
    pub fn emit_i_band(
        &mut self,
        fail: ArgVal,
        _live: ArgVal,
        lhs: ArgVal,
        rhs: ArgVal,
        dst: ArgVal,
    ) {
        let fail = fail.val as u32;
        self.emit_band(lhs, rhs, dst, fail)
    }

    /// Emits `i_bor`.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:1268-1323 (emit_i_bor), OTP-29.1.1.
    pub fn emit_i_bor(
        &mut self,
        fail: ArgVal,
        _live: ArgVal,
        lhs: ArgVal,
        rhs: ArgVal,
        dst: ArgVal,
    ) {
        let fail = fail.val as u32;
        self.emit_bor(lhs, rhs, dst, fail)
    }

    /// Emits `i_bxor`.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:1343-1388 (emit_i_bxor), OTP-29.1.1.
    pub fn emit_i_bxor(
        &mut self,
        fail: ArgVal,
        _live: ArgVal,
        lhs: ArgVal,
        rhs: ArgVal,
        dst: ArgVal,
    ) {
        let fail = fail.val as u32;
        self.emit_bxor(lhs, rhs, dst, fail)
    }

    /// Emits `i_bsl`.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:1628-1771 (emit_i_bsl), OTP-29.1.1.
    pub fn emit_i_bsl(
        &mut self,
        fail: ArgVal,
        _live: ArgVal,
        lhs: ArgVal,
        rhs: ArgVal,
        dst: ArgVal,
    ) {
        let fail = fail.val as u32;
        self.emit_bsl(lhs, rhs, dst, fail)
    }

    /// Emits `i_bsr`.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:1507-1608 (emit_i_bsr), OTP-29.1.1.
    pub fn emit_i_bsr(
        &mut self,
        fail: ArgVal,
        _live: ArgVal,
        lhs: ArgVal,
        rhs: ArgVal,
        dst: ArgVal,
    ) {
        let fail = fail.val as u32;
        self.emit_bsr(lhs, rhs, dst, fail)
    }

    /// Emits `i_bnot`: the small result and the runtime result meet in `ARG1`, which is stored
    /// once after the join.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:1456-1490 (emit_i_bnot), OTP-29.1.1.
    pub fn emit_i_bnot(&mut self, fail: ArgVal, live: ArgVal, src: ArgVal, dst: ArgVal) {
        let live = live.val as usize;
        let next = self.code.new_label();
        let src_reg = self.source_reg_into(src, TMP);
        let dst_var = self.pair_destination(dst, ARG1);
        // Invert everything except the tag so the small result needs no retagging.
        self.code
            .emit(|e| e.eor_imm(ARG1, src_reg, !TAG_IMMED1_MASK));
        if self.always_one_of(src, type_id::NUMBER) {
            self.emit_is_boxed_arg(next, src, ARG1);
        } else {
            self.code.emit(|e| {
                e.and_imm(TMP1, src_reg, TAG_IMMED1_MASK)?;
                e.cmp_imm(TMP1, TAG_IMMED1_SMALL, false)
            });
            self.code.b_cond(Cond::Eq, next);
        }
        let fail = self.arith_fail_label(fail.val as u32);
        let fragment = if fail.is_some() {
            self.ga(GlobalLabels::BnotGuardShared)
        } else {
            self.ga(GlobalLabels::BnotBodyShared)
        };
        crate::emit_enter_runtime(&mut self.code, live, ARITH_UPDATE);
        self.fragment_call(fragment);
        crate::emit_leave_runtime(&mut self.code, live, ARITH_UPDATE);
        if let Some(fail) = fail {
            let fail = self.resolve_beam_label(ArgLabel::new(fail));
            self.code.cbz(ARG1, fail);
        }
        self.code.bind(next);
        self.mov_if_needed(dst_var.reg, ARG1);
        self.flush_var(dst_var);
    }

    /// Emits `i_unary_minus`: the small result and the runtime result meet in `ARG1`, which is
    /// stored once after the join.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:246-292 (emit_i_unary_minus), OTP-29.1.1.
    pub fn emit_i_unary_minus(&mut self, fail: ArgVal, live: ArgVal, src: ArgVal, dst: ArgVal) {
        let live = live.val as usize;
        let src_reg = self.source_reg_into(src, ARG2);
        let zero = ArgVal::immed(TAG_IMMED1_SMALL_U64);
        let is_small_result = self.is_diff_small_if_args_are_small(zero, src);
        self.code.emit(|e| {
            e.mov_const(TMP1, TAG_IMMED1_SMALL_U64)?;
            e.and_imm(M_TMP2, src_reg, !TAG_IMMED1_MASK)
        });
        if self.always_small(src) && is_small_result {
            let dst_var = self.pair_destination(dst, ARG1);
            self.code
                .emit(|e| e.sub_reg(dst_var.reg, TMP1, M_TMP2, Shift::Lsl, 0));
            self.flush_var(dst_var);
            return;
        }
        let next = self.code.new_label();
        // Test for not overflow AND small operands. As in erts, the ccmp tests the untagged
        // operand (TMP2), which never equals the small tag, so this always takes the runtime path.
        self.code.emit(|e| {
            e.subs_reg(ARG1, TMP1, M_TMP2, Shift::Lsl, 0)?;
            e.ccmp_imm(M_TMP2, TAG_IMMED1_SMALL as u8, 0, Cond::Vc)
        });
        self.code.b_cond(Cond::Eq, next);
        self.mov_if_needed(ARG2, src_reg);
        if let Some(fail) = self.arith_fail_label(fail.val as u32) {
            self.emit_runtime_hook(
                addr(crate::rt::erts_unary_minus as *const ()),
                &[ARG2],
                live,
                ARITH_UPDATE,
            );
            let fail = self.resolve_beam_label(ArgLabel::new(fail));
            self.code.cbz(ARG1, fail);
        } else {
            let body = self.ga(GlobalLabels::UnaryMinusBodyShared);
            crate::emit_enter_runtime(&mut self.code, live, ARITH_UPDATE);
            self.fragment_call(body);
            crate::emit_leave_runtime(&mut self.code, live, ARITH_UPDATE);
        }
        self.code.bind(next);
        self.mov_reg_to_arg(dst, ARG1);
    }

    /// `load_sources(LHS, ARG2, RHS, ARG3)`, pairing adjacent memory operands with `ldp`.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1586-1606, OTP-29.1.1.
    fn load_sources(&mut self, lhs: ArgVal, rhs: ArgVal) -> (Gpr, Gpr) {
        self.load_pair(lhs, ARG2, rhs, ARG3)
    }

    /// Loads two operands, using `ldp` when they occupy adjacent X-array or Y slots.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1586-1606 (load_sources) and
    // :1862-1895 (safe_ldp), OTP-29.1.1.
    fn load_pair(&mut self, src1: ArgVal, tmp1: Gpr, src2: ArgVal, tmp2: Gpr) -> (Gpr, Gpr) {
        if tmp1 != tmp2
            && let (Some((base1, off1)), Some((base2, off2))) =
                (mem_operand(src1), mem_operand(src2))
            && base1 == base2
        {
            if off1 + 8 == off2 {
                self.safe_ldp(tmp1, tmp2, base1, off1 as u32);
                return (tmp1, tmp2);
            }
            if off2 + 8 == off1 {
                self.safe_ldp(tmp2, tmp1, base2, off2 as u32);
                return (tmp1, tmp2);
            }
        }
        let left = self.source_reg_into(src1, tmp1);
        let right = self.source_reg_into(src2, tmp2);
        (left, right)
    }

    /// `emit_is_boxed(next, reg)`: branches when bit 0 is set, i.e. the value is not boxed.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:631-636, OTP-29.1.1.
    fn branch_if_bit0(&mut self, reg: Gpr, label: Label) {
        self.code.tbnz(reg, 0, label);
    }

    /// `emit_are_both_small`: jumps to `next` when both operands are small integers.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:62-112, OTP-29.1.1
    fn emit_are_both_small(
        &mut self,
        lhs: ArgVal,
        lhs_reg: Gpr,
        rhs: ArgVal,
        rhs_reg: Gpr,
        next: Label,
    ) {
        let int_or_boxed = type_id::INTEGER | type_id::ALWAYS_BOXED;
        if rhs.is_literal() {
            // One operand is never small.
        } else if self.always_small(rhs) && self.always_one_of(lhs, int_or_boxed) {
            self.branch_if_bit0(lhs_reg, next);
        } else if self.always_small(lhs) && self.always_one_of(rhs, int_or_boxed) {
            self.branch_if_bit0(rhs_reg, next);
        } else if self.always_one_of(lhs, int_or_boxed) && self.always_one_of(rhs, int_or_boxed) {
            self.code.emit(|e| {
                e.and_reg(
                    TMP1,
                    lhs_reg,
                    Shifted {
                        reg: rhs_reg,
                        shift: Shift::Lsl,
                        amount: 0,
                    },
                )
            });
            self.branch_if_bit0(TMP1, next);
        } else {
            self.emit_tag_of_both(lhs, lhs_reg, rhs, rhs_reg);
            self.code.emit(|e| e.cmp_imm(TMP1, 15, false));
            self.code.b_cond(Cond::Eq, next);
        }
    }

    /// TMP1 = the tag bits that are all ones only when both operands are small.
    fn emit_tag_of_both(&mut self, lhs: ArgVal, lhs_reg: Gpr, rhs: ArgVal, rhs_reg: Gpr) {
        let (rhs_small, lhs_small) = (self.always_small(rhs), self.always_small(lhs));
        self.code.emit(|e| {
            if rhs_small {
                e.and_imm(TMP1, lhs_reg, 15)
            } else if lhs_small {
                e.and_imm(TMP1, rhs_reg, 15)
            } else {
                e.and_reg(
                    TMP1,
                    lhs_reg,
                    Shifted {
                        reg: rhs_reg,
                        shift: Shift::Lsl,
                        amount: 0,
                    },
                )?;
                e.and_imm(TMP1, TMP1, 15)
            }
        });
    }

    /// `emit_add_sub_types`: jumps to `next` when the flags say no overflow and both are small.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:31-60, OTP-29.1.1
    fn emit_add_sub_types(
        &mut self,
        is_small_result: bool,
        lhs: ArgVal,
        lhs_reg: Gpr,
        rhs: ArgVal,
        rhs_reg: Gpr,
        next: Label,
    ) {
        if is_small_result {
            self.emit_are_both_small(lhs, lhs_reg, rhs, rhs_reg, next)
        } else if rhs.is_literal() {
            // Skipping test for small.
        } else {
            self.emit_tag_of_both(lhs, lhs_reg, rhs, rhs_reg);
            self.code.emit(|e| e.ccmp_imm(TMP1, 15, 0, Cond::Vc));
            self.code.b_cond(Cond::Eq, next);
        }
    }

    /// `Fail.get() != 0`: the label a guard instruction branches to instead of raising.
    fn arith_fail_label(&self, fail: u32) -> Option<u32> {
        (fail != 0).then_some(fail)
    }

    /// An installed global fragment address, or an error when the VM installed none.
    /// The slow path of a binary arithmetic instruction: with a failure label the runtime
    /// function is called inline and THE_NON_VALUE branches to the label; otherwise the body
    /// fragment raises from the instruction's BIF. The result is in ARG1.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:185-208 (emit_i_plus), the same tail
    // in emit_i_minus, emit_i_band, emit_i_bor, emit_i_bxor, emit_i_bsr and emit_i_bsl,
    // OTP-29.1.1.
    fn emit_binary_fallback(
        &mut self,
        lhs: Gpr,
        rhs: Gpr,
        fail: u32,
        function: usize,
        body: usize,
    ) {
        if let Some(fail) = self.arith_fail_label(fail) {
            self.emit_runtime_hook(function, &[lhs, rhs], 6, ARITH_UPDATE);
            let fail = self.resolve_beam_label(ArgLabel::new(fail));
            self.code.cbz(ARG1, fail);
        } else {
            crate::emit_enter_runtime(&mut self.code, 6, ARITH_UPDATE);
            self.mov_if_needed(ARG2, lhs);
            self.mov_if_needed(ARG3, rhs);
            self.fragment_call(body);
            crate::emit_leave_runtime(&mut self.code, 6, ARITH_UPDATE);
        }
    }

    /// `i_plus` / `i_minus`.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:145-213 (emit_i_plus) and
    // :334-401 (emit_i_minus), OTP-29.1.1
    fn emit_add_sub(&mut self, add: bool, lhs: ArgVal, rhs: ArgVal, dst: ArgVal, fail: u32) {
        let (l, r) = (lhs, rhs);
        let rhs_is_arm_literal = r.is_small() && r.val <= 4095;
        let is_small_result = if add {
            self.is_sum_small_if_args_are_small(l, r)
        } else {
            self.is_diff_small_if_args_are_small(l, r)
        };

        if self.always_small(l) && self.always_small(r) && is_small_result {
            let d = self.init_destination(dst, ARG1);
            if rhs_is_arm_literal {
                let left = self.source_reg_into(l, ARG2);
                let cleared_tag = (r.val & !15) as u16;
                self.code.emit(|e| {
                    if add {
                        e.add_imm(d, left, cleared_tag, false)
                    } else {
                        e.sub_imm(d, left, cleared_tag, false)
                    }
                });
            } else {
                let (left, right) = self.load_sources(l, r);
                self.code.emit(|e| {
                    e.and_imm(TMP1, right, !15u64)?;
                    if add {
                        e.add_reg(d, left, TMP1, Shift::Lsl, 0)
                    } else {
                        e.sub_reg(d, left, TMP1, Shift::Lsl, 0)
                    }
                });
            }
            return self.store_result(dst, d);
        }

        let next = self.code.new_label();
        let (left, right) = self.load_sources(l, r);
        if r.is_literal() {
            // One operand is never small.
        } else if rhs_is_arm_literal {
            let cleared_tag = (r.val & !15) as u16;
            self.code.emit(|e| {
                if add {
                    e.adds_imm(ARG1, left, cleared_tag, false)
                } else {
                    e.subs_imm(ARG1, left, cleared_tag, false)
                }
            });
        } else {
            self.code.emit(|e| {
                e.and_imm(TMP1, right, !15u64)?;
                if add {
                    e.adds_reg(ARG1, left, TMP1, Shift::Lsl, 0)
                } else {
                    e.subs_reg(ARG1, left, TMP1, Shift::Lsl, 0)
                }
            });
        }
        self.emit_add_sub_types(is_small_result, l, left, r, right, next);
        let (function, body) = if add {
            (
                addr(crate::rt::erts_mixed_plus as *const ()),
                self.ga(GlobalLabels::PlusBodyShared),
            )
        } else {
            (
                addr(crate::rt::erts_mixed_minus as *const ()),
                self.ga(GlobalLabels::MinusBodyShared),
            )
        };
        self.emit_binary_fallback(left, right, fail, function, body);
        self.code.bind(next);
        self.store_result(dst, ARG1)
    }

    /// `i_band`.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:1172-1249, OTP-29.1.1
    fn emit_band(&mut self, lhs: ArgVal, rhs: ArgVal, dst: ArgVal, fail: u32) {
        let (l, r) = (lhs, rhs);
        if self.always_small(l) && r.is_small() && is_logical_immediate(r.val, 64) {
            // TAG & TAG = TAG, so the result needs no tagging.
            let left = self.source_reg_into(l, ARG2);
            let d = self.init_destination(dst, ARG1);
            self.code.emit(|e| e.and_imm(d, left, r.val));
            return self.store_result(dst, d);
        }
        let (left, right) = self.load_sources(l, r);
        let d = self.init_destination(dst, ARG1);
        if self.always_small(l) && self.always_small(r) {
            self.code.emit(|e| {
                e.and_reg(
                    d,
                    left,
                    Shifted {
                        reg: right,
                        shift: Shift::Lsl,
                        amount: 0,
                    },
                )
            });
            return self.store_result(dst, d);
        }
        let next = self.code.new_label();
        if !r.is_literal() {
            self.code.emit(|e| {
                e.and_reg(
                    ARG1,
                    left,
                    Shifted {
                        reg: right,
                        shift: Shift::Lsl,
                        amount: 0,
                    },
                )
            });
            let int_or_boxed = type_id::INTEGER | type_id::ALWAYS_BOXED;
            if self.always_one_of(l, int_or_boxed) && self.always_one_of(r, int_or_boxed) {
                self.branch_if_bit0(ARG1, next);
            } else {
                // All other term types have at least one zero in the low 4 bits, so the
                // result is small iff both operands are.
                self.code.emit(|e| {
                    e.and_imm(TMP1, ARG1, 15)?;
                    e.cmp_imm(TMP1, 15, false)
                });
                self.code.b_cond(Cond::Eq, next);
            }
        }
        self.emit_binary_fallback(
            left,
            right,
            fail,
            addr(crate::rt::erts_band as *const ()),
            self.ga(GlobalLabels::BandBodyShared),
        );
        self.code.bind(next);
        self.store_result_via(dst, d, ARG1)
    }

    /// `i_bor`.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:1268-1335, OTP-29.1.1
    fn emit_bor(&mut self, lhs: ArgVal, rhs: ArgVal, dst: ArgVal, fail: u32) {
        let (l, r) = (lhs, rhs);
        if self.always_small(l) && r.is_small() {
            let cleared = r.val & !15;
            if is_logical_immediate(cleared, 64) {
                let left = self.source_reg_into(l, ARG2);
                let d = self.init_destination(dst, ARG1);
                self.code.emit(|e| e.orr_imm(d, left, cleared));
                return self.store_result(dst, d);
            }
        }
        let (left, right) = self.load_sources(l, r);
        let d = self.init_destination(dst, ARG1);
        if self.always_small(l) && self.always_small(r) {
            // TAG | TAG = TAG, so the result needs no tagging.
            self.code.emit(|e| {
                e.orr_reg(
                    d,
                    left,
                    Shifted {
                        reg: right,
                        shift: Shift::Lsl,
                        amount: 0,
                    },
                )
            });
            return self.store_result(dst, d);
        }
        let next = self.code.new_label();
        self.code.emit(|e| {
            e.orr_reg(
                ARG1,
                left,
                Shifted {
                    reg: right,
                    shift: Shift::Lsl,
                    amount: 0,
                },
            )
        });
        self.emit_are_both_small(l, left, r, right, next);
        self.emit_binary_fallback(
            left,
            right,
            fail,
            addr(crate::rt::erts_bor as *const ()),
            self.ga(GlobalLabels::BorBodyShared),
        );
        self.code.bind(next);
        self.store_result_via(dst, d, ARG1)
    }

    /// `i_bxor`.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:1343-1399, OTP-29.1.1
    fn emit_bxor(&mut self, lhs: ArgVal, rhs: ArgVal, dst: ArgVal, fail: u32) {
        let (l, r) = (lhs, rhs);
        let (left, right) = self.load_sources(l, r);
        let d = self.init_destination(dst, ARG1);
        if self.always_small(l) && self.always_small(r) {
            // TAG ^ TAG = 0, so the tag is added again.
            self.code.emit(|e| {
                e.eor_reg(
                    d,
                    left,
                    Shifted {
                        reg: right,
                        shift: Shift::Lsl,
                        amount: 0,
                    },
                )?;
                e.orr_imm(d, d, 15)
            });
            return self.store_result(dst, d);
        }
        let next = self.code.new_label();
        self.code.emit(|e| {
            e.eor_reg(
                ARG1,
                left,
                Shifted {
                    reg: right,
                    shift: Shift::Lsl,
                    amount: 0,
                },
            )?;
            e.orr_imm(ARG1, ARG1, 15)
        });
        self.emit_are_both_small(l, left, r, right, next);
        self.emit_binary_fallback(
            left,
            right,
            fail,
            addr(crate::rt::erts_bxor as *const ()),
            self.ga(GlobalLabels::BxorBodyShared),
        );
        self.code.bind(next);
        self.store_result_via(dst, d, ARG1)
    }

    /// `i_bsr`.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:1507-1599, OTP-29.1.1
    fn emit_bsr(&mut self, lhs: ArgVal, rhs: ArgVal, dst: ArgVal, fail: u32) {
        let (l, r) = (lhs, rhs);
        let generic = self.code.new_label();
        let next = self.code.new_label();
        let left = self.source_reg_into(l, ARG2);
        let d = self.init_destination(dst, ARG1);
        let mut need_generic = true;

        if r.is_small() {
            let shift = r.get_signed();
            if shift >= 0 {
                if self.always_small(l) {
                    need_generic = false;
                    self.code.emit(|e| e.mov_const(TMP1, 15));
                } else if self.always_one_of(l, type_id::NUMBER) {
                    self.code.tbz(left, 0, generic);
                    self.code.emit(|e| e.mov_const(TMP1, 15));
                } else {
                    self.code.emit(|e| {
                        e.and_imm(TMP1, left, 15)?;
                        e.cmp_imm(TMP1, 15, false)
                    });
                    self.code.b_cond(Cond::Ne, generic);
                }
                // The mask need not be cleared after shifting: the small tag sets all the
                // low bits anyway.
                let shift = shift.min(63) as u8;
                self.code.emit(|e| {
                    e.orr_reg(
                        d,
                        TMP1,
                        Shifted {
                            reg: left,
                            shift: Shift::Asr,
                            amount: shift,
                        },
                    )
                });
                if need_generic {
                    self.code.b(next);
                }
            }
            // A negative constant shift takes the generic path.
        } else {
            let right = self.source_reg_into(r, ARG3);
            // Both operands must be small and the shift count non-negative.
            self.code.emit(|e| {
                e.ands_imm(TMP1, right, (1u64 << 63) | 15)?;
                e.and_reg(
                    TMP1,
                    left,
                    Shifted {
                        reg: TMP1,
                        shift: Shift::Lsl,
                        amount: 0,
                    },
                )?;
                e.ccmp_imm(TMP1, 15, 0, Cond::Pl)
            });
            self.code.b_cond(Cond::Ne, generic);
            self.code.emit(|e| {
                e.asr_imm(TMP1, right, 4)?;
                e.mov_const(TMP, 63)?;
                e.cmp_reg(TMP1, TMP, Shift::Lsl, 0)?;
                e.csel(TMP1, TMP1, TMP, Cond::Le)?;
                e.asr_reg(d, left, TMP1)?;
                e.orr_imm(d, d, 15)
            });
            self.code.b(next);
        }

        self.code.bind(generic);
        if need_generic {
            let right = self.source_reg_into(r, ARG3);
            self.emit_binary_fallback(
                left,
                right,
                fail,
                addr(crate::rt::erts_bsr as *const ()),
                self.ga(GlobalLabels::BsrBodyShared),
            );
            self.mov_if_needed(d, ARG1);
        }
        self.code.bind(next);
        self.store_result(dst, d)
    }

    /// `i_bsl`.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:1628-1771, OTP-29.1.1
    fn emit_bsl(&mut self, lhs: ArgVal, rhs: ArgVal, dst: ArgVal, fail: u32) {
        let (l, r) = (lhs, rhs);
        let d = self.init_destination(dst, ARG1);

        if self.is_bsl_small(l, r) {
            // Operands and result are always small.
            if r.is_small() {
                let left = self.source_reg_into(l, ARG2);
                let count = r.get_signed() as u8;
                self.code.emit(|e| {
                    e.and_imm(TMP1, left, !15u64)?;
                    e.lsl_imm(TMP1, TMP1, count)?;
                    e.orr_imm(d, TMP1, 15)
                });
            } else {
                let (left, right) = self.load_sources(l, r);
                self.code.emit(|e| {
                    e.and_imm(TMP1, left, !15u64)?;
                    e.lsr_imm(TMP, right, 4)?;
                    e.lsl_reg(TMP1, TMP1, TMP)?;
                    e.orr_imm(d, TMP1, 15)
                });
            }
            return self.store_result(dst, d);
        }

        let (left, right) = self.load_sources(l, r);
        let generic = self.code.new_label();
        let next = self.code.new_label();
        // Both constant (the compiler should have folded it), a boxed literal operand (never
        // small), an invalid constant, or a constant shift that is invalid or always produces
        // a bignum all take the generic path only.
        let inline_shift = !(l.is_immed() && r.is_immed()
            || l.is_literal()
            || r.is_literal()
            || l.is_immed() && !l.is_small()
            || r.is_immed() && (!r.is_small() || r.get_signed() < 0 || r.get_signed() >= 59));

        if inline_shift {
            // The shift limit is the number of leading sign bits not counting the sign bit.
            let limit_reg = Gpr::x(10);
            let limit_imm;
            if l.is_register() {
                // The topmost tag bit must equal the inverted sign bit so that the tag bits
                // are not counted.
                self.code.emit(|e| {
                    e.eor_reg(
                        TMP1,
                        left,
                        Shifted {
                            reg: left,
                            shift: Shift::Lsr,
                            amount: 60,
                        },
                    )?;
                    e.cls(limit_reg, TMP1)
                });
                limit_imm = None;
                if self.always_small(l) {
                    // The operand is always small.
                } else if self.always_one_of(l, type_id::NUMBER) {
                    self.code.tbz(TMP1, 0, generic);
                } else {
                    self.code.emit(|e| {
                        e.and_imm(TMP1, left, 15)?;
                        e.cmp_imm(TMP1, 15, false)
                    });
                    self.code.b_cond(Cond::Ne, generic);
                }
            } else {
                let mut value = self.constant_word(l).unwrap_or(0);
                if (value as i64) < 0 {
                    value ^= !15u64;
                }
                let zeroes = if value == 0 {
                    64
                } else {
                    value.leading_zeros()
                };
                limit_imm = Some((zeroes - 1) as u16);
            }

            let count_reg = Gpr::x(11);
            let mut count_imm = None;
            if r.is_register() {
                // Negate the tag bits and rotate them out so the comparison fails for
                // non-smalls.
                self.code.emit(|e| {
                    e.eor_imm(count_reg, right, 15)?;
                    e.ror_imm(count_reg, count_reg, 4)
                });
                // Fall back to the generic path for a negative or too large shift.
                match limit_imm {
                    Some(imm) => self.code.emit(|e| e.cmp_imm(count_reg, imm, false)),
                    None => self
                        .code
                        .emit(|e| e.cmp_reg(count_reg, limit_reg, Shift::Lsl, 0)),
                }
                self.code.b_cond(Cond::Hi, generic);
            } else {
                let count = r.get_signed() as u16;
                count_imm = Some(count as u8);
                self.code.emit(|e| e.cmp_imm(limit_reg, count, false));
                self.code.b_cond(Cond::Cc, generic);
            }

            self.code.emit(|e| {
                e.and_imm(TMP1, left, !15u64)?;
                match count_imm {
                    Some(count) => e.lsl_imm(TMP1, TMP1, count)?,
                    None => e.lsl_reg(TMP1, TMP1, count_reg)?,
                }
                e.orr_imm(d, TMP1, 15)
            });
            self.code.b(next);
        }

        self.code.bind(generic);
        self.emit_binary_fallback(
            left,
            right,
            fail,
            addr(crate::rt::erts_bsl as *const ()),
            self.ga(GlobalLabels::BslBodyShared),
        );
        self.mov_if_needed(d, ARG1);
        self.code.bind(next);
        self.store_result(dst, d)
    }

    /// `i_int_div`, `i_rem`, `i_div_rem` and `i_rem_div`.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:968-1087 (emit_div_rem and the four
    // callers), OTP-29.1.1.
    #[allow(clippy::too_many_arguments)]
    fn emit_div_rem(
        &mut self,
        lhs: ArgVal,
        rhs: ArgVal,
        quotient_dst: ArgVal,
        remainder_dst: ArgVal,
        fail: u32,
        need_div: bool,
        need_rem: bool,
        bif_mfa: &'static crate::bif::ErtsCodeMfa,
    ) {
        let (l, r) = (lhs, rhs);
        let mut divisor = if r.is_small() { r.get_signed() } else { 0 };
        if divisor == -1 {
            divisor = 0;
        }

        if self.always_small(l) && divisor != 0 {
            let left = self.source_reg_into(l, ARG3);
            let quotient = if need_div {
                self.init_destination(quotient_dst, ARG1)
            } else {
                ARG1
            };
            let remainder = if need_rem {
                self.init_destination(remainder_dst, ARG2)
            } else {
                ARG2
            };
            self.emit_div_rem_literal(
                divisor, l, left, quotient, remainder, None, need_div, need_rem,
            );
            if need_div {
                self.store_result(quotient_dst, quotient);
            }
            if need_rem {
                self.store_result(remainder_dst, remainder);
            }
            return;
        }

        let generic = self.code.new_label();
        let done = self.code.new_label();
        let (left, right) = self.load_sources(l, r);
        if divisor != 0 {
            self.emit_div_rem_literal(
                divisor,
                l,
                left,
                ARG1,
                ARG2,
                Some(generic),
                need_div,
                need_rem,
            );
            self.code.b(done);
        }
        self.code.bind(generic);
        self.emit_int_div_rem_shared(left, right, fail, bif_mfa);
        self.code.bind(done);
        if need_div {
            self.store_result(quotient_dst, ARG1);
        }
        if need_rem {
            self.store_result(remainder_dst, ARG2);
        }
    }

    /// The generic division: quotient in ARG1, remainder in ARG2.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:1022-1031 (emit_div_rem, generic
    // label), OTP-29.1.1.
    fn emit_int_div_rem_shared(
        &mut self,
        lhs: Gpr,
        rhs: Gpr,
        fail: u32,
        bif_mfa: &'static crate::bif::ErtsCodeMfa,
    ) {
        self.mov_if_needed(ARG2, lhs);
        self.mov_if_needed(ARG3, rhs);
        if let Some(fail) = self.arith_fail_label(fail) {
            let guard = self.ga(GlobalLabels::IntDivRemGuardShared);
            self.fragment_call(guard);
            let fail = self.resolve_beam_label(ArgLabel::new(fail));
            self.code.b_cond(Cond::Eq, fail);
        } else {
            let body = self.ga(GlobalLabels::IntDivRemBodyShared);
            self.code
                .emit(|e| e.mov_const(ARG4, std::ptr::from_ref(bif_mfa) as u64));
            self.fragment_call(body);
        }
    }

    /// Division or remainder by a constant; the dividend is checked unless `generic` is `None`.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:877-966 (emit_div_rem_literal),
    // OTP-29.1.1
    #[allow(clippy::too_many_arguments)]
    fn emit_div_rem_literal(
        &mut self,
        divisor: i64,
        dividend: ArgVal,
        dividend_reg: Gpr,
        quotient: Gpr,
        remainder: Gpr,
        generic: Option<Label>,
        need_div: bool,
        need_rem: bool,
    ) {
        let small_tag = Gpr::x(13);
        let small_dividend = generic.is_none();

        if let Some(generic) = generic {
            self.code.emit(|e| {
                e.and_imm(small_tag, dividend_reg, 15)?;
                e.cmp_imm(small_tag, 15, false)
            });
            self.code.b_cond(Cond::Ne, generic);
        }

        if divisor > 0 && (divisor & (divisor - 1)) == 0 {
            let mut original_dividend = dividend_reg;
            let shift = divisor.trailing_zeros() as u8;
            if need_div && need_rem && quotient == dividend_reg {
                original_dividend = Gpr::x(12);
                self.code
                    .emit(|e| e.mov_reg(original_dividend, dividend_reg));
            }
            if need_div && small_dividend {
                self.code.emit(|e| e.mov_const(small_tag, 15));
            }
            if self.get_clamped_range(dividend).0 >= 0 {
                // Positive dividend.
                if need_div {
                    self.code.emit(|e| {
                        e.orr_reg(
                            quotient,
                            small_tag,
                            Shifted {
                                reg: dividend_reg,
                                shift: Shift::Lsr,
                                amount: shift,
                            },
                        )
                    });
                }
                if need_rem {
                    let mask = (1u64 << (u32::from(shift) + 4)) - 1;
                    self.code
                        .emit(|e| e.and_imm(remainder, original_dividend, mask));
                }
            } else {
                // Negative dividend: bias by divisor - 1 before shifting.
                let biased = Gpr::x(10);
                if divisor == 2 {
                    self.code
                        .emit(|e| e.add_reg(biased, dividend_reg, dividend_reg, Shift::Lsr, 63));
                } else {
                    self.add_constant(TMP1, dividend_reg, ((divisor - 1) as u64) << 4);
                    self.code.emit(|e| {
                        e.cmp_imm(dividend_reg, 0, false)?;
                        e.csel(biased, TMP1, dividend_reg, Cond::Lt)
                    });
                }
                if need_div {
                    self.code.emit(|e| {
                        e.orr_reg(
                            quotient,
                            small_tag,
                            Shifted {
                                reg: biased,
                                shift: Shift::Asr,
                                amount: shift,
                            },
                        )
                    });
                }
                if need_rem {
                    let mask = u64::MAX << (u32::from(shift) + 4);
                    self.code.emit(|e| {
                        e.and_imm(TMP1, biased, mask)?;
                        e.sub_reg(remainder, original_dividend, TMP1, Shift::Lsl, 0)
                    });
                }
            }
        } else {
            self.code.emit(|e| {
                e.asr_imm(TMP1, dividend_reg, 4)?;
                e.mov_const(TMP, divisor as u64)?;
                e.sdiv(quotient, TMP1, TMP)?;
                if need_rem {
                    e.msub(remainder, quotient, TMP, TMP1)?;
                }
                if small_dividend {
                    e.mov_const(small_tag, 15)?;
                }
                if need_div {
                    e.orr_reg(
                        quotient,
                        small_tag,
                        Shifted {
                            reg: quotient,
                            shift: Shift::Lsl,
                            amount: 4,
                        },
                    )?;
                }
                if need_rem {
                    e.orr_reg(
                        remainder,
                        small_tag,
                        Shifted {
                            reg: remainder,
                            shift: Shift::Lsl,
                            amount: 4,
                        },
                    )?;
                }
                Ok(())
            });
        }
    }

    /// `add(to, src, val)`: an immediate add, through a scratch register when it does not encode.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp (BeamAssembler::add), OTP-29.1.1
    fn add_constant(&mut self, to: Gpr, src: Gpr, value: u64) {
        self.code.emit(|e| {
            if value <= 4095 {
                e.add_imm(to, src, value as u16, false)
            } else if value & 0xfff == 0 && value >> 12 <= 4095 {
                e.add_imm(to, src, (value >> 12) as u16, true)
            } else {
                let scratch = Gpr::x(11);
                e.mov_const(scratch, value)?;
                e.add_reg(to, src, scratch, Shift::Lsl, 0)
            }
        });
    }

    /// `mov_var(to, from)`.
    fn mov_if_needed(&mut self, to: Gpr, from: Gpr) {
        if to != from {
            self.code.emit(|e| e.mov_reg(to, from));
        }
    }

    /// `mov_var(dst, ARG1); flush_var(dst)` for a result computed in `from`.
    fn store_result_via(&mut self, dst: ArgVal, d: Gpr, from: Gpr) {
        self.mov_if_needed(d, from);
        self.store_result(dst, d)
    }

    /// `i_mul_add` / `i_times`: typed product, power-of-two shift, or `smulh` overflow check.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:542-731 (emit_i_mul_add), OTP-29.1.1.
    #[allow(clippy::too_many_arguments)]
    fn emit_mul_add(
        &mut self,
        src1: ArgVal,
        src2: ArgVal,
        src3: ArgVal,
        src4: ArgVal,
        dst: ArgVal,
        fail: u32,
    ) {
        let is_product_small = self.is_product_small_if_args_are_small(src1, src2);
        let is_sum_small = self.is_sum_small_if_args_are_small(src3, src4);
        let sometimes_small = !(src2.is_literal() || src4.is_literal());
        let is_increment_zero = src4.is_small() && src4.get_signed() == 0;
        let (factor, left_shift) = small_factor(src2);

        if self.always_small(src1)
            && src2.is_small()
            && self.always_small(src4)
            && is_product_small
            && is_sum_small
        {
            let destination = self.init_destination(dst, ARG1);
            let (left, increment) = self.load_pair(src1, ARG2, src4, ARG3);
            self.code.emit(|e| e.and_imm(TMP1, left, !15u64));
            if left_shift > 0 {
                self.code.emit(|e| {
                    e.add_reg(destination, increment, TMP1, Shift::Lsl, left_shift as u8)
                });
            } else {
                self.code.emit(|e| {
                    e.mov_const(M_TMP2, factor as u64)?;
                    e.madd(destination, TMP1, M_TMP2, increment, false)
                });
            }
            return self.store_result(dst, destination);
        }

        let small = self.code.new_label();
        let store_result = self.code.new_label();
        let (left, right) = self.load_pair(src1, ARG2, src2, ARG3);
        let increment = if is_increment_zero {
            Gpr::xzr()
        } else {
            self.source_reg_into(src4, ARG4)
        };
        let all_small =
            self.always_small(src1) && self.always_small(src2) && self.always_small(src4);
        if !all_small {
            if self.always_small(src4) {
                self.emit_are_both_small(src1, left, src2, right, small);
            } else if self.always_small(src2) {
                self.emit_are_both_small(src1, left, src4, increment, small);
            } else if sometimes_small {
                self.code.emit(|e| {
                    e.and_reg(
                        TMP1,
                        left,
                        Shifted {
                            reg: right,
                            shift: Shift::Lsl,
                            amount: 0,
                        },
                    )?;
                    e.and_reg(
                        TMP1,
                        TMP1,
                        Shifted {
                            reg: increment,
                            shift: Shift::Lsl,
                            amount: 0,
                        },
                    )
                });
                let int_or_boxed = type_id::INTEGER | type_id::ALWAYS_BOXED;
                if self.always_one_of(src1, int_or_boxed)
                    && self.always_one_of(src2, int_or_boxed)
                    && self.always_one_of(src4, int_or_boxed)
                {
                    self.branch_if_bit0(TMP1, small);
                } else {
                    self.code.emit(|e| {
                        e.and_imm(TMP1, TMP1, 15)?;
                        e.cmp_imm(TMP1, 15, false)
                    });
                    self.code.b_cond(Cond::Eq, small);
                }
            }
            self.mov_if_needed(ARG2, left);
            self.mov_if_needed(ARG3, right);
            if !is_increment_zero {
                self.mov_if_needed(ARG4, increment);
            }
            let fail = self.arith_fail_label(fail);
            let fragment = match (fail.is_some(), is_increment_zero) {
                (true, true) => self.ga(GlobalLabels::MulGuardShared),
                (true, false) => self.ga(GlobalLabels::MulAddGuardShared),
                (false, true) => self.ga(GlobalLabels::MulBodyShared),
                (false, false) => self.ga(GlobalLabels::MulAddBodyShared),
            };
            self.fragment_call(fragment);
            if let Some(fail) = fail {
                let fail = self.resolve_beam_label(ArgLabel::new(fail));
                self.code.cbz(ARG1, fail);
            }
            if sometimes_small {
                self.code.b(store_result);
            }
        }

        self.code.bind(small);
        if is_product_small && is_sum_small {
            self.code.emit(|e| e.and_imm(M_TMP3, left, !15u64));
            let increment_reg = if is_increment_zero {
                self.code.emit(|e| e.mov_const(TMP1, 0xf));
                TMP1
            } else {
                increment
            };
            if left_shift > 0 {
                self.code
                    .emit(|e| e.add_reg(ARG1, increment_reg, M_TMP3, Shift::Lsl, left_shift as u8));
            } else {
                self.code.emit(|e| {
                    e.asr_imm(M_TMP4, right, 4)?;
                    e.madd(ARG1, M_TMP3, M_TMP4, increment_reg, false)
                });
            }
        } else if sometimes_small {
            self.emit_mul_overflow_check(
                src4,
                left,
                right,
                increment,
                left_shift,
                is_increment_zero,
                store_result,
            );
        }

        self.code.bind(store_result);
        self.store_result(dst, ARG1)
    }

    /// Small multiply whose product may not fit, then `int128_to_big` on overflow.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:680-725, OTP-29.1.1.
    #[allow(clippy::too_many_arguments)]
    fn emit_mul_overflow_check(
        &mut self,
        src4: ArgVal,
        left: Gpr,
        right: Gpr,
        increment: Gpr,
        left_shift: i32,
        is_increment_zero: bool,
        store_result: Label,
    ) {
        let min_increment = self.get_clamped_range(src4).0;
        self.code.emit(|e| e.and_imm(M_TMP3, left, !15u64));
        if left_shift == 0 {
            self.code.emit(|e| {
                e.mov_reg(ARG1, M_TMP3)?;
                e.asr_imm(M_TMP2, M_TMP3, 63)
            });
        } else if left_shift > 0 {
            self.code.emit(|e| {
                e.lsl_imm(ARG1, M_TMP3, left_shift as u8)?;
                e.asr_imm(M_TMP2, M_TMP3, (64 - left_shift) as u8)
            });
        } else {
            self.code.emit(|e| {
                e.asr_imm(M_TMP4, right, 4)?;
                e.mul(ARG1, M_TMP3, M_TMP4)?;
                e.smulh(M_TMP2, M_TMP3, M_TMP4)
            });
        }
        if is_increment_zero {
            self.code.emit(|e| e.add_imm(ARG1, ARG1, 15, false));
        } else if min_increment > 0 {
            self.code.emit(|e| {
                e.adds_reg(ARG1, ARG1, increment, Shift::Lsl, 0)?;
                e.adc(M_TMP2, M_TMP2, Gpr::xzr())
            });
        } else {
            self.code.emit(|e| {
                e.asr_imm(M_TMP3, increment, 63)?;
                e.adds_reg(ARG1, ARG1, increment, Shift::Lsl, 0)?;
                e.adc(M_TMP2, M_TMP2, M_TMP3)
            });
        }
        // The high half equals the sign extension of the low half when the tagged
        // result fits in a small.
        self.code.emit(|e| {
            e.asr_imm(M_TMP3, ARG1, 63)?;
            e.cmp_reg(M_TMP2, M_TMP3, Shift::Lsl, 0)
        });
        self.code.b_cond(Cond::Eq, store_result);
        let int128_to_big = self.ga(GlobalLabels::Int128ToBigShared);
        self.fragment_call(int128_to_big)
    }

    fn store_result(&mut self, dst: ArgVal, src: Gpr) {
        self.store_operand(dst, src)
    }
}
