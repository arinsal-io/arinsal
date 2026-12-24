//! The type tests: `is_atom`, `is_binary`, `is_integer`, `is_function`, `is_pid`, ... and the
//! tuple tests `i_is_tagged_tuple`, `i_is_tuple_of_arity` and `i_test_arity`.
//!
//! Port of erts/emulator/beam/jit/x86/instr_common.cpp, OTP-29.1.1.

use super::{
    BIG_TAG_MASK, BITSTRING_TAG_MASK, FUN_HEADER_ARITY_OFFS, FUN_SUBTAG, HEADER_SUB_BITS, NIL,
    TAG_HEADER_FLOAT, TAG_HEADER_HEAP_BITS, TAG_HEADER_MASK, TAG_HEADER_POS_BIG, TAG_IMMED1_MASK,
    TAG_IMMED1_SMALL, TAG_IMMED2_ATOM, TAG_IMMED2_MASK, arg_ref,
};
use crate::common::args::{ArgAtom, ArgLabel, ArgRegister, ArgSmall, ArgSource, ArgVal, ArgWord};
use crate::common::types::{BeamModuleAssemblerCommon, type_id};
use crate::x86::beam_asm::register::{ARG1, ARG1D, ARG2, ARG2D, ARG3, C_P, RET, RETB, RETD};
use crate::x86::beam_asm::{
    Distance, Imm, TAG_PRIMARY_BOXED, TAG_PRIMARY_MASK, Update, emit_boxed_val,
};
use crate::x86::beam_asm_module::BeamModuleAssembler;
use crate::x86::rt::{addr, erl_is_function};
use arinsal_x64::enc::CondCode;

const TAG_IMMED1_PID: i64 = 0x03;

const TAG_IMMED1_PORT: i64 = 0x07;

const TAG_HEADER_REF: i64 = 0x10;

const TAG_HEADER_EXTERNAL_PID: i64 = 0x30;

const TAG_HEADER_EXTERNAL_PORT: i64 = 0x34;

const TAG_HEADER_EXTERNAL_REF: i64 = 0x38;

const TAG_HEADER_MAP: i64 = 0x2c;

const AM_FALSE: i64 = 0x0b;

const AM_TRUE: i64 = 0x4b;

impl BeamModuleAssembler {
    /// `emit_is_boxed(Fail, Src, Arg, dist)` after specializing for compiler type information.
    // Port of erts/emulator/beam/jit/x86/beam_asm.hpp:1324-1342 (emit_is_boxed), OTP-29.1.1.
    pub(crate) fn emit_is_boxed_source(
        &mut self,
        fail: arinsal_x64::buf::Label,
        source: ArgVal,
        reg: arinsal_x64::enc::Gp,
        distance: Distance,
    ) {
        if self.always_one_of(source, type_id::ALWAYS_BOXED) {
        } else {
            self.preserve_cache(&[], &[], |m| m.asm.emit_is_boxed(fail, reg, distance))
        }
    }

    /// Tests whether an X or Y register contains a nonempty list cell.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1130-1138
    // (emit_is_nonempty_list), OTP-29.1.1.
    pub fn emit_is_nonempty_list(&mut self, fail: ArgLabel, src: ArgRegister) {
        let list_ptr = arg_ref(src.into(), 1);
        let fail = self.resolve_beam_label(fail);
        self.preserve_cache(&[], &[], |m| {
            m.asm.emit(|e| {
                e.test_mi(
                    list_ptr,
                    i64::from(
                        super::beam_asm::TAG_PRIMARY_MASK - super::beam_asm::TAG_PRIMARY_LIST,
                    ),
                )
            });
            {
                m.asm.jcc(CondCode::NE, fail);
            }
        })
    }

