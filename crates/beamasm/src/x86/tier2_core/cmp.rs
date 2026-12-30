//! Comparison emitters (`IsEqExact`/`IsNeExact`/`IsEq`/`IsNe`/`IsLt`/`IsGe`, `min`/`max`) for
//! `tier2_core`.
// Port of erts/emulator/beam/jit/x86/instr_common.cpp:1820-2575, OTP-29.1.1.

use super::{
    TAG_HEADER_MASK, TAG_HEADER_NEG_BIG, TAG_HEADER_POS_BIG, TAG_IMMED1_MASK, TAG_IMMED1_SIZE,
    TAG_IMMED1_SMALL, Tier2Clobber, Tier2EmitStats, Tier2Fact, Tier2Held, Tier2Loc, Tier2Operand,
    Tier2Test, fits_i32,
};
use crate::common::types::type_id;
use crate::x86::beam_asm::register::{ARG1, ARG1D, ARG2, ARG2D, RET, RETB, RETD, TMP1};
use crate::x86::beam_asm::{Distance, TAG_PRIMARY_MASK, Update, emit_boxed_val};
use crate::x86::beam_asm_global::GlobalLabels;
use crate::x86::beam_asm_module::BeamModuleAssembler;
use crate::x86::rt::{addr, eq};
use arinsal_term::{MAX_SMALL, MIN_SMALL};
use arinsal_x64::buf::Label;
use arinsal_x64::enc::{CondCode, Gp};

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

