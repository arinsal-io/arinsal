//! Beyond erts: AArch64 tier-2 emitters for binary matching, the arm side of
//! `x86/tier2_bs.rs`.
//!
//! The instruction forms are BeamAsm's (`emit_i_bs_start_match3`, the actions of
//! `emit_i_bs_match_test_heap`). The one difference is where the match position lives:
//! BeamAsm reads and advances `ErlSubBits.start` in every instruction; a region keeps it in a
//! value of its own, the context's *cursor*: the bit position itself, a raw word that never
//! enters a BEAM register (only `i_bs_get_position` makes it a small), written back to the
//! context only where the lowering commits it. The emitters below read the position from the
//! cursor and advance the cursor in place.
//!
//! A read leaves its bits in the most significant bits of `ARG2` (`emit_read_bits`), and an
//! extraction takes the top bits of that window and shifts the rest up, so every segment
//! sits where erts' first segment after a read sits (`offset_in_bitdata == 64 - bits`).
//!
//! Register use: `ARG1`..`ARG3` (x0..x2), `TMP1`, `TMP2` and `SUPER_TMP` as scratch; no
//! reading emitter writes another value register. The emitter that builds a sub-bitstring
//! calls `erts_build_sub_bitstring` (`Tier2Clobber::ALL`).
// Anchors: erts/emulator/beam/jit/arm/instr_bs.cpp (emit_i_bs_start_match3,
// emit_i_bs_match_test_heap, emit_read_bits, emit_extract_integer, emit_extract_bitstring,
// emit_i_bs_get_position, emit_bs_set_position), OTP-29.1.1.

use arinsal_a64::enc::{Cond, Gpr, Shift};

use super::beam_asm::{C_P, SUPER_TMP, TMP1, TMP2};
use super::module::BeamModuleAssembler;
use super::tier2_core::{
    ARG1, ARG2, ARG3, HEADER_ARITY_OFFS, HEADER_SUB_BITS, HomeLoc, Label, TAG_HEADER_HEAP_BITS,
    TAG_IMMED1_SIZE, TAG_IMMED1_SMALL, TAG_PRIMARY_BOXED, Tier2EmitStats, Tier2Fact, Tier2Loc,
    Tier2Operand,
};
use crate::common::bs::{ERL_ONHEAP_BITS_LIMIT, SMALL_BITS, heap_bits_size};
use crate::common::process;
use crate::rt::addr;
use crate::{Update, emit_enter_runtime, emit_leave_runtime};

/// `BSF_LITTLE`, `BSF_SIGNED`, `BSF_NATIVE` (erts/emulator/beam/erl_bits.h).
const BSF_LITTLE: u64 = 2;
const BSF_SIGNED: u64 = 4;
const BSF_NATIVE: u64 = 16;
/// `emit_boxed_val(ctx, offsetof(ErlSubBits, field))`: the tagged pointer minus
/// `TAG_PRIMARY_BOXED`. `ErlSubBits` is `{thing_word, base_flags, start, end, orig}`.
const SUB_BITS_BASE_FLAGS: i16 = 8 - 2;
const SUB_BITS_START: i16 = 16 - 2;
const SUB_BITS_END: i16 = 24 - 2;
const SUB_BITS_ORIG: i16 = 32 - 2;
/// `ERL_SUB_BITS_FLAG_MASK`, `ERL_SUB_BITS_FLAGS_MATCH_CONTEXT` (erl_bits.h).
const ERL_SUB_BITS_FLAG_MASK: u64 = 3;
const ERL_SUB_BITS_FLAGS_MATCH_CONTEXT: u64 = 1;
/// `TAG_PTR_MASK__` (erl_bits.h).
const TAG_PTR_MASK: u64 = 7;
/// The largest byte offset of `stp Xt1, Xt2, [Xn, #imm]` (a signed 7-bit word count).
const STP_MAX_OFFSET: u32 = 504;

/// The largest segment, in bits, a cursor advances by one immediate. The shared lowering
/// takes the same decisions on both targets; `add` splits any amount (`SUPER_TMP` beyond 24
/// bits).
pub const TIER2_BS_MAX_IMM_BITS: u64 = i32::MAX as u64;

/// Whether `bits` of an integer segment always make a small (BeamAsm's `EXTRACT_INTEGER`
/// without the bignum branch, which a region does not build).
pub const fn tier2_bs_integer_is_small(bits: u64) -> bool {
    bits < SMALL_BITS
}

