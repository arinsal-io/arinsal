//! Beyond erts: AArch64 small-integer arithmetic emitters for `tier2_core`, the arm side of
//! `x86/tier2_core/arith.rs`.
//!
//! Every operation works on tagged small integers only. An operand not proved small by its
//! `Tier2Fact` gets one tag test; a failed test, an overflow out of the small range, a zero
//! divisor or a shift count outside `0..=63` jumps to `exit` (the out-of-line stub of the
//! dominating re-execution point), where the baseline redoes the operation with bignums,
//! floats or the exception. Nothing is written to `dst` before the last check, so an exit
//! leaves every BEAM home exactly as it was before the operation.
//!
//! The operations are three-address on AArch64, so a constant either encodes as the
//! instruction's immediate or is built in `TMP2`, and memory operands are read through
//! `TMP1`/`TMP2`; the value registers an operation writes are `ARG1`..`ARG3` at most.
// Port of erts/emulator/beam/jit/arm/instr_arith.cpp (emit_are_both_small, emit_i_plus,
// emit_i_minus, emit_i_unary_minus, emit_i_mul_add, emit_div_rem, emit_i_band, emit_i_bor,
// emit_i_bxor, emit_i_bnot, emit_i_bsl, emit_i_bsr), OTP-29.1.1; the overflow exit follows V8
// `maglev-ir.cc` (Int32AddWithOverflow, CheckedSmiUntag: deopt on overflow).

use super::{
    ARG1, ARG2, ARG3, TAG_IMMED1_MASK, TAG_IMMED1_SIZE, TAG_IMMED1_SMALL, TAG_PRIMARY_BOXED,
    TAG_PRIMARY_MASK, Tier2Clobber, Tier2EmitStats, Tier2Fact, Tier2Home,
};
use super::{Tier2ArithBadarith, Tier2IntOp, Tier2IntUnaryOp, Tier2Loc, Tier2Operand};
use crate::arm::beam_asm::{C_P, TMP1, TMP2};
use crate::arm::beam_asm_global::GlobalLabels;
use crate::arm::bif::{
    ERLANG_BAND_MFA, ERLANG_BNOT_MFA, ERLANG_BOR_MFA, ERLANG_BSL_MFA, ERLANG_BSR_MFA,
    ERLANG_BXOR_MFA, ERLANG_DIV_MFA, ERLANG_MINUS_MFA, ERLANG_NEGATE_MFA, ERLANG_PLUS_MFA,
    ERLANG_REM_MFA, ERLANG_TIMES_MFA,
};
use crate::arm::module::BeamModuleAssembler;
use crate::common::process;
use crate::common::tier2::{tier2_known_small, tier2_shift_limit};
use crate::common::types::type_id;
use crate::exc::EXC_BADARITH;
use arinsal_a64::buf::Label;
use arinsal_a64::enc::{Cond, Gpr, Shift, Shifted, is_logical_immediate};
use arinsal_term::ErtsCodeMfa;

/// `HTOP`: the young heap top.
const HTOP: Gpr = Gpr::x(23);

/// `ARG4` (x3): the `ErtsCodeMfa` of the raising BIF for `raise_exception`.
const ARG4: Gpr = Gpr::x(3);

impl Tier2IntOp {
    /// The value registers [`BeamModuleAssembler::emit_tier2_int_arith`] writes for this
    /// operation: AArch64 has no fixed shift or divide registers, so every form builds its
    /// result in `ARG1` from operands in `ARG2`/`ARG3`.
    pub const fn clobber(self) -> Tier2Clobber {
        Tier2Clobber::SCRATCH
    }
}

/// The value registers [`BeamModuleAssembler::emit_tier2_int_arith`] writes for `op` on these
/// operands: `+`, `-`, `band`, `bor` and `bxor` read their operands in place (a memory home or
/// a constant through `TMP1`/`TMP2`) and build the result in its register or in `TMP1`
/// ([`Tier2Clobber::NONE`]).
pub fn tier2_int_arith_clobber(
    op: Tier2IntOp,
    lhs: Tier2Operand,
    rhs: Tier2Operand,
) -> Tier2Clobber {
    if three_address(op, lhs, rhs) {
        Tier2Clobber::NONE
    } else {
        op.clobber()
    }
}

/// Whether `op` on these operands takes [`BeamModuleAssembler::tier2_int_arith_3`].
fn three_address(op: Tier2IntOp, lhs: Tier2Operand, rhs: Tier2Operand) -> bool {
    let operand = |o: Tier2Operand| match o {
        Tier2Operand::Home(_) | Tier2Operand::Reg(_) => true,
        Tier2Operand::Immed(_) => small_const(o).is_some(),
        _ => false,
    };
    matches!(
        op,
        Tier2IntOp::Add | Tier2IntOp::Sub | Tier2IntOp::Band | Tier2IntOp::Bor | Tier2IntOp::Bxor
    ) && operand(lhs)
        && operand(rhs)
        && !(matches!(lhs, Tier2Operand::Immed(_)) && matches!(rhs, Tier2Operand::Immed(_)))
}

/// The value registers [`BeamModuleAssembler::emit_tier2_int_mul_add`] writes: the factors
/// in `ARG2`/`ARG3`, the addend and the result in `ARG1`.
pub const TIER2_MUL_ADD_CLOBBER: Tier2Clobber = Tier2Clobber::SCRATCH;

/// Tagged word of a small integer.
#[inline]
const fn tagged(v: i64) -> i64 {
    (v << TAG_IMMED1_SIZE) | TAG_IMMED1_SMALL as i64
}

/// The small integer held by an immediate operand, if it is one.
#[inline]
fn small_const(op: Tier2Operand) -> Option<i64> {
    match op {
        Tier2Operand::Immed(w) if w & TAG_IMMED1_MASK == TAG_IMMED1_SMALL => {
            Some((w as i64) >> TAG_IMMED1_SIZE)
        }
        _ => None,
    }
}

/// Whether `fact` proves the integer is never zero (the divisor check can go).
#[inline]
fn never_zero(fact: Tier2Fact) -> bool {
    matches!((fact.min, fact.max), (Some(lo), _) if lo > 0)
        || matches!((fact.min, fact.max), (_, Some(hi)) if hi < 0)
}

/// Whether `fact` proves a shift count in `0..=limit`.
#[inline]
fn count_within(fact: Tier2Fact, limit: i64) -> bool {
    fact.always_small()
        && matches!((fact.min, fact.max), (Some(lo), Some(hi)) if lo >= 0 && hi <= limit)
}

/// The `add`/`sub` immediate that adds `value`: `(imm12, lsl #12, subtract)`.
// Port of erts/emulator/beam/jit/arm/beam_asm.hpp:722-758 (add, sub: 12-bit immediates,
// optionally shifted by 12), OTP-29.1.1.
fn add_sub_immediate(value: i64) -> Option<(u16, bool, bool)> {
    let (magnitude, subtract) = (value.unsigned_abs(), value < 0);
    if magnitude < 4096 {
        Some((magnitude as u16, false, subtract))
    } else if magnitude.is_multiple_of(4096) && magnitude >> 12 < 4096 {
        Some(((magnitude >> 12) as u16, true, subtract))
    } else {
        None
    }
}

