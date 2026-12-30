//! Small-integer arithmetic emitters for `tier2_core`.
//!
//! Every operation works on tagged small integers only. An operand not proved small by its
//! `Tier2Fact` gets one tag test; a failed test, an overflow out of the small range, a zero
//! divisor or a shift count outside `0..=63` jumps to `exit` (the out-of-line stub of the
//! dominating re-execution point), where the baseline redoes the operation with bignums,
//! floats or the exception. Nothing is written to `dst` before the last check, so an exit
//! leaves every BEAM home exactly as it was before the operation.
// Port of erts/emulator/beam/jit/x86/instr_arith.cpp (emit_is_small, emit_are_both_small,
// emit_i_plus, emit_i_minus, emit_i_unary_minus, emit_i_times, emit_div_rem, emit_i_band,
// emit_i_bor, emit_i_bxor, emit_i_bnot, emit_i_bsl, emit_i_bsr), OTP-29.1.1; the overflow exit
// follows V8 `maglev-ir.cc` (Int32AddWithOverflow, CheckedSmiUntag: deopt on overflow).

use super::{
    TAG_IMMED1_MASK, TAG_IMMED1_SIZE, TAG_IMMED1_SMALL, Tier2Clobber, Tier2EmitStats, Tier2Fact,
};
use super::{Tier2ArithBadarith, Tier2IntOp, Tier2IntUnaryOp, Tier2Loc, Tier2Operand, fits_i32};
use crate::common::tier2::{tier2_known_small, tier2_shift_limit};
use crate::common::types::type_id;
use crate::exc::EXC_BADARITH;
use crate::x86::beam_asm::register::{ARG1, ARG2, HTOP, RET, TMP1};
use crate::x86::beam_asm::{
    TAG_PRIMARY_BOXED, TAG_PRIMARY_LIST, TAG_PRIMARY_MASK, process, process_ref,
};
use crate::x86::beam_asm_module::BeamModuleAssembler;
use crate::x86::instr_arith::{
    BAND_MFA, BNOT_MFA, BOR_MFA, BSL_MFA, BSR_MFA, BXOR_MFA, DIV_MFA, MINUS_MFA, PLUS_MFA, REM_MFA,
    TIMES_MFA, UNARY_MINUS_MFA,
};
use arinsal_term::ErtsCodeMfa;
use arinsal_x64::buf::Label;
use arinsal_x64::enc::{self, CondCode, Gp, Mem};

impl Tier2IntOp {
    /// The value registers [`BeamModuleAssembler::emit_tier2_int_arith`] writes for this
    /// operation: the shift count lives in `cl`, `idiv` uses `rdx:rax` and the divisor `rcx`.
    pub const fn clobber(self) -> Tier2Clobber {
        match self {
            Self::IntDiv | Self::Rem | Self::Bsl | Self::Bsr => Tier2Clobber::COUNT_DIVIDE,
            _ => Tier2Clobber::SCRATCH,
        }
    }
}

/// The value registers [`BeamModuleAssembler::emit_tier2_int_arith`] writes for `op` on these
/// operands: `+`, `-`, `band`, `bor` and `bxor` read their operands in place and build the result
/// in its register or in `TMP1` ([`Tier2Clobber::NONE`]), unless an operand is a constant no
/// instruction encodes as an immediate.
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
        Tier2Operand::Immed(_) => small_const(o).is_some_and(|c| fits_i32(tagged(c))),
        _ => false,
    };
    matches!(
        op,
        Tier2IntOp::Add | Tier2IntOp::Sub | Tier2IntOp::Band | Tier2IntOp::Bor | Tier2IntOp::Bxor
    ) && operand(lhs)
        && operand(rhs)
        && !(matches!(lhs, Tier2Operand::Immed(_)) && matches!(rhs, Tier2Operand::Immed(_)))
}

/// The value registers [`BeamModuleAssembler::emit_tier2_int_mul_add`] writes: the addend
/// lives in `rcx`.
pub const TIER2_MUL_ADD_CLOBBER: Tier2Clobber = Tier2Clobber::COUNT_DIVIDE;

/// Tagged word of a small integer.
#[inline]
const fn tagged(v: i64) -> i64 {
    (v << TAG_IMMED1_SIZE) | TAG_IMMED1_SMALL
}