/// The value registers the comparison emitters write for `test` on `args`: the shapes that
/// compare words in place none, the others their scratch. None declares a call: each calls
/// `eq`, `arith_compare_shared` or `arith_eq_shared` only on its slow path and spills the
/// value registers it is given to their homes around that call, so the values live across the
/// comparison stay in their registers on the fast path.
pub(super) fn compare_clobber(test: Tier2Test, args: &[(Tier2Operand, Tier2Fact)]) -> Tier2Clobber {
    let (xf, yf) = (args[0].1, args[1].1);
    // The shapes that only compare two words ([`BeamModuleAssembler::tier2_cmp_words`]).
    let words_only = match test {
        Tier2Test::IsEqExact | Tier2Test::IsNeExact => {
            xf.always_immediate() || yf.always_immediate()
        }
        Tier2Test::IsEq | Tier2Test::IsNe => xf.always_immediate() && yf.always_immediate(),
        Tier2Test::IsLt | Tier2Test::IsGe => xf.always_small() && yf.always_small(),
        _ => false,
    };
    let constant = |op: Tier2Operand| !matches!(op, Tier2Operand::Home(_) | Tier2Operand::Reg(_));
    let both_constant = constant(args[0].0) && constant(args[1].0);
    let eq_exact = matches!(test, Tier2Test::IsEqExact | Tier2Test::IsNeExact);
    if (words_only || eq_exact) && !both_constant {
        // `=:=` tests in place or through `TMP1` ([`BeamModuleAssembler::emit_tier2_eq_exact`]).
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
    /// Stores the stale ones of `held` (value registers live across a call made only on an
    /// operation's slow path) to their BEAM homes, the allocator's spill slots. The call itself
    /// then uses the Erlang stack as erts' JIT code does: only its return address goes below `E`,
    /// inside `S_REDZONE` (erl_vm.h); values pushed there would run into the heap top when the
    /// stack gap is the reserved minimum. Up to eight stores and reloads do not fit erts' short
    /// jumps over the call, so those jumps are long.
    fn tier2_spill_held(&mut self, held: &[Tier2Held]) {
        for h in held.iter().filter(|h| h.dirty) {
            self.asm.emit(|e| e.mov_mr(h.home.mem(8), h.reg));
        }
    }

    /// Reloads every value register of `held` from its home after the call (`mov` keeps the
    /// flags).
    fn tier2_reload_held(&mut self, held: &[Tier2Held]) {
        for h in held {
            self.asm.emit(|e| e.mov_rm(h.reg, h.home.mem(8)));
        }
    }

    /// The slow-path call of a comparison to a shared fragment that takes its operands in
    /// `ARG1`/`ARG2` and returns its result in the flags, with the value registers `held`
    /// spilled to their homes around it.
    fn tier2_slow_fragment_call(&mut self, fragment: GlobalLabels, held: &[Tier2Held]) {
        self.tier2_spill_held(held);
        self.tier2_fragment_call(fragment);
        self.tier2_reload_held(held);
    }

    /// `cmp x, y` of two words, writing no value register: a slot or value register against a
    /// 32-bit immediate or a value register directly, two slots or a constant through `TMP1`.
    /// Only two constants neither of which fits an immediate take `ARG1`/`ARG2`
    /// ([`compare_clobber`]). Returns `true` when the encoded comparison is `y` against `x`.
    fn tier2_cmp_words(&mut self, x: Tier2Operand, y: Tier2Operand) -> bool {
        use Tier2Operand::{Home, Immed, Reg};
        let imm32 = |op: Tier2Operand| match op {
            Immed(w) if fits_i32(w as i64) => Some(w as i64),
            _ => None,
        };
        match (x, y) {
            (Home(h), _) if imm32(y).is_some() => {
                let w = imm32(y).expect("immediate");
                self.asm.emit(|e| e.cmp_mi(h.mem(8), w));
                false
            }
            (Reg(r), _) if imm32(y).is_some() => {
                let w = imm32(y).expect("immediate");
                self.asm.emit(|e| e.cmp_ri(r, w));
                false
            }
            (_, Home(h)) if imm32(x).is_some() => {
                let w = imm32(x).expect("immediate");
                self.asm.emit(|e| e.cmp_mi(h.mem(8), w));
                true
            }
            (_, Reg(r)) if imm32(x).is_some() => {
                let w = imm32(x).expect("immediate");
                self.asm.emit(|e| e.cmp_ri(r, w));
                true
            }
            (Reg(xr), Reg(yr)) => {
                self.asm.emit(|e| e.cmp_rr(xr, yr));
                false
            }
            (Reg(xr), Home(h)) => {
                self.asm.emit(|e| e.cmp_rm(xr, h.mem(8)));
                false
            }
            (Home(h), Reg(yr)) => {
                self.asm.emit(|e| e.cmp_mr(h.mem(8), yr));
                false
            }
            (_, Reg(_) | Home(_)) => {
                self.tier2_load_reg(TMP1, x);
                self.tier2_cmp_reg_operand(TMP1, y);
                false
            }
            (Reg(_) | Home(_), _) => {
                self.tier2_load_reg(TMP1, y);
                self.tier2_cmp_reg_operand(TMP1, x);
                true
            }
            _ => {
                let yr = self.tier2_read_reg(y, ARG2);
                let xr = self.tier2_read_reg(x, ARG1);
                self.asm.emit(|e| e.cmp_rr(xr, yr));
                false
            }
        }
    }

    /// `cmp reg, op` for a value register or slot `op`.
    fn tier2_cmp_reg_operand(&mut self, reg: Gp, op: Tier2Operand) {
        match op {
            Tier2Operand::Reg(r) => self.asm.emit(|e| e.cmp_rr(reg, r)),
            Tier2Operand::Home(h) => self.asm.emit(|e| e.cmp_rm(reg, h.mem(8))),
            _ => unreachable!("{op:?} is a constant"),
        }
    }

    /// `TMP1 := x | y` (the tag bits of both words). A constant that does not fit an immediate
    /// is the one loaded; with two of them the second goes through `ARG2`.
    fn tier2_or_words(&mut self, x: Tier2Operand, y: Tier2Operand) {
        let in_place = |op: Tier2Operand| match op {
            Tier2Operand::Reg(_) | Tier2Operand::Home(_) => true,
            Tier2Operand::Immed(w) => fits_i32(w as i64),
            _ => false,
        };
        let (load, other) = if in_place(y) { (x, y) } else { (y, x) };
        self.tier2_load_reg(TMP1, load);
        match other {
            Tier2Operand::Reg(r) => self.asm.emit(|e| e.or_rr(TMP1, r)),
            Tier2Operand::Home(h) => self.asm.emit(|e| e.or_rm(TMP1, h.mem(8))),
            Tier2Operand::Immed(w) if fits_i32(w as i64) => {
                self.asm.emit(|e| e.or_ri(TMP1, w as i64));
            }
            // Two constants: the test declared the emitter scratch ([`compare_clobber`]).
            _ => {
                self.tier2_load_reg(ARG2, other);
                self.asm.emit(|e| e.or_rr(TMP1, ARG2));
            }
        }
    }

    // Port of erts/emulator/beam/jit/x86/beam_asm.hpp:1814-1857 (emit_is_unequal_based_on_tags), on
    // operands read in place or through `TMP1`.
    fn tier2_is_unequal_based_on_tags(
        &mut self,
        unequal: Label,
        (x, f1): (Tier2Operand, Tier2Fact),
        (y, f2): (Tier2Operand, Tier2Fact),
        dist: Distance,
    ) {
        if f1.always_boxed() {
            let r = self.tier2_read_reg(y, TMP1);
            return self.asm.emit_is_boxed(unequal, r, dist);
        }
        if f2.always_boxed() {
            let r = self.tier2_read_reg(x, TMP1);
            return self.asm.emit_is_boxed(unequal, r, dist);
        }
        if f1.exact_type(type_id::CONS) {
            let r = self.tier2_read_reg(y, TMP1);
            return self.asm.emit_is_cons(unequal, r, dist);
        }
        if f2.exact_type(type_id::CONS) {
            let r = self.tier2_read_reg(x, TMP1);
            return self.asm.emit_is_cons(unequal, r, dist);
        }
        self.tier2_or_words(x, y);
        if f1.never_one_of(type_id::CONS) || f2.never_one_of(type_id::CONS) {
            return self.asm.emit_is_boxed(unequal, TMP1, dist);
        }
        // Beyond erts: it asks for ALWAYS_BOXED here, and takes two equal integers beyond the small
        // ones for unequal when a type is a list or an integer.
        if f1.never_one_of(type_id::MAYBE_BOXED) || f2.never_one_of(type_id::MAYBE_BOXED) {
            return self.asm.emit_is_cons(unequal, TMP1, dist);
        }
        self.asm
            .emit(|e| e.and_ri(TMP1.r8(), i64::from(TAG_PRIMARY_MASK)));
        self.asm
            .emit(|e| e.cmp_ri(TMP1.r8(), i64::from(TAG_PRIMARY_MASK)));
        self.asm.jcc_dist(CondCode::E, unequal, dist);
    }

    // Port of erts/emulator/beam/jit/x86/beam_asm.hpp:1859-1882 (emit_are_both_immediate).
    fn tier2_are_both_immediate(&mut self, f1: Tier2Fact, reg1: Gp, f2: Tier2Fact, reg2: Gp) {
        if f1.always_immediate() {
            self.asm.emit(|e| e.mov_rr(RETD, reg2.r32()));
        } else if f2.always_immediate() {
            self.asm.emit(|e| e.mov_rr(RETD, reg1.r32()));
        } else {
            self.asm.emit(|e| e.mov_rr(RETD, reg1.r32()));
            self.asm.emit(|e| e.and_rr(RETD, reg2.r32()));
        }
        self.asm
            .emit(|e| e.and_ri(RETB, i64::from(TAG_PRIMARY_MASK)));
        self.asm
            .emit(|e| e.cmp_ri(RETB, i64::from(TAG_PRIMARY_MASK)));
    }

    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1820-2178 (emit_is_eq/ne_exact).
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
        let fail_cc = if invert { CondCode::E } else { CondCode::NE };
        if xf.always_immediate() || yf.always_immediate() {
            stats.subchecks_omitted += 1;
            self.tier2_cmp_words(x, y);
            self.asm.jcc(fail_cc, fail);
            return;
        }

        // Both operands are read in place (or through `TMP1`); only the call of the slow path takes
        // them in `ARG1`/`ARG2`, with every value register it is given spilled to its home around
        // it.
        let next = self.asm.new_label();
        self.tier2_cmp_words(x, y);
        if invert {
            self.asm.jcc(CondCode::E, fail);
        } else {
            self.asm.jcc(CondCode::E, next);
        }

        let unequal_target = if invert { next } else { fail };
        let unequal_dist = Distance::Long;
        if xf.exact_type(type_id::INTEGER) && yf.exact_type(type_id::INTEGER) {
            self.tier2_or_words(x, y);
            self.asm.emit_test_boxed(TMP1);
            self.asm
                .jcc_dist(CondCode::NE, unequal_target, unequal_dist);
        } else if !xf.always_same_types(yf) {
            self.tier2_is_unequal_based_on_tags(unequal_target, (x, xf), (y, yf), unequal_dist);
        } else {
            stats.subchecks_omitted += 1;
        }

        let args = [(Tier2Loc::Reg(ARG1), x), (Tier2Loc::Reg(ARG2), y)];
        if xf.always_one_of(type_id::INTEGER | type_id::FLOAT)
            || yf.always_one_of(type_id::INTEGER | type_id::FLOAT)
        {
            stats.subchecks_omitted += 1;
            debug_assert!(!(xf.always_immediate() || yf.always_immediate()));
            // The fragment's result is in the flags, which the reloads keep.
            self.tier2_spill_held(held);
            self.emit_tier2_parallel_moves(&args);
            self.tier2_fragment_call(GlobalLabels::IsEqExactShallowBoxedShared);
            self.tier2_reload_held(held);
            self.asm.jcc(fail_cc, fail);
        } else {
            // As erts' `emit_is_eq_exact`, the arguments are loaded while `E` still addresses
            // the Erlang stack (a `y` home is read through it), then the runtime is entered.
            self.tier2_spill_held(held);
            self.emit_tier2_parallel_moves(&args);
            self.asm.emit_enter_runtime(Update::NONE);
            self.asm.runtime_call(addr(eq as *const ()));
            // Leaving the runtime and the reloads keep the flags.
            self.asm.emit(|e| e.test_rr(RETD, RETD));
            self.asm.emit_leave_runtime(Update::NONE);
            self.tier2_reload_held(held);
            self.asm
                .jcc(if invert { CondCode::NE } else { CondCode::E }, fail);
        }
        self.asm.bind(next);
    }

    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2181-2219 (emit_is_eq/ne).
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
        let fail_cc = if invert { CondCode::E } else { CondCode::NE };
        if xf.always_immediate() && yf.always_immediate() {
            stats.subchecks_omitted += 1;
            self.tier2_cmp_words(x, y);
            self.asm.jcc(fail_cc, fail);
            return;
        }
        let next = self.asm.new_label();
        self.tier2_load_reg(ARG2, y);
        self.tier2_load_reg(ARG1, x);
        self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
        if invert {
            self.asm.jcc(CondCode::E, fail);
        } else {
            self.asm.jcc(CondCode::E, next);
        }
        if xf.always_one_of(type_id::CONS | type_id::ALWAYS_BOXED)
            || yf.always_one_of(type_id::CONS | type_id::ALWAYS_BOXED)
        {
            stats.subchecks_omitted += 1;
        } else {
            self.tier2_are_both_immediate(xf, ARG1, yf, ARG2);
            if invert {
                self.asm.jcc(CondCode::E, next);
            } else {
                self.asm.jcc(CondCode::E, fail);
            }
        }
        debug_assert!(!(xf.always_immediate() && yf.always_immediate()));
        self.tier2_slow_fragment_call(GlobalLabels::ArithEqShared, held);
        self.asm.jcc(fail_cc, fail);
        self.asm.bind(next);
    }

    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2321-2416 (emit_is_lt).
    pub(super) fn emit_tier2_is_lt(
        &mut self,
        lhs: (Tier2Operand, Tier2Fact),
        rhs: (Tier2Operand, Tier2Fact),
        fail: Label,
        held: &[Tier2Held],
        stats: &mut Tier2EmitStats,
    ) {
        let ((x, xf), (y, yf)) = (lhs, rhs);
        let both_small = xf.always_small() && yf.always_small();
        if both_small {
            stats.subchecks_omitted += 1;
            let swapped = self.tier2_cmp_words(x, y);
            self.asm
                .jcc(if swapped { CondCode::LE } else { CondCode::GE }, fail);
            return;
        }

        let generic = self.asm.new_label();
        let do_jge = self.asm.new_label();
        let next = self.asm.new_label();
        let mut need_generic = true;
        let never_small =
            matches!(x, Tier2Operand::Literal(_)) || matches!(y, Tier2Operand::Literal(_));
        self.tier2_load_reg(ARG2, y);
        self.tier2_load_reg(ARG1, x);

        if xf.always_small()
            && yf.exact_type(type_id::INTEGER)
            && yf.min.is_some_and(|m| m >= MIN_SMALL)
        {
            stats.subchecks_omitted += 1;
            need_generic = false;
            self.asm.emit_is_not_boxed(next, ARG2, Distance::Short);
        } else if xf.always_small()
            && yf.exact_type(type_id::INTEGER)
            && yf.max.is_some_and(|m| m <= MAX_SMALL)
        {
            stats.subchecks_omitted += 1;
            need_generic = false;
            self.asm.emit_is_not_boxed(fail, ARG2, Distance::Long);
        } else if xf.exact_type(type_id::INTEGER)
            && xf.min.is_some_and(|m| m >= MIN_SMALL)
            && yf.always_small()
        {
            stats.subchecks_omitted += 1;
            need_generic = false;
            self.asm.emit_is_not_boxed(fail, ARG1, Distance::Long);
        } else if xf.exact_type(type_id::INTEGER)
            && xf.max.is_some_and(|m| m <= MAX_SMALL)
            && yf.always_small()
        {
            stats.subchecks_omitted += 1;
            need_generic = false;
            self.asm.emit_is_not_boxed(next, ARG1, Distance::Short);
        } else if never_small {
            self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
            self.asm.jcc(CondCode::E, do_jge);
        } else if xf.always_one_of(type_id::INTEGER | type_id::ALWAYS_BOXED)
            && yf.always_one_of(type_id::INTEGER | type_id::ALWAYS_BOXED)
        {
            stats.subchecks_omitted += 1;
            if xf.always_small() {
                self.asm.emit_is_not_boxed(generic, ARG2, Distance::Short);
            } else if yf.always_small() {
                self.asm.emit_is_not_boxed(generic, ARG1, Distance::Short);
            } else {
                self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
                self.asm.emit(|e| e.and_rr(RETD, ARG2D));
                self.asm.emit_is_not_boxed(generic, RET, Distance::Short);
            }
        } else {
            if yf.always_small() {
                self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
            } else if xf.always_small() {
                self.asm.emit(|e| e.mov_rr(RETD, ARG2D));
            } else {
                self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
                self.asm.jcc(CondCode::E, do_jge);
                self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
                self.asm.emit(|e| e.and_rr(RETD, ARG2D));
            }
            self.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
            self.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_SMALL));
            self.asm.short_jcc(CondCode::NE, generic);
        }

        if !never_small {
            self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
            if need_generic {
                self.asm.jmp(do_jge);
            }
        }
        self.asm.bind(generic);
        if need_generic {
            debug_assert!(!is_lt_inline(xf, yf));
            self.tier2_slow_fragment_call(GlobalLabels::ArithCompareShared, held);
        }
        self.asm.bind(do_jge);
        self.asm.jcc(CondCode::GE, fail);
        self.asm.bind(next);
    }

    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2418-2575 (emit_is_ge).
    pub(super) fn emit_tier2_is_ge(
        &mut self,
        lhs: (Tier2Operand, Tier2Fact),
        rhs: (Tier2Operand, Tier2Fact),
        fail: Label,
        held: &[Tier2Held],
        stats: &mut Tier2EmitStats,
    ) {
        let ((x, xf), (y, yf)) = (lhs, rhs);
        let both_small = xf.always_small() && yf.always_small();
        if both_small {
            stats.subchecks_omitted += 1;
            let swapped = self.tier2_cmp_words(x, y);
            self.asm
                .jcc(if swapped { CondCode::G } else { CondCode::L }, fail);
            return;
        }

        let generic = self.asm.new_label();
        let small = self.asm.new_label();
        let do_jl = self.asm.new_label();
        let next = self.asm.new_label();
        let mut need_generic = true;
        let never_small =
            matches!(x, Tier2Operand::Literal(_)) || matches!(y, Tier2Operand::Literal(_));
        self.tier2_load_reg(ARG2, y);
        self.tier2_load_reg(ARG1, x);

        if xf.always_small()
            && yf.exact_type(type_id::INTEGER)
            && yf.min.is_some_and(|m| m >= MIN_SMALL)
        {
            stats.subchecks_omitted += 1;
            need_generic = false;
            self.asm.emit_is_not_boxed(fail, ARG2, Distance::Long);
        } else if xf.always_small()
            && yf.exact_type(type_id::INTEGER)
            && yf.max.is_some_and(|m| m <= MAX_SMALL)
        {
            stats.subchecks_omitted += 1;
            need_generic = false;
            self.asm.emit_is_not_boxed(next, ARG2, Distance::Short);
        } else if xf.exact_type(type_id::INTEGER)
            && xf.max.is_some_and(|m| m <= MAX_SMALL)
            && yf.always_small()
        {
            stats.subchecks_omitted += 1;
            need_generic = false;
            self.asm.emit_is_not_boxed(fail, ARG1, Distance::Long);
        } else if xf.exact_type(type_id::INTEGER)
            && xf.min.is_some_and(|m| m >= MIN_SMALL)
            && yf.always_small()
        {
            stats.subchecks_omitted += 1;
            need_generic = false;
            self.asm.emit_is_not_boxed(next, ARG1, Distance::Short);
        } else if xf.exact_type(type_id::INTEGER) && yf.always_small() {
            let sign_bit = TAG_HEADER_NEG_BIG - TAG_HEADER_POS_BIG;
            stats.subchecks_omitted += 1;
            need_generic = false;
            self.asm.emit_is_boxed(small, ARG1, Distance::Short);
            let boxed = self.asm.emit_ptr_val(ARG1, ARG1);
            self.asm
                .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed, 0, 4)));
            self.asm.emit(|e| e.test_ri(RETB, sign_bit));
            self.asm.jcc(CondCode::NE, fail);
            self.asm.short_jmp(next);
        } else if xf.always_small() && yf.exact_type(type_id::INTEGER) {
            stats.subchecks_omitted += 1;
            need_generic = false;
            self.asm.emit_is_boxed(small, ARG2, Distance::Short);
            let boxed = self.asm.emit_ptr_val(ARG2, ARG2);
            self.asm
                .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed, 0, 4)));
            self.asm.emit(|e| e.and_ri(RETB, TAG_HEADER_MASK));
            self.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_NEG_BIG));
            self.asm.short_jmp(do_jl);
        } else if never_small {
            self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
            self.asm.jcc(CondCode::E, next);
        } else if xf.always_one_of(type_id::INTEGER | type_id::ALWAYS_BOXED)
            && yf.always_one_of(type_id::INTEGER | type_id::ALWAYS_BOXED)
        {
            stats.subchecks_omitted += 1;
            if xf.always_small() {
                self.asm.emit_is_not_boxed(generic, ARG2, Distance::Short);
            } else if yf.always_small() {
                self.asm.emit_is_not_boxed(generic, ARG1, Distance::Short);
            } else {
                self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
                self.asm.emit(|e| e.and_rr(RETD, ARG2D));
                self.asm.emit_is_not_boxed(generic, RET, Distance::Short);
            }
        } else {
            if yf.always_small() {
                self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
            } else if xf.always_small() {
                self.asm.emit(|e| e.mov_rr(RETD, ARG2D));
            } else {
                self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
                self.asm.jcc(CondCode::E, next);
                self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
                self.asm.emit(|e| e.and_rr(RETD, ARG2D));
            }
            self.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
            self.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_SMALL));
            self.asm.short_jcc(CondCode::NE, generic);
        }

        self.asm.bind(small);
        if !never_small {
            self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
            if need_generic {
                self.asm.jmp(do_jl);
            }
        }
        self.asm.bind(generic);
        if need_generic {
            debug_assert!(!is_ge_inline(xf, yf));
            self.tier2_slow_fragment_call(GlobalLabels::ArithCompareShared, held);
        }
        self.asm.bind(do_jl);
        self.asm.jcc(CondCode::L, fail);
        self.asm.bind(next);
    }
}

