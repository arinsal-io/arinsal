//! Port of erts/emulator/beam/jit/x86/instr_bs.cpp, OTP-29.1.1: the bit syntax matching
//! instructions (`i_bs_start_match3`, `i_bs_match`, `i_bs_match_test_heap`, `bs_get_*`,
//! `i_bs_get_*`, `i_bs_skip_*`, `bs_set_position`, ...), `bs_init_writable`, and the global
//! fragments `bs_size_check_shared`, `bs_get_tail_shared`, `bs_get_utf8_shared`,
//! `bs_get_utf8_short_shared`, `bs_create_bin_error_shared`, `get_sint64_shared`,
//! `construct_utf8_shared` and `store_unaligned`. Every `emit_*` is one erts
//! `BeamModuleAssembler::emit_*` or
//! `BeamGlobalAssembler::emit_*`; segment planning is the arch-neutral port of
//! jit/beam_jit_bs.cpp in `common::bs`.

use arinsal_x64::buf::Label;
use arinsal_x64::enc::{self, CondCode, Gp, Mem, byte_ptr, dword_ptr, qword_ptr, word_ptr};

use super::beam_asm::register::{
    ACTIVE_CODE_IX, ARG1, ARG1D, ARG2, ARG2D, ARG3, ARG3D, ARG4, ARG4D, ARG5, ARG5D, ARG6, ARG6D,
    C_P, HTOP, RET, RETB, RETD, TMP1,
};
use super::beam_asm::{
    BeamAssembler, CpuFeature, Disp, Distance, TAG_PRIMARY_BOXED, Update, emit_boxed_val,
    get_scheduler_reg_ref, get_x_ref_at, process, tmp_mem_q,
};
use super::beam_asm_global::{BeamGlobalAssembler, GlobalLabels};
use super::beam_asm_module::{BeamModuleAssembler, arg_word};
use super::rt::addr;
pub use super::rt::{
    beam_jit_bs_construct_fail_info, beam_jit_bs_field_size_argument_error,
    beam_jit_bs_get_integer, beam_jit_bs_init_bits, beam_jit_bs_put_binary_all,
    erts_bs_append_checked, erts_bs_get_binary_2, erts_bs_get_float_2, erts_bs_get_integer_2,
    erts_bs_get_utf8, erts_bs_get_utf16, erts_bs_init_writable, erts_bs_private_append_checked,
    erts_bs_put_binary, erts_bs_put_binary_all, erts_bs_put_float, erts_bs_put_integer_be,
    erts_bs_put_integer_le, erts_bs_put_string, erts_bs_put_utf16, erts_bs_start_match_3,
    erts_build_sub_bitstring, erts_cmp_bits,
};
use crate::common::args::{
    ArgBytePtr, ArgLabel, ArgRegister, ArgSmall, ArgSource, ArgVal, ArgWord,
};
use crate::common::bs::{
    Action, BIN_FLAGS_APPENDING, BIN_REF_VAL_OFFSET, BINARY_APPARENT_SIZE_OFFSET,
    BINARY_FLAGS_OFFSET, BINARY_ORIG_BYTES_OFFSET, BINARY_ORIG_SIZE_OFFSET,
    BUILD_SUB_BITSTRING_HEAP_NEED, BscAction, BscInfo, BscReason, BscValue, ERL_ONHEAP_BITS_LIMIT,
    ERL_SUB_BITS_SIZE, SMALL_BITS, SUB_BITS_END_OFFSET, SUB_BITS_ORIG_OFFSET,
    beam_jit_bsc_combine_segments, beam_jit_bsc_init, beam_jit_bsm_init, heap_bits_size,
    opt_bsm_segments, update_bsc_reason_info,
};
use crate::common::types::{BeamModuleAssemblerCommon, type_id};
use arinsal_term::{Atom, Term, atoms};

// erl_term.h, erl_bits.h, big.h (64-bit, OTP-29.1.1).
const TAG_IMMED1_SIZE: i64 = 4;
const TAG_IMMED1_MASK: i64 = 0x0f;
const TAG_IMMED1_SMALL: i64 = 0x0f;
const TAG_PRIMARY_MASK: i64 = 0x3;
const TAG_PRIMARY_LIST: i64 = 0x1;
/// `TAG_PTR_MASK__` (erl_term.h, `ARCH_64`).
pub(super) const TAG_PTR_MASK: i64 = 0x7;
const TAG_HEADER_MASK: i64 = 0x3f;
const TAG_HEADER_HEAP_BITS: u64 = 0x20;
pub(super) const BITSTRING_TAG_MASK: i64 = 0x3b;
const POS_BIG_SUBTAG: i64 = 0x08;
const NEG_BIG_SUBTAG: i64 = 0x0c;
const HEADER_ARITY_OFFS: u32 = 6;
/// `MAX_SMALL`.
const MAX_SMALL: i64 = (1 << (SMALL_BITS - 1)) - 1;
/// `ERL_UNIT_BITS` (erl_bits.h).
const ERL_UNIT_BITS: u64 = 8;
/// `ERL_SUB_BITS_FLAG_MASK` and `ERL_SUB_BITS_FLAGS_MATCH_CONTEXT` (erl_bits.h).
pub(super) const ERL_SUB_BITS_FLAG_MASK: i64 = 3;
pub(super) const ERL_SUB_BITS_FLAGS_MATCH_CONTEXT: i64 = 1;
/// `HEADER_SUB_BITS`: `_make_header(ERL_SUB_BITS_SIZE - 1, _TAG_HEADER_SUB_BITS)`.
pub(super) const HEADER_SUB_BITS: i64 =
    (((ERL_SUB_BITS_SIZE - 1) << HEADER_ARITY_OFFS) | 0x24) as i64;
/// `FLOAT_SIZE_OBJECT` (erl_term.h): `DOUBLE_DATA_WORDS + 1`.
const FLOAT_SIZE_OBJECT: u64 = 2;
/// `BSF_LITTLE`, `BSF_SIGNED`, `BSF_NATIVE` (erl_bits.h).
pub(super) const BSF_LITTLE: u64 = 2;
pub(super) const BSF_SIGNED: u64 = 4;
pub(super) const BSF_NATIVE: u64 = 16;

// Port of std::gcd use in erts/emulator/beam/jit/x86/instr_bs.cpp:1639-2672,
// (emit_i_bs_create_bin), OTP-29.1.1.
fn gcd_u64(mut left: u64, mut right: u64) -> u64 {
    while right != 0 {
        (left, right) = (right, left % right);
    }
    left
}

/// `ArgAtom(atom)`.
fn atom_arg(atom: Atom) -> ArgVal {
    ArgVal::immed(Term::atom(atom).word())
}

/// `offsetof(ErlSubBits, field)` (erl_bits.h): `thing_word`, `base_flags`, `start`, `end`,
/// `orig`, one word each.
pub(super) const SUB_BITS_BASE_FLAGS: i32 = 8;
pub(super) const SUB_BITS_START: i32 = 16;
pub(super) const SUB_BITS_END: i32 = 24;
pub(super) const SUB_BITS_ORIG: i32 = 32;

const fn make_small(value: u64) -> i64 {
    ((value << TAG_IMMED1_SIZE) | TAG_IMMED1_SMALL as u64) as i64
}

/// `_make_header(sz, tag)`.
const fn make_header(size: u64, tag: u64) -> u64 {
    (size << HEADER_ARITY_OFFS) | tag
}

/// `header_heap_bits(num_bits)` (erl_bits.h).
pub(super) fn header_heap_bits(bits: u64) -> i64 {
    make_header(heap_bits_size(bits) - 1, TAG_HEADER_HEAP_BITS) as i64
}

/// `x86::qword_ptr(0, index, shift)`: an index-only address.
const fn index_ptr(index: Gp, shift: u8) -> Mem {
    Mem {
        base: None,
        index: Some(index),
        shift,
        disp: 0,
        size: 8,
    }
}

pub(super) fn boxed(src: Gp, offset: i32) -> Mem {
    emit_boxed_val(src, offset, 8)
}

impl BeamModuleAssembler {
    fn beam_label(&self, label: ArgLabel) -> Label {
        self.resolve_beam_label(label)
    }

    /// `safe_fragment_call(ga->get_<label>())`.
    fn safe_fragment_call_ga(&mut self, label: GlobalLabels) {
        let fragment = self.ga_get(label);
        self.safe_fragment_call(fragment);
    }

    /// Loads the size of a segment times `unit` into `out` (clobbering RET and ARG3), jumping
    /// to `fail` when the size is not a valid one (or above `max_size` when non-zero).
    /// Returns -1 for an invalid immediate, 0 for a valid immediate and 1 for a dynamic size.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:34-126 (emit_bs_get_field_size),
    // OTP-29.1.1.
    fn emit_bs_get_field_size(
        &mut self,
        size: ArgSource,
        unit: i32,
        fail: Label,
        out: Gp,
        max_size: u32,
    ) -> i32 {
        let size = ArgVal::from(size);
        if size.is_immed() {
            if size.is_small() {
                let sval = size.r#as::<ArgSmall>().get_signed();
                if sval >= 0
                    && (max_size == 0 || sval <= i64::from(max_size))
                    && sval <= MAX_SMALL / i64::from(unit)
                {
                    self.asm
                        .mov_imm(out, (sval * i64::from(unit)).cast_unsigned());
                    return 0;
                }
            }
            self.asm.jmp(fail);
            return -1;
        }

        let mut can_fail = true;
        self.mov_arg_to_reg(RET, size);
        if self.always_small(size) {
            let (min, max) = self.get_clamped_range(size);
            can_fail = !(0 <= min && (max >> (SMALL_BITS - ERL_UNIT_BITS)) == 0);
        } else {
            self.asm.emit(|e| e.mov_rr(ARG3D, RETD));
            self.asm.emit(|e| e.and_ri(ARG3D, TAG_IMMED1_MASK));
            self.asm.emit(|e| e.cmp_ri(ARG3D, TAG_IMMED1_SMALL));
            self.asm.jcc(CondCode::NE, fail);
        }

        if max_size != 0 {
            self.asm
                .emit(|e| e.cmp_ri(RET, make_small(u64::from(max_size))));
            self.asm.jcc(CondCode::A, fail);
        }

        if unit == 0 {
            self.asm.mov_imm(RET, 0);
        } else if unit == 1 {
            self.asm.emit(|e| e.sar_ri(RET, TAG_IMMED1_SIZE));
            if can_fail {
                self.asm.jcc(CondCode::S, fail);
            }
        } else if !can_fail && unit.cast_unsigned().is_power_of_two() {
            let trailing_bits = i64::from(unit.trailing_zeros());
            self.asm.emit(|e| e.and_ri(RET, !TAG_IMMED1_MASK));
            if trailing_bits < TAG_IMMED1_SIZE {
                self.asm
                    .emit(|e| e.sar_ri(RET, TAG_IMMED1_SIZE - trailing_bits));
            } else if trailing_bits > TAG_IMMED1_SIZE {
                self.asm
                    .emit(|e| e.shl_ri(RET, trailing_bits - TAG_IMMED1_SIZE));
            }
        } else {
            // Untag the size but don't shift it yet: fail on overflow if the final result
            // doesn't fit into a small.
            self.asm.emit(|e| e.and_ri(RET, !TAG_IMMED1_MASK));
            if can_fail {
                self.asm.jcc(CondCode::S, fail);
            }
            self.asm.mov_imm(ARG3, i64::from(unit).cast_unsigned());
            self.asm.emit(|e| e.mul_r(ARG3));
            if can_fail {
                self.asm.jcc(CondCode::O, fail);
            }
            self.asm.emit(|e| e.sar_ri(RET, TAG_IMMED1_SIZE));
        }

        if out != RET {
            self.asm.emit(|e| e.mov_rr(out, RET));
        }
        1
    }

