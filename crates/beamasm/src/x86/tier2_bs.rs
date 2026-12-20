//! Beyond erts: x86-64 tier-2 emitters for binary matching.
//!
//! The instruction forms are BeamAsm's (`emit_i_bs_start_match3`, the actions of
//! `emit_i_bs_match_test_heap`, `emit_bs_get_tail`). The one difference is where the match
//! position lives: BeamAsm reads and advances `ErlSubBits.start` in every instruction; a region
//! keeps it in a value of its own, the context's *cursor*: the bit position itself, a raw word
//! that never enters a BEAM register (only `i_bs_get_position` makes it a small), written back
//! to the context only where the lowering commits it (`tier2/src/codegen/bs_cursor.rs`). The
//! emitters below read the position from the cursor and advance the cursor in place.
//!
//! Register use: `RET`, `ARG1`, `ARG2` and `TMP1` as scratch. The reads of `emit_read_bits`
//! need the position in rcx (the only variable shift count without BMI2); the value register
//! rcx is kept in `TMP1` around them, so no reading emitter writes a value register. The
//! emitters that build a sub-bitstring call `erts_build_sub_bitstring` (`Tier2Clobber::ALL`).
// Port of erts/emulator/beam/jit/x86/instr_bs.cpp (emit_i_bs_start_match3,
// emit_i_bs_match_test_heap, emit_bs_get_tail_shared, emit_i_bs_get_position,
// emit_bs_set_position), OTP-29.1.1.

use super::beam_asm::register::{
    ARG1, ARG2, ARG3, ARG4, ARG5, ARG6, C_P, HTOP, RET, RETB, RETD, TMP1,
};
use super::beam_asm::{Distance, TAG_PRIMARY_BOXED, Update, emit_boxed_val, process};
use super::beam_asm_module::BeamModuleAssembler;
use super::instr_bs::{
    BITSTRING_TAG_MASK, BSF_LITTLE, BSF_NATIVE, ERL_SUB_BITS_FLAG_MASK,
    ERL_SUB_BITS_FLAGS_MATCH_CONTEXT, HEADER_SUB_BITS, SUB_BITS_BASE_FLAGS, SUB_BITS_END,
    SUB_BITS_ORIG, SUB_BITS_START, TAG_PTR_MASK, boxed, header_heap_bits,
};
use super::rt::{addr, erts_build_sub_bitstring};
use super::tier2_core::{Tier2EmitStats, Tier2Fact, Tier2Loc, Tier2Operand, fits_i32};
use crate::common::bs::SMALL_BITS;
use arinsal_x64::buf::Label;
use arinsal_x64::enc::{self, CondCode, Gp, qword_ptr};

/// `_TAG_IMMED1_SIZE`.
const TAG_IMMED1_SIZE: i64 = 4;
/// `_TAG_IMMED1_SMALL`.
const TAG_IMMED1_SMALL: i64 = 0x0f;
/// `_TAG_PRIMARY_MASK`.
const TAG_PRIMARY_MASK: i64 = 0x3;

/// The largest segment, in bits, a cursor advances by one immediate (an imm32).
pub const TIER2_BS_MAX_IMM_BITS: u64 = i32::MAX as u64;

/// Whether `bits` of an integer segment always make a small (BeamAsm's `EXTRACT_INTEGER`
/// without the bignum branch, which a region does not build).
pub const fn tier2_bs_integer_is_small(bits: u64) -> bool {
    bits < SMALL_BITS
}

impl BeamModuleAssembler {
    /// The bit position of the cursor `cursor`: its register, else `scratch` loaded from its
    /// home.
    fn tier2_bs_position(&mut self, scratch: Gp, cursor: Tier2Operand) -> Gp {
        self.tier2_read_reg(cursor, scratch)
    }

    /// Advances the cursor at `cursor` by `bits`.
    fn tier2_bs_advance(&mut self, cursor: Tier2Loc, bits: u64) {
        if bits == 0 {
            return;
        }
        let imm = i64::try_from(bits).expect("segment size");
        debug_assert!(fits_i32(imm));
        match cursor {
            Tier2Loc::Reg(r) => self.asm.emit(|e| e.add_ri(r, imm)),
            Tier2Loc::Home(h) => self.asm.emit(|e| e.add_mi(h.mem(8), imm)),
        }
    }

