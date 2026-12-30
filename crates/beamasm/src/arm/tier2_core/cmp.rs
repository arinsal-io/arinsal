//! Beyond erts: AArch64 comparison emitters (`IsEqExact`/`IsNeExact`/`IsEq`/`IsNe`/`IsLt`/`IsGe`,
//! `min`/`max`) for `tier2_core`, the arm side of `x86/tier2_core/cmp.rs`.
//!
//! The instruction forms are erts' arm BeamAsm ones. Operands are read in place (a value
//! register or a register-backed X register) or through a scratch; the fast paths of `=:=`,
//! `=/=` and of two words write only `TMP1`/`TMP2`/`SUPER_TMP`, never a value register. A slow
//! path that calls `eq` or a shared fragment spills the value registers it is given to their
//! homes and reloads them after the call, so the values live across the comparison stay in
//! their registers on the fast path.
// Anchors: erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_eq_exact, emit_is_ne_exact,
// emit_is_eq, emit_is_ne, emit_is_lt, emit_is_ge, emit_arith_compare_shared),
// erts/emulator/beam/jit/arm/beam_asm.hpp (emit_is_unequal_based_on_tags,
// emit_are_both_immediate), erts/emulator/beam/jit/arm/instr_guard_bifs.cpp
// (emit_bif_min_max), OTP-29.1.1.

use super::{
    ARG1, ARG2, TAG_IMMED1_MASK, TAG_IMMED1_SIZE, TAG_IMMED1_SMALL, TAG_PRIMARY_BOXED,
    TAG_PRIMARY_MASK, Tier2Clobber, Tier2EmitStats, Tier2Fact, Tier2Held, Tier2Loc, Tier2Operand,
    Tier2Test,
};
use crate::arm::beam_asm::{SCHEDULER_REGS, TMP1, TMP2, tmp_mem_ref};
use crate::arm::beam_asm_global::GlobalLabels;
use crate::arm::module::BeamModuleAssembler;
use crate::common::types::type_id;
use crate::rt::{self, addr};
use crate::{Update, emit_enter_runtime, emit_leave_runtime};
use arinsal_a64::buf::Label;
use arinsal_a64::enc::{Cond, Gpr, Shift, Shifted};
use arinsal_term::{MAX_SMALL, MIN_SMALL};

/// `TAG_PRIMARY_IMMED1`: both primary tag bits set.
const TAG_PRIMARY_IMMED1: u64 = TAG_PRIMARY_MASK;
/// `NEG_BIG_SUBTAG - POS_BIG_SUBTAG == 1 << 2`: the header bit of a negative bignum.
const NEG_BIG_BIT: u8 = 2;
/// X registers a runtime call from region code keeps (X4/X5 live in caller-saved registers).
const LIVE_XREGS: usize = 6;

/// A plain register operand of a shifted-register instruction.
const fn reg(r: Gpr) -> Shifted {
    Shifted {
        reg: r,
        shift: Shift::Lsl,
        amount: 0,
    }
}

/// Whether `is_lt` on operands with these facts compares inline only (the shapes of
/// [`BeamModuleAssembler::emit_tier2_is_lt`] that never reach `arith_compare_shared`).
fn is_lt_inline(xf: Tier2Fact, yf: Tier2Fact) -> bool {
    let int = |f: Tier2Fact| f.exact_type(type_id::INTEGER);
    (xf.always_small() && yf.always_small())
        || (xf.always_small()
            && int(yf)
            && (yf.min.is_some_and(|m| m >= MIN_SMALL) || yf.max.is_some_and(|m| m <= MAX_SMALL)))
        || (int(xf)
            && yf.always_small()
            && (xf.min.is_some_and(|m| m >= MIN_SMALL) || xf.max.is_some_and(|m| m <= MAX_SMALL)))
}

/// Whether `is_ge` on operands with these facts compares inline only (the shapes of
/// [`BeamModuleAssembler::emit_tier2_is_ge`] that never reach `arith_compare_shared`).
fn is_ge_inline(xf: Tier2Fact, yf: Tier2Fact) -> bool {
    let int = |f: Tier2Fact| f.exact_type(type_id::INTEGER);
    is_lt_inline(xf, yf) || (int(xf) && yf.always_small()) || (xf.always_small() && int(yf))
}

/// The value registers the comparison emitters write for `test` on `args`: `=:=`, `=/=` and
/// the shapes that only compare two words none (they read their operands in place or through
/// `TMP1`/`TMP2`, constants included), the others their scratch (`ARG1`/`ARG2` for operands
/// kept in memory). None declares a call: each calls `eq` or `arith_compare_shared` only on its
/// slow path and spills the value registers it is given to their homes around that call.
pub(super) fn compare_clobber(test: Tier2Test, args: &[(Tier2Operand, Tier2Fact)]) -> Tier2Clobber {
    let (xf, yf) = (args[0].1, args[1].1);
    let words_only = match test {
        Tier2Test::IsEqExact | Tier2Test::IsNeExact => true,
        Tier2Test::IsEq | Tier2Test::IsNe => xf.always_immediate() && yf.always_immediate(),
        Tier2Test::IsLt | Tier2Test::IsGe => xf.always_small() && yf.always_small(),
        _ => false,
    };
    if words_only {
        Tier2Clobber::NONE
    } else {
        Tier2Clobber::SCRATCH
    }
}