    /// `i_bs_start_match3 Src Live Fail Dst`: a match context for a bitstring, or the
    /// context itself.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:138-201 (emit_i_bs_start_match3),
    // OTP-29.1.1.
    pub fn emit_i_bs_start_match3(
        &mut self,
        src: ArgRegister,
        live: ArgWord,
        fail: ArgLabel,
        dst: ArgRegister,
    ) {
        let src = src.into();
        let next = self.asm.new_label();
        self.mov_arg_to_reg(ARG2, src);
        if fail.get() != 0 {
            let fail = self.beam_label(fail);
            self.emit_is_boxed_source(fail, src, ARG2, Distance::Long);
        }
        // bs_start_match3 may not throw; the compiler emits {f,0} only when the source is a
        // match context or a bitstring.
        let boxed_ptr = self.asm.emit_ptr_val(ARG1, ARG2);
        // Boxed terms have at least one word past the header, so base_flags is loaded
        // together with the thing word speculatively.
        self.asm
            .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed_ptr, SUB_BITS_BASE_FLAGS, 4)));
        self.asm.emit(|e| e.and_ri(RETD, ERL_SUB_BITS_FLAG_MASK));
        self.asm
            .emit(|e| e.xor_ri(RETD, HEADER_SUB_BITS | ERL_SUB_BITS_FLAGS_MATCH_CONTEXT));
        self.asm
            .emit(|e| e.xor_rm(RETD, emit_boxed_val(boxed_ptr, 0, 4)));
        self.asm.short_jcc(CondCode::E, next);

        // RETd holds the thing word and the flag bits that differ; a bitstring has all bits
        // within the bitstring mask zero.
        if fail.get() != 0 {
            let fail = self.beam_label(fail);
            self.asm
                .emit(|e| e.and_ri(RETD, BITSTRING_TAG_MASK & !TAG_PRIMARY_MASK));
            self.asm.jcc(CondCode::NE, fail);
        }

        self.emit_gc_test_preserve(ERL_SUB_BITS_SIZE, live.get(), src, ARG2);
        self.asm.emit_enter_runtime(Update::HEAP_ONLY_ALLOC);
        self.asm.emit(|e| e.mov_rr(ARG1, C_P));
        // ARG2 was set above.
        self.asm
            .runtime_call(addr(erts_bs_start_match_3 as *const ()));
        self.asm.emit_leave_runtime(Update::HEAP_ONLY_ALLOC);
        self.asm
            .emit(|e| e.lea(ARG2, qword_ptr(RET, i32::from(TAG_PRIMARY_BOXED))));

        self.asm.bind(next);
        self.mov_arg_from_reg(dst.into(), ARG2)
    }

    /// `i_bs_match_string Ctx Fail Bits Ptr`.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:203-247 (emit_i_bs_match_string),
    // OTP-29.1.1.
    pub fn emit_i_bs_match_string(
        &mut self,
        ctx: ArgRegister,
        fail: ArgLabel,
        bits: ArgWord,
        ptr: ArgBytePtr,
    ) {
        let size = bits.get();
        let fail = self.beam_label(fail);
        self.mov_arg_to_reg(ARG1, ctx.into());

        self.asm
            .emit(|e| e.mov_rm(ARG2, boxed(ARG1, SUB_BITS_START)));
        self.asm.emit(|e| e.lea(ARG3, qword_ptr(ARG2, size as i32)));
        self.asm.emit(|e| e.cmp_rm(ARG3, boxed(ARG1, SUB_BITS_END)));
        self.asm.jcc(CondCode::A, fail);

        self.asm.emit(|e| e.mov_mr(tmp_mem_q(0), ARG1));

        // ARG4 = sb->start & 7
        self.asm.emit(|e| e.mov_rr(ARG4, ARG2));
        self.asm.emit(|e| e.and_ri(ARG4, 7));

        // ARG3 = sb->base_flags + (sb->start >> 3) - match_ctx_flag
        self.asm.emit(|e| e.shr_ri(ARG2, 3));
        self.asm
            .emit(|e| e.mov_rm(ARG3, boxed(ARG1, SUB_BITS_BASE_FLAGS)));
        self.asm.emit(|e| {
            e.lea(
                ARG3,
                Mem::base_index(ARG3, ARG2, 0, -(ERL_SUB_BITS_FLAGS_MATCH_CONTEXT as i32), 8),
            )
        });

        self.asm.emit_enter_runtime(Update::NONE);
        self.mov_arg_to_reg(ARG1, ptr.into());
        self.asm.mov_imm(ARG2, 0);
        self.asm.mov_imm(ARG5, size);
        self.asm.runtime_call(addr(erts_cmp_bits as *const ()));
        self.asm.emit_leave_runtime(Update::NONE);

        self.asm.emit(|e| e.test_rr(RET, RET));
        self.asm.jcc(CondCode::NE, fail);

        self.asm.emit(|e| e.mov_rm(ARG1, tmp_mem_q(0)));
        self.asm
            .emit(|e| e.add_mi(boxed(ARG1, SUB_BITS_START), size as i64));
    }

    /// `i_bs_get_position Ctx Dst`: the match position as a small.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:249-267 (emit_i_bs_get_position),
    // OTP-29.1.1.
    pub fn emit_i_bs_get_position(&mut self, ctx: ArgRegister, dst: ArgRegister) {
        let (ctx, dst) = (ctx.into(), dst.into());
        let tmp_reg = self.alloc_temp_reg();
        self.mov_arg_to_reg(ARG1, ctx);
        // Match contexts can never be literals, so literal tags need no clearing.
        self.mov_preserve_cache_load(tmp_reg, boxed(ARG1, SUB_BITS_START));
        self.preserve_cache(&[tmp_reg], &[], |m| {
            // `a.sal`: the same encoding as `shl` (`D1 /4`, `C1 /4 ib`).
            m.asm.emit(|e| e.shl_ri(tmp_reg, TAG_IMMED1_SIZE));
            {
                m.asm.emit(|e| e.or_ri(tmp_reg, TAG_IMMED1_SMALL));
            }
        });
        self.mov_arg_from_reg(dst, tmp_reg)
    }

    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:269-298 (emit_bs_get_small),
    // OTP-29.1.1.
    fn emit_bs_get_small(
        &mut self,
        fail: Label,
        ctx: ArgRegister,
        _live: ArgWord,
        sz: ArgSource,
        unit: u64,
        flags: u64,
    ) {
        // Clobbers RET + ARG3; a negative result means we always fail.
        if self.emit_bs_get_field_size(sz, unit as i32, fail, ARG2, 0) >= 0 {
            self.asm.mov_imm(ARG3, flags);
            self.mov_arg_to_reg(ARG4, ctx.into());
            self.asm
                .emit(|e| e.sub_ri(ARG4, i64::from(TAG_PRIMARY_BOXED)));
            self.asm.emit_enter_runtime(Update::NONE);
            // The process argument is never used.
            self.asm
                .runtime_call(addr(erts_bs_get_integer_2 as *const ()));
            self.asm.emit_leave_runtime(Update::NONE);
            self.asm.emit_test_the_non_value(RET);
            self.asm.jcc(CondCode::E, fail);
        }
    }

    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:300-328 (emit_bs_get_any_int),
    // OTP-29.1.1.
    fn emit_bs_get_any_int(
        &mut self,
        fail: Label,
        ctx: ArgRegister,
        live: ArgWord,
        sz: ArgSource,
        unit: u64,
        flags: u64,
    ) {
        if self.emit_bs_get_field_size(sz, unit as i32, fail, ARG5, 0) >= 0 {
            let spec = Update::REDUCTIONS.union(Update::HEAP_ALLOC);
            self.mov_arg_to_reg(ARG3, ctx.into());
            self.asm.mov_imm(ARG4, flags);
            self.mov_arg_to_reg(ARG6, live.into());
            self.asm.emit_enter_runtime(spec);
            self.asm.emit(|e| e.mov_rr(ARG1, C_P));
            self.asm.load_x_reg_array(ARG2);
            self.asm
                .runtime_call(addr(beam_jit_bs_get_integer as *const ()));
            self.asm.emit_leave_runtime(spec);
            self.asm.emit_test_the_non_value(RET);
            self.asm.jcc(CondCode::E, fail);
            // Test for max heap size exceeded.
            let do_schedule = self.ga_get(GlobalLabels::DoSchedule);
            let schedule = self.resolve_fragment(do_schedule);
            self.emit_is_not_cons(schedule, RET, Distance::Long);
        }
    }

    /// `bs_get_integer2 Fail Ctx Live Sz Unit Flags Dst`.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:330-377 (emit_bs_get_integer2),
    // OTP-29.1.1.
    #[allow(clippy::too_many_arguments)]
    pub fn emit_bs_get_integer2(
        &mut self,
        fail: ArgLabel,
        ctx: ArgRegister,
        live: ArgWord,
        sz: ArgSource,
        unit: ArgWord,
        flags: ArgWord,
        dst: ArgRegister,
    ) {
        let unit = unit.get();
        let mut flags = flags.get();
        if flags & BSF_NATIVE != 0 {
            flags &= !BSF_NATIVE;
            flags |= BSF_LITTLE;
        }
        // `Sz.as<ArgSmall>().getUnsigned()`.
        let arg = ArgVal::from(sz);
        let small = arg
            .is_small()
            .then(|| arg.r#as::<ArgSmall>().get_unsigned());
        let size = small.map_or(0, |value| value.wrapping_mul(unit));
        if small.is_some_and(|value| value < 64) && size < 64 {
            // A segment of a fixed size supported by bs_match.
            let commands = [
                atom_arg(atoms::ENSURE_AT_LEAST),
                ArgVal::word(size),
                ArgVal::word(1),
                atom_arg(atoms::INTEGER),
                live.into(),
                ArgVal::word(flags),
                ArgVal::word(size),
                ArgVal::word(1),
                dst.into(),
            ];
            self.emit_i_bs_match(fail, ctx, &commands)
        } else {
            let fail = self.beam_label(fail);
            let max = self.get_clamped_range(arg).1;
            let potential_gc =
                max >= SMALL_BITS as i64 || (max as u64).wrapping_mul(unit) >= SMALL_BITS;
            if potential_gc {
                self.emit_bs_get_any_int(fail, ctx, live, sz, unit, flags);
            } else {
                self.emit_bs_get_small(fail, ctx, live, sz, unit, flags);
            }
            self.mov_arg_from_reg(dst.into(), RET)
        }
    }

    /// `bs_test_tail2 Fail Ctx Offset`, only in unoptimized code and code compiled for
    /// OTP 25 and earlier.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:379-388 (emit_bs_test_tail2),
    // OTP-29.1.1.
    pub fn emit_bs_test_tail2(&mut self, fail: ArgLabel, ctx: ArgRegister, offset: ArgWord) {
        self.emit_i_bs_match(fail, ctx, &[atom_arg(atoms::ENSURE_EXACTLY), offset.into()])
    }

    /// `bs_set_position Ctx Pos`.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:390-401 (emit_bs_set_position),
    // OTP-29.1.1.
    pub fn emit_bs_set_position(&mut self, ctx: ArgRegister, pos: ArgRegister) {
        self.mov_arg_to_reg(ARG1, ctx.into());
        self.mov_arg_to_reg(ARG2, pos.into());
        self.preserve_cache(&[ARG2], &[], |m| {
            m.asm.emit(|e| e.sar_ri(ARG2, TAG_IMMED1_SIZE));
        });
        self.mov_preserve_cache_store(boxed(ARG1, SUB_BITS_START), ARG2);
    }

    /// `i_bs_get_binary_all2 Ctx Fail Live Unit Dst`, only in unoptimized code and code
    /// compiled for OTP 25 and earlier.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:403-422 (emit_i_bs_get_binary_all2),
    // OTP-29.1.1.
    pub fn emit_i_bs_get_binary_all2(
        &mut self,
        ctx: ArgRegister,
        fail: ArgLabel,
        live: ArgWord,
        unit: ArgWord,
        dst: ArgRegister,
    ) {
        let commands = [
            atom_arg(atoms::ENSURE_AT_LEAST),
            ArgVal::word(0),
            unit.into(),
            atom_arg(atoms::GET_TAIL),
            live.into(),
            unit.into(),
            dst.into(),
        ];
        self.emit_i_bs_match(fail, ctx, &commands)
    }

    /// `bs_get_tail Ctx Dst Live`.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:456-469 (emit_bs_get_tail), OTP-29.1.1.
    pub fn emit_bs_get_tail(&mut self, ctx: ArgRegister, dst: ArgRegister, live: ArgWord) {
        let ctx = ctx.into();
        self.mov_arg_to_reg(ARG1, ctx);
        self.emit_gc_test_preserve(BUILD_SUB_BITSTRING_HEAP_NEED, live.get(), ctx, ARG1);
        self.safe_fragment_call_ga(GlobalLabels::BsGetTailShared);
        self.mov_arg_from_reg(dst.into(), RET)
    }

    /// Skips the bits in RET.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:471-481 (emit_bs_skip_bits), OTP-29.1.1.
    fn emit_bs_skip_bits(&mut self, fail: ArgLabel, ctx: ArgRegister) {
        self.mov_arg_to_reg(ARG1, ctx.into());
        self.asm
            .emit(|e| e.add_rm(RET, boxed(ARG1, SUB_BITS_START)));
        self.asm.emit(|e| e.cmp_rm(RET, boxed(ARG1, SUB_BITS_END)));
        let fail = self.beam_label(fail);
        self.asm.jcc(CondCode::A, fail);
        self.asm
            .emit(|e| e.mov_mr(boxed(ARG1, SUB_BITS_START), RET));
    }

    /// `i_bs_skip_bits2 Ctx Bits Fail Unit`.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:483-493 (emit_i_bs_skip_bits2),
    // OTP-29.1.1.
    pub fn emit_i_bs_skip_bits2(
        &mut self,
        ctx: ArgRegister,
        bits: ArgSource,
        fail: ArgLabel,
        unit: ArgWord,
    ) {
        let fail_label = self.beam_label(fail);
        if self.emit_bs_get_field_size(bits, unit.get() as i32, fail_label, RET, 0) >= 0 {
            self.emit_bs_skip_bits(fail, ctx);
        }
    }

    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:495-531 (emit_bs_get_binary),
    // OTP-29.1.1.
    #[allow(clippy::too_many_arguments)]
    fn emit_bs_get_binary(
        &mut self,
        heap_need: ArgWord,
        ctx: ArgRegister,
        fail: ArgLabel,
        live: ArgWord,
        size: ArgSource,
        unit: ArgWord,
        dst: ArgRegister,
    ) {
        let ctx = ctx.into();
        let fail = self.beam_label(fail);
        // Clobbers RET + ARG3.
        if self.emit_bs_get_field_size(size, unit.get() as i32, fail, ARG2, 0) >= 0 {
            self.asm.emit(|e| e.mov_mr(tmp_mem_q(0), ARG2));
            self.mov_arg_to_reg(ARG4, ctx);
            self.emit_gc_test_preserve(heap_need.get(), live.get(), ctx, ARG4);
            self.asm.emit_enter_runtime(Update::HEAP_ONLY_ALLOC);
            self.asm.emit(|e| e.mov_rr(ARG1, C_P));
            self.asm.emit(|e| e.mov_rm(ARG2, tmp_mem_q(0)));
            self.asm
                .emit(|e| e.lea(ARG3, qword_ptr(ARG4, -i32::from(TAG_PRIMARY_BOXED))));
            self.asm
                .runtime_call(addr(erts_bs_get_binary_2 as *const ()));
            self.asm.emit_leave_runtime(Update::HEAP_ONLY_ALLOC);
            self.asm.emit_test_the_non_value(RET);
            self.asm.jcc(CondCode::E, fail);
            self.mov_arg_from_reg(dst.into(), RET);
        }
    }

    /// `i_bs_get_binary2 Ctx Fail Live Size Unit Dst`.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:533-546 (emit_i_bs_get_binary2),
    // OTP-29.1.1.
    pub fn emit_i_bs_get_binary2(
        &mut self,
        ctx: ArgRegister,
        fail: ArgLabel,
        live: ArgWord,
        size: ArgSource,
        unit: ArgWord,
        dst: ArgRegister,
    ) {
        self.emit_bs_get_binary(
            ArgWord::new(BUILD_SUB_BITSTRING_HEAP_NEED),
            ctx,
            fail,
            live,
            size,
            unit,
            dst,
        )
    }

    /// `i_bs_get_bin_and_tail Ctx Fail Live Size Unit Dst1 Dst2`.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:548-566 (emit_i_bs_get_bin_and_tail),
    // OTP-29.1.1.
    #[allow(clippy::too_many_arguments)]
    pub fn emit_i_bs_get_bin_and_tail(
        &mut self,
        ctx: ArgRegister,
        fail: ArgLabel,
        live: ArgWord,
        size: ArgRegister,
        unit: ArgWord,
        dst1: ArgRegister,
        dst2: ArgRegister,
    ) {
        self.emit_bs_get_binary(
            ArgWord::new(2 * BUILD_SUB_BITSTRING_HEAP_NEED),
            ctx,
            fail,
            live,
            size.into(),
            unit,
            dst1,
        );
        self.mov_arg_to_reg(ARG1, ctx.into());
        self.safe_fragment_call_ga(GlobalLabels::BsGetTailShared);
        self.mov_arg_from_reg(dst2.into(), RET)
    }

    /// `i_bs_get_float2 Ctx Fail Live Sz Flags Dst`.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:568-601 (emit_i_bs_get_float2),
    // OTP-29.1.1.
    pub fn emit_i_bs_get_float2(
        &mut self,
        ctx: ArgRegister,
        fail: ArgLabel,
        live: ArgWord,
        sz: ArgSource,
        flags: ArgWord,
        dst: ArgRegister,
    ) {
        let ctx = ctx.into();
        let flags = flags.get();
        let fail = self.beam_label(fail);
        let unit = flags >> 3;
        self.mov_arg_to_reg(ARG4, ctx);
        self.emit_gc_test_preserve(FLOAT_SIZE_OBJECT, live.get(), ctx, ARG4);
        if self.emit_bs_get_field_size(sz, unit as i32, fail, ARG2, 64) >= 0 {
            self.asm.emit_enter_runtime(Update::HEAP_ONLY_ALLOC);
            self.asm.emit(|e| e.mov_rr(ARG1, C_P));
            // ARG2 set above.
            self.asm.mov_imm(ARG3, flags);
            self.asm
                .emit(|e| e.sub_ri(ARG4, i64::from(TAG_PRIMARY_BOXED)));
            self.asm
                .runtime_call(addr(erts_bs_get_float_2 as *const ()));
            self.asm.emit_leave_runtime(Update::HEAP_ONLY_ALLOC);
            self.asm.emit_test_the_non_value(RET);
            self.asm.jcc(CondCode::E, fail);
            self.mov_arg_from_reg(dst.into(), RET);
        }
    }

    /// Matches one UTF-8 code point: the code point as a small in RET, ZF set on failure.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:907-983 (emit_bs_get_utf8), OTP-29.1.1.
    fn emit_bs_get_utf8(&mut self, ctx_arg: ArgRegister, fail: ArgLabel) {
        let ctx = ARG1;
        let bin_position = ARG2;
        let bin_base = ARG3;
        let multi_byte = self.asm.new_label();
        let fallback = self.asm.new_label();
        let check = self.asm.new_label();
        let done = self.asm.new_label();

        self.mov_arg_to_reg(ctx, ctx_arg.into());
        let a = &mut self.asm;
        a.emit(|e| e.sub_ri(ctx, i64::from(TAG_PRIMARY_BOXED)));
        a.emit(|e| e.mov_rm(bin_position, qword_ptr(ctx, SUB_BITS_START)));
        a.emit(|e| e.mov_rm(RET, qword_ptr(ctx, SUB_BITS_END)));
        a.emit(|e| e.mov_rm(bin_base, qword_ptr(ctx, SUB_BITS_BASE_FLAGS)));
        a.emit(|e| e.and_ri(bin_base, !ERL_SUB_BITS_FLAG_MASK));
        a.emit(|e| e.sub_rr(RET, bin_position));
        a.emit(|e| e.cmp_ri(RET, 32));
        a.short_jcc(CondCode::B, fallback);

        a.emit(|e| e.test_ri(bin_position, 7));
        a.short_jcc(CondCode::NE, fallback);

        // Byte-aligned with at least 32 bits left.
        a.emit(|e| e.mov_rr(RET, bin_position));
        a.emit(|e| e.shr_ri(RET, 3));

        // The most significant bits come first: read the next four bytes big-endian.
        let next_four = Mem::base_index(bin_base, RET, 0, 0, 4);
        if BeamAssembler::has_cpu_feature(CpuFeature::Movbe) {
            a.emit(|e| e.movbe_rm(RETD, next_four));
        } else {
            a.emit(|e| e.mov_rm(RETD, next_four));
            a.emit(|e| e.bswap(RETD));
        }
        a.emit(|e| e.test_rr(RETD, RETD));
        a.short_jcc(CondCode::S, multi_byte);

        // Plain ASCII (code point < 128).
        a.emit(|e| e.add_mi(qword_ptr(ctx, SUB_BITS_START), 8));
        a.emit(|e| e.shr_ri(RETD, 24 - TAG_IMMED1_SIZE));
        a.emit(|e| e.or_ri(RETD, TAG_IMMED1_SMALL));
        a.short_jmp(done);

        a.bind(multi_byte);
        let bmi2 = BeamAssembler::has_cpu_feature(CpuFeature::Bmi2);
        if bmi2 {
            // This CPU supports the PEXT and SHRX instructions.
            self.safe_fragment_call_ga(GlobalLabels::BsGetUtf8Shared);
            self.asm.short_jmp(check);
        }

        // Unaligned binaries and binaries with less than 32 bits left.
        self.asm.bind(fallback);
        if bmi2 {
            self.safe_fragment_call_ga(GlobalLabels::BsGetUtf8ShortShared);
        } else {
            let a = &mut self.asm;
            a.emit_enter_runtime(Update::NONE);
            a.runtime_call(addr(erts_bs_get_utf8 as *const ()));
            a.emit_leave_runtime(Update::NONE);
            a.emit_test_the_non_value(RET);
        }

        self.asm.bind(check);
        let fail = self.beam_label(fail);
        self.asm.jcc(CondCode::E, fail);
        self.asm.bind(done);
    }

    /// `i_bs_get_utf8 Ctx Fail Dst`.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:985-990 (emit_i_bs_get_utf8),
    // OTP-29.1.1.
    pub fn emit_i_bs_get_utf8(&mut self, ctx: ArgRegister, fail: ArgLabel, dst: ArgRegister) {
        self.emit_bs_get_utf8(ctx, fail);
        self.mov_arg_from_reg(dst.into(), RET)
    }

    /// `i_bs_skip_utf8 Ctx Fail`.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:992-995 (emit_i_bs_skip_utf8),
    // OTP-29.1.1.
    pub fn emit_i_bs_skip_utf8(&mut self, ctx: ArgRegister, fail: ArgLabel) {
        self.emit_bs_get_utf8(ctx, fail)
    }

    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:997-1012 (emit_bs_get_utf16),
    // OTP-29.1.1.
    fn emit_bs_get_utf16(&mut self, ctx: ArgRegister, fail: ArgLabel, flags: ArgWord) {
        self.mov_arg_to_reg(ARG1, ctx.into());
        let a = &mut self.asm;
        a.emit_enter_runtime(Update::NONE);
        a.emit(|e| e.sub_ri(ARG1, i64::from(TAG_PRIMARY_BOXED)));
        a.mov_imm(ARG2, flags.get());
        a.runtime_call(addr(erts_bs_get_utf16 as *const ()));
        a.emit_leave_runtime(Update::NONE);
        a.emit_test_the_non_value(RET);
        let fail = self.beam_label(fail);
        self.asm.jcc(CondCode::E, fail);
    }

    /// `i_bs_get_utf16 Ctx Fail Flags Dst`.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:1014-1020 (emit_i_bs_get_utf16),
    // OTP-29.1.1.
    pub fn emit_i_bs_get_utf16(
        &mut self,
        ctx: ArgRegister,
        fail: ArgLabel,
        flags: ArgWord,
        dst: ArgRegister,
    ) {
        self.emit_bs_get_utf16(ctx, fail, flags);
        self.mov_arg_from_reg(dst.into(), RET)
    }

    /// `i_bs_skip_utf16 Ctx Fail Flags`.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:1022-1026 (emit_i_bs_skip_utf16),
    // OTP-29.1.1.
    pub fn emit_i_bs_skip_utf16(&mut self, ctx: ArgRegister, fail: ArgLabel, flags: ArgWord) {
        self.emit_bs_get_utf16(ctx, fail, flags)
    }

    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:1028-1044 (emit_validate_unicode),
    // OTP-29.1.1.
    fn emit_validate_unicode(&mut self, next: Label, fail: Label, value: Gp) {
        let a = &mut self.asm;
        a.emit(|e| e.mov_rr(ARG3D, value.r32()));
        a.emit(|e| e.and_ri(ARG3D.r8(), TAG_IMMED1_MASK));
        a.emit(|e| e.cmp_ri(ARG3D.r8(), TAG_IMMED1_SMALL));
        a.jcc(CondCode::NE, fail);

        a.emit(|e| e.cmp_ri(value, make_small(0xD800)));
        a.jcc(CondCode::B, next);
        a.emit(|e| e.cmp_ri(value, make_small(0xDFFF)));
        a.jcc(CondCode::BE, fail);
        a.emit(|e| e.cmp_ri(value, make_small(0x10FFFF)));
        a.jcc(CondCode::A, fail);

        a.jmp(next)
    }

    /// `i_bs_validate_unicode_retract Fail Src Ms`.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:1046-1067
    // (emit_i_bs_validate_unicode_retract), OTP-29.1.1.
    pub fn emit_i_bs_validate_unicode_retract(
        &mut self,
        fail: ArgLabel,
        src: ArgSource,
        ms: ArgRegister,
    ) {
        let fail_label = self.asm.new_label();
        let next = self.asm.new_label();
        self.mov_arg_to_reg(ARG1, src.into());
        self.emit_validate_unicode(next, fail_label, ARG1);

        self.asm.bind(fail_label);
        self.mov_arg_to_reg(ARG1, ms.into());
        self.asm.emit(|e| e.sub_mi(boxed(ARG1, SUB_BITS_START), 32));
        debug_assert!(
            !(fail.get() == 0),
            "i_bs_validate_unicode_retract without a fail label"
        );
        let fail = self.beam_label(fail);
        self.asm.jmp(fail);

        self.asm.bind(next);
    }

    /// `bs_init_writable`: x0 becomes a writable binary of x0 bytes.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:1069-1078 (emit_bs_init_writable),
    // OTP-29.1.1.
    pub fn emit_bs_init_writable(&mut self) {
        let spec = Update::REDUCTIONS.union(Update::HEAP_ALLOC);
        let a = &mut self.asm;
        a.emit_enter_runtime(spec);
        a.emit(|e| e.mov_rr(ARG1, C_P));
        a.emit(|e| e.mov_rm(ARG2, get_x_ref_at(0, 8)));
        a.runtime_call(addr(erts_bs_init_writable as *const ()));
        a.emit(|e| e.mov_mr(get_x_ref_at(0, 8), RET));
        a.emit_leave_runtime(spec)
    }

    /// Reads `bits` (at most 64) from `bin_base` at the bit offset in `bin_offset` (RCX) into
    /// the most significant bits of `bitdata`.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:2673-2799 (emit_read_bits), OTP-29.1.1.
    pub(super) fn emit_read_bits(&mut self, bits: u64, bin_base: Gp, bin_offset: Gp, bitdata: Gp) {
        let movbe = BeamAssembler::has_cpu_feature(CpuFeature::Movbe);
        let a = &mut self.asm;
        let read_done = a.new_label();
        let num_partial = bits % 8;
        let num_bytes_to_read = Disp::try_from(bits.div_ceil(8))
            .expect("bit data fits one register")
            .get();
        assert_eq!(bin_offset, enc::RCX);

        a.emit(|e| e.mov_rr(RET, bin_offset));
        a.emit(|e| e.shr_ri(RET, 3));
        if num_bytes_to_read != 1 {
            a.emit(|e| e.add_rr(bin_base, RET));
        }
        a.emit(|e| e.and_ri(bin_offset.r32(), 7));

        // Reading 8 or 9 bytes.
        if num_bytes_to_read == 8 {
            let src = qword_ptr(bin_base, num_bytes_to_read - 8);
            if movbe {
                a.emit(|e| e.movbe_rm(bitdata, src));
            } else {
                a.emit(|e| e.mov_rm(bitdata, src));
                a.emit(|e| e.bswap(bitdata));
            }
            a.emit(|e| e.shl_rr(bitdata, enc::CL));

            a.emit(|e| e.test_ri(enc::CL, 7));
            if num_partial == 0 {
                // Byte-sized segment: an unaligned offset always needs an extra byte.
                a.jcc(CondCode::E, read_done);
            } else if num_partial > 1 {
                // Test whether an additional byte is needed.
                a.emit(|e| e.cmp_ri(bin_offset.r32(), 8 - num_partial as i64));
                a.jcc(CondCode::LE, read_done);
            }

            if num_partial != 1 {
                // Read an extra byte.
                a.emit(|e| e.movzx_rm(RETD, byte_ptr(bin_base, 8)));
                a.emit(|e| e.shl_rr(RETD, enc::CL));
                a.emit(|e| e.shr_ri(RETD, 8));
                a.emit(|e| e.or_rr(bitdata, RET));
            }

            return {
                a.bind(read_done);
            };
        }

        // Reading up to 7 bytes.
        let handle_partial = a.new_label();
        let swap = a.new_label();
        let shift = a.new_label();

        if num_partial == 0 {
            // Byte-sized segment: an unaligned offset always needs an extra byte.
            a.jcc(CondCode::NE, handle_partial);
        } else if num_partial > 1 {
            a.emit(|e| e.cmp_ri(bin_offset.r32(), 8 - num_partial as i64));
            a.jcc(CondCode::G, handle_partial);
        }

        // No extra byte needed.
        if num_bytes_to_read == 1 {
            a.emit(|e| e.movzx_rm(bitdata.r32(), Mem::base_index(bin_base, RET, 0, 0, 1)));
            if num_partial == 0 {
                a.emit(|e| e.bswap(bitdata));
                a.short_jmp(read_done);
            } else if num_partial > 1 {
                a.short_jmp(swap);
            }
        } else if num_bytes_to_read <= 4 {
            let src = dword_ptr(bin_base, num_bytes_to_read - 4);
            if movbe {
                a.emit(|e| e.movbe_rm(bitdata.r32(), src));
            } else {
                a.emit(|e| e.mov_rm(bitdata.r32(), src));
                a.emit(|e| e.bswap(bitdata.r32()));
            }
            a.emit(|e| e.add_ri(bin_offset.r32(), i64::from(64 - 8 * num_bytes_to_read)));
            a.short_jmp(shift);
        } else {
            let src = qword_ptr(bin_base, num_bytes_to_read - 8);
            if movbe {
                a.emit(|e| e.movbe_rm(bitdata, src));
            } else {
                a.emit(|e| e.mov_rm(bitdata, src));
                a.emit(|e| e.bswap(bitdata));
            }
            assert!(num_bytes_to_read < 8);
            a.emit(|e| e.add_ri(bin_offset.r32(), i64::from(64 - 8 * num_bytes_to_read)));
            a.short_jmp(shift);
        }

        // An extra byte is needed, and a shift.
        a.bind(handle_partial);
        if num_partial != 1 {
            if num_bytes_to_read == 1 {
                a.emit(|e| e.mov_rm(bitdata.r16(), Mem::base_index(bin_base, RET, 0, 0, 2)));
            } else {
                assert!(num_bytes_to_read < 8);
                a.emit(|e| e.mov_rm(bitdata, qword_ptr(bin_base, num_bytes_to_read - 7)));
                a.emit(|e| e.shr_ri(bitdata, i64::from(64 - 8 * (num_bytes_to_read + 1))));
            }
        }

        a.bind(swap);
        a.emit(|e| e.bswap(bitdata));

        // Shift the read data into the most significant bits of the word.
        a.bind(shift);
        a.emit(|e| e.shl_rr(bitdata, enc::CL));

        a.bind(read_done);
    }

    /// Reads an integer of a common size (8, 16 or 32 bits) and stores it as a small: the
    /// case of a single integer extracted from a binary. Clobbers `bin_base`, `bin_offset`,
    /// `tmp` and RET.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:2801-2958 (emit_read_integer),
    // OTP-29.1.1.
    fn emit_read_integer(
        &mut self,
        bin_base: Gp,
        bin_offset: Gp,
        tmp: Gp,
        flags: u64,
        bits: u64,
        dst: ArgVal,
    ) {
        self.emit_read_integer_ret(bin_base, bin_offset, tmp, flags, bits);
        self.mov_arg_from_reg(dst, RET)
    }

    /// [`Self::emit_read_integer`] leaving the tagged small in RET (the region emitters store
    /// it themselves).
    pub(super) fn emit_read_integer_ret(
        &mut self,
        bin_base: Gp,
        bin_offset: Gp,
        tmp: Gp,
        flags: u64,
        bits: u64,
    ) {
        let movbe = BeamAssembler::has_cpu_feature(CpuFeature::Movbe);
        let signed = flags & BSF_SIGNED != 0;
        let little = flags & BSF_LITTLE != 0;
        let a = &mut self.asm;
        let handle_unaligned = a.new_label();
        let store = a.new_label();

        a.emit(|e| e.mov_rr(tmp, bin_offset));
        a.emit(|e| e.shr_ri(tmp, 3));
        a.emit(|e| e.and_ri(bin_offset.r32(), 7));
        assert_eq!(bin_offset, enc::RCX);

        match bits {
            8 => {
                let address = Mem::base_index(bin_base, tmp, 0, 0, 1);
                if !signed {
                    a.emit(|e| e.movzx_rm(RETD, address));
                } else {
                    a.emit(|e| e.movsx_rm(RET, address));
                }
                a.short_jcc(CondCode::E, store);

                a.bind(handle_unaligned);
                let address = Mem::base_index(bin_base, tmp, 0, 0, 2);
                if movbe {
                    a.emit(|e| e.movbe_rm(RET.r16(), address));
                } else {
                    a.emit(|e| e.mov_rm(RET.r16(), address));
                    a.emit(|e| e.xchg_rr(enc::AL, enc::AH));
                }
                a.emit(|e| e.shl_rr(RETD, enc::CL));
                a.emit(|e| e.mov_rr(enc::AL, enc::AH));
                if !signed {
                    a.emit(|e| e.movzx_rr(RETD, RETB));
                } else {
                    a.emit(|e| e.movsx_rr(RET, RETB));
                }
            }
            16 => {
                let address = Mem::base_index(bin_base, tmp, 0, 0, 2);
                if little {
                    if !signed {
                        a.emit(|e| e.movzx_rm(RETD, address));
                    } else {
                        a.emit(|e| e.movsx_rm(RET, address));
                    }
                } else {
                    // Big-endian segment.
                    if movbe {
                        a.emit(|e| e.movbe_rm(RET.r16(), address));
                    } else {
                        a.emit(|e| e.mov_rm(RET.r16(), address));
                        a.emit(|e| e.xchg_rr(enc::AL, enc::AH));
                    }
                    if signed {
                        a.emit(|e| e.movsx_rr(RET, RET.r16()));
                    } else {
                        a.emit(|e| e.movzx_rr(RET, RET.r16()));
                    }
                }
                a.short_jcc(CondCode::E, store);

                a.bind(handle_unaligned);
                a.emit(|e| e.add_rr(bin_base, tmp));
                let address = dword_ptr(bin_base, -1);
                if movbe {
                    a.emit(|e| e.movbe_rm(RETD, address));
                } else {
                    a.emit(|e| e.mov_rm(RETD, address));
                    a.emit(|e| e.bswap(RETD));
                }
                a.emit(|e| e.shl_rr(RETD, enc::CL));
                a.emit(|e| e.shr_ri(RETD, 8));
                if little {
                    a.emit(|e| e.xchg_rr(enc::AL, enc::AH));
                }
                if !signed {
                    a.emit(|e| e.movzx_rr(RETD, RET.r16()));
                } else {
                    a.emit(|e| e.movsx_rr(RET, RET.r16()));
                }
            }
            32 => {
                let address = Mem::base_index(bin_base, tmp, 0, 0, 4);
                if little {
                    // Little-endian segment.
                    if !signed {
                        a.emit(|e| e.mov_rm(RETD, address));
                    } else {
                        a.emit(|e| e.movsxd_rm(RET, address));
                    }
                } else {
                    // Big-endian segment.
                    if movbe {
                        a.emit(|e| e.movbe_rm(RETD, address));
                    } else {
                        a.emit(|e| e.mov_rm(RETD, address));
                        a.emit(|e| e.bswap(RETD));
                    }
                    if signed {
                        a.emit(|e| e.movsxd_rr(RET, RETD));
                    }
                }
                a.short_jcc(CondCode::E, store);

                a.bind(handle_unaligned);
                a.emit(|e| e.add_rr(bin_base, tmp));
                let address = qword_ptr(bin_base, -3);
                if movbe {
                    a.emit(|e| e.movbe_rm(RET, address));
                } else {
                    a.emit(|e| e.mov_rm(RET, address));
                    a.emit(|e| e.bswap(RET));
                }
                a.emit(|e| e.shl_rr(RET, enc::CL));
                a.emit(|e| e.shr_ri(RET, 8));
                if little {
                    a.emit(|e| e.bswap(RETD));
                }
                if !signed {
                    a.emit(|e| e.mov_rr(RETD, RETD));
                } else {
                    a.emit(|e| e.movsxd_rr(RET, RETD));
                }
            }
            _ => unreachable!("read integer of an uncommon size"),
        }

        a.bind(store);
        a.emit(|e| e.shl_ri(RET, TAG_IMMED1_SIZE));
        a.emit(|e| e.or_ri(RET, TAG_IMMED1_SMALL));
    }

    /// Extracts the integer in the most significant `bits` of `bitdata` into `dst`, as a
    /// small or a one-word bignum on the heap.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:2960-3086 (emit_extract_integer),
    // OTP-29.1.1.
    fn emit_extract_integer(
        &mut self,
        bitdata: Gp,
        tmp: Gp,
        flags: u64,
        bits: u64,
        dst: ArgRegister,
    ) {
        let dst = dst.into();
        if bits == 0 {
            // Needed for correctness when matching a zero-size signed segment.
            return self.mov_arg_word(dst, make_small(0) as u64, ARG1);
        }
        self.emit_extract_integer_ret(bitdata, tmp, flags, bits);
        self.mov_arg_from_reg(dst, RET)
    }

    /// [`Self::emit_extract_integer`] of a segment of 1 to 64 bits, leaving the term in RET.
    pub(super) fn emit_extract_integer_ret(&mut self, bitdata: Gp, tmp: Gp, flags: u64, bits: u64) {
        let mut flags = flags;
        let a = &mut self.asm;
        let big = a.new_label();
        let done = a.new_label();
        let num_partial = bits % 8;
        let num_complete = 8 * (bits / 8);

        if bits <= 8 {
            // Endianness does not matter for values that fit in a byte.
            flags &= !BSF_LITTLE;
        }
        let signed = flags & BSF_SIGNED != 0;

        if flags & BSF_LITTLE == 0 {
            // Big-endian segment.
            a.emit(|e| e.mov_rr(RET, bitdata));
        } else if num_partial == 0 {
            // Reverse the endianness of this little-endian segment.
            a.emit(|e| e.mov_rr(RET, bitdata));
            a.emit(|e| e.bswap(RET));
            if bits < 64 {
                a.emit(|e| e.shl_ri(RET, (64 - num_complete) as i64));
            }
        } else {
            let shifted_mask = ((1i64 << num_partial) - 1) << (8 - num_partial);
            a.emit(|e| e.mov_rr(tmp, bitdata));
            a.emit(|e| e.shr_ri(tmp, (64 - num_complete) as i64));
            a.emit(|e| e.bswap(tmp));
            a.emit(|e| e.shr_ri(tmp, num_partial as i64));

            a.emit(|e| e.mov_rr(RET, bitdata));
            a.emit(|e| e.rol_ri(RET, (num_complete + 8) as i64));
            a.emit(|e| e.and_ri(RETD, shifted_mask));
            a.emit(|e| e.ror_ri(RET, 8));
            a.emit(|e| e.or_rr(RET, tmp));
        }

        // The extracted data is in RET.
        if bits >= SMALL_BITS {
            // The value might not fit in a small.
            let small = a.new_label();
            if bits < 64 {
                if !signed {
                    a.emit(|e| e.shr_ri(RET, (64 - bits) as i64));
                } else {
                    a.emit(|e| e.sar_ri(RET, (64 - bits) as i64));
                }
            }
            a.emit(|e| e.mov_rr(tmp, RET));
            a.emit(|e| e.shr_ri(tmp, (SMALL_BITS - 1) as i64));
            if !signed {
                a.jcc(CondCode::NE, big);
            } else {
                a.jcc(CondCode::E, small);
                a.emit(|e| e.cmp_ri(tmp.r32(), (TAG_IMMED1_MASK << 1) | 1));
                a.jcc(CondCode::NE, big);
            }

            a.bind(small);
            a.emit(|e| e.shl_ri(RET, TAG_IMMED1_SIZE));
            a.emit(|e| e.or_ri(RET, TAG_IMMED1_SMALL));
            a.short_jmp(done);
        } else {
            // This segment always fits in a small.
            let count = (64 - bits) as i64 - TAG_IMMED1_SIZE;
            if !signed {
                a.emit(|e| e.shr_ri(RET, count));
            } else {
                a.emit(|e| e.sar_ri(RET, count));
            }
            const { assert!(TAG_IMMED1_SMALL == (1 << TAG_IMMED1_SIZE) - 1) };
            a.emit(|e| e.or_ri(RET, TAG_IMMED1_SMALL));
        }

        a.bind(big);
        if bits >= SMALL_BITS {
            let pos_big_header = make_header(1, POS_BIG_SUBTAG as u64) as i64;
            let neg_big_header = make_header(1, NEG_BIG_SUBTAG as u64) as i64;
            if !signed {
                a.emit(|e| e.mov_mi(qword_ptr(HTOP, 0), pos_big_header));
                a.emit(|e| e.mov_mr(qword_ptr(HTOP, 8), RET));
            } else {
                let negative = a.new_label();
                let sign_done = a.new_label();
                a.emit(|e| e.test_rr(RET, RET));
                a.short_jcc(CondCode::L, negative);

                a.emit(|e| e.mov_mi(qword_ptr(HTOP, 0), pos_big_header));
                a.short_jmp(sign_done);

                a.bind(negative);
                a.emit(|e| e.mov_mi(qword_ptr(HTOP, 0), neg_big_header));
                a.emit(|e| e.neg_r(RET));

                a.bind(sign_done);
                a.emit(|e| e.mov_mr(qword_ptr(HTOP, 8), RET));
            }
            a.emit(|e| e.lea(RET, qword_ptr(HTOP, i32::from(TAG_PRIMARY_BOXED))));
            a.emit(|e| e.add_ri(HTOP, 16));
        }

        a.bind(done);
    }

    /// Builds a heap bitstring of the most significant `bits` of `bitdata`. Clobbers RET.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:3088-3106 (emit_extract_bitstring),
    // OTP-29.1.1.
    fn emit_extract_bitstring(&mut self, bitdata: Gp, bits: u64, dst: ArgRegister) {
        self.asm
            .emit(|e| e.lea(RET, qword_ptr(HTOP, i32::from(TAG_PRIMARY_BOXED))));
        self.mov_arg_from_reg(dst.into(), RET);

        let a = &mut self.asm;
        let header = header_heap_bits(bits);
        a.emit(|e| e.mov_mi(qword_ptr(HTOP, 0), header));
        a.emit(|e| e.mov_mi(qword_ptr(HTOP, 8), bits as i64));
        if bits > 0 {
            a.emit(|e| e.mov_rr(RET, bitdata));
            a.emit(|e| e.bswap(RET));
            a.emit(|e| e.mov_mr(qword_ptr(HTOP, 16), RET));
            {
                a.emit(|e| e.add_ri(HTOP, 24));
            }
        } else {
            a.emit(|e| e.add_ri(HTOP, 16));
        }
    }

    /// `i_bs_match Fail Ctx {commands}`.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:3108-3112 (emit_i_bs_match), OTP-29.1.1.
    pub fn emit_i_bs_match(&mut self, fail: ArgLabel, ctx: ArgRegister, list: &[ArgVal]) {
        self.emit_i_bs_match_test_heap(fail, ctx, ArgWord::new(0), ArgWord::new(0), list)
    }

    /// `i_bs_match_test_heap Fail Ctx Need Live {commands}`: the segments of a binary match,
    /// planned by `beam_jit_bsm_init` and `beam_jit_opt_bsm_segments`.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:3114-3446 (emit_i_bs_match_test_heap),
    // OTP-29.1.1.
    pub fn emit_i_bs_match_test_heap(
        &mut self,
        fail: ArgLabel,
        ctx_arg: ArgRegister,
        need: ArgWord,
        live: ArgWord,
        list: &[ArgVal],
    ) {
        let ctx_arg = ctx_arg.into();
        let need = need.get();
        let live = u32::try_from(live.get()).expect("live register count fits u32");
        let segments = beam_jit_bsm_init(list, |index| self.beamfile_get_literal(index));
        let segments = opt_bsm_segments(&segments, need, live);

        // bin_position must be RCX: only CL can be a variable shift count without BMI2's SHLX.
        let bin_position = ARG4;
        let bitdata = ARG3;
        let bin_base = ARG1;
        let ctx = ARG2;
        assert_eq!(bin_position, enc::RCX);
        let tmp = ARG5;

        let mut is_ctx_valid = false;
        let mut is_position_valid = false;
        let count = segments.len();

        for i in 0..count {
            let seg = segments[i];
            // Whether the next sub instruction clobbers registers or this is the last one.
            let next_instr_clobbers =
                i == count - 1 || (i < count - 1 && segments[i + 1].action == Action::TestHeap);

            match seg.action {
                Action::EnsureAtLeast => {
                    let size = seg.size;
                    let unit = seg.unit;
                    let fail_label = self.beam_label(fail);
                    self.mov_arg_to_reg(ctx, ctx_arg);
                    if unit == 1 {
                        self.asm
                            .emit(|e| e.mov_rm(bin_position, boxed(ctx, SUB_BITS_START)));
                        self.asm
                            .emit(|e| e.lea(RET, qword_ptr(bin_position, size as i32)));
                        self.asm.emit(|e| e.cmp_rm(RET, boxed(ctx, SUB_BITS_END)));
                        self.asm.jcc(CondCode::A, fail_label);
                    } else if size == 0 && next_instr_clobbers {
                        self.asm.emit(|e| e.mov_rm(RET, boxed(ctx, SUB_BITS_END)));
                        self.asm.emit(|e| e.sub_rm(RET, boxed(ctx, SUB_BITS_START)));
                    } else {
                        self.asm.emit(|e| e.mov_rm(RET, boxed(ctx, SUB_BITS_END)));
                        self.asm
                            .emit(|e| e.mov_rm(bin_position, boxed(ctx, SUB_BITS_START)));
                        self.asm.emit(|e| e.sub_rr(RET, bin_position));
                        self.cmp(RET, size as i64, tmp);
                        self.asm.jcc(CondCode::L, fail_label);
                    }

                    is_ctx_valid = true;
                    is_position_valid = true;

                    if unit != 1 {
                        if !size.is_multiple_of(unit) {
                            self.sub(RET, size as i64, tmp);
                        }
                        if unit & (unit - 1) != 0 {
                            // Clobbers ARG3.
                            self.asm.emit(|e| e.cqo());
                            self.asm.mov_imm(tmp, unit);
                            self.asm.emit(|e| e.div_r(tmp));
                            self.asm.emit(|e| e.test_rr(enc::RDX, enc::RDX));
                            is_ctx_valid = false;
                            is_position_valid = false;
                        } else {
                            self.asm.emit(|e| e.test_ri(RETB, (unit - 1) as i64));
                        }
                        self.asm.jcc(CondCode::NE, fail_label);
                    }
                }
                Action::EnsureExactly => {
                    let size = seg.size;
                    self.mov_arg_to_reg(ctx, ctx_arg);
                    self.asm.emit(|e| e.mov_rm(RET, boxed(ctx, SUB_BITS_END)));
                    if next_instr_clobbers {
                        self.asm.emit(|e| e.sub_rm(RET, boxed(ctx, SUB_BITS_START)));
                        is_ctx_valid = false;
                        is_position_valid = false;
                    } else {
                        self.asm
                            .emit(|e| e.mov_rm(bin_position, boxed(ctx, SUB_BITS_START)));
                        self.asm.emit(|e| e.sub_rr(RET, bin_position));
                        is_ctx_valid = true;
                        is_position_valid = true;
                    }
                    if size != 0 {
                        self.cmp(RET, size as i64, tmp);
                    }
                    let fail_label = self.beam_label(fail);
                    self.asm.jcc(CondCode::NE, fail_label);
                }
                Action::Eq => {
                    let bits = seg.size;
                    let extract_reg = if next_instr_clobbers {
                        bitdata
                    } else {
                        self.asm.emit(|e| e.mov_rr(RET, bitdata));
                        RET
                    };
                    if bits != 0 && bits != 64 {
                        self.asm.emit(|e| e.shr_ri(extract_reg, (64 - bits) as i64));
                    }
                    if seg.size <= 32 {
                        self.cmp(extract_reg.r32(), seg.unit as i64, tmp);
                    } else {
                        self.cmp(extract_reg, seg.unit as i64, tmp);
                    }
                    let fail_label = self.beam_label(fail);
                    self.asm.jcc(CondCode::NE, fail_label);
                    if !next_instr_clobbers && bits != 0 && bits != 64 {
                        self.asm.emit(|e| e.shl_ri(bitdata, bits as i64));
                    }
                    // bin_position is clobbered.
                    is_position_valid = false;
                }
                Action::TestHeap => {
                    let live = seg.live.expect("test_heap segment without live");
                    self.emit_gc_test(0, seg.size, u64::from(live));
                    is_ctx_valid = false;
                    is_position_valid = false;
                }
                Action::Read => {
                    if seg.size != 0 {
                        if !is_ctx_valid {
                            self.mov_arg_to_reg(ctx, ctx_arg);
                            is_ctx_valid = true;
                        }
                        // erts marks the position valid here; this action invalidates it.
                        if !is_position_valid {
                            self.asm
                                .emit(|e| e.mov_rm(bin_position, boxed(ctx, SUB_BITS_START)));
                        }
                        self.asm
                            .emit(|e| e.mov_rm(bin_base, boxed(ctx, SUB_BITS_BASE_FLAGS)));
                        self.asm
                            .emit(|e| e.and_ri(bin_base, !ERL_SUB_BITS_FLAG_MASK));
                        self.asm
                            .emit(|e| e.add_mi(boxed(ctx, SUB_BITS_START), seg.size as i64));
                        self.emit_read_bits(seg.size, bin_base, bin_position, bitdata);
                    }
                    is_position_valid = false;
                }
                Action::ExtractBitstring => {
                    let bits = seg.size;
                    let dst = seg.dst.expect("segment without dst");
                    self.emit_extract_bitstring(bitdata, bits, dst.r#as());
                    if !next_instr_clobbers && bits != 0 && bits != 64 {
                        self.asm.emit(|e| e.shl_ri(bitdata, bits as i64));
                    }
                }
                Action::ExtractInteger => {
                    let bits = seg.size;
                    let flags = seg.flags;
                    let dst = seg.dst.expect("segment without dst");
                    if next_instr_clobbers && flags == 0 && bits < SMALL_BITS {
                        self.asm
                            .emit(|e| e.shr_ri(bitdata, (64 - bits) as i64 - TAG_IMMED1_SIZE));
                        self.asm.emit(|e| e.or_ri(bitdata, TAG_IMMED1_SMALL));
                        self.mov_arg_from_reg(dst, bitdata);
                    } else {
                        self.emit_extract_integer(bitdata, tmp, flags, bits, dst.r#as());
                        if !next_instr_clobbers && bits != 0 && bits != 64 {
                            self.asm.emit(|e| e.shl_ri(bitdata, bits as i64));
                        }
                    }
                    // bin_position is clobbered.
                    is_position_valid = false;
                }
                Action::ReadInteger => {
                    let dst = seg.dst.expect("segment without dst");
                    if !is_ctx_valid {
                        self.mov_arg_to_reg(ctx, ctx_arg);
                        is_ctx_valid = true;
                    }
                    // erts marks the position valid here; this action invalidates it.
                    if !is_position_valid {
                        self.asm
                            .emit(|e| e.mov_rm(bin_position, boxed(ctx, SUB_BITS_START)));
                    }
                    self.asm
                        .emit(|e| e.mov_rm(bin_base, boxed(ctx, SUB_BITS_BASE_FLAGS)));
                    self.asm
                        .emit(|e| e.and_ri(bin_base, !ERL_SUB_BITS_FLAG_MASK));
                    self.asm
                        .emit(|e| e.add_mi(boxed(ctx, SUB_BITS_START), seg.size as i64));
                    self.emit_read_integer(bin_base, bin_position, tmp, seg.flags, seg.size, dst);
                    is_position_valid = false;
                }
                Action::GetInteger => {
                    // Integer segments of more than 64 bits.
                    let dst = seg.dst.expect("segment without dst");
                    if !is_ctx_valid {
                        self.mov_arg_to_reg(ARG4, ctx_arg);
                    } else if ctx != ARG4 {
                        self.asm.emit(|e| e.mov_rr(ARG4, ctx));
                    }
                    let spec = Update::REDUCTIONS.union(Update::HEAP_ONLY_ALLOC);
                    let a = &mut self.asm;
                    a.emit_enter_runtime(spec);
                    a.emit(|e| e.mov_rr(ARG1, C_P));
                    a.emit(|e| e.mov_ri(ARG2, seg.size as i64));
                    a.emit(|e| e.mov_ri(ARG3, seg.flags as i64));
                    a.emit(|e| e.sub_ri(ARG4, i64::from(TAG_PRIMARY_BOXED)));
                    a.runtime_call(addr(erts_bs_get_integer_2 as *const ()));
                    a.emit_leave_runtime(spec);
                    self.mov_arg_from_reg(dst, RET);
                    is_ctx_valid = false;
                    is_position_valid = false;
                }
                Action::GetBitstring => {
                    assert!(seg.size > 64);
                    let dst = seg.dst.expect("segment without dst");
                    if is_ctx_valid {
                        self.asm.emit(|e| e.mov_rr(RET, ctx));
                    } else {
                        self.mov_arg_to_reg(RET, ctx_arg);
                    }
                    let a = &mut self.asm;
                    a.emit_enter_runtime(Update::HEAP_ONLY_ALLOC);
                    a.emit(|e| e.mov_rm(ARG5, boxed(RET, SUB_BITS_START)));
                    a.emit(|e| e.lea(ARG1, qword_ptr(C_P, process::HTOP)));
                    if seg.size > ERL_ONHEAP_BITS_LIMIT {
                        a.emit(|e| e.mov_rm(ARG2, boxed(RET, SUB_BITS_ORIG)));
                        a.emit(|e| e.mov_rr(ARG3, ARG2));
                        a.emit(|e| e.and_ri(ARG2, TAG_PTR_MASK));
                        a.emit(|e| e.and_ri(ARG3, !TAG_PTR_MASK));
                    }
                    a.emit(|e| e.mov_rm(ARG4, boxed(RET, SUB_BITS_BASE_FLAGS)));
                    a.emit(|e| e.and_ri(ARG4, !ERL_SUB_BITS_FLAG_MASK));
                    a.mov_imm(ARG6, seg.size);
                    a.emit(|e| e.add_mr(boxed(RET, SUB_BITS_START), ARG6));
                    a.runtime_call(addr(erts_build_sub_bitstring as *const ()));
                    a.emit_leave_runtime(Update::HEAP_ONLY_ALLOC);
                    self.mov_arg_from_reg(dst, RET);
                    is_ctx_valid = false;
                    is_position_valid = false;
                }
                Action::GetTail => {
                    let dst = seg.dst.expect("segment without dst");
                    if is_ctx_valid {
                        self.asm.emit(|e| e.mov_rr(ARG1, ctx));
                    } else {
                        self.mov_arg_to_reg(ARG1, ctx_arg);
                    }
                    self.safe_fragment_call_ga(GlobalLabels::BsGetTailShared);
                    self.mov_arg_from_reg(dst, RET);
                    is_ctx_valid = false;
                    is_position_valid = false;
                }
                Action::Skip => {
                    if !is_ctx_valid {
                        self.mov_arg_to_reg(ctx, ctx_arg);
                        is_ctx_valid = true;
                    }
                    // The compiler limits the size of any segment of a bs_match to 24 bits.
                    assert_eq!(seg.size >> 24, 0);
                    self.asm
                        .emit(|e| e.add_mi(boxed(ctx, SUB_BITS_START), seg.size as i64));
                    is_position_valid = false;
                }
                Action::Drop => {
                    let bits = seg.size;
                    if bits != 0 && bits != 64 {
                        self.asm.emit(|e| e.shl_ri(bitdata, bits as i64));
                    }
                }
            }
        }
    }
}

impl BeamModuleAssembler {
    /// Emits `i_bs_create_bin`, including its size checks, allocation, and segment stores.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:1639-2672
    // (emit_i_bs_create_bin), OTP-29.1.1.
    pub fn emit_i_bs_create_bin(
        &mut self,
        fail: ArgLabel,
        alloc: ArgWord,
        live0: ArgWord,
        dst: ArgRegister,
        args: &[ArgVal],
    ) {
        let alloc = alloc.get();
        let dst = dst.into();
        let mut live = u32::try_from(live0.get()).expect("live register count fits u32");
        let mut num_bits = 0u64;
        let mut segments = beam_jit_bsc_init(args);
        let error = self.asm.new_label();
        let mut size_reg = None;
        let mut allocated_size = -1i64;
        let mut need_error_handler = false;
        let mut runtime_entered = false;

        for seg in &mut segments {
            if seg.type_ == atom_arg(atoms::APPEND) {
                if !(self.exact_type(seg.src, type_id::BITSTRING)
                    && gcd_u64(seg.unit, u64::from(self.get_size_unit(seg.src))) == seg.unit)
                {
                    need_error_handler = true;
                }
            } else if seg.type_ == atom_arg(atoms::BINARY) {
                if !(seg.size == atom_arg(atoms::ALL)
                    && self.exact_type(seg.src, type_id::BITSTRING)
                    && gcd_u64(seg.unit, u64::from(self.get_size_unit(seg.src))) == seg.unit)
                {
                    need_error_handler = true;
                }
            } else if seg.type_ == atom_arg(atoms::INTEGER) {
                if !self.exact_type(seg.src, type_id::INTEGER) {
                    need_error_handler = true;
                }
            } else if seg.type_ != atom_arg(atoms::PRIVATE_APPEND)
                && seg.type_ != atom_arg(atoms::STRING)
            {
                need_error_handler = true;
            }

            if seg.src.is_y_register() {
                let reg = ArgVal::typed_x(live, seg.src.type_index());
                self.mov_arg(reg, seg.src, ARG1);
                live += 1;
                seg.src = reg;
            }
            if seg.size.is_y_register() {
                let reg = ArgVal::typed_x(live, seg.size.type_index());
                self.mov_arg(reg, seg.size, ARG1);
                live += 1;
                seg.size = reg;
            }

            if let Some(size) = seg.size.small_signed()
                && seg.unit != 0
            {
                let unsigned_size = size as u64;
                if unsigned_size >> 56 == 0 {
                    let segment_size = seg.unit.wrapping_mul(unsigned_size);
                    seg.effective_size = segment_size as i64;
                    num_bits = num_bits.wrapping_add(segment_size);
                }
            }

            if seg.effective_size < 0
                && seg.type_ != atom_arg(atoms::APPEND)
                && seg.type_ != atom_arg(atoms::PRIVATE_APPEND)
            {
                size_reg = Some(ACTIVE_CODE_IX);
                need_error_handler = true;
            }
        }

        if size_reg.is_none()
            && num_bits <= ERL_ONHEAP_BITS_LIMIT
            && segments[0].type_ != atom_arg(atoms::APPEND)
            && segments[0].type_ != atom_arg(atoms::PRIVATE_APPEND)
        {
            let state = core::mem::offset_of!(crate::SchedulerRegisters, erl_bits_state);
            let mem_bin_base = get_scheduler_reg_ref(state, 8);
            let mem_bin_offset = get_scheduler_reg_ref(state + 8, 8);
            let heap_size = heap_bits_size(num_bits);

            allocated_size = ((heap_size - heap_bits_size(0)) * 8) as i64;
            self.emit_gc_test(0, heap_size.wrapping_add(alloc), u64::from(live));
            self.asm
                .emit(|e| e.lea(RET, qword_ptr(HTOP, TAG_PRIMARY_BOXED as i32)));
            self.asm.emit(|e| e.mov_mr(tmp_mem_q(0), RET));
            self.asm
                .emit(|e| e.mov_mi(qword_ptr(HTOP, 0), header_heap_bits(num_bits)));
            self.asm
                .emit(|e| e.mov_mi(qword_ptr(HTOP, 8), num_bits as i64));
            self.asm.emit(|e| e.add_ri(HTOP, 16));
            self.asm.emit(|e| e.mov_mr(mem_bin_base, HTOP));
            self.asm.emit(|e| e.mov_mi(mem_bin_offset, 0));
            self.asm.emit(|e| e.add_ri(HTOP, allocated_size));
        }

        if need_error_handler {
            let past_error = self.asm.new_label();
            runtime_entered = self.bs_maybe_enter_runtime(false);
            self.asm.short_jmp(past_error);
            self.asm.bind(error);
            self.bs_maybe_leave_runtime(runtime_entered);
            if let Some(size_reg) = size_reg {
                self.asm.emit(|e| e.mov_rm(size_reg, tmp_mem_q(4)));
            }
            if fail.get() != 0 {
                let fail = self.resolve_beam_label(fail);
                self.asm.jmp(fail);
            } else {
                let fragment = self.ga_get(GlobalLabels::BsCreateBinErrorShared);
                self.safe_fragment_call(fragment);
            }
            self.asm.bind(past_error);
        }

        if let Some(size_reg) = size_reg {
            self.asm.emit(|e| e.mov_mr(tmp_mem_q(4), size_reg));
            self.asm.mov_imm(size_reg, num_bits);
        }

        for seg in segments.iter().copied() {
            if seg.effective_size >= 0
                || seg.type_ == atom_arg(atoms::APPEND)
                || seg.type_ == atom_arg(atoms::PRIVATE_APPEND)
            {
                continue;
            }

            if seg.type_ == atom_arg(atoms::BINARY) && seg.size == atom_arg(atoms::ALL) {
                runtime_entered = self.bs_maybe_enter_runtime(runtime_entered);
                self.mov_arg_to_reg(ARG1, seg.src);

                if !self.exact_type(seg.src, type_id::BITSTRING) {
                    if fail.get() == 0 {
                        self.asm.mov_imm(
                            ARG4,
                            update_bsc_reason_info(
                                seg.error_info,
                                BscReason::Badarg,
                                BscInfo::Type,
                                BscValue::Arg1,
                            ),
                        );
                    }
                    self.emit_is_boxed_source(error, seg.src, ARG1, Distance::Long);
                }

                let next = self.asm.new_label();
                let not_sub_bits = self.asm.new_label();
                let boxed_ptr = self.asm.emit_ptr_val(ARG3, ARG1);
                self.asm
                    .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed_ptr, 0, 4)));
                self.asm
                    .emit(|e| e.mov_rm(ARG2D, emit_boxed_val(boxed_ptr, 8, 4)));
                self.asm.emit(|e| e.cmp_ri(RETD, HEADER_SUB_BITS));
                self.asm.short_jcc(CondCode::NE, not_sub_bits);
                self.asm
                    .emit(|e| e.mov_rm(ARG2, emit_boxed_val(boxed_ptr, SUB_BITS_END, 8)));
                self.asm
                    .emit(|e| e.sub_rm(ARG2, emit_boxed_val(boxed_ptr, SUB_BITS_START, 8)));
                if self.masked_types(seg.src, type_id::MAYBE_BOXED) == type_id::BITSTRING {
                } else {
                    self.asm.short_jmp(next);
                }
                self.asm.bind(not_sub_bits);
                if self.masked_types(seg.src, type_id::MAYBE_BOXED) != type_id::BITSTRING {
                    self.asm.emit(|e| e.and_ri(RETB, BITSTRING_TAG_MASK));
                    self.asm
                        .emit(|e| e.cmp_ri(RETB, TAG_HEADER_HEAP_BITS as i64));
                    self.asm.jcc(CondCode::NE, error);
                }
                self.asm.bind(next);
                self.asm
                    .emit(|e| e.add_rr(size_reg.expect("dynamic size register"), ARG2));
            } else if seg.unit != 0 {
                let mut can_fail = true;
                if self.always_small(seg.size) && self.get_clamped_range(seg.size).0 >= 0 {
                    can_fail = false;
                }
                if can_fail && fail.get() == 0 {
                    self.asm.mov_imm(
                        ARG4,
                        update_bsc_reason_info(
                            seg.error_info,
                            BscReason::Depends,
                            BscInfo::Size,
                            BscValue::Arg1,
                        ),
                    );
                }
                self.mov_arg_to_reg(ARG1, seg.size);
                if !self.always_small(seg.size) && self.always_one_of(seg.size, type_id::NUMBER) {
                    self.asm.emit(|e| e.test_ri(ARG1.r8(), TAG_PRIMARY_LIST));
                    self.asm.jcc(CondCode::E, error);
                } else if !self.always_small(seg.size) {
                    self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
                    self.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
                    self.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_SMALL));
                    self.asm.jcc(CondCode::NE, error);
                }
                self.asm.emit(|e| e.mov_rr(RET, ARG1));
                self.asm.emit(|e| e.sar_ri(RET, TAG_IMMED1_SIZE));
                if can_fail {
                    self.asm.jcc(CondCode::S, error);
                }
                if seg.unit != 1 {
                    if fail.get() == 0 {
                        self.asm.mov_imm(
                            ARG4,
                            update_bsc_reason_info(
                                seg.error_info,
                                BscReason::SystemLimit,
                                BscInfo::Size,
                                BscValue::Arg1,
                            ),
                        );
                    }
                    self.asm.emit(|e| e.imul_rri(RET, RET, seg.unit as i64));
                    self.asm.jcc(CondCode::O, error);
                }
                self.asm
                    .emit(|e| e.add_rr(size_reg.expect("dynamic size register"), RET));
            } else if seg.type_ == atom_arg(atoms::UTF8) {
                let next = self.asm.new_label();
                self.mov_arg_to_reg(ARG1, seg.src);
                if fail.get() == 0 {
                    self.asm.mov_imm(
                        ARG4,
                        update_bsc_reason_info(
                            seg.error_info,
                            BscReason::Badarg,
                            BscInfo::Type,
                            BscValue::Arg1,
                        ),
                    );
                }
                if !self.always_small(seg.src)
                    && self.always_one_of(seg.src, type_id::INTEGER | type_id::ALWAYS_BOXED)
                {
                    self.asm.emit_is_not_boxed(error, ARG1, Distance::Long);
                } else if !self.always_small(seg.src) {
                    self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
                    self.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
                    self.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_SMALL));
                    self.asm.jcc(CondCode::NE, error);
                }
                self.asm.mov_imm(RET, 0);
                self.asm.emit(|e| e.mov_ri(RETB, 1));
                self.asm.emit(|e| e.cmp_ri(ARG1, make_small(0x80)));
                self.asm.short_jcc(CondCode::B, next);
                self.asm.emit(|e| e.mov_ri(RETB, 2));
                self.asm.emit(|e| e.cmp_ri(ARG1, make_small(0x800)));
                self.asm.short_jcc(CondCode::B, next);
                self.asm.emit(|e| {
                    e.mov_rr(ARG2, ARG1)?;
                    e.sar_ri(ARG2, 11 + TAG_IMMED1_SIZE)?;
                    e.cmp_ri(ARG2, 0x1b)
                });
                self.asm.jcc(CondCode::E, error);
                self.asm.emit(|e| e.cmp_ri(ARG1, make_small(0x10000)));
                self.asm.emit(|e| e.setcc_r(CondCode::AE, RETB));
                self.asm.emit(|e| e.add_ri(RETB, 3));
                let (min, max) = self.get_clamped_range(seg.src);
                if !(0 <= min && max < 0x110000) {
                    self.asm.emit(|e| e.cmp_ri(ARG1, make_small(0x110000)));
                    self.asm.jcc(CondCode::AE, error);
                }
                self.asm.bind(next);
                self.asm.emit(|e| {
                    e.lea(
                        size_reg.expect("dynamic size register"),
                        Mem::base_index(size_reg.expect("dynamic size register"), RET, 3, 0, 8),
                    )
                });
            } else if seg.type_ == atom_arg(atoms::UTF16) {
                self.mov_arg_to_reg(ARG1, seg.src);
                self.asm.mov_imm(RET, 2 * 8);
                self.asm.mov_imm(ARG2, 4 * 8);
                self.asm.emit(|e| e.cmp_ri(ARG1, make_small(0x10000)));
                self.asm.emit(|e| e.cmovcc_rr(CondCode::AE, RET, ARG2));
                self.asm
                    .emit(|e| e.add_rr(size_reg.expect("dynamic size register"), RET));
            } else if seg.type_ == atom_arg(atoms::UTF32) {
                let next = self.asm.new_label();
                self.mov_arg_to_reg(ARG1, seg.src);
                if fail.get() == 0 {
                    self.asm.mov_imm(
                        ARG4,
                        update_bsc_reason_info(
                            seg.error_info,
                            BscReason::Badarg,
                            BscInfo::Type,
                            BscValue::Arg1,
                        ),
                    );
                }
                self.asm
                    .emit(|e| e.add_ri(size_reg.expect("dynamic size register"), 4 * 8));
                self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
                self.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
                self.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_SMALL));
                self.asm.jcc(CondCode::NE, error);
                self.asm.emit(|e| e.cmp_ri(ARG1, make_small(0xd800)));
                self.asm.short_jcc(CondCode::B, next);
                self.asm.emit(|e| e.cmp_ri(ARG1, make_small(0xdfff)));
                self.asm.jcc(CondCode::BE, error);
                self.asm.emit(|e| e.cmp_ri(ARG1, make_small(0x10ffff)));
                self.asm.jcc(CondCode::A, error);
                self.asm.bind(next);
            }
        }

        segments = beam_jit_bsc_combine_segments(&segments);

        if segments[0].type_ == atom_arg(atoms::APPEND) {
            let all_good = self.asm.new_label();
            let schedule = self.resolve_fragment(self.ga_get(GlobalLabels::DoSchedule));
            let seg = segments[0];
            runtime_entered = self.bs_maybe_enter_runtime(runtime_entered);
            self.asm.mov_imm(ARG3, u64::from(live));
            if let Some(size_reg) = size_reg {
                self.asm.emit(|e| e.mov_rr(ARG4, size_reg));
            } else {
                self.asm.mov_imm(ARG4, num_bits);
            }
            self.asm.mov_imm(ARG5, alloc);
            self.asm.mov_imm(ARG6, seg.unit);
            // `ArgXRegister(Live)`: the source goes to the first free X register whatever its
            // kind (a literal binary is a valid append source too).
            let append_source = ArgVal::xreg(live);
            self.mov_arg(append_source, seg.src, ARG1);
            self.asm.emit(|e| e.mov_rr(ARG1, C_P));
            self.asm.load_x_reg_array(ARG2);
            self.asm
                .runtime_call(addr(erts_bs_append_checked as *const ()));

            if self.exact_type(seg.src, type_id::BITSTRING)
                && gcd_u64(seg.unit, u64::from(self.get_size_unit(seg.src))) == seg.unit
            {
                self.asm.emit_test_the_non_value(RET);
                self.asm.short_jcc(CondCode::NE, all_good);
                self.bs_maybe_leave_runtime(runtime_entered);
                self.asm.jmp(schedule);
            } else {
                self.asm.emit_test_the_non_value(RET);
                self.asm.short_jcc(CondCode::NE, all_good);
                if fail.get() == 0 {
                    self.mov_arg_to_reg(ARG1, append_source);
                    self.asm.mov_imm(
                        ARG4,
                        update_bsc_reason_info(
                            seg.error_info,
                            BscReason::Badarg,
                            BscInfo::Fvalue,
                            BscValue::Arg1,
                        ),
                    );
                }
                self.asm.emit(|e| {
                    e.mov_rm(
                        ARG2D,
                        super::beam_asm::process_ref(
                            Disp::try_from(u64::from(self.offsets.state))
                                .expect("Process.state fits disp32")
                                .get(),
                            4,
                        ),
                    )
                });
                self.asm
                    .emit(|e| e.test_ri(ARG2D, i64::from(arinsal_term::psflg::EXITING.bits())));
                self.asm.jcc(CondCode::E, error);
                self.bs_maybe_leave_runtime(runtime_entered);
                self.asm.jmp(schedule);
            }
            self.asm.bind(all_good);
            self.asm.emit(|e| e.mov_mr(tmp_mem_q(0), RET));
        } else if segments[0].type_ == atom_arg(atoms::PRIVATE_APPEND) {
            let seg = segments[0];
            debug_assert_eq!(alloc, 0);
            self.bs_maybe_leave_runtime(runtime_entered);
            runtime_entered = false;
            self.mov_arg_to_reg(ARG3, seg.src);
            if let Some(size_reg) = size_reg {
                self.asm.emit(|e| e.mov_rr(ARG4, size_reg));
            } else {
                self.asm.mov_imm(ARG4, num_bits);
            }
            // Speed deviation from erts/emulator/beam/jit/x86/instr_bs.cpp
            // (emit_i_bs_create_bin), which enters the runtime here for every append.
            let append = self.ga_get(GlobalLabels::BsPrivateAppendShared);
            self.safe_fragment_call(append);
            self.asm.emit(|e| e.mov_mr(tmp_mem_q(0), RET));
        } else if allocated_size < 0 {
            runtime_entered = self.bs_maybe_enter_runtime(runtime_entered);
            self.asm.mov_imm(ARG5, alloc);
            self.asm.mov_imm(ARG6, u64::from(live));
            if let Some(size_reg) = size_reg {
                self.asm.emit(|e| e.mov_rr(ARG4, size_reg));
            } else {
                debug_assert!(num_bits > ERL_ONHEAP_BITS_LIMIT);
                self.asm.mov_imm(ARG4, num_bits);
            }
            let init_bits = self.ga_get(GlobalLabels::BsInitBitsShared);
            self.asm.fragment_call_abs(init_bits);
            self.asm.emit(|e| e.mov_mr(tmp_mem_q(0), RET));
        }

        let mut bit_offset = 0i64;
        let mut is_byte_aligned = true;
        for seg in segments.iter().copied() {
            if seg.type_ == atom_arg(atoms::APPEND) || seg.type_ == atom_arg(atoms::PRIVATE_APPEND)
            {
                bit_offset = -1;
            } else if seg.type_ == atom_arg(atoms::BINARY) {
                let mut can_fail = true;
                runtime_entered = self.bs_maybe_enter_runtime(runtime_entered);
                let error_info = if seg.effective_size >= 0 {
                    self.asm.mov_imm(ARG4, seg.effective_size as u64);
                    self.mov_arg_to_reg(ARG3, seg.src);
                    self.asm.emit(|e| e.mov_rr(ARG2, C_P));
                    self.asm.load_erl_bits_state(ARG1);
                    self.asm.runtime_call(addr(erts_bs_put_binary as *const ()));
                    update_bsc_reason_info(
                        seg.error_info,
                        BscReason::Badarg,
                        BscInfo::Depends,
                        BscValue::Fvalue,
                    )
                } else if seg.size == atom_arg(atoms::ALL) {
                    can_fail = !(self.exact_type(seg.src, type_id::BITSTRING)
                        && gcd_u64(seg.unit, u64::from(self.get_size_unit(seg.src))) == seg.unit);
                    if can_fail {
                        self.asm.mov_imm(ARG4, seg.unit);
                    }
                    self.mov_arg_to_reg(ARG3, seg.src);
                    self.asm.emit(|e| e.mov_rr(ARG2, C_P));
                    self.asm.load_erl_bits_state(ARG1);
                    if can_fail {
                        self.asm
                            .runtime_call(addr(erts_bs_put_binary_all as *const ()));
                    } else {
                        self.asm
                            .runtime_call(addr(beam_jit_bs_put_binary_all as *const ()));
                    }
                    update_bsc_reason_info(
                        seg.error_info,
                        BscReason::Badarg,
                        BscInfo::Unit,
                        BscValue::Fvalue,
                    )
                } else {
                    self.mov_arg_to_reg(ARG4, seg.size);
                    self.asm.emit(|e| e.sar_ri(ARG4, TAG_IMMED1_SIZE));
                    if seg.unit != 1 {
                        self.asm.mov_imm(RET, seg.unit);
                        self.asm.emit(|e| e.mul_r(ARG4));
                        self.asm.emit(|e| e.mov_rr(ARG4, RET));
                    }
                    self.mov_arg_to_reg(ARG3, seg.src);
                    self.asm.emit(|e| e.mov_rr(ARG2, C_P));
                    self.asm.load_erl_bits_state(ARG1);
                    self.asm.runtime_call(addr(erts_bs_put_binary as *const ()));
                    update_bsc_reason_info(
                        seg.error_info,
                        BscReason::Badarg,
                        BscInfo::Depends,
                        BscValue::Fvalue,
                    )
                };
                if can_fail {
                    if fail.get() == 0 {
                        self.asm.mov_imm(ARG4, error_info);
                    }
                    self.asm.emit(|e| e.test_rr(RETD, RETD));
                    self.asm.jcc(CondCode::E, error);
                }
            } else if seg.type_ == atom_arg(atoms::FLOAT) {
                runtime_entered = self.bs_maybe_enter_runtime(runtime_entered);
                if seg.effective_size >= 0 {
                    self.asm.mov_imm(ARG4, seg.effective_size as u64);
                } else {
                    self.mov_arg_to_reg(ARG4, seg.size);
                    self.asm.emit(|e| e.sar_ri(ARG4, TAG_IMMED1_SIZE));
                    if seg.unit != 1 {
                        self.asm.mov_imm(RET, seg.unit);
                        self.asm.emit(|e| e.mul_r(ARG4));
                        self.asm.emit(|e| e.mov_rr(ARG4, RET));
                    }
                }
                self.mov_arg_to_reg(ARG3, seg.src);
                self.asm.mov_imm(ARG5, seg.flags);
                self.asm.emit(|e| e.mov_rr(ARG2, C_P));
                self.asm.load_erl_bits_state(ARG1);
                self.asm.runtime_call(addr(erts_bs_put_float as *const ()));
                if fail.get() == 0 {
                    self.asm.mov_imm(
                        ARG4,
                        update_bsc_reason_info(
                            seg.error_info,
                            BscReason::Badarg,
                            BscInfo::Fvalue,
                            BscValue::Arg1,
                        ),
                    );
                }
                self.asm.emit(|e| e.mov_rr(ARG1, RET));
                self.asm.emit_test_the_non_value(RET);
                self.asm.jcc(CondCode::NE, error);
            } else if seg.type_ == atom_arg(atoms::INTEGER) {
                match seg.action {
                    BscAction::AccumulateFirst | BscAction::Accumulate => {
                        let accumulate = self.asm.new_label();
                        let value_is_small = self.asm.new_label();
                        let tmp = ARG4;
                        let bin_data = ARG5;
                        if seg.action != BscAction::AccumulateFirst && seg.effective_size < 64 {
                            self.asm.emit(|e| e.shl_ri(bin_data, seg.effective_size));
                        }
                        if !seg.src.is_small() {
                            self.mov_arg_to_reg(ARG1, seg.src);
                        }
                        if !self.always_small(seg.src) {
                            if self.always_one_of(seg.src, type_id::INTEGER | type_id::ALWAYS_BOXED)
                            {
                                // instr_bs.cpp:2305: `emit_is_boxed(value_is_small, seg.src,
                                // ARG1)` leaves for the small path when ARG1 is not boxed.
                                self.emit_is_boxed_source(
                                    value_is_small,
                                    seg.src,
                                    ARG1,
                                    Distance::Long,
                                );
                            } else {
                                self.asm.emit(|e| {
                                    e.mov_rr(ARG2D, ARG1D)?;
                                    e.and_ri(ARG2D, TAG_IMMED1_MASK)?;
                                    e.cmp_ri(ARG2D, TAG_IMMED1_SMALL)
                                });
                                self.asm.short_jcc(CondCode::E, value_is_small);
                            }

                            let get_sint64 = self.ga_get(GlobalLabels::GetSint64Shared);
                            self.safe_fragment_call(get_sint64);
                            if self.exact_type(seg.src, type_id::INTEGER) {
                                self.asm.short_jmp(accumulate);
                            } else {
                                self.asm.short_jcc(CondCode::NE, accumulate);
                                if fail.get() == 0 {
                                    self.asm.mov_imm(
                                        ARG4,
                                        update_bsc_reason_info(
                                            seg.error_info,
                                            BscReason::Badarg,
                                            BscInfo::Type,
                                            BscValue::Arg1,
                                        ),
                                    );
                                }
                                self.asm.jmp(error);
                            }
                        }
                        self.asm.bind(value_is_small);
                        if let Some(small) = seg.src.small_signed() {
                            self.asm.mov_imm(ARG1, small as u64);
                        } else if seg.effective_size + TAG_IMMED1_SIZE <= 32 {
                            self.asm.emit(|e| e.shr_ri(ARG1D, TAG_IMMED1_SIZE));
                        } else {
                            self.asm.emit(|e| e.sar_ri(ARG1, TAG_IMMED1_SIZE));
                        }
                        self.asm.bind(accumulate);
                        self.emit_accumulate(
                            seg.src,
                            seg.effective_size,
                            bin_data,
                            tmp,
                            ARG1,
                            seg.action == BscAction::AccumulateFirst,
                        );
                    }
                    BscAction::Store => {
                        let store = self.asm.new_label();
                        let done = self.asm.new_label();
                        let bin_ptr = ARG1;
                        let bin_offset = ARG3;
                        let tmp = ARG4;
                        let bin_data = ARG5;
                        if seg.effective_size % 8 != 0 {
                            let complete_bytes = 8 * (seg.effective_size / 8);
                            let num_partial = seg.effective_size % 8;
                            if seg.flags & 2 == 0 {
                                self.asm.emit(|e| {
                                    e.shl_ri(bin_data, 64 - seg.effective_size)?;
                                    e.bswap(bin_data)
                                });
                            } else {
                                let mask = (1i64 << complete_bytes) - 1;
                                self.asm.emit(|e| e.mov_rr(RET, bin_data));
                                self.asm.emit(|e| e.shr_ri(RET, complete_bytes));
                                self.asm
                                    .emit(|e| e.and_ri(RETD, (1u64 << num_partial) as i64 - 1));
                                self.asm
                                    .emit(|e| e.shl_ri(RET, complete_bytes + 8 - num_partial));
                                if i32::try_from(mask).is_ok() {
                                    self.asm.emit(|e| e.and_ri(bin_data, mask));
                                } else {
                                    self.asm.mov_imm(tmp, mask as u64);
                                    self.asm.emit(|e| e.and_rr(bin_data, tmp));
                                }
                                self.asm.emit(|e| e.or_rr(bin_data, RET));
                            }
                        } else if seg.flags & 2 == 0 {
                            match seg.effective_size {
                                8 => {}
                                32 => {
                                    self.asm.emit(|e| e.bswap(bin_data.r32()));
                                }
                                64 => {
                                    self.asm.emit(|e| e.bswap(bin_data));
                                }
                                _ => {
                                    self.asm.emit(|e| {
                                        e.bswap(bin_data)?;
                                        e.shr_ri(bin_data, 64 - seg.effective_size)
                                    });
                                }
                            }
                        }

                        self.update_bin_state(
                            Some(bin_offset),
                            bin_ptr,
                            bit_offset,
                            seg.effective_size,
                            None,
                        );
                        if !is_byte_aligned {
                            if bit_offset < 0 {
                                self.asm.emit(|e| e.and_ri(bin_offset, 7));
                                self.asm.short_jcc(CondCode::E, store);
                            } else if bit_offset >= 0 {
                                self.asm.mov_imm(bin_offset, (bit_offset & 7) as u64);
                            }
                            self.asm.mov_imm(ARG4, seg.effective_size as u64);
                            let store_unaligned = self.ga_get(GlobalLabels::StoreUnaligned);
                            self.safe_fragment_call(store_unaligned);
                            if bit_offset < 0 {
                                self.asm.short_jmp(done);
                            }
                        }
                        self.asm.bind(store);
                        if bit_offset <= 0 || is_byte_aligned {
                            let mut num_bytes = (seg.effective_size + 7) / 8;
                            match num_bytes {
                                3 if bit_offset >= 0 && allocated_size * 8 - bit_offset >= 32 => {
                                    num_bytes = 4;
                                }
                                5..=7
                                    if bit_offset >= 0 && allocated_size * 8 - bit_offset >= 64 =>
                                {
                                    num_bytes = 8;
                                }
                                _ => {}
                            }
                            while num_bytes > 0 {
                                match num_bytes {
                                    1 => self
                                        .asm
                                        .emit(|e| e.mov_mr(byte_ptr(bin_ptr, 0), bin_data.r8())),
                                    2 => self.asm.emit(|e| {
                                        e.mov_mr(enc::word_ptr(bin_ptr, 0), bin_data.r16())
                                    }),
                                    3 => {
                                        self.asm.emit(|e| {
                                            e.mov_mr(enc::word_ptr(bin_ptr, 0), bin_data.r16())
                                        });
                                        self.asm.emit(|e| e.shr_ri(bin_data, 16));
                                        self.asm.emit(|e| {
                                            e.mov_mr(byte_ptr(bin_ptr, 2), bin_data.r8())
                                        });
                                    }
                                    4 => self
                                        .asm
                                        .emit(|e| e.mov_mr(dword_ptr(bin_ptr, 0), bin_data.r32())),
                                    5..=7 => {
                                        self.asm.emit(|e| {
                                            e.mov_mr(dword_ptr(bin_ptr, 0), bin_data.r32())
                                        });
                                        self.asm.emit(|e| e.add_ri(bin_ptr, 4));
                                        self.asm.emit(|e| e.shr_ri(bin_data, 32));
                                    }
                                    8 => {
                                        self.asm
                                            .emit(|e| e.mov_mr(qword_ptr(bin_ptr, 0), bin_data));
                                        num_bytes = 0;
                                    }
                                    _ => unreachable!("erts accumulator store width"),
                                }
                                num_bytes -= 4;
                            }
                        }
                        self.asm.bind(done);
                    }
                    BscAction::Direct => {
                        if seg.effective_size >= 0 {
                            self.asm.mov_imm(ARG3, seg.effective_size as u64);
                        } else {
                            self.mov_arg_to_reg(ARG3, seg.size);
                            self.asm.emit(|e| e.sar_ri(ARG3, TAG_IMMED1_SIZE));
                            if seg.unit.is_power_of_two() {
                                let trailing_bits = seg.unit.trailing_zeros();
                                if trailing_bits != 0 {
                                    self.asm.emit(|e| e.shl_ri(ARG3, i64::from(trailing_bits)));
                                }
                            } else {
                                self.asm.mov_imm(RET, seg.unit);
                                self.asm.emit(|e| e.mul_r(ARG3));
                                self.asm.emit(|e| e.mov_rr(ARG3, RET));
                            }
                        }
                        if is_byte_aligned && seg.src.small_signed() == Some(0) {
                            self.set_zero(seg.effective_size);
                        } else {
                            runtime_entered = self.bs_maybe_enter_runtime(runtime_entered);
                            self.mov_arg_to_reg(ARG2, seg.src);
                            self.asm.load_erl_bits_state(ARG1);
                            if seg.flags & 2 != 0 {
                                self.asm
                                    .runtime_call(addr(erts_bs_put_integer_le as *const ()));
                            } else {
                                self.asm
                                    .runtime_call(addr(erts_bs_put_integer_be as *const ()));
                            }
                            if !self.exact_type(seg.src, type_id::INTEGER) {
                                if fail.get() == 0 {
                                    self.mov_arg_to_reg(ARG1, seg.src);
                                    self.asm.mov_imm(
                                        ARG4,
                                        update_bsc_reason_info(
                                            seg.error_info,
                                            BscReason::Badarg,
                                            BscInfo::Type,
                                            BscValue::Arg1,
                                        ),
                                    );
                                }
                                self.asm.emit(|e| e.test_rr(RETD, RETD));
                                self.asm.jcc(CondCode::E, error);
                            }
                        }
                    }
                }
            } else if seg.type_ == atom_arg(atoms::STRING) {
                // `ArgBytePtr string_ptr(ArgVal(BytePtr, seg.src.as<ArgWord>()))`: the
                // operand is an offset into the string table, patched by patchStrings.
                let string_ptr = ArgVal::byte_ptr(arg_word(seg.src));
                runtime_entered = self.bs_maybe_enter_runtime(runtime_entered);
                debug_assert!(seg.effective_size >= 0);
                self.asm.mov_imm(ARG3, (seg.effective_size / 8) as u64);
                self.mov_arg_to_reg(ARG2, string_ptr);
                self.asm.load_erl_bits_state(ARG1);
                self.asm.runtime_call(addr(erts_bs_put_string as *const ()));
            } else if seg.type_ == atom_arg(atoms::UTF8) {
                runtime_entered = self.bs_maybe_enter_runtime(runtime_entered);
                self.emit_construct_utf8(seg.src, bit_offset, is_byte_aligned);
            } else if seg.type_ == atom_arg(atoms::UTF16) {
                runtime_entered = self.bs_maybe_enter_runtime(runtime_entered);
                self.mov_arg_to_reg(ARG2, seg.src);
                self.asm.emit(|e| e.mov_ri(ARG3, seg.flags as i64));
                self.asm.load_erl_bits_state(ARG1);
                self.asm.runtime_call(addr(erts_bs_put_utf16 as *const ()));
                if fail.get() == 0 {
                    self.mov_arg_to_reg(ARG1, seg.src);
                    self.asm.mov_imm(
                        ARG4,
                        update_bsc_reason_info(
                            seg.error_info,
                            BscReason::Badarg,
                            BscInfo::Type,
                            BscValue::Arg1,
                        ),
                    );
                }
                self.asm.emit(|e| e.test_rr(RETD, RETD));
                self.asm.jcc(CondCode::E, error);
            } else if seg.type_ == atom_arg(atoms::UTF32) {
                runtime_entered = self.bs_maybe_enter_runtime(runtime_entered);
                self.mov_arg_to_reg(ARG2, seg.src);
                self.asm.mov_imm(ARG3, 4 * 8);
                self.asm.load_erl_bits_state(ARG1);
                if seg.flags & 2 != 0 {
                    self.asm
                        .runtime_call(addr(erts_bs_put_integer_le as *const ()));
                } else {
                    self.asm
                        .runtime_call(addr(erts_bs_put_integer_be as *const ()));
                }
                if fail.get() == 0 {
                    self.mov_arg_to_reg(ARG1, seg.src);
                    self.asm.mov_imm(
                        ARG4,
                        update_bsc_reason_info(
                            seg.error_info,
                            BscReason::Badarg,
                            BscInfo::Type,
                            BscValue::Arg1,
                        ),
                    );
                }
                self.asm.emit(|e| e.test_rr(RETD, RETD));
                self.asm.jcc(CondCode::E, error);
            }

            if bit_offset >= 0
                && (seg.action == BscAction::Direct || seg.action == BscAction::Store)
            {
                if seg.effective_size >= 0 {
                    bit_offset += seg.effective_size;
                } else {
                    bit_offset = -1;
                }
            }

            if seg.type_ == atom_arg(atoms::APPEND) || seg.type_ == atom_arg(atoms::PRIVATE_APPEND)
            {
                if !self.exact_type(seg.src, type_id::BITSTRING)
                    || gcd_u64(u64::from(self.get_size_unit(seg.src)), 8) != 8
                {
                    is_byte_aligned = false;
                }
            } else if bit_offset % 8 == 0 {
                is_byte_aligned = true;
            } else if seg.effective_size >= 0 {
                if seg.effective_size % 8 != 0 {
                    is_byte_aligned = false;
                }
            } else if gcd_u64(seg.unit, 8) != 8 {
                is_byte_aligned = false;
            }
        }

        self.bs_maybe_leave_runtime(runtime_entered);
        if let Some(size_reg) = size_reg {
            self.asm.emit(|e| e.mov_rm(size_reg, tmp_mem_q(4)));
        }
        self.asm.emit(|e| e.mov_rm(RET, tmp_mem_q(0)));
        self.mov_arg_from_reg(dst, RET)
    }
}

