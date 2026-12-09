//! Port of erts/emulator/beam/jit/arm/instr_bs.cpp, OTP-29.1.1.

use super::beam_asm::{ERL_BITS_STATE_REF, TMP1, load_x_reg_array, tmp_mem_ref};
use super::bs_match::emit_bs_runtime_call;
use crate::Update;
use crate::beam_asm_global::GlobalLabels;
use crate::common::bs::{
    BscAction, BscInfo, BscReason, BscSegment, BscValue, ERL_ONHEAP_BITS_LIMIT, SMALL_BITS,
    beam_jit_bsc_combine_segments, beam_jit_bsc_init, update_bsc_reason_info,
};
use crate::common::process;
use crate::common::process_offsets::ERTS_PSFLG_EXITING;
use crate::common::types::{BeamModuleAssemblerCommon, type_id};
use crate::module::{ArgVal, BeamModuleAssembler, ModuleError};
use crate::{raw, rt::addr};
use arinsal_a64::{
    buf::Label,
    enc::{Cond, Emitter, EncodeError, Gpr, Shift, Shifted, VecReg},
};
use arinsal_term::{Term, atoms};

const ARG1: Gpr = Gpr::x(0);
const ARG2: Gpr = Gpr::x(1);
const ARG3: Gpr = Gpr::x(2);
const ARG4: Gpr = Gpr::x(3);
const ARG5: Gpr = Gpr::x(4);
const ARG6: Gpr = Gpr::x(5);
const ARG8: Gpr = Gpr::x(7);
const TMP2: Gpr = Gpr::x(9);
const TMP3: Gpr = Gpr::x(10);
const TMP4: Gpr = Gpr::x(11);
const TMP5: Gpr = Gpr::x(12);
const TMP_MEM1: u32 = tmp_mem_ref(0);
const SCHEDULER_REGS: Gpr = Gpr::x(19);
const E: Gpr = Gpr::x(20);
const C_P: Gpr = Gpr::x(21);
const HTOP: Gpr = Gpr::x(23);
const BSF_LITTLE: u64 = 2;
const HEADER_SUB_BITS: u16 = 0x124;
const HEAP_BITS_HEADER_ZERO: u64 = 0x60;
const ALL: ArgVal = ArgVal::immed(Term::atom(atoms::ALL).word());
const APPEND: ArgVal = ArgVal::immed(Term::atom(atoms::APPEND).word());
const BINARY: ArgVal = ArgVal::immed(Term::atom(atoms::BINARY).word());
const FLOAT: ArgVal = ArgVal::immed(Term::atom(atoms::FLOAT).word());
const INTEGER: ArgVal = ArgVal::immed(Term::atom(atoms::INTEGER).word());
const PRIVATE_APPEND: ArgVal = ArgVal::immed(Term::atom(atoms::PRIVATE_APPEND).word());
const STRING: ArgVal = ArgVal::immed(Term::atom(atoms::STRING).word());
const UTF8: ArgVal = ArgVal::immed(Term::atom(atoms::UTF8).word());
const UTF16: ArgVal = ArgVal::immed(Term::atom(atoms::UTF16).word());
const UTF32: ArgVal = ArgVal::immed(Term::atom(atoms::UTF32).word());

fn gcd_u64(mut lhs: u64, mut rhs: u64) -> u64 {
    while rhs != 0 {
        (lhs, rhs) = (rhs, lhs % rhs);
    }
    lhs
}

// Port of erts/emulator/beam/jit/arm/beam_asm.hpp:271-275, OTP-29.1.1.
fn load_erl_bits_state(e: &mut Emitter, dst: Gpr) -> Result<(), EncodeError> {
    e.add_imm(dst, SCHEDULER_REGS, ERL_BITS_STATE_REF as u16, false)
}

// Port of erts/emulator/beam/jit/arm/instr_bs.cpp:2360-2366,2434-2440, OTP-29.1.1.
fn bsc_put_integer(flags: u64) -> usize {
    if flags & BSF_LITTLE != 0 {
        addr(raw::erts_bs_put_integer_le as *const ())
    } else {
        addr(raw::erts_bs_put_integer_be as *const ())
    }
}

