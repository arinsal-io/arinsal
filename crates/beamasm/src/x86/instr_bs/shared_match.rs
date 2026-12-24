//! The global fragments of the matching instructions: `bs_size_check_shared`,
//! `bs_get_tail_shared`, `bs_get_utf8_short_shared` and `bs_get_utf8_shared`.
//!
//! Port of erts/emulator/beam/jit/x86/instr_bs.cpp, OTP-29.1.1.

use super::{
    ERL_SUB_BITS_FLAG_MASK, SUB_BITS_BASE_FLAGS, SUB_BITS_END, SUB_BITS_ORIG, SUB_BITS_START,
    TAG_IMMED1_SIZE, TAG_IMMED1_SMALL, TAG_PTR_MASK, boxed, index_ptr,
};
use crate::x86::beam_asm::register::{
    ARG1, ARG2, ARG2D, ARG3, ARG3D, ARG4, ARG4D, ARG5, ARG5D, ARG6, ARG6D, C_P, RET, RETB, RETD,
};
use crate::x86::beam_asm::{Update, process};
use crate::x86::beam_asm_global::{BeamGlobalAssembler, GlobalLabels};
use crate::x86::rt::{addr, beam_jit_bs_field_size_argument_error, erts_build_sub_bitstring};
use arinsal_x64::enc;
use arinsal_x64::enc::{CondCode, Mem, qword_ptr};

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
}