/// The value registers [`BeamModuleAssembler::emit_tier2_min_max`] writes on its inline path.
pub fn tier2_min_max_clobber(lf: Tier2Fact, rf: Tier2Fact) -> Tier2Clobber {
    if lf.always_small() && rf.always_small() {
        Tier2Clobber::NONE
    } else {
        Tier2Clobber::SCRATCH
    }
}

impl BeamModuleAssembler {
    /// The slow-path call of a comparison to a shared fragment that takes its operands in
    /// `ARG1`/`ARG2` and returns its result in the flags, with the value registers `held`
    /// spilled to their homes around it. `x` and `y` are the registers the operands were read
    /// into; the reloads keep the flags.
    fn tier2_cmp_slow_fragment_call(
        &mut self,
        fragment: GlobalLabels,
        held: &[Tier2Held],
        x: Gpr,
        y: Gpr,
    ) {
        self.tier2_spill_held(held);
        self.emit_tier2_parallel_moves(&[
            (Tier2Loc::Reg(ARG1), Tier2Operand::Reg(x)),
            (Tier2Loc::Reg(ARG2), Tier2Operand::Reg(y)),
        ]);
        self.tier2_fragment_call(fragment);
        self.tier2_reload_held(held);
    }

    /// `cmp x, y` of two words, writing no value register: an operand in a register against
    /// an immediate (`cmp_signed`, through `SUPER_TMP` when it does not encode) or against the
    /// other operand, an operand in memory or a constant through `TMP1`/`TMP2`. Returns `true`
    /// when the encoded comparison is `y` against `x`.
    fn tier2_cmp_words(&mut self, x: Tier2Operand, y: Tier2Operand) -> bool {
        use Tier2Operand::{Home, Immed, Reg};
        match (x, y) {
            (Home(_) | Reg(_), Immed(w)) => {
                let xr = self.tier2_read_reg(x, TMP1);
                self.cmp_signed(xr, w as i64);
                false
            }
            (Immed(w), Home(_) | Reg(_)) => {
                let yr = self.tier2_read_reg(y, TMP1);
                self.cmp_signed(yr, w as i64);
                true
            }
            _ => {
                let xr = self.tier2_read_reg(x, TMP1);
                let yr = self.tier2_read_reg(y, TMP2);
                self.code.emit(|e| e.cmp_reg(xr, yr, Shift::Lsl, 0));
                false
            }
        }
    }

    /// `TMP1 := x | y` (the tag bits of both words).
    fn tier2_cmp_or_words(&mut self, x: Tier2Operand, y: Tier2Operand) {
        let xr = self.tier2_read_reg(x, TMP1);
        let yr = self.tier2_read_reg(y, TMP2);
        self.code.emit(|e| e.orr_reg(TMP1, xr, reg(yr)));
    }

    /// Branches to `unequal` when the tags alone tell the two terms apart.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1900-1939
    // (emit_is_unequal_based_on_tags), on operands read in place or through `TMP1`/`TMP2`.
    fn tier2_cmp_unequal_based_on_tags(
        &mut self,
        unequal: Label,
        (x, f1): (Tier2Operand, Tier2Fact),
        (y, f2): (Tier2Operand, Tier2Fact),
    ) {
        if f1.always_boxed() {
            let r = self.tier2_read_reg(y, TMP1);
            return self.code.tbnz(r, 0, unequal);
        }
        if f2.always_boxed() {
            let r = self.tier2_read_reg(x, TMP1);
            return self.code.tbnz(r, 0, unequal);
        }
        if f1.exact_type(type_id::CONS) {
            let r = self.tier2_read_reg(y, TMP1);
            return self.code.tbnz(r, 1, unequal);
        }
        if f2.exact_type(type_id::CONS) {
            let r = self.tier2_read_reg(x, TMP1);
            return self.code.tbnz(r, 1, unequal);
        }
        self.tier2_cmp_or_words(x, y);
        if f1.never_one_of(type_id::CONS) || f2.never_one_of(type_id::CONS) {
            return self.code.tbnz(TMP1, 0, unequal);
        }
        // Beyond erts: it asks for ALWAYS_BOXED here, and takes two equal integers beyond the small
        // ones for unequal when a type is a list or an integer.
        if f1.never_one_of(type_id::MAYBE_BOXED) || f2.never_one_of(type_id::MAYBE_BOXED) {
            return self.code.tbnz(TMP1, 1, unequal);
        }
        // TMP1 is now TAG_PRIMARY_IMMED1 if either word or both are immediates, or if one is a
        // list and the other boxed.
        self.code.emit(|e| {
            e.and_imm(TMP1, TMP1, TAG_PRIMARY_MASK)?;
            e.cmp_imm(TMP1, TAG_PRIMARY_IMMED1 as u16, false)
        });
        self.code.b_cond(Cond::Eq, unequal);
    }

