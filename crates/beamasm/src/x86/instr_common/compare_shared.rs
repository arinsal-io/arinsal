//! The global fragments the comparison instructions call: `is_eq_exact_list_shared`,
//! `is_eq_exact_shallow_boxed_shared`, `arith_eq_shared`, `arith_compare_shared`,
//! `is_in_range_shared` and `is_ge_lt_shared`.
//!
//! Port of erts/emulator/beam/jit/x86/instr_common.cpp, OTP-29.1.1.

use super::{
    HEADER_ARITY_OFFS, TAG_HEADER_FLOAT, TAG_HEADER_FLONUM, TAG_HEADER_MASK, TAG_IMMED1_SIZE,
    TAG_IMMED2_ATOM, TAG_IMMED2_MASK,
};
use crate::x86::beam_asm::register::{
    ARG1, ARG1D, ARG2, ARG2D, ARG3, ARG3D, ARG4, ARG5, ARG5D, RET, RETB, RETD,
};
use crate::x86::beam_asm::{
    BeamAssembler, CpuFeature, Distance, Update, emit_boxed_val, get_car_ref, get_cdr_ref,
    tmp_mem_q,
};
use crate::x86::beam_asm_global::BeamGlobalAssembler;
use crate::x86::rt::{addr, erts_cmp_atoms, erts_cmp_compound};
use arinsal_x64::enc;
use arinsal_x64::enc::{CondCode, Mem, Xmm, qword_ptr};

const TAG_PTR_MASK: i64 = 0x7;

const TAG_HEADER_FLOAT_MASKED: i64 = TAG_HEADER_FLOAT & TAG_HEADER_MASK;

fn emit_vmovsd(m: &mut BeamAssembler, dst: arinsal_x64::enc::Xmm, src: arinsal_x64::enc::Mem) {
    if BeamAssembler::has_cpu_feature(CpuFeature::Avx) {
        m.emit(|e| e.vmovsd_xm(dst, src))
    } else {
        m.emit(|e| e.movsd_xm(dst, src))
    }
}

fn emit_vucomisd_xx(m: &mut BeamAssembler, lhs: arinsal_x64::enc::Xmm, rhs: arinsal_x64::enc::Xmm) {
    if BeamAssembler::has_cpu_feature(CpuFeature::Avx) {
        m.emit(|e| e.vucomisd_xx(lhs, rhs))
    } else {
        m.emit(|e| e.ucomisd_xx(lhs, rhs))
    }
}

impl BeamGlobalAssembler {
    /// Compares the literal cons chain element by element.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1728-1767
    // (emit_is_eq_exact_list_shared), OTP-29.1.1.
    pub(crate) fn emit_is_eq_exact_list_shared(&mut self) {
        let loop_label = self.asm.new_label();
        let mid = self.asm.new_label();
        let done = self.asm.new_label();
        self.asm.short_jmp(mid);
        self.asm.bind(loop_label);
        self.asm.emit_ptr_val(ARG1, ARG1);
        self.asm.emit_ptr_val(ARG2, ARG2);
        self.asm.emit(|e| e.mov_rm(RET, get_car_ref(ARG1, 8)));
        self.asm.emit(|e| e.mov_rm(ARG1, get_cdr_ref(ARG1, 8)));
        self.asm.emit(|e| e.cmp_mr(get_car_ref(ARG2, 8), RET));
        self.asm.short_jcc(CondCode::NE, done);
        self.asm.emit(|e| e.mov_rm(ARG2, get_cdr_ref(ARG2, 8)));
        self.asm.bind(mid);
        self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
        self.asm.short_jcc(CondCode::E, done);
        self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
        self.asm.emit(|e| e.or_rr(RETD, ARG2D));
        self.asm.emit_is_not_cons(loop_label, RET, Distance::Long);
        self.asm.emit(|e| e.cmp_ri(RETB, 0));
        self.asm.bind(done);
        self.asm.emit(|e| e.ret());
    }