/// `x & y`, `x | y` or `x ^ y` of two registers.
fn logic_reg(
    e: &mut arinsal_a64::enc::Emitter,
    op: Tier2IntOp,
    rd: Gpr,
    rn: Gpr,
    rm: Gpr,
) -> Result<(), arinsal_a64::enc::EncodeError> {
    let rm = Shifted {
        reg: rm,
        shift: Shift::Lsl,
        amount: 0,
    };
    match op {
        Tier2IntOp::Band => e.and_reg(rd, rn, rm),
        Tier2IntOp::Bor => e.orr_reg(rd, rn, rm),
        Tier2IntOp::Bxor => e.eor_reg(rd, rn, rm),
        _ => unreachable!("{op:?} is no logical operation"),
    }
}

/// The right operand of `+`, `-`, `band`, `bor` or `bxor` once read: a register holding the
/// tagged word, or a small constant.
#[derive(Clone, Copy)]
enum Right {
    Reg(Gpr),
    Small(i64),
}

impl BeamModuleAssembler {
    /// Emits the small tag test of the operands in `regs` that `facts` do not prove small,
    /// jumping to `exit` when one is not a small integer. Returns the number of operands
    /// tested; an operand proved small costs nothing (counted in `stats`). Writes only
    /// `TMP1`.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:62-112 (emit_are_both_small),
    // OTP-29.1.1.
    pub(super) fn tier2_small_test(
        &mut self,
        regs: &[(Gpr, Tier2Fact)],
        exit: Label,
        stats: &mut Tier2EmitStats,
    ) -> usize {
        let mut test = [(ARG1, Tier2Fact::ANY); 3];
        let mut n = 0;
        for &(r, f) in regs {
            if f.always_small() {
                stats.subchecks_omitted += 1;
            } else {
                test[n] = (r, f);
                n += 1;
            }
        }
        let test = &test[..n];
        if test.is_empty() {
            return 0;
        }
        // A number is either small (primary tag 0b11) or boxed (0b10): bit 0 decides.
        let numbers = test.iter().all(|(_, f)| f.always_one_of(type_id::NUMBER));
        if let [(r, _)] = test {
            if numbers {
                self.code.tbz(*r, 0, exit);
            } else {
                let r = *r;
                self.code.emit(|e| {
                    e.and_imm(TMP1, r, TAG_IMMED1_MASK)?;
                    e.cmp_imm(TMP1, TAG_IMMED1_SMALL as u16, false)
                });
                self.code.b_cond(Cond::Ne, exit);
            }
            return 1;
        }
        let (first, second) = (test[0].0, test[1].0);
        self.code.emit(|e| {
            e.and_reg(
                TMP1,
                first,
                Shifted {
                    reg: second,
                    shift: Shift::Lsl,
                    amount: 0,
                },
            )
        });
        for &(r, _) in &test[2..] {
            self.code.emit(|e| {
                e.and_reg(
                    TMP1,
                    TMP1,
                    Shifted {
                        reg: r,
                        shift: Shift::Lsl,
                        amount: 0,
                    },
                )
            });
        }
        if numbers {
            self.code.tbz(TMP1, 0, exit);
        } else {
            self.code.emit(|e| {
                e.and_imm(TMP1, TMP1, TAG_IMMED1_MASK)?;
                e.cmp_imm(TMP1, TAG_IMMED1_SMALL as u16, false)
            });
            self.code.b_cond(Cond::Ne, exit);
        }
        n
    }

    /// `rd := rn ± imm` (`add` when `add`), setting the flags when `flags`; an immediate no
    /// `add`/`sub` encodes is built in `TMP2`.
    fn tier2_arith_add_sub_const(&mut self, add: bool, rd: Gpr, rn: Gpr, imm: i64, flags: bool) {
        let addend = if add { Some(imm) } else { imm.checked_neg() };
        if let Some((imm12, shift12, subtract)) = addend.and_then(add_sub_immediate) {
            self.code.emit(|e| match (subtract, flags) {
                (false, false) => e.add_imm(rd, rn, imm12, shift12),
                (false, true) => e.adds_imm(rd, rn, imm12, shift12),
                (true, false) => e.sub_imm(rd, rn, imm12, shift12),
                (true, true) => e.subs_imm(rd, rn, imm12, shift12),
            });
            return;
        }
        self.code.emit(|e| {
            e.mov_const(TMP2, imm as u64)?;
            match (add, flags) {
                (true, false) => e.add_reg(rd, rn, TMP2, Shift::Lsl, 0),
                (true, true) => e.adds_reg(rd, rn, TMP2, Shift::Lsl, 0),
                (false, false) => e.sub_reg(rd, rn, TMP2, Shift::Lsl, 0),
                (false, true) => e.subs_reg(rd, rn, TMP2, Shift::Lsl, 0),
            }
        });
    }

    /// `rd := rn ± rm` (`add` when `add`), setting the flags when `flags`.
    fn tier2_arith_add_sub_reg(&mut self, add: bool, rd: Gpr, rn: Gpr, rm: Gpr, flags: bool) {
        self.code.emit(|e| match (add, flags) {
            (true, false) => e.add_reg(rd, rn, rm, Shift::Lsl, 0),
            (true, true) => e.adds_reg(rd, rn, rm, Shift::Lsl, 0),
            (false, false) => e.sub_reg(rd, rn, rm, Shift::Lsl, 0),
            (false, true) => e.subs_reg(rd, rn, rm, Shift::Lsl, 0),
        });
    }

