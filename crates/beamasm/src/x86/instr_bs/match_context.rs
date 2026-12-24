//! The match context instructions of the bit syntax matcher: `i_bs_start_match3`,
//! `i_bs_match_string`, `i_bs_get_position`, `bs_set_position`, `bs_test_tail2`, `bs_get_tail` and
//! `i_bs_get_binary_all2`.
//!
//! Port of erts/emulator/beam/jit/x86/instr_bs.cpp, OTP-29.1.1.

use super::{
    BITSTRING_TAG_MASK, ERL_SUB_BITS_FLAG_MASK, ERL_SUB_BITS_FLAGS_MATCH_CONTEXT, HEADER_SUB_BITS,
    SUB_BITS_BASE_FLAGS, SUB_BITS_END, SUB_BITS_START, TAG_IMMED1_SIZE, TAG_IMMED1_SMALL, atom_arg,
    boxed,
};
use crate::common::args::{ArgBytePtr, ArgLabel, ArgRegister, ArgVal, ArgWord};
use crate::common::bs::{BUILD_SUB_BITSTRING_HEAP_NEED, ERL_SUB_BITS_SIZE};
use crate::x86::beam_asm::register::{ARG1, ARG2, ARG3, ARG4, ARG5, C_P, RET, RETD};
use crate::x86::beam_asm::{Distance, TAG_PRIMARY_BOXED, Update, emit_boxed_val, tmp_mem_q};
use crate::x86::beam_asm_global::GlobalLabels;
use crate::x86::beam_asm_module::BeamModuleAssembler;
use crate::x86::rt::{addr, erts_bs_start_match_3, erts_cmp_bits};
use arinsal_term::atoms;
use arinsal_x64::enc::{CondCode, Mem, qword_ptr};

const TAG_PRIMARY_MASK: i64 = 0x3;

impl BeamModuleAssembler {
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
}
