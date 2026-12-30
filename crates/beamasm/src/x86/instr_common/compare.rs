//! The comparison instructions: `is_eq_exact`, `is_ne_exact`, `is_eq`, `is_ne`, `is_lt`, `is_ge`,
//! `is_ge_lt`, `is_ge_ge`, `is_int_in_range`, `is_int_ge` and `is_in_range`, with the literal checks
//! that pick the cheapest comparison.
//!
//! Port of erts/emulator/beam/jit/x86/instr_common.cpp, OTP-29.1.1.

use super::{
    BIG_TAG_MASK, BITSTRING_TAG_MASK, HEADER_SUB_BITS, NIL, TAG_HEADER_FLONUM,
    TAG_HEADER_HEAP_BITS, TAG_HEADER_MASK, TAG_HEADER_POS_BIG, TAG_IMMED1_MASK, TAG_IMMED1_SMALL,
    arg_ref,
};
use crate::common::args::{ArgVal, Type};
use crate::common::types::{BeamModuleAssemblerCommon, type_id};
use crate::x86::beam_asm::register::{ARG1, ARG1D, ARG2, ARG2D, ARG3, ARG4, RET, RETB, RETD};
use crate::x86::beam_asm::{
    Distance, TAG_PRIMARY_MASK, Update, emit_boxed_val, get_car_ref, get_cdr_ref,
};
use crate::x86::beam_asm_global::GlobalLabels;
use crate::x86::beam_asm_module::{BeamModuleAssembler, arg_label};
use crate::x86::rt::addr;
use arinsal_term::TermKind;
use arinsal_term::raw::{Cons, Tuple, bitstring_extent, term_from_bits};
use arinsal_x64::enc;
use arinsal_x64::enc::CondCode;

const TAG_HEADER_NEG_BIG: i64 = 0x0c;

const MAP_HEADER_FLATMAP: i64 = 0x12c;

const SUB_BITS_START_OFFSET: i32 = 16;

const SUB_BITS_END_OFFSET: i32 = 24;

fn is_int32(value: i64) -> bool {
    value as i32 as i64 == value
}

fn literal_is_list_of_immediates(term: arinsal_term::Term) -> Option<(usize, arinsal_term::Term)> {
    let mut current = term;
    let mut len = 0;
    let mut first = None;
    loop {
        if current == arinsal_term::Term::NIL {
            return Some((len, first.unwrap_or(arinsal_term::Term::NIL)));
        }
        let cell = Cons::try_from(current).ok()?;
        let head = cell.head();
        if !head.is_immed() {
            return None;
        }
        first.get_or_insert(head);
        len += 1;
        current = cell.tail();
    }
}

fn literal_is_shallow_boxed(term: arinsal_term::Term) -> bool {
    if term.classify() == TermKind::Tuple {
        return Tuple::try_from(term)
            .is_ok_and(|tuple| tuple.elements().all(|value| value.is_immed()));
    }
    let Some(header) = term.header() else {
        return false;
    };
    let subtag = (header as i64) & BIG_TAG_MASK;
    matches!(subtag, TAG_HEADER_POS_BIG | TAG_HEADER_NEG_BIG) || header as i64 == TAG_HEADER_FLONUM
}

fn literal_is_empty_bitstring(term: arinsal_term::Term) -> bool {
    bitstring_extent(term).is_some_and(|(_, bits)| bits == 0)
}

fn literal_is_empty_map(term: arinsal_term::Term) -> bool {
    term.classify() == TermKind::Map
        && term.is_flatmap()
        && term
            .flatmap_keys_tuple()
            .and_then(|keys| Tuple::try_from(keys).ok())
            .is_some_and(|tuple| tuple.arity() == 0)
}

fn immediate_word(arg: ArgVal) -> i64 {
    match arg {
        ArgVal {
            ty: Type::Immediate,
            val: word,
        } => word as i64,
        _ => unreachable!("immediate operand"),
    }
}

impl BeamModuleAssembler {
    /// Emits the tag-only inequality test shared by exact comparisons.
    // Port of erts/emulator/beam/jit/x86/beam_asm.hpp:1814-1857
    // (emit_is_unequal_based_on_tags), OTP-29.1.1.
    fn emit_is_unequal_based_on_tags(
        &mut self,
        unequal: arinsal_x64::buf::Label,
        src1: ArgVal,
        reg1: arinsal_x64::enc::Gp,
        src2: ArgVal,
        reg2: arinsal_x64::enc::Gp,
        distance: Distance,
    ) {
        if self.always_one_of(src1, type_id::ALWAYS_BOXED) {
            return self.emit_is_boxed(unequal, reg2, distance);
        }
        if self.always_one_of(src2, type_id::ALWAYS_BOXED) {
            return self.emit_is_boxed(unequal, reg1, distance);
        }
        if self.exact_type(src1, type_id::CONS) {
            return self.emit_is_cons(unequal, reg2, distance);
        }
        if self.exact_type(src2, type_id::CONS) {
            return self.emit_is_cons(unequal, reg1, distance);
        }

        self.asm.emit(|e| e.mov_rr(RETD, reg1.r32()));
        self.asm.emit(|e| e.or_rr(RETD, reg2.r32()));
        if self.never_one_of(src1, type_id::CONS) || self.never_one_of(src2, type_id::CONS) {
            return self.emit_is_boxed(unequal, RET, distance);
        }
        // erts asks for AlwaysBoxed here and takes two equal integers, pids or ports beyond the
        // immediate ones for unequal when a type is "a list or an integer".
        if self.never_one_of(src1, type_id::MAYBE_BOXED)
            || self.never_one_of(src2, type_id::MAYBE_BOXED)
        {
            return self.emit_is_cons(unequal, RET, distance);
        }
        self.asm.emit(|e| e.and_ri(RETB, TAG_PRIMARY_MASK as i64));
        self.asm.emit(|e| e.cmp_ri(RETB, TAG_PRIMARY_MASK as i64));
        self.asm.jcc_dist(CondCode::E, unequal, distance);
    }