    /// `acc := l <op> right` for `+`, `-`, `band`, `bor`, `bxor` on tagged smalls whose tags
    /// are tested, with the overflow of `+` and `-` jumping to `exit` unless `result_small`.
    /// `+` and `-` add or subtract the right operand with its tag cleared, so the left
    /// operand's tag stays (erts `emit_i_plus`); `bxor` of two words clears the tag and sets
    /// it again. Writes `acc` and `TMP2` only; `acc` may be `l`.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:145-213 (emit_i_plus), :334-401
    // (emit_i_minus), :1172-1249 (emit_i_band), :1251-1302 (emit_i_bor), :1304-1351
    // (emit_i_bxor), OTP-29.1.1.
    #[allow(clippy::too_many_arguments)]
    fn tier2_arith_compute(
        &mut self,
        op: Tier2IntOp,
        acc: Gpr,
        l: Gpr,
        right: Right,
        result_small: bool,
        exit: Label,
        stats: &mut Tier2EmitStats,
    ) {
        let add = op == Tier2IntOp::Add;
        match (op, right) {
            (Tier2IntOp::Add | Tier2IntOp::Sub, Right::Small(c)) => {
                self.tier2_arith_add_sub_const(add, acc, l, c << TAG_IMMED1_SIZE, !result_small);
            }
            (Tier2IntOp::Add | Tier2IntOp::Sub, Right::Reg(r)) => {
                self.code.emit(|e| e.and_imm(TMP2, r, !TAG_IMMED1_MASK));
                self.tier2_arith_add_sub_reg(add, acc, l, TMP2, !result_small);
            }
            (Tier2IntOp::Band | Tier2IntOp::Bor | Tier2IntOp::Bxor, Right::Small(c)) => {
                // `band`/`bor` keep the tag of a tagged constant; `bxor` flips value bits only.
                let imm = if op == Tier2IntOp::Bxor {
                    (c << TAG_IMMED1_SIZE) as u64
                } else {
                    tagged(c) as u64
                };
                if is_logical_immediate(imm, 64) {
                    self.code.emit(|e| match op {
                        Tier2IntOp::Band => e.and_imm(acc, l, imm),
                        Tier2IntOp::Bor => e.orr_imm(acc, l, imm),
                        _ => e.eor_imm(acc, l, imm),
                    });
                } else {
                    self.code.emit(|e| {
                        e.mov_const(TMP2, imm)?;
                        logic_reg(e, op, acc, l, TMP2)
                    });
                }
            }
            (Tier2IntOp::Band | Tier2IntOp::Bor | Tier2IntOp::Bxor, Right::Reg(r)) => {
                self.code.emit(|e| {
                    logic_reg(e, op, acc, l, r)?;
                    if op == Tier2IntOp::Bxor {
                        e.orr_imm(acc, acc, TAG_IMMED1_SMALL)?;
                    }
                    Ok(())
                });
            }
            _ => unreachable!("{op:?} is not computed here"),
        }
        if matches!(op, Tier2IntOp::Add | Tier2IntOp::Sub) {
            if result_small {
                stats.subchecks_omitted += 1;
            } else {
                self.code.b_cond(Cond::Vs, exit);
            }
        }
    }

    /// Emits `dst := lhs <op> rhs` on small integers. `result_small` states that the facts of
    /// both operands bound the result (for `rem`, the quotient computed with it) inside the
    /// small range, so no overflow check is needed. The region computes exactly the operand
    /// domain of erts' inline fast path; everything erts sends to its generic path exits.
    /// Returns the number of operand tag tests emitted.
    ///
    /// `early_dst` states that `dst` is a register no exit of this operation reads, or the
    /// register of an operand that dies here: `+` on either operand and `-` on its left one
    /// then build the result in it, in place on the operand (restored before an overflow exit
    /// leaves), instead of building it in `ARG1` and moving it. A `-` whose right operand is
    /// in `dst` builds the result aside and writes `dst` last.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp (emit_i_plus, emit_i_minus,
    // emit_i_mul_add, emit_div_rem, emit_i_band, emit_i_bor, emit_i_bxor, emit_i_bsl,
    // emit_i_bsr), OTP-29.1.1, with the mixed-number fragment call replaced by `exit`.
    #[allow(clippy::too_many_arguments)]
    pub fn emit_tier2_int_arith(
        &mut self,
        op: Tier2IntOp,
        dst: Tier2Loc,
        lhs: (Tier2Operand, Tier2Fact),
        rhs: (Tier2Operand, Tier2Fact),
        result_small: bool,
        early_dst: bool,
        exit: Label,
        stats: &mut Tier2EmitStats,
    ) -> usize {
        self.emit_tier2_int_arith_with_badarith(
            op,
            dst,
            lhs,
            rhs,
            result_small,
            early_dst,
            exit,
            None,
            stats,
        )
    }