    /// Jumps to `fail` unless `bits` more bits fit between the position in `pos` and the
    /// context's end (`ctx` holds the context). Clobbers RET.
    fn tier2_bs_check_room(&mut self, ctx: Gp, pos: Gp, bits: u64, fail: Label) {
        let disp = i32::try_from(bits).expect("segment size");
        self.asm.emit(|e| e.lea(RET, qword_ptr(pos, disp)));
        self.asm.emit(|e| e.cmp_rm(RET, boxed(ctx, SUB_BITS_END)));
        self.asm.jcc(CondCode::A, fail);
    }

    /// `ctx`'s binary base (`base_flags` without the flag bits) in `dst`, which may be the
    /// register holding `ctx`.
    fn tier2_bs_base(&mut self, dst: Gp, ctx: Gp) {
        self.asm
            .emit(|e| e.mov_rm(dst, boxed(ctx, SUB_BITS_BASE_FLAGS)));
        self.asm.emit(|e| e.and_ri(dst, !ERL_SUB_BITS_FLAG_MASK));
    }

    /// The cursor of the context `ctx` defined in the region: `dst := ctx.start`.
    pub fn emit_tier2_bs_cursor_load(&mut self, dst: Tier2Loc, ctx: Tier2Operand) {
        let c = self.tier2_read_reg(ctx, ARG1);
        let r = match dst {
            Tier2Loc::Reg(r) => r,
            Tier2Loc::Home(_) => RET,
        };
        self.asm.emit(|e| e.mov_rm(r, boxed(c, SUB_BITS_START)));
        self.tier2_store(dst, r);
    }

    /// Writes the cursor back to the context: `ctx.start := cursor`.
    pub fn emit_tier2_bs_cursor_commit(&mut self, ctx: Tier2Operand, cursor: Tier2Operand) {
        let c = self.tier2_read_reg(ctx, ARG1);
        let p = self.tier2_bs_position(RET, cursor);
        self.asm.emit(|e| e.mov_mr(boxed(c, SUB_BITS_START), p));
    }

    /// Writes the cursor's value `delta` bits back to the context: `ctx.start := cursor - delta`,
    /// the position at the re-execution point an exit stub returns to. Runs in an exit stub, where
    /// any value register may hold a value the stub still moves: writes only `TMP1` and `xmm0`.
    pub fn emit_tier2_bs_cursor_commit_at(
        &mut self,
        ctx: Tier2Operand,
        cursor: Tier2Operand,
        delta: i64,
    ) {
        // TMP1 := cursor - delta.
        self.tier2_load_reg(TMP1, cursor);
        let mut left = delta;
        while left != 0 {
            let step = left.clamp(-i64::from(i32::MAX), i64::from(i32::MAX));
            let d = i32::try_from(-step).expect("clamped");
            self.asm.emit(|e| e.lea(TMP1, qword_ptr(TMP1, d)));
            left -= step;
        }
        match ctx {
            Tier2Operand::Reg(c) => {
                self.asm.emit(|e| e.mov_mr(boxed(c, SUB_BITS_START), TMP1));
            }
            _ => {
                let x0 = enc::Xmm(0);
                self.asm.emit(|e| e.movq_xr(x0, TMP1));
                self.tier2_load_reg(TMP1, ctx);
                self.asm
                    .emit(|e| e.movq_mx(boxed(TMP1, SUB_BITS_START), x0));
            }
        }
    }

    /// Reads the cursor back from the context after an instruction the region runs through its
    /// baseline emitter: the commit before it wrote `ctx.start := cursor - delta`, and a collection
    /// inside it moves the context but keeps its position, so `dst := ctx.start + delta` is the
    /// cursor the region had. Writes only `dst` and `TMP1`.
    pub fn emit_tier2_bs_cursor_reload(&mut self, dst: Tier2Loc, ctx: Tier2Operand, delta: i64) {
        let c = self.tier2_read_reg(ctx, TMP1);
        let r = match dst {
            Tier2Loc::Reg(r) => r,
            Tier2Loc::Home(_) => TMP1,
        };
        self.asm.emit(|e| e.mov_rm(r, boxed(c, SUB_BITS_START)));
        let mut left = delta;
        while left != 0 {
            let step = left.clamp(-i64::from(i32::MAX), i64::from(i32::MAX));
            let d = i32::try_from(step).expect("clamped");
            self.asm.emit(|e| e.lea(r, qword_ptr(r, d)));
            left -= step;
        }
        self.tier2_store(dst, r);
    }

