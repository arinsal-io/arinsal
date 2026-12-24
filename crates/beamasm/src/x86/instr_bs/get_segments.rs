//! Reading one integer, binary or float segment out of a match context: `bs_get_integer2`,
//! `i_bs_get_binary2`, `i_bs_get_bin_and_tail`, `i_bs_get_float2` and `i_bs_skip_bits2`, with the
//! segment size computation `bs_get_field_size`.
//!
//! Port of erts/emulator/beam/jit/x86/instr_bs.cpp, OTP-29.1.1.

use super::{
    BSF_LITTLE, BSF_NATIVE, SUB_BITS_END, SUB_BITS_START, TAG_IMMED1_MASK, TAG_IMMED1_SIZE,
    TAG_IMMED1_SMALL, atom_arg, boxed, make_small,
};
use crate::common::args::{ArgLabel, ArgRegister, ArgSmall, ArgSource, ArgVal, ArgWord};
use crate::common::bs::{BUILD_SUB_BITSTRING_HEAP_NEED, SMALL_BITS};
use crate::common::types::BeamModuleAssemblerCommon;
use crate::x86::beam_asm::register::{ARG1, ARG2, ARG3, ARG3D, ARG4, ARG5, ARG6, C_P, RET, RETD};
use crate::x86::beam_asm::{Distance, TAG_PRIMARY_BOXED, Update, tmp_mem_q};
use crate::x86::beam_asm_global::GlobalLabels;
use crate::x86::beam_asm_module::BeamModuleAssembler;
use crate::x86::rt::{
    addr, beam_jit_bs_get_integer, erts_bs_get_binary_2, erts_bs_get_float_2, erts_bs_get_integer_2,
};
use arinsal_term::atoms;
use arinsal_x64::buf::Label;
use arinsal_x64::enc::{CondCode, Gp, qword_ptr};

/// `MAX_SMALL`.
const MAX_SMALL: i64 = (1 << (SMALL_BITS - 1)) - 1;

/// `ERL_UNIT_BITS` (erl_bits.h).
const ERL_UNIT_BITS: u64 = 8;

/// `FLOAT_SIZE_OBJECT` (erl_term.h): `DOUBLE_DATA_WORDS + 1`.
const FLOAT_SIZE_OBJECT: u64 = 2;

impl BeamModuleAssembler {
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
}