    /// Like [`Self::emit_tier2_int_arith`], routing guaranteed `badarith` paths in body context
    /// (`div 0`, `rem 0`, and non-small tag failures) to `badarith` stubs.
    #[allow(clippy::too_many_arguments)]
    pub fn emit_tier2_int_arith_with_badarith(
        &mut self,
        op: Tier2IntOp,
        dst: Tier2Loc,
        lhs: (Tier2Operand, Tier2Fact),
        rhs: (Tier2Operand, Tier2Fact),
        result_small: bool,
        early_dst: bool,
        exit: Label,
        badarith: Option<Tier2ArithBadarith>,
        stats: &mut Tier2EmitStats,
    ) -> usize {
        let ((lop, lf), (rop, rf)) = (lhs, rhs);
        let tag_fail = badarith.map_or(exit, |b| b.non_small);
        let div_zero_target = badarith.map_or(exit, |b| b.div_zero);
        // A constant small operand is encoded as an immediate (or built in `TMP2`); its fact
        // is exact, so it never needs a tag test.
        let rconst = small_const(rop);
        let lconst = small_const(lop);
        let in_reg =
            |o: Tier2Operand| matches!(o, Tier2Operand::Reg(_)) || small_const(o).is_some();
        if let Tier2Loc::Reg(d) = dst
            && early_dst
            && matches!(op, Tier2IntOp::Add | Tier2IntOp::Sub)
            && lconst.is_none()
            && (!three_address(op, lop, rop) || (in_reg(lop) && in_reg(rop)))
            && (lop == Tier2Operand::Reg(d)
                || (op == Tier2IntOp::Add && rop == Tier2Operand::Reg(d)))
        {
            return self.tier2_add_sub_into(op, d, lhs, rhs, result_small, tag_fail, exit, stats);
        }
        if three_address(op, lop, rop) {
            return self.tier2_int_arith_3(
                op,
                dst,
                lhs,
                rhs,
                result_small,
                early_dst,
                tag_fail,
                exit,
                stats,
            );
        }

        // The left operand is read from `ARG2`, the right one from `ARG3`; the result is built
        // in `ARG1`.
        let tests;
        match op {
            Tier2IntOp::Add
            | Tier2IntOp::Sub
            | Tier2IntOp::Band
            | Tier2IntOp::Bor
            | Tier2IntOp::Bxor => {
                let l = self.tier2_read_reg(lop, ARG2);
                let right = match rconst.filter(|_| lconst.is_none()) {
                    Some(c) => {
                        tests = self.tier2_small_test(&[(l, lf)], tag_fail, stats);
                        stats.subchecks_omitted += 1;
                        Right::Small(c)
                    }
                    None => {
                        let r = self.tier2_read_reg(rop, ARG3);
                        tests = self.tier2_small_test(&[(l, lf), (r, rf)], tag_fail, stats);
                        Right::Reg(r)
                    }
                };
                self.tier2_arith_compute(op, ARG1, l, right, result_small, exit, stats);
            }
            Tier2IntOp::Mul => {
                // erts emit_i_mul_add: the untagged left factor times the shifted-out right
                // one; `smulh` holds the sign extension of the product exactly when it fits.
                let l = self.tier2_read_reg(lop, ARG2);
                match rconst.filter(|_| lconst.is_none()) {
                    Some(c) => {
                        tests = self.tier2_small_test(&[(l, lf)], tag_fail, stats);
                        stats.subchecks_omitted += 1;
                        self.code.emit(|e| {
                            e.and_imm(TMP1, l, !TAG_IMMED1_MASK)?;
                            e.mov_const(TMP2, c as u64)
                        });
                    }
                    None => {
                        let r = self.tier2_read_reg(rop, ARG3);
                        tests = self.tier2_small_test(&[(l, lf), (r, rf)], tag_fail, stats);
                        self.code.emit(|e| {
                            e.and_imm(TMP1, l, !TAG_IMMED1_MASK)?;
                            e.asr_imm(TMP2, r, TAG_IMMED1_SIZE as u8)
                        });
                    }
                }
                self.code.emit(|e| e.mul(ARG1, TMP1, TMP2));
                if result_small {
                    stats.subchecks_omitted += 1;
                } else {
                    self.code.emit(|e| {
                        e.smulh(TMP2, TMP1, TMP2)?;
                        e.cmp_reg(TMP2, ARG1, Shift::Asr, 63)
                    });
                    self.code.b_cond(Cond::Ne, exit);
                }
                self.code.emit(|e| e.orr_imm(ARG1, ARG1, TAG_IMMED1_SMALL));
            }
            Tier2IntOp::IntDiv | Tier2IntOp::Rem => {
                // `sdiv` of the untagged operands; the remainder is `msub`. Both are 60-bit, so
                // the quotient fits a word.
                let l = self.tier2_read_reg(lop, ARG2);
                match rconst.filter(|&c| c != 0) {
                    Some(c) => {
                        tests = self.tier2_small_test(&[(l, lf)], tag_fail, stats);
                        stats.subchecks_omitted += 2;
                        self.code.emit(|e| e.mov_const(TMP2, c as u64));
                    }
                    None => {
                        let r = self.tier2_read_reg(rop, ARG3);
                        tests = self.tier2_small_test(&[(l, lf), (r, rf)], tag_fail, stats);
                        self.code
                            .emit(|e| e.asr_imm(TMP2, r, TAG_IMMED1_SIZE as u8));
                        if never_zero(rf) {
                            stats.subchecks_omitted += 1;
                        } else {
                            // `div`/`rem` by zero: raises `badarith` directly in body context.
                            self.code.cbz(TMP2, div_zero_target);
                        }
                    }
                }
                self.code.emit(|e| {
                    e.asr_imm(TMP1, l, TAG_IMMED1_SIZE as u8)?;
                    e.sdiv(ARG1, TMP1, TMP2)
                });
                // `MIN_SMALL div -1` leaves the small range; erts computes `rem` together with
                // the quotient and leaves its fast path there too (the generic
                // `erts_int_div_rem` charges reductions), so `rem` exits as well.
                // `result_small` means the quotient is small.
                if result_small {
                    stats.subchecks_omitted += 1;
                } else {
                    self.code.emit(|e| {
                        e.lsl_imm(ARG3, ARG1, TAG_IMMED1_SIZE as u8)?;
                        e.cmp_reg(ARG1, ARG3, Shift::Asr, TAG_IMMED1_SIZE as u8)
                    });
                    self.code.b_cond(Cond::Ne, exit);
                }
                self.code.emit(|e| {
                    if op == Tier2IntOp::Rem {
                        e.msub(ARG1, ARG1, TMP2, TMP1)?;
                    }
                    e.lsl_imm(ARG1, ARG1, TAG_IMMED1_SIZE as u8)?;
                    e.orr_imm(ARG1, ARG1, TAG_IMMED1_SMALL)
                });
            }
            Tier2IntOp::Bsr | Tier2IntOp::Bsl => {
                match rconst.filter(|&c| (0..=63).contains(&c)) {
                    Some(c) => {
                        let l = self.tier2_read_reg(lop, ARG2);
                        tests = self.tier2_small_test(&[(l, lf)], tag_fail, stats);
                        stats.subchecks_omitted += 1;
                        self.tier2_shift(op, l, Some(c), result_small, exit, stats);
                    }
                    None => {
                        // A known left operand is a constant, and bounds the count itself.
                        let known = tier2_known_small(lf).filter(|_| op == Tier2IntOp::Bsl);
                        let l = match known {
                            Some(_) => ARG2,
                            None => self.tier2_read_reg(lop, ARG2),
                        };
                        let r = self.tier2_read_reg(rop, ARG3);
                        tests = self.tier2_small_test(&[(l, lf), (r, rf)], tag_fail, stats);
                        self.code
                            .emit(|e| e.asr_imm(TMP2, r, TAG_IMMED1_SIZE as u8));
                        let limit = known.map_or(63, tier2_shift_limit);
                        if count_within(rf, limit) {
                            stats.subchecks_omitted += 1;
                        } else {
                            // Negative counts reverse the shift, larger counts need the
                            // baseline's bignum (or sign) result: both re-execute in baseline.
                            self.code.emit(|e| e.cmp_imm(TMP2, limit as u16, false));
                            self.code.b_cond(Cond::Hi, exit);
                        }
                        match known {
                            Some(k) => {
                                stats.subchecks_omitted += 1;
                                self.code.emit(|e| {
                                    e.mov_const(TMP1, (k << TAG_IMMED1_SIZE) as u64)?;
                                    e.lsl_reg(ARG1, TMP1, TMP2)?;
                                    e.orr_imm(ARG1, ARG1, TAG_IMMED1_SMALL)
                                });
                            }
                            None => self.tier2_shift(op, l, None, result_small, exit, stats),
                        }
                    }
                }
            }
        }
        self.tier2_store(dst, ARG1);
        tests
    }

    /// The tag test of the operands of a three-address operation that `facts` do not prove
    /// small, reading them in place: a memory home through `TMP1` or `TMP2`.
    fn tier2_small_test_in_place(
        &mut self,
        ops: &[(Tier2Operand, Tier2Fact)],
        fail: Label,
        stats: &mut Tier2EmitStats,
    ) -> usize {
        let mut regs = [(TMP1, Tier2Fact::ANY); 2];
        let mut n = 0;
        let scratch = [TMP1, TMP2];
        for &(o, f) in ops {
            if f.always_small() || small_const(o).is_some() {
                stats.subchecks_omitted += 1;
                continue;
            }
            regs[n] = (self.tier2_read_reg(o, scratch[n]), f);
            n += 1;
        }
        // Every operand counted as omitted above is not passed: no double count.
        self.tier2_small_test(&regs[..n], fail, stats)
    }

