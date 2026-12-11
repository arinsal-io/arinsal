//! Relational and loose-equality guard tests: the fast path stays inline, everything else is a
//! call to the process-wide `arith_compare_shared` fragment, which leaves the relation in the
//! flags.
//! Port of erts/emulator/beam/jit/arm/instr_common.cpp, OTP-29.1.1.

use crate::beam_asm_global::GlobalLabels;
use crate::common::args::{ArgConstant, ArgImmed, ArgLabel, ArgRegister, ArgSource, Type};
use arinsal_a64::{
    buf::Label,
    enc::{Cond, Gpr, Shift, Shifted},
};

use super::beam_asm::SUPER_TMP;
use crate::module::{ArgVal, BeamModuleAssembler};
use crate::types::{BeamModuleAssemblerCommon, type_id};
use arinsal_term::raw::{Tuple, term_from_bits};

const ARG1: Gpr = Gpr::x(0);
const ARG2: Gpr = Gpr::x(1);
const TMP1: Gpr = Gpr::x(8);
const TMP2: Gpr = Gpr::x(9);
const TAG_IMMED1_MASK: u64 = 0xf;
const TAG_IMMED1_SMALL: u16 = 0xf;
const TAG_PRIMARY_MASK: u64 = 0x3;
const TAG_HEADER_MASK: u64 = 0x3c;
const TAG_HEADER_POS_BIG: u16 = 0x08;
const NEG_BIG_BIT: u8 = 2;

impl BeamModuleAssembler {
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp (emit_is_boxed), OTP-29.1.1:
    // branches when the value is not boxed.
    pub(super) fn emit_is_boxed(&mut self, label: Label, reg: Gpr) {
        self.preserve_cache(&[], |this| {
            this.code.tbnz(reg, 0, label);
        })
    }

    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp (emit_is_boxed(Label, ArgVal, Gp)),
    // OTP-29.1.1: no test when the argument's type says it is always boxed.
    pub(super) fn emit_is_boxed_arg(&mut self, label: Label, arg: ArgVal, reg: Gpr) {
        if !self.always_one_of(arg, type_id::ALWAYS_BOXED) {
            self.emit_is_boxed(label, reg);
        }
    }

    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp (emit_is_not_boxed), OTP-29.1.1:
    // branches when the value is boxed.
    pub(super) fn emit_is_not_boxed(&mut self, label: Label, reg: Gpr) {
        self.preserve_cache(&[], |this| {
            this.code.tbz(reg, 0, label);
        })
    }

    pub(super) fn mov_var(&mut self, dst: Gpr, src: Gpr) {
        if dst != src {
            self.code.emit(|e| e.mov_reg(dst, src));
        }
    }

    fn cmp_regs(&mut self, lhs: Gpr, rhs: Gpr) {
        self.code.emit(|e| e.cmp_reg(lhs, rhs, Shift::Lsl, 0));
    }

    fn call_arith_compare(&mut self, lhs: Gpr, rhs: Gpr) {
        self.mov_var(ARG1, lhs);
        self.mov_var(ARG2, rhs);
        let target = self.ga(GlobalLabels::ArithCompareShared);
        self.fragment_call(target)
    }

    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp (emit_are_both_immediate),
    // OTP-29.1.1: sets Z when both registers hold immediates.
    fn emit_are_both_immediate(&mut self, lhs: ArgVal, lhs_reg: Gpr, rhs: ArgVal, rhs_reg: Gpr) {
        let (lhs_immed, rhs_immed) = (self.always_immediate(lhs), self.always_immediate(rhs));
        self.code.emit(|e| {
            if lhs_immed {
                e.and_imm(SUPER_TMP, rhs_reg, TAG_PRIMARY_MASK)?;
            } else if rhs_immed {
                e.and_imm(SUPER_TMP, lhs_reg, TAG_PRIMARY_MASK)?;
            } else {
                e.and_reg(
                    SUPER_TMP,
                    lhs_reg,
                    Shifted {
                        reg: rhs_reg,
                        shift: Shift::Lsl,
                        amount: 0,
                    },
                )?;
                e.and_imm(SUPER_TMP, SUPER_TMP, TAG_PRIMARY_MASK)?;
            }
            e.cmp_imm(SUPER_TMP, TAG_PRIMARY_MASK as u16, false)
        });
    }