impl BeamGlobalAssembler {
    /// Sets the error reason of a failed size check.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:128-136 (emit_bs_size_check_shared),
    // OTP-29.1.1.
    pub(crate) fn emit_bs_size_check_shared(&mut self) {
        let a = &mut self.asm;
        a.emit_enter_runtime(Update::NONE);
        a.emit(|e| e.mov_rr(ARG1, C_P));
        a.runtime_call(addr(beam_jit_bs_field_size_argument_error as *const ()));
        a.emit_leave_runtime(Update::NONE);
        a.emit(|e| e.ret());
    }

    /// The rest of the match context in ARG1 as a sub-bitstring in RET.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:424-454 (emit_bs_get_tail_shared),
    // OTP-29.1.1.
    pub(crate) fn emit_bs_get_tail_shared(&mut self) {
        let a = &mut self.asm;
        a.emit_enter_runtime(Update::HEAP_ONLY_ALLOC);

        a.emit(|e| e.mov_rm(ARG2, boxed(ARG1, SUB_BITS_ORIG)));
        a.emit(|e| e.mov_rr(ARG3, ARG2));
        // ARG2 = tag bits of mb.orig, ARG3 = mb.orig without tag bits.
        a.emit(|e| e.and_ri(ARG2, TAG_PTR_MASK));
        a.emit(|e| e.and_ri(ARG3, !TAG_PTR_MASK));

        a.emit(|e| e.mov_rm(ARG4, boxed(ARG1, SUB_BITS_BASE_FLAGS)));
        a.emit(|e| e.and_ri(ARG4, !ERL_SUB_BITS_FLAG_MASK));
        a.emit(|e| e.mov_rm(ARG5, boxed(ARG1, SUB_BITS_START)));

        // Extracted size = end - start.
        a.emit(|e| e.mov_rm(ARG6, boxed(ARG1, SUB_BITS_END)));
        a.emit(|e| e.sub_rr(ARG6, ARG5));

        a.emit(|e| e.lea(ARG1, qword_ptr(C_P, process::HTOP)));
        a.runtime_call(addr(erts_build_sub_bitstring as *const ()));
        a.emit_leave_runtime(Update::HEAP_ONLY_ALLOC);
        a.emit(|e| e.ret());
    }

