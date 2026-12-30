//! AArch64 emitters for Erlang guard tests, comparisons, and guard BIFs.
//! Port of erts/emulator/beam/jit/arm/instr_common.cpp and instr_guard_bifs.cpp, OTP-29.1.1.

use crate::common::args::{
    ArgAtom, ArgConstant, ArgImmed, ArgLabel, ArgLiteral, ArgRegister, ArgSmall, ArgSource,
    ArgWord, ArgXRegister, Type,
};
use arinsal_a64::{
    buf::{CodeBuffer, Label},
    enc::{Cond, Gpr, Shift, Shifted, VecReg},
};
use arinsal_term::{
    Term, TermKind,
    raw::{Cons, Tuple, bitstring_extent, term_from_bits},
};

use super::beam_asm::{NUM_REGISTER_BACKED_XREGS, SUPER_TMP, tmp_mem_ref};
use super::dispatch::emit_raise_badarg;
use super::raise_frag::{enter_runtime_frame, leave_runtime_frame};
use crate::beam_asm_global::{BeamGlobalAssembler, GlobalLabels, runtime_call};
use crate::bif::{BIT_SIZE_MFA, BYTE_SIZE_MFA, HD_MFA, NODE_MFA, TL_MFA, TUPLE_SIZE_MFA};
use crate::common::process;
use crate::module::{ArgVal, BeamModuleAssembler};
use crate::rt::{self, addr};
use crate::types::{BeamModuleAssemblerCommon, type_id};
use crate::{Update, emit_enter_runtime, emit_leave_runtime};

const ARG1: Gpr = Gpr::x(0);
const ARG2: Gpr = Gpr::x(1);
const ARG3: Gpr = Gpr::x(2);
const ARG4: Gpr = Gpr::x(3);
const TMP1: Gpr = Gpr::x(8);
const TMP2: Gpr = Gpr::x(9);
const TMP3: Gpr = Gpr::x(10);
const TMP4: Gpr = Gpr::x(11);
const TMP5: Gpr = Gpr::x(12);
const TMP6: Gpr = Gpr::x(13);
const SCHEDULER_REGS: Gpr = Gpr::x(19);
const C_P: Gpr = Gpr::x(21);
const XREG0: Gpr = Gpr::x(25);
const TAG_IMMED1_MASK: u64 = 0xf;
const TAG_IMMED1_SIZE: u8 = 4;
const HEADER_FLONUM: u64 = (1 << 6) | 0x18;