    fn cons_or_boxed(&self, arg: ArgVal) -> bool {
        self.always_one_of(arg, type_id::CONS | type_id::ALWAYS_BOXED)
    }

    /// Emits `min/2` (`cc` = gt) or `max/2` (`cc` = lt): small operands are compared
    /// inline, the rest through `arith_compare_shared`; the result is selected by the flags.
    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:999-1065 (emit_bif_min_max),
    // OTP-29.1.1.
    pub(crate) fn emit_bif_min_max(
        &mut self,
        cc: Cond,
        lhs: ArgSource,
        rhs: ArgSource,
        dst: ArgRegister,
    ) {
        let (lhs, rhs, dst) = (lhs.into(), rhs.into(), dst.into());
        let (l, r) = self.load_two_sources(lhs, ARG1, rhs, ARG2);
        let out = self.pair_destination(dst, ARG1);
        let both_small = self.always_small(lhs) && self.always_small(rhs);
        let need_generic = !both_small;
        let generic = self.code.new_label();
        let next = self.code.new_label();
        let int_or_boxed = type_id::INTEGER | type_id::ALWAYS_BOXED;
        if both_small {
        } else if self.always_small(rhs) && self.always_one_of(lhs, int_or_boxed) {
            self.emit_is_not_boxed(generic, l);
        } else if self.always_small(lhs) && self.always_one_of(rhs, int_or_boxed) {
            self.emit_is_not_boxed(generic, r);
        } else if self.always_one_of(lhs, int_or_boxed) && self.always_one_of(rhs, int_or_boxed) {
            self.code.emit(|e| {
                e.and_reg(
                    TMP1,
                    l,
                    Shifted {
                        reg: r,
                        shift: Shift::Lsl,
                        amount: 0,
                    },
                )
            });
            self.emit_is_not_boxed(generic, TMP1);
        } else {
            if rhs.is_small() {
                self.code.emit(|e| e.and_imm(TMP1, l, TAG_IMMED1_MASK));
            } else if lhs.is_small() {
                self.code.emit(|e| e.and_imm(TMP1, r, TAG_IMMED1_MASK));
            } else {
                // Avoid the expensive generic comparison for equal terms.
                self.cmp_regs(l, r);
                self.code.b_cond(Cond::Eq, next);
                self.code.emit(|e| {
                    e.and_reg(
                        TMP1,
                        l,
                        Shifted {
                            reg: r,
                            shift: Shift::Lsl,
                            amount: 0,
                        },
                    )?;
                    e.and_imm(TMP1, TMP1, TAG_IMMED1_MASK)
                });
            }
            self.code.emit(|e| e.cmp_imm(TMP1, TAG_IMMED1_SMALL, false));
            self.code.b_cond(Cond::Ne, generic);
        }
        // Both arguments are smalls.
        self.cmp_regs(l, r);
        if need_generic {
            self.code.b(next);
        }
        self.code.bind(generic);
        let (l, r) = if need_generic {
            self.call_arith_compare(l, r);
            self.load_two_sources(lhs, ARG1, rhs, ARG2)
        } else {
            (l, r)
        };
        self.code.bind(next);
        self.code.emit(|e| e.csel(out.reg, r, l, cc));
        self.flush_var(out);
    }