/// The small integer held by an immediate operand, if it is one.
#[inline]
fn small_const(op: Tier2Operand) -> Option<i64> {
    match op {
        Tier2Operand::Immed(w) if (w as i64) & TAG_IMMED1_MASK == TAG_IMMED1_SMALL => {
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

/// The largest count by which a checked `bsl` multiplies: the tag bits that the product carries
/// up, `15 * 2^c - 15`, still fit the displacement that takes them away.
pub(super) const PRODUCT_COUNT_MAX: i64 = 27;

impl BeamModuleAssembler {
    /// Emits the small tag test of the operands in `regs` that `facts` do not prove small,
    /// jumping to `exit` when one is not a small integer. Returns the number of operands
    /// tested; an operand proved small costs nothing (counted in `stats`).
    // Port of erts/emulator/beam/jit/x86/instr_arith.cpp:39-121 (emit_is_small,
    // emit_are_both_small), OTP-29.1.1.
    pub(super) fn tier2_small_test(
        &mut self,
        regs: &[(Gp, Tier2Fact)],
        exit: Label,
        stats: &mut Tier2EmitStats,
    ) -> usize {
        let mut test = [(RET, Tier2Fact::ANY); 3];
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
        if let [(r, _)] = test
            && numbers
        {
            self.asm
                .emit(|e| e.test_ri(r.r8(), i64::from(TAG_PRIMARY_LIST)));
            self.asm.jcc(CondCode::E, exit);
            return 1;
        }
        if let [(r, _)] = test {
            // One operand: `(x + 1) & 15` is zero exactly when the low four bits of `x` are the
            // small tag, one instruction less than isolating and comparing them.
            self.asm
                .emit(|e| e.lea(TMP1.r32(), Mem::base_disp(*r, 1, 4)));
            self.asm
                .emit(|e| e.test_ri(TMP1.r8(), i64::from(TAG_IMMED1_MASK as u8)));
            self.asm.jcc(CondCode::NE, exit);
            return 1;
        }
        self.asm.emit(|e| e.mov_rr(TMP1.r32(), test[0].0.r32()));
        for (r, _) in &test[1..] {
            self.asm.emit(|e| e.and_rr(TMP1.r32(), r.r32()));
        }
        if numbers {
            self.asm
                .emit(|e| e.test_ri(TMP1.r8(), i64::from(TAG_PRIMARY_LIST)));
            self.asm.jcc(CondCode::E, exit);
        } else {
            self.asm.emit(|e| e.and_ri(TMP1.r32(), TAG_IMMED1_MASK));
            self.asm.emit(|e| e.cmp_ri(TMP1.r32(), TAG_IMMED1_SMALL));
            self.asm.jcc(CondCode::NE, exit);
        }
        n
    }

    /// Loads an operand that is not a small constant into `reg` (constants that the
    /// operation encodes as immediates never reach here).
    fn tier2_arith_load(&mut self, reg: Gp, op: Tier2Operand) {
        self.tier2_load_reg(reg, op);
    }

    /// Emits `dst := lhs <op> rhs` on small integers. `result_small` states that the facts of
    /// both operands bound the result (for `rem`, the quotient computed with it) inside the
    /// small range, so no overflow check is needed. The region computes exactly the operand
    /// domain of erts' inline fast path; everything erts sends to its generic path exits.
    /// Returns the number of operand tag tests emitted.
    ///
    /// `early_dst` states that `dst` is a register no exit of this operation reads, or the register
    /// of an operand that dies here: `+` on either operand and `-` on its left one then build the
    /// result in it, in place on the operand (restored before an overflow exit leaves), instead
    /// of building it in `RET` and moving it. A `-` whose right operand is in `dst` builds the
    /// result aside and writes `dst` last.
    // Port of erts/emulator/beam/jit/x86/instr_arith.cpp (emit_i_plus, emit_i_minus,
    // emit_i_times, emit_div_rem, emit_i_band, emit_i_bor, emit_i_bxor, emit_i_bsl,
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
        // A constant small right operand is encoded as an immediate where the instruction
        // has one; its fact is exact, so it never needs a tag test.
        let rconst = small_const(rop);
        let lconst = small_const(lop);
        let in_reg = |o: Tier2Operand| {
            matches!(o, Tier2Operand::Reg(_))
                || small_const(o).is_some_and(|c| fits_i32(c << TAG_IMMED1_SIZE))
        };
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

        // Left operand always lives in RET (or ARG1 for the shift and division shapes).
        let tests;
        match op {
            Tier2IntOp::Add
            | Tier2IntOp::Sub
            | Tier2IntOp::Band
            | Tier2IntOp::Bor
            | Tier2IntOp::Bxor => {
                let imm = rconst.map(|c| match op {
                    Tier2IntOp::Add | Tier2IntOp::Sub | Tier2IntOp::Bxor => c << TAG_IMMED1_SIZE,
                    _ => tagged(c),
                });
                let imm = imm.filter(|&i| fits_i32(i) && lconst.is_none());
                // The operands are only read, so a value register is used in place.
                let l = self.tier2_read_reg(lop, ARG1);
                if let Some(i) = imm {
                    tests = self.tier2_small_test(&[(l, lf)], tag_fail, stats);
                    stats.subchecks_omitted += 1;
                    self.asm.emit(|e| e.mov_rr(RET, l));
                    match op {
                        Tier2IntOp::Add => self.asm.emit(|e| e.add_ri(RET, i)),
                        Tier2IntOp::Sub => self.asm.emit(|e| e.sub_ri(RET, i)),
                        Tier2IntOp::Band => self.asm.emit(|e| e.and_ri(RET, i)),
                        Tier2IntOp::Bor => self.asm.emit(|e| e.or_ri(RET, i)),
                        Tier2IntOp::Bxor => self.asm.emit(|e| e.xor_ri(RET, i)),
                        _ => unreachable!(),
                    }
                } else {
                    // `-` clears the tag of its right operand in place.
                    let r = if op == Tier2IntOp::Sub {
                        self.tier2_arith_load(ARG2, rop);
                        ARG2
                    } else {
                        self.tier2_read_reg(rop, ARG2)
                    };
                    tests = self.tier2_small_test(&[(l, lf), (r, rf)], tag_fail, stats);
                    match op {
                        Tier2IntOp::Add => {
                            if result_small {
                                self.asm.emit(|e| {
                                    e.lea(
                                        RET,
                                        Mem::base_index(l, r, 0, -TAG_IMMED1_SMALL as i32, 8),
                                    )
                                });
                            } else {
                                self.asm.emit(|e| {
                                    e.lea(RET, Mem::base_disp(l, -TAG_IMMED1_SMALL as i32, 8))
                                });
                                self.asm.emit(|e| e.add_rr(RET, r));
                            }
                        }
                        Tier2IntOp::Sub => {
                            self.asm.emit(|e| e.mov_rr(RET, l));
                            self.asm.emit(|e| e.and_ri(r, !TAG_IMMED1_MASK));
                            self.asm.emit(|e| e.sub_rr(RET, r));
                        }
                        Tier2IntOp::Band => {
                            self.asm.emit(|e| e.mov_rr(RET, l));
                            self.asm.emit(|e| e.and_rr(RET, r));
                        }
                        Tier2IntOp::Bor => {
                            self.asm.emit(|e| e.mov_rr(RET, l));
                            self.asm.emit(|e| e.or_rr(RET, r));
                        }
                        Tier2IntOp::Bxor => {
                            self.asm.emit(|e| e.mov_rr(RET, l));
                            self.asm.emit(|e| e.xor_rr(RET, r));
                            self.asm.emit(|e| e.or_ri(RET, TAG_IMMED1_SMALL));
                        }
                        _ => unreachable!(),
                    }
                }
                if matches!(op, Tier2IntOp::Add | Tier2IntOp::Sub) {
                    if result_small {
                        stats.subchecks_omitted += 1;
                    } else {
                        self.asm.jcc(CondCode::O, exit);
                    }
                }
            }
            Tier2IntOp::Mul => {
                self.tier2_arith_load(ARG1, lop);
                let imm = rconst
                    .map(|c| c << TAG_IMMED1_SIZE)
                    .filter(|&i| fits_i32(i) && lconst.is_none());
                if let Some(i) = imm {
                    tests = self.tier2_small_test(&[(ARG1, lf)], tag_fail, stats);
                    stats.subchecks_omitted += 1;
                    self.asm.emit(|e| e.mov_rr(RET, ARG1));
                    self.asm.emit(|e| e.sar_ri(RET, TAG_IMMED1_SIZE));
                    self.asm.emit(|e| e.imul_rri(RET, RET, i));
                } else {
                    self.tier2_arith_load(ARG2, rop);
                    tests = self.tier2_small_test(&[(ARG1, lf), (ARG2, rf)], tag_fail, stats);
                    self.asm.emit(|e| e.mov_rr(RET, ARG1));
                    self.asm.emit(|e| e.sar_ri(RET, TAG_IMMED1_SIZE));
                    self.asm.emit(|e| e.and_ri(ARG2, !TAG_IMMED1_MASK));
                    self.asm.emit(|e| e.imul_rr(RET, ARG2));
                }
                if result_small {
                    stats.subchecks_omitted += 1;
                } else {
                    self.asm.jcc(CondCode::O, exit);
                }
                self.asm.emit(|e| e.or_ri(RET, TAG_IMMED1_SMALL));
            }
            Tier2IntOp::IntDiv | Tier2IntOp::Rem => {
                // idiv takes RDX:RAX; the divisor goes to RCX.
                self.tier2_arith_load(ARG1, lop);
                let divisor_const = rconst.filter(|&c| c != 0);
                if let Some(c) = divisor_const {
                    tests = self.tier2_small_test(&[(ARG1, lf)], tag_fail, stats);
                    stats.subchecks_omitted += 2;
                    self.asm.mov_imm(enc::RCX, c as u64);
                } else {
                    self.tier2_arith_load(ARG2, rop);
                    tests = self.tier2_small_test(&[(ARG1, lf), (ARG2, rf)], tag_fail, stats);
                    self.asm.emit(|e| e.mov_rr(enc::RCX, ARG2));
                    self.asm.emit(|e| e.sar_ri(enc::RCX, TAG_IMMED1_SIZE));
                    if never_zero(rf) {
                        stats.subchecks_omitted += 1;
                    } else {
                        // `div`/`rem` by zero: raises `badarith` directly in body context.
                        self.asm.emit(|e| e.test_rr(enc::RCX, enc::RCX));
                        self.asm.jcc(CondCode::E, div_zero_target);
                    }
                }
                self.asm.emit(|e| e.mov_rr(RET, ARG1));
                self.asm.emit(|e| e.sar_ri(RET, TAG_IMMED1_SIZE));
                // Both operands are 60-bit, so the 64-bit idiv never traps.
                self.asm.emit(|e| e.cqo());
                self.asm.emit(|e| e.idiv_r(enc::RCX));
                if op == Tier2IntOp::IntDiv {
                    if result_small {
                        stats.subchecks_omitted += 1;
                        self.asm.emit(|e| e.shl_ri(RET, TAG_IMMED1_SIZE));
                    } else {
                        // `MIN_SMALL div -1` leaves the small range.
                        self.asm
                            .emit(|e| e.imul_rri(RET, RET, 1 << TAG_IMMED1_SIZE));
                        self.asm.jcc(CondCode::O, exit);
                    }
                    self.asm.emit(|e| e.or_ri(RET, TAG_IMMED1_SMALL));
                } else {
                    // |rem| < |divisor| is always small, but erts computes `rem` together
                    // with the quotient and leaves its fast path when the quotient overflows
                    // (`MIN_SMALL rem -1`; the generic `erts_int_div_rem` charges reductions),
                    // so the region exits there too. `result_small` here means the quotient
                    // is small.
                    if result_small {
                        stats.subchecks_omitted += 1;
                    } else {
                        self.asm
                            .emit(|e| e.imul_rri(RET, RET, 1 << TAG_IMMED1_SIZE));
                        self.asm.jcc(CondCode::O, exit);
                    }
                    self.asm.emit(|e| e.mov_rr(RET, enc::RDX));
                    self.asm.emit(|e| e.shl_ri(RET, TAG_IMMED1_SIZE));
                    self.asm.emit(|e| e.or_ri(RET, TAG_IMMED1_SMALL));
                }
            }
            Tier2IntOp::Bsr | Tier2IntOp::Bsl => {
                let count_const = rconst.filter(|&c| (0..=63).contains(&c));
                if let Some(c) = count_const {
                    let l = self.tier2_read_reg(lop, ARG1);
                    tests = self.tier2_small_test(&[(l, lf)], tag_fail, stats);
                    stats.subchecks_omitted += 1;
                    self.tier2_shift_const(op, l, c, result_small, exit, stats);
                } else {
                    // A known left operand is an immediate, and bounds the count itself.
                    let known = tier2_known_small(lf).filter(|_| op == Tier2IntOp::Bsl);
                    if known.is_none() {
                        self.tier2_arith_load(ARG1, lop);
                    }
                    self.tier2_arith_load(ARG2, rop);
                    tests = self.tier2_small_test(&[(ARG1, lf), (ARG2, rf)], tag_fail, stats);
                    self.asm.emit(|e| e.mov_rr(enc::RCX, ARG2));
                    self.asm.emit(|e| e.sar_ri(enc::RCX, TAG_IMMED1_SIZE));
                    let limit = known.map_or(63, tier2_shift_limit);
                    if count_within(rf, limit) {
                        stats.subchecks_omitted += 1;
                    } else {
                        // Negative counts reverse the shift, larger counts need the
                        // baseline's bignum (or sign) result: both re-execute in baseline.
                        self.asm.emit(|e| e.cmp_ri(enc::RCX, limit));
                        self.asm.jcc(CondCode::A, exit);
                    }
                    match known {
                        Some(k) => {
                            stats.subchecks_omitted += 1;
                            self.asm.mov_imm(RET, (k << TAG_IMMED1_SIZE) as u64);
                            self.asm.emit(|e| e.shl_rr(RET, enc::CL));
                            self.asm.emit(|e| e.or_ri(RET, TAG_IMMED1_SMALL));
                        }
                        None => self.tier2_shift(op, result_small, exit, stats),
                    }
                }
            }
        }
        self.tier2_store(dst, RET);
        tests
    }

    /// The tag test of the operands of a three-address operation that `facts` do not prove small,
    /// reading them in place: through `TMP1` only.
    fn tier2_small_test_in_place(
        &mut self,
        ops: &[(Tier2Operand, Tier2Fact)],
        fail: Label,
        stats: &mut Tier2EmitStats,
    ) -> usize {
        let test: Vec<(Tier2Operand, Tier2Fact)> = ops
            .iter()
            .copied()
            .filter(|&(o, f)| {
                let proved = f.always_small() || small_const(o).is_some();
                if proved {
                    stats.subchecks_omitted += 1;
                }
                !proved
            })
            .collect();
        if test.iter().all(|(o, _)| matches!(o, Tier2Operand::Reg(_))) {
            let regs: Vec<(Gp, Tier2Fact)> = test
                .iter()
                .map(|&(o, f)| match o {
                    Tier2Operand::Reg(r) => (r, f),
                    _ => unreachable!(),
                })
                .collect();
            // Every operand counted as omitted above was not passed: no double count.
            return self.tier2_small_test(&regs, fail, stats);
        }
        self.tier2_load_reg(TMP1, test[0].0);
        for &(o, _) in &test[1..] {
            match o {
                Tier2Operand::Reg(r) => self.asm.emit(|e| e.and_rr(TMP1, r)),
                Tier2Operand::Home(h) => self.asm.emit(|e| e.and_rm(TMP1, h.mem(8))),
                _ => unreachable!("constants are proved small"),
            }
        }
        if test.iter().all(|(_, f)| f.always_one_of(type_id::NUMBER)) {
            self.asm
                .emit(|e| e.test_ri(TMP1.r8(), i64::from(TAG_PRIMARY_LIST)));
            self.asm.jcc(CondCode::E, fail);
        } else {
            self.asm.emit(|e| e.and_ri(TMP1.r32(), TAG_IMMED1_MASK));
            self.asm.emit(|e| e.cmp_ri(TMP1.r32(), TAG_IMMED1_SMALL));
            self.asm.jcc(CondCode::NE, fail);
        }
        test.len()
    }

    /// `+`, `-`, `band`, `bor`, `bxor` on smalls, three-address: the operands are read in place,
    /// the result is built in `dst`'s register when no exit reads it and it holds no operand
    /// (`early_dst`), else in `TMP1`, and written to `dst` last. `-` subtracts the tagged words (a
    /// multiple of 16, overflowing exactly when the small result does) and sets the tag after the
    /// overflow test.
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
        // emit_i_plus uses one LEA when the result fits and both addends are in registers.
        if op == Tier2IntOp::Add && result_small {
            let reg_and_operand = match (lop, rop) {
                (other @ (Tier2Operand::Reg(_) | Tier2Operand::Home(_)), Tier2Operand::Reg(r))
                | (Tier2Operand::Reg(r), other @ Tier2Operand::Home(_)) => Some((r, other)),
                _ => None,
            };
            if let Some((r, other)) = reg_and_operand {
                let l = self.tier2_read_reg(other, acc);
                self.asm
                    .emit(|e| e.lea(acc, Mem::base_index(l, r, 0, -TAG_IMMED1_SMALL as i32, 8)));
                stats.subchecks_omitted += 1;
                self.tier2_store(dst, acc);
                return tests;
            }
        }
        // `l + r - 15`: the untag goes first, as `l + r` may overflow where the sum does not.
        if op == Tier2IntOp::Add && small_const(rop).is_none() {
            match lop {
                Tier2Operand::Reg(l) => {
                    self.asm
                        .emit(|e| e.lea(acc, Mem::base_disp(l, -TAG_IMMED1_SMALL as i32, 8)));
                }
                _ => {
                    self.tier2_load_reg(acc, lop);
                    self.asm.emit(|e| e.sub_ri(acc, TAG_IMMED1_SMALL));
                }
            }
        } else {
            self.tier2_load_reg(acc, lop);
        }
        // The right operand: a small constant as an immediate (`+`, `-`, `bxor` on the value
        // bits, `band`, `bor` on the tagged word), else in place.
        match small_const(rop) {
            Some(c) => {
                let i = match op {
                    Tier2IntOp::Band | Tier2IntOp::Bor => tagged(c),
                    _ => c << TAG_IMMED1_SIZE,
                };
                self.asm.emit(|e| match op {
                    Tier2IntOp::Add => e.add_ri(acc, i),
                    Tier2IntOp::Sub => e.sub_ri(acc, i),
                    Tier2IntOp::Band => e.and_ri(acc, i),
                    Tier2IntOp::Bor => e.or_ri(acc, i),
                    Tier2IntOp::Bxor => e.xor_ri(acc, i),
                    _ => unreachable!(),
                });
            }
            None => match rop {
                Tier2Operand::Reg(r) => self.asm.emit(|e| match op {
                    Tier2IntOp::Add => e.add_rr(acc, r),
                    Tier2IntOp::Sub => e.sub_rr(acc, r),
                    Tier2IntOp::Band => e.and_rr(acc, r),
                    Tier2IntOp::Bor => e.or_rr(acc, r),
                    Tier2IntOp::Bxor => e.xor_rr(acc, r),
                    _ => unreachable!(),
                }),
                Tier2Operand::Home(h) => self.asm.emit(|e| match op {
                    Tier2IntOp::Add => e.add_rm(acc, h.mem(8)),
                    Tier2IntOp::Sub => e.sub_rm(acc, h.mem(8)),
                    Tier2IntOp::Band => e.and_rm(acc, h.mem(8)),
                    Tier2IntOp::Bor => e.or_rm(acc, h.mem(8)),
                    Tier2IntOp::Bxor => e.xor_rm(acc, h.mem(8)),
                    _ => unreachable!(),
                }),
                _ => unreachable!("{rop:?} is no three-address operand"),
            },
        }
        if matches!(op, Tier2IntOp::Add | Tier2IntOp::Sub) {
            if result_small {
                stats.subchecks_omitted += 1;
            } else {
                self.asm.jcc(CondCode::O, exit);
            }
        }
        // `-` and `bxor` of a word clear the tag; of a constant they keep it.
        let retag = matches!(op, Tier2IntOp::Sub | Tier2IntOp::Bxor) && small_const(rop).is_none();
        if retag {
            self.asm.emit(|e| e.or_ri(acc, TAG_IMMED1_SMALL));
        }
        self.tier2_store(dst, acc);
        tests
    }

    /// `d := lhs ± rhs` built in the register `d` (see `early_dst` of
    /// [`Self::emit_tier2_int_arith`]), which holds the left operand, or for `+` either one. The
    /// operation runs in place on it, and an overflow restores the operand before jumping to
    /// `exit`, so the exit reads the state the operation started with; a failed tag test jumps
    /// to `tag_fail` before any operand is written. A right operand the operation untags anyway is
    /// tag-tested on the untagged word: `(x - 15) & 15` is zero exactly when `x` is a small.
    /// Every tag test jumps to `tag_fail` before any register is written, so a `badarith`
    /// stub reads the operands unchanged.
    // Port of erts/emulator/beam/jit/x86/instr_arith.cpp (emit_i_plus, emit_i_minus), OTP-29.1.1:
    // the same tag arithmetic (`lea` of the untagged operand, `add`/`sub`, overflow flag),
    // with the result in its final register.
    #[allow(clippy::too_many_arguments)]
    fn tier2_add_sub_into(
        &mut self,
        op: Tier2IntOp,
        d: Gp,
        (lop, lf): (Tier2Operand, Tier2Fact),
        (rop, rf): (Tier2Operand, Tier2Fact),
        result_small: bool,
        tag_fail: Label,
        exit: Label,
        stats: &mut Tier2EmitStats,
    ) -> usize {
        let add = op == Tier2IntOp::Add;
        let untag = -TAG_IMMED1_SMALL as i32;
        let l = self.tier2_read_reg(lop, ARG1);
        let apply = move |e: &mut enc::Emitter, reg: Gp, src: Gp, fwd: bool| {
            if fwd == add {
                e.add_rr(reg, src)
            } else {
                e.sub_rr(reg, src)
            }
        };
        // Overflow: undo the operation on `d`, which held an operand, and exit.
        let overflow = |this: &mut Self, stats: &mut Tier2EmitStats, src: Option<Gp>, imm: i64| {
            if result_small {
                stats.subchecks_omitted += 1;
                return;
            }
            let ok = this.asm.new_label();
            this.asm.jcc(CondCode::NO, ok);
            match src {
                Some(src) => this.asm.emit(|e| apply(e, d, src, false)),
                None if add => this.asm.emit(|e| e.sub_ri(d, imm)),
                None => this.asm.emit(|e| e.add_ri(d, imm)),
            }
            this.asm.jmp(exit);
            this.asm.bind(ok);
        };

        let imm = small_const(rop)
            .map(|c| c << TAG_IMMED1_SIZE)
            .filter(|&i| fits_i32(i));
        if let Some(i) = imm {
            // The right operand is a constant, so `d` holds the left one.
            let tests = self.tier2_small_test(&[(d, lf)], tag_fail, stats);
            stats.subchecks_omitted += 1;
            if add {
                self.asm.emit(|e| e.add_ri(d, i));
            } else {
                self.asm.emit(|e| e.sub_ri(d, i));
            }
            overflow(self, stats, None, i);
            return tests;
        }

        let r = self.tier2_read_reg(rop, ARG2);
        if add && result_small {
            // After the tag tests, a proved-small sum overwrites its operand with one LEA.
            let tests = self.tier2_small_test(&[(l, lf), (r, rf)], tag_fail, stats);
            self.asm
                .emit(|e| e.lea(d, Mem::base_index(l, r, 0, untag, 8)));
            stats.subchecks_omitted += 1;
            return tests;
        }
        // The operand `d` holds and the one applied to it untagged: `-` updates its left
        // operand, `+` either.
        let (other, acc_f, other_f) = if d == l { (r, lf, rf) } else { (l, rf, lf) };
        let mut tests = self.tier2_small_test(&[(d, acc_f)], tag_fail, stats);
        self.asm
            .emit(|e| e.lea(TMP1, Mem::base_disp(other, untag, 8)));
        if other_f.always_small() {
            stats.subchecks_omitted += 1;
        } else {
            self.asm
                .emit(|e| e.test_ri(TMP1.r8(), i64::from(TAG_IMMED1_MASK as u8)));
            self.asm.jcc(CondCode::NE, tag_fail);
            tests += 1;
        }
        self.asm.emit(|e| apply(e, d, TMP1, true));
        overflow(self, stats, Some(TMP1), 0);
        tests
    }

    /// Shift of the tagged small in `l` by the constant `c`, result in `RET`.
    fn tier2_shift_const(
        &mut self,
        op: Tier2IntOp,
        l: Gp,
        c: i64,
        result_small: bool,
        exit: Label,
        stats: &mut Tier2EmitStats,
    ) {
        if op == Tier2IntOp::Bsr {
            // (x << 4 | 15) >> n keeps floor(x / 2^n) above the tag bits.
            self.asm.emit(|e| e.mov_rr(RET, l));
            self.asm.emit(|e| e.sar_ri(RET, c));
            self.asm.emit(|e| e.or_ri(RET, TAG_IMMED1_SMALL));
            return;
        }
        if result_small {
            stats.subchecks_omitted += 1;
            self.asm
                .emit(|e| e.lea(RET, Mem::base_disp(l, -TAG_IMMED1_SMALL as i32, 8)));
            self.asm.emit(|e| e.shl_ri(RET, c));
            self.asm.emit(|e| e.or_ri(RET, TAG_IMMED1_SMALL));
            return;
        }
        if c > PRODUCT_COUNT_MAX {
            self.asm.emit(|e| e.mov_rr(ARG1, l));
            self.asm.emit(|e| e.mov_ri(enc::RCX.r32(), c));
            self.tier2_shift(op, false, exit, stats);
            return;
        }
        let tags = (TAG_IMMED1_SMALL << c) - TAG_IMMED1_SMALL;
        // The product of the tagged word and 2^c overflows exactly when the shift loses value
        // bits (the tag is below them on either side of zero), and unlike `shl` it sets the
        // overflow flag then: no shift back to compare.
        self.asm.emit(|e| e.imul_rri(RET, l, 1 << c));
        self.asm.jcc(CondCode::O, exit);
        self.asm
            .emit(|e| e.lea(RET, Mem::base_disp(RET, -tags as i32, 8)));
    }

    /// Shift of the tagged small in `ARG1` by `cl`, result in `RET`.
    fn tier2_shift(
        &mut self,
        op: Tier2IntOp,
        result_small: bool,
        exit: Label,
        stats: &mut Tier2EmitStats,
    ) {
        self.asm.emit(|e| e.mov_rr(RET, ARG1));
        if op == Tier2IntOp::Bsr {
            self.asm.emit(|e| e.sar_rr(RET, enc::CL));
            self.asm.emit(|e| e.or_ri(RET, TAG_IMMED1_SMALL));
            return;
        }
        self.asm.emit(|e| e.and_ri(RET, !TAG_IMMED1_MASK));
        if result_small {
            stats.subchecks_omitted += 1;
            self.asm.emit(|e| e.shl_rr(RET, enc::CL));
        } else {
            // The result is small iff shifting back restores the operand.
            self.asm.emit(|e| e.mov_rr(ARG2, RET));
            self.asm.emit(|e| e.shl_rr(RET, enc::CL));
            self.asm.emit(|e| e.mov_rr(TMP1, RET));
            self.asm.emit(|e| e.sar_rr(TMP1, enc::CL));
            self.asm.emit(|e| e.cmp_rr(TMP1, ARG2));
            self.asm.jcc(CondCode::NE, exit);
        }
        self.asm.emit(|e| e.or_ri(RET, TAG_IMMED1_SMALL));
    }

    /// Emits `dst := lhs * rhs + addend` on small integers (`i_mul_add`; `X * Y` is
    /// `i_mul_add` with a zero addend). Returns the number of tag tests emitted.
    // Port of erts/emulator/beam/jit/x86/instr_arith.cpp:497-680 (emit_i_mul_add),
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
        let rconst = small_const(rhs.0)
            .map(|c| c << TAG_IMMED1_SIZE)
            .filter(|&i| fits_i32(i) && small_const(lhs.0).is_none());
        let aconst = small_const(addend.0);
        self.tier2_arith_load(ARG1, lhs.0);
        let mut regs = [(ARG1, lhs.1); 3];
        let mut n = 1;
        if rconst.is_none() {
            self.tier2_arith_load(ARG2, rhs.0);
            regs[n] = (ARG2, rhs.1);
            n += 1;
        } else {
            stats.subchecks_omitted += 1;
        }
        if aconst.is_none() {
            self.tier2_arith_load(enc::RCX, addend.0);
            regs[n] = (enc::RCX, addend.1);
            n += 1;
        } else {
            stats.subchecks_omitted += 1;
        }
        let tests = self.tier2_small_test(&regs[..n], exit, stats);
        self.asm.emit(|e| e.mov_rr(RET, ARG1));
        self.asm.emit(|e| e.sar_ri(RET, TAG_IMMED1_SIZE));
        match rconst {
            Some(i) => self.asm.emit(|e| e.imul_rri(RET, RET, i)),
            None => {
                self.asm.emit(|e| e.and_ri(ARG2, !TAG_IMMED1_MASK));
                self.asm.emit(|e| e.imul_rr(RET, ARG2));
            }
        }
        if !result_small {
            self.asm.jcc(CondCode::O, exit);
        }
        // RET is (x * y) << 4 with a zero tag; adding the tagged addend sets the tag.
        match aconst {
            Some(0) => self.asm.emit(|e| e.or_ri(RET, TAG_IMMED1_SMALL)),
            Some(c) if fits_i32(tagged(c)) => self.asm.emit(|e| e.add_ri(RET, tagged(c))),
            Some(c) => {
                self.asm.mov_imm(enc::RCX, tagged(c) as u64);
                self.asm.emit(|e| e.add_rr(RET, enc::RCX));
            }
            None => self.asm.emit(|e| e.add_rr(RET, enc::RCX)),
        }
        if aconst != Some(0) {
            if result_small {
                stats.subchecks_omitted += 1;
            } else {
                self.asm.jcc(CondCode::O, exit);
            }
        } else if result_small {
            stats.subchecks_omitted += 1;
        }
        self.tier2_store(dst, RET);
        tests
    }

    /// Emits `dst := <op> src` on a small integer. Returns the number of tag tests emitted.
    // Port of erts/emulator/beam/jit/x86/instr_arith.cpp (emit_i_unary_minus, emit_i_bnot),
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
        self.tier2_arith_load(ARG1, src.0);
        let tag_fail = non_small_badarith.unwrap_or(exit);
        let tests = self.tier2_small_test(&[(ARG1, src.1)], tag_fail, stats);
        match op {
            Tier2IntUnaryOp::Neg => {
                // 15 - (x << 4 | 15) & ~15 = (-x) << 4 | 15; only MIN_SMALL overflows.
                self.asm.emit(|e| e.mov_ri(RET.r32(), TAG_IMMED1_SMALL));
                self.asm.emit(|e| e.and_ri(ARG1, !TAG_IMMED1_MASK));
                self.asm.emit(|e| e.sub_rr(RET, ARG1));
                if result_small {
                    stats.subchecks_omitted += 1;
                } else {
                    self.asm.jcc(CondCode::O, exit);
                }
            }
            Tier2IntUnaryOp::Bnot => {
                self.asm.emit(|e| e.mov_rr(RET, ARG1));
                self.asm.emit(|e| e.not_r(RET));
                self.asm.emit(|e| e.or_ri(RET, TAG_IMMED1_SMALL));
            }
        }
        self.tier2_store(dst, RET);
        tests
    }

    /// Cold non-small dispatch stub for body-context arithmetic: if any operand is neither a small
    /// integer nor a boxed term (i.e. atom, nil, pid, port, or cons), it can never be a bignum or
    /// float and jumps to `raise` (`badarith`); otherwise at least one operand is boxed, so it
    /// jumps to `exit` for baseline bignum/float handling.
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
            // Only `TMP1`: the exit this stub may take reads values from any value register. The
            // primary tag is the low two of the four bits kept.
            let next = self.asm.a.new_label();
            self.tier2_arith_load(TMP1, arg);
            self.asm.emit(|e| e.and_ri(TMP1.r32(), TAG_IMMED1_MASK));
            self.asm.emit(|e| e.cmp_ri(TMP1.r32(), TAG_IMMED1_SMALL));
            self.asm.short_jcc(CondCode::E, next);
            self.asm
                .emit(|e| e.and_ri(TMP1.r32(), i64::from(TAG_PRIMARY_MASK)));
            self.asm
                .emit(|e| e.cmp_ri(TMP1.r32(), i64::from(TAG_PRIMARY_BOXED)));
            self.asm.jcc(CondCode::NE, raise);
            self.asm.bind(next);
        }
        self.asm.jmp(exit);
    }

    /// Cold `badarith` raise stub for a binary arithmetic op. Commits `pending_heap` to `HTOP`,
    /// populates `x0`/`x1` without clobbering, sets `c_p->freason = EXC_BADARITH` and raises
    /// with the operator's `ErtsCodeMfa` at `baseline_pc`, the CP-aligned address of the
    /// faulting instruction in its module's code, as a baseline instruction raises with its own
    /// label: no region PC reaches `handle_error`, `c_p->i` or a saved stack trace.
    // Port of erts/emulator/beam/jit/x86/instr_arith.cpp (the badarith error path) and
    // beam_asm_global.cpp (BeamModuleAssembler::emit_raise_exception(Label I, const ErtsCodeMFA
    // *)), OTP-29.1.1.
    pub fn emit_tier2_raise_int_badarith(
        &mut self,
        op: Tier2IntOp,
        lhs: Tier2Operand,
        rhs: Tier2Operand,
        pending_heap: i32,
        baseline_pc: usize,
    ) {
        let mfa: &'static ErtsCodeMfa = match op {
            Tier2IntOp::Add => &PLUS_MFA,
            Tier2IntOp::Sub => &MINUS_MFA,
            Tier2IntOp::Mul => &TIMES_MFA,
            Tier2IntOp::IntDiv => &DIV_MFA,
            Tier2IntOp::Rem => &REM_MFA,
            Tier2IntOp::Band => &BAND_MFA,
            Tier2IntOp::Bor => &BOR_MFA,
            Tier2IntOp::Bxor => &BXOR_MFA,
            Tier2IntOp::Bsl => &BSL_MFA,
            Tier2IntOp::Bsr => &BSR_MFA,
        };
        if pending_heap > 0 {
            self.asm.emit(|e| e.add_ri(HTOP, i64::from(pending_heap)));
        }
        // The operands may be in any value register or in the slots written: one parallel move.
        self.emit_tier2_parallel_moves(&[
            (Tier2Loc::Home(super::Tier2Home::X(0)), lhs),
            (Tier2Loc::Home(super::Tier2Home::X(1)), rhs),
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
            Tier2IntUnaryOp::Neg => &UNARY_MINUS_MFA,
            Tier2IntUnaryOp::Bnot => &BNOT_MFA,
        };
        if pending_heap > 0 {
            self.asm.emit(|e| e.add_ri(HTOP, i64::from(pending_heap)));
        }
        self.emit_tier2_move(Tier2Loc::Home(super::Tier2Home::X(0)), src);
        self.tier2_arith_raise(mfa, baseline_pc);
    }

    /// `c_p->freason = EXC_BADARITH`, then `emit_raise_exception(I, mfa)` with `I` the
    /// baseline instruction's address: a faked call frame whose return address is `I`, and a
    /// jump to `raise_exception_shared`.
    // Port of erts/emulator/beam/jit/x86/beam_asm_global.cpp:273-301
    // (BeamModuleAssembler::emit_raise_exception(Label I / x86::Gp I, const ErtsCodeMFA *)),
    // OTP-29.1.1.
    fn tier2_arith_raise(&mut self, mfa: &'static ErtsCodeMfa, baseline_pc: usize) {
        self.asm
            .emit(|e| e.mov_mi(process_ref(process::FREASON, 8), EXC_BADARITH as i64));
        self.asm.mov_imm(ARG2, baseline_pc as u64);
        self.emit_raise_exception_gp(ARG2, Some(mfa));
    }
}