    /// Sets the Z flag when both words are immediates.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1941-1956 (emit_are_both_immediate).
    fn tier2_cmp_are_both_immediate(&mut self, f1: Tier2Fact, reg1: Gpr, f2: Tier2Fact, reg2: Gpr) {
        self.code.emit(|e| {
            if f1.always_immediate() {
                e.and_imm(TMP1, reg2, TAG_PRIMARY_MASK)?;
            } else if f2.always_immediate() {
                e.and_imm(TMP1, reg1, TAG_PRIMARY_MASK)?;
            } else {
                e.and_reg(TMP1, reg1, reg(reg2))?;
                e.and_imm(TMP1, TMP1, TAG_PRIMARY_MASK)?;
            }
            e.cmp_imm(TMP1, TAG_PRIMARY_IMMED1 as u16, false)
        });
    }

    /// `=:=` (`invert == false`) or `=/=`: falls through when the test holds, else jumps to
    /// `fail`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1751-1898 (emit_is_eq_exact) and
    // :1900-2053 (emit_is_ne_exact), OTP-29.1.1.
    pub(super) fn emit_tier2_eq_exact(
        &mut self,
        lhs: (Tier2Operand, Tier2Fact),
        rhs: (Tier2Operand, Tier2Fact),
        fail: Label,
        invert: bool,
        held: &[Tier2Held],
        stats: &mut Tier2EmitStats,
    ) {
        let ((x, xf), (y, yf)) = (lhs, rhs);
        let fail_cc = if invert { Cond::Eq } else { Cond::Ne };
        if xf.always_immediate() || yf.always_immediate() {
            stats.subchecks_omitted += 1;
            self.tier2_cmp_words(x, y);
            self.code.b_cond(fail_cc, fail);
            return;
        }

        let next = self.code.new_label();
        self.tier2_cmp_words(x, y);
        self.code.b_cond(Cond::Eq, if invert { fail } else { next });

        let unequal_target = if invert { next } else { fail };
        if xf.exact_type(type_id::INTEGER) && yf.exact_type(type_id::INTEGER) {
            // A small on either side: the terms differ.
            self.tier2_cmp_or_words(x, y);
            self.code.tbnz(TMP1, 0, unequal_target);
        } else if !xf.always_same_types(yf) {
            self.tier2_cmp_unequal_based_on_tags(unequal_target, (x, xf), (y, yf));
        } else {
            stats.subchecks_omitted += 1;
        }

        // Both operands are pointers with the same tag: a deeper comparison, with the value
        // registers spilled to their homes around it.
        let args = [(Tier2Loc::Reg(ARG1), x), (Tier2Loc::Reg(ARG2), y)];
        self.tier2_spill_held(held);
        self.emit_tier2_parallel_moves(&args);
        if xf.always_one_of(type_id::INTEGER | type_id::FLOAT)
            || yf.always_one_of(type_id::INTEGER | type_id::FLOAT)
        {
            stats.subchecks_omitted += 1;
            // The fragment's result is in the Z flag, which the reloads keep.
            self.tier2_fragment_call(GlobalLabels::IsEqExactShallowBoxedShared);
            self.tier2_reload_held(held);
            self.code.b_cond(fail_cc, fail);
        } else {
            emit_enter_runtime(&mut self.code, LIVE_XREGS, Update::NONE);
            self.fragment_call(addr(rt::eq as *const ()));
            // `eq` returns an `int`; the flags survive leaving the runtime and the reloads.
            self.code.emit(|e| e.cmp_imm(Gpr::w(0), 0, false));
            emit_leave_runtime(&mut self.code, LIVE_XREGS, Update::NONE);
            self.tier2_reload_held(held);
            self.code
                .b_cond(if invert { Cond::Ne } else { Cond::Eq }, fail);
        }
        self.code.bind(next);
    }