    /// Compares a literal tuple, bignum or float's heap words.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1770-1818
    // (emit_is_eq_exact_shallow_boxed_shared), OTP-29.1.1.
    pub(crate) fn emit_is_eq_exact_shallow_boxed_shared(&mut self) {
        let loop_label = self.asm.new_label();
        let done = self.asm.new_label();
        let not_equal = self.asm.new_label();
        self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
        self.asm.emit(|e| e.or_rr(RETD, ARG2D));
        self.asm.emit_is_boxed(not_equal, RET, Distance::Long);
        self.asm.emit(|e| e.and_ri(ARG1, !TAG_PTR_MASK));
        self.asm.emit(|e| e.and_ri(ARG2, !TAG_PTR_MASK));
        self.asm.emit(|e| e.mov_rm(ARG3, qword_ptr(ARG1, 0)));
        self.asm.emit(|e| e.shr_ri(ARG3, HEADER_ARITY_OFFS));
        self.asm.emit(|e| e.dec_r(ARG3));
        self.asm.mov_imm(ARG4, 0);
        self.asm.bind(loop_label);
        if BeamAssembler::has_cpu_feature(CpuFeature::Avx) {
            self.asm
                .emit(|e| e.vmovdqu_xm(Xmm(0), Mem::base_index(ARG1, ARG4, 0, 0, 16)));
            self.asm
                .emit(|e| e.vpxor_xxm(Xmm(0), Xmm(0), Mem::base_index(ARG2, ARG4, 0, 0, 16)));
            self.asm.emit(|e| e.vptest_xx(Xmm(0), Xmm(0)));
        } else {
            let lhs0 = Mem::base_index(ARG1, ARG4, 0, 0, 8);
            let rhs0 = Mem::base_index(ARG2, ARG4, 0, 0, 8);
            let lhs1 = Mem::base_index(ARG1, ARG4, 0, 8, 8);
            let rhs1 = Mem::base_index(ARG2, ARG4, 0, 8, 8);
            self.asm.emit(|e| e.mov_rm(RET, lhs0));
            self.asm.emit(|e| e.cmp_rm(RET, rhs0));
            self.asm.short_jcc(CondCode::NE, done);
            self.asm.emit(|e| e.mov_rm(RET, lhs1));
            self.asm.emit(|e| e.cmp_rm(RET, rhs1));
        }
        self.asm.short_jcc(CondCode::NE, done);
        self.asm.emit(|e| e.add_ri(ARG4, 16));
        self.asm.emit(|e| e.sub_ri(ARG3, 2));
        self.asm.jcc(CondCode::GE, loop_label);
        self.asm.emit(|e| e.cmp_ri(ARG3.r8(), -2));
        self.asm.short_jcc(CondCode::E, done);
        let lhs = Mem::base_index(ARG1, ARG4, 0, 0, 8);
        let rhs = Mem::base_index(ARG2, ARG4, 0, 0, 8);
        self.asm.emit(|e| e.mov_rm(RET, lhs));
        self.asm.emit(|e| e.cmp_rm(RET, rhs));
        self.asm.bind(done);
        self.asm.emit(|e| e.ret());
        self.asm.bind(not_equal);
        self.asm.emit(|e| e.cmp_ri(RETB, 0));
        self.asm.emit(|e| e.ret());
    }

    /// Compares numeric terms for arithmetic equality, returning flags for the caller.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2138-2179
    // (emit_arith_eq_shared), OTP-29.1.1.
    pub(crate) fn emit_arith_eq_shared(&mut self) {
        let generic = self.asm.new_label();
        self.asm.emit(|e| e.mov_rr(ARG3D, ARG1D));
        self.asm.emit(|e| e.or_rr(ARG3D, ARG2D));
        self.asm.emit(|e| e.and_ri(ARG3D, 1));
        self.asm.short_jcc(CondCode::NE, generic);
        let boxed = self.asm.emit_ptr_val(ARG3, ARG1);
        self.asm
            .emit(|e| e.mov_rm(ARG3, emit_boxed_val(boxed, 0, 8)));
        let boxed = self.asm.emit_ptr_val(ARG5, ARG2);
        self.asm
            .emit(|e| e.mov_rm(ARG5, emit_boxed_val(boxed, 0, 8)));
        self.asm.emit(|e| e.and_ri(ARG3D, TAG_HEADER_MASK));
        self.asm.emit(|e| e.and_ri(ARG5D, TAG_HEADER_MASK));
        self.asm.emit(|e| e.sub_ri(ARG3D, TAG_HEADER_FLOAT_MASKED));
        self.asm.emit(|e| e.sub_ri(ARG5D, TAG_HEADER_FLOAT_MASKED));
        self.asm.emit(|e| e.or_rr(ARG3D, ARG5D));
        self.asm.short_jcc(CondCode::NE, generic);

        let boxed = self.asm.emit_ptr_val(ARG1, ARG1);
        emit_vmovsd(&mut self.asm, Xmm(0), emit_boxed_val(boxed, 8, 8));
        let boxed = self.asm.emit_ptr_val(ARG2, ARG2);
        emit_vmovsd(&mut self.asm, Xmm(1), emit_boxed_val(boxed, 8, 8));
        emit_vucomisd_xx(&mut self.asm, Xmm(0), Xmm(1));
        self.asm.emit(|e| e.ret());

        self.asm.bind(generic);
        self.asm.emit_enter_runtime(Update::NONE);
        self.asm.mov_imm(ARG3, 0);
        self.asm.mov_imm(ARG4, 1);
        self.asm.runtime_call(addr(erts_cmp_compound as *const ()));
        self.asm.emit_leave_runtime(Update::NONE);
        self.asm.emit(|e| e.test_rr(RET, RET));
        self.asm.emit(|e| e.ret());
    }

