//! The global fragments of bit syntax construction: `bs_create_bin_error_shared`,
//! `bs_init_bits_shared`, `bs_private_append_shared`, `get_sint64_shared`, `construct_utf8_shared`
//! and `store_unaligned`.
//!
//! Port of erts/emulator/beam/jit/x86/instr_bs.cpp and erl_bits.c, OTP-29.1.1.

use super::{NEG_BIG_SUBTAG, POS_BIG_SUBTAG, boxed, index_ptr};
use crate::common::bs::{
    BIN_FLAGS_APPENDING, BIN_REF_VAL_OFFSET, BINARY_APPARENT_SIZE_OFFSET, BINARY_FLAGS_OFFSET,
    BINARY_ORIG_BYTES_OFFSET, BINARY_ORIG_SIZE_OFFSET, SUB_BITS_END_OFFSET, SUB_BITS_ORIG_OFFSET,
};
use crate::x86::beam_asm::register::{
    ARG1, ARG2, ARG2D, ARG3, ARG4, ARG5, ARG6, C_P, RET, RETB, RETD, TMP1,
};
use crate::x86::beam_asm::{Disp, Distance, Update, get_scheduler_reg_ref, process, tmp_mem_q};
use crate::x86::beam_asm_global::{BeamGlobalAssembler, GlobalLabels};
use crate::x86::rt::{
    addr, beam_jit_bs_construct_fail_info, beam_jit_bs_init_bits, erts_bs_private_append_checked,
};
use arinsal_x64::enc;
use arinsal_x64::enc::{CondCode, Mem, byte_ptr, dword_ptr, qword_ptr};

const TAG_HEADER_MASK: i64 = 0x3f;

impl BeamGlobalAssembler {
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
        // Off the Erlang stack with the return address: the error path of `i_bs_create_bin`
        // takes the stack pointer from `c_p->stop`, which must be that of the caller, as in
        // erts, where the caller itself has entered the runtime.
        let return_address = tmp_mem_q(1);
        let update = Update::REDUCTIONS.union(Update::HEAP_ALLOC);
        a.emit(|e| e.pop_m(return_address));
        a.emit_enter_runtime(update);
        a.emit(|e| e.mov_rr(ARG2, C_P));
        a.load_erl_bits_state(ARG1);
        a.runtime_call(addr(erts_bs_private_append_checked as *const ()));
        a.emit_leave_runtime(update);
        a.emit(|e| e.push_m(return_address));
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