impl BeamModuleAssembler {
    /// Allocates a writable binary for later appends.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp (emit_bs_init_writable), OTP-29.1.1.
    pub fn emit_bs_init_writable(&mut self) -> Result<(), ModuleError> {
        self.code.emit(|e| e.mov_reg(ARG1, C_P))?;
        self.mov_arg_to_reg(ARG2, ArgVal::xreg(0))?;
        let update = Update::HEAP_ALLOC.union(Update::REDUCTIONS);
        emit_bs_runtime_call(
            self,
            addr(raw::erts_bs_init_writable as *const ()),
            0,
            update,
            &[],
        )?;
        self.code.emit(|e| e.mov_reg(Gpr::x(25), ARG1))?;
        Ok(())
    }

    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:1459-1463, OTP-29.1.1.
    fn bsc_compatible_unit(&self, seg: BscSegment) -> bool {
        self.exact_type(seg.src, type_id::BITSTRING)
            && gcd_u64(seg.unit, u64::from(self.get_size_unit(seg.src))) == seg.unit
    }

    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:1814-1821, OTP-29.1.1.
    fn emit_bsc_total_size(
        &mut self,
        dst: Gpr,
        reg: Option<Gpr>,
        num_bits: u64,
    ) -> Result<(), ModuleError> {
        self.code.emit(|e| match reg {
            Some(reg) => e.mov_reg(dst, reg),
            None => e.mov_const(dst, num_bits),
        })?;
        Ok(())
    }

    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:1599-1605, OTP-29.1.1.
    fn emit_bsc_error_info(
        &mut self,
        seg: BscSegment,
        reason: BscReason,
        info: BscInfo,
        value: BscValue,
    ) -> Result<(), ModuleError> {
        let packed = update_bsc_reason_info(seg.error_info, reason, info, value);
        self.code.emit(|e| e.mov_const(ARG4, packed))?;
        Ok(())
    }
    /// Sizes and allocates a bitstring, then builds its segments in order.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp (emit_i_bs_create_bin), OTP-29.1.1.
    pub fn emit_i_bs_create_bin(
        &mut self,
        fail: ArgVal,
        alloc: ArgVal,
        live0: ArgVal,
        dst: ArgVal,
        args: &[ArgVal],
    ) -> Result<(), ModuleError> {
        let (fail, alloc, live) = (fail.val as u32, alloc.val as u32, live0.val as u32);
        let mut segments = beam_jit_bsc_init(args);
        let mut num_bits = 0u64;
        let mut estimated_num_bits = 0u64;
        let mut size_reg = None;
        let mut need_error_handler = false;

        for seg in &mut segments {
            match seg.type_ {
                APPEND => need_error_handler |= !self.bsc_compatible_unit(*seg),
                BINARY => need_error_handler |= seg.size != ALL || !self.bsc_compatible_unit(*seg),
                INTEGER => need_error_handler |= !self.exact_type(seg.src, type_id::INTEGER),
                PRIVATE_APPEND | STRING => {}
                _ => need_error_handler = true,
            }
            if let Some(size) = seg.size.small_signed().filter(|_| seg.unit != 0) {
                let unsigned_size = size as u64;
                if unsigned_size >> 56 != 0 {
                    estimated_num_bits += ERL_ONHEAP_BITS_LIMIT + 8;
                } else {
                    let size = seg.unit * unsigned_size;
                    seg.effective_size = size as i64;
                    num_bits = num_bits.wrapping_add(size);
                    estimated_num_bits = estimated_num_bits.wrapping_add(size);
                }
            } else if seg.unit > 0 {
                if seg.unit.is_multiple_of(8) {
                    let max = self.get_clamped_range(seg.size).1;
                    let max = max.min((ERL_ONHEAP_BITS_LIMIT + 8) as i64) as u64;
                    estimated_num_bits =
                        estimated_num_bits.wrapping_add(max.wrapping_mul(seg.unit));
                } else {
                    estimated_num_bits += ERL_ONHEAP_BITS_LIMIT + 8;
                }
            } else {
                estimated_num_bits += match seg.type_ {
                    UTF8 | UTF16 | UTF32 => 32,
                    _ => ERL_ONHEAP_BITS_LIMIT + 8,
                };
            }

            if seg.effective_size < 0 && !matches!(seg.type_, APPEND | PRIVATE_APPEND) {
                size_reg = Some(ARG8);
                need_error_handler = true;
            }
        }

        let error = if !need_error_handler {
            None
        } else if fail != 0 {
            Some(self.label(fail))
        } else {
            let error = self.code.new_label();
            let past_error = self.code.new_label();
            self.code.b(past_error)?;
            self.code.bind(error)?;
            self.fragment_call(self.ga(GlobalLabels::BsCreateBinErrorShared))?;
            self.last_error_offset = self.code.offset();
            self.code.bind(past_error)?;
            Some(error)
        };

        if let Some(size_reg) = size_reg {
            self.code.emit(|e| e.mov_const(size_reg, num_bits))?;
            for seg in segments.iter().copied() {
                if seg.effective_size < 0 && !matches!(seg.type_, APPEND | PRIVATE_APPEND) {
                    self.emit_bsc_size(
                        seg,
                        fail,
                        error.expect("dynamic binary size error"),
                        size_reg,
                    )?;
                    self.check_pending_stubs()?;
                }
            }
        }

        let allocated_size = self.emit_bsc_allocate(
            segments[0],
            fail,
            error,
            alloc,
            live,
            size_reg,
            num_bits,
            estimated_num_bits,
        )?;
        self.code
            .emit(|e| e.str_uoff(ARG1, SCHEDULER_REGS, TMP_MEM1))?;

        let mut bit_offset = 0;
        let mut is_byte_aligned = true;
        for seg in beam_jit_bsc_combine_segments(&segments) {
            match (seg.type_, seg.action) {
                (APPEND | PRIVATE_APPEND, _) => bit_offset = -1,
                (INTEGER, BscAction::AccumulateFirst | BscAction::Accumulate) => {
                    self.emit_bsc_accumulate(seg, fail, error)?;
                }
                (INTEGER, BscAction::Store) => {
                    self.emit_bsc_store(seg, bit_offset, is_byte_aligned, allocated_size)?;
                }
                (UTF8, _) => self.emit_construct_utf8(seg.src, bit_offset, is_byte_aligned)?,
                _ => self.emit_bsc_segment(seg, fail, error, live, is_byte_aligned)?,
            }

            if bit_offset >= 0 && matches!(seg.action, BscAction::Direct | BscAction::Store) {
                if seg.effective_size >= 0 {
                    bit_offset += seg.effective_size;
                } else {
                    bit_offset = -1;
                }
            }

            if matches!(seg.type_, APPEND | PRIVATE_APPEND) {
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
            self.check_pending_stubs()?;
        }

        self.code
            .emit(|e| e.ldr_uoff(ARG1, SCHEDULER_REGS, TMP_MEM1))?;
        self.store_register(dst, ARG1)
    }
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:1576-1808, OTP-29.1.1.
    fn emit_bsc_size(
        &mut self,
        seg: BscSegment,
        fail: u32,
        error: Label,
        size_reg: Gpr,
    ) -> Result<(), ModuleError> {
        if seg.size == ALL && seg.type_ == BINARY {
            self.mov_arg_to_reg(ARG1, seg.src)?;
            if !self.exact_type(seg.src, type_id::BITSTRING) {
                if fail == 0 {
                    self.emit_bsc_error_info(
                        seg,
                        BscReason::Badarg,
                        BscInfo::Type,
                        BscValue::Arg1,
                    )?;
                }
                self.emit_is_boxed(error, ARG1)?;
            }
            self.code.emit(|e| {
                e.and_imm(TMP4, ARG1, !3u64)?;
                e.ldp(TMP1, TMP2, TMP4, 0)
            })?;
            if self.masked_types(seg.src, type_id::MAYBE_BOXED) != type_id::BITSTRING {
                self.code.emit(|e| {
                    e.and_imm(TMP3, TMP1, 0x38)?;
                    e.cmp_imm(TMP3, 0x20, false)
                })?;
                self.code.b_cond(Cond::Ne, error)?;
            }
            let not_sub_bits = self.code.new_label();
            self.code
                .emit(|e| e.cmp_imm(TMP1, HEADER_SUB_BITS, false))?;
            self.code.b_cond(Cond::Ne, not_sub_bits)?;
            self.code.emit(|e| {
                e.ldp(TMP2, TMP3, TMP4, 16)?;
                e.sub_reg(TMP2, TMP3, TMP2, Shift::Lsl, 0)
            })?;
            self.code.bind(not_sub_bits)?;
            self.code
                .emit(|e| e.add_reg(size_reg, size_reg, TMP2, Shift::Lsl, 0))?;
        } else if seg.unit != 0 {
            let small = self.always_small(seg.size);
            let can_fail = !small || self.get_clamped_range(seg.size).0 < 0;
            self.mov_arg_to_reg(ARG3, seg.size)?;
            if can_fail && fail == 0 {
                self.emit_bsc_error_info(seg, BscReason::Depends, BscInfo::Size, BscValue::Arg3)?;
            }
            if !small {
                if self.always_one_of(seg.size, type_id::NUMBER) {
                    self.emit_is_not_boxed(error, ARG3)?;
                } else {
                    self.code.emit(|e| {
                        e.and_imm(TMP2, ARG3, 15)?;
                        e.cmp_imm(TMP2, 15, false)
                    })?;
                    self.code.b_cond(Cond::Ne, error)?;
                }
            }
            if can_fail {
                self.code.tbnz(ARG3, 63, error)?;
            }
            if seg.unit == 1 {
                self.code
                    .emit(|e| e.add_reg(size_reg, size_reg, ARG3, Shift::Asr, 4))?;
            } else {
                self.code.emit(|e| e.asr_imm(TMP1, ARG3, 4))?;
                if fail == 0 {
                    self.emit_bsc_error_info(
                        seg,
                        BscReason::SystemLimit,
                        BscInfo::Size,
                        BscValue::Arg3,
                    )?;
                }
                self.code
                    .emit(|e| e.tst_imm(TMP1, 0xfff_u64 << (SMALL_BITS - 8)))?;
                self.code.b_cond(Cond::Ne, error)?;
                self.code.emit(|e| {
                    e.mov_const(TMP2, seg.unit)?;
                    e.madd(size_reg, TMP1, TMP2, size_reg, false)
                })?;
            }
        } else {
            match seg.type_ {
                UTF8 => {
                    let next = self.code.new_label();
                    self.mov_arg_to_reg(ARG3, seg.src)?;
                    if fail == 0 {
                        self.emit_bsc_error_info(
                            seg,
                            BscReason::Badarg,
                            BscInfo::Type,
                            BscValue::Arg3,
                        )?;
                    }
                    if !self.always_small(seg.src) {
                        if self.always_one_of(seg.src, type_id::INTEGER | type_id::ALWAYS_BOXED) {
                            self.emit_is_not_boxed(error, ARG3)?;
                        } else {
                            self.code.emit(|e| {
                                e.and_imm(TMP1, ARG3, 15)?;
                                e.cmp_imm(TMP1, 15, false)
                            })?;
                            self.code.b_cond(Cond::Ne, error)?;
                        }
                    }
                    self.code.emit(|e| {
                        e.asr_imm(TMP1, ARG3, 4)?;
                        e.mov_const(TMP2, 1)?;
                        e.cmp_imm(TMP1, 0x7f, false)
                    })?;
                    self.code.b_cond(Cond::Ls, next)?;
                    self.code.emit(|e| {
                        e.mov_const(TMP2, 2)?;
                        e.cmp_imm(TMP1, 0x7ff, false)
                    })?;
                    self.code.b_cond(Cond::Ls, next)?;
                    self.code.emit(|e| {
                        e.lsr_imm(TMP3, TMP1, 11)?;
                        e.cmp_imm(TMP3, 0x1b, false)
                    })?;
                    self.code.b_cond(Cond::Eq, error)?;
                    self.code.emit(|e| {
                        e.cmp_imm(TMP1, 0x10, true)?;
                        e.cset(TMP2, Cond::Cs)?;
                        e.add_imm(TMP2, TMP2, 3, false)
                    })?;
                    let (min, max) = self.get_clamped_range(seg.src);
                    if !(min >= 0 && max < 0x110000) {
                        self.code.emit(|e| e.cmp_imm(TMP1, 0x110, true))?;
                        self.code.b_cond(Cond::Cs, error)?;
                    }
                    self.code.bind(next)?;
                    self.code
                        .emit(|e| e.add_reg(size_reg, size_reg, TMP2, Shift::Lsl, 3))?;
                }
                UTF16 => {
                    let src = self.source_reg_into(seg.src, TMP1)?;
                    self.code.emit(|e| {
                        e.asr_imm(TMP1, src, 4)?;
                        e.cmp_imm(TMP1, 0x10, true)?;
                        e.mov_const(TMP1, 16)?;
                        e.mov_const(TMP2, 32)?;
                        e.csel(TMP1, TMP1, TMP2, Cond::Cc)?;
                        e.add_reg(size_reg, size_reg, TMP1, Shift::Lsl, 0)
                    })?;
                }
                UTF32 => {
                    let next = self.code.new_label();
                    self.mov_arg_to_reg(ARG3, seg.src)?;
                    if fail == 0 {
                        self.emit_bsc_error_info(
                            seg,
                            BscReason::Badarg,
                            BscInfo::Type,
                            BscValue::Arg3,
                        )?;
                    }
                    self.code.emit(|e| {
                        e.add_imm(size_reg, size_reg, 32, false)?;
                        e.and_imm(TMP2, ARG3, 15)?;
                        e.cmp_imm(TMP2, 15, false)
                    })?;
                    self.code.b_cond(Cond::Ne, error)?;
                    self.code.emit(|e| {
                        e.mov_const(TMP2, (0xd800 << 4) | 15)?;
                        e.cmp_reg(ARG3, TMP2, Shift::Lsl, 0)
                    })?;
                    self.code.b_cond(Cond::Cc, next)?;
                    self.code.emit(|e| {
                        e.mov_const(TMP2, (0xdfff << 4) | 15)?;
                        e.cmp_reg(ARG3, TMP2, Shift::Lsl, 0)
                    })?;
                    self.code.b_cond(Cond::Ls, error)?;
                    self.code.emit(|e| {
                        e.mov_const(TMP2, (0x10ffff << 4) | 15)?;
                        e.cmp_reg(ARG3, TMP2, Shift::Lsl, 0)
                    })?;
                    self.code.b_cond(Cond::Hi, error)?;
                    self.code.bind(next)?;
                }
                _ => return Err(ModuleError::InvalidOperand("invalid binary segment unit")),
            }
        }
        Ok(())
    }
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:1808-1981, OTP-29.1.1.
    #[allow(clippy::too_many_arguments)]
    fn emit_bsc_allocate(
        &mut self,
        seg: BscSegment,
        fail: u32,
        error: Option<Label>,
        alloc: u32,
        live: u32,
        size_reg: Option<Gpr>,
        num_bits: u64,
        estimated_num_bits: u64,
    ) -> Result<i64, ModuleError> {
        let mut allocated_size = -1;
        if seg.type_ == APPEND {
            let update = Update::HEAP_ALLOC
                .union(Update::X_REGS)
                .union(Update::REDUCTIONS);
            self.code.emit(|e| e.mov_const(ARG3, u64::from(live)))?;
            self.emit_bsc_total_size(ARG4, size_reg, num_bits)?;
            self.code.emit(|e| {
                e.mov_const(ARG5, u64::from(alloc))?;
                e.mov_const(ARG6, seg.unit)
            })?;
            let source = self.source_reg_into(seg.src, TMP1)?;
            self.store_register(ArgVal::xreg(live), source)?;
            self.code.emit(|e| {
                e.mov_reg(ARG1, C_P)?;
                load_x_reg_array(e, ARG2)
            })?;
            emit_bs_runtime_call(
                self,
                addr(raw::erts_bs_append_checked as *const ()),
                (live + 1) as usize,
                update,
                &[],
            )?;
            if self.bsc_compatible_unit(seg) {
                let schedule = self.fragment_label(self.ga(GlobalLabels::DoSchedule));
                self.code.cbz(ARG1, schedule)?;
            } else {
                let good = self.code.new_label();
                self.code.cbnz(ARG1, good)?;
                if fail == 0 {
                    self.mov_arg_to_reg(ARG3, ArgVal::xreg(live))?;
                    self.emit_bsc_error_info(
                        seg,
                        BscReason::Badarg,
                        BscInfo::Fvalue,
                        BscValue::Arg3,
                    )?;
                }
                self.code.emit(|e| {
                    e.ldr_uoff(Gpr::w(8), C_P, process::STATE as u32)?;
                    e.tst_imm(Gpr::w(8), u64::from(ERTS_PSFLG_EXITING))
                })?;
                self.code
                    .b_cond(Cond::Eq, error.expect("append operand error"))?;
                self.fragment_branch(self.ga(GlobalLabels::DoSchedule))?;
                self.code.bind(good)?;
            }
        } else if seg.type_ == PRIVATE_APPEND {
            debug_assert_eq!(alloc, 0);
            self.code.emit(|e| {
                load_erl_bits_state(e, ARG1)?;
                e.mov_reg(ARG2, C_P)
            })?;
            self.mov_arg_to_reg(ARG3, seg.src)?;
            self.emit_bsc_total_size(ARG4, size_reg, num_bits)?;
            emit_bs_runtime_call(
                self,
                addr(raw::erts_bs_private_append_checked as *const ()),
                live as usize,
                Update::NONE,
                &[],
            )?;
        } else if estimated_num_bits <= ERL_ONHEAP_BITS_LIMIT {
            if let Some(size_reg) = size_reg {
                let after_gc_check = self.code.new_label();
                self.code.emit(|e| {
                    e.add_imm(TMP3, size_reg, 63, false)?;
                    e.and_imm(TMP3, TMP3, !63u64)
                })?;
                let need = 2 + u64::from(alloc) + arinsal_term::S_RESERVED as u64;
                self.add(TMP1, TMP3, need * 64)?;
                self.code.emit(|e| {
                    e.add_reg(ARG3, HTOP, TMP1, Shift::Lsr, 3)?;
                    e.cmp_reg(ARG3, E, Shift::Lsl, 0)
                })?;
                self.code.b_cond(Cond::Ls, after_gc_check)?;
                self.code.emit(|e| {
                    e.stp(size_reg, TMP3, SCHEDULER_REGS, TMP_MEM1 as i16)?;
                    e.mov_const(ARG4, u64::from(live))
                })?;
                self.gc_fragment_call()?;
                self.code
                    .emit(|e| e.ldp(size_reg, TMP3, SCHEDULER_REGS, TMP_MEM1 as i16))?;
                self.code.bind(after_gc_check)?;
                self.code.emit(|e| {
                    e.add_imm(TMP1, TMP3, HEAP_BITS_HEADER_ZERO as u16, false)?;
                    e.add_imm(ARG1, HTOP, 2, false)?;
                    e.stp_post(TMP1, size_reg, HTOP, 16)?;
                    e.stp(HTOP, Gpr::xzr(), SCHEDULER_REGS, ERL_BITS_STATE_REF as i16)?;
                    e.add_reg(HTOP, HTOP, TMP3, Shift::Lsr, 3)
                })?;
            } else {
                let data_words = num_bits.div_ceil(64);
                let heap_words = 2 + data_words;
                allocated_size = (data_words * 8) as i64;
                self.emit_gc_test(0, alloc + heap_words as u32, live)?;
                self.code.emit(|e| {
                    e.mov_const(TMP1, HEAP_BITS_HEADER_ZERO + data_words * 64)?;
                    e.mov_const(TMP2, num_bits)?;
                    e.add_imm(ARG1, HTOP, 2, false)?;
                    e.stp_post(TMP1, TMP2, HTOP, 16)?;
                    e.stp(HTOP, Gpr::xzr(), SCHEDULER_REGS, ERL_BITS_STATE_REF as i16)?;
                    e.add_imm(HTOP, HTOP, allocated_size as u16, false)
                })?;
            }
        } else {
            if size_reg.is_none() {
                let bytes = num_bits.div_ceil(8);
                allocated_size = if num_bits <= ERL_ONHEAP_BITS_LIMIT {
                    bytes.next_multiple_of(8) as i64
                } else {
                    bytes as i64
                };
            }
            self.emit_bsc_total_size(ARG4, size_reg, num_bits)?;
            self.code.emit(|e| {
                e.mov_const(ARG5, u64::from(alloc))?;
                e.mov_const(ARG6, u64::from(live))
            })?;
            self.fragment_call(self.ga(GlobalLabels::BsInitBitsShared))?;
        }
        Ok(allocated_size)
    }
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:2118-2194, OTP-29.1.1.
    fn emit_bsc_accumulate(
        &mut self,
        seg: BscSegment,
        fail: u32,
        error: Option<Label>,
    ) -> Result<(), ModuleError> {
        let value_is_small = self.code.new_label();
        let done = self.code.new_label();
        let offset = seg.offset_in_accumulator as u8;
        let width = seg.effective_size as u8;
        let src = self.source_reg_into(seg.src, ARG1)?;
        if !self.always_small(seg.src) {
            if self.always_one_of(seg.src, type_id::INTEGER | type_id::ALWAYS_BOXED) {
                self.emit_is_boxed(value_is_small, src)?;
            } else {
                self.code.emit(|e| {
                    e.and_imm(TMP1, src, 15)?;
                    e.cmp_imm(TMP1, 15, false)
                })?;
                self.code.b_cond(Cond::Eq, value_is_small)?;
            }
            if src != ARG1 {
                self.code.emit(|e| e.mov_reg(ARG1, src))?;
            }
            self.fragment_call(self.ga(GlobalLabels::GetSint64Shared))?;
            self.code.emit(|e| {
                if width == 64 {
                    e.mov_reg(ARG8, ARG1)
                } else {
                    e.bfi(ARG8, ARG1, offset, width)
                }
            })?;
            if self.exact_type(seg.src, type_id::INTEGER) {
                self.code.b(done)?;
            } else {
                self.code.b_cond(Cond::Ne, done)?;
                if fail == 0 {
                    self.emit_bsc_error_info(
                        seg,
                        BscReason::Badarg,
                        BscInfo::Type,
                        BscValue::Arg1,
                    )?;
                }
                self.code.b(error.expect("noninteger segment error"))?;
            }
        }
        self.code.bind(value_is_small)?;
        self.code.emit(|e| {
            if width == 64 {
                e.asr_imm(ARG8, src, 4)
            } else if offset >= 4 {
                e.bfi(ARG8, src, offset - 4, width + 4)
            } else if offset == 0 && u64::from(width) <= SMALL_BITS {
                e.bfxil(ARG8, src, 4, width)
            } else {
                e.asr_imm(TMP1, src, 4)?;
                e.bfi(ARG8, TMP1, offset, width)
            }
        })?;
        self.code.bind(done)?;
        Ok(())
    }
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:2195-2322, OTP-29.1.1.
    fn emit_bsc_store(
        &mut self,
        seg: BscSegment,
        bit_offset: i64,
        is_byte_aligned: bool,
        allocated_size: i64,
    ) -> Result<(), ModuleError> {
        let store = self.code.new_label();
        let done = self.code.new_label();
        let size = seg.effective_size;
        if seg.flags & BSF_LITTLE == 0 {
            self.code.emit(|e| e.rev64(ARG8, ARG8))?;
        } else {
            let complete_bytes = (size / 8 * 8) as u8;
            let partial = (size % 8) as u8;
            if size < 64 {
                self.code
                    .emit(|e| e.lsr_imm(ARG8, ARG8, (64 - size) as u8))?;
            }
            if partial != 0 {
                self.code.emit(|e| {
                    e.ubfx(TMP1, ARG8, complete_bytes, partial)?;
                    e.bfi(ARG8, TMP1, complete_bytes + 8 - partial, partial)
                })?;
            }
        }

        self.update_bin_state(ARG3, bit_offset, size, None)?;
        if !is_byte_aligned {
            if bit_offset < 0 {
                self.code.emit(|e| e.ands_imm(ARG3, ARG3, 7))?;
                self.code.b_cond(Cond::Eq, store)?;
            } else {
                self.code
                    .emit(|e| e.mov_const(ARG3, (bit_offset & 7) as u64))?;
            }
            self.code.emit(|e| e.mov_const(ARG4, size as u64))?;
            self.fragment_call(self.ga(GlobalLabels::StoreUnaligned))?;
            if bit_offset < 0 {
                self.code.b(done)?;
            }
        }
        self.code.bind(store)?;

        if bit_offset < 0 || is_byte_aligned {
            let mut num_bytes = (size + 7) / 8;
            let remaining_bits = allocated_size * 8 - bit_offset;
            match num_bytes {
                3 if bit_offset >= 0 && remaining_bits >= 32 => num_bytes = 4,
                5..=7 if bit_offset >= 0 && remaining_bits >= 64 => num_bytes = 8,
                _ => {}
            }
            self.code.emit(|e| {
                loop {
                    match num_bytes {
                        1 => e.strb_uoff(Gpr::w(7), TMP1, 0)?,
                        2 => e.strh_uoff(Gpr::w(7), TMP1, 0)?,
                        3 => {
                            e.strh_uoff(Gpr::w(7), TMP1, 0)?;
                            e.lsr_imm(ARG8, ARG8, 16)?;
                            e.strb_uoff(Gpr::w(7), TMP1, 2)?;
                        }
                        4 => e.str_uoff(Gpr::w(7), TMP1, 0)?,
                        5..=7 => {
                            e.str_post(Gpr::w(7), TMP1, 4)?;
                            e.lsr_imm(ARG8, ARG8, 32)?;
                        }
                        8 => {
                            e.str_uoff(ARG8, TMP1, 0)?;
                            num_bytes = 0;
                        }
                        _ => unreachable!("integer accumulator stores between one and eight bytes"),
                    }
                    num_bytes -= 4;
                    if num_bytes <= 0 {
                        break;
                    }
                }
                Ok(())
            })?;
        }
        self.code.bind(done)?;
        Ok(())
    }
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:2000-2115,2324-2457, OTP-29.1.1.
    fn emit_bsc_segment(
        &mut self,
        seg: BscSegment,
        fail: u32,
        error: Option<Label>,
        live: u32,
        is_byte_aligned: bool,
    ) -> Result<(), ModuleError> {
        match seg.type_ {
            BINARY => {
                let is_all = seg.effective_size < 0 && seg.size == ALL;
                let can_fail = !is_all || !self.bsc_compatible_unit(seg);
                let (target, info) = if is_all {
                    self.emit_bsc_binary_arguments(seg.src)?;
                    if can_fail {
                        self.code.emit(|e| e.mov_const(ARG4, seg.unit))?;
                        (raw::erts_bs_put_binary_all as *const (), BscInfo::Unit)
                    } else {
                        (raw::beam_jit_bs_put_binary_all as *const (), BscInfo::Unit)
                    }
                } else {
                    let size_is_static = seg.effective_size >= 0;
                    if size_is_static {
                        self.emit_bsc_binary_arguments(seg.src)?;
                        self.code
                            .emit(|e| e.mov_const(ARG4, seg.effective_size as u64))?;
                    } else {
                        self.emit_bsc_dynamic_size(seg.size, seg.unit)?;
                        self.emit_bsc_binary_arguments(seg.src)?;
                    }
                    (raw::erts_bs_put_binary as *const (), BscInfo::Depends)
                };
                emit_bs_runtime_call(self, addr(target), live as usize, Update::REDUCTIONS, &[])?;
                if can_fail {
                    if fail == 0 {
                        self.emit_bsc_error_info(seg, BscReason::Badarg, info, BscValue::Fvalue)?;
                    }
                    self.code
                        .cbz(ARG1, error.expect("binary segment write error"))?;
                }
            }
            FLOAT => {
                if seg.effective_size >= 0 {
                    self.code
                        .emit(|e| e.mov_const(ARG4, seg.effective_size as u64))?;
                } else {
                    self.emit_bsc_dynamic_size(seg.size, seg.unit)?;
                }
                self.emit_bsc_binary_arguments(seg.src)?;
                self.code.emit(|e| e.mov_const(ARG5, seg.flags))?;
                emit_bs_runtime_call(
                    self,
                    addr(raw::erts_bs_put_float as *const ()),
                    live as usize,
                    Update::NONE,
                    &[],
                )?;
                if fail == 0 {
                    self.emit_bsc_error_info(
                        seg,
                        BscReason::Badarg,
                        BscInfo::Fvalue,
                        BscValue::Arg1,
                    )?;
                }
                self.code
                    .cbnz(ARG1, error.expect("float segment write error"))?;
            }
            INTEGER => {
                if seg.effective_size >= 0 {
                    self.code
                        .emit(|e| e.mov_const(ARG3, seg.effective_size as u64))?;
                } else {
                    let size = self.source_reg_into(seg.size, TMP1)?;
                    self.code.emit(|e| e.lsr_imm(ARG3, size, 4))?;
                    if seg.unit.is_power_of_two() {
                        let shift = seg.unit.trailing_zeros() as u8;
                        if shift != 0 {
                            self.code.emit(|e| e.lsl_imm(ARG3, ARG3, shift))?;
                        }
                    } else {
                        self.code.emit(|e| {
                            e.mov_const(TMP1, seg.unit)?;
                            e.mul(ARG3, ARG3, TMP1)
                        })?;
                    }
                }
                if is_byte_aligned && seg.src.small_signed() == Some(0) {
                    self.set_zero(seg.effective_size)?;
                } else {
                    self.code.emit(|e| load_erl_bits_state(e, ARG1))?;
                    self.mov_arg_to_reg(ARG2, seg.src)?;
                    emit_bs_runtime_call(
                        self,
                        bsc_put_integer(seg.flags),
                        live as usize,
                        Update::NONE,
                        &[],
                    )?;
                    if !self.exact_type(seg.src, type_id::INTEGER) {
                        self.emit_bsc_put_failure(
                            seg,
                            fail,
                            error.expect("integer segment write error"),
                        )?;
                    }
                }
            }
            STRING => {
                self.code.emit(|e| load_erl_bits_state(e, ARG1))?;
                self.mov_arg_to_reg(
                    ARG2,
                    ArgVal::byte_ptr(seg.src.as_word().expect("string byte index")),
                )?;
                self.code
                    .emit(|e| e.mov_const(ARG3, seg.effective_size as u64 / 8))?;
                emit_bs_runtime_call(
                    self,
                    addr(raw::erts_bs_put_string as *const ()),
                    live as usize,
                    Update::NONE,
                    &[],
                )?;
            }
            UTF16 => {
                self.mov_arg_to_reg(ARG2, seg.src)?;
                self.code.emit(|e| {
                    e.mov_const(ARG3, seg.flags)?;
                    load_erl_bits_state(e, ARG1)
                })?;
                emit_bs_runtime_call(
                    self,
                    addr(raw::erts_bs_put_utf16 as *const ()),
                    live as usize,
                    Update::NONE,
                    &[],
                )?;
                self.emit_bsc_put_failure(seg, fail, error.expect("UTF-16 segment write error"))?;
            }
            UTF32 => {
                self.code.emit(|e| load_erl_bits_state(e, ARG1))?;
                self.mov_arg_to_reg(ARG2, seg.src)?;
                self.code.emit(|e| e.mov_const(ARG3, 32))?;
                emit_bs_runtime_call(
                    self,
                    bsc_put_integer(seg.flags),
                    live as usize,
                    Update::NONE,
                    &[],
                )?;
                self.emit_bsc_put_failure(seg, fail, error.expect("UTF-32 segment write error"))?;
            }
            _ => {
                return Err(ModuleError::InvalidOperand(
                    "invalid binary construction segment",
                ));
            }
        }
        Ok(())
    }

    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:2051-2059,2090-2097, OTP-29.1.1.
    fn emit_bsc_dynamic_size(&mut self, size: ArgVal, unit: u64) -> Result<(), ModuleError> {
        let size = self.source_reg_into(size, ARG4)?;
        self.code.emit(|e| e.asr_imm(ARG4, size, 4))?;
        if unit != 1 {
            self.code.emit(|e| {
                e.mov_const(TMP1, unit)?;
                e.mul(ARG4, ARG4, TMP1)
            })?;
        }
        Ok(())
    }

    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:2059-2062,2100-2102, OTP-29.1.1.
    fn emit_bsc_binary_arguments(&mut self, src: ArgVal) -> Result<(), ModuleError> {
        self.code.emit(|e| {
            load_erl_bits_state(e, ARG1)?;
            e.mov_reg(ARG2, C_P)
        })?;
        self.mov_arg_to_reg(ARG3, src)
    }

    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:2372-2383,2420-2426,2443-2452, OTP-29.1.1.
    fn emit_bsc_put_failure(
        &mut self,
        seg: BscSegment,
        fail: u32,
        error: Label,
    ) -> Result<(), ModuleError> {
        if fail == 0 {
            self.mov_arg_to_reg(ARG3, seg.src)?;
            self.emit_bsc_error_info(seg, BscReason::Badarg, BscInfo::Type, BscValue::Arg3)?;
        }
        self.code.cbz(ARG1, error)?;
        Ok(())
    }
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:1076-1122, OTP-29.1.1.
    // TMP1 is the address of the byte being written. The scheduler owns both the
    // base address and the advanced offset. Other argument registers are preserved.
    fn update_bin_state(
        &mut self,
        bin_offset: Gpr,
        bit_offset: i64,
        size: i64,
        size_reg: Option<Gpr>,
    ) -> Result<(), ModuleError> {
        let base = ERL_BITS_STATE_REF;
        let offset = base + 8;
        if bit_offset % 8 != 0 {
            self.code
                .emit(|e| e.ldp(TMP2, bin_offset, SCHEDULER_REGS, base as i16))?;
            if let Some(size_reg) = size_reg {
                self.code
                    .emit(|e| e.add_reg(TMP1, bin_offset, size_reg, Shift::Lsl, 0))?;
            } else {
                self.add(TMP1, bin_offset, size as u64)?;
            }
            self.code.emit(|e| {
                e.str_uoff(TMP1, SCHEDULER_REGS, offset)?;
                e.add_reg(TMP1, TMP2, bin_offset, Shift::Lsr, 3)
            })?;
        } else {
            self.code.emit(|e| e.ldr_uoff(TMP1, SCHEDULER_REGS, base))?;
            if let Some(size_reg) = size_reg {
                let new_offset = if bit_offset == 0 {
                    size_reg
                } else {
                    self.add(TMP2, size_reg, bit_offset as u64)?;
                    TMP2
                };
                self.code
                    .emit(|e| e.str_uoff(new_offset, SCHEDULER_REGS, offset))?;
            } else {
                self.code.emit(|e| {
                    e.mov_const(TMP2, (bit_offset + size) as u64)?;
                    e.str_uoff(TMP2, SCHEDULER_REGS, offset)
                })?;
            }
            if bit_offset != 0 {
                self.add(TMP1, TMP1, (bit_offset >> 3) as u64)?;
            }
        }
        Ok(())
    }
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:1127-1208, OTP-29.1.1.
    fn set_zero(&mut self, effective_size: i64) -> Result<(), ModuleError> {
        let store_units = self.code.new_label();
        let less_than_a_store_unit = self.code.new_label();
        self.update_bin_state(ARG2, -1, -1, Some(ARG3))?;

        let zero = Gpr::xzr();
        let zero32 = Gpr::wzr();
        let zero_vec = VecReg(31);
        let store_unit = if effective_size >= 256 {
            self.code.emit(|e| e.movi_d(zero_vec, 0))?;
            4
        } else if effective_size >= 128 {
            2
        } else {
            1
        };
        let unit_bits = store_unit * 64;
        if effective_size < i64::from(unit_bits) {
            self.code.emit(|e| e.cmp_imm(ARG3, unit_bits, false))?;
            self.code.b_cond(Cond::Lt, less_than_a_store_unit)?;
        }
        self.code.bind(store_units)?;
        self.code.emit(|e| {
            match store_unit {
                4 => e.stp_q_post(zero_vec, zero_vec, TMP1, 32)?,
                2 => e.stp_post(zero, zero, TMP1, 16)?,
                _ => e.str_post(zero, TMP1, 8)?,
            }
            e.sub_imm(ARG3, ARG3, unit_bits, false)?;
            e.cmp_imm(ARG3, unit_bits, false)
        })?;
        self.code.b_cond(Cond::Ge, store_units)?;
        self.code.bind(less_than_a_store_unit)?;
        if effective_size < 0 {
            let byte_loop = self.code.new_label();
            let done = self.code.new_label();
            self.code.cbz(ARG3, done)?;
            self.code.bind(byte_loop)?;
            self.code.emit(|e| {
                e.strb_post(zero32, TMP1, 1)?;
                e.subs_imm(ARG3, ARG3, 8, false)
            })?;
            self.code.b_cond(Cond::Gt, byte_loop)?;
            self.code.bind(done)?;
        } else if effective_size % i64::from(unit_bits) != 0 {
            self.code.emit(|e| {
                if store_unit == 4 && effective_size & 255 >= 128 {
                    e.stp_post(zero, zero, TMP1, 16)?;
                }
                if effective_size & 127 >= 64 {
                    e.str_post(zero, TMP1, 8)?;
                }
                if effective_size & 63 >= 32 {
                    e.str_post(zero32, TMP1, 4)?;
                }
                if effective_size & 31 >= 16 {
                    e.strh_post(zero32, TMP1, 2)?;
                }
                if effective_size & 15 >= 8 {
                    e.strb_post(zero32, TMP1, 1)?;
                }
                if effective_size & 7 > 0 {
                    e.strb_uoff(zero32, TMP1, 0)?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:1266-1354, OTP-29.1.1.
    fn emit_construct_utf8(
        &mut self,
        src: ArgVal,
        bit_offset: i64,
        is_byte_aligned: bool,
    ) -> Result<(), ModuleError> {
        let prepare_store = self.code.new_label();
        let store = self.code.new_label();
        let next = self.code.new_label();
        let src = self.source_reg_into(src, ARG1)?;
        self.code.emit(|e| {
            e.lsr_imm(ARG1, src, 4)?;
            e.mov_const(ARG4, 8)?;
            e.cmp_imm(ARG1, 0x80, false)
        })?;
        self.code.b_cond(Cond::Cc, prepare_store)?;
        self.fragment_call(self.ga(GlobalLabels::ConstructUtf8Shared))?;
        self.code.bind(prepare_store)?;
        self.update_bin_state(ARG3, bit_offset, -1, Some(ARG4))?;

        if !is_byte_aligned {
            self.code.emit(|e| e.ands_imm(TMP2, ARG3, 7))?;
            self.code.b_cond(Cond::Eq, store)?;
            self.code.emit(|e| {
                e.ldrb_uoff(Gpr::w(12), TMP1, 0)?;
                e.rev64(TMP4, ARG1)?;
                e.lsr_reg(TMP4, TMP4, TMP2)?;
                e.rev64(TMP4, TMP4)?;
                e.lsl_reg(TMP5, TMP5, TMP2)?;
                e.and_imm(TMP5, TMP5, !0xffu64)?;
                e.lsr_reg(TMP5, TMP5, TMP2)?;
                e.orr_reg(
                    ARG1,
                    TMP4,
                    Shifted {
                        reg: TMP5,
                        shift: Shift::Lsl,
                        amount: 0,
                    },
                )?;
                e.add_imm(ARG4, ARG4, 8, false)
            })?;
        }

        self.code.bind(store)?;
        if bit_offset % 32 == 0 {
            self.code.emit(|e| e.str_uoff(Gpr::w(0), TMP1, 0))?;
        } else {
            let do_store_1 = self.code.new_label();
            let do_store_2 = self.code.new_label();
            self.code.emit(|e| e.cmp_imm(ARG4, 8, false))?;
            self.code.b_cond(Cond::Ne, do_store_1)?;
            self.code.emit(|e| e.strb_uoff(Gpr::w(0), TMP1, 0))?;
            self.code.b(next)?;

            self.code.bind(do_store_1)?;
            self.code.emit(|e| e.cmp_imm(ARG4, 24, false))?;
            self.code.b_cond(Cond::Hi, do_store_2)?;
            self.code.emit(|e| {
                e.strh_uoff(Gpr::w(0), TMP1, 0)?;
                e.cmp_imm(ARG4, 16, false)
            })?;
            self.code.b_cond(Cond::Eq, next)?;
            self.code.emit(|e| {
                e.lsr_imm(ARG1, ARG1, 16)?;
                e.strb_uoff(Gpr::w(0), TMP1, 2)
            })?;
            self.code.b(next)?;

            self.code.bind(do_store_2)?;
            self.code.emit(|e| e.str_uoff(Gpr::w(0), TMP1, 0))?;
            if !is_byte_aligned {
                self.code.emit(|e| e.cmp_imm(ARG4, 32, false))?;
                self.code.b_cond(Cond::Eq, next)?;
                self.code.emit(|e| {
                    e.lsr_imm(ARG1, ARG1, 32)?;
                    e.strb_uoff(Gpr::w(0), TMP1, 4)
                })?;
            }
        }
        self.code.bind(next)?;
        Ok(())
    }
}
