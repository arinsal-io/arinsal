//! Bit syntax construction: `i_bs_create_bin` with its size checks, allocation and segment
//! stores, the helpers that track the binary being built, and `bs_init_writable`.
//!
//! Port of erts/emulator/beam/jit/x86/instr_bs.cpp, OTP-29.1.1.

use super::{
    BITSTRING_TAG_MASK, HEADER_SUB_BITS, SUB_BITS_END, SUB_BITS_START, TAG_HEADER_HEAP_BITS,
    TAG_IMMED1_MASK, TAG_IMMED1_SIZE, TAG_IMMED1_SMALL, atom_arg, header_heap_bits, make_small,
};
use crate::common::args::{ArgLabel, ArgRegister, ArgVal, ArgWord};
use crate::common::bs::{
    BscAction, BscInfo, BscReason, BscValue, ERL_ONHEAP_BITS_LIMIT, beam_jit_bsc_combine_segments,
    beam_jit_bsc_init, heap_bits_size, update_bsc_reason_info,
};
use crate::common::types::{BeamModuleAssemblerCommon, type_id};
use crate::x86::beam_asm::register::{
    ACTIVE_CODE_IX, ARG1, ARG1D, ARG2, ARG2D, ARG3, ARG4, ARG5, ARG6, C_P, HTOP, RET, RETB, RETD,
};
use crate::x86::beam_asm::{
    Disp, Distance, TAG_PRIMARY_BOXED, Update, emit_boxed_val, get_scheduler_reg_ref, get_x_ref_at,
    tmp_mem_q,
};
use crate::x86::beam_asm_global::GlobalLabels;
use crate::x86::beam_asm_module::{BeamModuleAssembler, arg_word};
use crate::x86::rt::{
    addr, beam_jit_bs_put_binary_all, erts_bs_append_checked, erts_bs_init_writable,
    erts_bs_put_binary, erts_bs_put_binary_all, erts_bs_put_float, erts_bs_put_integer_be,
    erts_bs_put_integer_le, erts_bs_put_string, erts_bs_put_utf16,
};
use arinsal_term::atoms;
use arinsal_x64::enc;
use arinsal_x64::enc::{CondCode, Mem, byte_ptr, dword_ptr, qword_ptr, word_ptr};

const TAG_PRIMARY_LIST: i64 = 0x1;

// Port of std::gcd use in erts/emulator/beam/jit/x86/instr_bs.cpp:1639-2672,
// (emit_i_bs_create_bin), OTP-29.1.1.
fn gcd_u64(mut left: u64, mut right: u64) -> u64 {
    while right != 0 {
        (left, right) = (right, left % right);
    }
    left
}

impl BeamModuleAssembler {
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
