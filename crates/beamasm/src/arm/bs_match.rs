//! AArch64 emitters for BEAM bit syntax matching.
//!
//! Port of erts/emulator/beam/jit/arm/instr_bs.cpp and beam_jit_bs.cpp, OTP-29.1.1.

use super::beam_asm::{NUM_REGISTER_BACKED_XREGS, TMP1, tmp_mem_ref};
use crate::beam_asm_global::GlobalLabels;
use crate::common::args::{ArgBytePtr, ArgLabel, ArgRegister, ArgSmall, ArgSource, ArgWord};
use crate::common::bs::SMALL_BITS;
use crate::common::process;
use crate::common::types::BeamModuleAssemblerCommon;
use crate::module::{ArgVal, BeamModuleAssembler};
use crate::rt::addr;
use arinsal_a64::enc::{Cond, Gpr, Shift, Shifted};
use arinsal_term::{Term, atoms};
/// Words of a `SUB_BITS` object (erts/emulator/beam/erl_bits.h, ERL_SUB_BITS_SIZE).
const ERL_SUB_BITS_SIZE: u32 = 5;
/// Heap words for an extracted bitstring: a sub-bitstring, or an on-heap copy of at most
/// 64 bytes (erts/emulator/beam/erl_bits.h, BUILD_SUB_BITSTRING_HEAP_NEED).
const BUILD_SUB_BITSTRING_HEAP_NEED: u32 = 2 + 64 / 8;
/// Words of a boxed float (erts/emulator/beam/erl_term.h, FLOAT_SIZE_OBJECT).
const FLOAT_SIZE_OBJECT: u32 = 2;
const ARG1: Gpr = Gpr::x(0);
const ARG2: Gpr = Gpr::x(1);
const ARG3: Gpr = Gpr::x(2);
const ARG4: Gpr = Gpr::x(3);
const ARG5: Gpr = Gpr::x(4);
const ARG6: Gpr = Gpr::x(5);
const TMP: Gpr = Gpr::x(9);
const TMP3: Gpr = Gpr::x(10);
const TMP4: Gpr = Gpr::x(11);
const TMP5: Gpr = Gpr::x(12);

impl BeamModuleAssembler {
    /// Creates or reuses a `SUB_BITS` match context.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp (emit_i_bs_start_match3), OTP-29.1.1:
    // the reused and the fresh context meet in `ARG2`, stored once after the join.
    pub fn emit_i_bs_start_match3(
        &mut self,
        src: ArgRegister,
        live: ArgWord,
        fail: ArgLabel,
        dst: ArgRegister,
    ) {
        let next = self.code.new_label();
        self.mov_arg_to_reg(ARG2, src.into());
        if fail.get() != 0 {
            let fail_label = self.resolve_beam_label(fail);
            self.emit_is_boxed_arg(fail_label, src.into(), ARG2);
        }
        self.code.emit(|e| {
            e.and_imm(TMP1, ARG2, !7)?;
            e.ldp(TMP, TMP3, TMP1, 0)?;
            // Insert the sub-bits flags into the header and compare with a match context.
            e.bfi(TMP, TMP3, 0, 2)?;
            e.cmp_imm(TMP, (4 << 6) | 0x24 | 1, false)
        });
        self.code.b_cond(Cond::Eq, next);
        if fail.get() != 0 {
            let fail_label = self.resolve_beam_label(fail);
            self.code.emit(|e| {
                e.and_imm(TMP, TMP, 0x38)?;
                e.cmp_imm(TMP, 0x20, false)
            });
            self.code.b_cond(Cond::Ne, fail_label);
        }
        self.emit_gc_test_preserve(
            ArgWord::new(u64::from(ERL_SUB_BITS_SIZE)),
            live,
            src.into(),
            ARG2,
        );
        let live = live.get() as usize;
        crate::emit_enter_runtime(&mut self.code, live, crate::Update::HEAP);
        self.code.emit(|e| e.mov_reg(ARG1, Gpr::x(21)));
        let call = self.fragment_label(addr(crate::raw::erts_bs_start_match_3 as *const ()));
        self.code.bl(call);
        crate::emit_leave_runtime(&mut self.code, live, crate::Update::HEAP);
        self.code.emit(|e| e.add_imm(ARG2, ARG1, 2, false));
        self.code.bind(next);
        self.mov_reg_to_arg(dst.into(), ARG2);
    }