    /// Leaves ZF set when both comparison operands must be immediate terms.
    // Port of erts/emulator/beam/jit/x86/beam_asm.hpp:1859-1882
    // (emit_are_both_immediate), OTP-29.1.1.
    fn emit_are_both_immediate(
        &mut self,
        src1: ArgVal,
        reg1: arinsal_x64::enc::Gp,
        src2: ArgVal,
        reg2: arinsal_x64::enc::Gp,
    ) {
        if self.always_immediate(src1) {
            self.asm.emit(|e| e.mov_rr(RETD, reg2.r32()));
        } else if self.always_immediate(src2) {
            self.asm.emit(|e| e.mov_rr(RETD, reg1.r32()));
        } else {
            self.asm.emit(|e| e.mov_rr(RETD, reg1.r32()));
            self.asm.emit(|e| e.and_rr(RETD, reg2.r32()));
        }
        self.asm.emit(|e| e.and_ri(RETB, TAG_PRIMARY_MASK as i64));
        self.asm.emit(|e| e.cmp_ri(RETB, TAG_PRIMARY_MASK as i64))
    }

    /// Exact equality with literal-specialized list, shallow-boxed, bitstring and map cases.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1820-1972
    // (emit_is_eq_exact), OTP-29.1.1.
    pub fn emit_is_eq_exact(&mut self, fail: ArgVal, x: ArgVal, y: ArgVal) {
        let fail = self.resolve_beam_label(arg_label(fail));
        if let ArgVal {
            ty: Type::Literal,
            val: index,
        } = y
        {
            let literal = term_from_bits(self.beamfile_get_literal(index as i64));
            if let Some((len, head)) = literal_is_list_of_immediates(literal) {
                if len == 1 {
                    let head = head.word() as i64;
                    self.mov_arg_to_reg(RET, x);
                    if !self.exact_type(x, type_id::CONS) {
                        self.emit_is_cons(fail, RET, Distance::Long);
                    }
                    let ptr = self.asm.emit_ptr_val(RET, RET);
                    if is_int32(head) {
                        self.asm.emit(|e| e.cmp_mi(get_car_ref(ptr, 8), head));
                    } else {
                        self.asm.mov_imm(ARG1, head as u64);
                        self.asm.emit(|e| e.cmp_mr(get_car_ref(ptr, 8), ARG1));
                    }
                    self.asm.jcc(CondCode::NE, fail);
                    self.asm.emit(|e| e.cmp_mi(get_cdr_ref(ptr, 8), NIL));
                    self.asm.jcc(CondCode::NE, fail);
                    return;
                }
                self.mov_arg_to_reg(ARG2, y);
                self.mov_arg_to_reg(ARG1, x);
                let fragment = self.ga_get(GlobalLabels::IsEqExactListShared);
                self.safe_fragment_call(fragment);
                return {
                    self.asm.jcc(CondCode::NE, fail);
                };
            }
            if literal_is_shallow_boxed(literal) {
                self.mov_arg_to_reg(ARG2, y);
                self.mov_arg_to_reg(ARG1, x);
                let fragment = self.ga_get(GlobalLabels::IsEqExactShallowBoxedShared);
                self.safe_fragment_call(fragment);
                return {
                    self.asm.jcc(CondCode::NE, fail);
                };
            }
            if literal_is_empty_bitstring(literal) {
                self.mov_arg_to_reg(ARG2, x);
                self.emit_is_boxed_source(fail, x, ARG2, Distance::Long);
                let boxed = self.asm.emit_ptr_val(ARG2, ARG2);
                self.asm
                    .emit(|e| e.mov_rm(ARG1, emit_boxed_val(boxed, 8, 8)));
                let not_sub_bits = self.asm.new_label();
                if self.masked_types(x, type_id::MAYBE_BOXED) == type_id::BITSTRING {
                    self.asm
                        .emit(|e| e.cmp_mi(emit_boxed_val(boxed, 0, 8), HEADER_SUB_BITS));
                } else {
                    self.asm
                        .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed, 0, 4)));
                    self.asm.emit(|e| e.cmp_ri(RETD, HEADER_SUB_BITS));
                }
                self.asm.short_jcc(CondCode::NE, not_sub_bits);
                self.asm
                    .emit(|e| e.mov_rm(ARG1, emit_boxed_val(boxed, SUB_BITS_END_OFFSET, 8)));
                self.asm
                    .emit(|e| e.sub_rm(ARG1, emit_boxed_val(boxed, SUB_BITS_START_OFFSET, 8)));
                self.asm.bind(not_sub_bits);
                if self.masked_types(x, type_id::MAYBE_BOXED) == type_id::BITSTRING {
                    self.asm.emit(|e| e.test_rr(ARG1, ARG1));
                } else {
                    self.asm.emit(|e| e.and_ri(RETD, BITSTRING_TAG_MASK));
                    self.asm.emit(|e| e.sub_ri(RETD, TAG_HEADER_HEAP_BITS));
                    self.asm.emit(|e| e.or_rr(RETD, ARG1D));
                }
                return {
                    self.asm.jcc(CondCode::NE, fail);
                };
            }
            if literal_is_empty_map(literal) {
                self.mov_arg_to_reg(ARG1, x);
                self.emit_is_boxed_source(fail, x, ARG1, Distance::Long);
                let boxed = self.asm.emit_ptr_val(ARG1, ARG1);
                self.asm
                    .emit(|e| e.cmp_mi(emit_boxed_val(boxed, 0, 4), MAP_HEADER_FLATMAP));
                self.asm.jcc(CondCode::NE, fail);
                self.asm.emit(|e| e.cmp_mi(emit_boxed_val(boxed, 8, 4), 0));
                return {
                    self.asm.jcc(CondCode::NE, fail);
                };
            }
        }

        if x.is_register() && self.always_immediate(y) {
            self.cmp_arg_mem(arg_ref(x, 8), y, ARG1);
            self.preserve_cache(&[], &[], |m| {
                m.asm.jcc(CondCode::NE, fail);
            });
            return;
        }

        let next = self.asm.new_label();
        self.mov_arg_to_reg(ARG2, y);
        self.mov_arg_to_reg(ARG1, x);
        self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
        self.asm.short_jcc(CondCode::E, next);
        if self.exact_type(x, type_id::INTEGER) && self.exact_type(y, type_id::INTEGER) {
            self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
            self.asm.emit(|e| e.or_rr(RETD, ARG2D));
            self.asm.emit_test_boxed(RET);
            self.asm.jcc(CondCode::NE, fail);
        } else if !self.always_same_types(x, y) {
            // Port of instr_common.cpp:1948-1953: fail immediately when pointer tags differ.
            self.emit_is_unequal_based_on_tags(fail, x, ARG1, y, ARG2, Distance::Long);
        }
        if self.always_one_of(x, type_id::INTEGER | type_id::FLOAT)
            || self.always_one_of(y, type_id::INTEGER | type_id::FLOAT)
        {
            let fragment = self.ga_get(GlobalLabels::IsEqExactShallowBoxedShared);
            self.safe_fragment_call(fragment);
            self.asm.jcc(CondCode::NE, fail);
        } else {
            self.asm.emit_enter_runtime(Update::NONE);
            self.asm.runtime_call(addr(super::rt::eq as *const ()));
            self.asm.emit_leave_runtime(Update::NONE);
            self.asm.emit(|e| e.test_rr(RETD, RETD));
            self.asm.jcc(CondCode::E, fail);
        }
        self.asm.bind(next);
    }

    /// Exact non-equality with literal-specialized checks matching the equality emitter.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1974-2178
    // (emit_is_ne_exact), OTP-29.1.1.
    pub fn emit_is_ne_exact(&mut self, fail: ArgVal, x: ArgVal, y: ArgVal) {
        let fail = self.resolve_beam_label(arg_label(fail));
        if let ArgVal {
            ty: Type::Literal,
            val: index,
        } = y
        {
            let literal = term_from_bits(self.beamfile_get_literal(index as i64));
            if let Some((len, head)) = literal_is_list_of_immediates(literal) {
                if len == 1 {
                    let next = self.asm.new_label();
                    let head = head.word() as i64;
                    self.mov_arg_to_reg(RET, x);
                    if !self.exact_type(x, type_id::CONS) {
                        self.emit_is_cons(next, RET, Distance::Short);
                    }
                    let ptr = self.asm.emit_ptr_val(RET, RET);
                    if is_int32(head) {
                        self.asm.emit(|e| e.cmp_mi(get_car_ref(ptr, 8), head));
                    } else {
                        self.asm.mov_imm(ARG1, head as u64);
                        self.asm.emit(|e| e.cmp_mr(get_car_ref(ptr, 8), ARG1));
                    }
                    self.asm.short_jcc(CondCode::NE, next);
                    self.asm.emit(|e| e.cmp_mi(get_cdr_ref(ptr, 8), NIL));
                    self.asm.jcc(CondCode::E, fail);
                    return {
                        self.asm.bind(next);
                    };
                }
                self.mov_arg_to_reg(ARG2, y);
                self.mov_arg_to_reg(ARG1, x);
                let fragment = self.ga_get(GlobalLabels::IsEqExactListShared);
                self.safe_fragment_call(fragment);
                return {
                    self.asm.jcc(CondCode::E, fail);
                };
            }
            if literal_is_shallow_boxed(literal) {
                self.mov_arg_to_reg(ARG2, y);
                self.mov_arg_to_reg(ARG1, x);
                let fragment = self.ga_get(GlobalLabels::IsEqExactShallowBoxedShared);
                self.safe_fragment_call(fragment);
                return {
                    self.asm.jcc(CondCode::E, fail);
                };
            }
            if literal_is_empty_bitstring(literal) {
                let next = self.asm.new_label();
                self.mov_arg_to_reg(ARG2, x);
                self.emit_is_boxed_source(next, x, ARG2, Distance::Short);
                let boxed = self.asm.emit_ptr_val(ARG2, ARG2);
                self.asm
                    .emit(|e| e.mov_rm(ARG1, emit_boxed_val(boxed, 8, 8)));
                let not_sub_bits = self.asm.new_label();
                if self.masked_types(x, type_id::MAYBE_BOXED) == type_id::BITSTRING {
                    self.asm
                        .emit(|e| e.cmp_mi(emit_boxed_val(boxed, 0, 8), HEADER_SUB_BITS));
                } else {
                    self.asm
                        .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed, 0, 4)));
                    self.asm.emit(|e| e.cmp_ri(RETD, HEADER_SUB_BITS));
                }
                self.asm.short_jcc(CondCode::NE, not_sub_bits);
                self.asm
                    .emit(|e| e.mov_rm(ARG1, emit_boxed_val(boxed, SUB_BITS_END_OFFSET, 8)));
                self.asm
                    .emit(|e| e.sub_rm(ARG1, emit_boxed_val(boxed, SUB_BITS_START_OFFSET, 8)));
                self.asm.bind(not_sub_bits);
                if self.masked_types(x, type_id::MAYBE_BOXED) == type_id::BITSTRING {
                    self.asm.emit(|e| e.test_rr(ARG1, ARG1));
                } else {
                    self.asm.emit(|e| e.and_ri(RETD, BITSTRING_TAG_MASK));
                    self.asm.emit(|e| e.sub_ri(RETD, TAG_HEADER_HEAP_BITS));
                    self.asm.emit(|e| e.or_rr(RETD, ARG1D));
                }
                self.asm.jcc(CondCode::E, fail);
                return {
                    self.asm.bind(next);
                };
            }
            if literal_is_empty_map(literal) {
                let next = self.asm.new_label();
                self.mov_arg_to_reg(ARG1, x);
                self.emit_is_boxed_source(next, x, ARG1, Distance::Short);
                let boxed = self.asm.emit_ptr_val(ARG1, ARG1);
                self.asm
                    .emit(|e| e.cmp_mi(emit_boxed_val(boxed, 0, 4), MAP_HEADER_FLATMAP));
                self.asm.short_jcc(CondCode::NE, next);
                self.asm.emit(|e| e.cmp_mi(emit_boxed_val(boxed, 8, 4), 0));
                self.asm.jcc(CondCode::E, fail);
                return {
                    self.asm.bind(next);
                };
            }
        }

        if x.is_register() && self.always_immediate(y) {
            self.cmp_arg_mem(arg_ref(x, 8), y, ARG1);
            return self.preserve_cache(&[], &[], |m| {
                m.asm.jcc(CondCode::E, fail);
            });
        }

        let next = self.asm.new_label();
        self.mov_arg_to_reg(ARG2, y);
        self.mov_arg_to_reg(ARG1, x);
        self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
        self.asm.jcc(CondCode::E, fail);
        if self.exact_type(x, type_id::INTEGER) && self.exact_type(y, type_id::INTEGER) {
            self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
            self.asm.emit(|e| e.or_rr(RETD, ARG2D));
            self.asm.emit_test_boxed(RET);
            self.asm.short_jcc(CondCode::NE, next);
        } else if !self.always_same_types(x, y) {
            self.emit_is_unequal_based_on_tags(next, x, ARG1, y, ARG2, Distance::Short);
        }
        if self.always_one_of(x, type_id::INTEGER | type_id::FLOAT)
            || self.always_one_of(y, type_id::INTEGER | type_id::FLOAT)
        {
            let fragment = self.ga_get(GlobalLabels::IsEqExactShallowBoxedShared);
            self.safe_fragment_call(fragment);
            self.asm.jcc(CondCode::E, fail);
        } else {
            self.asm.emit_enter_runtime(Update::NONE);
            self.asm.runtime_call(addr(super::rt::eq as *const ()));
            self.asm.emit_leave_runtime(Update::NONE);
            self.asm.emit(|e| e.test_rr(RETD, RETD));
            self.asm.jcc(CondCode::NE, fail);
        }
        self.asm.bind(next);
    }

    /// Arithmetic equality, including the fast immediate and float paths.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2181-2204 (emit_is_eq), OTP-29.1.1.
    pub fn emit_is_eq(&mut self, fail: ArgVal, lhs: ArgVal, rhs: ArgVal) {
        let fail = self.resolve_beam_label(arg_label(fail));
        let next = self.asm.new_label();
        self.mov_arg_to_reg(ARG2, rhs);
        self.mov_arg_to_reg(ARG1, lhs);
        self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
        self.asm.short_jcc(CondCode::E, next);
        if self.always_one_of(lhs, type_id::CONS | type_id::ALWAYS_BOXED)
            || self.always_one_of(rhs, type_id::CONS | type_id::ALWAYS_BOXED)
        {
            // erts omits the immediate test when either operand cannot be immediate.
        } else {
            self.emit_are_both_immediate(lhs, ARG1, rhs, ARG2);
            self.asm.jcc(CondCode::E, fail);
        }
        let fragment = self.ga_get(GlobalLabels::ArithEqShared);
        self.safe_fragment_call(fragment);
        self.asm.jcc(CondCode::NE, fail);
        self.asm.bind(next);
    }

    /// Arithmetic non-equality, including the fast immediate and float paths.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2206-2219 (emit_is_ne), OTP-29.1.1.
    pub fn emit_is_ne(&mut self, fail: ArgVal, lhs: ArgVal, rhs: ArgVal) {
        let fail = self.resolve_beam_label(arg_label(fail));
        let next = self.asm.new_label();
        self.mov_arg_to_reg(ARG2, rhs);
        self.mov_arg_to_reg(ARG1, lhs);
        self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
        self.asm.jcc(CondCode::E, fail);
        if !(self.always_one_of(lhs, type_id::CONS | type_id::ALWAYS_BOXED)
            || self.always_one_of(rhs, type_id::CONS | type_id::ALWAYS_BOXED))
        {
            self.emit_are_both_immediate(lhs, ARG1, rhs, ARG2);
            self.asm.short_jcc(CondCode::E, next);
        }
        let fragment = self.ga_get(GlobalLabels::ArithEqShared);
        self.safe_fragment_call(fragment);
        self.asm.jcc(CondCode::E, fail);
        self.asm.bind(next);
    }

    /// Emits Erlang term ordering for the `is_lt` guard instruction.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2321-2416 (emit_is_lt), OTP-29.1.1.
    pub fn emit_is_lt(&mut self, fail: ArgVal, lhs: ArgVal, rhs: ArgVal) {
        let fail = self.resolve_beam_label(arg_label(fail));
        let generic = self.asm.new_label();
        let do_jge = self.asm.new_label();
        let next = self.asm.new_label();
        let both_small = self.always_small(lhs) && self.always_small(rhs);
        let mut need_generic = !both_small;
        let never_small = lhs.is_literal() || rhs.is_literal();
        self.mov_arg_to_reg(ARG2, rhs);
        self.mov_arg_to_reg(ARG1, lhs);

        if both_small {
        } else if self.always_small(lhs)
            && self.exact_type(rhs, type_id::INTEGER)
            && self.get_type_entry(rhs).min.is_some()
        {
            need_generic = false;
            self.asm.emit_is_not_boxed(next, ARG2, Distance::Short);
        } else if self.always_small(lhs)
            && self.exact_type(rhs, type_id::INTEGER)
            && self.get_type_entry(rhs).max.is_some()
        {
            need_generic = false;
            self.asm.emit_is_not_boxed(fail, ARG2, Distance::Long);
        } else if self.exact_type(lhs, type_id::INTEGER)
            && self.get_type_entry(lhs).min.is_some()
            && self.always_small(rhs)
        {
            need_generic = false;
            self.asm.emit_is_not_boxed(fail, ARG1, Distance::Long);
        } else if self.exact_type(lhs, type_id::INTEGER)
            && self.get_type_entry(lhs).max.is_some()
            && self.always_small(rhs)
        {
            self.asm.emit_is_not_boxed(next, ARG1, Distance::Short);
        } else if never_small {
            self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
            self.asm.short_jcc(CondCode::E, do_jge);
        } else if self.always_one_of(lhs, type_id::INTEGER | type_id::ALWAYS_BOXED)
            && self.always_one_of(rhs, type_id::INTEGER | type_id::ALWAYS_BOXED)
        {
            if self.always_small(lhs) {
                self.asm.emit_is_not_boxed(generic, ARG2, Distance::Short);
            } else if self.always_small(rhs) {
                self.asm.emit_is_not_boxed(generic, ARG1, Distance::Short);
            } else {
                self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
                self.asm.emit(|e| e.and_rr(RETD, ARG2D));
                self.asm.emit_is_not_boxed(generic, RET, Distance::Short);
            }
        } else {
            if self.always_small(rhs) {
                self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
            } else if self.always_small(lhs) {
                self.asm.emit(|e| e.mov_rr(RETD, ARG2D));
            } else {
                self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
                self.asm.short_jcc(CondCode::E, do_jge);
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
                self.asm.short_jmp(do_jge);
            }
        }
        self.asm.bind(generic);
        if need_generic {
            let fragment = self.ga_get(GlobalLabels::ArithCompareShared);
            self.safe_fragment_call(fragment);
        }
        self.asm.bind(do_jge);
        self.asm.jcc(CondCode::GE, fail);
        self.asm.bind(next);
    }

    /// Emits Erlang term ordering for the `is_ge` guard instruction.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2418-2575 (emit_is_ge), OTP-29.1.1.
    pub fn emit_is_ge(&mut self, fail: ArgVal, lhs: ArgVal, rhs: ArgVal) {
        let fail = self.resolve_beam_label(arg_label(fail));
        let both_small = self.always_small(lhs) && self.always_small(rhs);
        if both_small
            && lhs.is_register()
            && matches!(
                rhs,
                ArgVal {
                    ty: Type::Immediate,
                    ..
                }
            )
            && is_int32(immediate_word(rhs))
        {
            let imm = immediate_word(rhs);
            let mem = arg_ref(lhs, 8);
            return self.preserve_cache(&[], &[], |m| {
                m.asm.emit(|e| e.cmp_mi(mem, imm));
                {
                    m.asm.jcc(CondCode::L, fail);
                }
            });
        } else if both_small
            && rhs.is_register()
            && matches!(
                lhs,
                ArgVal {
                    ty: Type::Immediate,
                    ..
                }
            )
            && is_int32(immediate_word(lhs))
        {
            let imm = immediate_word(lhs);
            let mem = arg_ref(rhs, 8);
            return self.preserve_cache(&[], &[], |m| {
                m.asm.emit(|e| e.cmp_mi(mem, imm));
                {
                    m.asm.jcc(CondCode::G, fail);
                }
            });
        }

        let generic = self.asm.new_label();
        let small = self.asm.new_label();
        let do_jl = self.asm.new_label();
        let next = self.asm.new_label();
        let mut need_generic = !both_small;
        let never_small = lhs.is_literal() || rhs.is_literal();
        self.mov_arg_to_reg(ARG2, rhs);
        self.mov_arg_to_reg(ARG1, lhs);

        if both_small {
        } else if self.always_small(lhs)
            && self.exact_type(rhs, type_id::INTEGER)
            && self.get_type_entry(rhs).min.is_some()
        {
            need_generic = false;
            self.asm.emit_is_not_boxed(fail, ARG2, Distance::Long);
        } else if self.always_small(lhs)
            && self.exact_type(rhs, type_id::INTEGER)
            && self.get_type_entry(rhs).max.is_some()
        {
            need_generic = false;
            self.asm.emit_is_not_boxed(next, ARG2, Distance::Short);
        } else if self.exact_type(lhs, type_id::INTEGER)
            && self.get_type_entry(lhs).max.is_some()
            && self.always_small(rhs)
        {
            need_generic = false;
            self.asm.emit_is_not_boxed(fail, ARG1, Distance::Long);
        } else if self.exact_type(lhs, type_id::INTEGER)
            && self.get_type_entry(lhs).min.is_some()
            && self.always_small(rhs)
        {
            need_generic = false;
            self.asm.emit_is_not_boxed(next, ARG1, Distance::Short);
        } else if self.exact_type(lhs, type_id::INTEGER) && self.always_small(rhs) {
            let sign_bit = TAG_HEADER_NEG_BIG - TAG_HEADER_POS_BIG;
            need_generic = false;
            self.emit_is_boxed(small, ARG1, Distance::Short);
            let boxed = self.asm.emit_ptr_val(ARG1, ARG1);
            self.asm
                .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed, 0, 4)));
            self.asm.emit(|e| e.test_ri(RETB, sign_bit));
            self.asm.jcc(CondCode::NE, fail);
            self.asm.short_jmp(next);
        } else if self.always_small(lhs) && self.exact_type(rhs, type_id::INTEGER) {
            need_generic = false;
            self.emit_is_boxed(small, ARG2, Distance::Short);
            let boxed = self.asm.emit_ptr_val(ARG2, ARG2);
            self.asm
                .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed, 0, 4)));
            self.asm.emit(|e| e.and_ri(RETB, TAG_HEADER_MASK));
            self.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_NEG_BIG));
            self.asm.short_jmp(do_jl);
        } else if never_small {
            self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
            self.asm.short_jcc(CondCode::E, next);
        } else if self.always_one_of(lhs, type_id::INTEGER | type_id::ALWAYS_BOXED)
            && self.always_one_of(rhs, type_id::INTEGER | type_id::ALWAYS_BOXED)
        {
            if self.always_small(lhs) {
                self.asm.emit_is_not_boxed(generic, ARG2, Distance::Short);
            } else if self.always_small(rhs) {
                self.asm.emit_is_not_boxed(generic, ARG1, Distance::Short);
            } else {
                self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
                self.asm.emit(|e| e.and_rr(RETD, ARG2D));
                self.asm.emit_is_not_boxed(generic, RET, Distance::Short);
            }
        } else {
            if self.always_small(rhs) {
                self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
            } else if self.always_small(lhs) {
                self.asm.emit(|e| e.mov_rr(RETD, ARG2D));
            } else {
                self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
                self.asm.short_jcc(CondCode::E, next);
                self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
                self.asm.emit(|e| e.and_rr(RETD, ARG2D));
            }
            self.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
            self.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_SMALL));
            self.asm.short_jcc(CondCode::NE, generic);
        }

        self.asm.bind(small);
        if !never_small {
            self.cmp_preserve_cache_rr(ARG1, ARG2);
            if need_generic {
                self.asm.short_jmp(do_jl);
            }
        }
        self.asm.bind(generic);
        if need_generic {
            let fragment = self.ga_get(GlobalLabels::ArithCompareShared);
            self.safe_fragment_call(fragment);
        }
        self.asm.bind(do_jl);
        self.preserve_cache(&[], &[], |m| {
            m.asm.jcc(CondCode::L, fail);
        });
        self.asm.bind(next);
    }

    /// Checks the fused `Src >= A && Src < B` instruction.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2824-2855
    // (emit_is_ge_lt), OTP-29.1.1.
    pub fn emit_is_ge_lt(
        &mut self,
        fail1: ArgVal,
        fail2: ArgVal,
        src: ArgVal,
        a: ArgVal,
        b: ArgVal,
    ) {
        let fail1 = self.resolve_beam_label(arg_label(fail1));
        let fail2 = self.resolve_beam_label(arg_label(fail2));
        let generic = self.asm.new_label();
        let next = self.asm.new_label();
        self.mov_arg_to_reg(ARG2, a);
        self.mov_arg_to_reg(ARG3, b);
        self.mov_arg_to_reg(ARG1, src);
        self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
        self.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
        self.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_SMALL));
        self.asm.short_jcc(CondCode::NE, generic);
        self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
        self.asm.jcc(CondCode::L, fail1);
        self.asm.emit(|e| e.cmp_rr(ARG3, ARG1));
        self.asm.jcc(CondCode::GE, fail2);
        self.asm.short_jmp(next);
        self.asm.bind(generic);
        let fragment = self.ga_get(GlobalLabels::IsGeLtShared);
        self.safe_fragment_call(fragment);
        self.asm.jcc(CondCode::L, fail1);
        self.asm.jcc(CondCode::G, fail2);
        self.asm.bind(next);
    }

    /// Checks two inclusive lower bounds while loading the source once when its type is small.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2858-2886
    // (emit_is_ge_ge), OTP-29.1.1.
    pub fn emit_is_ge_ge(
        &mut self,
        fail1: ArgVal,
        fail2: ArgVal,
        src: ArgVal,
        a: ArgVal,
        b: ArgVal,
    ) {
        if !self.always_small(src) {
            self.emit_is_ge(fail1, src, a);
            return self.emit_is_ge(fail2, src, b);
        }
        let fail1 = self.resolve_beam_label(arg_label(fail1));
        let fail2 = self.resolve_beam_label(arg_label(fail2));
        self.mov_arg_to_reg(RET, src);
        self.sub(RET, immediate_word(a), ARG1);
        self.preserve_cache(&[], &[], |m| {
            m.asm.jcc(CondCode::L, fail1);
        });
        self.cmp(RET, immediate_word(b).wrapping_sub(immediate_word(a)), ARG1);
        self.preserve_cache(&[], &[], |m| {
            m.asm.jcc(CondCode::B, fail2);
        })
    }

    /// Checks that a small integer lies in an inclusive range.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2889-2915
    // (emit_is_int_in_range), OTP-29.1.1.
    pub fn emit_is_int_in_range(&mut self, fail: ArgVal, src: ArgVal, min: ArgVal, max: ArgVal) {
        let fail = self.resolve_beam_label(arg_label(fail));
        self.mov_arg_to_reg(RET, src);
        self.sub(RET, immediate_word(min), ARG1);
        self.preserve_cache(&[RET], &[], |m| {
            m.asm.emit(|e| e.test_ri(RETB, TAG_IMMED1_MASK));
            {
                m.asm.jcc(CondCode::NE, fail);
            }
        });
        self.cmp(
            RET,
            immediate_word(max).wrapping_sub(immediate_word(min)),
            ARG1,
        );
        self.preserve_cache(&[], &[], |m| {
            m.asm.jcc(CondCode::A, fail);
        })
    }

    /// Checks that an integer is greater than or equal to a small lower bound.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2917-2960
    // (emit_is_int_ge), OTP-29.1.1.
    pub fn emit_is_int_ge(&mut self, fail: ArgVal, src: ArgVal, min: ArgVal) {
        let fail = self.resolve_beam_label(arg_label(fail));
        let small = self.asm.new_label();
        let bignum_fail = self.asm.new_label();
        let bignum_next = self.asm.new_label();
        let src_reg = enc::RCX;
        self.mov_arg_to_reg(src_reg, src);
        if self.always_one_of(src, type_id::INTEGER | type_id::ALWAYS_BOXED) {
            self.emit_is_boxed_source(small, src, src_reg, Distance::Long);
        } else {
            self.preserve_cache(&[RET], &[], |m| {
                m.asm.emit(|e| e.mov_rr(RETD, src_reg.r32()));
                m.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
                m.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_SMALL));
                {
                    m.asm.short_jcc(CondCode::E, small);
                }
            });
            self.emit_is_boxed_source(fail, src, src_reg, Distance::Long);
        }
        let boxed = self.asm.emit_ptr_val(src_reg, src_reg);
        self.preserve_cache(&[RET], &[], |m| {
            m.asm.emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed, 0, 4)));
            m.asm.emit(|e| e.and_ri(RETB, TAG_HEADER_MASK));
            m.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_POS_BIG));
            m.asm.short_jcc(CondCode::E, bignum_next);
            m.asm.bind(bignum_fail);
            m.asm.jmp(fail);
            m.asm.bind(small);
            m.cmp(src_reg, immediate_word(min), RET);
            {
                m.asm.short_jcc(CondCode::L, bignum_fail);
            }
        });
        self.asm.bind(bignum_next);
    }

    /// Tests whether Src is inside the inclusive range [Min, Max].
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2654-2773
    // (emit_is_in_range), OTP-29.1.1.
    pub fn emit_is_in_range(
        &mut self,
        small_fail: ArgVal,
        large_fail: ArgVal,
        src: ArgVal,
        min: ArgVal,
        max: ArgVal,
    ) {
        let small_fail = self.resolve_beam_label(arg_label(small_fail));
        let large_fail = self.resolve_beam_label(arg_label(large_fail));
        let same_fail = small_fail == large_fail;
        let next = self.asm.new_label();
        let generic = self.asm.new_label();
        let mut need_generic = true;
        // erts `goto test_done` after the combined small+range check
        // (instr_common.cpp:2690-2711): skip the second range test, keep the generic fragment.
        let mut skip_small_range = false;
        self.mov_arg_to_reg(ARG1, src);

        if self.always_small(src) {
            need_generic = false;
        } else if self.always_one_of(src, type_id::INTEGER | type_id::ALWAYS_BOXED) {
            if same_fail && self.never_one_of(src, type_id::FLOAT) {
                need_generic = false;
                self.preserve_cache(&[], &[], |m| {
                    m.asm.emit(|e| e.test_ri(ARG1.r8(), 1));
                    {
                        m.asm.jcc(CondCode::E, small_fail);
                    }
                });
            } else {
                self.asm.emit(|e| e.test_ri(ARG1.r8(), 1));
                self.asm.short_jcc(CondCode::E, generic);
            }
        } else if same_fail {
            let min_imm = immediate_word(min);
            let max_imm = immediate_word(max);
            self.asm.emit(|e| e.mov_rr(RET, ARG1));
            self.sub(RET, min_imm, ARG4);
            self.asm.emit(|e| e.test_ri(RETB, TAG_IMMED1_MASK));
            self.asm.jcc(CondCode::NE, generic);
            self.cmp(RET, max_imm.wrapping_sub(min_imm), ARG4);
            self.asm.jcc(CondCode::A, small_fail);
            skip_small_range = true;
        } else {
            self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
            self.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
            self.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_SMALL));
            self.asm.short_jcc(CondCode::NE, generic);
        }

        if !skip_small_range {
            if same_fail {
                self.preserve_cache(&[ARG1, RET], &[], |m| {
                    m.sub(ARG1, immediate_word(min), RET);
                    m.cmp(
                        ARG1,
                        immediate_word(max).wrapping_sub(immediate_word(min)),
                        RET,
                    );
                    {
                        m.asm.jcc(CondCode::A, small_fail);
                    }
                });
            } else {
                self.preserve_cache(&[RET], &[], |m| {
                    m.cmp_arg_reg(ARG1, min, RET);
                    m.asm.jcc(CondCode::L, small_fail);
                    m.cmp_arg_reg(ARG1, max, RET);
                    {
                        m.asm.jcc(CondCode::G, large_fail);
                    }
                });
            }
        }
        if need_generic {
            self.asm.short_jmp(next);
        }
        self.asm.bind(generic);
        if need_generic {
            self.mov_arg_to_reg(ARG2, min);
            self.mov_arg_to_reg(ARG3, max);
            let fragment = self.ga_get(GlobalLabels::IsInRangeShared);
            self.safe_fragment_call(fragment);
            if same_fail {
                self.asm.jcc(CondCode::NE, small_fail);
            } else {
                self.asm.jcc(CondCode::L, small_fail);
                self.asm.jcc(CondCode::G, large_fail);
            }
        }
        self.asm.bind(next);
    }
}