impl BeamModuleAssembler {
    /// The register a result for `dst` is computed in: its value or register-backed home
    /// register, else `scratch` (stored by [`Self::tier2_store`]).
    fn tier2_bs_dst_reg(dst: Tier2Loc, scratch: Gpr) -> Gpr {
        match dst {
            Tier2Loc::Reg(r) => r,
            Tier2Loc::Home(h) => match h.loc() {
                HomeLoc::Reg(r) => r,
                HomeLoc::Mem(..) => scratch,
            },
        }
    }

    /// Advances the cursor at `cursor` by `bits`. Writes only the cursor, `TMP2` and
    /// `SUPER_TMP`.
    fn tier2_bs_advance(&mut self, cursor: Tier2Loc, bits: u64) {
        if bits == 0 {
            return;
        }
        debug_assert!(bits <= TIER2_BS_MAX_IMM_BITS);
        let home = match cursor {
            Tier2Loc::Reg(r) => HomeLoc::Reg(r),
            Tier2Loc::Home(h) => h.loc(),
        };
        match home {
            HomeLoc::Reg(r) => self.add(r, r, bits),
            HomeLoc::Mem(base, offset) => {
                self.code.emit(|e| e.ldr_uoff(TMP2, base, offset));
                self.add(TMP2, TMP2, bits);
                self.code.emit(|e| e.str_uoff(TMP2, base, offset));
            }
        }
    }

    /// Branches to `fail` unless `bits` more bits fit between the position in `pos` and the
    /// context's end (`ctx` holds the context, which may be `TMP1`; `pos` is not `TMP2`).
    /// Writes `TMP1` and `TMP2`.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp (emit_i_bs_match_test_heap,
    // BsmSegment::action::ENSURE_AT_LEAST), OTP-29.1.1.
    fn tier2_bs_check_room(&mut self, ctx: Gpr, pos: Gpr, bits: u64, fail: Label) {
        debug_assert!(pos != TMP2);
        self.code.emit(|e| e.ldur(TMP2, ctx, SUB_BITS_END));
        self.add(TMP1, pos, bits);
        self.code.emit(|e| e.cmp_reg(TMP1, TMP2, Shift::Lsl, 0));
        self.code.b_cond(Cond::Hi, fail);
    }

    /// `ctx`'s binary base (`base_flags` without the flag bits) in `dst`, which may be the
    /// register holding `ctx`.
    fn tier2_bs_base(&mut self, dst: Gpr, ctx: Gpr) {
        self.code.emit(|e| {
            e.ldur(dst, ctx, SUB_BITS_BASE_FLAGS)?;
            e.and_imm(dst, dst, !ERL_SUB_BITS_FLAG_MASK)
        });
    }

    /// The cursor of the context `ctx` defined in the region: `dst := ctx.start`.
    pub fn emit_tier2_bs_cursor_load(&mut self, dst: Tier2Loc, ctx: Tier2Operand) {
        let c = self.tier2_read_reg(ctx, ARG1);
        let r = Self::tier2_bs_dst_reg(dst, TMP1);
        self.code.emit(|e| e.ldur(r, c, SUB_BITS_START));
        self.tier2_store(dst, r);
    }

    /// Writes the cursor back to the context: `ctx.start := cursor`.
    pub fn emit_tier2_bs_cursor_commit(&mut self, ctx: Tier2Operand, cursor: Tier2Operand) {
        let c = self.tier2_read_reg(ctx, TMP1);
        let p = self.tier2_read_reg(cursor, TMP2);
        self.code.emit(|e| e.stur(p, c, SUB_BITS_START));
    }

    /// Writes the cursor's value `delta` bits back to the context: `ctx.start := cursor -
    /// delta`, the position at the re-execution point an exit stub returns to. Runs in an
    /// exit stub, where any value register may hold a value the stub still moves: writes only
    /// `TMP1`, `TMP2` and (for a delta beyond 24 bits) `SUPER_TMP`.
    pub fn emit_tier2_bs_cursor_commit_at(
        &mut self,
        ctx: Tier2Operand,
        cursor: Tier2Operand,
        delta: i64,
    ) {
        self.tier2_load_reg(TMP1, cursor);
        self.sub_signed(TMP1, TMP1, delta);
        let c = self.tier2_read_reg(ctx, TMP2);
        self.code.emit(|e| e.stur(TMP1, c, SUB_BITS_START));
    }