    /// Reads up to five bytes from an unaligned or short UTF-8 match context.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:615-751
    // (emit_bs_get_utf8_short_shared), OTP-29.1.1.
    pub(crate) fn emit_bs_get_utf8_short_shared(&mut self) {
        let ctx = ARG1;
        let bin_position = ARG2;
        let bin_base = ARG3;
        let start_offset = SUB_BITS_START;
        let utf8_shared = self.label(GlobalLabels::BsGetUtf8Shared);
        let (at_least_one, two, three_or_more, four, five, read_done, no_masking, ascii) = {
            let a = &mut self.asm;
            (
                a.new_label(),
                a.new_label(),
                a.new_label(),
                a.new_label(),
                a.new_label(),
                a.new_label(),
                a.new_label(),
                a.new_label(),
            )
        };
        let a = &mut self.asm;

        // Include the next byte when the first bit starts mid-byte.
        a.emit(|e| e.shr_ri(RET, 3));
        a.emit(|e| e.test_rr(RET, RET));
        a.short_jcc(CondCode::NE, at_least_one);
        a.emit(|e| e.ret());

        a.bind(at_least_one);
        a.emit(|e| e.mov_rr(ARG5, RET));
        a.emit(|e| e.test_ri(bin_position, 7));
        a.emit(|e| e.setcc_r(CondCode::NE, ARG4.r8()));
        a.emit(|e| e.movzx_rr(ARG4D, ARG4.r8()));
        a.emit(|e| e.add_rr(RET, ARG4));
        a.emit(|e| e.push_r(bin_position));
        a.emit(|e| e.shr_ri(bin_position, 3));

        a.emit(|e| e.cmp_ri(RET, 2));
        a.short_jcc(CondCode::E, two);
        a.short_jcc(CondCode::A, three_or_more);
        a.emit(|e| e.mov_rm(RETB, Mem::base_index(bin_base, bin_position, 0, 0, 1)));
        a.emit(|e| e.movzx_rr(RETD, RETB));
        a.short_jmp(read_done);

        a.bind(two);
        a.emit(|e| e.mov_rm(RET.r16(), Mem::base_index(bin_base, bin_position, 0, 0, 2)));
        a.emit(|e| e.movzx_rr(RETD, RET.r16()));
        a.short_jmp(read_done);

        a.bind(three_or_more);
        a.emit(|e| e.cmp_ri(RET, 4));
        a.short_jcc(CondCode::E, four);
        a.short_jcc(CondCode::A, five);
        a.emit(|e| e.mov_rm(RETB, Mem::base_index(bin_base, bin_position, 0, 2, 1)));
        a.emit(|e| e.movzx_rr(RETD, RETB));
        a.emit(|e| e.shl_ri(RETD, 16));
        a.emit(|e| e.mov_rm(RET.r16(), Mem::base_index(bin_base, bin_position, 0, 0, 2)));
        a.short_jmp(read_done);

        a.bind(four);
        a.emit(|e| e.mov_rm(RETD, Mem::base_index(bin_base, bin_position, 0, 0, 4)));
        a.short_jmp(read_done);

        a.bind(five);
        a.emit(|e| e.mov_rm(RETD, Mem::base_index(bin_base, bin_position, 0, 0, 4)));
        a.emit(|e| e.mov_rm(ARG4.r8(), Mem::base_index(bin_base, bin_position, 0, 4, 1)));
        a.emit(|e| e.movzx_rr(ARG4D, ARG4.r8()));
        a.emit(|e| e.shl_ri(ARG4, 32));
        a.emit(|e| e.or_rr(RET, ARG4));

        a.bind(read_done);
        a.emit(|e| e.pop_r(bin_position));
        a.emit(|e| e.bswap(RET));
        if ctx == enc::RCX {
            a.emit(|e| e.push_r(enc::RCX));
        }
        a.emit(|e| e.mov_rr(enc::RCX.r32(), bin_position.r32()));
        a.emit(|e| e.and_ri(enc::RCX.r8(), 7));
        a.emit(|e| e.shl_rr(RET, enc::RCX));

        a.emit(|e| e.mov_ri(enc::RCX.r8(), 64));
        a.emit(|e| e.cmp_ri(ARG5, 3));
        a.short_jcc(CondCode::A, no_masking);
        a.emit(|e| e.shl_ri(ARG5D, 3));
        a.emit(|e| e.sub_rr(enc::RCX.r8(), ARG5.r8()));
        a.emit(|e| e.mov_ri(ARG5, -1));
        a.emit(|e| e.shl_rr(ARG5, enc::RCX));
        a.emit(|e| e.and_rr(RET, ARG5));

        a.bind(no_masking);
        if ctx == enc::RCX {
            a.emit(|e| e.pop_r(enc::RCX));
        }
        a.emit(|e| e.bt_ri(RET, 63));
        a.short_jcc(CondCode::AE, ascii);
        a.emit(|e| e.shr_ri(RET, 32));
        a.jmp(utf8_shared);

        a.bind(ascii);
        a.emit(|e| e.add_mi(qword_ptr(ctx, start_offset), 8));
        a.emit(|e| e.shr_ri(RET, 56 - TAG_IMMED1_SIZE));
        a.emit(|e| e.or_ri(RET, TAG_IMMED1_SMALL));
        a.emit(|e| e.ret());
    }