    /// Compares terms in Erlang term order, returning flags for the caller.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2222-2319
    // (emit_arith_compare_shared), OTP-29.1.1.
    pub(crate) fn emit_arith_compare_shared(&mut self) {
        let atom_compare = self.asm.new_label();
        let generic_compare = self.asm.new_label();
        self.asm.emit_enter_frame();

        self.asm.emit(|e| e.mov_rr(ARG3D, ARG1D));
        self.asm.emit(|e| e.or_rr(ARG3D, ARG2D));
        self.asm.emit(|e| e.and_ri(ARG3D, 1));
        self.asm.short_jcc(CondCode::NE, atom_compare);
        let boxed = self.asm.emit_ptr_val(ARG3, ARG1);
        self.asm
            .emit(|e| e.mov_rm(ARG3, emit_boxed_val(boxed, 0, 8)));
        let boxed = self.asm.emit_ptr_val(ARG5, ARG2);
        self.asm
            .emit(|e| e.mov_rm(ARG5, emit_boxed_val(boxed, 0, 8)));
        self.asm.emit(|e| e.and_ri(ARG3D, TAG_HEADER_MASK));
        self.asm.emit(|e| e.and_ri(ARG5D, TAG_HEADER_MASK));
        self.asm.emit(|e| e.sub_ri(ARG3D, TAG_HEADER_FLOAT_MASKED));
        self.asm.emit(|e| e.sub_ri(ARG5D, TAG_HEADER_FLOAT_MASKED));
        self.asm.emit(|e| e.or_rr(ARG3D, ARG5D));
        self.asm.jcc(CondCode::NE, generic_compare);
        let boxed = self.asm.emit_ptr_val(ARG1, ARG1);
        emit_vmovsd(&mut self.asm, Xmm(0), emit_boxed_val(boxed, 8, 8));
        let boxed = self.asm.emit_ptr_val(ARG2, ARG2);
        emit_vmovsd(&mut self.asm, Xmm(1), emit_boxed_val(boxed, 8, 8));
        emit_vucomisd_xx(&mut self.asm, Xmm(0), Xmm(1));
        self.asm.emit(|e| e.setcc_r(CondCode::A, enc::AL));
        self.asm.emit(|e| e.setcc_r(CondCode::B, enc::AH));
        self.asm.emit(|e| e.sub_rr(enc::AL, enc::AH));
        self.asm.emit_leave_frame();
        self.asm.emit(|e| e.ret());

        self.asm.bind(atom_compare);
        self.asm.emit(|e| e.mov_rr(ARG3D, ARG1D));
        self.asm.emit(|e| e.mov_rr(ARG5D, ARG2D));
        self.asm.emit(|e| e.and_ri(ARG3D, TAG_IMMED2_MASK));
        self.asm.emit(|e| e.and_ri(ARG5D, TAG_IMMED2_MASK));
        self.asm.emit(|e| e.sub_ri(ARG3D, TAG_IMMED2_ATOM));
        self.asm.emit(|e| e.sub_ri(ARG5D, TAG_IMMED2_ATOM));
        self.asm.emit(|e| e.or_rr(ARG3D, ARG5D));
        self.asm.jcc(CondCode::NE, generic_compare);
        self.asm.emit_enter_runtime(Update::NONE);
        self.asm.runtime_call(addr(erts_cmp_atoms as *const ()));
        self.asm.emit_leave_runtime(Update::NONE);
        self.asm.emit(|e| e.test_rr(RETD, RETD));
        self.asm.emit_leave_frame();
        self.asm.emit(|e| e.ret());

        self.asm.bind(generic_compare);
        self.asm.emit_enter_runtime(Update::NONE);
        self.asm.mov_imm(ARG3, 0);
        self.asm.mov_imm(ARG4, 0);
        self.asm.runtime_call(addr(erts_cmp_compound as *const ()));
        self.asm.emit_leave_runtime(Update::NONE);
        self.asm.emit(|e| e.test_rr(RET, RET));
        self.asm.emit_leave_frame();
        self.asm.emit(|e| e.ret());
    }