    /// `+`, `-`, `band`, `bor`, `bxor` on smalls, three-address: the operands are read in
    /// place, the result is built in `dst`'s register when no exit reads it and it holds no
    /// operand (`early_dst`), else in `TMP1`, and written to `dst` last.
    #[allow(clippy::too_many_arguments)]
    fn tier2_int_arith_3(
        &mut self,
        op: Tier2IntOp,
        dst: Tier2Loc,
        (lop, lf): (Tier2Operand, Tier2Fact),
        (rop, rf): (Tier2Operand, Tier2Fact),
        result_small: bool,
        early_dst: bool,
        tag_fail: Label,
        exit: Label,
        stats: &mut Tier2EmitStats,
    ) -> usize {
        let tests = self.tier2_small_test_in_place(&[(lop, lf), (rop, rf)], tag_fail, stats);
        let commutative = op != Tier2IntOp::Sub;
        // A constant goes to the right, where it is an immediate.
        let (lop, rop) = if commutative && matches!(lop, Tier2Operand::Immed(_)) {
            (rop, lop)
        } else {
            (lop, rop)
        };
        let acc = match dst {
            Tier2Loc::Reg(d)
                if early_dst && lop != Tier2Operand::Reg(d) && rop != Tier2Operand::Reg(d) =>
            {
                d
            }
            _ => TMP1,
        };
        // A constant left operand of `-` is loaded with its tag, which the result keeps.
        let l = self.tier2_read_reg(lop, acc);
        let right = match small_const(rop) {
            Some(c) => Right::Small(c),
            None => Right::Reg(self.tier2_read_reg(rop, TMP2)),
        };
        self.tier2_arith_compute(op, acc, l, right, result_small, exit, stats);
        self.tier2_store(dst, acc);
        tests
    }

    /// `d := lhs ± rhs` built in the register `d` (see `early_dst` of
    /// [`Self::emit_tier2_int_arith`]), which holds the left operand, or for `+` either one. The
    /// operation runs in place on it, and an overflow restores the operand before jumping to
    /// `exit`, so the exit reads the state the operation started with; a failed tag test jumps
    /// to `tag_fail` before any operand is written. A right operand the operation untags anyway is tag-tested on the
    /// untagged word: `(x - 15) & 15` is zero exactly when `x` is a small.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:145-213 (emit_i_plus) and :334-401
    // (emit_i_minus), OTP-29.1.1: the same tag arithmetic (`adds`/`subs` of the untagged
    // operand, overflow flag), with the result in its final register.
    #[allow(clippy::too_many_arguments)]
    fn tier2_add_sub_into(
        &mut self,
        op: Tier2IntOp,
        d: Gpr,
        (lop, lf): (Tier2Operand, Tier2Fact),
        (rop, rf): (Tier2Operand, Tier2Fact),
        result_small: bool,
        tag_fail: Label,
        exit: Label,
        stats: &mut Tier2EmitStats,
    ) -> usize {
        let add = op == Tier2IntOp::Add;
        let l = self.tier2_read_reg(lop, ARG2);
        // Overflow: undo the operation on `d`, which held an operand, and exit.
        let overflow = |this: &mut Self, stats: &mut Tier2EmitStats, undo: Right| {
            if result_small {
                stats.subchecks_omitted += 1;
                return;
            }
            let ok = this.code.new_label();
            this.code.b_cond(Cond::Vc, ok);
            match undo {
                Right::Reg(src) => this.tier2_arith_add_sub_reg(!add, d, d, src, false),
                Right::Small(imm) => this.tier2_arith_add_sub_const(!add, d, d, imm, false),
            }
            this.code.b(exit);
            this.code.bind(ok);
        };

        if let Some(c) = small_const(rop) {
            // The right operand is a constant, so `d` holds the left one.
            let tests = self.tier2_small_test(&[(d, lf)], tag_fail, stats);
            stats.subchecks_omitted += 1;
            let imm = c << TAG_IMMED1_SIZE;
            self.tier2_arith_add_sub_const(add, d, d, imm, !result_small);
            overflow(self, stats, Right::Small(imm));
            return tests;
        }

        let r = self.tier2_read_reg(rop, ARG3);
        if add && result_small {
            // After the tag tests, a proved-small sum overwrites its operand: both are read
            // by the first instruction.
            let tests = self.tier2_small_test(&[(l, lf), (r, rf)], tag_fail, stats);
            self.code.emit(|e| {
                e.add_reg(d, l, r, Shift::Lsl, 0)?;
                e.sub_imm(d, d, TAG_IMMED1_SMALL as u16, false)
            });
            stats.subchecks_omitted += 1;
            return tests;
        }
        // The operand `d` holds and the one applied to it untagged: `-` updates its left
        // operand, `+` either.
        let (other, acc_f, other_f) = if d == l { (r, lf, rf) } else { (l, rf, lf) };
        let mut tests = self.tier2_small_test(&[(d, acc_f)], tag_fail, stats);
        self.code
            .emit(|e| e.sub_imm(TMP1, other, TAG_IMMED1_SMALL as u16, false));
        if other_f.always_small() {
            stats.subchecks_omitted += 1;
        } else {
            self.code.emit(|e| e.tst_imm(TMP1, TAG_IMMED1_MASK));
            self.code.b_cond(Cond::Ne, tag_fail);
            tests += 1;
        }
        self.tier2_arith_add_sub_reg(add, d, d, TMP1, !result_small);
        overflow(self, stats, Right::Reg(TMP1));
        tests
    }

    /// Shift of the tagged small in `l` by `count` (or the untagged count in `TMP2`), result
    /// in `ARG1`.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:1353-1514 (emit_i_bsr, emit_i_bsl),
    // OTP-29.1.1.
    fn tier2_shift(
        &mut self,
        op: Tier2IntOp,
        l: Gpr,
        count: Option<i64>,
        result_small: bool,
        exit: Label,
        stats: &mut Tier2EmitStats,
    ) {
        if op == Tier2IntOp::Bsr {
            // (x << 4 | 15) >> n keeps floor(x / 2^n) above the tag bits.
            self.code.emit(|e| {
                match count {
                    Some(c) => e.asr_imm(ARG1, l, c as u8)?,
                    None => e.asr_reg(ARG1, l, TMP2)?,
                }
                e.orr_imm(ARG1, ARG1, TAG_IMMED1_SMALL)
            });
            return;
        }
        self.code.emit(|e| e.and_imm(TMP1, l, !TAG_IMMED1_MASK));
        let shl = |e: &mut arinsal_a64::enc::Emitter| match count {
            Some(c) => e.lsl_imm(ARG1, TMP1, c as u8),
            None => e.lsl_reg(ARG1, TMP1, TMP2),
        };
        if result_small {
            stats.subchecks_omitted += 1;
            self.code.emit(shl);
        } else {
            // The result is small iff shifting back restores the operand.
            self.code.emit(|e| {
                shl(e)?;
                match count {
                    Some(c) => e.cmp_reg(TMP1, ARG1, Shift::Asr, c as u8),
                    None => {
                        e.asr_reg(ARG3, ARG1, TMP2)?;
                        e.cmp_reg(ARG3, TMP1, Shift::Lsl, 0)
                    }
                }
            });
            self.code.b_cond(Cond::Ne, exit);
        }
        self.code.emit(|e| e.orr_imm(ARG1, ARG1, TAG_IMMED1_SMALL));
    }