    /// Decodes a multi-byte UTF-8 code point with PEXT/SHRX: ARG1 the match state, ARG2 the
    /// bit position, RETd four big-endian bytes. On success the code point is a small in RET,
    /// the position is advanced and ZF is clear; on failure ZF is set.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:744-905 (emit_bs_get_utf8_shared),
    // OTP-29.1.1.
    pub(crate) fn emit_bs_get_utf8_shared(&mut self) {
        let a = &mut self.asm;
        let error = a.new_label();

        let (shift_q, shift_d, shift_b) = (ARG4, ARG4D, ARG4.r8());
        let original_value_d = RETD;
        let (byte_count_q, byte_count_d) = (ARG2, ARG2D);
        let (extracted_value_d, extracted_value_b) = (ARG3D, ARG3.r8());
        let control_mask_d = ARG5D;
        let error_mask_d = ARG6D;

        // UTF-8: the number of leading one bits of the first byte is the number of bytes,
        // which gives the masks for extraction and error checking.
        //
        // The PEXT mask covers the data bits of every variant, including the 23rd bit for the
        // 2-byte case, set on every well-formed 4-byte code point; it is cleared before the
        // range tests.
        a.emit(|e| e.mov_ri(extracted_value_d, 0x1F3F3F3F));
        a.emit(|e| e.pext_rrr(extracted_value_d, original_value_d, extracted_value_d));

        // Preserve the match buffer and bit offset.
        a.emit(|e| e.push_r(ARG1));
        a.emit(|e| e.push_r(ARG2));

        // Byte count = leading bit count.
        a.emit(|e| e.mov_rr(byte_count_d, original_value_d));
        a.emit(|e| e.not_r(byte_count_d));
        a.emit(|e| e.lzcnt_rr(byte_count_d, byte_count_d));

        // Mask shift = (4 - byte count) * 8
        a.emit(|e| e.mov_ri(shift_d, 4));
        a.emit(|e| e.sub_rr(shift_d, byte_count_d));
        a.emit(|e| e.lea(shift_d, index_ptr(shift_q, 3)));

        // Shift the original value and masks into place.
        a.emit(|e| e.shrx_rrr(original_value_d, original_value_d, shift_d));

        // Matches the '10xxxxxx' components, leaving the header byte alone.
        a.emit(|e| e.mov_ri(control_mask_d, 0x00C0C0C0));
        a.emit(|e| e.shrx_rrr(control_mask_d, control_mask_d, shift_d));
        a.emit(|e| e.mov_ri(error_mask_d, 0x00808080));
        a.emit(|e| e.shrx_rrr(error_mask_d, error_mask_d, shift_d));

        // Extracted value shift = (4 - byte count) * 6, computed now as byte_count_d may
        // change later.
        a.emit(|e| e.mov_ri(shift_d, 4));
        a.emit(|e| e.sub_rr(shift_d, byte_count_d));
        a.emit(|e| e.add_rr(shift_d, shift_d));
        a.emit(|e| e.lea(shift_d, Mem::base_index(shift_q, shift_q, 1, 0, 8)));

        // Check the header bits of each '10xxxxxx' component; errors trash the byte count
        // with a guaranteed-illegal value.
        a.emit(|e| e.and_rr(original_value_d, control_mask_d));
        a.emit(|e| e.cmp_rr(original_value_d, error_mask_d));
        a.emit(|e| e.cmovcc_rr(CondCode::NE, byte_count_d, error_mask_d));

        // Shift the extracted value into place.
        a.emit(|e| e.shrx_rrr(RETD, extracted_value_d, shift_d));

        // The extraction mask is a bit too wide, see above.
        a.emit(|e| e.and_ri(RETD, !(1 << 22)));

        // Too large code point.
        a.emit(|e| e.cmp_ri(RETD, 0x10FFFF));
        a.emit(|e| e.cmovcc_rr(CondCode::A, byte_count_d, error_mask_d));

        // The illegal range 16#D800 - 16#DFFF.
        a.emit(|e| e.mov_rr(shift_d, RETD));
        a.emit(|e| e.and_ri(shift_d, -0x800));
        a.emit(|e| e.cmp_ri(shift_d, 0xD800));
        a.emit(|e| e.cmovcc_rr(CondCode::E, byte_count_d, error_mask_d));

        // Overlong sequences: the 'y' bits must be zero; they are isolated by shifting down
        // byte_count * 4 - 1 bits (2 and 3 bytes) or byte_count * 4 bits (4 bytes).
        a.emit(|e| e.lea(shift_d, index_ptr(byte_count_q, 2)));
        a.emit(|e| e.cmp_ri(byte_count_d, 4));
        a.emit(|e| e.setcc_r(CondCode::NE, extracted_value_b));
        a.emit(|e| e.sub_rr(shift_b, extracted_value_b));
        a.emit(|e| e.movzx_rr(shift_q, shift_b));

        // Isolate the y bits and compare to zero.
        a.emit(|e| e.shrx_rrr(extracted_value_d, RETD, shift_d));
        a.emit(|e| e.test_rr(extracted_value_d, extracted_value_d));
        a.emit(|e| e.cmovcc_rr(CondCode::E, byte_count_d, error_mask_d));

        // Restore the bit offset and match buffer.
        a.emit(|e| e.pop_r(ARG3));
        a.emit(|e| e.pop_r(ARG1));

        // Advance the position.
        a.emit(|e| e.lea(ARG3, Mem::base_index(ARG3, byte_count_q, 3, 0, 8)));

        // Byte count must be 2, 3, or 4.
        a.emit(|e| e.sub_ri(byte_count_d, 2));
        a.emit(|e| e.cmp_ri(byte_count_d, 2));
        a.jcc(CondCode::A, error);

        a.emit(|e| e.mov_mr(qword_ptr(ARG1, SUB_BITS_START), ARG3));

        a.emit(|e| e.shl_ri(RETD, TAG_IMMED1_SIZE));
        a.emit(|e| e.or_ri(RETD, TAG_IMMED1_SMALL)); // Always clears ZF.
        a.emit(|e| e.ret());

        a.bind(error);
        // Signal the error by setting ZF.
        a.emit(|e| e.xor_rr(RET, RET));
        a.emit(|e| e.ret());
    }