impl BeamGlobalAssembler {
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1710, OTP-29.1.1.
    pub(super) fn emit_is_eq_exact_shallow_boxed_shared(&mut self) {
        let entry = self.label(GlobalLabels::IsEqExactShallowBoxedShared);
        let code = &mut self.code;
        let loop_label = code.new_label();
        let done = code.new_label();
        let not_equal = code.new_label();
        code.bind(entry);
        code.emit(|e| {
            e.orr_reg(
                TMP1,
                ARG1,
                Shifted {
                    reg: ARG2,
                    shift: Shift::Lsl,
                    amount: 0,
                },
            )
        });
        code.tbnz(TMP1, 0, not_equal);
        code.emit(|e| {
            e.and_imm(TMP1, ARG1, !7)?;
            e.ldr_uoff(TMP3, TMP1, 0)?;
            e.and_imm(TMP2, ARG2, !7)?;
            e.lsr_imm(ARG3, TMP3, 6)?;
            e.sub_imm(ARG3, ARG3, 1, false)
        });
        code.bind(loop_label);
        code.emit(|e| {
            e.ldp_post(TMP3, TMP4, TMP1, 16)?;
            e.ldp_post(TMP5, TMP6, TMP2, 16)?;
            e.cmp_reg(TMP3, TMP5, Shift::Lsl, 0)?;
            e.ccmp_reg(TMP4, TMP6, 0, Cond::Eq)
        });
        code.b_cond(Cond::Ne, done);
        code.emit(|e| e.subs_imm(ARG3, ARG3, 2, false));
        code.b_cond(Cond::Pl, loop_label);
        code.emit(|e| e.cmn_imm(ARG3, 2, false));
        code.b_cond(Cond::Eq, done);
        code.emit(|e| {
            e.ldr_uoff(TMP3, TMP1, 0)?;
            e.ldr_uoff(TMP5, TMP2, 0)?;
            e.cmp_reg(TMP3, TMP5, Shift::Lsl, 0)
        });
        code.bind(done);
        code.emit(|e| e.ret(Gpr::x(30)));
        code.bind(not_equal);
        code.emit(|e| {
            e.cmp_imm(TMP1, 0, false)?;
            e.ret(Gpr::x(30))
        });
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2460, OTP-29.1.1.
    pub(super) fn emit_is_in_range_shared(&mut self) {
        let entry = self.label(GlobalLabels::IsInRangeShared);
        let code = &mut self.code;
        let immediate = code.new_label();
        let generic_compare = code.new_label();
        let float_done = code.new_label();
        let done = code.new_label();
        let d0 = VecReg(0);
        let d1 = VecReg(1);
        let zero = Gpr::xzr();
        let lr = Gpr::x(30);

        code.bind(entry);
        code.tbnz(ARG1, 0, immediate);
        code.emit(|e| {
            e.ldur(TMP2, ARG1, -2)?;
            e.mov_const(TMP3, HEADER_FLONUM)?;
            e.cmp_reg(TMP2, TMP3, Shift::Lsl, 0)
        });
        code.b_cond(Cond::Ne, generic_compare);
        code.emit(|e| {
            e.ldur_d(d0, ARG1, 8 - 2)?;
            e.asr_imm(TMP1, ARG2, TAG_IMMED1_SIZE)?;
            e.scvtf_d_x(d1, TMP1)?;
            e.fcmpe(d0, d1)
        });
        code.b_cond(Cond::Mi, float_done);
        code.emit(|e| {
            e.asr_imm(TMP1, ARG3, TAG_IMMED1_SIZE)?;
            e.scvtf_d_x(d1, TMP1)?;
            e.fcmpe(d0, d1)
        });
        code.b_cond(Cond::Gt, float_done);
        code.emit(|e| e.tst_reg(zero, zero, Shift::Lsl, 0));
        code.bind(float_done);
        code.emit(|e| e.ret(lr));

        // A non-small immediate sorts above both bounds.
        code.bind(immediate);
        code.emit(|e| {
            e.mov_const(TMP1, 1)?;
            e.cmp_imm(TMP1, 0, false)?;
            e.ret(lr)
        });

        code.bind(generic_compare);
        let live = NUM_REGISTER_BACKED_XREGS as usize;
        let tmp_mem1 = tmp_mem_ref(0) as i16;
        enter_runtime_frame(code);
        emit_enter_runtime(code, live, Update::NONE);
        code.emit(|e| {
            e.stp(ARG1, ARG3, SCHEDULER_REGS, tmp_mem1)?;
            e.mov_reg(ARG3, zero)?;
            e.mov_reg(ARG4, zero)?;
            runtime_call(e, addr(rt::erts_cmp_compound as *const ()))?;
            e.tst_reg(ARG1, ARG1, Shift::Lsl, 0)
        });
        code.b_cond(Cond::Mi, done);
        code.emit(|e| {
            e.ldp(ARG1, ARG2, SCHEDULER_REGS, tmp_mem1)?;
            e.mov_reg(ARG3, zero)?;
            e.mov_reg(ARG4, zero)?;
            runtime_call(e, addr(rt::erts_cmp_compound as *const ()))?;
            e.tst_reg(ARG1, ARG1, Shift::Lsl, 0)
        });
        code.bind(done);
        emit_leave_runtime(code, live, Update::NONE);
        leave_runtime_frame(code);
        code.emit(|e| e.ret(lr));
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2642, OTP-29.1.1.
    pub(super) fn emit_is_ge_lt_shared(&mut self) {
        let entry = self.label(GlobalLabels::IsGeLtShared);
        let code = &mut self.code;
        let done = code.new_label();
        let live = NUM_REGISTER_BACKED_XREGS as usize;
        let tmp_mem1 = tmp_mem_ref(0) as i16;
        let zero = Gpr::xzr();
        code.bind(entry);
        enter_runtime_frame(code);
        emit_enter_runtime(code, live, Update::NONE);
        code.emit(|e| {
            e.stp(ARG1, ARG3, SCHEDULER_REGS, tmp_mem1)?;
            e.mov_reg(ARG3, zero)?;
            e.mov_reg(ARG4, zero)?;
            runtime_call(e, addr(rt::erts_cmp_compound as *const ()))?;
            e.tst_reg(ARG1, ARG1, Shift::Lsl, 0)
        });
        code.b_cond(Cond::Mi, done);
        code.emit(|e| {
            e.ldp(ARG2, ARG1, SCHEDULER_REGS, tmp_mem1)?;
            e.mov_reg(ARG3, zero)?;
            e.mov_reg(ARG4, zero)?;
            runtime_call(e, addr(rt::erts_cmp_compound as *const ()))?;
            e.cmp_imm(ARG1, 0, false)?;
            e.cset(ARG1, Cond::Ne)?;
            e.csinv(ARG1, ARG1, zero, Cond::Ge)?;
            e.adds_imm(ARG1, ARG1, 1, false)
        });
        code.bind(done);
        emit_leave_runtime(code, live, Update::NONE);
        leave_runtime_frame(code);
        code.emit(|e| e.ret(Gpr::x(30)));
    }

    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:366,436,1289, OTP-29.1.1.
    pub(super) fn emit_guard_size_fragments(&mut self) {
        let raise = self.label(GlobalLabels::RaiseException);
        for (label, mfa, bytes) in [
            (GlobalLabels::BifBitSizeBody, &BIT_SIZE_MFA, false),
            (GlobalLabels::BifByteSizeBody, &BYTE_SIZE_MFA, true),
        ] {
            let entry = self.label(label);
            let code = &mut self.code;
            let error = code.new_label();
            code.bind(entry);
            code.tbnz(ARG1, 0, error);
            code.emit(|e| e.and_imm(TMP3, ARG1, !7));
            emit_bitstring_extent(code, TMP3);
            emit_bitstring_header_test(code, error);
            emit_tag_bitstring_size(code, ARG1, bytes);
            code.emit(|e| e.ret(Gpr::x(30)));
            code.bind(error);
            code.emit(|e| e.mov_reg(XREG0, ARG1));
            emit_raise_badarg(code, raise, mfa);
        }
        let body = self.label(GlobalLabels::BifTupleSizeBody);
        let guard = self.label(GlobalLabels::BifTupleSizeGuard);
        let code = &mut self.code;
        let error = code.new_label();
        code.bind(body);
        emit_tuple_size_helper(code, error);
        code.bind(error);
        code.emit(|e| e.mov_reg(XREG0, ARG1));
        emit_raise_badarg(code, raise, &TUPLE_SIZE_MFA);

        let error = code.new_label();
        code.bind(guard);
        emit_tuple_size_helper(code, error);
        code.bind(error);
        code.emit(|e| {
            e.mov_reg(ARG1, Gpr::xzr())?;
            e.ret(Gpr::x(30))
        });
    }

    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:768,1084,1261, OTP-29.1.1.
    pub(super) fn emit_guard_error_fragments(&mut self) {
        let raise = self.label(GlobalLabels::RaiseException);
        for (label, mfa) in [
            (GlobalLabels::HandleHdError, &HD_MFA),
            (GlobalLabels::HandleTlError, &TL_MFA),
            (GlobalLabels::HandleNodeError, &NODE_MFA),
        ] {
            self.code.bind(self.label(label));
            emit_raise_badarg(&mut self.code, raise, mfa);
        }
    }
}

// Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:343, OTP-29.1.1.
fn emit_bitstring_extent(code: &mut CodeBuffer, pointer: Gpr) {
    let not_sub_bits = code.new_label();
    code.emit(|e| {
        e.ldp(TMP1, TMP2, pointer, 0)?;
        e.cmp_imm(TMP1, SUB_BITS_HEADER, false)
    });
    code.b_cond(Cond::Ne, not_sub_bits);
    code.emit(|e| {
        e.ldp(TMP2, TMP3, pointer, 16)?;
        e.sub_reg(TMP2, TMP3, TMP2, Shift::Lsl, 0)
    });
    code.bind(not_sub_bits);
}

// Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:358, OTP-29.1.1.
fn emit_bitstring_header_test(code: &mut CodeBuffer, fail: Label) {
    code.emit(|e| {
        e.and_imm(TMP1, TMP1, BITSTRING_HEADER_MASK)?;
        e.cmp_imm(TMP1, HEAP_BITS_TAG, false)
    });
    code.b_cond(Cond::Ne, fail);
}

// Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:372,445, OTP-29.1.1.
fn emit_tag_bitstring_size(code: &mut CodeBuffer, dst: Gpr, bytes: bool) {
    code.emit(|e| {
        if bytes {
            e.add_imm(TMP2, TMP2, 7, false)?;
            e.lsl_imm(TMP2, TMP2, TAG_IMMED1_SIZE - 3)?;
        } else {
            e.lsl_imm(TMP2, TMP2, TAG_IMMED1_SIZE)?;
        }
        e.orr_imm(dst, TMP2, TAG_IMMED1_MASK)
    });
}

// Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:1293, OTP-29.1.1.
fn emit_tuple_size_helper(code: &mut CodeBuffer, fail: Label) {
    code.tbnz(ARG1, 0, fail);
    code.emit(|e| {
        e.ldur(TMP1, ARG1, -2)?;
        e.tst_imm(TMP1, 63)
    });
    code.b_cond(Cond::Ne, fail);
    code.emit(|e| {
        e.lsr_imm(TMP1, TMP1, 2)?;
        e.orr_imm(ARG1, TMP1, TAG_IMMED1_MASK)?;
        e.ret(Gpr::x(30))
    });
}

/// Compile-time shape erts reads from the module's literal word for exact comparisons.
enum EqLiteral {
    /// No inline shape: the general path decides, as erts does for literals it cannot inline.
    Generic,
    /// One cons whose head is an immediate and whose tail is nil.
    SingleCons(u64),
    /// A proper list of immediates.
    ListOfImmediates,
    /// A bignum, float, or tuple of immediates.
    ShallowBoxed,
    /// `<<>>`.
    EmptyBinary,
    /// `#{}`.
    EmptyMap,
}

/// Classifies the loaded term exactly where erts uses `beamfile_get_literal`.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:1366-1392 (beam_jit_is_list_of_immediates,
// beam_jit_is_shallow_boxed), OTP-29.1.1.
fn classify_eq_literal(term: Term) -> EqLiteral {
    if let Ok(cell) = Cons::try_from(term) {
        if cell.head().is_immed() && cell.tail() == Term::NIL {
            return EqLiteral::SingleCons(cell.head().word());
        }
        let mut current = term;
        while let Ok(cell) = Cons::try_from(current) {
            if !cell.head().is_immed() {
                return EqLiteral::Generic;
            }
            current = cell.tail();
        }
        return if current == Term::NIL {
            EqLiteral::ListOfImmediates
        } else {
            EqLiteral::Generic
        };
    }
    if !term.is_immed() && term.classify() == TermKind::Number
        || Tuple::try_from(term).is_ok_and(|tuple| tuple.elements().all(|value| value.is_immed()))
    {
        return EqLiteral::ShallowBoxed;
    }

    if bitstring_extent(term).is_some_and(|(_, bits)| bits == 0) {
        return EqLiteral::EmptyBinary;
    }

    if term.classify() == TermKind::Map
        && term.is_flatmap()
        && term
            .flatmap_keys_tuple()
            .and_then(|keys| Tuple::try_from(keys).ok())
            .is_some_and(|keys| keys.arity() == 0)
    {
        return EqLiteral::EmptyMap;
    }

    EqLiteral::Generic
}

/// Heap bitstring header tags (crates/term/src/lib.rs:120-121, erts `_TAG_HEADER_HEAP_BITS` and
/// `HEADER_SUB_BITS`).
const HEAP_BITS_TAG: u16 = 0x20;
const SUB_BITS_HEADER: u16 = 0x124;
const BITSTRING_HEADER_MASK: u64 = 0x38;
/// `MAP_HEADER_FLATMAP` (crates/term/src/lib.rs:126, erts `erl_map.h:185`).
const MAP_HEADER_FLATMAP: u64 = 0x12c;
/// The empty list / `[]` immediate word.
const NIL_WORD: u64 = 0x3b;

/// `freason` of a missing key in exact map update: `{badkey, Key}` (erts `EXC_BADKEY`).
// Port of erts/emulator/beam/error.h:168, OTP-29.1.1.
pub use crate::exc::EXC_BADKEY;
/// `freason` of an inline `map_size/1` failure: `{badmap, Value}` (erts `EXC_BADMAP`).
pub use crate::exc::EXC_BADMAP;

#[derive(Clone, Copy)]
enum InlineType {
    Integer,
    Atom,
    List,
    NonemptyList,
    Nil,
    Tuple,
    Arity,
    TaggedTuple,
    Boolean,
    Binary,
    Bitstring,
    Float,
    Number,
    Pid,
    Port,
    Reference,
    Function,
    Map,
}

fn arity_header(value: ArgVal) -> u64 {
    // `ArgWord Arity`: the loader's `make_arityval` (asm_load.c, case 'A').
    value
        .as_word()
        .expect("tuple arity must be a make_arityval word")
}

impl BeamModuleAssembler {
    /// Emits erts' type tests directly to the failure label instead of materializing a Boolean.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1121-1403, 1529-1664, OTP-29.1.1.
    fn emit_inline_type(
        &mut self,
        op: InlineType,
        source: ArgVal,
        second: Option<ArgVal>,
        third: Option<ArgVal>,
        fail: u32,
    ) {
        let fail = self.resolve_beam_label(ArgLabel::new(fail));
        let src = match op {
            InlineType::Atom
            | InlineType::List
            | InlineType::NonemptyList
            | InlineType::Nil
            | InlineType::Map => self.load_source_any(source, TMP1, &[]),
            InlineType::Arity
            | InlineType::Tuple
            | InlineType::TaggedTuple
            | InlineType::Binary
            | InlineType::Bitstring => self.source_reg_into(source, ARG1),
            _ => self.source_reg_into(source, TMP1),
        };
        let tmp1 = Gpr::x(8);
        let tmp2 = Gpr::x(9);
        let tmp3 = Gpr::x(10);

        match op {
            InlineType::Integer => {
                if self.always_immediate(source) {
                    self.code.emit(|e| e.and_imm(tmp2, src, 15));
                    self.code.emit(|e| e.cmp_imm(tmp2, 15, false));
                    self.code.b_cond(Cond::Ne, fail);
                } else {
                    let next = self.code.new_label();
                    if self.always_one_of(source, type_id::INTEGER | type_id::ALWAYS_BOXED) {
                        if !self.always_one_of(source, type_id::ALWAYS_BOXED) {
                            self.code.tbnz(src, 0, next);
                        }
                    } else {
                        self.code.emit(|e| e.and_imm(tmp2, src, 15));
                        self.code.emit(|e| e.cmp_imm(tmp2, 15, false));
                        self.code.b_cond(Cond::Eq, next);
                        self.emit_boxed_check(source, tmp2, fail);
                    }
                    if self.masked_types(source, type_id::MAYBE_BOXED) != type_id::INTEGER {
                        self.code.emit(|e| e.ldur(tmp1, src, -2));
                        self.code.emit(|e| e.and_imm(tmp1, tmp1, 0x38));
                        self.code.emit(|e| e.cmp_imm(tmp1, 8, false));
                        self.code.b_cond(Cond::Ne, fail);
                    }
                    self.code.bind(next);
                }
            }
            InlineType::Atom => {
                self.preserve_cache(&[TMP1], |this| {
                    this.code.emit(|e| {
                        e.and_imm(TMP1, src, 63)?;
                        e.cmp_imm(TMP1, 11, false)
                    });
                    this.code.b_cond(Cond::Ne, fail);
                });
            }
            InlineType::List => {
                // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1180-1188, OTP-29.1.1.
                self.preserve_cache(&[], |this| {
                    this.code.emit(|e| {
                        e.tst_imm(src, 2)?;
                        e.mov_const(SUPER_TMP, NIL_WORD)?;
                        e.ccmp_reg(src, SUPER_TMP, 4, Cond::Ne)
                    });
                    this.code.b_cond(Cond::Ne, fail);
                });
            }
            // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1121-1129 and beam_asm.hpp:1163-1167
            // (emit_is_nonempty_list, emit_is_cons: preserve_cache), OTP-29.1.1.
            InlineType::NonemptyList => self.preserve_cache(&[], |this| {
                this.code.tbnz(src, 1, fail);
            }),
            // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1389-1401 (emit_is_nil),
            // OTP-29.1.1.
            InlineType::Nil => {
                if self.always_one_of(source, type_id::CONS | type_id::NIL) {
                    self.preserve_cache(&[], |this| {
                        this.code.tbz(src, 1, fail);
                    });
                } else {
                    self.preserve_cache(&[], |this| {
                        this.code.emit(|e| e.cmp_imm(src, 0x3b, false));
                        this.code.b_cond(Cond::Ne, fail);
                    });
                }
            }
            InlineType::Tuple => {
                self.emit_boxed_check(source, src, fail);
                self.code.emit(|e| e.and_imm(Gpr::x(0), src, !7));
                if self.masked_types(source, type_id::MAYBE_BOXED) != type_id::TUPLE {
                    self.code.emit(|e| e.ldr_uoff(tmp1, Gpr::x(0), 0));
                    self.code.emit(|e| e.tst_imm(tmp1, 63));
                    self.code.b_cond(Cond::Ne, fail);
                }
            }
            InlineType::Arity => {
                let header = arity_header(second.expect("arity operand required"));
                self.code.emit(|e| e.and_imm(Gpr::x(0), src, !7));
                self.code.emit(|e| e.ldr_uoff(tmp1, Gpr::x(0), 0));
                self.cmp_signed(tmp1, header as i64);
                self.code.b_cond(Cond::Ne, fail);
            }
            InlineType::TaggedTuple => {
                let header = arity_header(second.expect("arity operand required"));
                let tag = third.expect("tag operand required");
                self.emit_boxed_check(source, src, fail);
                self.code.emit(|e| e.and_imm(Gpr::x(0), src, !7));
                self.code.emit(|e| e.ldp(tmp1, tmp2, Gpr::x(0), 0));
                self.cmp_arg(tmp2, tag);
                self.code.emit(|e| e.mov_const(tmp3, header));
                self.code.emit(|e| e.ccmp_reg(tmp1, tmp3, 0, Cond::Eq));
                self.code.b_cond(Cond::Ne, fail);
            }
            InlineType::Boolean => {
                self.code.emit(|e| e.and_imm(tmp1, src, !(1 << 6)));
                self.code.emit(|e| e.cmp_imm(tmp1, 11, false));
                self.code.b_cond(Cond::Ne, fail);
            }
            InlineType::Binary => {
                self.emit_boxed_check(source, src, fail);
                self.code.emit(|e| e.and_imm(Gpr::x(0), src, !7));
                self.code.emit(|e| e.ldp(tmp1, tmp2, Gpr::x(0), 0));
                let not_sub_bits = self.code.new_label();
                // HEADER_SUB_BITS = _make_header(ERL_SUB_BITS_SIZE-1, _TAG_HEADER_SUB_BITS).
                // The bare subtag 0x24 never matches a live sub-binary (header 0x124), so the
                // size would be taken from base_flags and a byte-aligned slice would fail.
                // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1196-1204, OTP-29.1.1.
                self.code.emit(|e| e.cmp_imm(tmp1, 0x124, false));
                self.code.b_cond(Cond::Ne, not_sub_bits);
                self.code.emit(|e| e.ldp(tmp2, tmp3, Gpr::x(0), 16));
                self.code
                    .emit(|e| e.sub_reg(tmp2, tmp3, tmp2, arinsal_a64::enc::Shift::Lsl, 0));
                self.code.bind(not_sub_bits);
                if self.masked_types(source, type_id::MAYBE_BOXED) == type_id::BITSTRING {
                    self.code.emit(|e| e.tst_imm(tmp2, 7));
                } else {
                    self.code.emit(|e| e.and_imm(tmp1, tmp1, 56));
                    self.code.emit(|e| {
                        e.orr_reg(
                            tmp1,
                            tmp1,
                            arinsal_a64::enc::Shifted {
                                reg: tmp2,
                                shift: arinsal_a64::enc::Shift::Lsl,
                                amount: 61,
                            },
                        )
                    });
                    self.code.emit(|e| e.cmp_imm(tmp1, 0x20, false));
                }
                self.code.b_cond(Cond::Ne, fail);
            }
            InlineType::Bitstring => {
                self.emit_boxed_check(source, src, fail);
                if self.masked_types(source, type_id::MAYBE_BOXED) != type_id::BITSTRING {
                    self.code.emit(|e| e.ldur(tmp1, src, -2));
                    self.code.emit(|e| e.and_imm(tmp1, tmp1, 56));
                    self.code.emit(|e| e.cmp_imm(tmp1, 0x20, false));
                    self.code.b_cond(Cond::Ne, fail);
                }
            }
            InlineType::Float => {
                self.emit_boxed_check(source, src, fail);
                if self.masked_types(source, type_id::MAYBE_BOXED) != type_id::FLOAT {
                    self.code.emit(|e| e.ldur(tmp1, src, -2));
                    self.code.emit(|e| e.cmp_imm(tmp1, 0x58, false));
                    self.code.b_cond(Cond::Ne, fail);
                }
            }
            InlineType::Map => {
                self.emit_boxed_check(source, src, fail);
                if self.masked_types(source, type_id::MAYBE_BOXED) != type_id::MAP {
                    self.preserve_cache(&[TMP3], |this| {
                        this.code.emit(|e| {
                            e.ldur(TMP3, src, -2)?;
                            e.and_imm(TMP3, TMP3, 63)?;
                            e.cmp_imm(TMP3, 0x2c, false)
                        });
                        this.code.b_cond(Cond::Ne, fail);
                    });
                }
            }
            InlineType::Function => {
                self.emit_boxed_check(source, src, fail);
                if self.masked_types(source, type_id::MAYBE_BOXED) != type_id::FUN {
                    self.code.emit(|e| e.ldurb(Gpr::w(8), src, -2));
                    self.code.emit(|e| e.cmp_imm(tmp1, 0x14, false));
                    self.code.b_cond(Cond::Ne, fail);
                }
            }
            InlineType::Number => {
                let next = self.code.new_label();
                if self.always_one_of(source, type_id::INTEGER | type_id::ALWAYS_BOXED) {
                    if !self.always_one_of(source, type_id::ALWAYS_BOXED) {
                        self.code.tbnz(src, 0, next);
                    }
                } else {
                    self.code.emit(|e| e.and_imm(tmp2, src, 15));
                    self.code.emit(|e| e.cmp_imm(tmp2, 15, false));
                    self.code.b_cond(Cond::Eq, next);
                    self.emit_boxed_check(source, src, fail);
                }
                if self.masked_types(source, type_id::MAYBE_BOXED) != type_id::NUMBER {
                    self.code.emit(|e| e.ldur(tmp1, src, -2));
                    self.code.emit(|e| e.and_imm(tmp2, tmp1, 0x38));
                    self.code.emit(|e| e.cmp_imm(tmp2, 8, false));
                    self.code.emit(|e| e.mov_const(tmp3, 0x58));
                    self.code.emit(|e| e.ccmp_reg(tmp1, tmp3, 4, Cond::Ne));
                    self.code.b_cond(Cond::Ne, fail);
                }
                self.code.bind(next);
            }
            InlineType::Pid | InlineType::Port => {
                let (immediate_tag, boxed_header) = if matches!(op, InlineType::Pid) {
                    (3, 0x30)
                } else {
                    (7, 0x34)
                };
                let immediate_type = if matches!(op, InlineType::Pid) {
                    type_id::PID
                } else {
                    type_id::PORT
                };
                let next = self.code.new_label();
                if self.always_one_of(source, immediate_type | type_id::ALWAYS_BOXED) {
                    if !self.always_one_of(source, type_id::ALWAYS_BOXED) {
                        self.code.tbnz(src, 0, next);
                    }
                } else {
                    self.code.emit(|e| e.and_imm(tmp2, src, 15));
                    self.code.emit(|e| e.cmp_imm(tmp2, immediate_tag, false));
                    self.code.b_cond(Cond::Eq, next);
                    self.emit_boxed_check(source, tmp2, fail);
                }
                if self.masked_types(source, type_id::MAYBE_BOXED) != immediate_type {
                    self.code.emit(|e| e.ldur(tmp2, src, -2));
                    self.code.emit(|e| e.and_imm(tmp2, tmp2, 63));
                    self.code.emit(|e| e.cmp_imm(tmp2, boxed_header, false));
                    self.code.b_cond(Cond::Ne, fail);
                }
                self.code.bind(next);
            }
            InlineType::Reference => {
                self.emit_boxed_check(source, src, fail);
                if self.masked_types(source, type_id::MAYBE_BOXED) != type_id::REFERENCE {
                    self.code.emit(|e| e.ldur(tmp1, src, -2));
                    self.code.emit(|e| e.and_imm(tmp1, tmp1, 63));
                    self.code.emit(|e| e.cmp_imm(tmp1, 0x38, false));
                    self.code.emit(|e| e.ccmp_imm(tmp1, 0x10, 4, Cond::Ne));
                    self.code.b_cond(Cond::Ne, fail);
                }
            }
        }
    }

    fn emit_boxed_check(&mut self, source: ArgVal, reg: Gpr, fail: Label) {
        self.emit_is_boxed_arg(fail, source, reg);
    }

    /// Emits an integer type test.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1308-1357 (emit_is_integer), OTP-29.1.1.
    pub fn emit_is_integer(&mut self, fail: ArgLabel, src: ArgSource) {
        self.emit_inline_type(InlineType::Integer, src.into(), None, None, fail.get())
    }

    /// Emits an atom type test.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1132-1143 (emit_is_atom), OTP-29.1.1.
    pub fn emit_is_atom(&mut self, fail: ArgLabel, src: ArgSource) {
        self.emit_inline_type(InlineType::Atom, src.into(), None, None, fail.get())
    }

    /// Emits a list-or-nil type test.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1359-1364 (emit_is_list), OTP-29.1.1.
    pub fn emit_is_list(&mut self, fail: ArgLabel, src: ArgSource) {
        self.emit_inline_type(InlineType::List, src.into(), None, None, fail.get())
    }

    /// Emits a nonempty-list type test.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1121-1129 (emit_is_nonempty_list), OTP-29.1.1.
    pub fn emit_is_nonempty_list(&mut self, fail: ArgLabel, src: ArgRegister) {
        self.emit_inline_type(InlineType::NonemptyList, src.into(), None, None, fail.get())
    }

    /// Emits an empty-list test.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1389-1401 (emit_is_nil), OTP-29.1.1.
    pub fn emit_is_nil(&mut self, fail: ArgLabel, src: ArgRegister) {
        self.emit_inline_type(InlineType::Nil, src.into(), None, None, fail.get())
    }

    /// Emits a tuple type test.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1590-1609, OTP-29.1.1
    pub fn emit_i_is_tuple(&mut self, fail: ArgLabel, src: ArgSource) {
        self.emit_inline_type(InlineType::Tuple, src.into(), None, None, fail.get())
    }

    /// Emits an exact tuple arity test.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1655-1664, OTP-29.1.1
    pub fn emit_i_test_arity(&mut self, fail: ArgLabel, src: ArgSource, arity: ArgWord) {
        self.emit_inline_type(
            InlineType::Arity,
            src.into(),
            Some(arity.into()),
            None,
            fail.get(),
        )
    }

    /// Emits the fused `is_tuple` + `test_arity` test: one boxed check and one header load,
    /// failing to `not_tuple` or, when the tuple has another arity, to `bad_arity`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1611-1664 (emit_i_is_tuple_of_arity,
    // emit_i_is_tuple_of_arity_ff), OTP-29.1.1. The arity operand is the loader's small
    // integer transformed to `make_arityval`; compare the header word directly.
    pub fn emit_i_is_tuple_of_arity(&mut self, fail: ArgLabel, src: ArgSource, arity: ArgWord) {
        let source = self.source_reg_into(src.into(), ARG1);
        let fail = self.resolve_beam_label(fail);
        self.emit_boxed_check(src.into(), source, fail);
        self.code.emit(|e| {
            e.and_imm(ARG1, source, !7)?;
            e.ldr_uoff(TMP1, ARG1, 0)
        });
        self.cmp_signed(TMP1, arity.get() as i64);
        self.code.b_cond(Cond::Ne, fail);
    }

    /// `i_is_tuple_of_arity_ff`: fails to `not_tuple` for a non-tuple, to `bad_arity` for a
    /// tuple of another arity.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1627-1653
    // (emit_i_is_tuple_of_arity_ff), OTP-29.1.1.
    pub fn emit_i_is_tuple_of_arity_ff(
        &mut self,
        not_tuple: ArgLabel,
        bad_arity: ArgLabel,
        src: ArgSource,
        arity: ArgWord,
    ) {
        let source = src.into();
        let not_tuple = self.resolve_beam_label(not_tuple);
        let bad_arity = self.resolve_beam_label(bad_arity);
        let value = self.source_reg_into(source, ARG1);
        self.emit_boxed_check(source, value, not_tuple);
        self.code.emit(|e| e.and_imm(Gpr::x(0), value, !7));
        self.code.emit(|e| e.ldr_uoff(Gpr::x(8), Gpr::x(0), 0));
        if self.masked_types(source, type_id::MAYBE_BOXED) != type_id::TUPLE {
            self.code.emit(|e| e.tst_imm(Gpr::x(8), 63));
            self.code.b_cond(Cond::Ne, not_tuple);
        }
        self.cmp_signed(Gpr::x(8), arity.get() as i64);
        self.code.b_cond(Cond::Ne, bad_arity);
    }

    /// Emits an exact tuple arity and tag test.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1529-1551, OTP-29.1.1
    pub fn emit_i_is_tagged_tuple(
        &mut self,
        fail: ArgLabel,
        src: ArgSource,
        arity: ArgWord,
        tag: ArgAtom,
    ) {
        self.emit_inline_type(
            InlineType::TaggedTuple,
            src.into(),
            Some(arity.into()),
            Some(tag.into()),
            fail.get(),
        )
    }

    /// Emits the tagged tuple test with separate non-tuple and record failures.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1554-1587, OTP-29.1.1.
    pub fn emit_i_is_tagged_tuple_ff(
        &mut self,
        not_tuple: ArgLabel,
        not_record: ArgLabel,
        src: ArgSource,
        arity: ArgWord,
        tag: ArgAtom,
    ) {
        let source = src.into();
        let src_reg = self.source_reg_into(source, ARG1);
        let not_tuple = self.resolve_beam_label(not_tuple);
        let not_record = self.resolve_beam_label(not_record);
        self.emit_boxed_check(source, src_reg, not_tuple);
        self.code.emit(|e| e.and_imm(Gpr::x(0), src_reg, !7));
        self.code
            .emit(|e| e.ldp(Gpr::x(8), Gpr::x(9), Gpr::x(0), 0));
        let correct_arity = self.code.new_label();
        self.cmp_signed(Gpr::x(8), arity.get() as i64);
        self.code.b_cond(Cond::Eq, correct_arity);
        self.code.emit(|e| e.tst_imm(Gpr::x(8), 63));
        self.code.b_cond(Cond::Eq, not_record);
        self.code.b(not_tuple);
        self.code.bind(correct_arity);
        self.cmp_arg(Gpr::x(9), tag.into());
        self.code.b_cond(Cond::Ne, not_record);
    }

    /// Emits a boolean atom test.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1145-1156 (emit_is_boolean), OTP-29.1.1.
    pub fn emit_is_boolean(&mut self, fail: ArgLabel, src: ArgSource) {
        self.emit_inline_type(InlineType::Boolean, src.into(), None, None, fail.get())
    }

    /// Emits a byte-aligned bitstring test.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1186-1227 (emit_is_binary), OTP-29.1.1.
    pub fn emit_is_binary(&mut self, fail: ArgLabel, src: ArgSource) {
        self.emit_inline_type(InlineType::Binary, src.into(), None, None, fail.get())
    }

    /// Emits a bitstring test.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1158-1184 (emit_is_bitstring), OTP-29.1.1.
    pub fn emit_is_bitstring(&mut self, fail: ArgLabel, src: ArgSource) {
        self.emit_inline_type(InlineType::Bitstring, src.into(), None, None, fail.get())
    }

    /// Emits a float type test.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1229-1244 (emit_is_float), OTP-29.1.1.
    pub fn emit_is_float(&mut self, fail: ArgLabel, src: ArgSource) {
        self.emit_inline_type(InlineType::Float, src.into(), None, None, fail.get())
    }

    /// Emits a number type test.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1403-1444 (emit_is_number), OTP-29.1.1.
    pub fn emit_is_number(&mut self, fail: ArgLabel, src: ArgSource) {
        self.emit_inline_type(InlineType::Number, src.into(), None, None, fail.get())
    }

    /// Emits a process identifier type test.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1446-1474 (emit_is_pid), OTP-29.1.1.
    pub fn emit_is_pid(&mut self, fail: ArgLabel, src: ArgSource) {
        self.emit_inline_type(InlineType::Pid, src.into(), None, None, fail.get())
    }

    /// Emits a port type test.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1476-1504 (emit_is_port), OTP-29.1.1.
    pub fn emit_is_port(&mut self, fail: ArgLabel, src: ArgSource) {
        self.emit_inline_type(InlineType::Port, src.into(), None, None, fail.get())
    }

    /// Emits a reference type test.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1506-1527 (emit_is_reference), OTP-29.1.1.
    pub fn emit_is_reference(&mut self, fail: ArgLabel, src: ArgSource) {
        self.emit_inline_type(InlineType::Reference, src.into(), None, None, fail.get())
    }

    /// Emits a map type test.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1366-1387 (emit_is_map), OTP-29.1.1.
    pub fn emit_is_map(&mut self, fail: ArgLabel, src: ArgSource) {
        self.emit_inline_type(InlineType::Map, src.into(), None, None, fail.get())
    }

    /// Emits a function type test.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1246-1261 (emit_is_function), OTP-29.1.1.
    pub fn emit_is_function(&mut self, fail: ArgLabel, src: ArgRegister) {
        self.emit_inline_type(InlineType::Function, src.into(), None, None, fail.get())
    }

    /// Emits `is_function2`: a small arity is tested inline, any other `erl_is_function`
    /// decides.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1263-1306 (emit_is_function2),
    // OTP-29.1.1.
    pub fn emit_is_function2(&mut self, fail: ArgLabel, src: ArgSource, arity: ArgSource) {
        let fail = self.resolve_beam_label(fail);
        let arity = ArgVal::from(arity);
        if !arity.is_small() {
            self.mov_arg_to_reg(ARG2, src.into());
            self.mov_arg_to_reg(ARG3, arity);
            self.emit_runtime_hook(
                addr(rt::erl_is_function as *const ()),
                &[],
                NUM_REGISTER_BACKED_XREGS as usize,
                Update::NONE,
            );
            self.code.emit(|e| e.cmp_imm(ARG1, 0x4b, false));
            self.code.b_cond(Cond::Ne, fail);
            return;
        }
        let arity = arity.r#as::<ArgSmall>().get_signed();
        if !(0..=255).contains(&arity) {
            self.code.b(fail);
            self.code.mark_unreachable();
            return;
        }
        let source = self.source_reg_into(src.into(), TMP1);
        self.emit_boxed_check(src.into(), source, fail);
        self.code.emit(|e| e.ldurh(Gpr::w(TMP2.number), source, -2));
        self.cmp_signed(TMP2, (arity << 8) | 0x14);
        self.code.b_cond(Cond::Ne, fail);
    }

    /// Emits an exact equality guard.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1751-1898 (emit_is_eq_exact),
    // OTP-29.1.1.
    pub fn emit_is_eq_exact(&mut self, fail: ArgLabel, x: ArgSource, y: ArgSource) {
        self.emit_exact_eq(fail, x, y, false)
    }

    /// Emits an exact inequality guard; see [`Self::emit_is_eq_exact`].
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1900-2053 (emit_is_ne_exact),
    // OTP-29.1.1.
    pub fn emit_is_ne_exact(&mut self, fail: ArgLabel, x: ArgSource, y: ArgSource) {
        self.emit_exact_eq(fail, x, y, true)
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1751,1900, OTP-29.1.1.
    fn emit_exact_eq(
        &mut self,
        fail: ArgLabel,
        lhs: ArgSource,
        rhs: ArgSource,
        fail_on_equal: bool,
    ) {
        let lhs = lhs.into();
        let rhs = ArgVal::from(rhs);
        let left = self.source_reg_into(lhs, ARG1);
        let fail = self.resolve_beam_label(fail);
        let failure = if fail_on_equal { Cond::Eq } else { Cond::Ne };
        if rhs.is_literal() {
            let literal = classify_eq_literal(term_from_bits(
                self.beamfile_get_literal(rhs.r#as::<ArgLiteral>().get()),
            ));
            if !matches!(literal, EqLiteral::Generic) {
                self.emit_literal_exact_eq(lhs, left, rhs, literal, fail, failure);
                return;
            }
        }
        if self.always_immediate(lhs) || self.always_immediate(rhs) {
            self.preserve_cache(&[], |this| {
                this.cmp_arg(left, rhs);
                this.code.b_cond(failure, fail);
            });
            return;
        }
        let next = self.code.new_label();
        let unequal = if fail_on_equal { next } else { fail };
        let right = self.source_reg_into(rhs, ARG2);
        self.code.emit(|e| e.cmp_reg(left, right, Shift::Lsl, 0));
        self.code
            .b_cond(Cond::Eq, if fail_on_equal { fail } else { next });
        if self.exact_type(lhs, type_id::INTEGER) && self.exact_type(rhs, type_id::INTEGER) {
            self.code.emit(|e| {
                e.orr_reg(
                    TMP1,
                    left,
                    Shifted {
                        reg: right,
                        shift: Shift::Lsl,
                        amount: 0,
                    },
                )
            });
            self.emit_is_boxed(unequal, TMP1);
        } else if !self.always_same_types(lhs, rhs) {
            self.emit_is_unequal_based_on_tags(unequal, lhs, left, rhs, right);
        }
        self.mov_var(ARG1, left);
        self.mov_var(ARG2, right);
        if self.always_one_of(lhs, type_id::NUMBER) || self.always_one_of(rhs, type_id::NUMBER) {
            self.fragment_call(self.ga(GlobalLabels::IsEqExactShallowBoxedShared));
            self.code.b_cond(failure, fail);
        } else {
            let live = NUM_REGISTER_BACKED_XREGS as usize;
            emit_enter_runtime(&mut self.code, live, Update::NONE);
            self.fragment_call(addr(rt::eq as *const ()));
            emit_leave_runtime(&mut self.code, live, Update::NONE);
            if fail_on_equal {
                self.code.cbnz(Gpr::w(0), fail);
            } else {
                self.code.cbz(Gpr::w(0), fail);
            }
        }
        self.code.bind(next);
    }

    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1898, OTP-29.1.1.
    fn emit_is_unequal_based_on_tags(
        &mut self,
        unequal: Label,
        lhs: ArgVal,
        left: Gpr,
        rhs: ArgVal,
        right: Gpr,
    ) {
        if self.always_one_of(lhs, type_id::ALWAYS_BOXED) {
            self.emit_is_boxed(unequal, right);
        } else if self.always_one_of(rhs, type_id::ALWAYS_BOXED) {
            self.emit_is_boxed(unequal, left);
        } else if self.exact_type(lhs, type_id::CONS) {
            self.preserve_cache(&[], |this| this.code.tbnz(right, 1, unequal));
        } else if self.exact_type(rhs, type_id::CONS) {
            self.preserve_cache(&[], |this| this.code.tbnz(left, 1, unequal));
        } else {
            self.code.emit(|e| {
                e.orr_reg(
                    SUPER_TMP,
                    left,
                    Shifted {
                        reg: right,
                        shift: Shift::Lsl,
                        amount: 0,
                    },
                )
            });
            if self.never_one_of(lhs, type_id::CONS) || self.never_one_of(rhs, type_id::CONS) {
                self.emit_is_boxed(unequal, SUPER_TMP);
            } else if self.never_one_of(lhs, type_id::MAYBE_BOXED)
                || self.never_one_of(rhs, type_id::MAYBE_BOXED)
            {
                // erts asks for AlwaysBoxed here and takes two equal integers, pids or ports beyond the
                // immediate ones for unequal when a type is "a list or an integer".
                self.preserve_cache(&[], |this| this.code.tbnz(SUPER_TMP, 1, unequal));
            } else {
                self.code.emit(|e| {
                    e.and_imm(SUPER_TMP, SUPER_TMP, 3)?;
                    e.cmp_imm(SUPER_TMP, 3, false)
                });
                self.code.b_cond(Cond::Eq, unequal);
            }
        }
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1756,1905, OTP-29.1.1.
    fn emit_literal_exact_eq(
        &mut self,
        lhs: ArgVal,
        left: Gpr,
        rhs: ArgVal,
        literal: EqLiteral,
        fail: Label,
        failure: Cond,
    ) {
        let fragment = match literal {
            EqLiteral::ListOfImmediates => Some(GlobalLabels::IsEqExactListShared),
            EqLiteral::ShallowBoxed => Some(GlobalLabels::IsEqExactShallowBoxedShared),
            _ => None,
        };
        if let Some(fragment) = fragment {
            self.mov_var(ARG1, left);
            self.mov_arg_to_reg(ARG2, rhs);
            self.fragment_call(self.ga(fragment));
            self.code.b_cond(failure, fail);
            return;
        }
        let next = (failure == Cond::Eq).then(|| self.code.new_label());
        let mismatch = next.unwrap_or(fail);
        match literal {
            EqLiteral::SingleCons(word) => {
                if !self.exact_type(lhs, type_id::CONS) {
                    self.preserve_cache(&[], |this| this.code.tbnz(left, 1, mismatch));
                }
                self.code.emit(|e| {
                    e.sub_imm(TMP1, left, 1, false)?;
                    e.ldp(TMP2, TMP3, TMP1, 0)
                });
                self.cmp_signed(TMP2, word as i64);
                self.code.emit(|e| {
                    e.mov_const(TMP4, NIL_WORD)?;
                    e.ccmp_reg(TMP3, TMP4, 0, Cond::Eq)
                });
                self.code.b_cond(failure, fail);
            }
            EqLiteral::EmptyBinary => {
                self.emit_is_boxed_arg(mismatch, lhs, left);
                self.code.emit(|e| e.and_imm(ARG1, left, !7));
                emit_bitstring_extent(&mut self.code, ARG1);
                if self.masked_types(lhs, type_id::MAYBE_BOXED) == type_id::BITSTRING {
                    if failure == Cond::Eq {
                        self.code.cbz(TMP2, fail);
                    } else {
                        self.code.cbnz(TMP2, fail);
                    }
                } else {
                    self.code.emit(|e| {
                        e.and_imm(TMP1, TMP1, BITSTRING_HEADER_MASK)?;
                        e.cmp_imm(TMP1, HEAP_BITS_TAG, false)?;
                        e.ccmp_imm(TMP2, 0, 0, Cond::Eq)
                    });
                    self.code.b_cond(failure, fail);
                }
            }
            EqLiteral::EmptyMap => {
                self.emit_is_boxed_arg(mismatch, lhs, left);
                self.code.emit(|e| {
                    e.and_imm(ARG1, left, !7)?;
                    e.ldp(TMP1, TMP2, ARG1, 0)?;
                    e.cmp_imm(TMP1, MAP_HEADER_FLATMAP as u16, false)?;
                    e.ccmp_imm(TMP2, 0, 0, Cond::Eq)
                });
                self.code.b_cond(failure, fail);
            }
            EqLiteral::Generic | EqLiteral::ListOfImmediates | EqLiteral::ShallowBoxed => {
                unreachable!()
            }
        }
        if let Some(next) = next {
            self.code.bind(next);
        }
    }

    /// Compares a register with a signed constant: `cmp` or `cmn` with a 12-bit immediate,
    /// otherwise through the super temporary.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:795-806 (cmp), OTP-29.1.1.
    pub(super) fn cmp_signed(&mut self, reg: Gpr, value: i64) {
        if (0..=4095).contains(&value) {
            self.code.emit(|e| e.cmp_imm(reg, value as u16, false));
        } else if (-4095..0).contains(&value) {
            self.code.emit(|e| e.cmn_imm(reg, (-value) as u16, false));
        } else {
            self.code.emit(|e| {
                e.mov_const(SUPER_TMP, value as u64)?;
                e.cmp_reg(reg, SUPER_TMP, Shift::Lsl, 0)
            });
        }
    }

    /// Compares a register with an immediate or with any other source operand.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1772-1782 (cmp_arg), OTP-29.1.1.
    pub(super) fn cmp_arg(&mut self, reg: Gpr, arg: ArgVal) {
        if let ArgVal {
            ty: Type::Immediate,
            val: word,
        }
        | ArgVal {
            ty: Type::Word,
            val: word,
        } = arg
        {
            return self.cmp_signed(reg, word as i64);
        }
        let other = self.source_reg_into(arg, SUPER_TMP);
        self.code
            .emit(|e| e.cmp_reg(reg, other, arinsal_a64::enc::Shift::Lsl, 0));
    }

    /// Emits a loose equality guard.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_eq), OTP-29.1.1.
    pub fn emit_is_eq(&mut self, fail: ArgLabel, x: ArgSource, y: ArgSource) {
        self.emit_is_eq_shared(fail, x, y)
    }

    /// Emits a loose inequality guard.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_ne), OTP-29.1.1.
    pub fn emit_is_ne(&mut self, fail: ArgLabel, x: ArgSource, y: ArgSource) {
        self.emit_is_ne_shared(fail, x, y)
    }

    /// Emits a less-than guard.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_lt), OTP-29.1.1.
    pub fn emit_is_lt(&mut self, fail: ArgLabel, lhs: ArgSource, rhs: ArgSource) {
        self.emit_is_lt_shared(fail, lhs, rhs)
    }

    /// Emits a greater-or-equal guard.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_ge), OTP-29.1.1.
    pub fn emit_is_ge(&mut self, fail: ArgLabel, lhs: ArgSource, rhs: ArgSource) {
        self.emit_is_ge_shared(fail, lhs, rhs)
    }

    /// Emits `is_int_ge`: fails unless the source is an integer not below `min`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_int_ge), OTP-29.1.1.
    pub fn emit_is_int_ge(&mut self, fail: ArgLabel, src: ArgRegister, min: ArgConstant) {
        self.emit_is_int_ge_shared(fail, src, min)
    }

    /// Emits `is_int_in_range`: fails unless the source is a small integer in `min..=max`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_int_in_range), OTP-29.1.1.
    pub fn emit_is_int_in_range(
        &mut self,
        fail: ArgLabel,
        src: ArgRegister,
        min: ArgConstant,
        max: ArgConstant,
    ) {
        self.emit_is_int_in_range_shared(fail, src, min, max)
    }

    /// Emits the inclusive range guard, with distinct exits below and above the bounds.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2537-2634 (emit_is_in_range),
    // OTP-29.1.1.
    pub fn emit_is_in_range(
        &mut self,
        small: ArgLabel,
        large: ArgLabel,
        src: ArgRegister,
        min: ArgConstant,
        max: ArgConstant,
    ) {
        let next = self.code.new_label();
        let generic = self.code.new_label();
        let source = self.source_reg_into(src.into(), ARG1);
        let min_word = ArgImmed::from(ArgVal::from(min)).get();
        let max_word = ArgImmed::from(ArgVal::from(max)).get();
        let small_label = self.resolve_beam_label(small);
        let large_label = self.resolve_beam_label(large);

        let mut need_generic = true;
        let mut range_test_done = false;
        if self.always_small(src.into()) {
            need_generic = false;
        } else if self.always_one_of(src.into(), type_id::INTEGER | type_id::ALWAYS_BOXED) {
            if small == large && self.never_one_of(src.into(), type_id::FLOAT) {
                need_generic = false;
                self.code.tbz(source, 0, small_label);
            } else {
                self.code.tbz(source, 0, generic);
            }
        } else if small == large {
            self.sub_signed(TMP1, source, min_word as i64);
            self.code.emit(|e| e.tst_imm(TMP1, TAG_IMMED1_MASK));
            self.code.b_cond(Cond::Ne, generic);
            self.cmp_signed(TMP1, max_word.wrapping_sub(min_word) as i64);
            self.code.b_cond(Cond::Hi, small_label);
            range_test_done = true;
        } else {
            self.code.emit(|e| {
                e.and_imm(TMP1, source, TAG_IMMED1_MASK)?;
                e.cmp_imm(TMP1, TAG_IMMED1_MASK as u16, false)
            });
            self.code.b_cond(Cond::Ne, generic);
        }

        if !range_test_done {
            if small == large {
                self.sub_signed(TMP1, source, min_word as i64);
                self.cmp_signed(TMP1, max_word.wrapping_sub(min_word) as i64);
                self.code.b_cond(Cond::Hi, small_label);
            } else {
                self.cmp_signed(source, min_word as i64);
                self.code.b_cond(Cond::Lt, small_label);
                self.cmp_signed(source, max_word as i64);
                self.code.b_cond(Cond::Gt, large_label);
            }
        }
        if need_generic {
            self.code.b(next);
        }

        self.code.bind(generic);
        if need_generic {
            if source != ARG1 {
                self.code.emit(|e| e.mov_reg(ARG1, source));
            }
            self.mov_arg_to_reg(ARG2, min.into());
            self.mov_arg_to_reg(ARG3, max.into());
            self.fragment_call(self.ga(GlobalLabels::IsInRangeShared));
            if small == large {
                self.code.b_cond(Cond::Ne, small_label);
            } else {
                self.code.b_cond(Cond::Lt, small_label);
                self.code.b_cond(Cond::Gt, large_label);
            }
        }
        self.code.bind(next);
    }

    /// Emits `is_ge_lt`: `Src >= A` or fail to `fail1`, then `B < Src` or fail to `fail2`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2696-2731 (emit_is_ge_lt),
    // OTP-29.1.1.
    pub fn emit_is_ge_lt(
        &mut self,
        fail1: ArgLabel,
        fail2: ArgLabel,
        src: ArgRegister,
        a: ArgConstant,
        b: ArgConstant,
    ) {
        let generic = self.code.new_label();
        let next = self.code.new_label();
        let source = self.source_reg_into(src.into(), ARG1);
        self.mov_arg_to_reg(ARG2, a.into());
        self.mov_arg_to_reg(ARG3, b.into());
        let fail1 = self.resolve_beam_label(fail1);
        let fail2 = self.resolve_beam_label(fail2);
        self.preserve_cache(&[TMP1], |this| {
            this.code.emit(|e| {
                e.and_imm(TMP1, source, TAG_IMMED1_MASK)?;
                e.cmp_imm(TMP1, TAG_IMMED1_MASK as u16, false)
            });
            this.code.b_cond(Cond::Ne, generic);
            this.code.emit(|e| e.cmp_reg(source, ARG2, Shift::Lsl, 0));
            this.code.b_cond(Cond::Lt, fail1);
            this.code.emit(|e| e.cmp_reg(ARG3, source, Shift::Lsl, 0));
            this.code.b_cond(Cond::Ge, fail2);
            this.code.b(next);

            this.code.bind(generic);
            this.mov_var(ARG1, source);
            this.fragment_call(this.ga(GlobalLabels::IsGeLtShared));
            this.code.b_cond(Cond::Lt, fail1);
            this.code.b_cond(Cond::Gt, fail2);
            this.code.bind(next);
        });
    }

    /// Emits `is_ge_ge`: `Src >= A` or fail to `fail1`, then `Src >= B` or fail to `fail2`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2733-2764 (emit_is_ge_ge),
    // OTP-29.1.1.
    pub fn emit_is_ge_ge(
        &mut self,
        fail1: ArgLabel,
        fail2: ArgLabel,
        src: ArgRegister,
        a: ArgConstant,
        b: ArgConstant,
    ) {
        if !self.always_small(src.into()) {
            self.emit_is_ge(fail1, src.into(), a.into());
            self.emit_is_ge(fail2, src.into(), b.into());
            return;
        }
        let source = self.source_reg_into(src.into(), ARG1);
        let a = ArgImmed::from(ArgVal::from(a)).get();
        let b = ArgImmed::from(ArgVal::from(b)).get();
        let fail1 = self.resolve_beam_label(fail1);
        let fail2 = self.resolve_beam_label(fail2);
        self.preserve_cache(&[TMP1], |this| {
            let value = a as i64;
            if (0..4096).contains(&value) {
                this.code
                    .emit(|e| e.subs_imm(TMP1, source, value as u16, false));
            } else if (-4095..0).contains(&value) {
                this.code
                    .emit(|e| e.adds_imm(TMP1, source, (-value) as u16, false));
            } else {
                this.code.emit(|e| {
                    e.mov_const(SUPER_TMP, a)?;
                    e.subs_reg(TMP1, source, SUPER_TMP, Shift::Lsl, 0)
                });
            }
            this.code.b_cond(Cond::Lt, fail1);
            this.cmp_signed(TMP1, b.wrapping_sub(a) as i64);
            this.code.b_cond(Cond::Cc, fail2);
        });
    }

    /// Emits `jump`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1127-1129 (emit_jump), OTP-29.1.1.
    pub fn emit_jump(&mut self, fail: ArgLabel) {
        self.jump(fail.get())
    }

    /// Emits `bif_is_eq_exact`.
    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:157-175 (emit_bif_is_eq_exact),
    // OTP-29.1.1.
    pub fn emit_bif_is_eq_exact(&mut self, lhs: ArgRegister, rhs: ArgSource, dst: ArgRegister) {
        let shared = self.ga(GlobalLabels::BifIsEqExactShared);
        self.bif_is_eq_ne_exact(Cond::Eq, lhs.into(), rhs.into(), dst.into(), shared)
    }

    /// Emits `bif_is_ne_exact`.
    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:177-195 (emit_bif_is_ne_exact),
    // OTP-29.1.1.
    pub fn emit_bif_is_ne_exact(&mut self, lhs: ArgRegister, rhs: ArgSource, dst: ArgRegister) {
        let shared = self.ga(GlobalLabels::BifIsNeExactShared);
        self.bif_is_eq_ne_exact(Cond::Ne, lhs.into(), rhs.into(), dst.into(), shared)
    }

    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:157-195 (emit_bif_is_eq_exact,
    // emit_bif_is_ne_exact), OTP-29.1.1.
    fn bif_is_eq_ne_exact(
        &mut self,
        cc: Cond,
        lhs: ArgVal,
        rhs: ArgVal,
        destination: ArgVal,
        fragment: usize,
    ) {
        if self.always_immediate(lhs) || self.always_immediate(rhs) {
            return self.emit_cmp_immed_to_bool(cc, lhs, rhs, destination);
        }
        let (left, right) = self.load_two_sources(lhs, ARG1, rhs, ARG2);
        let dst = self.pair_destination(destination, ARG1);
        self.mov_var(ARG1, left);
        self.mov_var(ARG2, right);
        self.fragment_call(fragment);
        self.mov_var(dst.reg, ARG1);
        self.flush_var(dst);
    }

    /// Emits `bif_is_ge`.
    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:254-276 (emit_bif_is_ge),
    // OTP-29.1.1.
    pub fn emit_bif_is_ge(&mut self, lhs: ArgSource, rhs: ArgSource, dst: ArgRegister) {
        let (lhs, rhs, dst) = (ArgVal::from(lhs), ArgVal::from(rhs), dst.into());
        if self.always_small(lhs) && rhs.is_small() {
            let left = self.source_reg_into(lhs, ARG1);
            self.cmp_signed(left, rhs.r#as::<ArgImmed>().get() as i64);
            return self.emit_cond_to_bool(Cond::Ge, dst);
        } else if lhs.is_small() && self.always_small(rhs) {
            let right = self.source_reg_into(rhs, ARG1);
            self.cmp_signed(right, lhs.r#as::<ArgImmed>().get() as i64);
            return self.emit_cond_to_bool(Cond::Le, dst);
        }
        let shared = self.ga(GlobalLabels::ArithCompareShared);
        self.emit_bif_is_ge_lt(Cond::Ge, lhs, rhs, dst, shared)
    }

    /// Emits `bif_is_lt`.
    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:278-282 (emit_bif_is_lt),
    // OTP-29.1.1.
    pub fn emit_bif_is_lt(&mut self, lhs: ArgSource, rhs: ArgSource, dst: ArgRegister) {
        let shared = self.ga(GlobalLabels::ArithCompareShared);
        self.emit_bif_is_ge_lt(Cond::Lt, lhs.into(), rhs.into(), dst.into(), shared)
    }

    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:135-142 (emit_cond_to_bool),
    // OTP-29.1.1.
    fn emit_cond_to_bool(&mut self, cc: Cond, destination: ArgVal) {
        let dst = self.pair_destination(destination, TMP2);
        self.code.emit(|e| {
            e.mov_const(TMP3, 0x4b)?;
            e.mov_const(TMP4, 0x0b)?;
            e.csel(dst.reg, TMP3, TMP4, cc)
        });
        self.flush_var(dst);
    }

    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:144-155
    // (emit_cmp_immed_to_bool), OTP-29.1.1.
    fn emit_cmp_immed_to_bool(&mut self, cc: Cond, lhs: ArgVal, rhs: ArgVal, destination: ArgVal) {
        if rhs.is_immed() {
            let left = self.load_source_any(lhs, TMP1, &[]);
            self.cmp_arg(left, rhs);
        } else {
            let (left, right) = self.load_two_sources(lhs, TMP1, rhs, TMP2);
            self.code
                .emit(|e| e.cmp_reg(left, right, arinsal_a64::enc::Shift::Lsl, 0));
        }
        self.emit_cond_to_bool(cc, destination)
    }

    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:196-236 (emit_bif_is_ge_lt),
    // OTP-29.1.1. The generic path calls `arith_compare_shared`, which leaves the relation
    // in the flags for `emit_cond_to_bool`.
    fn emit_bif_is_ge_lt(
        &mut self,
        cc: Cond,
        lhs: ArgVal,
        rhs: ArgVal,
        destination: ArgVal,
        arith_compare_shared: usize,
    ) {
        let (left, right) = self.load_two_sources(lhs, ARG1, rhs, ARG2);
        let generic = self.code.new_label();
        let next = self.code.new_label();
        let int_or_boxed = type_id::INTEGER | type_id::ALWAYS_BOXED;
        let both = Shifted {
            reg: right,
            shift: arinsal_a64::enc::Shift::Lsl,
            amount: 0,
        };
        if self.always_one_of(lhs, int_or_boxed) && self.always_one_of(rhs, int_or_boxed) {
            // The only possible immediate is a small, so testing for boxed tests for small.
            if self.always_small(lhs) {
                self.emit_is_not_boxed(generic, right);
            } else if self.always_small(rhs) {
                self.emit_is_not_boxed(generic, left);
            } else {
                self.code.emit(|e| e.and_reg(Gpr::x(8), left, both));
                self.emit_is_not_boxed(generic, TMP1);
            }
        } else {
            if self.always_small(rhs) {
                self.code.emit(|e| e.and_imm(Gpr::x(8), left, 15));
            } else if self.always_small(lhs) {
                self.code.emit(|e| e.and_imm(Gpr::x(8), right, 15));
            } else {
                self.code.emit(|e| {
                    e.and_reg(Gpr::x(8), left, both)?;
                    e.and_imm(Gpr::x(8), Gpr::x(8), 15)
                });
            }
            self.code.emit(|e| e.cmp_imm(Gpr::x(8), 15, false));
            self.code.b_cond(Cond::Ne, generic);
        }
        self.code
            .emit(|e| e.cmp_reg(left, right, arinsal_a64::enc::Shift::Lsl, 0));
        self.code.b(next);
        self.code.bind(generic);
        self.code
            .emit(|e| e.cmp_reg(left, right, arinsal_a64::enc::Shift::Lsl, 0));
        self.code.b_cond(Cond::Eq, next);
        self.mov_var(ARG1, left);
        self.mov_var(ARG2, right);
        self.fragment_call(arith_compare_shared);
        self.code.bind(next);
        self.emit_cond_to_bool(cc, destination)
    }

    /// Emits the `element/2` BIF.
    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp (emit_bif_element), OTP-29.1.1.
    pub fn emit_bif_element(
        &mut self,
        fail: ArgLabel,
        pos: ArgSource,
        tuple: ArgSource,
        destination: ArgRegister,
    ) {
        self.emit_bif_element_shared(fail, pos, tuple, destination)
    }

    /// Emits `hd/1`.
    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:768-797, OTP-29.1.1: anything
    // but a cons cell raises badarg.
    pub fn emit_bif_hd(&mut self, list: ArgSource, destination: ArgRegister) {
        self.emit_cons_field(list, destination, -1, GlobalLabels::HandleHdError)
    }

    /// Emits `tl/1`.
    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:1261-1290, OTP-29.1.1.
    pub fn emit_bif_tl(&mut self, list: ArgSource, destination: ArgRegister) {
        self.emit_cons_field(list, destination, 7, GlobalLabels::HandleTlError)
    }

    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:773,1266, OTP-29.1.1.
    fn emit_cons_field(
        &mut self,
        list: ArgSource,
        destination: ArgRegister,
        offset: i16,
        error: GlobalLabels,
    ) {
        let good = self.code.new_label();
        let list = self.source_reg_into(list.into(), TMP1);
        let output = self.pair_destination(destination.into(), TMP2);
        self.code.tbz(list, 1, good);
        self.mov_var(XREG0, list);
        self.fragment_call(self.ga(error));
        self.code.bind(good);
        self.code.emit(|e| e.ldur(output.reg, list, offset));
        self.flush_var(output);
    }

    /// Emits `tuple_size/1`, sharing the checks for operands of unknown type.
    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:1335-1364, OTP-29.1.1
    pub fn emit_bif_tuple_size(
        &mut self,
        fail: ArgLabel,
        tuple: ArgRegister,
        destination: ArgRegister,
    ) {
        let source = self.source_reg_into(tuple.into(), ARG1);
        let output = self.pair_destination(destination.into(), ARG1);
        if self.exact_type(tuple.into(), type_id::TUPLE) {
            self.code.emit(|e| {
                e.ldur(TMP1, source, -2)?;
                e.lsr_imm(TMP1, TMP1, 2)?;
                e.orr_imm(output.reg, TMP1, TAG_IMMED1_MASK)
            });
        } else {
            self.mov_var(ARG1, source);
            if fail.get() == 0 {
                self.fragment_call(self.ga(GlobalLabels::BifTupleSizeBody));
            } else {
                self.fragment_call(self.ga(GlobalLabels::BifTupleSizeGuard));
                let fail = self.resolve_beam_label(fail);
                self.code.cbz(ARG1, fail);
            }
            self.mov_var(output.reg, ARG1);
        }
        self.flush_var(output);
    }

    /// Emits `map_size/1`, with the badmap path in a shared fragment.
    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:947-997, OTP-29.1.1
    pub fn emit_bif_map_size(&mut self, fail: ArgLabel, src: ArgSource, destination: ArgRegister) {
        let error = self.code.new_label();
        let good_map = self.code.new_label();
        let map = self.source_reg_into(src.into(), TMP1);
        let dst = self.pair_destination(destination.into(), TMP2);
        let fail_label = if fail.get() == 0 {
            error
        } else {
            self.resolve_beam_label(fail)
        };
        self.emit_is_boxed_arg(fail_label, src.into(), map);

        if self.exact_type(src.into(), type_id::MAP) {
            self.code.bind(error);
        } else {
            self.code.emit(|e| {
                e.ldur(TMP4, map, -2)?;
                e.and_imm(TMP4, TMP4, 0x3f)?;
                e.cmp_imm(TMP4, 0x2c, false)
            });
            if fail.get() == 0 {
                self.code.b_cond(Cond::Eq, good_map);
                self.code.bind(error);
                self.mov_var(XREG0, map);
                self.fragment_call(self.ga(GlobalLabels::HandleMapSizeError));
            } else {
                self.code.b_cond(Cond::Ne, fail_label);
                self.code.bind(error);
            }
        }
        self.code.bind(good_map);
        self.code.emit(|e| {
            e.ldur(TMP1, map, 6)?;
            e.mov_const(dst.reg, TAG_IMMED1_MASK)?;
            e.bfi(dst.reg, TMP1, TAG_IMMED1_SIZE, 60)
        });
        self.flush_var(dst);
    }

    /// Emits `is_map_key/2`: the test for a map as in `map_get/2`, then the lookup. Any other
    /// source fails the guard, or raises through the BIF.
    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:799-825 (emit_bif_is_map_key),
    // OTP-29.1.1, which calls the BIF for every source that is not known to be a map.
    pub fn emit_bif_is_map_key(
        &mut self,
        bif: ArgWord,
        fail: ArgLabel,
        key: ArgSource,
        src: ArgSource,
        destination: ArgRegister,
    ) {
        let map = ArgVal::from(src);
        if self.masked_types(map, type_id::MAP) == type_id::NONE {
            self.emit_i_bif2(key, src, fail, bif, destination);
            return;
        }
        let (key, destination) = (ArgVal::from(key), destination.into());
        let raise =
            (fail.get() == 0 && !self.exact_type(map, type_id::MAP)).then(|| self.code.new_label());
        self.mov_arg_to_reg(ARG1, map);
        self.mov_arg_to_reg(ARG2, key);
        if !self.exact_type(map, type_id::MAP) {
            let not_map = raise.unwrap_or_else(|| self.resolve_beam_label(fail));
            // The BIF that erts calls here reads no claim, and a claim can be wrong: both tests
            // stand whatever the other types are.
            self.emit_is_boxed(not_map, ARG1);
            self.code.emit(|e| {
                e.ldur(TMP1, ARG1, -2)?;
                e.and_imm(TMP1, TMP1, 0x3f)?;
                e.cmp_imm(TMP1, 0x2c, false)
            });
            self.code.b_cond(Cond::Ne, not_map);
        }
        let present = if self.maybe_one_of(key, type_id::MAYBE_IMMEDIATE) {
            self.fragment_call(self.ga(GlobalLabels::IGetMapElementShared));
            Cond::Eq
        } else {
            self.emit_get_map_element_call(addr(rt::get_map_element as *const ()));
            self.code.emit(|e| e.cmp_imm(ARG1, 0, false));
            Cond::Ne
        };
        let Some(raise) = raise else {
            return self.emit_cond_to_bool(present, destination);
        };
        let done = self.code.new_label();
        self.code.emit(|e| {
            e.mov_const(TMP3, 0x4b)?;
            e.mov_const(TMP4, 0x0b)?;
            e.csel(ARG1, TMP3, TMP4, present)
        });
        self.code.b(done);
        self.code.bind(raise);
        self.emit_i_bif2_call(key, map, bif);
        self.code.bind(done);
        self.mov_reg_to_arg(destination, ARG1)
    }

    /// Emits `map_get/2`: a failing guard branches to its label, a failing body call raises
    /// through the process-wide `handle_map_get_badmap` / `handle_map_get_badkey` fragments.
    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:854-936 (emit_bif_map_get),
    // OTP-29.1.1.
    pub fn emit_bif_map_get(
        &mut self,
        fail: ArgLabel,
        key: ArgSource,
        map: ArgSource,
        destination: ArgRegister,
    ) {
        let (fail, key, map, destination) =
            (fail.get(), key.into(), map.into(), destination.into());
        let badkey = self.ga(GlobalLabels::HandleMapGetBadkey);
        self.mov_arg_to_reg(ARG1, map);
        self.mov_arg_to_reg(ARG2, key);
        let good_key = self.code.new_label();
        let fail_label = (fail != 0).then(|| self.resolve_beam_label(ArgLabel::new(fail)));
        if self.exact_type(map, type_id::MAP) {
            self.comment("skipped test for map for known map argument");
        } else {
            let bad_map = self.code.new_label();
            let good_map = self.code.new_label();
            // `emit_is_boxed(Fail, Src, ARG1)`: no test when the argument is always boxed.
            if self.always_one_of(map, type_id::ALWAYS_BOXED) {
                self.comment("skipped box test since argument is always boxed");
            } else {
                self.emit_is_boxed(fail_label.unwrap_or(bad_map), Gpr::x(0));
            }
            // As an optimization for the `error | #{}` case, skip checking the header word when
            // we know that the only possible boxed type is a map.
            if self.masked_types(map, type_id::MAYBE_BOXED) == type_id::MAP {
                self.comment("skipped header test since we know it's a map when boxed");
                if fail_label.is_none() {
                    self.code.b(good_map);
                }
            } else {
                self.code.emit(|e| {
                    e.ldur(Gpr::x(8), Gpr::x(0), -2)?;
                    e.and_imm(Gpr::x(8), Gpr::x(8), 0x3f)?;
                    e.cmp_imm(Gpr::x(8), 0x2c, false)
                });
                match fail_label {
                    Some(label) => self.code.b_cond(Cond::Ne, label),
                    None => self.code.b_cond(Cond::Eq, good_map),
                }
            }
            self.code.bind(bad_map);
            if fail_label.is_none() {
                self.fragment_call(self.ga(GlobalLabels::HandleMapGetBadmap));
            }
            self.code.bind(good_map);
        }
        if self.maybe_one_of(key, type_id::MAYBE_IMMEDIATE) {
            self.fragment_call(self.ga(GlobalLabels::IGetMapElementShared));
            match fail_label {
                Some(label) => self.code.b_cond(Cond::Ne, label),
                None => self.code.b_cond(Cond::Eq, good_key),
            }
        } else {
            self.emit_get_map_element_call(addr(rt::get_map_element as *const ()));
            match fail_label {
                Some(label) => self.code.cbz(Gpr::x(0), label),
                None => self.code.cbnz(Gpr::x(0), good_key),
            }
        }
        if fail == 0 {
            self.mov_arg_to_reg(ARG1, map);
            self.mov_arg_to_reg(ARG2, key);
            self.fragment_call(badkey);
        }
        self.code.bind(good_key);
        self.mov_reg_to_arg(destination, ARG1)
    }

    /// Emits `byte_size/1`.
    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:438-520 (emit_bif_byte_size),
    // OTP-29.1.1: the bit size is rounded up to whole bytes.
    pub fn emit_bif_byte_size(
        &mut self,
        fail: ArgLabel,
        term: ArgSource,
        destination: ArgRegister,
    ) {
        self.emit_bitstring_size(fail, term, destination, true)
    }

    /// Emits `bit_size/1`.
    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:382-436 (emit_bif_bit_size),
    // OTP-29.1.1.
    pub fn emit_bif_bit_size(&mut self, fail: ArgLabel, term: ArgSource, destination: ArgRegister) {
        self.emit_bitstring_size(fail, term, destination, false)
    }

    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:339-516, OTP-29.1.1.
    fn emit_bitstring_size(
        &mut self,
        fail: ArgLabel,
        term: ArgSource,
        destination: ArgRegister,
        bytes: bool,
    ) {
        let source = self.source_reg_into(term.into(), ARG1);
        let output = self.pair_destination(destination.into(), ARG1);
        if fail.get() != 0 || self.exact_type(term.into(), type_id::BITSTRING) {
            if fail.get() != 0 {
                let fail = self.resolve_beam_label(fail);
                self.emit_is_boxed_arg(fail, term.into(), source);
            }
            self.code.emit(|e| e.and_imm(ARG1, source, !7));
            emit_bitstring_extent(&mut self.code, ARG1);
            if self.masked_types(term.into(), type_id::MAYBE_BOXED) != type_id::BITSTRING {
                let fail = self.resolve_beam_label(fail);
                emit_bitstring_header_test(&mut self.code, fail);
            }
            emit_tag_bitstring_size(&mut self.code, output.reg, bytes);
        } else {
            self.mov_var(ARG1, source);
            let body = if bytes {
                GlobalLabels::BifByteSizeBody
            } else {
                GlobalLabels::BifBitSizeBody
            };
            self.fragment_call(self.ga(body));
            self.mov_var(output.reg, ARG1);
        }
        self.flush_var(output);
    }

    /// Emits `self/0`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:844-857 (emit_self), OTP-29.1.1.
    pub fn emit_self(&mut self, destination: ArgRegister) {
        let output = self.pair_destination(destination.into(), TMP1);
        self.code
            .emit(|e| e.ldr_uoff(output.reg, C_P, process::SELF_PID as u32));
        self.flush_var(output);
    }

    /// Emits `node/1`: the node of an internal identifier is `erts_this_node`, of an
    /// external one the `ExternalThing`'s `node`; anything else fails or raises badarg.
    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:1084-1170 (emit_handle_node_error,
    // emit_bif_node), OTP-29.1.1.
    pub fn emit_bif_node(&mut self, fail: ArgLabel, term: ArgRegister, destination: ArgRegister) {
        let term = term.into();
        const TAG_HEADER_MASK: u64 = 0x3f;
        const TAG_HEADER_REF: u16 = 0x10;
        const TAG_HEADER_EXTERNAL_PID: u16 = 0x30;
        const TAG_HEADER_EXTERNAL_REF: u16 = 0x38;
        const TAG_IMMED1_PID: u16 = 0x3;
        const TAG_IMMED1_PORT: u8 = 0x7;
        let always_identifier =
            self.always_one_of(term, type_id::PID | type_id::PORT | type_id::REFERENCE);
        let test_internal = self.code.new_label();
        let internal = self.code.new_label();
        let next = self.code.new_label();
        let src = self.source_reg_into(term, ARG2);
        let fail_label = if fail.get() != 0 {
            self.resolve_beam_label(fail)
        } else if !always_identifier {
            self.code.new_label()
        } else {
            Label::default()
        };
        self.emit_is_boxed_arg(test_internal, term, src);
        if !self.always_one_of(term, type_id::PID | type_id::PORT) {
            self.code.emit(|e| {
                e.ldur(TMP2, src, -2)?;
                e.and_imm(TMP2, TMP2, TAG_HEADER_MASK)
            });
        }
        if self.maybe_one_of(term, type_id::REFERENCE) {
            self.code.emit(|e| e.cmp_imm(TMP2, TAG_HEADER_REF, false));
            self.code.b_cond(Cond::Eq, internal);
        }
        if !always_identifier {
            let external = self.code.new_label();
            self.code.emit(|e| {
                e.sub_imm(TMP3, TMP2, TAG_HEADER_EXTERNAL_PID, false)?;
                e.cmp_imm(
                    TMP3,
                    TAG_HEADER_EXTERNAL_REF - TAG_HEADER_EXTERNAL_PID,
                    false,
                )
            });
            if fail.get() != 0 {
                self.code.b_cond(Cond::Hi, fail_label);
            } else {
                self.code.b_cond(Cond::Ls, external);
                self.code.bind(fail_label);
                self.mov_var(XREG0, src);
                self.fragment_call(self.ga(GlobalLabels::HandleNodeError));
            }
            self.code.bind(external);
        }
        // `ExternalThing.node`, the word after the header.
        self.code.emit(|e| e.ldur(TMP1, src, 6));
        self.code.b(next);
        self.code.bind(test_internal);
        if !always_identifier {
            self.code.emit(|e| {
                e.and_imm(TMP1, src, TAG_IMMED1_MASK)?;
                e.cmp_imm(TMP1, TAG_IMMED1_PID, false)?;
                e.ccmp_imm(TMP1, TAG_IMMED1_PORT, 4, Cond::Ne)
            });
            self.code.b_cond(Cond::Ne, fail_label);
        }
        self.code.bind(internal);
        self.code
            .ldr_literal(TMP1, arinsal_term::erts_this_node_addr() as u64);
        self.code.emit(|e| e.ldr_uoff(TMP1, TMP1, 0));
        self.code.bind(next);
        let output = self.pair_destination(destination.into(), TMP2);
        self.code.emit(|e| {
            e.ldr_uoff(
                output.reg,
                TMP1,
                arinsal_term::ERL_NODE_SYSNAME_OFFSET as u32,
            )
        });
        self.flush_var(output);
    }

    /// Emits the trap state `i_length` walks: the list, the length so far and, outside
    /// guards, the original argument for an error.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:198-228 (emit_i_length_setup), OTP-29.1.1.
    pub fn emit_i_length_setup(&mut self, fail: ArgLabel, live: ArgWord, source: ArgSource) {
        let live = live.get() as u32;
        let src = self.source_reg_into(source.into(), TMP1);
        let dst1 = self.pair_destination(ArgXRegister::new(live).into(), src);
        let dst2 = self.pair_destination(ArgXRegister::new(live + 1).into(), TMP2);
        self.code.emit(|e| e.mov_const(dst2.reg, TAG_IMMED1_MASK));
        self.mov_var(dst1.reg, src);
        if fail.get() != 0 {
            self.flush_vars(dst1, dst2);
        } else {
            let dst3 = self.pair_destination(ArgXRegister::new(live + 2).into(), src);
            self.mov_var(dst3.reg, src);
            self.flush_three_vars(dst1, dst2, dst3);
        }
    }

    /// Emits `length/1`: the `i_length_{body,guard}_shared` fragment calls
    /// `erts_trapping_length_1`, which walks the trap state above the live registers; on TRAP
    /// it yields through `context_switch_simplified` and the instruction runs again at `entry`.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:323-339 (emit_i_length), OTP-29.1.1.
    pub fn emit_i_length(&mut self, fail: ArgLabel, live: ArgWord, destination: ArgRegister) {
        let (body_shared, guard_shared) = (
            self.ga(GlobalLabels::ILengthBodyShared),
            self.ga(GlobalLabels::ILengthGuardShared),
        );
        debug_assert!(
            !(body_shared == 0 || guard_shared == 0),
            "length/1 without the i_length_*_shared fragments"
        );
        let entry = self.code.new_label();
        self.code.bind(entry);
        // ARG2 = live registers, ARG3 = entry address; the result comes back in ARG1.
        self.code.emit(|e| e.mov_const(Gpr::x(1), live.get()));
        self.code.adr(Gpr::x(2), entry);
        if fail.get() != 0 {
            self.fragment_call(guard_shared);
            let fail_label = self.resolve_beam_label(fail);
            self.code.cbz(Gpr::x(0), fail_label);
        } else {
            self.fragment_call(body_shared);
        }
        self.mov_reg_to_arg(destination.into(), ARG1)
    }

    /// Emits `min/2`.
    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:1073-1077 (emit_bif_min),
    // OTP-29.1.1.
    pub fn emit_bif_min(&mut self, lhs: ArgSource, rhs: ArgSource, destination: ArgRegister) {
        self.emit_bif_min_max(Cond::Gt, lhs, rhs, destination)
    }

    /// Emits `max/2`.
    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:1067-1071 (emit_bif_max),
    // OTP-29.1.1.
    pub fn emit_bif_max(&mut self, lhs: ArgSource, rhs: ArgSource, destination: ArgRegister) {
        self.emit_bif_min_max(Cond::Lt, lhs, rhs, destination)
    }
}