    /// `==` (`invert == false`) or `/=`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2055-2105 (emit_is_eq, emit_is_ne),
    // OTP-29.1.1.
    pub(super) fn emit_tier2_arith_eq(
        &mut self,
        lhs: (Tier2Operand, Tier2Fact),
        rhs: (Tier2Operand, Tier2Fact),
        fail: Label,
        invert: bool,
        held: &[Tier2Held],
        stats: &mut Tier2EmitStats,
    ) {
        let ((x, xf), (y, yf)) = (lhs, rhs);
        let fail_cc = if invert { Cond::Eq } else { Cond::Ne };
        if xf.always_immediate() && yf.always_immediate() {
            stats.subchecks_omitted += 1;
            self.tier2_cmp_words(x, y);
            self.code.b_cond(fail_cc, fail);
            return;
        }
        let next = self.code.new_label();
        let xr = self.tier2_read_reg(x, ARG1);
        let yr = self.tier2_read_reg(y, ARG2);
        self.code.emit(|e| e.cmp_reg(xr, yr, Shift::Lsl, 0));
        self.code.b_cond(Cond::Eq, if invert { fail } else { next });
        if xf.always_one_of(type_id::CONS | type_id::ALWAYS_BOXED)
            || yf.always_one_of(type_id::CONS | type_id::ALWAYS_BOXED)
        {
            stats.subchecks_omitted += 1;
        } else {
            // Two different immediates are never equal.
            self.tier2_cmp_are_both_immediate(xf, xr, yf, yr);
            self.code.b_cond(Cond::Eq, if invert { next } else { fail });
        }
        debug_assert!(!(xf.always_immediate() && yf.always_immediate()));
        self.tier2_cmp_slow_fragment_call(GlobalLabels::ArithCompareShared, held, xr, yr);
        self.code.b_cond(fail_cc, fail);
        self.code.bind(next);
    }

    /// `<`: falls through when `lhs < rhs`, else jumps to `fail`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2179-2291 (emit_is_lt), OTP-29.1.1.
    pub(super) fn emit_tier2_is_lt(
        &mut self,
        lhs: (Tier2Operand, Tier2Fact),
        rhs: (Tier2Operand, Tier2Fact),
        fail: Label,
        held: &[Tier2Held],
        stats: &mut Tier2EmitStats,
    ) {
        let ((x, xf), (y, yf)) = (lhs, rhs);
        if xf.always_small() && yf.always_small() {
            stats.subchecks_omitted += 1;
            let swapped = self.tier2_cmp_words(x, y);
            self.code
                .b_cond(if swapped { Cond::Le } else { Cond::Ge }, fail);
            return;
        }

        let int = |f: Tier2Fact| f.exact_type(type_id::INTEGER);
        let xr = self.tier2_read_reg(x, ARG1);
        let yr = self.tier2_read_reg(y, ARG2);
        let next = self.code.new_label();

        if xf.always_small() && int(yf) && yf.min.is_some_and(|m| m >= MIN_SMALL) {
            // A bignum right-hand side is larger: the test holds.
            stats.subchecks_omitted += 1;
            self.code.tbz(yr, 0, next);
            self.code.emit(|e| e.cmp_reg(xr, yr, Shift::Lsl, 0));
            self.code.b_cond(Cond::Ge, fail);
        } else if xf.always_small() && int(yf) && yf.max.is_some_and(|m| m <= MAX_SMALL) {
            // A bignum right-hand side is smaller: the test fails.
            stats.subchecks_omitted += 1;
            self.code.tbz(yr, 0, fail);
            self.code.emit(|e| e.cmp_reg(xr, yr, Shift::Lsl, 0));
            self.code.b_cond(Cond::Ge, fail);
        } else if int(xf) && xf.min.is_some_and(|m| m >= MIN_SMALL) && yf.always_small() {
            // A bignum left-hand side is larger: the test fails.
            stats.subchecks_omitted += 1;
            self.code.tbz(xr, 0, fail);
            self.code.emit(|e| e.cmp_reg(xr, yr, Shift::Lsl, 0));
            self.code.b_cond(Cond::Ge, fail);
        } else if int(xf) && xf.max.is_some_and(|m| m <= MAX_SMALL) && yf.always_small() {
            // A bignum left-hand side is smaller: the test holds.
            stats.subchecks_omitted += 1;
            self.code.tbz(xr, 0, next);
            self.code.emit(|e| e.cmp_reg(xr, yr, Shift::Lsl, 0));
            self.code.b_cond(Cond::Ge, fail);
        } else if matches!(x, Tier2Operand::Literal(_)) || matches!(y, Tier2Operand::Literal(_)) {
            // One operand is never a small.
            let compared = self.code.new_label();
            self.code.emit(|e| e.cmp_reg(xr, yr, Shift::Lsl, 0));
            self.code.b_cond(Cond::Eq, compared);
            debug_assert!(!is_lt_inline(xf, yf));
            self.tier2_cmp_slow_fragment_call(GlobalLabels::ArithCompareShared, held, xr, yr);
            self.code.bind(compared);
            self.code.b_cond(Cond::Ge, fail);
        } else {
            self.tier2_cmp_relative(xf, xr, yf, yr, held, stats);
            debug_assert!(!is_lt_inline(xf, yf));
            self.code.b_cond(Cond::Ge, fail);
        }
        self.code.bind(next);
    }

