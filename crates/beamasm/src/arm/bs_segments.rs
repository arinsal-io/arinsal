//! `i_bs_match` / `i_bs_match_test_heap`: segment optimiser and emitter.
//!
//! Port of erts/emulator/beam/jit/arm/instr_bs.cpp:2496-3210
//! (`emit_read_bits`, `emit_extract_integer`, `emit_extract_bitstring`,
//! `emit_i_bs_match_test_heap`), OTP-29.1.1.

use super::beam_asm::SUPER_TMP;
use crate::beam_asm_global::GlobalLabels;
use crate::common::args::{ArgLabel, ArgRegister, ArgWord};
use crate::common::bs::{Action, SMALL_BITS, beam_jit_bsm_init, heap_bits_size, opt_bsm_segments};
use crate::module::{ArgVal, BeamModuleAssembler};
use crate::rt::addr;
use arinsal_a64::enc::{Cond, Gpr, Shift, Shifted};

/// `BSF_LITTLE`, `BSF_SIGNED` (erts/emulator/beam/erl_bits.h).
const BSF_LITTLE: u64 = 2;
const BSF_SIGNED: u64 = 4;
/// Offset of `ErlSubBits` fields from the (untagged) pointer.
const BASE_FLAGS_OFFSET: u32 = 8;
const START_OFFSET: i16 = 16;
const END_OFFSET: i16 = 24;
/// `emit_boxed_val`: the box tag is subtracted from field displacements.
const BOXED_TAG: i16 = 2;
/// `ERL_SUB_BITS_FLAG_MASK`.
const SUB_BITS_FLAG_MASK: u64 = 3;
const TAG_PRIMARY_BOXED: u16 = 2;
const TAG_IMMED1_SMALL: u64 = 0xf;
const TAG_IMMED1_SIZE: u8 = 4;
/// Subtags for heap bitstrings and one-word bignums (erl_term.h).
const HEAP_BITS_SUBTAG: u64 = 0x20;
const POS_BIG_SUBTAG: u64 = 0x08;
const NEG_BIG_SUBTAG: u64 = 0x0c;

// Register roles of the erts arm port (beam_asm.hpp:153-172), mapped one to one.
const ARG1: Gpr = Gpr::x(0);
const BIN_BASE: Gpr = Gpr::x(1);
const BIN_POSITION: Gpr = Gpr::x(2);
const BIN_SIZE: Gpr = Gpr::x(3);
const SMALL_TAG: Gpr = Gpr::x(4);
const BITDATA: Gpr = Gpr::x(7);
const TMP1: Gpr = Gpr::x(8);
const TMP2: Gpr = Gpr::x(9);
const TMP3: Gpr = Gpr::x(10);
const TMP4: Gpr = Gpr::x(11);
const TMP5: Gpr = Gpr::x(12);
const HTOP: Gpr = Gpr::x(23);

impl BeamModuleAssembler {
    /// `ctx_reg = load_source(Ctx, scratch)`.
    fn bsm_load_ctx(&mut self, ctx: ArgRegister, scratch: Gpr) -> Gpr {
        self.source_reg_into(ctx.into(), scratch)
    }

    /// `cmp(reg, value)` with `SUPER_TMP` for constants that need materialising.
    fn bsm_cmp(&mut self, reg: Gpr, value: u64) {
        if value <= 0xfff {
            self.code.emit(|e| e.cmp_imm(reg, value as u16, false));
        } else if value <= 0xfff_000 && value & 0xfff == 0 {
            self.code
                .emit(|e| e.cmp_imm(reg, (value >> 12) as u16, true));
        } else {
            let tmp = if reg.width == arinsal_a64::enc::Width::X64 {
                SUPER_TMP
            } else {
                Gpr::w(SUPER_TMP.number)
            };
            self.code.emit(|e| {
                e.mov_const(tmp, value)?;
                e.cmp_reg(reg, tmp, Shift::Lsl, 0)
            });
        }
    }