    /// `i_bs_get_position`: the cursor as a small, `dst := cursor << 4 | 15`.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp (emit_i_bs_get_position), OTP-29.1.1.
    pub fn emit_tier2_bs_get_position(&mut self, dst: Tier2Loc, cursor: Tier2Operand) {
        self.tier2_load_reg(RET, cursor);
        self.asm.emit(|e| e.shl_ri(RET, TAG_IMMED1_SIZE));
        self.asm.emit(|e| e.or_ri(RET, TAG_IMMED1_SMALL));
        self.tier2_store(dst, RET);
    }

    /// `bs_set_position` to a small position: `cursor := pos >> 4`.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp (emit_bs_set_position), OTP-29.1.1.
    pub fn emit_tier2_bs_set_position(&mut self, cursor: Tier2Loc, pos: Tier2Operand) {
        self.tier2_load_reg(RET, pos);
        self.asm.emit(|e| e.shr_ri(RET, TAG_IMMED1_SIZE));
        self.tier2_store(cursor, RET);
    }

    /// `i_bs_start_match3` of a match context: `dst := src`. A `fail` label is given when
    /// `src` may be no bitstring. Any other bitstring jumps to `new_ctx`, the exit to the
    /// re-execution point: the baseline `bs_start_match3` builds the new context (its size is
    /// known only on that path, and a region adds to `HTOP` only amounts it knows when it emits
    /// them).
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp (emit_i_bs_start_match3), OTP-29.1.1.
    pub fn emit_tier2_bs_start_match(
        &mut self,
        dst: Tier2Loc,
        src: Tier2Operand,
        src_fact: Tier2Fact,
        fail: Option<Label>,
        new_ctx: Label,
        stats: &mut Tier2EmitStats,
    ) {
        let s = self.tier2_read_reg(src, ARG2);
        if let Some(fail) = fail {
            self.tier2_is_boxed(fail, src_fact, s, Distance::Long, stats);
        }
        // Boxed terms have at least one word past the header, so base_flags is loaded
        // together with the thing word speculatively.
        self.asm
            .emit(|e| e.mov_rm(RETD, emit_boxed_val(s, SUB_BITS_BASE_FLAGS, 4)));
        self.asm.emit(|e| e.and_ri(RETD, ERL_SUB_BITS_FLAG_MASK));
        self.asm
            .emit(|e| e.xor_ri(RETD, HEADER_SUB_BITS | ERL_SUB_BITS_FLAGS_MATCH_CONTEXT));
        self.asm.emit(|e| e.xor_rm(RETD, emit_boxed_val(s, 0, 4)));
        if let Some(fail) = fail {
            let is_ctx = self.asm.new_label();
            self.asm.jcc(CondCode::E, is_ctx);
            // RETd holds the thing word and the flag bits that differ; a bitstring has all
            // bits within the bitstring mask zero.
            self.asm
                .emit(|e| e.and_ri(RETD, BITSTRING_TAG_MASK & !TAG_PRIMARY_MASK));
            self.asm.jcc(CondCode::NE, fail);
            self.asm.jmp(new_ctx);
            self.asm.bind(is_ctx);
        } else {
            self.asm.jcc(CondCode::NE, new_ctx);
        }
        let s = Tier2Operand::Reg(s);
        self.emit_tier2_move(dst, s);
    }