    /// Tests whether Src is an atom.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1144-1161 (emit_is_atom), OTP-29.1.1.
    pub fn emit_is_atom(&mut self, fail: ArgLabel, src: ArgSource) {
        let fail = self.resolve_beam_label(fail);
        let src = src.into();
        self.mov_arg_to_reg(RET, src);
        if self.always_one_of(src, type_id::ATOM | type_id::ALWAYS_BOXED) {
            self.preserve_cache(&[], &[], |m| {
                m.asm.emit_is_not_boxed(fail, RET, Distance::Long)
            })
        } else {
            self.preserve_cache(&[RET], &[], |m| {
                m.asm.emit(|e| e.and_ri(RETB, TAG_IMMED2_MASK));
                m.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED2_ATOM));
                {
                    m.asm.jcc(CondCode::NE, fail);
                }
            })
        }
    }

    /// Tests whether Src is the `true` or `false` atom.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1163-1175 (emit_is_boolean),
    // OTP-29.1.1.
    pub fn emit_is_boolean(&mut self, fail: ArgLabel, src: ArgSource) {
        let fail = self.resolve_beam_label(fail);
        self.mov_arg_to_reg(ARG1, src.into());
        self.asm
            .emit(|e| e.and_ri(ARG1, !(AM_TRUE & !TAG_IMMED2_MASK)));
        self.asm.emit(|e| e.cmp_ri(ARG1, AM_FALSE));
        self.asm.jcc(CondCode::NE, fail);
    }

    /// Tests whether Src is any bitstring.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1177-1198
    // (emit_is_bitstring), OTP-29.1.1.
    pub fn emit_is_bitstring(&mut self, fail: ArgLabel, src: ArgSource) {
        let fail = self.resolve_beam_label(fail);
        let src = src.into();
        self.mov_arg_to_reg(ARG1, src);
        self.emit_is_boxed_source(fail, src, ARG1, Distance::Long);
        if self.masked_types(src, type_id::MAYBE_BOXED) == type_id::BITSTRING {
            return;
        }
        let boxed_ptr = self.asm.emit_ptr_val(ARG1, ARG1);
        self.preserve_cache(&[RET], &[], |m| {
            m.asm
                .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed_ptr, 0, 4)));
            m.asm.emit(|e| e.and_ri(RETB, BITSTRING_TAG_MASK));
            m.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_HEAP_BITS));
            {
                m.asm.jcc(CondCode::NE, fail);
            }
        })
    }

    /// Tests whether Src is a byte-aligned binary.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1200-1261 (emit_is_binary),
    // OTP-29.1.1.
    pub fn emit_is_binary(&mut self, fail: ArgLabel, src: ArgSource) {
        let fail = self.resolve_beam_label(fail);
        let src = src.into();
        let not_sub_bits = self.asm.new_label();
        self.mov_arg_to_reg(ARG1, src);
        self.emit_is_boxed_source(fail, src, ARG1, Distance::Long);
        let boxed_ptr = self.asm.emit_ptr_val(ARG1, ARG1);

        self.preserve_cache(&[RET, ARG2], &[], |m| {
            m.asm
                .emit(|e| e.mov_rm(RET, emit_boxed_val(boxed_ptr, 8, 8)));
            m.asm
                .emit(|e| e.mov_rm(ARG2D, emit_boxed_val(boxed_ptr, 0, 4)));
            m.asm.emit(|e| e.cmp_ri(ARG2D, HEADER_SUB_BITS));
            m.asm.short_jcc(CondCode::NE, not_sub_bits);
            m.asm
                .emit(|e| e.mov_rm(RET, emit_boxed_val(boxed_ptr, 24, 8)));
            {
                m.asm
                    .emit(|e| e.sub_rm(RET, emit_boxed_val(boxed_ptr, 16, 8)));
            }
        });
        self.asm.bind(not_sub_bits);

        self.preserve_cache(&[RET], &[], |m| {
            m.asm.emit(|e| e.shl_ri(RETD, 32 - 3));
        });
        if self.masked_types(src, type_id::MAYBE_BOXED) != type_id::BITSTRING {
            self.preserve_cache(&[ARG2], &[], |m| {
                m.asm.emit(|e| e.and_ri(ARG2D, BITSTRING_TAG_MASK));
                m.asm.emit(|e| e.or_rr(ARG2D, RETD));
                {
                    m.asm.emit(|e| e.cmp_ri(ARG2D, TAG_HEADER_HEAP_BITS));
                }
            });
        }
        self.preserve_cache(&[], &[], |m| {
            m.asm.jcc(CondCode::NE, fail);
        })
    }

    /// Tests whether Src is a float.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1263-1278 (emit_is_float), OTP-29.1.1.
    pub fn emit_is_float(&mut self, fail: ArgLabel, src: ArgSource) {
        let fail = self.resolve_beam_label(fail);
        let src = src.into();
        self.mov_arg_to_reg(ARG1, src);
        self.emit_is_boxed_source(fail, src, ARG1, Distance::Long);
        if self.masked_types(src, type_id::MAYBE_BOXED) == type_id::FLOAT {
            return;
        }
        let boxed_ptr = self.asm.emit_ptr_val(ARG1, ARG1);
        self.preserve_cache(&[], &[], |m| {
            m.asm
                .emit(|e| e.cmp_mi(emit_boxed_val(boxed_ptr, 0, 8), TAG_HEADER_FLOAT));
            {
                m.asm.jcc(CondCode::NE, fail);
            }
        })
    }

    /// Tests whether Src is a function.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1280-1296 (emit_is_function),
    // OTP-29.1.1.
    pub fn emit_is_function(&mut self, fail: ArgLabel, src: ArgRegister) {
        let fail = self.resolve_beam_label(fail);
        let src = src.into();
        self.mov_arg_to_reg(RET, src);
        self.emit_is_boxed_source(fail, src, RET, Distance::Long);
        if self.masked_types(src, type_id::MAYBE_BOXED) == type_id::FUN {
            return;
        }
        let boxed_ptr = self.asm.emit_ptr_val(RET, RET);
        self.preserve_cache(&[], &[], |m| {
            m.asm
                .emit(|e| e.cmp_mi(emit_boxed_val(boxed_ptr, 0, 1), FUN_SUBTAG));
            {
                m.asm.jcc(CondCode::NE, fail);
            }
        })
    }

    /// Tests whether Src is a small or boxed integer.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1342-1396 (emit_is_integer),
    // OTP-29.1.1.
    pub fn emit_is_integer(&mut self, fail: ArgLabel, src: ArgSource) {
        let fail = self.resolve_beam_label(fail);
        let src = src.into();
        if self.always_immediate(src) {
            self.mov_arg_to_reg(RET, src);
            return self.preserve_cache(&[RET], &[], |m| {
                m.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
                m.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_SMALL));
                {
                    m.asm.jcc(CondCode::NE, fail);
                }
            });
        }

        let next = self.asm.new_label();
        self.mov_arg_to_reg(ARG1, src);
        if self.always_one_of(src, type_id::INTEGER | type_id::ALWAYS_BOXED) {
            self.emit_is_boxed_source(next, src, ARG1, Distance::Long);
        } else {
            self.preserve_cache(&[RET], &[], |m| {
                m.asm.emit(|e| e.mov_rr(RETD, ARG1D));
                m.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
                m.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_SMALL));
                {
                    m.asm.short_jcc(CondCode::E, next);
                }
            });
            self.emit_is_boxed_source(fail, src, RET, Distance::Long);
        }
        if self.masked_types(src, type_id::MAYBE_BOXED) != type_id::INTEGER {
            let boxed_ptr = self.asm.emit_ptr_val(ARG1, ARG1);
            self.preserve_cache(&[RET], &[], |m| {
                m.asm
                    .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed_ptr, 0, 4)));
                m.asm.emit(|e| e.and_ri(RETB, BIG_TAG_MASK));
                m.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_POS_BIG));
                {
                    m.asm.jcc(CondCode::NE, fail);
                }
            });
        }
        self.asm.bind(next);
    }

    /// Tests whether Src is nil or a cons cell.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1398-1410 (emit_is_list), OTP-29.1.1.
    pub fn emit_is_list(&mut self, fail: ArgLabel, src: ArgSource) {
        let fail = self.resolve_beam_label(fail);
        let next = self.asm.new_label();
        self.mov_arg_to_reg(RET, src.into());
        self.preserve_cache(&[], &[], |m| {
            m.asm.emit(|e| e.cmp_ri(RET, NIL));
            {
                m.asm.short_jcc(CondCode::E, next);
            }
        });
        self.emit_is_cons(fail, RET, Distance::Long);
        self.asm.bind(next);
    }

    /// Tests whether Src is a map.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1412-1433 (emit_is_map), OTP-29.1.1.
    pub fn emit_is_map(&mut self, fail: ArgLabel, src: ArgSource) {
        let fail = self.resolve_beam_label(fail);
        let src = src.into();
        self.mov_arg_to_reg(ARG1, src);
        self.emit_is_boxed_source(fail, src, ARG1, Distance::Long);
        if self.masked_types(src, type_id::MAYBE_BOXED) == type_id::MAP {
            return;
        }
        let boxed_ptr = self.asm.emit_ptr_val(RET, ARG1);
        self.preserve_cache(&[RET], &[], |m| {
            m.asm
                .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed_ptr, 0, 4)));
            m.asm.emit(|e| e.and_ri(RETB, TAG_HEADER_MASK));
            m.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_MAP));
            {
                m.asm.jcc(CondCode::NE, fail);
            }
        })
    }

    /// Tests whether an X or Y register contains nil.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1435-1441 (emit_is_nil), OTP-29.1.1.
    pub fn emit_is_nil(&mut self, fail: ArgLabel, src: ArgRegister) {
        let fail = self.resolve_beam_label(fail);
        let src = arg_ref(src.into(), 1);
        self.preserve_cache(&[], &[], |m| {
            m.asm.emit(|e| e.cmp_mi(src, NIL));
            {
                m.asm.jcc(CondCode::NE, fail);
            }
        })
    }

    /// Tests whether Src is an integer or float.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1443-1479 (emit_is_number),
    // OTP-29.1.1.
    pub fn emit_is_number(&mut self, fail: ArgLabel, src: ArgSource) {
        let fail = self.resolve_beam_label(fail);
        let src = src.into();
        let next = self.asm.new_label();
        self.mov_arg_to_reg(ARG1, src);
        if self.always_one_of(src, type_id::INTEGER | type_id::ALWAYS_BOXED) {
            self.emit_is_boxed_source(next, src, ARG1, Distance::Long);
        } else {
            self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
            self.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
            self.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_SMALL));
            self.asm.short_jcc(CondCode::E, next);
            self.emit_is_boxed_source(fail, src, RET, Distance::Long);
        }
        if self.masked_types(src, type_id::MAYBE_BOXED) != type_id::NUMBER {
            let boxed_ptr = self.asm.emit_ptr_val(ARG1, ARG1);
            self.asm
                .emit(|e| e.mov_rm(ARG1, emit_boxed_val(boxed_ptr, 0, 8)));
            self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
            self.asm.emit(|e| e.and_ri(RETB, BIG_TAG_MASK));
            self.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_POS_BIG));
            self.asm.short_jcc(CondCode::E, next);
            self.asm.emit(|e| e.cmp_ri(ARG1D, TAG_HEADER_FLOAT));
            self.asm.jcc(CondCode::NE, fail);
        }
        self.asm.bind(next);
    }

    /// Tests whether Src is a local or external pid.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1481-1519 (emit_is_pid), OTP-29.1.1.
    pub fn emit_is_pid(&mut self, fail: ArgLabel, src: ArgSource) {
        let fail = self.resolve_beam_label(fail);
        let src = src.into();
        let next = self.asm.new_label();
        self.mov_arg_to_reg(ARG1, src);
        if self.always_one_of(src, type_id::PID | type_id::ALWAYS_BOXED) {
            self.emit_is_boxed_source(next, src, ARG1, Distance::Long);
        } else {
            self.preserve_cache(&[RET], &[], |m| {
                m.asm.emit(|e| e.mov_rr(RETD, ARG1D));
                m.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
                m.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_PID));
                {
                    m.asm.short_jcc(CondCode::E, next);
                }
            });
            self.emit_is_boxed_source(fail, src, RET, Distance::Long);
        }
        if self.masked_types(src, type_id::MAYBE_BOXED) != type_id::PID {
            let boxed_ptr = self.asm.emit_ptr_val(ARG1, ARG1);
            self.preserve_cache(&[RET], &[], |m| {
                m.asm
                    .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed_ptr, 0, 4)));
                m.asm.emit(|e| e.and_ri(RETB, TAG_HEADER_MASK));
                m.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_EXTERNAL_PID));
                {
                    m.asm.jcc(CondCode::NE, fail);
                }
            });
        }
        self.asm.bind(next);
    }

    /// Tests whether Src is an external port.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1521-1551 (emit_is_port), OTP-29.1.1.
    pub fn emit_is_port(&mut self, fail: ArgLabel, src: ArgSource) {
        let fail = self.resolve_beam_label(fail);
        let src = src.into();
        let next = self.asm.new_label();
        self.mov_arg_to_reg(ARG1, src);
        if self.always_one_of(src, type_id::PORT | type_id::ALWAYS_BOXED) {
            self.emit_is_boxed_source(next, src, ARG1, Distance::Long);
        } else {
            self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
            self.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
            self.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_PORT));
            self.asm.short_jcc(CondCode::E, next);
            self.emit_is_boxed_source(fail, src, RET, Distance::Long);
        }
        if self.masked_types(src, type_id::MAYBE_BOXED) != type_id::PORT {
            let boxed_ptr = self.asm.emit_ptr_val(ARG1, ARG1);
            self.asm
                .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed_ptr, 0, 4)));
            self.asm.emit(|e| e.and_ri(RETB, TAG_HEADER_MASK));
            self.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_EXTERNAL_PORT));
            self.asm.jcc(CondCode::NE, fail);
        }
        self.asm.bind(next);
    }

    /// Tests whether Src is a local or external reference.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1553-1578
    // (emit_is_reference), OTP-29.1.1.
    pub fn emit_is_reference(&mut self, fail: ArgLabel, src: ArgSource) {
        let fail = self.resolve_beam_label(fail);
        let src = src.into();
        self.mov_arg_to_reg(ARG1, src);
        self.emit_is_boxed_source(fail, src, ARG1, Distance::Long);
        if self.masked_types(src, type_id::MAYBE_BOXED) != type_id::REFERENCE {
            let next = self.asm.new_label();
            self.preserve_cache(&[RET], &[], |m| {
                let boxed_ptr = m.asm.emit_ptr_val(ARG1, ARG1);
                m.asm
                    .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed_ptr, 0, 4)));
                m.asm.emit(|e| e.and_ri(RETB, TAG_HEADER_MASK));
                m.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_REF));
                m.asm.short_jcc(CondCode::E, next);
                m.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_EXTERNAL_REF));
                {
                    m.asm.jcc(CondCode::NE, fail);
                }
            });
            self.asm.bind(next);
        }
    }

    /// Tests a tuple's header arity and first element tag, leaving its pointer in ARG2.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1580-1598
    // (emit_i_is_tagged_tuple), OTP-29.1.1.
    pub fn emit_i_is_tagged_tuple(
        &mut self,
        fail: ArgLabel,
        src: ArgSource,
        arity_word: ArgWord,
        tag_word: ArgAtom,
    ) {
        let fail = self.resolve_beam_label(fail);
        let src = src.into();
        let arity_word = Imm::from(arity_word.get());
        let tag_word = Imm::from(tag_word.get());
        self.mov_arg_to_reg(ARG2, src);
        self.emit_is_boxed_source(fail, src, ARG2, Distance::Long);
        let boxed_ptr = self.asm.emit_ptr_val(ARG2, ARG2);
        self.preserve_cache(&[], &[], |m| {
            m.asm
                .emit(|e| e.cmp_mi(emit_boxed_val(boxed_ptr, 0, 4), arity_word.get()));
            m.asm.jcc(CondCode::NE, fail);
            m.asm
                .emit(|e| e.cmp_mi(emit_boxed_val(boxed_ptr, 8, 8), tag_word.get()));
            {
                m.asm.jcc(CondCode::NE, fail);
            }
        })
    }

    /// Distinguishes non-tuples from tuples with the wrong record tag or arity.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1600-1624
    // (emit_i_is_tagged_tuple_ff), OTP-29.1.1.
    pub fn emit_i_is_tagged_tuple_ff(
        &mut self,
        not_tuple: ArgLabel,
        not_record: ArgLabel,
        src: ArgSource,
        arity_word: ArgWord,
        tag_word: ArgAtom,
    ) {
        let not_tuple = self.resolve_beam_label(not_tuple);
        let not_record = self.resolve_beam_label(not_record);
        let src = src.into();
        let arity_word = Imm::from(arity_word.get());
        let tag_word = Imm::from(tag_word.get());
        self.mov_arg_to_reg(ARG2, src);
        self.emit_is_boxed_source(not_tuple, src, ARG2, Distance::Long);
        let boxed_ptr = self.asm.emit_ptr_val(ARG2, ARG2);
        self.asm
            .emit(|e| e.mov_rm(ARG1, emit_boxed_val(boxed_ptr, 0, 8)));
        self.asm.emit(|e| e.test_ri(ARG1.r8(), TAG_HEADER_MASK));
        self.asm.jcc(CondCode::NE, not_tuple);
        self.asm.emit(|e| e.cmp_ri(ARG1D, arity_word.get()));
        self.asm.jcc(CondCode::NE, not_record);
        self.asm
            .emit(|e| e.cmp_mi(emit_boxed_val(boxed_ptr, 8, 8), tag_word.get()));
        self.asm.jcc(CondCode::NE, not_record);
    }

    /// Tests tuple boxedness and leaves its untagged pointer in ARG2.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1625-1653 (emit_i_is_tuple),
    // OTP-29.1.1.
    pub fn emit_i_is_tuple(&mut self, fail: ArgLabel, src: ArgSource) {
        let fail = self.resolve_beam_label(fail);
        let src = src.into();
        self.mov_arg_to_reg(ARG2, src);
        if self.masked_types(src, type_id::MAYBE_BOXED) == type_id::TUPLE {
            self.asm.emit_ptr_val(ARG2, ARG2);
            self.preserve_cache(&[], &[], |m| {
                m.asm.emit(|e| {
                    e.test_ri(ARG2.r8(), i64::from(TAG_PRIMARY_MASK - TAG_PRIMARY_BOXED))
                });
            });
        } else {
            self.emit_is_boxed_source(fail, src, ARG2, Distance::Long);
            let boxed_ptr = self.asm.emit_ptr_val(ARG2, ARG2);
            self.preserve_cache(&[], &[], |m| {
                m.asm
                    .emit(|e| e.test_mi(emit_boxed_val(boxed_ptr, 0, 1), TAG_HEADER_MASK));
            });
        }
        self.preserve_cache(&[], &[], |m| {
            m.asm.jcc(CondCode::NE, fail);
        })
    }

    /// Tests tuple boxedness and arity, leaving its untagged pointer in ARG2.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1655-1670
    // (emit_i_is_tuple_of_arity), OTP-29.1.1.
    pub fn emit_i_is_tuple_of_arity(
        &mut self,
        fail: ArgLabel,
        src: ArgSource,
        arity_word: ArgWord,
    ) {
        let fail = self.resolve_beam_label(fail);
        let src = src.into();
        let arity_word = Imm::from(arity_word.get());
        self.mov_arg_to_reg(ARG2, src);
        self.emit_is_boxed_source(fail, src, ARG2, Distance::Long);
        let boxed_ptr = self.asm.emit_ptr_val(ARG2, ARG2);
        self.preserve_cache(&[], &[], |m| {
            m.asm
                .emit(|e| e.cmp_mi(emit_boxed_val(boxed_ptr, 0, 4), arity_word.get()));
            {
                m.asm.jcc(CondCode::NE, fail);
            }
        })
    }

    /// Splits non-tuple and wrong-arity failures while retaining the tuple pointer in ARG2.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1672-1706
    // (emit_i_is_tuple_of_arity_ff), OTP-29.1.1.
    pub fn emit_i_is_tuple_of_arity_ff(
        &mut self,
        not_tuple: ArgLabel,
        bad_arity: ArgLabel,
        src: ArgSource,
        arity_word: ArgWord,
    ) {
        let not_tuple = self.resolve_beam_label(not_tuple);
        let bad_arity = self.resolve_beam_label(bad_arity);
        let src = src.into();
        let arity_word = Imm::from(arity_word.get());
        self.mov_arg_to_reg(ARG2, src);
        let boxed_ptr = self.asm.emit_ptr_val(ARG2, ARG2);
        if self.masked_types(src, type_id::MAYBE_BOXED) == type_id::TUPLE {
            self.emit_is_boxed(not_tuple, ARG2, Distance::Long);
            self.preserve_cache(&[], &[], |m| {
                m.asm
                    .emit(|e| e.cmp_mi(emit_boxed_val(boxed_ptr, 0, 4), arity_word.get()));
                {
                    m.asm.jcc(CondCode::NE, bad_arity);
                }
            })
        } else {
            self.emit_is_boxed_source(not_tuple, src, ARG2, Distance::Long);
            self.preserve_cache(&[RET], &[], |m| {
                m.asm
                    .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed_ptr, 0, 4)));
                m.asm.emit(|e| e.test_ri(RETB, TAG_HEADER_MASK));
                m.asm.jcc(CondCode::NE, not_tuple);
                m.asm.emit(|e| e.cmp_ri(RETD, arity_word.get()));
                {
                    m.asm.jcc(CondCode::NE, bad_arity);
                }
            })
        }
    }

    /// Tests the tuple arity at the tuple pointer left in ARG2.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1708-1720
    // (emit_i_test_arity), OTP-29.1.1.
    pub fn emit_i_test_arity(&mut self, fail: ArgLabel, src: ArgSource, arity_word: ArgWord) {
        let fail = self.resolve_beam_label(fail);
        let arity_word = Imm::from(arity_word.get());
        self.mov_arg_to_reg(ARG2, src.into());
        let boxed_ptr = self.asm.emit_ptr_val(ARG2, ARG2);
        self.preserve_cache(&[], &[], |m| {
            m.asm
                .emit(|e| e.cmp_mi(emit_boxed_val(boxed_ptr, 0, 4), arity_word.get()));
            {
                m.asm.jcc(CondCode::NE, fail);
            }
        })
    }

    /// Checks a fun value against a literal arity or calls `erl_is_function/3` for a dynamic one.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1298-1330 (emit_is_function2), OTP-29.1.1.
    pub fn emit_is_function2(&mut self, fail: ArgLabel, src: ArgSource, arity: ArgSource) {
        let fail = self.resolve_beam_label(fail);
        let (src, arity): (ArgVal, ArgVal) = (src.into(), arity.into());
        if !arity.is_small() {
            self.mov_arg_to_reg(ARG2, src);
            self.mov_arg_to_reg(ARG3, arity);
            self.asm.emit_enter_runtime(Update::NONE);
            self.asm.emit(|e| e.mov_rr(ARG1, C_P));
            self.asm.runtime_call(addr(erl_is_function as *const ()));
            self.asm.emit_leave_runtime(Update::NONE);
            self.asm.emit(|e| e.cmp_ri(RET, AM_TRUE));
            self.asm.jcc(CondCode::NE, fail);
            return;
        }
        // OTP assigns the untagged value to C++ `unsigned` before testing MAX_ARG.
        let arity = arity.r#as::<ArgSmall>().get_unsigned() as u32;
        if arity > 255 {
            self.asm.jmp(fail);
            return;
        }

        self.mov_arg_to_reg(ARG1, src);
        self.emit_is_boxed_source(fail, src, ARG1, Distance::Long);
        let boxed_ptr = self.asm.emit_ptr_val(ARG1, ARG1);
        let expected = FUN_SUBTAG | (i64::from(arity) << FUN_HEADER_ARITY_OFFS);
        self.preserve_cache(&[], &[], |m| {
            m.asm
                .emit(|e| e.cmp_mi(emit_boxed_val(boxed_ptr, 0, 2), expected));
            {
                m.asm.jcc(CondCode::NE, fail);
            }
        })
    }
}