    /// `add(dst, src, value)` / `sub(dst, src, value)` as the erts `add`/`sub` helpers.
    fn bsm_add_sub(&mut self, dst: Gpr, src: Gpr, value: u64, sub: bool) {
        if value == 0 {
            if dst != src {
                self.code.emit(|e| e.mov_reg(dst, src));
            }
        } else if value <= 0xfff {
            self.code.emit(|e| {
                if sub {
                    e.sub_imm(dst, src, value as u16, false)
                } else {
                    e.add_imm(dst, src, value as u16, false)
                }
            });
        } else if value <= 0xfff_000 && value & 0xfff == 0 {
            self.code.emit(|e| {
                if sub {
                    e.sub_imm(dst, src, (value >> 12) as u16, true)
                } else {
                    e.add_imm(dst, src, (value >> 12) as u16, true)
                }
            });
        } else {
            self.code.emit(|e| {
                e.mov_const(SUPER_TMP, value)?;
                if sub {
                    e.sub_reg(dst, src, SUPER_TMP, Shift::Lsl, 0)
                } else {
                    e.add_reg(dst, src, SUPER_TMP, Shift::Lsl, 0)
                }
            });
        }
    }

    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:2496, OTP-29.1.1.
    pub(super) fn emit_read_bits(&mut self, bits: u64, base: Gpr, offset: Gpr, bitdata: Gpr) {
        self.emit_read_bits_with(bits, base, offset, bitdata, [TMP2, TMP4, TMP5]);
    }