    /// The error of a failed `bs_create_bin` segment: ARG1/ARG3 the optional bad values,
    /// ARG4 the packed error information.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:1080-1112
    // (emit_bs_create_bin_error_shared), OTP-29.1.1.
    pub(crate) fn emit_bs_create_bin_error_shared(&mut self) {
        let raise_exception_shared = self.label(GlobalLabels::RaiseExceptionShared);
        let a = &mut self.asm;
        a.emit_enter_runtime(Update::HEAP_ALLOC);
        // ARG3 is already set by the caller.
        a.emit(|e| e.mov_rr(ARG2, ARG4));
        a.emit(|e| e.mov_rr(ARG4, ARG1));
        a.emit(|e| e.mov_rr(ARG1, C_P));
        a.runtime_call(addr(beam_jit_bs_construct_fail_info as *const ()));
        a.emit_leave_runtime(Update::HEAP_ALLOC);

        // Align the return address to a proper tagged CP, in case we were called with
        // `safe_fragment_call`; we never return to it.
        a.emit(|e| e.pop_r(ARG2));
        a.emit(|e| e.and_ri(ARG2, -8));
        // NATIVE_ERLANG_STACK: fake a call frame whose return address is the aligned CP.
        a.emit(|e| e.push_r(ARG2));
        if super::beam_asm::erts_frame_layout() == super::beam_asm::FrameLayout::FpRa {
            a.emit(|e| e.push_r(super::beam_asm::register::FRAME_POINTER));
        }

        a.mov_imm(ARG4, 0);
        a.jmp(raise_exception_shared);
    }