    /// `>=`: falls through when `lhs >= rhs`, else jumps to `fail`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2293-2453 (emit_is_ge), OTP-29.1.1.
    pub(super) fn emit_tier2_is_ge(
        &mut self,
        lhs: (Tier2Operand, Tier2Fact),
        rhs: (Tier2Operand, Tier2Fact),
        fail: Label,
        held: &[Tier2Held],
        stats: &mut Tier2EmitStats,
    ) {
        let ((x, xf), (y, yf)) = (lhs, rhs);
        if xf.always_small() && yf.always_small() {
            stats.subchecks_omitted += 1;
            let swapped = self.tier2_cmp_words(x, y);
            self.code
                .b_cond(if swapped { Cond::Gt } else { Cond::Lt }, fail);
            return;
        }

        let int = |f: Tier2Fact| f.exact_type(type_id::INTEGER);
        let xr = self.tier2_read_reg(x, ARG1);
        let yr = self.tier2_read_reg(y, ARG2);
        let next = self.code.new_label();

        if xf.always_small() && int(yf) && yf.min.is_some_and(|m| m >= MIN_SMALL) {
            // A bignum right-hand side is larger: the test fails.
            stats.subchecks_omitted += 1;
            self.code.tbz(yr, 0, fail);
            self.code.emit(|e| e.cmp_reg(xr, yr, Shift::Lsl, 0));
            self.code.b_cond(Cond::Lt, fail);
        } else if xf.always_small() && int(yf) && yf.max.is_some_and(|m| m <= MAX_SMALL) {
            // A bignum right-hand side is smaller: the test holds.
            stats.subchecks_omitted += 1;
            self.code.tbz(yr, 0, next);
            self.code.emit(|e| e.cmp_reg(xr, yr, Shift::Lsl, 0));
            self.code.b_cond(Cond::Lt, fail);
        } else if int(xf) && xf.max.is_some_and(|m| m <= MAX_SMALL) && yf.always_small() {
            // A bignum left-hand side is smaller: the test fails.
            stats.subchecks_omitted += 1;
            self.code.tbz(xr, 0, fail);
            self.code.emit(|e| e.cmp_reg(xr, yr, Shift::Lsl, 0));
            self.code.b_cond(Cond::Lt, fail);
        } else if int(xf) && xf.min.is_some_and(|m| m >= MIN_SMALL) && yf.always_small() {
            // A bignum left-hand side is larger: the test holds.
            stats.subchecks_omitted += 1;
            self.code.tbz(xr, 0, next);
            self.code.emit(|e| e.cmp_reg(xr, yr, Shift::Lsl, 0));
            self.code.b_cond(Cond::Lt, fail);
        } else if int(xf) && yf.always_small() {
            // The sign of a bignum left-hand side decides.
            stats.subchecks_omitted += 1;
            let big = self.code.new_label();
            self.code.tbz(xr, 0, big);
            self.code.emit(|e| e.cmp_reg(xr, yr, Shift::Lsl, 0));
            self.code.b_cond(Cond::Ge, next);
            self.code.b(fail);
            self.code.bind(big);
            self.code
                .emit(|e| e.ldur(TMP1, xr, -(TAG_PRIMARY_BOXED as i16)));
            // Fail if the bignum is negative.
            self.code.tbnz(TMP1, NEG_BIG_BIT, fail);
        } else if xf.always_small() && int(yf) {
            // The sign of a bignum right-hand side decides.
            stats.subchecks_omitted += 1;
            let big = self.code.new_label();
            self.code.tbz(yr, 0, big);
            self.code.emit(|e| e.cmp_reg(xr, yr, Shift::Lsl, 0));
            self.code.b_cond(Cond::Ge, next);
            self.code.b(fail);
            self.code.bind(big);
            self.code
                .emit(|e| e.ldur(TMP1, yr, -(TAG_PRIMARY_BOXED as i16)));
            // Fail if the bignum is positive.
            self.code.tbz(TMP1, NEG_BIG_BIT, fail);
        } else if matches!(x, Tier2Operand::Literal(_)) || matches!(y, Tier2Operand::Literal(_)) {
            // One operand is never a small.
            debug_assert!(!is_ge_inline(xf, yf));
            self.tier2_cmp_slow_fragment_call(GlobalLabels::ArithCompareShared, held, xr, yr);
            self.code.b_cond(Cond::Lt, fail);
        } else {
            self.tier2_cmp_relative(xf, xr, yf, yr, held, stats);
            debug_assert!(!is_ge_inline(xf, yf));
            self.code.b_cond(Cond::Lt, fail);
        }
        self.code.bind(next);
    }