impl BeamModuleAssembler {
    /// `min/2` (`max == false`) or `max/2` into `dst`: small operands compare inline and select
    /// with `cmov`; others go through `arith_compare_shared`, as BeamAsm does. Never exits.
    // Port of erts/emulator/beam/jit/x86/instr_guard_bifs.cpp:756-835 (emit_bif_min_max,
    // emit_bif_min, emit_bif_max), OTP-29.1.1.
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
            return self.tier2_min_max_small(max, dst, lhs, rhs);
        }
        let generic = self.asm.new_label();
        let do_cmov = self.asm.new_label();
        let int_or_boxed = type_id::INTEGER | type_id::ALWAYS_BOXED;
        self.tier2_load_reg(ARG2, rhs);
        self.tier2_load_reg(ARG1, lhs);

        if lf.always_one_of(int_or_boxed) && rf.always_small() {
            self.asm.emit_is_not_boxed(generic, ARG1, Distance::Short);
        } else if lf.always_small() && rf.always_one_of(int_or_boxed) {
            self.asm.emit_is_not_boxed(generic, ARG2, Distance::Short);
        } else if lf.always_one_of(int_or_boxed) && rf.always_one_of(int_or_boxed) {
            self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
            self.asm.emit(|e| e.and_rr(RETD, ARG2D));
            self.asm.emit_is_not_boxed(generic, RET, Distance::Short);
        } else {
            let is_small_imm =
                |op: Tier2Operand| matches!(op, Tier2Operand::Immed(w) if w & 0xf == 0xf);
            if is_small_imm(rhs) {
                self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
            } else if is_small_imm(lhs) {
                self.asm.emit(|e| e.mov_rr(RETD, ARG2D));
            } else {
                self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
                self.asm.emit(|e| e.and_rr(RETD, ARG2D));
            }
            self.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
            self.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_SMALL));
            self.asm.short_jcc(CondCode::NE, generic);
        }

        self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
        self.asm.jmp(do_cmov);
        self.asm.bind(generic);
        self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
        self.asm.jcc(CondCode::E, do_cmov);
        // The homes are addressed from `E`: spill before the pushes, reload after the pops.
        // Below `E` only erts' own two words and the return address (instr_guard_bifs.cpp).
        self.tier2_spill_held(held);
        self.asm.emit(|e| e.push_r(ARG1));
        self.asm.emit(|e| e.push_r(ARG2));
        self.tier2_fragment_call(GlobalLabels::ArithCompareShared);
        self.asm.emit(|e| e.pop_r(ARG2));
        self.asm.emit(|e| e.pop_r(ARG1));
        self.tier2_reload_held(held);
        self.asm.bind(do_cmov);
        let cond = if max { CondCode::L } else { CondCode::G };
        self.asm.emit(|e| e.cmovcc_rr(cond, ARG1, ARG2));
        self.tier2_store(dst, ARG1);
    }

    /// `min`/`max` of two smalls straight into `dst` (three-address): `lhs` unless `rhs` is smaller
    /// (larger), as the `cmp; cmovg` (`cmovl`) of [`Self::emit_tier2_min_max`]. Writes no value
    /// register but `dst`'s: `TMP1` stands in for a slot destination, or carries a constant operand
    /// when `dst` is the other one's register.
    fn tier2_min_max_small(
        &mut self,
        max: bool,
        dst: Tier2Loc,
        lhs: Tier2Operand,
        rhs: Tier2Operand,
    ) {
        use Tier2Operand::{Home, Immed, Reg};
        let is_loc = |op: Tier2Operand| matches!(op, Reg(_) | Home(_));
        // `d := lhs; cmp d, rhs; cmov d, rhs` or `d := rhs; cmp d, lhs; cmov d, lhs`.
        let (keep_lhs, keep_rhs) = if max {
            (CondCode::L, CondCode::LE)
        } else {
            (CondCode::G, CondCode::GE)
        };
        if let (Immed(l), Immed(r)) = (lhs, rhs) {
            let (lv, rv) = ((l as i64) >> TAG_IMMED1_SIZE, (r as i64) >> TAG_IMMED1_SIZE);
            let take_rhs = if max { lv < rv } else { lv > rv };
            return self.emit_tier2_move(dst, if take_rhs { rhs } else { lhs });
        }
        if lhs == rhs {
            return self.emit_tier2_move(dst, lhs);
        }
        let d = match dst {
            Tier2Loc::Reg(r) => r,
            Tier2Loc::Home(_) => TMP1,
        };
        if is_loc(rhs) && rhs != Reg(d) {
            self.tier2_load_reg(d, lhs);
            self.tier2_cmp_reg_operand(d, rhs);
            self.tier2_cmov_operand(keep_lhs, d, rhs);
        } else if is_loc(lhs) && lhs != Reg(d) {
            self.tier2_load_reg(d, rhs);
            self.tier2_cmp_reg_operand(d, lhs);
            self.tier2_cmov_operand(keep_rhs, d, lhs);
        } else {
            // One operand is `d` itself, the other a constant.
            debug_assert_ne!(d, TMP1);
            let (constant, cond) = if lhs == Reg(d) {
                (rhs, keep_lhs)
            } else {
                (lhs, keep_rhs)
            };
            self.tier2_load_reg(TMP1, constant);
            self.asm.emit(|e| e.cmp_rr(d, TMP1));
            self.asm.emit(|e| e.cmovcc_rr(cond, d, TMP1));
        }
        self.tier2_store(dst, d);
    }

    /// `cmov<cond> reg, op` for a value register or slot `op`.
    fn tier2_cmov_operand(&mut self, cond: CondCode, reg: Gp, op: Tier2Operand) {
        match op {
            Tier2Operand::Reg(r) => self.asm.emit(|e| e.cmovcc_rr(cond, reg, r)),
            Tier2Operand::Home(h) => self.asm.emit(|e| e.cmovcc_rm(cond, reg, h.mem(8))),
            _ => unreachable!("{op:?} is a constant"),
        }
    }
}