    /// Reads the cursor back from the context after an instruction the region runs through
    /// its baseline emitter: the commit before it wrote `ctx.start := cursor - delta`, and a
    /// collection inside it moves the context but keeps its position, so `dst := ctx.start +
    /// delta` is the cursor the region had. Writes only `dst`, `TMP1` and (for a delta beyond
    /// 24 bits) `SUPER_TMP`.
    pub fn emit_tier2_bs_cursor_reload(&mut self, dst: Tier2Loc, ctx: Tier2Operand, delta: i64) {
        let c = self.tier2_read_reg(ctx, TMP1);
        let r = Self::tier2_bs_dst_reg(dst, TMP1);
        self.code.emit(|e| e.ldur(r, c, SUB_BITS_START));
        if delta >= 0 {
            self.add(r, r, delta.unsigned_abs());
        } else {
            self.sub_signed(r, r, delta.wrapping_neg());
        }
        self.tier2_store(dst, r);
    }

    /// `i_bs_get_position`: the cursor as a small, `dst := cursor << 4 | 15`.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp (emit_i_bs_get_position), OTP-29.1.1.
    pub fn emit_tier2_bs_get_position(&mut self, dst: Tier2Loc, cursor: Tier2Operand) {
        let p = self.tier2_read_reg(cursor, TMP1);
        let r = Self::tier2_bs_dst_reg(dst, TMP1);
        self.code.emit(|e| {
            e.lsl_imm(r, p, TAG_IMMED1_SIZE as u8)?;
            e.orr_imm(r, r, TAG_IMMED1_SMALL)
        });
        self.tier2_store(dst, r);
    }

    /// `bs_set_position` to a small position: `cursor := pos >> 4`.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp (emit_bs_set_position), OTP-29.1.1.
    pub fn emit_tier2_bs_set_position(&mut self, cursor: Tier2Loc, pos: Tier2Operand) {
        let p = self.tier2_read_reg(pos, TMP1);
        let r = Self::tier2_bs_dst_reg(cursor, TMP1);
        self.code.emit(|e| e.lsr_imm(r, p, TAG_IMMED1_SIZE as u8));
        self.tier2_store(cursor, r);
    }