    /// `{ensure_at_least, Bits, Unit}`: at least `bits` remain after the cursor and the rest
    /// beyond them is a multiple of `unit` (a power of two), else `fail`.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp (emit_i_bs_match_test_heap,
    // BsmSegment::action::ENSURE_AT_LEAST), OTP-29.1.1.
    pub fn emit_tier2_bs_ensure_at_least(
        &mut self,
        ctx: Tier2Operand,
        cursor: Tier2Operand,
        bits: u64,
        unit: u64,
        fail: Label,
    ) {
        debug_assert!(unit.is_power_of_two() && unit <= 256);
        let c = self.tier2_read_reg(ctx, ARG1);
        let p = self.tier2_bs_position(ARG2, cursor);
        if unit == 1 {
            self.tier2_bs_check_room(c, p, bits, fail);
            return;
        }
        self.asm.emit(|e| e.mov_rm(RET, boxed(c, SUB_BITS_END)));
        self.asm.emit(|e| e.sub_rr(RET, p));
        if bits != 0 {
            self.tier2_cmp_reg_imm(RET, bits, TMP1);
            self.asm.jcc(CondCode::L, fail);
        }
        if !bits.is_multiple_of(unit) {
            self.tier2_sub_reg_imm(RET, bits, TMP1);
        }
        self.asm.emit(|e| e.test_ri(RETB, (unit - 1) as i64));
        self.asm.jcc(CondCode::NE, fail);
    }

    /// `{ensure_exactly, Bits}`: exactly `bits` remain after the cursor, else `fail`.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp (emit_i_bs_match_test_heap,
    // BsmSegment::action::ENSURE_EXACTLY), OTP-29.1.1.
    pub fn emit_tier2_bs_ensure_exactly(
        &mut self,
        ctx: Tier2Operand,
        cursor: Tier2Operand,
        bits: u64,
        fail: Label,
    ) {
        let c = self.tier2_read_reg(ctx, ARG1);
        let p = self.tier2_bs_position(ARG2, cursor);
        self.asm.emit(|e| e.mov_rm(RET, boxed(c, SUB_BITS_END)));
        self.asm.emit(|e| e.sub_rr(RET, p));
        if bits != 0 {
            self.tier2_cmp_reg_imm(RET, bits, TMP1);
        }
        self.asm.jcc(CondCode::NE, fail);
    }

    /// Jumps to `check`, when given, unless `bits` more bits fit after the cursor (before any
    /// register is written, so a fail edge or exit reads every value register unchanged).
    fn tier2_bs_room(
        &mut self,
        ctx: Tier2Operand,
        cursor: Tier2Operand,
        bits: u64,
        check: Option<Label>,
    ) {
        if let Some(fail) = check {
            let c = self.tier2_read_reg(ctx, ARG1);
            let p = self.tier2_bs_position(ARG2, cursor);
            self.tier2_bs_check_room(c, p, bits, fail);
        }
    }

    /// Starts a read: the binary base in `ARG1` and the position in rcx (the shift count of
    /// `emit_read_bits`), whose value register is kept in `TMP1` until
    /// [`Self::tier2_bs_end_read`].
    fn tier2_bs_begin_read(&mut self, ctx: Tier2Operand, cursor: Tier2Operand) {
        self.tier2_load_reg(ARG1, ctx);
        self.asm.emit(|e| e.mov_rr(TMP1, enc::RCX));
        self.tier2_load_reg(enc::RCX, cursor);
        self.tier2_bs_base(ARG1, ARG1);
    }

    /// Restores the value register rcx after a read.
    fn tier2_bs_end_read(&mut self) {
        self.asm.emit(|e| e.mov_rr(enc::RCX, TMP1));
    }

    /// Reads `bits` (1 to 64) at the cursor into the most significant bits of `ARG2`
    /// (`READ`). Clobbers `ARG1` and RET.
    fn tier2_bs_read(&mut self, ctx: Tier2Operand, cursor: Tier2Operand, bits: u64) {
        self.tier2_bs_begin_read(ctx, cursor);
        self.emit_read_bits(bits, ARG1, enc::RCX, ARG2);
        self.tier2_bs_end_read();
    }

    /// Reads a proved-in-bounds group into `ARG2` and advances the cursor once. Extraction
    /// keeps the remaining bit window in `ARG2`, which stays reserved for the whole group.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:3267 (emit_i_bs_match_test_heap), OTP-29.1.1.
    pub fn emit_tier2_bs_integer_read(&mut self, ctx: Tier2Operand, cursor: Tier2Loc, bits: u64) {
        if bits != 0 {
            self.tier2_bs_read(ctx, cursor_operand(cursor), bits);
            self.tier2_bs_advance(cursor, bits);
        }
    }