    /// `emit_read_bits` with its scratch registers `[ptr, bit_offset, tmp]` (erts' `TMP2`,
    /// `TMP4`, `TMP5`) given by the caller. `offset` is read before any of them is written.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:2496 (emit_read_bits), OTP-29.1.1.
    pub(super) fn emit_read_bits_with(
        &mut self,
        bits: u64,
        base: Gpr,
        offset: Gpr,
        bitdata: Gpr,
        scratch: [Gpr; 3],
    ) {
        let handle_partial = self.code.new_label();
        let rev64 = self.code.new_label();
        let shift = self.code.new_label();
        let read_done = self.code.new_label();

        let mut need_rev64 = false;
        let mut need_shift = true;

        let [ptr, bit_offset, tmp] = scratch;
        let tmp_w = Gpr::w(tmp.number);
        let bitdata_w = Gpr::w(bitdata.number);
        let num_partial = (bits % 8) as u16;
        debug_assert!((1..=64).contains(&bits));

        self.code
            .emit(|e| e.add_reg(ptr, base, offset, Shift::Lsr, 3));

        if bits <= 8 {
            self.code.emit(|e| e.ands_imm(bit_offset, offset, 7));
            if num_partial == 0 {
                self.code.b_cond(Cond::Ne, handle_partial);
            } else if num_partial > 1 {
                self.code
                    .emit(|e| e.cmp_imm(bit_offset, 8 - num_partial, false));
                self.code.b_cond(Cond::Gt, handle_partial);
            }
            self.code.emit(|e| e.ldrb_uoff(bitdata_w, ptr, 0));
            if num_partial == 0 {
                self.code.emit(|e| e.rev64(bitdata, bitdata));
                self.code.b(read_done);
            } else if num_partial > 1 {
                self.code.b(rev64);
            }
            self.code.bind(handle_partial);
            if num_partial != 1 {
                self.code.emit(|e| e.ldrh_uoff(bitdata_w, ptr, 0));
            }
            need_rev64 = true;
        } else if bits <= 16 {
            self.code.emit(|e| {
                e.ands_imm(bit_offset, offset, 7)?;
                e.ldrh_uoff(bitdata_w, ptr, 0)?;
                e.rev64(bitdata, bitdata)
            });
            self.code.b_cond(Cond::Eq, read_done);
            self.code.bind(handle_partial);
            if num_partial > 1 {
                self.code
                    .emit(|e| e.cmp_imm(bit_offset, 8 - num_partial, false));
                self.code.b_cond(Cond::Le, shift);
            }
            if num_partial != 1 {
                self.code.emit(|e| {
                    e.ldrb_uoff(tmp_w, ptr, 2)?;
                    e.orr_reg(
                        bitdata,
                        bitdata,
                        Shifted {
                            reg: tmp,
                            shift: Shift::Lsl,
                            amount: 40,
                        },
                    )
                });
            }
        } else if bits <= 24 {
            self.code.emit(|e| e.ands_imm(bit_offset, offset, 7));
            if num_partial == 0 {
                self.code.b_cond(Cond::Ne, handle_partial);
            } else if num_partial > 1 {
                self.code
                    .emit(|e| e.cmp_imm(bit_offset, 8 - num_partial, false));
                self.code.b_cond(Cond::Gt, handle_partial);
            }
            self.code.emit(|e| {
                e.ldrh_uoff(bitdata_w, ptr, 0)?;
                e.ldrb_uoff(tmp_w, ptr, 2)?;
                e.orr_reg(
                    bitdata,
                    bitdata,
                    Shifted {
                        reg: tmp,
                        shift: Shift::Lsl,
                        amount: 16,
                    },
                )
            });
            if num_partial == 0 {
                self.code.emit(|e| e.rev64(bitdata, bitdata));
                self.code.b(read_done);
            } else if num_partial > 1 {
                self.code.b(rev64);
            }
            self.code.bind(handle_partial);
            if num_partial != 1 {
                self.code.emit(|e| e.ldr_uoff(bitdata_w, ptr, 0));
            }
            need_rev64 = true;
        } else if bits <= 32 {
            self.code.emit(|e| {
                e.ands_imm(bit_offset, offset, 7)?;
                e.ldr_uoff(bitdata_w, ptr, 0)?;
                e.rev64(bitdata, bitdata)
            });
            self.code.b_cond(Cond::Eq, read_done);
            self.code.bind(handle_partial);
            if num_partial > 0 {
                self.code
                    .emit(|e| e.cmp_imm(bit_offset, 8 - num_partial, false));
                self.code.b_cond(Cond::Le, shift);
            }
            if num_partial != 1 {
                self.code.emit(|e| {
                    e.ldrb_uoff(tmp_w, ptr, 4)?;
                    e.orr_reg(
                        bitdata,
                        bitdata,
                        Shifted {
                            reg: tmp,
                            shift: Shift::Lsl,
                            amount: 24,
                        },
                    )
                });
            }
        } else if bits <= 40 {
            self.code.emit(|e| {
                e.ands_imm(bit_offset, offset, 7)?;
                e.ldr_uoff(bitdata_w, ptr, 0)?;
                e.rev64(bitdata, bitdata)
            });
            if num_partial == 0 {
                self.code.b_cond(Cond::Ne, handle_partial);
            } else if num_partial > 1 {
                self.code
                    .emit(|e| e.cmp_imm(bit_offset, 8 - num_partial, false));
                self.code.b_cond(Cond::Gt, handle_partial);
            }
            self.code.emit(|e| {
                e.ldrb_uoff(tmp_w, ptr, 4)?;
                e.orr_reg(
                    bitdata,
                    bitdata,
                    Shifted {
                        reg: tmp,
                        shift: Shift::Lsl,
                        amount: 24,
                    },
                )
            });
            if num_partial == 0 {
                self.code.b(read_done);
            } else if num_partial > 1 {
                self.code.b(shift);
            }
            self.code.bind(handle_partial);
            if num_partial != 1 {
                self.code.emit(|e| {
                    e.ldrh_uoff(tmp_w, ptr, 4)?;
                    e.rev16(tmp_w, tmp_w)?;
                    e.orr_reg(
                        bitdata,
                        bitdata,
                        Shifted {
                            reg: tmp,
                            shift: Shift::Lsl,
                            amount: 16,
                        },
                    )
                });
            }
        } else if bits <= 48 {
            self.code.emit(|e| {
                e.ands_imm(bit_offset, offset, 7)?;
                e.ldr_uoff(bitdata_w, ptr, 0)?;
                e.ldrh_uoff(tmp_w, ptr, 4)?;
                e.orr_reg(
                    bitdata,
                    bitdata,
                    Shifted {
                        reg: tmp,
                        shift: Shift::Lsl,
                        amount: 32,
                    },
                )?;
                e.rev64(bitdata, bitdata)
            });
            self.code.b_cond(Cond::Eq, read_done);
            self.code.bind(handle_partial);
            if num_partial > 1 {
                self.code
                    .emit(|e| e.cmp_imm(bit_offset, 8 - num_partial, false));
                self.code.b_cond(Cond::Le, shift);
            }
            if num_partial != 1 {
                self.code.emit(|e| {
                    e.ldrb_uoff(tmp_w, ptr, 6)?;
                    e.orr_reg(
                        bitdata,
                        bitdata,
                        Shifted {
                            reg: tmp,
                            shift: Shift::Lsl,
                            amount: 8,
                        },
                    )
                });
            }
        } else if bits <= 56 {
            self.code.emit(|e| e.ands_imm(bit_offset, offset, 7));
            if num_partial == 0 {
                self.code.b_cond(Cond::Ne, handle_partial);
            } else if num_partial > 1 {
                self.code
                    .emit(|e| e.cmp_imm(bit_offset, 8 - num_partial, false));
                self.code.b_cond(Cond::Gt, handle_partial);
            }
            self.code.emit(|e| {
                e.ldur(bitdata, ptr, -1)?;
                e.lsr_imm(bitdata, bitdata, 8)
            });
            self.code.b(rev64);
            self.code.bind(handle_partial);
            if num_partial != 1 {
                self.code.emit(|e| e.ldr_uoff(bitdata, ptr, 0));
            }
            need_rev64 = true;
        } else {
            self.code.emit(|e| {
                e.ands_imm(bit_offset, offset, 7)?;
                e.ldr_uoff(bitdata, ptr, 0)?;
                e.rev64(bitdata, bitdata)
            });
            if num_partial == 0 {
                self.code.b_cond(Cond::Eq, read_done);
            } else if num_partial == 1 {
                self.code.b(shift);
            } else {
                self.code
                    .emit(|e| e.cmp_imm(bit_offset, 8 - num_partial, false));
                self.code.b_cond(Cond::Le, shift);
            }
            self.code.bind(handle_partial);
            if num_partial != 1 {
                self.code.emit(|e| {
                    e.ldrb_uoff(tmp_w, ptr, 8)?;
                    e.lsl_reg(bitdata, bitdata, bit_offset)?;
                    e.lsl_reg(tmp, tmp, bit_offset)?;
                    e.orr_reg(
                        bitdata,
                        bitdata,
                        Shifted {
                            reg: tmp,
                            shift: Shift::Lsr,
                            amount: 8,
                        },
                    )
                });
                if bits == 64 {
                    // Simplified reading of a 64-bit word.
                    need_rev64 = false;
                    need_shift = false;
                } else {
                    self.code.b(read_done);
                }
            }
        }

        self.code.bind(rev64);
        if need_rev64 {
            self.code.emit(|e| e.rev64(bitdata, bitdata));
        }
        // Shift the read data into the most significant bits of the word.
        self.code.bind(shift);
        if need_shift {
            self.code.emit(|e| e.lsl_reg(bitdata, bitdata, bit_offset));
        }
        self.code.bind(read_done);
    }

    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:2750, OTP-29.1.1.
    fn emit_extract_integer(
        &mut self,
        bitdata: Gpr,
        small_tag: Gpr,
        flags: u64,
        position: u64,
        bits: u64,
        dst: ArgRegister,
    ) {
        let mut flags = flags;
        let dst = ArgVal::from(dst);
        let dst_reg = self.init_destination(dst, TMP1);

        if bits <= 8 {
            // Endian does not matter for values that fit in a byte.
            flags &= !BSF_LITTLE;
        }

        // Optimize extraction of the first segment after a read.
        if bits > 0
            && bits < SMALL_BITS
            && position + bits == 64
            && flags & (BSF_LITTLE | BSF_SIGNED) == 0
        {
            let amount = (position - u64::from(TAG_IMMED1_SIZE)) as u8;
            self.code.emit(|e| {
                e.orr_reg(
                    dst_reg,
                    small_tag,
                    Shifted {
                        reg: bitdata,
                        shift: Shift::Lsr,
                        amount,
                    },
                )
            });
            return self.store_register(dst, dst_reg);
        }

        let big = self.code.new_label();
        let done = self.code.new_label();
        let data_reg = self.emit_extract_integer_data(bitdata, flags, position, bits, [TMP2, TMP3]);

        // Handle segments whose values might not fit in a small integer.
        if bits >= SMALL_BITS {
            if flags & BSF_SIGNED != 0 {
                self.code.emit(|e| {
                    e.adds_reg(
                        TMP3,
                        Gpr::xzr(),
                        data_reg,
                        Shift::Lsr,
                        (SMALL_BITS - 1) as u8,
                    )?;
                    // _TAG_IMMED1_MASK << 1 | 1, NZCV::kEqual
                    e.ccmp_imm(TMP3, 0x1f, 0b0100, Cond::Ne)
                });
                self.code.b_cond(Cond::Ne, big);
            } else {
                self.code
                    .emit(|e| e.lsr_imm(TMP3, data_reg, (SMALL_BITS - 1) as u8));
                self.code.cbnz(TMP3, big);
            }
        }

        // Tag and store the extracted small integer.
        self.code.emit(|e| {
            e.orr_reg(
                dst_reg,
                small_tag,
                Shifted {
                    reg: data_reg,
                    shift: Shift::Lsl,
                    amount: TAG_IMMED1_SIZE,
                },
            )
        });

        if bits >= SMALL_BITS {
            self.code.b(done);
            // Handle a bignum (up to 64 bits).
            self.code.bind(big);
            self.code
                .emit(|e| e.add_imm(dst_reg, HTOP, TAG_PRIMARY_BOXED, false));
            let pos_header = (1 << 6) | POS_BIG_SUBTAG;
            let neg_header = (1 << 6) | NEG_BIG_SUBTAG;
            self.code.emit(|e| e.mov_const(TMP3, pos_header));
            if flags & BSF_SIGNED == 0 {
                self.code.emit(|e| e.stp_post(TMP3, data_reg, HTOP, 16));
            } else {
                let store = self.code.new_label();
                self.code
                    .emit(|e| e.adds_reg(TMP2, data_reg, Gpr::xzr(), Shift::Lsl, 0));
                self.code.b_cond(Cond::Pl, store);
                self.code.emit(|e| {
                    e.mov_const(TMP3, neg_header)?;
                    e.neg(TMP2, TMP2)
                });
                self.code.bind(store);
                self.code.emit(|e| e.stp_post(TMP3, TMP2, HTOP, 16));
            }
        } else {
            self.code.bind(big);
        }
        self.code.bind(done);
        self.store_register(dst, dst_reg)
    }