    /// `i_bs_start_match3` of a match context: `dst := src`. A `fail` label is given when
    /// `src` may be no bitstring. Any other bitstring jumps to `new_ctx`, the exit to the
    /// re-execution point: the baseline `bs_start_match3` builds the new context (its size is
    /// known only on that path, and a region adds to `HTOP` only amounts it knows when it emits
    /// them).
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp (emit_i_bs_start_match3), OTP-29.1.1.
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
            self.tier2_is_boxed(fail, src_fact, s, stats);
        }
        // Boxed terms have at least one word past the header, so base_flags is loaded
        // together with the thing word speculatively; the sub-bits flags go into the
        // header's low bits, compared with a match context's.
        self.code.emit(|e| {
            e.and_imm(TMP1, s, !TAG_PTR_MASK)?;
            e.ldp(TMP2, TMP1, TMP1, 0)?;
            e.bfi(TMP2, TMP1, 0, 2)?;
            e.cmp_imm(
                TMP2,
                (HEADER_SUB_BITS | ERL_SUB_BITS_FLAGS_MATCH_CONTEXT) as u16,
                false,
            )
        });
        if let Some(fail) = fail {
            let is_ctx = self.code.new_label();
            self.code.b_cond(Cond::Eq, is_ctx);
            // Every bitstring header (heap or sub) has 0x20 in bits 3..5.
            self.code.emit(|e| {
                e.and_imm(TMP2, TMP2, 0x38)?;
                e.cmp_imm(TMP2, TAG_HEADER_HEAP_BITS as u16, false)
            });
            self.code.b_cond(Cond::Ne, fail);
            self.code.b(new_ctx);
            self.code.bind(is_ctx);
        } else {
            self.code.b_cond(Cond::Ne, new_ctx);
        }
        self.emit_tier2_move(dst, Tier2Operand::Reg(s));
    }

    /// `{ensure_at_least, Bits, Unit}`: at least `bits` remain after the cursor and the rest
    /// beyond them is a multiple of `unit` (a power of two), else `fail`.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp (emit_i_bs_match_test_heap,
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
        let p = self.tier2_read_reg(cursor, ARG2);
        if unit == 1 {
            self.tier2_bs_check_room(c, p, bits, fail);
            return;
        }
        let bits = i64::try_from(bits).expect("segment size");
        self.code.emit(|e| {
            e.ldur(TMP1, c, SUB_BITS_END)?;
            e.sub_reg(TMP1, TMP1, p, Shift::Lsl, 0)
        });
        if bits != 0 {
            self.cmp_signed(TMP1, bits);
            self.code.b_cond(Cond::Cc, fail);
        }
        if bits % unit as i64 != 0 {
            self.sub_signed(TMP1, TMP1, bits);
        }
        self.code.emit(|e| e.tst_imm(TMP1, unit - 1));
        self.code.b_cond(Cond::Ne, fail);
    }

    /// `{ensure_exactly, Bits}`: exactly `bits` remain after the cursor, else `fail`.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp (emit_i_bs_match_test_heap,
    // BsmSegment::action::ENSURE_EXACTLY), OTP-29.1.1.
    pub fn emit_tier2_bs_ensure_exactly(
        &mut self,
        ctx: Tier2Operand,
        cursor: Tier2Operand,
        bits: u64,
        fail: Label,
    ) {
        let c = self.tier2_read_reg(ctx, ARG1);
        let p = self.tier2_read_reg(cursor, ARG2);
        self.code.emit(|e| e.ldur(TMP1, c, SUB_BITS_END));
        if bits != 0 {
            self.code.emit(|e| e.sub_reg(TMP1, TMP1, p, Shift::Lsl, 0));
            self.cmp_signed(TMP1, i64::try_from(bits).expect("segment size"));
        } else {
            self.code.emit(|e| e.subs_reg(TMP1, TMP1, p, Shift::Lsl, 0));
        }
        self.code.b_cond(Cond::Ne, fail);
    }

    /// Branches to `check`, when given, unless `bits` more bits fit after the cursor (before
    /// any value register but `ARG1` and `ARG2` is written, so a fail edge or exit reads every
    /// other value register unchanged).
    fn tier2_bs_room(
        &mut self,
        ctx: Tier2Operand,
        cursor: Tier2Operand,
        bits: u64,
        check: Option<Label>,
    ) {
        if let Some(fail) = check {
            let c = self.tier2_read_reg(ctx, ARG1);
            let p = self.tier2_read_reg(cursor, ARG2);
            self.tier2_bs_check_room(c, p, bits, fail);
        }
    }

    /// Reads `bits` (1 to 64) at the cursor into the most significant bits of `ARG2`
    /// (`READ`): the binary base in `ARG1`, the position read where it is (`ARG3` when the
    /// cursor is in memory). Writes `ARG1`..`ARG3`, `TMP1`, `TMP2` and `SUPER_TMP`.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp (emit_i_bs_match_test_heap,
    // BsmSegment::action::READ; emit_read_bits), OTP-29.1.1.
    fn tier2_bs_read(&mut self, ctx: Tier2Operand, cursor: Tier2Operand, bits: u64) {
        self.tier2_load_reg(ARG1, ctx);
        self.tier2_bs_base(ARG1, ARG1);
        let p = self.tier2_read_reg(cursor, ARG3);
        self.emit_read_bits_with(bits, ARG1, p, ARG2, [TMP1, TMP2, SUPER_TMP]);
    }

    /// The small of the `bits` (1 to `SMALL_BITS - 1`) at the top of the window in `ARG2`,
    /// in `r`: `EXTRACT_INTEGER` at offset `64 - bits`. Writes `r`, `TMP1` and `TMP2`.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:2750 (emit_extract_integer), OTP-29.1.1.
    fn tier2_bs_extract(&mut self, r: Gpr, bits: u64, flags: u64) {
        debug_assert!(bits > 0 && tier2_bs_integer_is_small(bits) && r != ARG2);
        let mut flags = flags;
        if bits <= 8 {
            // Endian does not matter for values that fit in a byte.
            flags &= !BSF_LITTLE;
        }
        let position = 64 - bits;
        if flags & (BSF_LITTLE | BSF_SIGNED) == 0 {
            // The first segment after a read: one shift tags it (the bits below the tag
            // are set by the `orr`).
            let amount = (position - u64::from(TAG_IMMED1_SIZE)) as u8;
            self.code.emit(|e| {
                e.lsr_imm(r, ARG2, amount)?;
                e.orr_imm(r, r, TAG_IMMED1_SMALL)
            });
        } else {
            let data = self.emit_extract_integer_data(ARG2, flags, position, bits, [TMP1, TMP2]);
            self.code.emit(|e| {
                e.lsl_imm(r, data, TAG_IMMED1_SIZE as u8)?;
                e.orr_imm(r, r, TAG_IMMED1_SMALL)
            });
        }
    }

    /// Reads a proved-in-bounds group into `ARG2` and advances the cursor once. Extraction
    /// keeps the remaining bit window in `ARG2`, which stays reserved for the whole group.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp (emit_i_bs_match_test_heap,
    // BsmSegment::action::READ), OTP-29.1.1.
    pub fn emit_tier2_bs_integer_read(&mut self, ctx: Tier2Operand, cursor: Tier2Loc, bits: u64) {
        if bits != 0 {
            self.tier2_bs_read(ctx, cursor.operand(), bits);
            self.tier2_bs_advance(cursor, bits);
        }
    }

    /// Extracts an integer from the high bits of the group's window in `ARG2`.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp (emit_i_bs_match_test_heap,
    // BsmSegment::action::EXTRACT_INTEGER), OTP-29.1.1.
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
            self.emit_tier2_move(dst, Tier2Operand::Immed(TAG_IMMED1_SMALL));
            return;
        }
        let r = Self::tier2_bs_dst_reg(dst, TMP1);
        self.tier2_bs_extract(r, bits, flags);
        if !last {
            self.code.emit(|e| e.lsl_imm(ARG2, ARG2, bits as u8));
        }
        self.tier2_store(dst, r);
    }

    /// An integer segment of `bits` (below `SMALL_BITS`) at the cursor into `dst`, advancing
    /// the cursor; `check` is the fail label of a segment whose room is not yet proved.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp (emit_i_bs_match_test_heap,
    // BsmSegment::action::READ_INTEGER), OTP-29.1.1.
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
        let cur = cursor.operand();
        self.tier2_bs_room(ctx, cur, bits, check);
        if bits != 0 {
            self.tier2_bs_read(ctx, cur, bits);
        }
        // The cursor moves before `dst` is written: `dst` may reuse the register of a cursor
        // that dies here.
        self.tier2_bs_advance(cursor, bits);
        let r = Self::tier2_bs_dst_reg(dst, TMP1);
        if bits == 0 {
            self.code.emit(|e| e.mov_const(r, TAG_IMMED1_SMALL));
        } else {
            self.tier2_bs_extract(r, bits, flags);
        }
        self.tier2_store(dst, r);
    }

    /// A binary segment of `bits` (at most 64) at the cursor, built as a heap bitstring at
    /// `HTOP + pending` (`erts_extracted_bitstring_size` words), advancing the cursor.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp (emit_i_bs_match_test_heap,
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
        let pending = u32::try_from(pending).expect("pending heap bytes");
        let cur = cursor.operand();
        self.tier2_bs_room(ctx, cur, bits, check);
        if bits > 0 {
            self.tier2_bs_read(ctx, cur, bits);
        }
        self.tier2_bs_advance(cursor, bits);
        // The term goes at HTOP + pending; the region's HTOP register stays where it is.
        let htop = Gpr::x(23);
        let (base, off) = if pending <= STP_MAX_OFFSET {
            (htop, pending)
        } else {
            self.add(ARG1, htop, u64::from(pending));
            (ARG1, 0)
        };
        let header = ((heap_bits_size(bits) - 1) << HEADER_ARITY_OFFS) | TAG_HEADER_HEAP_BITS;
        self.code.emit(|e| {
            e.mov_const(TMP1, header)?;
            e.mov_const(TMP2, bits)?;
            e.stp(TMP1, TMP2, base, off as i16)
        });
        if bits > 0 {
            // The window holds the segment from its first bit down: byte-reversed, its
            // first byte is stored first.
            self.code.emit(|e| {
                e.rev64(ARG2, ARG2)?;
                e.str_uoff(ARG2, base, off + 16)
            });
        }
        let r = Self::tier2_bs_dst_reg(dst, TMP1);
        self.code
            .emit(|e| e.add_imm(r, base, (off + TAG_PRIMARY_BOXED as u32) as u16, false));
        self.tier2_store(dst, r);
    }

    /// A segment of `bits` (more than 64) of the context at the cursor, built by
    /// `erts_build_sub_bitstring` at `HTOP + pending` (the call allocates from `c_p->htop`, set
    /// there; the `erts_extracted_bitstring_size` words join the region's pending bytes and
    /// `HTOP` stays where it is); advances the cursor. The call writes every value register;
    /// `cursor` is in its home.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp (emit_i_bs_match_test_heap,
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
        let pending = u64::try_from(pending).expect("pending heap bytes");
        let cur = cursor.operand();
        self.tier2_bs_room(ctx, cur, bits, check);
        // Both operands first: the arguments below overwrite x0..x5.
        self.tier2_load_reg(TMP1, ctx);
        self.tier2_load_reg(TMP2, cur);
        let (arg1, arg2, arg3, arg4, arg5, arg6) = (
            Gpr::x(0),
            Gpr::x(1),
            Gpr::x(2),
            Gpr::x(3),
            Gpr::x(4),
            Gpr::x(5),
        );
        self.code.emit(|e| e.mov_reg(arg5, TMP2));
        // A heap binary is built from `base` alone: the BinRef registers are not set.
        if bits > ERL_ONHEAP_BITS_LIMIT {
            self.code.emit(|e| {
                e.ldur(arg2, TMP1, SUB_BITS_ORIG)?;
                e.and_imm(arg3, arg2, !TAG_PTR_MASK)?;
                e.and_imm(arg2, arg2, TAG_PTR_MASK)
            });
        }
        self.tier2_bs_base(arg4, TMP1);
        self.code.emit(|e| e.mov_const(arg6, bits));
        // `c_p->htop := HTOP + pending`, and ARG1 = `&c_p->htop` (`Eterm **hp`).
        self.add(arg1, Gpr::x(23), pending);
        self.code.emit(|e| {
            e.str_uoff(arg1, C_P, process::HTOP as u32)?;
            e.add_imm(arg1, C_P, process::HTOP as u16, false)
        });
        emit_enter_runtime(&mut self.code, 6, Update::NONE);
        let build = self.fragment_label(addr(crate::raw::erts_build_sub_bitstring as *const ()));
        self.code.bl(build);
        emit_leave_runtime(&mut self.code, 6, Update::NONE);
        self.tier2_bs_advance(cursor, bits);
        self.tier2_store(dst, arg1);
    }

    /// `{skip, Bits}` / `i_bs_skip_bits2` of a constant size: advances the cursor, after a room
    /// check failing to `check` when one is given.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp (emit_bs_skip_bits,
    // BsmSegment::action::SKIP), OTP-29.1.1.
    pub fn emit_tier2_bs_skip(
        &mut self,
        ctx: Tier2Operand,
        cursor: Tier2Loc,
        bits: u64,
        check: Option<Label>,
    ) {
        self.tier2_bs_room(ctx, cursor.operand(), bits, check);
        self.tier2_bs_advance(cursor, bits);
    }

    /// `{'=:=', Live, Bits, Value}`: the `bits` (at most 64) at the cursor equal `value`, else
    /// `fail`; advances the cursor.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp (emit_i_bs_match_test_heap,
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
            self.tier2_bs_read(ctx, cursor.operand(), bits);
            if bits != 64 {
                self.code.emit(|e| e.lsr_imm(ARG2, ARG2, (64 - bits) as u8));
            }
            // Equality only: `cmn` of a small negative is the same test.
            self.cmp_signed(ARG2, value as i64);
            self.code.b_cond(Cond::Ne, fail);
        }
        self.tier2_bs_advance(cursor, bits);
    }
}