    /// Extracts an integer from the high bits of the group's window in `ARG2`.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:3301 (emit_i_bs_match_test_heap), OTP-29.1.1.
    pub fn emit_tier2_bs_integer_extract(
        &mut self,
        dst: Tier2Loc,
        bits: u64,
        flags: u64,
        last: bool,
    ) {
        debug_assert!(tier2_bs_integer_is_small(bits));
        let flags = if flags & BSF_NATIVE != 0 {
            (flags & !BSF_NATIVE) | BSF_LITTLE
        } else {
            flags
        };
        if bits == 0 {
            self.emit_tier2_move(dst, Tier2Operand::Immed(TAG_IMMED1_SMALL as u64));
        } else if last && flags == 0 {
            self.asm
                .emit(|e| e.shr_ri(ARG2, 64 - bits as i64 - TAG_IMMED1_SIZE));
            self.asm.emit(|e| e.or_ri(ARG2, TAG_IMMED1_SMALL));
            self.tier2_store(dst, ARG2);
        } else {
            self.emit_extract_integer_ret(ARG2, ARG1, flags, bits);
            self.tier2_store(dst, RET);
            if !last {
                self.asm.emit(|e| e.shl_ri(ARG2, bits as i64));
            }
        }
    }

    /// An integer segment of `bits` (below `SMALL_BITS`) at the cursor into `dst`, advancing
    /// the cursor; `check` is the fail label of a segment whose room is not yet proved.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp (emit_i_bs_match_test_heap,
    // BsmSegment::action::READ_INTEGER / READ + EXTRACT_INTEGER), OTP-29.1.1.
    pub fn emit_tier2_bs_get_integer(
        &mut self,
        dst: Tier2Loc,
        ctx: Tier2Operand,
        cursor: Tier2Loc,
        bits: u64,
        flags: u64,
        check: Option<Label>,
    ) {
        debug_assert!(tier2_bs_integer_is_small(bits));
        let mut flags = flags;
        if flags & BSF_NATIVE != 0 {
            flags &= !BSF_NATIVE;
            flags |= BSF_LITTLE;
        }
        let cur = cursor_operand(cursor);
        self.tier2_bs_room(ctx, cur, bits, check);
        if bits == 0 {
            self.asm.mov_imm(RET, TAG_IMMED1_SMALL as u64);
        } else if matches!(bits, 8 | 16 | 32) {
            self.tier2_bs_begin_read(ctx, cur);
            self.emit_read_integer_ret(ARG1, enc::RCX, ARG2, flags, bits);
            self.tier2_bs_end_read();
        } else {
            self.tier2_bs_read(ctx, cur, bits);
            self.emit_extract_integer_ret(ARG2, ARG1, flags, bits);
        }
        self.tier2_bs_advance(cursor, bits);
        self.tier2_store(dst, RET);
    }

    /// A binary segment of `bits` (at most 64) at the cursor, built as a heap bitstring at
    /// `HTOP + pending` (`erts_extracted_bitstring_size` words), advancing the cursor.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp (emit_i_bs_match_test_heap,
    // BsmSegment::action::READ + EXTRACT_BITSTRING; emit_extract_bitstring), OTP-29.1.1.
    pub fn emit_tier2_bs_get_small_bitstring(
        &mut self,
        dst: Tier2Loc,
        ctx: Tier2Operand,
        cursor: Tier2Loc,
        bits: u64,
        pending: i32,
        check: Option<Label>,
    ) {
        debug_assert!(bits <= 64);
        let cur = cursor_operand(cursor);
        self.tier2_bs_room(ctx, cur, bits, check);
        if bits > 0 {
            self.tier2_bs_read(ctx, cur, bits);
        }
        let hp = |off: i32| qword_ptr(HTOP, pending + off);
        let header = header_heap_bits(bits);
        self.asm.emit(|e| e.mov_mi(hp(0), header));
        self.asm.emit(|e| e.mov_mi(hp(8), bits as i64));
        if bits > 0 {
            self.asm.emit(|e| e.bswap(ARG2));
            self.asm.emit(|e| e.mov_mr(hp(16), ARG2));
        }
        self.asm
            .emit(|e| e.lea(RET, hp(i32::from(TAG_PRIMARY_BOXED))));
        self.tier2_bs_advance(cursor, bits);
        self.tier2_store(dst, RET);
    }