    /// The integer value of the `bits` at `position` of `bitdata` (`flags` with `BSF_LITTLE`
    /// already cleared for a byte or less), endianness and sign applied: the first steps of
    /// `emit_extract_integer`, up to its small test. Writes the scratch `[t2, t3]` (erts' `TMP2`
    /// and `TMP3`) and returns the register holding the value (`t2`, `bitdata` or `xzr`).
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:2750 (emit_extract_integer), OTP-29.1.1.
    pub(super) fn emit_extract_integer_data(
        &mut self,
        bitdata: Gpr,
        flags: u64,
        position: u64,
        bits: u64,
        scratch: [Gpr; 2],
    ) -> Gpr {
        let [t2, t3] = scratch;
        let num_partial = (bits % 8) as u8;
        let num_complete = (8 * (bits / 8)) as u8;

        let mut data_reg = match bits {
            0 => Gpr::xzr(),
            64 => bitdata,
            _ => {
                match flags & (BSF_SIGNED | BSF_LITTLE) {
                    BSF_SIGNED => self
                        .code
                        .emit(|e| e.sbfx(t2, bitdata, position as u8, bits as u8)),
                    _ => self
                        .code
                        .emit(|e| e.ubfx(t2, bitdata, position as u8, bits as u8)),
                }
                t2
            }
        };

        // If this segment is little-endian, reverse endianness.
        if flags & BSF_LITTLE != 0 {
            if bits == 16 {
                self.code.emit(|e| e.rev16(t2, data_reg));
            } else if bits == 32 {
                self.code.emit(|e| e.rev32(t2, data_reg));
            } else if num_partial == 0 {
                self.code.emit(|e| {
                    e.rev64(t2, data_reg)?;
                    e.lsr_imm(t2, t2, (64 - bits) as u8)
                });
            } else {
                self.code.emit(|e| {
                    e.ubfiz(t3, data_reg, num_complete, num_partial)?;
                    e.ubfx(t2, data_reg, num_partial, num_complete)?;
                    e.rev64(t2, t2)?;
                    e.orr_reg(
                        t2,
                        t3,
                        Shifted {
                            reg: t2,
                            shift: Shift::Lsr,
                            amount: 64 - num_complete,
                        },
                    )
                });
            }
            data_reg = t2;
        }

        // Sign-extend the number if the segment is signed and little-endian.
        if flags & (BSF_SIGNED | BSF_LITTLE) == (BSF_SIGNED | BSF_LITTLE) && 0 < bits && bits < 64 {
            self.code.emit(|e| e.sbfx(t2, data_reg, 0, bits as u8));
            data_reg = t2;
        }
        data_reg
    }

    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:2881, OTP-29.1.1.
    fn emit_extract_bitstring(&mut self, bitdata: Gpr, position: u64, bits: u64, dst: ArgRegister) {
        let dst = ArgVal::from(dst);
        let dst_reg = self.init_destination(dst, TMP1);
        match position {
            0 => self.code.emit(|e| e.mov_const(TMP4, 0)),
            64 => self.code.emit(|e| e.mov_reg(TMP4, bitdata)),
            _ => self.code.emit(|e| e.ror_imm(TMP4, bitdata, position as u8)),
        }
        let header = ((heap_bits_size(bits) - 1) << 6) | HEAP_BITS_SUBTAG;
        self.code.emit(|e| {
            e.add_imm(dst_reg, HTOP, TAG_PRIMARY_BOXED, false)?;
            e.mov_const(TMP2, header)?;
            e.mov_const(TMP3, bits)?;
            e.stp_post(TMP2, TMP3, HTOP, 16)
        });
        if bits > 0 {
            self.code.emit(|e| {
                e.rev64(TMP4, TMP4)?;
                e.str_post(TMP4, HTOP, 8)
            });
        }
        self.store_register(dst, dst_reg)
    }