    /// The flags of comparing `xr` with `yr` for a relative test: inline when both are smalls,
    /// else from `arith_compare_shared`. The shared tail of `emit_is_lt` and `emit_is_ge`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2227-2290 (emit_is_lt: the
    // Integer/AlwaysBoxed and generic branches), OTP-29.1.1.
    fn tier2_cmp_relative(
        &mut self,
        xf: Tier2Fact,
        xr: Gpr,
        yf: Tier2Fact,
        yr: Gpr,
        held: &[Tier2Held],
        stats: &mut Tier2EmitStats,
    ) {
        let int_or_boxed = type_id::INTEGER | type_id::ALWAYS_BOXED;
        let compared = self.code.new_label();
        if xf.always_one_of(int_or_boxed) && yf.always_one_of(int_or_boxed) {
            // The only immediate is a small: a word that is not boxed is a small. The flags
            // are those of the first comparison or of the fragment.
            stats.subchecks_omitted += 1;
            self.code.emit(|e| e.cmp_reg(xr, yr, Shift::Lsl, 0));
            if xf.always_small() {
                self.code.tbnz(yr, 0, compared);
            } else if yf.always_small() {
                self.code.tbnz(xr, 0, compared);
            } else {
                self.code.emit(|e| e.and_reg(TMP1, xr, reg(yr)));
                self.code.tbnz(TMP1, 0, compared);
            }
        } else {
            let generic = self.code.new_label();
            if yf.always_small() {
                self.code.emit(|e| e.and_imm(TMP1, xr, TAG_IMMED1_MASK));
            } else if xf.always_small() {
                self.code.emit(|e| e.and_imm(TMP1, yr, TAG_IMMED1_MASK));
            } else {
                // Equal terms skip the generic comparison.
                self.code.emit(|e| e.cmp_reg(xr, yr, Shift::Lsl, 0));
                self.code.b_cond(Cond::Eq, compared);
                // _TAG_IMMED1_SMALL == _TAG_IMMED1_MASK.
                self.code.emit(|e| {
                    e.and_reg(TMP1, xr, reg(yr))?;
                    e.and_imm(TMP1, TMP1, TAG_IMMED1_MASK)
                });
            }
            self.code
                .emit(|e| e.cmp_imm(TMP1, TAG_IMMED1_SMALL as u16, false));
            self.code.b_cond(Cond::Ne, generic);
            self.code.emit(|e| e.cmp_reg(xr, yr, Shift::Lsl, 0));
            self.code.b(compared);
            self.code.bind(generic);
        }
        self.tier2_cmp_slow_fragment_call(GlobalLabels::ArithCompareShared, held, xr, yr);
        self.code.bind(compared);
    }
}