#[cfg(test)]
mod tests {
    use super::super::beam_asm::{SCHEDULER_REGS, x_ref};
    use super::*;
    use crate::common::tier2::Tier2Home;
    use arinsal_a64::enc::Emitter;

    fn words(f: impl FnOnce(&mut BeamModuleAssembler)) -> Vec<u32> {
        let mut ba = BeamModuleAssembler::blank();
        let start = ba.tier2_offset() / 4;
        f(&mut ba);
        let end = ba.tier2_offset() / 4;
        ba.code.finish().expect("finish tier-2 code")[start..end].to_vec()
    }

    fn expect(
        f: impl FnOnce(&mut Emitter) -> Result<(), arinsal_a64::enc::EncodeError>,
    ) -> Vec<u32> {
        let mut e = Emitter::new();
        f(&mut e).expect("encode expectation");
        e.words
    }

    /// `b.<cond>` with any target.
    fn is_b_cond(word: u32, cond: Cond) -> bool {
        word >> 24 == 0x54 && word & 0x1f == cond as u32
    }

    #[test]
    fn cursor_commit_at_writes_only_the_scratch_registers() {
        // A cursor in a value register, the context in memory (X6).
        let got = words(|ba| {
            ba.emit_tier2_bs_cursor_commit_at(
                Tier2Operand::Home(Tier2Home::X(6)),
                Tier2Operand::Reg(Gpr::x(10)),
                24,
            )
        });
        let want = expect(|e| {
            e.mov_reg(TMP1, Gpr::x(10))?;
            e.sub_imm(TMP1, TMP1, 24, false)?;
            e.ldr_uoff(TMP2, SCHEDULER_REGS, x_ref(6))?;
            e.stur(TMP1, TMP2, 14)
        });
        assert_eq!(got, want);
        // A negative delta adds.
        let got = words(|ba| {
            ba.emit_tier2_bs_cursor_reload(
                Tier2Loc::Reg(Gpr::x(11)),
                Tier2Operand::Home(Tier2Home::X(0)),
                -8,
            )
        });
        let want = expect(|e| {
            e.ldur(Gpr::x(11), Gpr::x(25), 14)?;
            e.sub_imm(Gpr::x(11), Gpr::x(11), 8, false)
        });
        assert_eq!(got, want);
    }