    /// `i_bs_match Fail Ctx {commands}`: `i_bs_match_test_heap` without a heap test.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp (emit_i_bs_match), OTP-29.1.1.
    pub fn emit_i_bs_match(&mut self, fail: ArgLabel, ctx: ArgRegister, list: &[ArgVal]) {
        self.emit_i_bs_match_test_heap(fail, ctx, ArgWord::new(0), ArgWord::new(0), list)
    }

    /// `i_bs_match_test_heap Fail Ctx Need Live {commands}`: the segments of a binary match,
    /// planned by `beam_jit_bsm_init` and `beam_jit_opt_bsm_segments`.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp (emit_i_bs_match_test_heap), OTP-29.1.1.
    pub fn emit_i_bs_match_test_heap(
        &mut self,
        fail: ArgLabel,
        ctx: ArgRegister,
        need: ArgWord,
        live: ArgWord,
        list: &[ArgVal],
    ) {
        let segments = beam_jit_bsm_init(list, |index| self.beamfile_get_literal(index));

        let segments = opt_bsm_segments(&segments, need.get(), live.get() as u32);

        let mut position_is_valid = false;
        let mut small_tag_valid = false;
        let mut offset_in_bitdata: u64 = 0;
        let fail_label = self.resolve_beam_label(fail);

        for seg in segments {
            match seg.action {
                Action::EnsureAtLeast => {
                    let ctx_reg = self.bsm_load_ctx(ctx, TMP1);
                    let stride = seg.size;
                    let unit = seg.unit;
                    debug_assert!(unit != 0, "bitstring match unit must be nonzero");
                    self.code.emit(|e| {
                        e.ldur(BIN_POSITION, ctx_reg, START_OFFSET - BOXED_TAG)?;
                        e.ldur(BIN_SIZE, ctx_reg, END_OFFSET - BOXED_TAG)?;
                        e.sub_reg(TMP5, BIN_SIZE, BIN_POSITION, Shift::Lsl, 0)
                    });
                    if stride != 0 {
                        self.bsm_cmp(TMP5, stride);
                        self.code.b_cond(Cond::Cc, fail_label);
                    }
                    if unit != 1 {
                        if stride % unit != 0 {
                            self.bsm_add_sub(TMP5, TMP5, stride, true);
                        }
                        if !unit.is_power_of_two() {
                            self.code.emit(|e| {
                                e.mov_const(TMP4, unit)?;
                                e.udiv(TMP3, TMP5, TMP4)?;
                                e.msub(TMP5, TMP3, TMP4, TMP5)
                            });
                            self.code.cbnz(TMP5, fail_label);
                        } else {
                            self.code.emit(|e| e.tst_imm(TMP5, unit - 1));
                            self.code.b_cond(Cond::Ne, fail_label);
                        }
                    }
                    position_is_valid = true;
                }
                Action::EnsureExactly => {
                    let ctx_reg = self.bsm_load_ctx(ctx, TMP1);
                    let size = seg.size;
                    self.code.emit(|e| {
                        e.ldur(BIN_POSITION, ctx_reg, START_OFFSET - BOXED_TAG)?;
                        e.ldur(TMP3, ctx_reg, END_OFFSET - BOXED_TAG)
                    });
                    if size != 0 {
                        self.code
                            .emit(|e| e.sub_reg(TMP1, TMP3, BIN_POSITION, Shift::Lsl, 0));
                        self.bsm_cmp(TMP1, size);
                    } else {
                        self.code
                            .emit(|e| e.subs_reg(TMP1, TMP3, BIN_POSITION, Shift::Lsl, 0));
                    }
                    self.code.b_cond(Cond::Ne, fail_label);
                    position_is_valid = true;
                }
                Action::Eq => {
                    offset_in_bitdata -= seg.size;
                    let cmp_reg = if seg.size == 0 {
                        Gpr::xzr()
                    } else if seg.size == 64 {
                        BITDATA
                    } else {
                        self.code.emit(|e| {
                            e.ubfx(TMP1, BITDATA, offset_in_bitdata as u8, seg.size as u8)
                        });
                        TMP1
                    };
                    if seg.size == 32 {
                        let reg = Gpr::w(cmp_reg.number);
                        self.bsm_cmp(reg, seg.unit);
                    } else {
                        self.bsm_cmp(cmp_reg, seg.unit);
                    }
                    self.code.b_cond(Cond::Ne, fail_label);
                }
                Action::TestHeap => {
                    self.emit_gc_test(
                        crate::common::args::ArgWord::new(0),
                        crate::common::args::ArgWord::new(seg.size),
                        crate::common::args::ArgWord::new(u64::from(seg.live.unwrap_or(0))),
                    );
                    position_is_valid = false;
                    small_tag_valid = false;
                }
                Action::Read => {
                    offset_in_bitdata = 64;
                    if seg.size != 0 {
                        let ctx_reg = self.bsm_load_ctx(ctx, ARG1);
                        self.bsm_read_with_ctx(ctx_reg, &mut position_is_valid, seg.size);
                    }
                }
                Action::ExtractBitstring => {
                    let bits = seg.size;
                    self.emit_extract_bitstring(
                        BITDATA,
                        offset_in_bitdata,
                        bits,
                        seg.dst.expect("extract has a destination").r#as(),
                    );
                    offset_in_bitdata -= bits;
                }
                Action::ExtractInteger => {
                    if !small_tag_valid {
                        small_tag_valid = true;
                        self.code.emit(|e| e.mov_const(SMALL_TAG, TAG_IMMED1_SMALL));
                    }
                    offset_in_bitdata -= seg.size;
                    self.emit_extract_integer(
                        BITDATA,
                        SMALL_TAG,
                        seg.flags,
                        offset_in_bitdata,
                        seg.size,
                        seg.dst.expect("extract has a destination").r#as(),
                    );
                }
                Action::ReadInteger => {
                    if seg.size != 0 {
                        let ctx_reg = self.bsm_load_ctx(ctx, ARG1);
                        self.bsm_read_with_ctx(ctx_reg, &mut position_is_valid, seg.size);
                    }
                    offset_in_bitdata = 64 - seg.size;
                    self.code.emit(|e| e.mov_const(SMALL_TAG, TAG_IMMED1_SMALL));
                    self.emit_extract_integer(
                        BITDATA,
                        SMALL_TAG,
                        seg.flags,
                        offset_in_bitdata,
                        seg.size,
                        seg.dst.expect("read integer has a destination").r#as(),
                    );
                }
                Action::GetInteger => {
                    let live = seg.live.expect("wide integer extraction has liveness") as usize;
                    let context = self.bsm_load_ctx(ctx, TMP1);
                    self.code.emit(|e| {
                        e.mov_reg(ARG1, Gpr::x(21))?;
                        e.mov_const(Gpr::x(1), seg.size)?;
                        e.mov_const(Gpr::x(2), seg.flags)?;
                        e.and_imm(Gpr::x(3), context, !7)
                    });
                    crate::emit_enter_runtime(&mut self.code, live, crate::Update::HEAP);
                    let call =
                        self.fragment_label(addr(crate::raw::erts_bs_get_integer_2 as *const ()));
                    self.code.bl(call);
                    crate::emit_leave_runtime(&mut self.code, live, crate::Update::HEAP);
                    self.mov_reg_to_arg(
                        seg.dst.expect("wide integer extraction has a destination"),
                        ARG1,
                    );
                    position_is_valid = false;
                    small_tag_valid = false;
                }
                Action::GetBitstring => {
                    debug_assert!(seg.size > 64);
                    self.emit_bs_build_sub_bitstring(
                        ctx,
                        seg.dst
                            .expect("bitstring extraction has a destination")
                            .r#as(),
                        seg.live.expect("bitstring extraction has liveness"),
                        seg.size,
                    );
                    position_is_valid = false;
                    small_tag_valid = false;
                }
                Action::GetTail => {
                    self.mov_arg_to_reg(ARG1, ctx.into());
                    self.fragment_call(self.ga(GlobalLabels::BsGetTailShared));
                    self.mov_reg_to_arg(seg.dst.expect("tail extraction has a destination"), ARG1);
                    position_is_valid = false;
                    small_tag_valid = false;
                }
                Action::Skip => {
                    let ctx_reg = self.bsm_load_ctx(ctx, TMP1);
                    if !position_is_valid {
                        self.code
                            .emit(|e| e.ldur(BIN_POSITION, ctx_reg, START_OFFSET - BOXED_TAG));
                        position_is_valid = true;
                    }
                    self.bsm_add_sub(BIN_POSITION, BIN_POSITION, seg.size, false);
                    self.code
                        .emit(|e| e.stur(BIN_POSITION, ctx_reg, START_OFFSET - BOXED_TAG));
                }
                Action::Drop => {
                    offset_in_bitdata -= seg.size;
                }
            }
        }
    }

    /// Shared part of READ and READ_INTEGER (instr_bs.cpp:3024-3041, 3073-3090).
    fn bsm_read_with_ctx(&mut self, ctx_reg: Gpr, position_is_valid: &mut bool, bits: u64) {
        if !*position_is_valid {
            self.code
                .emit(|e| e.ldur(BIN_POSITION, ctx_reg, START_OFFSET - BOXED_TAG));
            *position_is_valid = true;
        }
        self.code.emit(|e| {
            e.ldur(BIN_BASE, ctx_reg, BASE_FLAGS_OFFSET as i16 - BOXED_TAG)?;
            e.and_imm(BIN_BASE, BIN_BASE, !SUB_BITS_FLAG_MASK)
        });
        self.emit_read_bits(bits, BIN_BASE, BIN_POSITION, BITDATA);
        self.bsm_add_sub(BIN_POSITION, BIN_POSITION, bits, false);
        self.code
            .emit(|e| e.stur(BIN_POSITION, ctx_reg, START_OFFSET - BOXED_TAG));
    }
}