    /// Compares a source against an inclusive integer range using float and generic fallbacks.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2577-2652
    // (emit_is_in_range_shared), OTP-29.1.1.
    pub(crate) fn emit_is_in_range_shared(&mut self) {
        let immediate = self.asm.new_label();
        let generic_compare = self.asm.new_label();
        let done = self.asm.new_label();
        self.asm.emit_is_boxed(immediate, ARG1, Distance::Long);
        let boxed = self.asm.emit_ptr_val(ARG4, ARG1);
        self.asm
            .emit(|e| e.cmp_mi(emit_boxed_val(boxed, 0, 8), TAG_HEADER_FLONUM));
        self.asm.short_jcc(CondCode::NE, generic_compare);
        emit_vmovsd(&mut self.asm, Xmm(0), emit_boxed_val(boxed, 8, 8));
        self.asm.emit(|e| e.sar_ri(ARG2, TAG_IMMED1_SIZE));
        self.asm.emit(|e| e.sar_ri(ARG3, TAG_IMMED1_SIZE));
        if BeamAssembler::has_cpu_feature(CpuFeature::Avx) {
            self.asm.emit(|e| e.vcvtsi2sd_xxr(Xmm(1), Xmm(1), ARG2));
            self.asm.emit(|e| e.vcvtsi2sd_xxr(Xmm(2), Xmm(2), ARG3));
        } else {
            self.asm.emit(|e| e.cvtsi2sd_xr(Xmm(1), ARG2));
            self.asm.emit(|e| e.cvtsi2sd_xr(Xmm(2), ARG3));
        }
        self.asm.mov_imm(RET, u64::MAX);
        self.asm.mov_imm(enc::RCX, 0);
        emit_vucomisd_xx(&mut self.asm, Xmm(0), Xmm(2));
        self.asm.emit(|e| e.setcc_r(CondCode::A, enc::CL));
        emit_vucomisd_xx(&mut self.asm, Xmm(1), Xmm(0));
        self.asm.emit(|e| e.cmovcc_rr(CondCode::BE, RET, enc::RCX));
        self.asm.emit(|e| e.cmp_ri(RET, 0));
        self.asm.emit(|e| e.ret());

        self.asm.bind(immediate);
        self.asm.mov_imm(RET, 1);
        self.asm.emit(|e| e.cmp_ri(RET, 0));
        self.asm.emit(|e| e.ret());

        self.asm.bind(generic_compare);
        self.asm.emit_enter_runtime(Update::NONE);
        self.asm.emit(|e| e.mov_mr(tmp_mem_q(0), ARG1));
        self.asm.emit(|e| e.mov_mr(tmp_mem_q(1), ARG3));
        self.asm.mov_imm(ARG3, 0);
        self.asm.mov_imm(ARG4, 0);
        self.asm.runtime_call(addr(erts_cmp_compound as *const ()));
        self.asm.emit(|e| e.test_rr(RET, RET));
        self.asm.jcc(CondCode::S, done);
        self.asm.emit(|e| e.mov_rm(ARG1, tmp_mem_q(0)));
        self.asm.emit(|e| e.mov_rm(ARG2, tmp_mem_q(1)));
        self.asm.mov_imm(ARG3, 0);
        self.asm.mov_imm(ARG4, 0);
        self.asm.runtime_call(addr(erts_cmp_compound as *const ()));
        self.asm.emit(|e| e.test_rr(RET, RET));
        self.asm.bind(done);
        self.asm.emit_leave_runtime(Update::NONE);
        self.asm.emit(|e| e.ret());
    }

    /// Checks `Src >= A && Src < B` after generic term comparisons.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2776-2822
    // (emit_is_ge_lt_shared), OTP-29.1.1.
    pub(crate) fn emit_is_ge_lt_shared(&mut self) {
        let done = self.asm.new_label();
        self.asm.emit_enter_runtime(Update::NONE);
        self.asm.emit(|e| e.mov_mr(tmp_mem_q(0), ARG1));
        self.asm.emit(|e| e.mov_mr(tmp_mem_q(1), ARG3));
        self.asm.mov_imm(ARG3, 0);
        self.asm.mov_imm(ARG4, 0);
        self.asm.runtime_call(addr(erts_cmp_compound as *const ()));
        self.asm.emit(|e| e.test_rr(RET, RET));
        self.asm.short_jcc(CondCode::S, done);
        self.asm.emit(|e| e.mov_rm(ARG1, tmp_mem_q(1)));
        self.asm.emit(|e| e.mov_rm(ARG2, tmp_mem_q(0)));
        self.asm.mov_imm(ARG3, 0);
        self.asm.mov_imm(ARG4, 0);
        self.asm.runtime_call(addr(erts_cmp_compound as *const ()));
        self.asm.mov_imm(ARG1, u64::MAX);
        self.asm.mov_imm(ARG4, 1);
        self.asm.emit(|e| e.test_rr(RET, RET));
        self.asm.emit(|e| e.cmovcc_rr(CondCode::S, RET, ARG1));
        self.asm.emit(|e| e.cmovcc_rr(CondCode::G, RET, ARG4));
        self.asm.emit(|e| e.add_ri(RET, 1));
        self.asm.bind(done);
        self.asm.emit_leave_runtime(Update::NONE);
        self.asm.emit(|e| e.ret());
    }
}