    #[test]
    fn position_is_tagged_and_untagged_in_place() {
        let got = words(|ba| {
            ba.emit_tier2_bs_get_position(Tier2Loc::Reg(Gpr::x(12)), Tier2Operand::Reg(Gpr::x(10)))
        });
        let want = expect(|e| {
            e.lsl_imm(Gpr::x(12), Gpr::x(10), 4)?;
            e.orr_imm(Gpr::x(12), Gpr::x(12), 0xf)
        });
        assert_eq!(got, want);
        let got = words(|ba| {
            ba.emit_tier2_bs_set_position(Tier2Loc::Reg(Gpr::x(10)), Tier2Operand::Reg(Gpr::x(12)))
        });
        assert_eq!(got, expect(|e| e.lsr_imm(Gpr::x(10), Gpr::x(12), 4)));
    }

    #[test]
    fn room_check_compares_the_end_unsigned() {
        let got = words(|ba| {
            let fail = ba.tier2_new_label();
            ba.emit_tier2_bs_ensure_at_least(
                Tier2Operand::Reg(Gpr::x(10)),
                Tier2Operand::Reg(Gpr::x(11)),
                16,
                1,
                fail,
            );
            ba.tier2_bind(fail);
        });
        let want = expect(|e| {
            e.ldur(TMP2, Gpr::x(10), 22)?;
            e.add_imm(TMP1, Gpr::x(11), 16, false)?;
            e.cmp_reg(TMP1, TMP2, Shift::Lsl, 0)
        });
        assert_eq!(got[..3], want[..]);
        assert!(is_b_cond(got[3], Cond::Hi));
        assert_eq!(got.len(), 4);
    }