    /// A segment of `bits` (more than 64) of the context at the cursor, built by
    /// `erts_build_sub_bitstring` at `HTOP + pending` (the call allocates from `c_p->htop`, set
    /// there; the `erts_extracted_bitstring_size` words join the region's pending bytes and
    /// `HTOP` stays where it is); advances the cursor. The call writes every value register;
    /// `cursor` is in its home.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp (emit_i_bs_match_test_heap,
    // BsmSegment::action::GET_BITSTRING), OTP-29.1.1.
    pub fn emit_tier2_bs_get_sub_bitstring(
        &mut self,
        dst: Tier2Loc,
        ctx: Tier2Operand,
        cursor: Tier2Loc,
        bits: u64,
        pending: i32,
        check: Option<Label>,
    ) {
        let cur = cursor_operand(cursor);
        self.tier2_load_reg(RET, ctx);
        self.tier2_load_reg(ARG5, cur);
        if let Some(fail) = check {
            self.asm.emit(|e| e.mov_rr(TMP1, RET));
            self.tier2_bs_check_room(TMP1, ARG5, bits, fail);
            self.asm.emit(|e| e.mov_rr(RET, TMP1));
        }
        self.asm.emit(|e| e.mov_rm(ARG2, boxed(RET, SUB_BITS_ORIG)));
        self.asm.emit(|e| e.mov_rr(ARG3, ARG2));
        // ARG2 = tag bits of orig, ARG3 = orig without tag bits.
        self.asm.emit(|e| e.and_ri(ARG2, TAG_PTR_MASK));
        self.asm.emit(|e| e.and_ri(ARG3, !TAG_PTR_MASK));
        self.tier2_bs_base(ARG4, RET);
        self.asm.mov_imm(ARG6, bits);
        // The term goes at HTOP + pending; the region's HTOP register stays where it is.
        self.asm.emit(|e| e.lea(ARG1, qword_ptr(HTOP, pending)));
        self.asm
            .emit(|e| e.mov_mr(qword_ptr(C_P, process::HTOP), ARG1));
        self.asm
            .emit(|e| e.lea(ARG1, qword_ptr(C_P, process::HTOP)));
        self.asm.emit_enter_runtime(Update::NONE);
        self.asm
            .runtime_call(addr(erts_build_sub_bitstring as *const ()));
        self.asm.emit_leave_runtime(Update::NONE);
        self.tier2_bs_advance(cursor, bits);
        self.tier2_store(dst, RET);
    }

    /// `{skip, Bits}` / `i_bs_skip_bits2` of a constant size: advances the cursor, after a room
    /// check failing to `check` when one is given.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp (emit_bs_skip_bits,
    // BsmSegment::action::SKIP), OTP-29.1.1.
    pub fn emit_tier2_bs_skip(
        &mut self,
        ctx: Tier2Operand,
        cursor: Tier2Loc,
        bits: u64,
        check: Option<Label>,
    ) {
        self.tier2_bs_room(ctx, cursor_operand(cursor), bits, check);
        self.tier2_bs_advance(cursor, bits);
    }

    /// `{'=:=', Live, Bits, Value}`: the `bits` (at most 64) at the cursor equal `value`, else
    /// `fail`; advances the cursor.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp (emit_i_bs_match_test_heap,
    // BsmSegment::action::READ + EQ), OTP-29.1.1.
    pub fn emit_tier2_bs_match_eq(
        &mut self,
        ctx: Tier2Operand,
        cursor: Tier2Loc,
        bits: u64,
        value: u64,
        fail: Label,
    ) {
        debug_assert!(bits <= 64);
        if bits > 0 {
            self.tier2_bs_read(ctx, cursor_operand(cursor), bits);
            if bits != 64 {
                self.asm.emit(|e| e.shr_ri(ARG2, (64 - bits) as i64));
            }
            self.tier2_cmp_reg_imm(ARG2, value, RET);
            self.asm.jcc(CondCode::NE, fail);
        }
        self.tier2_bs_advance(cursor, bits);
    }
}

/// The cursor location as an operand.
fn cursor_operand(cursor: Tier2Loc) -> Tier2Operand {
    match cursor {
        Tier2Loc::Reg(r) => Tier2Operand::Reg(r),
        Tier2Loc::Home(h) => Tier2Operand::Home(h),
    }
}
