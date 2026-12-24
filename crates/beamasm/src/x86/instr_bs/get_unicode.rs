//! Reading and skipping UTF-8 and UTF-16 segments (`i_bs_get_utf8`, `i_bs_skip_utf8`,
//! `i_bs_get_utf16`, `i_bs_skip_utf16`) and the code point validation of `i_bs_validate_unicode_retract`.
//!
//! Port of erts/emulator/beam/jit/x86/instr_bs.cpp, OTP-29.1.1.

use super::{
    ERL_SUB_BITS_FLAG_MASK, SUB_BITS_BASE_FLAGS, SUB_BITS_END, SUB_BITS_START, TAG_IMMED1_MASK,
    TAG_IMMED1_SIZE, TAG_IMMED1_SMALL, boxed, make_small,
};
use crate::common::args::{ArgLabel, ArgRegister, ArgSource, ArgWord};
use crate::x86::beam_asm::register::{ARG1, ARG2, ARG3, ARG3D, RET, RETD};
use crate::x86::beam_asm::{BeamAssembler, CpuFeature, TAG_PRIMARY_BOXED, Update};
use crate::x86::beam_asm_global::GlobalLabels;
use crate::x86::beam_asm_module::BeamModuleAssembler;
use crate::x86::rt::{addr, erts_bs_get_utf8, erts_bs_get_utf16};
use arinsal_x64::buf::Label;
use arinsal_x64::enc::{CondCode, Gp, Mem, qword_ptr};

impl BeamModuleAssembler {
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
}