    #[test]
    fn ensure_at_least_tests_the_rest_against_the_unit() {
        let got = words(|ba| {
            let fail = ba.tier2_new_label();
            ba.emit_tier2_bs_ensure_at_least(
                Tier2Operand::Reg(Gpr::x(10)),
                Tier2Operand::Reg(Gpr::x(11)),
                12,
                8,
                fail,
            );
            ba.tier2_bind(fail);
        });
        // end - pos >= 12 (unsigned), then (end - pos - 12) % 8 == 0.
        assert_eq!(
            got[..3],
            expect(|e| {
                e.ldur(TMP1, Gpr::x(10), 22)?;
                e.sub_reg(TMP1, TMP1, Gpr::x(11), Shift::Lsl, 0)?;
                e.cmp_imm(TMP1, 12, false)
            })[..]
        );
        assert!(is_b_cond(got[3], Cond::Cc));
        assert_eq!(
            got[4..6],
            expect(|e| {
                e.sub_imm(TMP1, TMP1, 12, false)?;
                e.tst_imm(TMP1, 7)
            })[..]
        );
        assert!(is_b_cond(got[6], Cond::Ne));
    }

    #[test]
    fn start_match_tests_the_header_with_the_context_flag() {
        let mut stats = Tier2EmitStats::default();
        let got = words(|ba| {
            let fail = ba.tier2_new_label();
            let new_ctx = ba.tier2_new_label();
            ba.emit_tier2_bs_start_match(
                Tier2Loc::Reg(Gpr::x(11)),
                Tier2Operand::Reg(Gpr::x(10)),
                Tier2Fact::ANY,
                Some(fail),
                new_ctx,
                &mut stats,
            );
            ba.tier2_bind(fail);
            ba.tier2_bind(new_ctx);
        });
        assert_eq!(got[0] >> 24, 0x37, "tbnz x10, #0, fail");
        assert_eq!(
            got[1..5],
            expect(|e| {
                e.and_imm(TMP1, Gpr::x(10), !7)?;
                e.ldp(TMP2, TMP1, TMP1, 0)?;
                e.bfi(TMP2, TMP1, 0, 2)?;
                e.cmp_imm(TMP2, 0x125, false)
            })[..]
        );
        assert!(is_b_cond(got[5], Cond::Eq));
        assert_eq!(
            got[6..8],
            expect(|e| {
                e.and_imm(TMP2, TMP2, 0x38)?;
                e.cmp_imm(TMP2, 0x20, false)
            })[..]
        );
        assert!(is_b_cond(got[8], Cond::Ne));
        assert_eq!(got[9] >> 26, 0b000101, "b new_ctx");
        assert_eq!(got[10..], expect(|e| e.mov_reg(Gpr::x(11), Gpr::x(10)))[..]);
    }