impl BeamModuleAssembler {
    /// `min/2` (`max == false`) or `max/2` into `dst`: small operands compare inline and select
    /// with `csel`; others go through `arith_compare_shared`, as BeamAsm does. Never exits.
    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:999-1079 (emit_bif_min_max,
    // emit_bif_max, emit_bif_min), OTP-29.1.1.
    pub fn emit_tier2_min_max(
        &mut self,
        max: bool,
        dst: Tier2Loc,
        (lhs, lf): (Tier2Operand, Tier2Fact),
        (rhs, rf): (Tier2Operand, Tier2Fact),
        held: &[Tier2Held],
        stats: &mut Tier2EmitStats,
    ) {
        if lf.always_small() && rf.always_small() {
            stats.subchecks_omitted += 1;
            return self.tier2_cmp_min_max_small(max, dst, lhs, rhs);
        }
        let generic = self.code.new_label();
        let next = self.code.new_label();
        let int_or_boxed = type_id::INTEGER | type_id::ALWAYS_BOXED;
        // The operands stay in `ARG1`/`ARG2` for the select, saved across the fragment call.
        self.tier2_load_reg(ARG2, rhs);
        self.tier2_load_reg(ARG1, lhs);

        if lf.always_one_of(int_or_boxed) && rf.always_small() {
            self.code.tbz(ARG1, 0, generic);
        } else if lf.always_small() && rf.always_one_of(int_or_boxed) {
            self.code.tbz(ARG2, 0, generic);
        } else if lf.always_one_of(int_or_boxed) && rf.always_one_of(int_or_boxed) {
            self.code.emit(|e| e.and_reg(TMP1, ARG1, reg(ARG2)));
            self.code.tbz(TMP1, 0, generic);
        } else {
            let is_small_imm = |op: Tier2Operand| matches!(op, Tier2Operand::Immed(w) if w & TAG_IMMED1_MASK == TAG_IMMED1_SMALL);
            if is_small_imm(rhs) {
                self.code.emit(|e| e.and_imm(TMP1, ARG1, TAG_IMMED1_MASK));
            } else if is_small_imm(lhs) {
                self.code.emit(|e| e.and_imm(TMP1, ARG2, TAG_IMMED1_MASK));
            } else {
                // Equal terms skip the generic comparison.
                self.code.emit(|e| e.cmp_reg(ARG1, ARG2, Shift::Lsl, 0));
                self.code.b_cond(Cond::Eq, next);
                self.code.emit(|e| {
                    e.and_reg(TMP1, ARG1, reg(ARG2))?;
                    e.and_imm(TMP1, TMP1, TAG_IMMED1_MASK)
                });
            }
            self.code
                .emit(|e| e.cmp_imm(TMP1, TAG_IMMED1_SMALL as u16, false));
            self.code.b_cond(Cond::Ne, generic);
        }

        // Both are smalls.
        self.code.emit(|e| e.cmp_reg(ARG1, ARG2, Shift::Lsl, 0));
        self.code.b(next);
        self.code.bind(generic);
        self.code.emit(|e| e.cmp_reg(ARG1, ARG2, Shift::Lsl, 0));
        self.code.b_cond(Cond::Eq, next);
        // erts loads the sources again after the call; a value register operand is not kept
        // by the call, so the operands are saved in `TMP_MEM1q`/`TMP_MEM2q` around it.
        self.tier2_spill_held(held);
        let (save1, save2) = (tmp_mem_ref(0), tmp_mem_ref(1));
        self.code.emit(|e| {
            e.str_uoff(ARG1, SCHEDULER_REGS, save1)?;
            e.str_uoff(ARG2, SCHEDULER_REGS, save2)
        });
        self.tier2_fragment_call(GlobalLabels::ArithCompareShared);
        self.code.emit(|e| {
            e.ldr_uoff(ARG1, SCHEDULER_REGS, save1)?;
            e.ldr_uoff(ARG2, SCHEDULER_REGS, save2)
        });
        self.tier2_reload_held(held);
        self.code.bind(next);
        // max: rhs when lhs < rhs; min: rhs when lhs > rhs.
        let cond = if max { Cond::Lt } else { Cond::Gt };
        self.code.emit(|e| e.csel(ARG1, ARG2, ARG1, cond));
        self.tier2_store(dst, ARG1);
    }

    /// `min`/`max` of two smalls straight into `dst`: `lhs` unless `rhs` is smaller (larger),
    /// the `cmp; csel` of [`Self::emit_tier2_min_max`]. Writes no value register but `dst`'s:
    /// the operands are read in place or through `TMP1`/`TMP2`, and `TMP1` stands in for a
    /// destination in memory.
    fn tier2_cmp_min_max_small(
        &mut self,
        max: bool,
        dst: Tier2Loc,
        lhs: Tier2Operand,
        rhs: Tier2Operand,
    ) {
        use Tier2Operand::Immed;
        if let (Immed(l), Immed(r)) = (lhs, rhs) {
            let (lv, rv) = ((l as i64) >> TAG_IMMED1_SIZE, (r as i64) >> TAG_IMMED1_SIZE);
            let take_rhs = if max { lv < rv } else { lv > rv };
            return self.emit_tier2_move(dst, if take_rhs { rhs } else { lhs });
        }
        if lhs == rhs {
            return self.emit_tier2_move(dst, lhs);
        }
        let l = self.tier2_read_reg(lhs, TMP1);
        let r = self.tier2_read_reg(rhs, TMP2);
        let d = match dst {
            Tier2Loc::Reg(d) => d,
            Tier2Loc::Home(_) => TMP1,
        };
        let cond = if max { Cond::Lt } else { Cond::Gt };
        self.code.emit(|e| {
            e.cmp_reg(l, r, Shift::Lsl, 0)?;
            e.csel(d, r, l, cond)
        });
        self.tier2_store(dst, d);
    }
}

#[cfg(test)]
mod tests {
    use super::super::Tier2Home;
    use super::*;
    use arinsal_a64::enc::Emitter;

    /// The words `f` emits into a fresh assembler.
    fn words(f: impl FnOnce(&mut BeamModuleAssembler)) -> Vec<u32> {
        let mut ba = BeamModuleAssembler::blank();
        let start = ba.tier2_offset() / 4;
        f(&mut ba);
        let end = ba.tier2_offset() / 4;
        ba.code.finish().expect("finish tier-2 code")[start..end].to_vec()
    }

    /// The words of the instructions `f` encodes.
    fn expect(
        f: impl FnOnce(&mut Emitter) -> Result<(), arinsal_a64::enc::EncodeError>,
    ) -> Vec<u32> {
        let mut e = Emitter::new();
        f(&mut e).expect("encode expectation");
        e.words
    }