    /// Emits `is_eq` (`==`).
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_eq), OTP-29.1.1.
    pub(crate) fn emit_is_eq_shared(&mut self, fail: ArgLabel, lhs: ArgSource, rhs: ArgSource) {
        self.emit_loose_equality(lhs.into(), rhs.into(), fail, false)
    }

    /// Emits `is_ne` (`/=`).
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_ne), OTP-29.1.1.
    pub(crate) fn emit_is_ne_shared(&mut self, fail: ArgLabel, lhs: ArgSource, rhs: ArgSource) {
        self.emit_loose_equality(lhs.into(), rhs.into(), fail, true)
    }

    fn emit_loose_equality(
        &mut self,
        lhs: ArgVal,
        rhs: ArgVal,
        fail: ArgLabel,
        fail_on_equal: bool,
    ) {
        let next = self.code.new_label();
        let fail_label = self.resolve_beam_label(fail);
        let (x, y) = self.load_two_sources(lhs, ARG1, rhs, ARG2);
        self.cmp_regs(x, y);
        self.code
            .b_cond(Cond::Eq, if fail_on_equal { fail_label } else { next });
        if !self.cons_or_boxed(lhs) {
            self.emit_are_both_immediate(lhs, x, rhs, y);
            self.code
                .b_cond(Cond::Eq, if fail_on_equal { next } else { fail_label });
        }
        self.call_arith_compare(x, y);
        self.code
            .b_cond(if fail_on_equal { Cond::Eq } else { Cond::Ne }, fail_label);
        self.code.bind(next);
    }

    /// Emits `is_lt`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_lt), OTP-29.1.1.
    pub(crate) fn emit_is_lt_shared(&mut self, fail: ArgLabel, lhs: ArgSource, rhs: ArgSource) {
        let (lhs, rhs) = (lhs.into(), rhs.into());
        let fail_label = self.resolve_beam_label(fail);
        let (l, r) = self.load_two_sources(lhs, ARG1, rhs, ARG2);
        let integer = type_id::INTEGER;
        let int_or_boxed = type_id::INTEGER | type_id::ALWAYS_BOXED;
        if self.always_small(lhs) && self.always_small(rhs) {
            self.cmp_regs(l, r);
            self.code.b_cond(Cond::Ge, fail_label);
        } else if self.always_small(lhs)
            && self.exact_type(rhs, integer)
            && self.has_lower_bound(rhs)
        {
            let next = self.code.new_label();
            self.emit_is_not_boxed(next, r);
            self.cmp_regs(l, r);
            self.code.b_cond(Cond::Ge, fail_label);
            self.code.bind(next);
        } else if self.always_small(lhs)
            && self.exact_type(rhs, integer)
            && self.has_upper_bound(rhs)
        {
            self.emit_is_not_boxed(fail_label, r);
            self.cmp_regs(l, r);
            self.code.b_cond(Cond::Ge, fail_label);
        } else if self.exact_type(lhs, integer)
            && self.has_lower_bound(lhs)
            && self.always_small(rhs)
        {
            self.emit_is_not_boxed(fail_label, l);
            self.cmp_regs(l, r);
            self.code.b_cond(Cond::Ge, fail_label);
        } else if self.exact_type(lhs, integer)
            && self.has_upper_bound(lhs)
            && self.always_small(rhs)
        {
            let next = self.code.new_label();
            self.emit_is_not_boxed(next, l);
            self.cmp_regs(l, r);
            self.code.b_cond(Cond::Ge, fail_label);
            self.code.bind(next);
        } else if lhs.is_literal() || rhs.is_literal() {
            let next = self.code.new_label();
            self.cmp_regs(l, r);
            self.code.b_cond(Cond::Eq, next);
            self.call_arith_compare(l, r);
            self.code.bind(next);
            self.code.b_cond(Cond::Ge, fail_label);
        } else if self.always_one_of(lhs, int_or_boxed) && self.always_one_of(rhs, int_or_boxed) {
            self.emit_small_or_shared(lhs, l, rhs, r);
            self.code.b_cond(Cond::Ge, fail_label);
        } else {
            self.emit_small_or_generic(lhs, l, rhs, r);
            self.code.b_cond(Cond::Ge, fail_label);
        }
    }

    // The "all other types are boxed" branch shared by is_lt and is_ge: the flags come from
    // the inline compare or from the shared fragment.
    fn emit_small_or_shared(&mut self, lhs: ArgVal, l: Gpr, rhs: ArgVal, r: Gpr) {
        let branch_compare = self.code.new_label();
        self.cmp_regs(l, r);
        if self.always_small(lhs) {
            self.emit_is_boxed(branch_compare, r);
        } else if self.always_small(rhs) {
            self.emit_is_boxed(branch_compare, l);
        } else {
            self.code.emit(|e| {
                e.and_reg(
                    TMP1,
                    l,
                    Shifted {
                        reg: r,
                        shift: Shift::Lsl,
                        amount: 0,
                    },
                )
            });
            self.emit_is_boxed(branch_compare, TMP1);
        }
        self.call_arith_compare(l, r);
        self.code.bind(branch_compare);
    }

    // The final branch of is_lt and is_ge: small operands are compared inline, the rest goes
    // to the shared fragment. The flags are left for the caller's conditional branch.
    fn emit_small_or_generic(&mut self, lhs: ArgVal, l: Gpr, rhs: ArgVal, r: Gpr) {
        let generic = self.code.new_label();
        let next = self.code.new_label();
        if self.always_small(rhs) {
            self.code.emit(|e| e.and_imm(TMP1, l, TAG_IMMED1_MASK));
        } else if self.always_small(lhs) {
            self.code.emit(|e| e.and_imm(TMP1, r, TAG_IMMED1_MASK));
        } else {
            self.cmp_regs(l, r);
            self.code.b_cond(Cond::Eq, next);
            self.code.emit(|e| {
                e.and_reg(
                    TMP1,
                    l,
                    Shifted {
                        reg: r,
                        shift: Shift::Lsl,
                        amount: 0,
                    },
                )?;
                e.and_imm(TMP1, TMP1, TAG_IMMED1_MASK)
            });
        }
        self.code.emit(|e| e.cmp_imm(TMP1, TAG_IMMED1_SMALL, false));
        self.code.b_cond(Cond::Ne, generic);
        self.cmp_regs(l, r);
        self.code.b(next);
        self.code.bind(generic);
        self.call_arith_compare(l, r);
        self.code.bind(next);
    }

    /// Emits `is_ge`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_ge), OTP-29.1.1.
    pub(crate) fn emit_is_ge_shared(&mut self, fail: ArgLabel, lhs: ArgSource, rhs: ArgSource) {
        let (lhs, rhs): (ArgVal, ArgVal) = (lhs.into(), rhs.into());
        let fail_label = self.resolve_beam_label(fail);
        if self.always_small(lhs) && rhs.is_small() && rhs.is_immed() {
            let l = self.source_reg_into(lhs, ARG1);
            self.cmp_arg(l, rhs);
            self.code.b_cond(Cond::Lt, fail_label);
            return;
        } else if lhs.is_small() && lhs.is_immed() && self.always_small(rhs) {
            let r = self.source_reg_into(rhs, ARG1);
            self.cmp_arg(r, lhs);
            self.code.b_cond(Cond::Gt, fail_label);
            return;
        }
        let (l, r) = self.load_two_sources(lhs, ARG1, rhs, ARG2);
        let integer = type_id::INTEGER;
        let int_or_boxed = type_id::INTEGER | type_id::ALWAYS_BOXED;
        if self.always_small(lhs) && self.always_small(rhs) {
            self.cmp_regs(l, r);
            self.code.b_cond(Cond::Lt, fail_label);
        } else if self.always_small(lhs)
            && self.exact_type(rhs, integer)
            && self.has_lower_bound(rhs)
        {
            self.emit_is_not_boxed(fail_label, r);
            self.cmp_regs(l, r);
            self.code.b_cond(Cond::Lt, fail_label);
        } else if self.always_small(lhs)
            && self.exact_type(rhs, integer)
            && self.has_upper_bound(rhs)
        {
            let next = self.code.new_label();
            self.emit_is_not_boxed(next, r);
            self.cmp_regs(l, r);
            self.code.b_cond(Cond::Lt, fail_label);
            self.code.bind(next);
        } else if self.exact_type(lhs, integer)
            && self.has_upper_bound(lhs)
            && self.always_small(rhs)
        {
            self.emit_is_not_boxed(fail_label, l);
            self.cmp_regs(l, r);
            self.code.b_cond(Cond::Lt, fail_label);
        } else if self.exact_type(lhs, integer)
            && self.has_lower_bound(lhs)
            && self.always_small(rhs)
        {
            let next = self.code.new_label();
            self.emit_is_not_boxed(next, l);
            self.cmp_regs(l, r);
            self.code.b_cond(Cond::Lt, fail_label);
            self.code.bind(next);
        } else if self.exact_type(lhs, integer) && self.always_small(rhs) {
            let big = self.code.new_label();
            let next = self.code.new_label();
            self.emit_is_not_boxed(big, l);
            self.cmp_regs(l, r);
            self.code.b_cond(Cond::Ge, next);
            self.code.b(fail_label);
            self.code.bind(big);
            self.code.emit(|e| e.ldur(TMP1, l, -2));
            self.code.tbnz(TMP1, NEG_BIG_BIT, fail_label);
            self.code.bind(next);
        } else if self.always_small(lhs) && self.exact_type(rhs, integer) {
            let big = self.code.new_label();
            let next = self.code.new_label();
            self.emit_is_not_boxed(big, r);
            self.cmp_regs(l, r);
            self.code.b_cond(Cond::Ge, next);
            self.code.b(fail_label);
            self.code.bind(big);
            self.code.emit(|e| e.ldur(TMP1, r, -2));
            self.code.tbz(TMP1, NEG_BIG_BIT, fail_label);
            self.code.bind(next);
        } else if lhs.is_literal() || rhs.is_literal() {
            self.call_arith_compare(l, r);
            self.code.b_cond(Cond::Lt, fail_label);
        } else if self.always_one_of(lhs, int_or_boxed) && self.always_one_of(rhs, int_or_boxed) {
            self.emit_small_or_shared(lhs, l, rhs, r);
            self.code.b_cond(Cond::Lt, fail_label);
        } else {
            self.emit_small_or_generic(lhs, l, rhs, r);
            self.code.b_cond(Cond::Lt, fail_label);
        }
    }

    /// Emits `is_int_ge`: fails unless the source is an integer not below `min`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_int_ge),
    // OTP-29.1.1.
    pub(crate) fn emit_is_int_ge_shared(
        &mut self,
        fail: ArgLabel,
        src: ArgRegister,
        min: ArgConstant,
    ) {
        let src: ArgVal = src.into();
        let min: ArgVal = min.into();
        let fail_label = self.resolve_beam_label(fail);
        let source = self.source_reg_into(src, ARG1);
        let small = self.code.new_label();
        let next = self.code.new_label();
        if self.always_one_of(src, type_id::INTEGER | type_id::ALWAYS_BOXED) {
            if !self.always_one_of(src, type_id::ALWAYS_BOXED) {
                self.emit_is_boxed(small, source);
            }
        } else {
            self.preserve_cache(&[TMP2], |this| {
                this.code.emit(|e| {
                    e.and_imm(TMP2, source, TAG_IMMED1_MASK)?;
                    e.cmp_imm(TMP2, TAG_IMMED1_SMALL, false)
                });
                this.code.b_cond(Cond::Eq, small);
            });
            if !self.always_one_of(src, type_id::ALWAYS_BOXED) {
                self.emit_is_boxed(fail_label, TMP2);
            }
        }
        self.preserve_cache(&[TMP1], |this| {
            this.code.emit(|e| {
                e.ldur(TMP1, source, -2)?;
                e.and_imm(TMP1, TMP1, TAG_HEADER_MASK)?;
                e.cmp_imm(TMP1, TAG_HEADER_POS_BIG, false)
            });
            this.code.b_cond(Cond::Ne, fail_label);
            this.code.b(next);
            this.code.bind(small);
            this.cmp_signed(source, min.r#as::<ArgImmed>().get() as i64);
            this.code.b_cond(Cond::Lt, fail_label);
            this.code.bind(next);
        })
    }

    /// Emits `is_int_in_range`: fails unless the source is a small integer in `min..=max`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_int_in_range), OTP-29.1.1.
    pub(crate) fn emit_is_int_in_range_shared(
        &mut self,
        fail: ArgLabel,
        src: ArgRegister,
        min: ArgConstant,
        max: ArgConstant,
    ) {
        let min = ArgVal::from(min).r#as::<ArgImmed>().get();
        let max = ArgVal::from(max).r#as::<ArgImmed>().get();
        let fail_label = self.resolve_beam_label(fail);
        let source = self.source_reg_into(src.into(), ARG1);
        self.preserve_cache(&[TMP1], |this| {
            this.sub_signed(TMP1, source, min as i64);
            this.code.emit(|e| e.tst_imm(TMP1, TAG_IMMED1_MASK));
            this.code.b_cond(Cond::Ne, fail_label);
            this.cmp_signed(TMP1, max.wrapping_sub(min) as i64);
            this.code.b_cond(Cond::Hi, fail_label);
        })
    }

    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:738-758 (sub), OTP-29.1.1.
    pub(super) fn sub_signed(&mut self, dst: Gpr, src: Gpr, value: i64) {
        if value < 0 {
            self.add(dst, src, value.unsigned_abs());
        } else if value == 0 && dst != src {
            self.code.emit(|e| e.mov_reg(dst, src));
        } else if value < (1 << 24) {
            let mut src = src;
            let (low, high) = ((value & 0xfff) as u16, (value >> 12) as u16);
            if low != 0 {
                self.code.emit(|e| e.sub_imm(dst, src, low, false));
                src = dst;
            }
            if high != 0 {
                self.code.emit(|e| e.sub_imm(dst, src, high, true));
            }
        } else {
            self.code.emit(|e| {
                e.mov_const(SUPER_TMP, value as u64)?;
                e.sub_reg(dst, src, SUPER_TMP, Shift::Lsl, 0)
            });
        }
    }

    /// Emits `element/2` with the position test and tuple walk in the shared guard fragment.
    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp (emit_bif_element), OTP-29.1.1.
    pub(crate) fn emit_bif_element_shared(
        &mut self,
        fail: ArgLabel,
        pos: ArgSource,
        tuple: ArgSource,
        destination: ArgRegister,
    ) {
        let (pos, tuple, destination): (ArgVal, ArgVal, ArgVal) =
            (pos.into(), tuple.into(), destination.into());
        // Port of instr_guard_bifs.cpp:585-640: a lookup table in a literal tuple indexed by an
        // integer needs neither a tuple test nor, for a known range, a bounds test.
        if self.exact_type(pos, type_id::INTEGER)
            && let ArgVal {
                ty: Type::Literal,
                val: index,
            } = tuple
            && let Ok(literal_tuple) =
                Tuple::try_from(term_from_bits(self.beamfile_get_literal(index as i64)))
        {
            let (p, t) = self.load_two_sources(pos, Gpr::x(2), tuple, Gpr::x(3));
            let output = self.pair_destination(destination, ARG1);
            let fail_label = self.code.new_label();
            let next = self.code.new_label();
            let (min, max) = self.get_clamped_range(pos);
            let size = literal_tuple.arity() as i64;
            let can_fail = min < 1 || size < max;
            if !self.always_small(pos) {
                self.emit_is_not_boxed(fail_label, p);
            }
            self.code.emit(|e| {
                e.sub_imm(TMP1, t, 2, false)?;
                e.asr_imm(Gpr::x(10), p, 4)
            });
            if !(1 <= min && max <= size) {
                self.code.emit(|e| e.sub_imm(TMP2, Gpr::x(10), 1, false));
                self.cmp_signed(TMP2, size);
                self.code.b_cond(Cond::Cs, fail_label);
            }
            self.code
                .emit(|e| e.ldr_regoff(output.reg, TMP1, Gpr::x(10), 3));
            if can_fail {
                self.code.b(next);
            }
            self.code.bind(fail_label);
            if can_fail {
                if fail.get() != 0 {
                    let target = self.resolve_beam_label(fail);
                    self.code.b(target);
                } else {
                    self.mov_var(ARG1, p);
                    self.mov_var(ARG2, t);
                    self.fragment_call(self.ga(GlobalLabels::HandleElementErrorShared));
                }
            }
            self.code.bind(next);
            return self.flush_var(output);
        }
        let max_arity = (1_i64 << 58) - 1;
        let const_position =
            pos.is_small() && pos.get_signed() > 0 && pos.get_signed() <= max_arity;
        if const_position {
            let position = pos.get_signed() as u64;
            let tuple_reg = self.source_reg_into(tuple, ARG2);
            let output = self.pair_destination(destination, ARG1);
            let local_fail = self.code.new_label();
            let good = self.code.new_label();
            if self.exact_type(tuple, type_id::TUPLE) {
                self.code.emit(|e| e.ldur(TMP2, tuple_reg, -2));
                self.cmp_signed(TMP2, (position << 6) as i64);
            } else {
                if fail.get() != 0 {
                    let fail_label = self.resolve_beam_label(fail);
                    self.emit_is_boxed_arg(fail_label, tuple, tuple_reg);
                } else {
                    self.emit_is_boxed_arg(local_fail, tuple, tuple_reg);
                }
                self.code.emit(|e| {
                    e.ldur(TMP2, tuple_reg, -2)?;
                    e.mov_const(Gpr::x(10), position << 6)?;
                    e.tst_imm(TMP2, 0x3f)?;
                    e.ccmp_reg(TMP2, Gpr::x(10), 0, Cond::Eq)
                });
            }
            if fail.get() != 0 {
                let fail_label = self.resolve_beam_label(fail);
                self.code.b_cond(Cond::Cc, fail_label);
                self.code.bind(local_fail);
            } else {
                self.code.b_cond(Cond::Cs, good);
                self.code.bind(local_fail);
                self.mov_arg_to_reg(ARG1, pos);
                self.mov_var(ARG2, tuple_reg);
                self.fragment_call(self.ga(GlobalLabels::HandleElementErrorShared));
                self.code.bind(good);
            }
            let offset = (position << 3) as i64 - 2;
            if (-256..256).contains(&offset) {
                self.code
                    .emit(|e| e.ldur(output.reg, tuple_reg, offset as i16));
            } else {
                self.code.emit(|e| {
                    e.mov_const(SUPER_TMP, offset as u64)?;
                    e.ldr_regoff(output.reg, tuple_reg, SUPER_TMP, 0)
                });
            }
            return self.flush_var(output);
        }
        if self.exact_type(tuple, type_id::TUPLE) && fail.get() == 0 {
            let (p, t) = self.load_two_sources(pos, ARG1, tuple, ARG2);
            let output = self.pair_destination(destination, ARG1);
            let bad = self.code.new_label();
            let good = self.code.new_label();
            self.code.emit(|e| {
                e.sub_imm(TMP1, t, 2, false)?;
                e.ldr_uoff(TMP2, TMP1, 0)
            });
            if self.always_one_of(pos, type_id::INTEGER | type_id::ALWAYS_BOXED) {
                self.code.emit(|e| {
                    e.tst_imm(p, 1)?;
                    e.ccmp_imm(p, 0xf, 0b0100, Cond::Ne)
                });
            } else {
                self.code.emit(|e| {
                    e.and_imm(Gpr::x(10), p, TAG_IMMED1_MASK)?;
                    e.cmp_imm(Gpr::x(10), TAG_IMMED1_SMALL, false)?;
                    e.ccmp_imm(p, 0xf, 0b0100, Cond::Eq)
                });
            }
            self.code.b_cond(Cond::Eq, bad);
            self.code.emit(|e| {
                e.asr_imm(Gpr::x(10), p, 4)?;
                e.cmp_reg(Gpr::x(10), TMP2, Shift::Lsr, 6)
            });
            self.code.b_cond(Cond::Ls, good);
            self.code.bind(bad);
            self.mov_arg_to_reg(ARG1, pos);
            self.mov_var(ARG2, t);
            self.fragment_call(self.ga(GlobalLabels::HandleElementErrorShared));
            self.code.bind(good);
            self.code
                .emit(|e| e.ldr_regoff(output.reg, TMP1, Gpr::x(10), 3));
            return self.flush_var(output);
        }
        // Too much code to inline: call a helper fragment.
        self.mov_arg_to_reg(ARG1, pos);
        self.mov_arg_to_reg(ARG2, tuple);
        if fail.get() != 0 {
            self.fragment_call(self.ga(GlobalLabels::BifElementGuardShared));
            let fail_label = self.resolve_beam_label(fail);
            self.code.cbz(ARG1, fail_label);
        } else {
            self.fragment_call(self.ga(GlobalLabels::BifElementBodyShared));
        }
        let dst = self.pair_destination(destination, ARG1);
        self.mov_var(dst.reg, ARG1);
        self.flush_var(dst);
    }
}