    /// Reads the current bit position into a destination term.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:236-255, OTP-29.1.1.
    pub fn emit_i_bs_get_position(&mut self, ctx: ArgRegister, dst: ArgRegister) {
        let context = self.load_source_any(ctx.into(), TMP1, &[]);
        let position = self.pair_destination(dst.into(), TMP);
        self.preserve_cache(&[position.reg], |this| {
            this.code.emit(|e| {
                e.ldur(position.reg, context, 14)?;
                e.lsl_imm(position.reg, position.reg, 4)?;
                e.orr_imm(position.reg, position.reg, 0xf)
            });
        });
        self.flush_var(position);
    }

    /// Tests that exactly `Offset` bits remain: `i_bs_match` with one `ensure_exactly`.
    /// Only found in unoptimized code and in code compiled for Erlang/OTP 25 and earlier.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp (emit_bs_test_tail2), OTP-29.1.1.
    pub fn emit_bs_test_tail2(&mut self, fail: ArgLabel, ctx: ArgRegister, offset: ArgWord) {
        let ensure_exactly = ArgVal::immed(Term::atom(atoms::ENSURE_EXACTLY).word());
        self.emit_i_bs_match(fail, ctx, &[ensure_exactly, offset.into()])
    }

    /// `emit_bs_get_binary` with the heap of both sub-bitstrings reserved, then the tail of
    /// the same context through `bs_get_tail_shared`.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:558-576 (emit_i_bs_get_bin_and_tail),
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
            ArgWord::new(u64::from(2 * BUILD_SUB_BITSTRING_HEAP_NEED)),
            ctx,
            fail,
            live,
            size.into(),
            unit,
            dst1,
        );
        self.mov_arg_to_reg(ARG1, ctx.into());
        self.fragment_call(self.ga(GlobalLabels::BsGetTailShared));
        self.mov_reg_to_arg(dst2.into(), ARG1);
    }

    /// Advances the bit cursor by the size of the field.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:474, OTP-29.1.1.
    pub fn emit_i_bs_skip_bits2(
        &mut self,
        ctx: ArgRegister,
        size: ArgSource,
        fail: ArgLabel,
        unit: ArgWord,
    ) {
        let label = self.resolve_beam_label(fail);
        let size_arg = ArgVal::from(size);
        let (min, max) = self.get_clamped_range(size_arg);
        if self.always_small(size_arg)
            && min >= 0
            && max >> (SMALL_BITS - 8) == 0
            && unit.get() == 1
        {
            let (context, size_reg) = self.load_two_sources(ctx.into(), TMP1, size.into(), TMP);
            self.code.emit(|e| {
                e.and_imm(TMP5, context, !7)?;
                e.ldp(TMP3, TMP4, TMP5, 16)?;
                e.add_reg(TMP3, TMP3, size_reg, Shift::Lsr, 4)?;
                e.cmp_reg(TMP3, TMP4, Shift::Lsl, 0)
            });
            self.code.b_cond(Cond::Hi, label);
            self.code.emit(|e| e.str_uoff(TMP3, TMP5, 16));
        } else if self.emit_bs_get_field_size(size, unit.get(), label, ARG1) >= 0 {
            self.emit_bs_skip_bits(fail, ctx);
        }
    }

    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:457, OTP-29.1.1.
    fn emit_bs_skip_bits(&mut self, fail: ArgLabel, ctx: ArgRegister) {
        let context = self.source_reg_into(ctx.into(), TMP1);
        self.code.emit(|e| {
            e.ldur(TMP, context, 14)?;
            e.ldur(TMP3, context, 22)?;
            e.add_reg(TMP, TMP, ARG1, Shift::Lsl, 0)?;
            e.cmp_reg(TMP, TMP3, Shift::Lsl, 0)
        });
        let label = self.resolve_beam_label(fail);
        self.code.b_cond(Cond::Hi, label);
        self.code.emit(|e| e.stur(TMP, context, 14));
    }

    /// Returns -1 for a statically invalid field, 0 for a proven size, or 1 for a checked size.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:38, OTP-29.1.1.
    fn emit_bs_get_field_size(
        &mut self,
        size: ArgSource,
        unit: u64,
        fail: arinsal_a64::buf::Label,
        out: Gpr,
    ) -> i32 {
        const MAX_SMALL: i64 = (1 << (SMALL_BITS - 1)) - 1;
        let size = ArgVal::from(size);
        if size.is_immed() {
            if size.is_small() {
                let value = size.r#as::<ArgSmall>().get_signed();
                if value >= 0 && value <= MAX_SMALL / unit as i64 {
                    self.code.emit(|e| e.mov_const(out, value as u64 * unit));
                    return 0;
                }
            }
            self.code.b(fail);
            -1
        } else {
            let source = self.source_reg_into(size, TMP);
            let can_fail = if self.always_small(size) {
                let (min, max) = self.get_clamped_range(size);
                min < 0 || max >> (SMALL_BITS - 8) != 0
            } else {
                true
            };
            debug_assert!(unit <= 1024);
            self.code.emit(|e| {
                if unit == 1 && !can_fail {
                    e.lsr_imm(out, source, 4)?;
                } else {
                    e.eor_imm(out, source, 0xf)?;
                }
                if can_fail {
                    e.tst_imm(out, 0xfff0_0000_0000_000f)?;
                }
                if unit == 0 {
                    e.mov_const(out, 0)?;
                } else if unit == 1 && !can_fail {
                    // Already untagged above.
                } else if unit.is_power_of_two() {
                    let trailing = unit.trailing_zeros() as u8;
                    if trailing < 4 {
                        e.lsr_imm(out, out, 4 - trailing)?;
                    } else if trailing > 4 {
                        e.lsl_imm(out, out, trailing - 4)?;
                    }
                } else {
                    e.lsr_imm(out, out, 4)?;
                    e.mov_const(TMP1, unit)?;
                    e.mul(out, out, TMP1)?;
                }
                Ok(())
            });
            if can_fail {
                self.code.b_cond(Cond::Ne, fail);
            }
            i32::from(can_fail)
        }
    }

    /// Emits `bs_get_integer2` with the same small and allocating calls as erts.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:312, OTP-29.1.1.
    #[allow(clippy::too_many_arguments)]
    pub fn emit_bs_get_integer2(
        &mut self,
        fail: ArgLabel,
        ctx: ArgRegister,
        live: ArgWord,
        size: ArgSource,
        unit: ArgWord,
        flags: ArgWord,
        dst: ArgRegister,
    ) {
        let unit = unit.get();
        let mut flags = flags.get();
        const BSF_NATIVE: u64 = 16;
        const BSF_LITTLE: u64 = 2;
        if flags & BSF_NATIVE != 0 {
            flags &= !BSF_NATIVE;
            flags |= BSF_LITTLE;
        }
        let size_arg = ArgVal::from(size);
        if size_arg.is_small() {
            let count = size_arg.r#as::<ArgSmall>().get_unsigned();
            if count < 64 && count * unit < 64 {
                let width = ArgVal::word(count * unit);
                let commands = [
                    ArgVal::immed(Term::atom(atoms::ENSURE_AT_LEAST).word()),
                    width,
                    ArgVal::word(1),
                    ArgVal::immed(Term::atom(atoms::INTEGER).word()),
                    live.into(),
                    ArgVal::word(flags),
                    width,
                    ArgVal::word(1),
                    dst.into(),
                ];
                self.emit_i_bs_match(fail, ctx, &commands);
                return;
            }
        }

        let fail = self.resolve_beam_label(fail);
        let max = self.get_clamped_range(size_arg).1 as u64;
        if max >= SMALL_BITS || max.wrapping_mul(unit) >= SMALL_BITS {
            self.emit_bs_get_any_int(fail, ctx, live, size, unit, flags);
        } else {
            self.emit_bs_get_small(fail, ctx, live, size, unit, flags);
        }
        self.mov_reg_to_arg(dst.into(), ARG1);
    }

    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:257, OTP-29.1.1.
    fn emit_bs_get_small(
        &mut self,
        fail: arinsal_a64::buf::Label,
        ctx: ArgRegister,
        live: ArgWord,
        size: ArgSource,
        unit: u64,
        flags: u64,
    ) {
        if self.emit_bs_get_field_size(size, unit, fail, ARG2) >= 0 {
            let context = self.source_reg_into(ctx.into(), TMP1);
            self.code.emit(|e| {
                if cfg!(debug_assertions) {
                    e.mov_const(ARG1, 0)?;
                }
                e.mov_const(ARG3, flags)?;
                e.and_imm(ARG4, context, !7)
            });
            let live = live.get() as usize;
            crate::emit_enter_runtime(&mut self.code, live, crate::Update::NONE);
            let call = self.fragment_label(addr(crate::raw::erts_bs_get_integer_2 as *const ()));
            self.code.bl(call);
            crate::emit_leave_runtime(&mut self.code, live, crate::Update::NONE);
            self.code.cbz(ARG1, fail);
        }
    }

    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:285, OTP-29.1.1.
    fn emit_bs_get_any_int(
        &mut self,
        fail: arinsal_a64::buf::Label,
        ctx: ArgRegister,
        live: ArgWord,
        size: ArgSource,
        unit: u64,
        flags: u64,
    ) {
        if self.emit_bs_get_field_size(size, unit, fail, ARG5) >= 0 {
            self.code.emit(|e| {
                e.mov_reg(ARG1, Gpr::x(21))?;
                crate::arm::beam_asm::load_x_reg_array(e, ARG2)
            });
            self.mov_arg_to_reg(ARG3, ctx.into());
            self.code.emit(|e| e.mov_const(ARG4, flags));
            self.mov_arg_to_reg(ARG6, live.into());

            let update = crate::Update::HEAP_ALLOC
                .union(crate::Update::X_REGS)
                .union(crate::Update::REDUCTIONS);
            let live = live.get() as usize;
            crate::emit_enter_runtime(&mut self.code, live, update);
            let call = self.fragment_label(addr(crate::raw::beam_jit_bs_get_integer as *const ()));
            self.code.bl(call);
            crate::emit_leave_runtime(&mut self.code, live, update);

            self.code.cbz(ARG1, fail);
            // A cons sentinel signals that the process exceeded its maximum heap size.
            let do_schedule = self.fragment_label(self.ga(GlobalLabels::DoSchedule));
            self.code.tbz(ARG1, 1, do_schedule);
        }
    }
    /// Extracts a bitstring sub-binary with a unit constraint.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:540-555 (emit_i_bs_get_binary2),
    // OTP-29.1.1.
    pub fn emit_i_bs_get_binary2(
        &mut self,
        ctx: ArgRegister,
        fail: ArgLabel,
        live: ArgWord,
        bits: ArgSource,
        unit: ArgWord,
        dst: ArgRegister,
    ) {
        self.emit_bs_get_binary(
            ArgWord::new(u64::from(BUILD_SUB_BITSTRING_HEAP_NEED)),
            ctx,
            fail,
            live,
            bits,
            unit,
            dst,
        )
    }

    /// `bs_get_binary(heap_need, ...)`: `erts_bs_get_binary_2` on the context after a GC test
    /// for `heap_need` words.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:506-538 (emit_bs_get_binary), OTP-29.1.1.
    #[allow(clippy::too_many_arguments)]
    fn emit_bs_get_binary(
        &mut self,
        heap_need: ArgWord,
        ctx: ArgRegister,
        fail: ArgLabel,
        live: ArgWord,
        bits: ArgSource,
        unit: ArgWord,
        dst: ArgRegister,
    ) {
        let fail = self.resolve_beam_label(fail);
        if self.emit_bs_get_field_size(bits, unit.get(), fail, ARG2) >= 0 {
            let tmp_mem = tmp_mem_ref(0);
            self.code.emit(|e| e.str_uoff(ARG2, Gpr::x(19), tmp_mem));
            self.mov_arg_to_reg(ARG4, ctx.into());
            self.emit_gc_test_preserve(heap_need, live, ctx.into(), ARG4);
            self.code.emit(|e| e.and_imm(ARG3, ARG4, !7));
            let live = live.get() as usize;
            crate::emit_enter_runtime(&mut self.code, live, crate::Update::HEAP);
            self.code.emit(|e| {
                e.mov_reg(ARG1, Gpr::x(21))?;
                e.ldr_uoff(ARG2, Gpr::x(19), tmp_mem)
            });
            let call = self.fragment_label(addr(crate::raw::erts_bs_get_binary_2 as *const ()));
            self.code.bl(call);
            crate::emit_leave_runtime(&mut self.code, live, crate::Update::HEAP);
            self.code.cbz(ARG1, fail);
            self.mov_reg_to_arg(dst.into(), ARG1);
        }
    }
    /// Extracts all remaining bits as a sub-binary.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp (emit_i_bs_get_binary_all2), OTP-29.1.1.
    pub fn emit_i_bs_get_binary_all2(
        &mut self,
        ctx: ArgRegister,
        fail: ArgLabel,
        live: ArgWord,
        unit: ArgWord,
        dst: ArgRegister,
    ) {
        let commands = [
            ArgVal::immed(Term::atom(atoms::ENSURE_AT_LEAST).word()),
            ArgVal::word(0),
            unit.into(),
            ArgVal::immed(Term::atom(atoms::GET_TAIL).word()),
            live.into(),
            unit.into(),
            dst.into(),
        ];
        self.emit_i_bs_match(fail, ctx, &commands);
    }
    /// Compares fixed bits against a module string constant.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp (emit_i_bs_match_string), OTP-29.1.1.
    pub fn emit_i_bs_match_string(
        &mut self,
        ctx: ArgRegister,
        fail: ArgLabel,
        bits: ArgWord,
        string: ArgBytePtr,
    ) {
        let bits = bits.get();
        let fail = self.resolve_beam_label(fail);
        let context = self.source_reg_into(ctx.into(), TMP1);
        self.code.emit(|e| {
            e.and_imm(TMP5, context, !7)?;
            e.ldp(TMP, TMP3, TMP5, 16)
        });
        self.add(TMP4, TMP, bits);
        self.code.emit(|e| e.cmp_reg(TMP4, TMP3, Shift::Lsl, 0));
        self.code.b_cond(Cond::Hi, fail);
        self.code.emit(|e| {
            e.ldr_uoff(TMP1, TMP5, 8)?;
            e.and_imm(TMP1, TMP1, !3)?;
            e.add_reg(ARG3, TMP1, TMP, Shift::Lsr, 3)?;
            e.and_imm(ARG4, TMP, 7)
        });
        let live = NUM_REGISTER_BACKED_XREGS as usize;
        crate::emit_enter_runtime(&mut self.code, live, crate::Update::NONE);
        self.mov_arg_to_reg(ARG1, string.into());
        self.code.emit(|e| {
            e.mov_const(ARG2, 0)?;
            e.mov_const(ARG5, bits)
        });
        let call = self.fragment_label(addr(crate::raw::erts_cmp_bits as *const ()));
        self.code.bl(call);
        crate::emit_leave_runtime(&mut self.code, live, crate::Update::NONE);
        self.code.cbnz(ARG1, fail);
        let context = self.source_reg_into(ctx.into(), TMP1);
        self.code.emit(|e| e.ldur(TMP, context, 14));
        self.add(TMP, TMP, bits);
        self.code.emit(|e| e.stur(TMP, context, 14));
    }
    /// Builds a sub-bitstring from the current cursor to the context end.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp (emit_bs_get_tail), OTP-29.1.1.
    pub fn emit_bs_get_tail(&mut self, ctx: ArgRegister, dst: ArgRegister, live: ArgWord) {
        self.mov_arg_to_reg(ARG1, ctx.into());
        self.emit_gc_test_preserve(
            ArgWord::new(u64::from(BUILD_SUB_BITSTRING_HEAP_NEED)),
            live,
            ctx.into(),
            ARG1,
        );
        self.fragment_call(self.ga(GlobalLabels::BsGetTailShared));
        self.mov_reg_to_arg(dst.into(), ARG1);
    }

    /// `get_bitstring` of `i_bs_match`: a sub-bitstring of `size` bits at the cursor, which moves
    /// past it.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:3136-3175 (BsmSegment::action::
    // GET_BITSTRING), OTP-29.1.1.
    pub(super) fn emit_bs_build_sub_bitstring(
        &mut self,
        ctx: ArgRegister,
        dst: ArgRegister,
        live: u32,
        size: u64,
    ) {
        // `emit_boxed_val(ctx, offsetof(ErlSubBits, field))`: the tagged pointer minus
        // TAG_PRIMARY_BOXED. ErlSubBits is {thing_word, base_flags, start, end, orig}.
        const BASE_OFFSET: i16 = 8 - 2;
        const START_OFFSET: i16 = 16 - 2;
        const ORIG_OFFSET: i16 = 32 - 2;
        const TAG_PTR_MASK: u64 = 7;
        const ERL_SUB_BITS_FLAG_MASK: u64 = 3;
        let context = self.source_reg_into(ctx.into(), TMP1);
        self.code.emit(|e| {
            e.ldur(ARG5, context, START_OFFSET)?;
            // `lea(ARG1, a64::Mem(c_p, offsetof(Process, htop)))`: erts_build_sub_bitstring
            // takes `Eterm **hp`.
            e.add_imm(ARG1, Gpr::x(21), process::HTOP as u16, false)
        });
        // A heap binary is built from `base` alone: the BinRef registers are not set.
        if size > crate::common::bs::ERL_ONHEAP_BITS_LIMIT {
            self.code.emit(|e| {
                e.ldur(ARG2, context, ORIG_OFFSET)?;
                e.and_imm(ARG3, ARG2, !TAG_PTR_MASK)?;
                e.and_imm(ARG2, ARG2, TAG_PTR_MASK)
            });
        }
        self.code.emit(|e| {
            e.ldur(ARG4, context, BASE_OFFSET)?;
            e.and_imm(ARG4, ARG4, !ERL_SUB_BITS_FLAG_MASK)?;
            e.mov_const(ARG6, size)?;
            e.add_reg(TMP, ARG5, ARG6, arinsal_a64::enc::Shift::Lsl, 0)?;
            e.stur(TMP, context, START_OFFSET)
        });
        let update = crate::Update::HEAP;
        crate::emit_enter_runtime(&mut self.code, live as usize, update);
        let build = self.fragment_label(addr(crate::raw::erts_build_sub_bitstring as *const ()));
        self.code.bl(build);
        crate::emit_leave_runtime(&mut self.code, live as usize, update);
        self.mov_reg_to_arg(dst.into(), ARG1);
    }
    /// Extracts and validates one UTF-8 scalar.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:893, OTP-29.1.1.
    pub fn emit_i_bs_get_utf8(&mut self, ctx: ArgRegister, fail: ArgLabel, dst: ArgRegister) {
        self.emit_bs_get_utf8(ctx, fail);
        self.mov_reg_to_arg(dst.into(), ARG1);
    }
    /// Skips one UTF-8 scalar, failing on malformed input.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:900, OTP-29.1.1.
    pub fn emit_i_bs_skip_utf8(&mut self, ctx: ArgRegister, fail: ArgLabel) {
        self.emit_bs_get_utf8(ctx, fail);
    }
    /// Skips one UTF-16 scalar, failing on malformed input.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp (emit_i_bs_skip_utf16), OTP-29.1.1.
    pub fn emit_i_bs_skip_utf16(&mut self, ctx: ArgRegister, fail: ArgLabel, flags: ArgWord) {
        self.emit_bs_get_utf16(ctx, fail, flags)
    }
    /// Rejects a 32-bit value that is not a Unicode scalar and un-reads its 32 bits.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp (emit_i_bs_validate_unicode_retract), OTP-29.1.1.
    // (emit_validate_unicode, emit_i_bs_validate_unicode_retract), OTP-29.1.1.
    pub fn emit_i_bs_validate_unicode_retract(
        &mut self,
        fail: ArgLabel,
        src: ArgSource,
        ctx: ArgRegister,
    ) {
        let next = self.code.new_label();
        let failing = self.code.new_label();
        let value = self.source_reg_into(src.into(), TMP1);
        self.emit_validate_unicode(next, failing, value);

        self.code.bind(failing);
        let ctx = self.source_reg_into(ctx.into(), TMP);
        self.code.emit(|e| {
            e.ldur(TMP1, ctx, 14)?;
            e.sub_imm(TMP1, TMP1, 32, false)?;
            e.stur(TMP1, ctx, 14)
        });
        debug_assert_ne!(fail.get(), 0);
        let fail = self.resolve_beam_label(fail);
        self.code.b(fail);
        self.code.bind(next);
    }

    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:936, OTP-29.1.1.
    fn emit_validate_unicode(
        &mut self,
        next: arinsal_a64::buf::Label,
        fail: arinsal_a64::buf::Label,
        value: Gpr,
    ) {
        debug_assert_ne!(value, TMP);
        let small = |code_point: u64| (code_point << 4) | 0xf;
        self.code.emit(|e| {
            e.and_imm(TMP, value, 0xf)?;
            e.cmp_imm(TMP, 0xf, false)
        });
        self.code.b_cond(Cond::Ne, fail);
        self.code.emit(|e| {
            e.mov_const(TMP, small(0xD800))?;
            e.cmp_reg(value, TMP, Shift::Lsl, 0)
        });
        self.code.b_cond(Cond::Cc, next);
        self.code.emit(|e| {
            e.mov_const(TMP, small(0xDFFF))?;
            e.cmp_reg(value, TMP, Shift::Lsl, 0)
        });
        self.code.b_cond(Cond::Ls, fail);
        self.code.emit(|e| {
            e.mov_const(TMP, small(0x10FFFF))?;
            e.cmp_reg(value, TMP, Shift::Lsl, 0)
        });
        self.code.b_cond(Cond::Hi, fail);
        self.code.b(next);
    }
    /// Extracts and validates one UTF-16 scalar.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp (emit_i_bs_get_utf16), OTP-29.1.1.
    pub fn emit_i_bs_get_utf16(
        &mut self,
        ctx: ArgRegister,
        fail: ArgLabel,
        flags: ArgWord,
        dst: ArgRegister,
    ) {
        self.emit_bs_get_utf16(ctx, fail, flags);
        self.mov_reg_to_arg(dst.into(), ARG1);
    }
    /// Extracts an IEEE binary16, binary32, or binary64 value.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp (emit_i_bs_get_float2), OTP-29.1.1.
    #[allow(clippy::too_many_arguments)]
    pub fn emit_i_bs_get_float2(
        &mut self,
        ctx: ArgRegister,
        fail: ArgLabel,
        live: ArgWord,
        bits: ArgSource,
        flags: ArgWord,
        dst: ArgRegister,
    ) {
        let fail = self.resolve_beam_label(fail);
        self.mov_arg_to_reg(ARG4, ctx.into());
        self.emit_gc_test_preserve(
            ArgWord::new(u64::from(FLOAT_SIZE_OBJECT)),
            live,
            ctx.into(),
            ARG4,
        );
        if self.emit_bs_get_field_size(bits, flags.get() >> 3, fail, ARG2) >= 0 {
            self.code.emit(|e| e.and_imm(ARG4, ARG4, !7));
            let live = live.get() as usize;
            crate::emit_enter_runtime(&mut self.code, live, crate::Update::HEAP);
            self.code.emit(|e| {
                e.mov_reg(ARG1, Gpr::x(21))?;
                e.mov_const(ARG3, flags.get())
            });
            let call = self.fragment_label(addr(crate::raw::erts_bs_get_float_2 as *const ()));
            self.code.bl(call);
            crate::emit_leave_runtime(&mut self.code, live, crate::Update::HEAP);
            self.code.cbz(ARG1, fail);
            self.mov_reg_to_arg(dst.into(), ARG1);
        }
    }

    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:836, OTP-29.1.1.
    fn emit_bs_get_utf8(&mut self, ctx: ArgRegister, fail: ArgLabel) {
        let context = self.source_reg_into(ctx.into(), ARG6);
        let non_ascii = self.code.new_label();
        let short = self.code.new_label();
        let check = self.code.new_label();
        let done = self.code.new_label();

        self.code.emit(|e| {
            e.and_imm(ARG1, context, !7)?;
            e.ldp(ARG3, ARG5, ARG1, 16)?;
            e.ldr_uoff(ARG4, ARG1, 8)?;
            e.and_imm(ARG4, ARG4, !3)?;
            e.sub_reg(ARG2, ARG5, ARG3, Shift::Lsl, 0)?;
            e.cmp_imm(ARG2, 32, false)
        });
        self.code.b_cond(Cond::Cc, short);

        self.emit_read_bits(32, ARG4, ARG3, ARG2);
        self.code.tbnz(ARG2, 63, non_ascii);
        self.code.emit(|e| {
            e.add_imm(ARG3, ARG3, 8, false)?;
            e.str_uoff(ARG3, ARG1, 16)?;
            e.mov_const(ARG1, 0xf)?;
            e.orr_reg(
                ARG1,
                ARG1,
                Shifted {
                    reg: ARG2,
                    shift: Shift::Lsr,
                    amount: 52,
                },
            )
        });
        self.code.b(done);

        self.code.bind(non_ascii);
        self.fragment_call(self.ga(GlobalLabels::BsGetUtf8Shared));
        self.code.b(check);
        self.code.bind(short);
        self.fragment_call(self.ga(GlobalLabels::BsGetUtf8ShortShared));
        self.code.bind(check);
        let fail = self.resolve_beam_label(fail);
        self.code.tbz(ARG1, 0, fail);
        self.code.bind(done);
    }

    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:905, OTP-29.1.1.
    fn emit_bs_get_utf16(&mut self, ctx: ArgRegister, fail: ArgLabel, flags: ArgWord) {
        let context = self.source_reg_into(ctx.into(), TMP1);
        self.code.emit(|e| e.and_imm(ARG1, context, !7));
        let live = NUM_REGISTER_BACKED_XREGS as usize;
        crate::emit_enter_runtime(&mut self.code, live, crate::Update::NONE);
        self.code.emit(|e| e.mov_const(ARG2, flags.get()));
        let call = self.fragment_label(addr(crate::raw::erts_bs_get_utf16 as *const ()));
        self.code.bl(call);
        crate::emit_leave_runtime(&mut self.code, live, crate::Update::NONE);
        let fail = self.resolve_beam_label(fail);
        self.code.cbz(ARG1, fail);
    }
}