    const SMALL: Tier2Fact = Tier2Fact::small(1);
    const fn small_range() -> Tier2Fact {
        Tier2Fact {
            union_bits: type_id::INTEGER,
            min: Some(0),
            max: Some(100),
            exact_tuple_arity: None,
        }
    }
    const fn imm(v: i64) -> Tier2Operand {
        Tier2Operand::Immed(((v << 4) | 0xf) as u64)
    }
    const fn xo(i: u32) -> Tier2Operand {
        Tier2Operand::Home(Tier2Home::X(i))
    }

    #[test]
    fn word_compares_read_in_place_and_swap_an_immediate_left_operand() {
        let r10 = Tier2Operand::Reg(Gpr::x(10));
        let mut stats = Tier2EmitStats::default();
        // x < 5 with x in a value register: `cmp x10, #0x5f; b.ge fail`.
        let mut ba = BeamModuleAssembler::blank();
        let fail = ba.tier2_new_label();
        let start = ba.tier2_offset() / 4;
        ba.emit_tier2_is_lt((r10, small_range()), (imm(5), SMALL), fail, &[], &mut stats);
        let end = ba.tier2_offset() / 4;
        ba.tier2_bind(fail);
        let code = ba.code.finish().unwrap();
        assert_eq!(
            code[start..start + 1],
            expect(|e| e.cmp_imm(Gpr::x(10), 0x5f, false))[..]
        );
        assert_eq!(end - start, 2);
        // b.ge: condition 10 in the low nibble of a B.cond word.
        assert_eq!(code[start + 1] & 0xff00_001f, 0x5400_000a);

        // 5 >= X1 swaps: `cmp x26, #0x5f; b.gt fail`.
        let mut ba = BeamModuleAssembler::blank();
        let fail = ba.tier2_new_label();
        let start = ba.tier2_offset() / 4;
        ba.emit_tier2_is_ge(
            (imm(5), SMALL),
            (xo(1), small_range()),
            fail,
            &[],
            &mut stats,
        );
        ba.tier2_bind(fail);
        let code = ba.code.finish().unwrap();
        assert_eq!(
            code[start],
            expect(|e| e.cmp_imm(Gpr::x(26), 0x5f, false))[0]
        );
        assert_eq!(code[start + 1] & 0xff00_001f, 0x5400_000c);
    }

    #[test]
    fn compare_clobbers_match_the_scratch_the_fast_paths_write() {
        let any = Tier2Fact::ANY;
        let lit = (Tier2Operand::Literal(0), any);
        let word = (Tier2Operand::Word(0x1234_5678_9abc), any);
        // `=:=` never writes a value register, even on two constants.
        assert_eq!(
            compare_clobber(Tier2Test::IsEqExact, &[lit, word]),
            Tier2Clobber::NONE
        );
        assert_eq!(
            compare_clobber(Tier2Test::IsLt, &[(imm(1), SMALL), (imm(2), SMALL)]),
            Tier2Clobber::NONE
        );
        assert_eq!(
            compare_clobber(Tier2Test::IsGe, &[(xo(0), any), (imm(2), SMALL)]),
            Tier2Clobber::SCRATCH
        );
        assert_eq!(
            tier2_min_max_clobber(SMALL, small_range()),
            Tier2Clobber::NONE
        );
        // Two constants compare through TMP1/TMP2 only.
        let w = words(|ba| {
            ba.tier2_cmp_words(Tier2Operand::Word(0x1_0000_0003), Tier2Operand::Literal(0));
        });
        for word in &w {
            // No instruction writes x0..x7 or x10..x13 (Rd in the low five bits, except for
            // branches and compares, which write xzr).
            let rd = word & 0x1f;
            let is_branch = word >> 24 == 0x54 || word >> 26 == 0x05;
            assert!(is_branch || ![0, 1, 2, 3, 4, 5, 6, 7, 10, 11, 12, 13].contains(&rd));
        }
    }

    #[test]
    fn small_min_max_selects_with_csel_into_the_destination() {
        let mut stats = Tier2EmitStats::default();
        // max(x10, X2) into x11: `cmp x10, x27; csel x11, x27, x10, lt`.
        assert_eq!(
            words(|ba| ba.emit_tier2_min_max(
                true,
                Tier2Loc::Reg(Gpr::x(11)),
                (Tier2Operand::Reg(Gpr::x(10)), SMALL),
                (xo(2), small_range()),
                &[],
                &mut stats,
            )),
            expect(|e| {
                e.cmp_reg(Gpr::x(10), Gpr::x(27), Shift::Lsl, 0)?;
                e.csel(Gpr::x(11), Gpr::x(27), Gpr::x(10), Cond::Lt)
            })
        );
        // min of two constants folds to a move.
        assert_eq!(
            words(|ba| ba.emit_tier2_min_max(
                false,
                Tier2Loc::Reg(Gpr::x(11)),
                (imm(7), SMALL),
                (imm(3), SMALL),
                &[],
                &mut stats,
            )),
            expect(|e| e.mov_const(Gpr::x(11), 0x3f))
        );
    }
}