    /// `ARG4` = binary size in bits, `ARG5` = extra words, `ARG6` = live X registers: the new
    /// binary in RET, or `do_schedule` when the process is exiting. Called from
    /// `i_bs_create_bin` inside the runtime, so the stack is realigned around the call.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:1593-1637 (emit_bs_init_bits_shared),
    // OTP-29.1.1.
    pub(crate) fn emit_bs_init_bits_shared(&mut self) {
        let disp =
            Disp::try_from(u64::from(self.offsets.state)).expect("Process.state fits disp32");
        let state = dword_ptr(C_P, disp.get());
        let do_schedule = self.label(GlobalLabels::DoSchedule);
        let a = &mut self.asm;
        let exiting = a.new_label();
        a.load_erl_bits_state(ARG3);
        a.load_x_reg_array(ARG2);
        a.emit(|e| e.mov_rr(ARG1, C_P));
        a.emit(|e| e.push_r(enc::RBP));
        a.emit(|e| e.mov_rr(enc::RBP, enc::RSP));
        a.runtime_call(addr(beam_jit_bs_init_bits as *const ()));
        a.emit(|e| e.leave());
        a.emit(|e| e.mov_rm(super::beam_asm::register::ARG1D, state));
        a.emit(|e| {
            e.test_ri(
                super::beam_asm::register::ARG1D,
                i64::from(arinsal_term::psflg::EXITING.bits()),
            )
        });
        a.short_jcc(CondCode::NE, exiting);
        a.emit(|e| e.ret());
        a.bind(exiting);
        a.emit_leave_runtime(Update::REDUCTIONS.union(Update::HEAP_ALLOC));
        a.jmp(do_schedule);
    }

    /// Beyond erts: appends ARG4 bits to the accumulator in ARG3 and returns it in RET, with
    /// `erl_bits_state` at the end of its old contents. An accumulator that has room is
    /// extended here; `erts_bs_private_append_checked` takes the first append after a
    /// collection, the ones that must reallocate and binaries a tracer holds on to.
    /// docs/runtime/binary-append.md.
    // Port of erts/emulator/beam/erl_bits.c (erts_bs_private_append_checked,
    // update_wb_overhead), OTP-29.1.1, for a binary that is writable and large enough.
    pub(crate) fn emit_bs_private_append_shared(&mut self) {
        let (sub_bits, extra_bits) = (ARG3, ARG4);
        let (bin_ref, binary, old_end) = (ARG1, ARG2, ARG5);
        let (new_end, used_size) = (RET, ARG6);
        let state = core::mem::offset_of!(crate::SchedulerRegisters, erl_bits_state);
        let a = &mut self.asm;
        let runtime = a.new_label();
        let young = a.new_label();
        let done = a.new_label();

        a.emit(|e| e.mov_rm(bin_ref, boxed(sub_bits, SUB_BITS_ORIG_OFFSET)));
        a.emit(|e| e.mov_rm(old_end, boxed(sub_bits, SUB_BITS_END_OFFSET)));
        a.emit(|e| e.mov_rm(binary, boxed(bin_ref, BIN_REF_VAL_OFFSET)));
        a.emit(|e| e.lea(new_end, Mem::base_index(old_end, extra_bits, 0, 0, 8)));
        a.emit(|e| e.lea(used_size, qword_ptr(new_end, 7)));
        a.emit(|e| e.shr_ri(used_size, 3));

        a.emit(|e| e.mov_rm(TMP1.r32(), dword_ptr(binary, BINARY_FLAGS_OFFSET)));
        a.emit(|e| e.and_ri(TMP1.r32(), BIN_FLAGS_APPENDING as i64));
        a.emit(|e| e.cmp_ri(TMP1.r32(), BIN_FLAGS_APPENDING as i64));
        a.short_jcc(CondCode::NE, runtime);
        a.emit(|e| e.cmp_mr(qword_ptr(binary, BINARY_ORIG_SIZE_OFFSET), used_size));
        a.short_jcc(CondCode::B, runtime);

        a.emit(|e| e.mov_mr(boxed(sub_bits, SUB_BITS_END_OFFSET), new_end));
        a.emit(|e| e.mov_mr(qword_ptr(binary, BINARY_APPARENT_SIZE_OFFSET), used_size));
        a.emit(|e| e.add_ri(binary, i64::from(BINARY_ORIG_BYTES_OFFSET)));
        a.emit(|e| e.mov_mr(get_scheduler_reg_ref(state, 8), binary));
        a.emit(|e| e.mov_mr(get_scheduler_reg_ref(state + 8, 8), old_end));

        // update_wb_overhead: whole words, charged to the generation that holds the BinRef.
        a.emit(|e| e.add_ri(old_end, 7));
        a.emit(|e| e.shr_ri(old_end, 6));
        a.emit(|e| e.shr_ri(used_size, 3));
        a.emit(|e| e.sub_rr(used_size, old_end));
        a.emit(|e| e.cmp_rm(bin_ref, qword_ptr(C_P, process::OLD_HEAP)));
        a.short_jcc(CondCode::B, young);
        a.emit(|e| e.cmp_rm(bin_ref, qword_ptr(C_P, process::OLD_HTOP)));
        a.short_jcc(CondCode::AE, young);
        a.emit(|e| e.add_mr(qword_ptr(C_P, process::BIN_OLD_VHEAP), used_size));
        a.short_jmp(done);
        a.bind(young);
        a.emit(|e| e.add_mr(qword_ptr(C_P, process::OFF_HEAP_OVERHEAD), used_size));
        a.bind(done);
        a.emit(|e| e.mov_rr(RET, sub_bits));
        a.emit(|e| e.ret());

        a.bind(runtime);
        let update = Update::REDUCTIONS.union(Update::HEAP_ALLOC);
        a.emit_enter_frame();
        a.emit_enter_runtime(update);
        a.emit(|e| e.mov_rr(ARG2, C_P));
        a.load_erl_bits_state(ARG1);
        a.runtime_call(addr(erts_bs_private_append_checked as *const ()));
        a.emit_leave_runtime(update);
        a.emit_leave_frame();
        a.emit(|e| e.ret());
    }