    #[test]
    fn extraction_tags_the_top_of_the_window_and_shifts_the_rest_up() {
        // Unsigned big-endian: one shift to the tag position.
        let got =
            words(|ba| ba.emit_tier2_bs_integer_extract(Tier2Loc::Reg(Gpr::x(10)), 8, 0, false));
        let want = expect(|e| {
            e.lsr_imm(Gpr::x(10), ARG2, 52)?;
            e.orr_imm(Gpr::x(10), Gpr::x(10), 0xf)?;
            e.lsl_imm(ARG2, ARG2, 8)
        });
        assert_eq!(got, want);
        // Signed: the field at offset 64 - bits, sign-extended, then tagged; the last
        // segment leaves the window alone.
        let got = words(|ba| {
            ba.emit_tier2_bs_integer_extract(Tier2Loc::Reg(Gpr::x(10)), 12, BSF_SIGNED, true)
        });
        let want = expect(|e| {
            e.sbfx(TMP1, ARG2, 52, 12)?;
            e.lsl_imm(Gpr::x(10), TMP1, 4)?;
            e.orr_imm(Gpr::x(10), Gpr::x(10), 0xf)
        });
        assert_eq!(got, want);
        // Native 16 bits is little-endian.
        let got = words(|ba| {
            ba.emit_tier2_bs_integer_extract(Tier2Loc::Reg(Gpr::x(10)), 16, BSF_NATIVE, true)
        });
        let want = expect(|e| {
            e.ubfx(TMP1, ARG2, 48, 16)?;
            e.rev16(TMP1, TMP1)?;
            e.lsl_imm(Gpr::x(10), TMP1, 4)?;
            e.orr_imm(Gpr::x(10), Gpr::x(10), 0xf)
        });
        assert_eq!(got, want);
    }

    #[test]
    fn small_bitstring_is_built_at_the_pending_heap() {
        let got = words(|ba| {
            ba.emit_tier2_bs_get_small_bitstring(
                Tier2Loc::Reg(Gpr::x(10)),
                Tier2Operand::Reg(Gpr::x(11)),
                Tier2Loc::Reg(Gpr::x(12)),
                0,
                24,
                None,
            )
        });
        let header = ((heap_bits_size(0) - 1) << 6) | 0x20;
        let want = expect(|e| {
            e.mov_const(TMP1, header)?;
            e.mov_const(TMP2, 0)?;
            e.stp(TMP1, TMP2, Gpr::x(23), 24)?;
            e.add_imm(Gpr::x(10), Gpr::x(23), 26, false)
        });
        assert_eq!(got, want);
    }

    #[test]
    fn match_eq_advances_a_cursor_in_memory_through_tmp2() {
        let got = words(|ba| {
            let fail = ba.tier2_new_label();
            ba.emit_tier2_bs_skip(
                Tier2Operand::Reg(Gpr::x(11)),
                Tier2Loc::Home(Tier2Home::Y(2)),
                8,
                None,
            );
            ba.tier2_bind(fail);
        });
        let want = expect(|e| {
            e.ldr_uoff(TMP2, Gpr::x(20), 16)?;
            e.add_imm(TMP2, TMP2, 8, false)?;
            e.str_uoff(TMP2, Gpr::x(20), 16)
        });
        assert_eq!(got, want);
    }
}