    /// Emits `dst := lhs * rhs + addend` on small integers (`i_mul_add`; `X * Y` is
    /// `i_mul_add` with a zero addend). Returns the number of tag tests emitted.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:542-731 (emit_i_mul_add),
    // OTP-29.1.1, with the fragment call replaced by `exit`.
    #[allow(clippy::too_many_arguments)]
    pub fn emit_tier2_int_mul_add(
        &mut self,
        dst: Tier2Loc,
        lhs: (Tier2Operand, Tier2Fact),
        rhs: (Tier2Operand, Tier2Fact),
        addend: (Tier2Operand, Tier2Fact),
        result_small: bool,
        exit: Label,
        stats: &mut Tier2EmitStats,
    ) -> usize {
        let rconst = small_const(rhs.0).filter(|_| small_const(lhs.0).is_none());
        let aconst = small_const(addend.0);
        self.tier2_load_reg(ARG2, lhs.0);
        let mut regs = [(ARG2, lhs.1); 3];
        let mut n = 1;
        if rconst.is_none() {
            self.tier2_load_reg(ARG3, rhs.0);
            regs[n] = (ARG3, rhs.1);
            n += 1;
        } else {
            stats.subchecks_omitted += 1;
        }
        if aconst.is_none() {
            self.tier2_load_reg(ARG1, addend.0);
            regs[n] = (ARG1, addend.1);
            n += 1;
        } else {
            stats.subchecks_omitted += 1;
        }
        let tests = self.tier2_small_test(&regs[..n], exit, stats);
        self.code.emit(|e| {
            e.and_imm(TMP1, ARG2, !TAG_IMMED1_MASK)?;
            match rconst {
                Some(c) => e.mov_const(TMP2, c as u64),
                None => e.asr_imm(TMP2, ARG3, TAG_IMMED1_SIZE as u8),
            }
        });
        // The tagged addend, whose tag the sum of `(x * y) << 4` and it keeps.
        if let Some(c) = aconst {
            self.code.emit(|e| e.mov_const(ARG1, tagged(c) as u64));
        }
        if result_small {
            stats.subchecks_omitted += 1;
            self.code.emit(|e| e.madd(ARG1, TMP1, TMP2, ARG1, false));
        } else {
            self.code.emit(|e| {
                e.mul(ARG2, TMP1, TMP2)?;
                e.smulh(ARG3, TMP1, TMP2)?;
                e.cmp_reg(ARG3, ARG2, Shift::Asr, 63)
            });
            self.code.b_cond(Cond::Ne, exit);
            if aconst == Some(0) {
                self.code.emit(|e| e.orr_imm(ARG1, ARG2, TAG_IMMED1_SMALL));
            } else {
                self.code
                    .emit(|e| e.adds_reg(ARG1, ARG2, ARG1, Shift::Lsl, 0));
                self.code.b_cond(Cond::Vs, exit);
            }
        }
        self.tier2_store(dst, ARG1);
        tests
    }

    /// Emits `dst := <op> src` on a small integer. Returns the number of tag tests emitted.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp (emit_i_unary_minus, emit_i_bnot),
    // OTP-29.1.1, with the fragment call replaced by `exit`.
    pub fn emit_tier2_int_unary(
        &mut self,
        op: Tier2IntUnaryOp,
        dst: Tier2Loc,
        src: (Tier2Operand, Tier2Fact),
        result_small: bool,
        exit: Label,
        stats: &mut Tier2EmitStats,
    ) -> usize {
        self.emit_tier2_int_unary_with_badarith(op, dst, src, result_small, exit, None, stats)
    }

    /// Like [`Self::emit_tier2_int_unary`], routing non-small tag failures in body context to
    /// `non_small_badarith`.
    #[allow(clippy::too_many_arguments)]
    pub fn emit_tier2_int_unary_with_badarith(
        &mut self,
        op: Tier2IntUnaryOp,
        dst: Tier2Loc,
        src: (Tier2Operand, Tier2Fact),
        result_small: bool,
        exit: Label,
        non_small_badarith: Option<Label>,
        stats: &mut Tier2EmitStats,
    ) -> usize {
        let s = self.tier2_read_reg(src.0, ARG2);
        let tag_fail = non_small_badarith.unwrap_or(exit);
        let tests = self.tier2_small_test(&[(s, src.1)], tag_fail, stats);
        match op {
            Tier2IntUnaryOp::Neg => {
                // -(x << 4) | 15 = (-x) << 4 | 15; only MIN_SMALL overflows.
                self.code.emit(|e| {
                    e.and_imm(TMP1, s, !TAG_IMMED1_MASK)?;
                    if result_small {
                        e.neg(ARG1, TMP1)
                    } else {
                        e.negs(ARG1, TMP1)
                    }
                });
                if result_small {
                    stats.subchecks_omitted += 1;
                } else {
                    self.code.b_cond(Cond::Vs, exit);
                }
                self.code.emit(|e| e.orr_imm(ARG1, ARG1, TAG_IMMED1_SMALL));
            }
            Tier2IntUnaryOp::Bnot => {
                // Flipping the value bits keeps the tag.
                self.code.emit(|e| e.eor_imm(ARG1, s, !TAG_IMMED1_MASK));
            }
        }
        self.tier2_store(dst, ARG1);
        tests
    }

    /// Cold non-small dispatch stub for body-context arithmetic: if any operand is neither a
    /// small integer nor a boxed term (i.e. atom, nil, pid, port, or cons), it can never be a
    /// bignum or float and jumps to `raise` (`badarith`); otherwise at least one operand is
    /// boxed, so it jumps to `exit` for baseline bignum/float handling.
    pub fn emit_tier2_arith_non_small_dispatch(
        &mut self,
        args: &[Tier2Operand],
        exit: Label,
        raise: Label,
    ) {
        for &arg in args {
            if small_const(arg).is_some() {
                continue;
            }
            // Only `TMP1`: the exit this stub may take reads values from any value register.
            // The primary tag is the low two of the four bits kept.
            let next = self.code.new_label();
            self.tier2_load_reg(TMP1, arg);
            self.code.emit(|e| {
                e.and_imm(TMP1, TMP1, TAG_IMMED1_MASK)?;
                e.cmp_imm(TMP1, TAG_IMMED1_SMALL as u16, false)
            });
            self.code.b_cond(Cond::Eq, next);
            self.code.emit(|e| {
                e.and_imm(TMP1, TMP1, TAG_PRIMARY_MASK)?;
                e.cmp_imm(TMP1, TAG_PRIMARY_BOXED as u16, false)
            });
            self.code.b_cond(Cond::Ne, raise);
            self.code.bind(next);
        }
        self.code.b(exit);
    }

    /// `HTOP += pending_heap`: commits the terms the region built since its last
    /// re-execution point before raising.
    fn tier2_arith_commit_heap(&mut self, pending_heap: i32) {
        if pending_heap > 0 {
            self.tier2_arith_add_sub_const(true, HTOP, HTOP, i64::from(pending_heap), false);
        }
    }