    /// The 64 least significant bits of the bignum in ARG1 (ZF clear), or ZF set when ARG1
    /// is not a bignum.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:1114-1154 (emit_get_sint64_shared),
    // OTP-29.1.1.
    pub(crate) fn emit_get_sint64_shared(&mut self) {
        let a = &mut self.asm;
        let success = a.new_label();
        let fail = a.new_label();

        a.emit_is_boxed(fail, ARG1, Distance::Long);
        let boxed_ptr = a.emit_ptr_val(ARG4, ARG1);
        a.emit(|e| e.mov_rm(ARG2, boxed(boxed_ptr, 0)));
        a.emit(|e| e.mov_rm(ARG3, boxed(boxed_ptr, 8)));
        a.emit(|e| e.and_ri(ARG2, TAG_HEADER_MASK));
        a.emit(|e| e.cmp_ri(ARG2, POS_BIG_SUBTAG));
        a.jcc(CondCode::E, success);

        a.emit(|e| e.cmp_ri(ARG2, NEG_BIG_SUBTAG));
        a.jcc(CondCode::NE, fail);

        a.emit(|e| e.neg_r(ARG3));

        a.bind(success);
        a.emit(|e| e.mov_rr(ARG1, ARG3));
        // Clear ZF: ARG2 is POS_BIG_SUBTAG or NEG_BIG_SUBTAG, both non-zero.
        const { assert!(POS_BIG_SUBTAG != 0 && NEG_BIG_SUBTAG != 0) };
        a.emit(|e| e.test_rr(ARG2, ARG2));
        a.emit(|e| e.ret());

        a.bind(fail);
        a.emit(|e| e.xor_rr(ARG2, ARG2)); // Set ZF.
        a.emit(|e| e.ret());
    }

    /// Encodes the code point (>= 0x80) in ARG3 as UTF-8 in ARG3d, its size in bits (16, 24
    /// or 32) in ARG2. Clobbers RET and the other ARG registers.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:1341-1417 (emit_construct_utf8_shared),
    // OTP-29.1.1.
    pub(crate) fn emit_construct_utf8_shared(&mut self) {
        let a = &mut self.asm;
        let more_than_two_bytes = a.new_label();
        let four_bytes = a.new_label();
        let (tmp1, tmp2, value, num_bits) = (ARG1, ARG2, ARG3, ARG2);

        a.emit(|e| e.mov_rr(RETD, value.r32()));
        a.emit(|e| e.and_ri(RETD, 0x3f));

        a.emit(|e| e.cmp_ri(value.r32(), 0x800));
        a.jcc(CondCode::AE, more_than_two_bytes);

        a.emit(|e| e.shl_ri(RETD, 8));
        a.emit(|e| e.shr_ri(value, 6));
        a.emit(|e| e.or_rr(value.r32(), RETD));
        a.emit(|e| e.or_ri(value.r32(), 0x80c0));
        a.mov_imm(num_bits, 16);
        a.emit(|e| e.ret());

        // Whether the value is encoded in four bytes.
        a.bind(more_than_two_bytes);
        a.emit(|e| e.cmp_ri(value.r32(), 0x10000));
        a.jcc(CondCode::AE, four_bytes);

        // Three bytes.
        a.emit(|e| e.shl_ri(RETD, 16));
        let scaled = Mem {
            size: 0,
            ..index_ptr(ARG3, 2)
        };
        a.emit(|e| e.lea(tmp1.r32(), scaled));
        a.emit(|e| e.and_ri(tmp1.r32(), 0x3f00));
        a.emit(|e| e.shr_ri(value.r32(), 12));
        a.emit(|e| e.or_rr(value.r32(), tmp1.r32()));
        a.emit(|e| e.or_rr(value.r32(), RETD));
        a.emit(|e| e.or_ri(value.r32(), 0x8080e0));
        a.mov_imm(num_bits, 24);
        a.emit(|e| e.ret());

        // Four bytes.
        a.bind(four_bytes);
        a.emit(|e| e.shl_ri(RETD, 24));
        a.emit(|e| e.mov_rr(tmp1.r32(), value.r32()));
        a.emit(|e| e.shl_ri(tmp1.r32(), 10));
        a.emit(|e| e.and_ri(tmp1.r32(), 0x3f0000));
        a.emit(|e| e.mov_rr(tmp2.r32(), value.r32()));
        a.emit(|e| e.shr_ri(tmp2.r32(), 4));
        a.emit(|e| e.and_ri(tmp2.r32(), 0x3f00));
        a.emit(|e| e.shr_ri(value.r32(), 18));
        a.emit(|e| e.or_rr(value.r32(), RETD));
        a.emit(|e| e.or_rr(value.r32(), tmp1.r32()));
        a.emit(|e| e.or_rr(value.r32(), tmp2.r32()));
        a.emit(|e| e.or_ri(value.r32(), 0xffffffff808080f0_u64 as i64));
        a.mov_imm(num_bits, 32);
        a.emit(|e| e.ret());
    }

    /// Stores ARG4 bits of ARG5 at the bit offset ARG3 of the byte ARG1 points at.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:1522-1576 (emit_store_unaligned),
    // OTP-29.1.1.
    pub(crate) fn emit_store_unaligned(&mut self) {
        let a = &mut self.asm;
        let looop = a.new_label();
        let done = a.new_label();
        let bin_ptr = ARG1;
        let left_bit_offset = ARG3;
        let right_bit_offset = ARG2;
        let num_bits = ARG4;
        let bitdata = ARG5;

        a.emit(|e| e.movzx_rm(RETD, byte_ptr(bin_ptr, 0)));

        a.emit(|e| e.xchg_rr(left_bit_offset, enc::RCX));

        a.emit(|e| e.mov_rr(right_bit_offset, bitdata));
        a.emit(|e| e.and_ri(right_bit_offset, 0xff));
        a.emit(|e| e.shr_rr(right_bit_offset, enc::CL));

        a.emit(|e| e.shl_rr(RETD, enc::CL));
        a.emit(|e| e.and_ri(RETD, !0xff));
        a.emit(|e| e.shr_rr(RETD, enc::CL));

        a.emit(|e| e.xchg_rr(left_bit_offset, enc::RCX));

        a.emit(|e| e.or_rr(RETD, ARG2D));
        a.emit(|e| e.mov_mr(byte_ptr(ARG1, 0), RETB));
        a.emit(|e| e.add_ri(ARG1, 1));

        a.mov_imm(right_bit_offset, 8);
        a.emit(|e| e.sub_rr(right_bit_offset, left_bit_offset));

        a.emit(|e| e.xchg_rr(right_bit_offset, enc::RCX));
        a.emit(|e| e.bswap(bitdata));
        a.emit(|e| e.shl_rr(bitdata, enc::CL));
        a.emit(|e| e.xchg_rr(right_bit_offset, enc::RCX));

        a.emit(|e| e.sub_rr(ARG4, right_bit_offset));
        a.jcc(CondCode::LE, done);

        a.bind(looop);
        a.emit(|e| e.rol_ri(bitdata, 8));
        a.emit(|e| e.mov_mr(byte_ptr(ARG1, 0), bitdata.r8()));
        a.emit(|e| e.add_ri(ARG1, 1));
        a.emit(|e| e.sub_ri(num_bits, 8));
        a.jcc(CondCode::G, looop);

        a.bind(done);
        a.emit(|e| e.ret());
    }
}

impl BeamModuleAssembler {
    /// Updates `erl_bits_state` to point at the segment's current byte and bit end.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:1174-1223 (update_bin_state),
    // OTP-29.1.1.
    fn update_bin_state(
        &mut self,
        bin_offset: Option<enc::Gp>,
        current_byte: enc::Gp,
        bit_offset: i64,
        size: i64,
        size_reg: Option<enc::Gp>,
    ) {
        let state = core::mem::offset_of!(crate::SchedulerRegisters, erl_bits_state);
        let mem_bin_base = get_scheduler_reg_ref(state, 8);
        let mem_bin_offset = get_scheduler_reg_ref(state + 8, 8);
        let size_fits = bit_offset
            .checked_add(size)
            .and_then(|sum| i32::try_from(sum).ok())
            .is_some();

        if bit_offset % 8 != 0 || !size_fits {
            self.asm.emit(|e| e.mov_rm(current_byte, mem_bin_offset));
            self.asm.emit(|e| e.mov_rm(RET, mem_bin_base));
            if let Some(bin_offset) = bin_offset {
                self.asm
                    .emit(|e| e.mov_rr(bin_offset.r32(), current_byte.r32()));
            }
            if let Some(size_reg) = size_reg {
                self.asm.emit(|e| e.add_mr(mem_bin_offset, size_reg));
            } else {
                self.asm.emit(|e| e.add_mi(mem_bin_offset, size));
            }
            self.asm.emit(|e| e.shr_ri(current_byte, 3));
            self.asm.emit(|e| e.add_rr(current_byte, RET));
        } else {
            debug_assert!(size >= 0 || size_reg.is_some());
            debug_assert_eq!(bit_offset % 8, 0);
            self.asm.emit(|e| e.mov_rm(current_byte, mem_bin_base));
            if bit_offset != 0 {
                self.asm.emit(|e| e.add_ri(current_byte, bit_offset >> 3));
            }
            if let Some(size_reg) = size_reg {
                self.asm.emit(|e| e.add_mr(mem_bin_offset, size_reg));
            } else {
                self.asm
                    .emit(|e| e.mov_mi(mem_bin_offset, bit_offset + size));
            }
        }
    }

    /// Whether a value's tracked range requires truncation before accumulation.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:1225-1235 (need_mask), OTP-29.1.1.
    fn need_mask(&self, value: ArgVal, size: i64) -> bool {
        if size == 64 {
            false
        } else {
            let (min, max) = self.get_clamped_range(value);
            !(0 <= min && (max >> size as u32) == 0)
        }
    }

    /// Clears the requested number of bits at the binary cursor; ARG3 contains the size.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:1237-1302 (set_zero), OTP-29.1.1.
    fn set_zero(&mut self, effective_size: i64) {
        self.update_bin_state(Some(ARG2), ARG1, -1, -1, Some(ARG3));
        self.asm.mov_imm(RET, 0);

        if !(0..=128).contains(&effective_size) {
            let done = self.asm.new_label();
            if effective_size < 0 {
                self.asm.emit(|e| e.test_rr(ARG3, ARG3));
                self.asm.short_jcc(CondCode::E, done);
            }
            if ARG1 != enc::RDI {
                self.asm.emit(|e| e.mov_rr(enc::RDI, ARG1));
            }
            self.asm.emit(|e| e.mov_rr(enc::RCX, ARG3));
            self.asm.emit(|e| e.add_ri(enc::RCX, 7));
            self.asm.emit(|e| e.shr_ri(enc::RCX, 3));
            self.asm.emit(|e| e.rep_stosb());
            self.asm.bind(done);
        } else {
            let mut offset = 0i32;
            if effective_size == 128 {
                self.asm
                    .emit(|e| e.mov_mr(Mem::base_disp(ARG1, offset, 8), RET));
                offset += 8;
            }
            if effective_size >= 64 {
                self.asm
                    .emit(|e| e.mov_mr(Mem::base_disp(ARG1, offset, 8), RET));
                offset += 8;
            }
            if effective_size & 63 >= 32 {
                self.asm
                    .emit(|e| e.mov_mr(Mem::base_disp(ARG1, offset, 4), RETD));
                offset += 4;
            }
            if effective_size & 31 >= 16 {
                self.asm
                    .emit(|e| e.mov_mr(Mem::base_disp(ARG1, offset, 2), RET.r16()));
                offset += 2;
            }
            if effective_size & 15 >= 8 {
                self.asm
                    .emit(|e| e.mov_mr(Mem::base_disp(ARG1, offset, 1), RETB));
                offset += 1;
            }
            if effective_size & 7 > 0 {
                self.asm
                    .emit(|e| e.mov_mr(Mem::base_disp(ARG1, offset, 1), RETB));
            }
        }
    }

    /// Packs an integer segment into the accumulator using the smallest erts instruction form.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:1304-1350 (emit_accumulate), OTP-29.1.1.
    fn emit_accumulate(
        &mut self,
        src: ArgVal,
        effective_size: i64,
        bin_data: enc::Gp,
        tmp: enc::Gp,
        value: enc::Gp,
        is_first: bool,
    ) {
        if is_first {
            if effective_size > 32 {
                self.asm.emit(|e| e.mov_rr(bin_data, value));
            } else {
                self.asm.emit(|e| e.mov_rr(bin_data.r32(), value.r32()));
            }
            return;
        }

        debug_assert!(effective_size < 64);
        if !self.need_mask(src, effective_size) {
            // erts emits no mask when the range proves that all bits fit.
        } else if effective_size == 32 {
            self.asm.emit(|e| e.mov_rr(value.r32(), value.r32()));
        } else if effective_size == 16 {
            self.asm.emit(|e| e.movzx_rr(value.r32(), value.r16()));
        } else if effective_size == 8 {
            self.asm.emit(|e| e.movzx_rr(value.r32(), value.r8()));
        } else if effective_size < 32 {
            self.asm
                .emit(|e| e.and_ri(value.r32(), (1u64 << effective_size) as i64 - 1));
        } else {
            self.asm.mov_imm(tmp, (1u64 << effective_size) - 1);
            self.asm.emit(|e| e.and_rr(value, tmp));
        }
        self.asm.emit(|e| e.or_rr(bin_data, value));
    }

    fn bs_maybe_enter_runtime(&mut self, entered: bool) -> bool {
        if !entered {
            self.asm
                .emit_enter_runtime(Update::REDUCTIONS.union(Update::HEAP_ALLOC));
        }
        true
    }

    fn bs_maybe_leave_runtime(&mut self, entered: bool) {
        if entered {
            self.asm
                .emit_leave_runtime(Update::REDUCTIONS.union(Update::HEAP_ALLOC));
        }
    }

    /// Emits UTF-8 code point construction and stores it at the current bit cursor.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:1419-1486 (emit_construct_utf8),
    // OTP-29.1.1.
    fn emit_construct_utf8(&mut self, src: ArgVal, bit_offset: i64, is_byte_aligned: bool) {
        let prepare_store = self.asm.new_label();
        let store = self.asm.new_label();
        let next = self.asm.new_label();
        #[cfg(windows)]
        let (bin_ptr, bin_offset) = (ARG4, (!is_byte_aligned).then_some(ARG1));
        #[cfg(not(windows))]
        let (bin_ptr, bin_offset) = (ARG1, (!is_byte_aligned).then_some(ARG4));
        debug_assert!(bin_offset.is_none_or(|reg| reg == enc::RCX));

        let code_point = ARG3;
        let size_reg = ARG2;
        self.mov_arg_to_reg(code_point, src);
        self.asm
            .emit(|e| e.shr_ri(code_point.r32(), TAG_IMMED1_SIZE));
        self.asm.mov_imm(size_reg, 8);
        self.asm.emit(|e| e.cmp_ri(code_point, 0x80));
        self.asm.jcc(CondCode::B, prepare_store);

        let construct_utf8 = self.ga_get(GlobalLabels::ConstructUtf8Shared);
        self.safe_fragment_call(construct_utf8);
        self.asm.bind(prepare_store);

        self.update_bin_state(bin_offset, bin_ptr, bit_offset, -1, Some(size_reg));
        if !is_byte_aligned {
            let bin_offset = bin_offset.expect("unaligned UTF-8 path has a bit offset register");
            self.asm.emit(|e| e.and_ri(bin_offset.r32(), 7));
            self.asm.jcc(CondCode::E, store);
            self.asm.emit(|e| e.movzx_rm(RETD, byte_ptr(bin_ptr, 0)));
            self.asm.emit(|e| e.bswap(code_point));
            self.asm.emit(|e| e.shr_rr(code_point, bin_offset.r8()));
            self.asm.emit(|e| e.bswap(code_point));
            self.asm.emit(|e| e.shl_rr(RETD, bin_offset.r8()));
            self.asm.emit(|e| e.and_ri(RETD, !0xff));
            self.asm.emit(|e| e.shr_rr(RETD, bin_offset.r8()));
            self.asm.emit(|e| e.or_rr(code_point, RET));
            self.asm.emit(|e| e.add_ri(size_reg.r32(), 8));
        }

        self.asm.bind(store);
        if bit_offset % 32 == 0 {
            self.asm
                .emit(|e| e.mov_mr(dword_ptr(bin_ptr, 0), code_point.r32()));
        } else {
            let do_store_1 = self.asm.new_label();
            let do_store_2 = self.asm.new_label();
            self.asm.emit(|e| e.cmp_ri(size_reg.r8(), 8));
            self.asm.jcc(CondCode::NE, do_store_1);
            self.asm
                .emit(|e| e.mov_mr(byte_ptr(bin_ptr, 0), code_point.r8()));
            self.asm.jmp(next);

            self.asm.bind(do_store_1);
            self.asm.emit(|e| e.cmp_ri(size_reg.r8(), 24));
            self.asm.jcc(CondCode::A, do_store_2);
            self.asm
                .emit(|e| e.mov_mr(word_ptr(bin_ptr, 0), code_point.r16()));
            self.asm.emit(|e| e.cmp_ri(size_reg.r8(), 16));
            self.asm.jcc(CondCode::E, next);
            self.asm.emit(|e| e.shr_ri(code_point.r32(), 16));
            self.asm
                .emit(|e| e.mov_mr(byte_ptr(bin_ptr, 2), code_point.r8()));
            self.asm.jmp(next);

            self.asm.bind(do_store_2);
            self.asm
                .emit(|e| e.mov_mr(dword_ptr(bin_ptr, 0), code_point.r32()));
            if !is_byte_aligned {
                self.asm.emit(|e| e.cmp_ri(size_reg.r8(), 32));
                self.asm.jcc(CondCode::E, next);
                self.asm.emit(|e| e.shr_ri(code_point, 32));
                self.asm
                    .emit(|e| e.mov_mr(byte_ptr(bin_ptr, 4), code_point.r8()));
            }
        }
        self.asm.bind(next);
    }
}

#[cfg(test)]
mod tests;