    /// `c_p->freason = BADARITH`, then `emit_raise_exception(I, mfa)` with `I` the faulting
    /// instruction's address in its module's code: the operands are in `X0`.. already, and no
    /// region PC reaches `handle_error`, `c_p->i` or a saved stack trace.
    // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:256-268
    // (BeamModuleAssembler::emit_raise_exception(Label I, const ErtsCodeMFA *)), OTP-29.1.1.
    fn tier2_arith_raise(&mut self, mfa: &'static ErtsCodeMfa, baseline_pc: usize) {
        self.code.emit(|e| {
            e.mov_const(TMP1, EXC_BADARITH)?;
            e.str_uoff(TMP1, C_P, process::FREASON as u32)
        });
        self.code.ldr_literal(ARG2, baseline_pc as u64);
        self.code.ldr_literal(ARG4, std::ptr::from_ref(mfa) as u64);
        self.fragment_branch(self.ga(GlobalLabels::RaiseExceptionShared));
    }

    /// Cold `badarith` raise stub for a binary arithmetic op. Commits `pending_heap` to
    /// `HTOP`, populates `x0`/`x1` without clobbering, sets `c_p->freason = EXC_BADARITH` and
    /// raises with the operator's `ErtsCodeMfa` at `baseline_pc`, the faulting instruction in
    /// its module's code, as a baseline instruction raises with its own label.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp (the badarith error path), OTP-29.1.1.
    pub fn emit_tier2_raise_int_badarith(
        &mut self,
        op: Tier2IntOp,
        lhs: Tier2Operand,
        rhs: Tier2Operand,
        pending_heap: i32,
        baseline_pc: usize,
    ) {
        let mfa: &'static ErtsCodeMfa = match op {
            Tier2IntOp::Add => &ERLANG_PLUS_MFA,
            Tier2IntOp::Sub => &ERLANG_MINUS_MFA,
            Tier2IntOp::Mul => &ERLANG_TIMES_MFA,
            Tier2IntOp::IntDiv => &ERLANG_DIV_MFA,
            Tier2IntOp::Rem => &ERLANG_REM_MFA,
            Tier2IntOp::Band => &ERLANG_BAND_MFA,
            Tier2IntOp::Bor => &ERLANG_BOR_MFA,
            Tier2IntOp::Bxor => &ERLANG_BXOR_MFA,
            Tier2IntOp::Bsl => &ERLANG_BSL_MFA,
            Tier2IntOp::Bsr => &ERLANG_BSR_MFA,
        };
        self.tier2_arith_commit_heap(pending_heap);
        // The operands may be in any value register or in the slots written: one parallel move.
        self.emit_tier2_parallel_moves(&[
            (Tier2Loc::Home(Tier2Home::X(0)), lhs),
            (Tier2Loc::Home(Tier2Home::X(1)), rhs),
        ]);
        self.tier2_arith_raise(mfa, baseline_pc);
    }

    /// Cold `badarith` raise stub for a unary arithmetic op, raising at `baseline_pc` as
    /// [`Self::emit_tier2_raise_int_badarith`].
    pub fn emit_tier2_raise_unary_badarith(
        &mut self,
        op: Tier2IntUnaryOp,
        src: Tier2Operand,
        pending_heap: i32,
        baseline_pc: usize,
    ) {
        let mfa: &'static ErtsCodeMfa = match op {
            Tier2IntUnaryOp::Neg => &ERLANG_NEGATE_MFA,
            Tier2IntUnaryOp::Bnot => &ERLANG_BNOT_MFA,
        };
        self.tier2_arith_commit_heap(pending_heap);
        self.emit_tier2_move(Tier2Loc::Home(Tier2Home::X(0)), src);
        self.tier2_arith_raise(mfa, baseline_pc);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arinsal_a64::enc::Emitter;

    fn words(f: impl FnOnce(&mut BeamModuleAssembler)) -> Vec<u32> {
        let mut ba = BeamModuleAssembler::blank();
        let start = ba.tier2_offset() / 4;
        f(&mut ba);
        let end = ba.tier2_offset() / 4;
        ba.code.finish().expect("finish tier-2 code")[start..end].to_vec()
    }

    fn expect(
        f: impl FnOnce(&mut Emitter) -> Result<(), arinsal_a64::enc::EncodeError>,
    ) -> Vec<u32> {
        let mut e = Emitter::new();
        f(&mut e).expect("encode expectation");
        e.words
    }

    /// A small integer in `-1000..=1000`.
    const SMALL: Tier2Fact = Tier2Fact {
        union_bits: type_id::INTEGER,
        min: Some(-1000),
        max: Some(1000),
        exact_tuple_arity: None,
    };

    fn reg(n: u8) -> Tier2Operand {
        Tier2Operand::Reg(Gpr::x(n))
    }

    #[test]
    fn immediates_cover_12_bit_and_shifted_forms_of_either_sign() {
        assert_eq!(add_sub_immediate(16), Some((16, false, false)));
        assert_eq!(add_sub_immediate(-4095), Some((4095, false, true)));
        assert_eq!(add_sub_immediate(4096 * 3), Some((3, true, false)));
        assert_eq!(add_sub_immediate(-(4096 * 4095)), Some((4095, true, true)));
        assert_eq!(add_sub_immediate(4097), None);
        assert_eq!(add_sub_immediate(4096 * 4096), None);
    }

    #[test]
    fn clobbers_are_scratch_or_none_for_in_place_operands() {
        let c = Tier2Operand::Immed(tagged(1_000_000) as u64);
        assert_eq!(
            tier2_int_arith_clobber(Tier2IntOp::Add, reg(10), c),
            Tier2Clobber::NONE
        );
        assert_eq!(
            tier2_int_arith_clobber(Tier2IntOp::Bsl, reg(10), reg(11)),
            Tier2Clobber::SCRATCH
        );
        assert_eq!(
            tier2_int_arith_clobber(Tier2IntOp::Add, c, c),
            Tier2Clobber::SCRATCH
        );
        assert_eq!(TIER2_MUL_ADD_CLOBBER, Tier2Clobber::SCRATCH);
    }

    #[test]
    fn three_address_add_of_proved_smalls_adds_the_untagged_right_operand_with_overflow_exit() {
        let got = words(|ba| {
            let exit = ba.tier2_new_label();
            let mut stats = Tier2EmitStats::default();
            ba.emit_tier2_int_arith(
                Tier2IntOp::Add,
                Tier2Loc::Reg(Gpr::x(12)),
                (reg(10), SMALL),
                (reg(11), SMALL),
                false,
                true,
                exit,
                &mut stats,
            );
            ba.tier2_bind(exit);
        });
        let want = expect(|e| {
            e.and_imm(TMP2, Gpr::x(11), !TAG_IMMED1_MASK)?;
            e.adds_reg(Gpr::x(12), Gpr::x(10), TMP2, Shift::Lsl, 0)?;
            e.b_cond(Cond::Vs, 1)
        });
        assert_eq!(got, want);
    }

    #[test]
    fn in_place_add_restores_the_operand_before_an_overflow_exit() {
        let got = words(|ba| {
            let exit = ba.tier2_new_label();
            let mut stats = Tier2EmitStats::default();
            ba.emit_tier2_int_arith(
                Tier2IntOp::Add,
                Tier2Loc::Reg(Gpr::x(10)),
                (reg(10), SMALL),
                (Tier2Operand::Immed(tagged(1) as u64), SMALL),
                false,
                true,
                exit,
                &mut stats,
            );
            ba.tier2_bind(exit);
        });
        let want = expect(|e| {
            e.adds_imm(Gpr::x(10), Gpr::x(10), 16, false)?;
            e.b_cond(Cond::Vc, 3)?;
            e.sub_imm(Gpr::x(10), Gpr::x(10), 16, false)?;
            e.b(1)
        });
        assert_eq!(got, want);
    }

    #[test]
    fn untested_operands_share_one_tag_test_in_tmp1() {
        let got = words(|ba| {
            let exit = ba.tier2_new_label();
            let mut stats = Tier2EmitStats::default();
            ba.emit_tier2_int_arith(
                Tier2IntOp::Band,
                Tier2Loc::Reg(Gpr::x(12)),
                (reg(10), Tier2Fact::ANY),
                (reg(11), Tier2Fact::ANY),
                true,
                true,
                exit,
                &mut stats,
            );
            ba.tier2_bind(exit);
        });
        let want = expect(|e| {
            e.and_reg(
                TMP1,
                Gpr::x(10),
                Shifted {
                    reg: Gpr::x(11),
                    shift: Shift::Lsl,
                    amount: 0,
                },
            )?;
            e.and_imm(TMP1, TMP1, TAG_IMMED1_MASK)?;
            e.cmp_imm(TMP1, TAG_IMMED1_SMALL as u16, false)?;
            e.b_cond(Cond::Ne, 2)?;
            e.and_reg(
                Gpr::x(12),
                Gpr::x(10),
                Shifted {
                    reg: Gpr::x(11),
                    shift: Shift::Lsl,
                    amount: 0,
                },
            )
        });
        assert_eq!(got, want);
    }

    #[test]
    fn multiply_checks_the_high_half_against_the_sign_of_the_low_half() {
        let got = words(|ba| {
            let exit = ba.tier2_new_label();
            let mut stats = Tier2EmitStats::default();
            ba.emit_tier2_int_arith(
                Tier2IntOp::Mul,
                Tier2Loc::Reg(Gpr::x(12)),
                (reg(10), SMALL),
                (reg(11), SMALL),
                false,
                false,
                exit,
                &mut stats,
            );
            ba.tier2_bind(exit);
        });
        let want = expect(|e| {
            e.and_imm(TMP1, Gpr::x(10), !TAG_IMMED1_MASK)?;
            e.asr_imm(TMP2, Gpr::x(11), 4)?;
            e.mul(ARG1, TMP1, TMP2)?;
            e.smulh(TMP2, TMP1, TMP2)?;
            e.cmp_reg(TMP2, ARG1, Shift::Asr, 63)?;
            e.b_cond(Cond::Ne, 3)?;
            e.orr_imm(ARG1, ARG1, TAG_IMMED1_SMALL)?;
            e.mov_reg(Gpr::x(12), ARG1)
        });
        assert_eq!(got, want);
    }

    #[test]
    fn division_exits_on_a_zero_divisor_and_a_quotient_out_of_range() {
        let got = words(|ba| {
            let exit = ba.tier2_new_label();
            let mut stats = Tier2EmitStats::default();
            ba.emit_tier2_int_arith(
                Tier2IntOp::Rem,
                Tier2Loc::Reg(Gpr::x(12)),
                (reg(10), SMALL),
                (reg(11), SMALL),
                false,
                false,
                exit,
                &mut stats,
            );
            ba.tier2_bind(exit);
        });
        let want = expect(|e| {
            e.asr_imm(TMP2, Gpr::x(11), 4)?;
            e.cbz(TMP2, 10)?;
            e.asr_imm(TMP1, Gpr::x(10), 4)?;
            e.sdiv(ARG1, TMP1, TMP2)?;
            e.lsl_imm(ARG3, ARG1, 4)?;
            e.cmp_reg(ARG1, ARG3, Shift::Asr, 4)?;
            e.b_cond(Cond::Ne, 5)?;
            e.msub(ARG1, ARG1, TMP2, TMP1)?;
            e.lsl_imm(ARG1, ARG1, 4)?;
            e.orr_imm(ARG1, ARG1, TAG_IMMED1_SMALL)?;
            e.mov_reg(Gpr::x(12), ARG1)
        });
        assert_eq!(got, want);
    }

    #[test]
    fn shift_left_exits_unless_shifting_back_restores_the_operand() {
        let got = words(|ba| {
            let exit = ba.tier2_new_label();
            let mut stats = Tier2EmitStats::default();
            ba.emit_tier2_int_arith(
                Tier2IntOp::Bsl,
                Tier2Loc::Reg(Gpr::x(12)),
                (reg(10), SMALL),
                (Tier2Operand::Immed(tagged(3) as u64), SMALL),
                false,
                false,
                exit,
                &mut stats,
            );
            ba.tier2_bind(exit);
        });
        let want = expect(|e| {
            e.and_imm(TMP1, Gpr::x(10), !TAG_IMMED1_MASK)?;
            e.lsl_imm(ARG1, TMP1, 3)?;
            e.cmp_reg(TMP1, ARG1, Shift::Asr, 3)?;
            e.b_cond(Cond::Ne, 3)?;
            e.orr_imm(ARG1, ARG1, TAG_IMMED1_SMALL)?;
            e.mov_reg(Gpr::x(12), ARG1)
        });
        assert_eq!(got, want);
    }

    #[test]
    fn shift_left_of_a_known_integer_only_compares_the_count() {
        let shift = |max| {
            words(|ba| {
                let exit = ba.tier2_new_label();
                let count = Tier2Fact {
                    min: Some(0),
                    max: Some(max),
                    ..SMALL
                };
                ba.emit_tier2_int_arith(
                    Tier2IntOp::Bsl,
                    Tier2Loc::Reg(Gpr::x(12)),
                    (Tier2Operand::Immed(tagged(1) as u64), Tier2Fact::small(1)),
                    (reg(10), count),
                    false,
                    false,
                    exit,
                    &mut Tier2EmitStats::default(),
                );
                ba.tier2_bind(exit);
            })
        };
        let want = |compare: bool| {
            expect(|e| {
                e.asr_imm(TMP2, Gpr::x(10), 4)?;
                if compare {
                    e.cmp_imm(TMP2, 58, false)?;
                    e.b_cond(Cond::Hi, 5)?;
                }
                e.mov_const(TMP1, 16)?;
                e.lsl_reg(ARG1, TMP1, TMP2)?;
                e.orr_imm(ARG1, ARG1, TAG_IMMED1_SMALL)?;
                e.mov_reg(Gpr::x(12), ARG1)
            })
        };
        assert_eq!(shift(59), want(true));
        assert_eq!(shift(58), want(false));
    }
}
