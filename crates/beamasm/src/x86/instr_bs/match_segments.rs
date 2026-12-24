//! The compiled segment reads of `i_bs_match` and `i_bs_match_test_heap`: `read_bits`,
//! `read_integer`, `extract_integer` and `extract_bitstring` fuse the segments of one match into
//! loads from the bit data.
//!
//! Port of erts/emulator/beam/jit/x86/instr_bs.cpp, OTP-29.1.1.

use super::{
    BSF_LITTLE, BSF_SIGNED, ERL_SUB_BITS_FLAG_MASK, NEG_BIG_SUBTAG, POS_BIG_SUBTAG,
    SUB_BITS_BASE_FLAGS, SUB_BITS_END, SUB_BITS_ORIG, SUB_BITS_START, TAG_IMMED1_MASK,
    TAG_IMMED1_SIZE, TAG_IMMED1_SMALL, TAG_PTR_MASK, boxed, header_heap_bits, make_header,
    make_small,
};
use crate::common::args::{ArgLabel, ArgRegister, ArgVal, ArgWord};
use crate::common::bs::{
    Action, ERL_ONHEAP_BITS_LIMIT, SMALL_BITS, beam_jit_bsm_init, opt_bsm_segments,
};
use crate::x86::beam_asm::register::{
    ARG1, ARG2, ARG3, ARG4, ARG5, ARG6, C_P, HTOP, RET, RETB, RETD,
};
use crate::x86::beam_asm::{BeamAssembler, CpuFeature, Disp, TAG_PRIMARY_BOXED, Update, process};
use crate::x86::beam_asm_global::GlobalLabels;
use crate::x86::beam_asm_module::BeamModuleAssembler;
use crate::x86::rt::{addr, erts_bs_get_integer_2, erts_build_sub_bitstring};
use arinsal_x64::enc;
use arinsal_x64::enc::{CondCode, Gp, Mem, byte_ptr, dword_ptr, qword_ptr};

impl BeamModuleAssembler {
    /// Reads `bits` (at most 64) from `bin_base` at the bit offset in `bin_offset` (RCX) into
    /// the most significant bits of `bitdata`.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:2673-2799 (emit_read_bits), OTP-29.1.1.
    pub(in crate::x86) fn emit_read_bits(
        &mut self,
        bits: u64,
        bin_base: Gp,
        bin_offset: Gp,
        bitdata: Gp,
    ) {
        let movbe = BeamAssembler::has_cpu_feature(CpuFeature::Movbe);
        let a = &mut self.asm;
        let read_done = a.new_label();
        let num_partial = bits % 8;
        let num_bytes_to_read = Disp::try_from(bits.div_ceil(8))
            .expect("bit data fits one register")
            .get();
        assert_eq!(bin_offset, enc::RCX);

        a.emit(|e| e.mov_rr(RET, bin_offset));
        a.emit(|e| e.shr_ri(RET, 3));
        if num_bytes_to_read != 1 {
            a.emit(|e| e.add_rr(bin_base, RET));
        }
        a.emit(|e| e.and_ri(bin_offset.r32(), 7));

        // Reading 8 or 9 bytes.
        if num_bytes_to_read == 8 {
            let src = qword_ptr(bin_base, num_bytes_to_read - 8);
            if movbe {
                a.emit(|e| e.movbe_rm(bitdata, src));
            } else {
                a.emit(|e| e.mov_rm(bitdata, src));
                a.emit(|e| e.bswap(bitdata));
            }
            a.emit(|e| e.shl_rr(bitdata, enc::CL));

            a.emit(|e| e.test_ri(enc::CL, 7));
            if num_partial == 0 {
                // Byte-sized segment: an unaligned offset always needs an extra byte.
                a.jcc(CondCode::E, read_done);
            } else if num_partial > 1 {
                // Test whether an additional byte is needed.
                a.emit(|e| e.cmp_ri(bin_offset.r32(), 8 - num_partial as i64));
                a.jcc(CondCode::LE, read_done);
            }

            if num_partial != 1 {
                // Read an extra byte.
                a.emit(|e| e.movzx_rm(RETD, byte_ptr(bin_base, 8)));
                a.emit(|e| e.shl_rr(RETD, enc::CL));
                a.emit(|e| e.shr_ri(RETD, 8));
                a.emit(|e| e.or_rr(bitdata, RET));
            }

            return {
                a.bind(read_done);
            };
        }

        // Reading up to 7 bytes.
        let handle_partial = a.new_label();
        let swap = a.new_label();
        let shift = a.new_label();

        if num_partial == 0 {
            // Byte-sized segment: an unaligned offset always needs an extra byte.
            a.jcc(CondCode::NE, handle_partial);
        } else if num_partial > 1 {
            a.emit(|e| e.cmp_ri(bin_offset.r32(), 8 - num_partial as i64));
            a.jcc(CondCode::G, handle_partial);
        }

        // No extra byte needed.
        if num_bytes_to_read == 1 {
            a.emit(|e| e.movzx_rm(bitdata.r32(), Mem::base_index(bin_base, RET, 0, 0, 1)));
            if num_partial == 0 {
                a.emit(|e| e.bswap(bitdata));
                a.short_jmp(read_done);
            } else if num_partial > 1 {
                a.short_jmp(swap);
            }
        } else if num_bytes_to_read <= 4 {
            let src = dword_ptr(bin_base, num_bytes_to_read - 4);
            if movbe {
                a.emit(|e| e.movbe_rm(bitdata.r32(), src));
            } else {
                a.emit(|e| e.mov_rm(bitdata.r32(), src));
                a.emit(|e| e.bswap(bitdata.r32()));
            }
            a.emit(|e| e.add_ri(bin_offset.r32(), i64::from(64 - 8 * num_bytes_to_read)));
            a.short_jmp(shift);
        } else {
            let src = qword_ptr(bin_base, num_bytes_to_read - 8);
            if movbe {
                a.emit(|e| e.movbe_rm(bitdata, src));
            } else {
                a.emit(|e| e.mov_rm(bitdata, src));
                a.emit(|e| e.bswap(bitdata));
            }
            assert!(num_bytes_to_read < 8);
            a.emit(|e| e.add_ri(bin_offset.r32(), i64::from(64 - 8 * num_bytes_to_read)));
            a.short_jmp(shift);
        }

        // An extra byte is needed, and a shift.
        a.bind(handle_partial);
        if num_partial != 1 {
            if num_bytes_to_read == 1 {
                a.emit(|e| e.mov_rm(bitdata.r16(), Mem::base_index(bin_base, RET, 0, 0, 2)));
            } else {
                assert!(num_bytes_to_read < 8);
                a.emit(|e| e.mov_rm(bitdata, qword_ptr(bin_base, num_bytes_to_read - 7)));
                a.emit(|e| e.shr_ri(bitdata, i64::from(64 - 8 * (num_bytes_to_read + 1))));
            }
        }

        a.bind(swap);
        a.emit(|e| e.bswap(bitdata));

        // Shift the read data into the most significant bits of the word.
        a.bind(shift);
        a.emit(|e| e.shl_rr(bitdata, enc::CL));

        a.bind(read_done);
    }

    /// Reads an integer of a common size (8, 16 or 32 bits) and stores it as a small: the
    /// case of a single integer extracted from a binary. Clobbers `bin_base`, `bin_offset`,
    /// `tmp` and RET.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:2801-2958 (emit_read_integer),
    // OTP-29.1.1.
    fn emit_read_integer(
        &mut self,
        bin_base: Gp,
        bin_offset: Gp,
        tmp: Gp,
        flags: u64,
        bits: u64,
        dst: ArgVal,
    ) {
        self.emit_read_integer_ret(bin_base, bin_offset, tmp, flags, bits);
        self.mov_arg_from_reg(dst, RET)
    }

    /// [`Self::emit_read_integer`] leaving the tagged small in RET (the region emitters store
    /// it themselves).
    pub(in crate::x86) fn emit_read_integer_ret(
        &mut self,
        bin_base: Gp,
        bin_offset: Gp,
        tmp: Gp,
        flags: u64,
        bits: u64,
    ) {
        let movbe = BeamAssembler::has_cpu_feature(CpuFeature::Movbe);
        let signed = flags & BSF_SIGNED != 0;
        let little = flags & BSF_LITTLE != 0;
        let a = &mut self.asm;
        let handle_unaligned = a.new_label();
        let store = a.new_label();

        a.emit(|e| e.mov_rr(tmp, bin_offset));
        a.emit(|e| e.shr_ri(tmp, 3));
        a.emit(|e| e.and_ri(bin_offset.r32(), 7));
        assert_eq!(bin_offset, enc::RCX);

        match bits {
            8 => {
                let address = Mem::base_index(bin_base, tmp, 0, 0, 1);
                if !signed {
                    a.emit(|e| e.movzx_rm(RETD, address));
                } else {
                    a.emit(|e| e.movsx_rm(RET, address));
                }
                a.short_jcc(CondCode::E, store);

                a.bind(handle_unaligned);
                let address = Mem::base_index(bin_base, tmp, 0, 0, 2);
                if movbe {
                    a.emit(|e| e.movbe_rm(RET.r16(), address));
                } else {
                    a.emit(|e| e.mov_rm(RET.r16(), address));
                    a.emit(|e| e.xchg_rr(enc::AL, enc::AH));
                }
                a.emit(|e| e.shl_rr(RETD, enc::CL));
                a.emit(|e| e.mov_rr(enc::AL, enc::AH));
                if !signed {
                    a.emit(|e| e.movzx_rr(RETD, RETB));
                } else {
                    a.emit(|e| e.movsx_rr(RET, RETB));
                }
            }
            16 => {
                let address = Mem::base_index(bin_base, tmp, 0, 0, 2);
                if little {
                    if !signed {
                        a.emit(|e| e.movzx_rm(RETD, address));
                    } else {
                        a.emit(|e| e.movsx_rm(RET, address));
                    }
                } else {
                    // Big-endian segment.
                    if movbe {
                        a.emit(|e| e.movbe_rm(RET.r16(), address));
                    } else {
                        a.emit(|e| e.mov_rm(RET.r16(), address));
                        a.emit(|e| e.xchg_rr(enc::AL, enc::AH));
                    }
                    if signed {
                        a.emit(|e| e.movsx_rr(RET, RET.r16()));
                    } else {
                        a.emit(|e| e.movzx_rr(RET, RET.r16()));
                    }
                }
                a.short_jcc(CondCode::E, store);

                a.bind(handle_unaligned);
                a.emit(|e| e.add_rr(bin_base, tmp));
                let address = dword_ptr(bin_base, -1);
                if movbe {
                    a.emit(|e| e.movbe_rm(RETD, address));
                } else {
                    a.emit(|e| e.mov_rm(RETD, address));
                    a.emit(|e| e.bswap(RETD));
                }
                a.emit(|e| e.shl_rr(RETD, enc::CL));
                a.emit(|e| e.shr_ri(RETD, 8));
                if little {
                    a.emit(|e| e.xchg_rr(enc::AL, enc::AH));
                }
                if !signed {
                    a.emit(|e| e.movzx_rr(RETD, RET.r16()));
                } else {
                    a.emit(|e| e.movsx_rr(RET, RET.r16()));
                }
            }
            32 => {
                let address = Mem::base_index(bin_base, tmp, 0, 0, 4);
                if little {
                    // Little-endian segment.
                    if !signed {
                        a.emit(|e| e.mov_rm(RETD, address));
                    } else {
                        a.emit(|e| e.movsxd_rm(RET, address));
                    }
                } else {
                    // Big-endian segment.
                    if movbe {
                        a.emit(|e| e.movbe_rm(RETD, address));
                    } else {
                        a.emit(|e| e.mov_rm(RETD, address));
                        a.emit(|e| e.bswap(RETD));
                    }
                    if signed {
                        a.emit(|e| e.movsxd_rr(RET, RETD));
                    }
                }
                a.short_jcc(CondCode::E, store);

                a.bind(handle_unaligned);
                a.emit(|e| e.add_rr(bin_base, tmp));
                let address = qword_ptr(bin_base, -3);
                if movbe {
                    a.emit(|e| e.movbe_rm(RET, address));
                } else {
                    a.emit(|e| e.mov_rm(RET, address));
                    a.emit(|e| e.bswap(RET));
                }
                a.emit(|e| e.shl_rr(RET, enc::CL));
                a.emit(|e| e.shr_ri(RET, 8));
                if little {
                    a.emit(|e| e.bswap(RETD));
                }
                if !signed {
                    a.emit(|e| e.mov_rr(RETD, RETD));
                } else {
                    a.emit(|e| e.movsxd_rr(RET, RETD));
                }
            }
            _ => unreachable!("read integer of an uncommon size"),
        }

        a.bind(store);
        a.emit(|e| e.shl_ri(RET, TAG_IMMED1_SIZE));
        a.emit(|e| e.or_ri(RET, TAG_IMMED1_SMALL));
    }

    /// Extracts the integer in the most significant `bits` of `bitdata` into `dst`, as a
    /// small or a one-word bignum on the heap.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:2960-3086 (emit_extract_integer),
    // OTP-29.1.1.
    fn emit_extract_integer(
        &mut self,
        bitdata: Gp,
        tmp: Gp,
        flags: u64,
        bits: u64,
        dst: ArgRegister,
    ) {
        let dst = dst.into();
        if bits == 0 {
            // Needed for correctness when matching a zero-size signed segment.
            return self.mov_arg_word(dst, make_small(0) as u64, ARG1);
        }
        self.emit_extract_integer_ret(bitdata, tmp, flags, bits);
        self.mov_arg_from_reg(dst, RET)
    }

    /// [`Self::emit_extract_integer`] of a segment of 1 to 64 bits, leaving the term in RET.
    pub(in crate::x86) fn emit_extract_integer_ret(
        &mut self,
        bitdata: Gp,
        tmp: Gp,
        flags: u64,
        bits: u64,
    ) {
        let mut flags = flags;
        let a = &mut self.asm;
        let big = a.new_label();
        let done = a.new_label();
        let num_partial = bits % 8;
        let num_complete = 8 * (bits / 8);

        if bits <= 8 {
            // Endianness does not matter for values that fit in a byte.
            flags &= !BSF_LITTLE;
        }
        let signed = flags & BSF_SIGNED != 0;

        if flags & BSF_LITTLE == 0 {
            // Big-endian segment.
            a.emit(|e| e.mov_rr(RET, bitdata));
        } else if num_partial == 0 {
            // Reverse the endianness of this little-endian segment.
            a.emit(|e| e.mov_rr(RET, bitdata));
            a.emit(|e| e.bswap(RET));
            if bits < 64 {
                a.emit(|e| e.shl_ri(RET, (64 - num_complete) as i64));
            }
        } else {
            let shifted_mask = ((1i64 << num_partial) - 1) << (8 - num_partial);
            a.emit(|e| e.mov_rr(tmp, bitdata));
            a.emit(|e| e.shr_ri(tmp, (64 - num_complete) as i64));
            a.emit(|e| e.bswap(tmp));
            a.emit(|e| e.shr_ri(tmp, num_partial as i64));

            a.emit(|e| e.mov_rr(RET, bitdata));
            a.emit(|e| e.rol_ri(RET, (num_complete + 8) as i64));
            a.emit(|e| e.and_ri(RETD, shifted_mask));
            a.emit(|e| e.ror_ri(RET, 8));
            a.emit(|e| e.or_rr(RET, tmp));
        }

        // The extracted data is in RET.
        if bits >= SMALL_BITS {
            // The value might not fit in a small.
            let small = a.new_label();
            if bits < 64 {
                if !signed {
                    a.emit(|e| e.shr_ri(RET, (64 - bits) as i64));
                } else {
                    a.emit(|e| e.sar_ri(RET, (64 - bits) as i64));
                }
            }
            a.emit(|e| e.mov_rr(tmp, RET));
            a.emit(|e| e.shr_ri(tmp, (SMALL_BITS - 1) as i64));
            if !signed {
                a.jcc(CondCode::NE, big);
            } else {
                a.jcc(CondCode::E, small);
                a.emit(|e| e.cmp_ri(tmp.r32(), (TAG_IMMED1_MASK << 1) | 1));
                a.jcc(CondCode::NE, big);
            }

            a.bind(small);
            a.emit(|e| e.shl_ri(RET, TAG_IMMED1_SIZE));
            a.emit(|e| e.or_ri(RET, TAG_IMMED1_SMALL));
            a.short_jmp(done);
        } else {
            // This segment always fits in a small.
            let count = (64 - bits) as i64 - TAG_IMMED1_SIZE;
            if !signed {
                a.emit(|e| e.shr_ri(RET, count));
            } else {
                a.emit(|e| e.sar_ri(RET, count));
            }
            const { assert!(TAG_IMMED1_SMALL == (1 << TAG_IMMED1_SIZE) - 1) };
            a.emit(|e| e.or_ri(RET, TAG_IMMED1_SMALL));
        }

        a.bind(big);
        if bits >= SMALL_BITS {
            let pos_big_header = make_header(1, POS_BIG_SUBTAG as u64) as i64;
            let neg_big_header = make_header(1, NEG_BIG_SUBTAG as u64) as i64;
            if !signed {
                a.emit(|e| e.mov_mi(qword_ptr(HTOP, 0), pos_big_header));
                a.emit(|e| e.mov_mr(qword_ptr(HTOP, 8), RET));
            } else {
                let negative = a.new_label();
                let sign_done = a.new_label();
                a.emit(|e| e.test_rr(RET, RET));
                a.short_jcc(CondCode::L, negative);

                a.emit(|e| e.mov_mi(qword_ptr(HTOP, 0), pos_big_header));
                a.short_jmp(sign_done);

                a.bind(negative);
                a.emit(|e| e.mov_mi(qword_ptr(HTOP, 0), neg_big_header));
                a.emit(|e| e.neg_r(RET));

                a.bind(sign_done);
                a.emit(|e| e.mov_mr(qword_ptr(HTOP, 8), RET));
            }
            a.emit(|e| e.lea(RET, qword_ptr(HTOP, i32::from(TAG_PRIMARY_BOXED))));
            a.emit(|e| e.add_ri(HTOP, 16));
        }

        a.bind(done);
    }

    /// Builds a heap bitstring of the most significant `bits` of `bitdata`. Clobbers RET.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:3088-3106 (emit_extract_bitstring),
    // OTP-29.1.1.
    fn emit_extract_bitstring(&mut self, bitdata: Gp, bits: u64, dst: ArgRegister) {
        self.asm
            .emit(|e| e.lea(RET, qword_ptr(HTOP, i32::from(TAG_PRIMARY_BOXED))));
        self.mov_arg_from_reg(dst.into(), RET);

        let a = &mut self.asm;
        let header = header_heap_bits(bits);
        a.emit(|e| e.mov_mi(qword_ptr(HTOP, 0), header));
        a.emit(|e| e.mov_mi(qword_ptr(HTOP, 8), bits as i64));
        if bits > 0 {
            a.emit(|e| e.mov_rr(RET, bitdata));
            a.emit(|e| e.bswap(RET));
            a.emit(|e| e.mov_mr(qword_ptr(HTOP, 16), RET));
            {
                a.emit(|e| e.add_ri(HTOP, 24));
            }
        } else {
            a.emit(|e| e.add_ri(HTOP, 16));
        }
    }

    /// `i_bs_match Fail Ctx {commands}`.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:3108-3112 (emit_i_bs_match), OTP-29.1.1.
    pub fn emit_i_bs_match(&mut self, fail: ArgLabel, ctx: ArgRegister, list: &[ArgVal]) {
        self.emit_i_bs_match_test_heap(fail, ctx, ArgWord::new(0), ArgWord::new(0), list)
    }

    /// `i_bs_match_test_heap Fail Ctx Need Live {commands}`: the segments of a binary match,
    /// planned by `beam_jit_bsm_init` and `beam_jit_opt_bsm_segments`.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:3114-3446 (emit_i_bs_match_test_heap),
    // OTP-29.1.1.
    pub fn emit_i_bs_match_test_heap(
        &mut self,
        fail: ArgLabel,
        ctx_arg: ArgRegister,
        need: ArgWord,
        live: ArgWord,
        list: &[ArgVal],
    ) {
        let ctx_arg = ctx_arg.into();
        let need = need.get();
        let live = u32::try_from(live.get()).expect("live register count fits u32");
        let segments = beam_jit_bsm_init(list, |index| self.beamfile_get_literal(index));
        let segments = opt_bsm_segments(&segments, need, live);

        // bin_position must be RCX: only CL can be a variable shift count without BMI2's SHLX.
        let bin_position = ARG4;
        let bitdata = ARG3;
        let bin_base = ARG1;
        let ctx = ARG2;
        assert_eq!(bin_position, enc::RCX);
        let tmp = ARG5;

        let mut is_ctx_valid = false;
        let mut is_position_valid = false;
        let count = segments.len();

        for i in 0..count {
            let seg = segments[i];
            // Whether the next sub instruction clobbers registers or this is the last one.
            let next_instr_clobbers =
                i == count - 1 || (i < count - 1 && segments[i + 1].action == Action::TestHeap);

            match seg.action {
                Action::EnsureAtLeast => {
                    let size = seg.size;
                    let unit = seg.unit;
                    let fail_label = self.beam_label(fail);
                    self.mov_arg_to_reg(ctx, ctx_arg);
                    if unit == 1 {
                        self.asm
                            .emit(|e| e.mov_rm(bin_position, boxed(ctx, SUB_BITS_START)));
                        self.asm
                            .emit(|e| e.lea(RET, qword_ptr(bin_position, size as i32)));
                        self.asm.emit(|e| e.cmp_rm(RET, boxed(ctx, SUB_BITS_END)));
                        self.asm.jcc(CondCode::A, fail_label);
                    } else if size == 0 && next_instr_clobbers {
                        self.asm.emit(|e| e.mov_rm(RET, boxed(ctx, SUB_BITS_END)));
                        self.asm.emit(|e| e.sub_rm(RET, boxed(ctx, SUB_BITS_START)));
                    } else {
                        self.asm.emit(|e| e.mov_rm(RET, boxed(ctx, SUB_BITS_END)));
                        self.asm
                            .emit(|e| e.mov_rm(bin_position, boxed(ctx, SUB_BITS_START)));
                        self.asm.emit(|e| e.sub_rr(RET, bin_position));
                        self.cmp(RET, size as i64, tmp);
                        self.asm.jcc(CondCode::L, fail_label);
                    }

                    is_ctx_valid = true;
                    is_position_valid = true;

                    if unit != 1 {
                        if !size.is_multiple_of(unit) {
                            self.sub(RET, size as i64, tmp);
                        }
                        if unit & (unit - 1) != 0 {
                            // Clobbers ARG3.
                            self.asm.emit(|e| e.cqo());
                            self.asm.mov_imm(tmp, unit);
                            self.asm.emit(|e| e.div_r(tmp));
                            self.asm.emit(|e| e.test_rr(enc::RDX, enc::RDX));
                            is_ctx_valid = false;
                            is_position_valid = false;
                        } else {
                            self.asm.emit(|e| e.test_ri(RETB, (unit - 1) as i64));
                        }
                        self.asm.jcc(CondCode::NE, fail_label);
                    }
                }
                Action::EnsureExactly => {
                    let size = seg.size;
                    self.mov_arg_to_reg(ctx, ctx_arg);
                    self.asm.emit(|e| e.mov_rm(RET, boxed(ctx, SUB_BITS_END)));
                    if next_instr_clobbers {
                        self.asm.emit(|e| e.sub_rm(RET, boxed(ctx, SUB_BITS_START)));
                        is_ctx_valid = false;
                        is_position_valid = false;
                    } else {
                        self.asm
                            .emit(|e| e.mov_rm(bin_position, boxed(ctx, SUB_BITS_START)));
                        self.asm.emit(|e| e.sub_rr(RET, bin_position));
                        is_ctx_valid = true;
                        is_position_valid = true;
                    }
                    if size != 0 {
                        self.cmp(RET, size as i64, tmp);
                    }
                    let fail_label = self.beam_label(fail);
                    self.asm.jcc(CondCode::NE, fail_label);
                }
                Action::Eq => {
                    let bits = seg.size;
                    let extract_reg = if next_instr_clobbers {
                        bitdata
                    } else {
                        self.asm.emit(|e| e.mov_rr(RET, bitdata));
                        RET
                    };
                    if bits != 0 && bits != 64 {
                        self.asm.emit(|e| e.shr_ri(extract_reg, (64 - bits) as i64));
                    }
                    if seg.size <= 32 {
                        self.cmp(extract_reg.r32(), seg.unit as i64, tmp);
                    } else {
                        self.cmp(extract_reg, seg.unit as i64, tmp);
                    }
                    let fail_label = self.beam_label(fail);
                    self.asm.jcc(CondCode::NE, fail_label);
                    if !next_instr_clobbers && bits != 0 && bits != 64 {
                        self.asm.emit(|e| e.shl_ri(bitdata, bits as i64));
                    }
                    // bin_position is clobbered.
                    is_position_valid = false;
                }
                Action::TestHeap => {
                    let live = seg.live.expect("test_heap segment without live");
                    self.emit_gc_test(0, seg.size, u64::from(live));
                    is_ctx_valid = false;
                    is_position_valid = false;
                }
                Action::Read => {
                    if seg.size != 0 {
                        if !is_ctx_valid {
                            self.mov_arg_to_reg(ctx, ctx_arg);
                            is_ctx_valid = true;
                        }
                        // erts marks the position valid here; this action invalidates it.
                        if !is_position_valid {
                            self.asm
                                .emit(|e| e.mov_rm(bin_position, boxed(ctx, SUB_BITS_START)));
                        }
                        self.asm
                            .emit(|e| e.mov_rm(bin_base, boxed(ctx, SUB_BITS_BASE_FLAGS)));
                        self.asm
                            .emit(|e| e.and_ri(bin_base, !ERL_SUB_BITS_FLAG_MASK));
                        self.asm
                            .emit(|e| e.add_mi(boxed(ctx, SUB_BITS_START), seg.size as i64));
                        self.emit_read_bits(seg.size, bin_base, bin_position, bitdata);
                    }
                    is_position_valid = false;
                }
                Action::ExtractBitstring => {
                    let bits = seg.size;
                    let dst = seg.dst.expect("segment without dst");
                    self.emit_extract_bitstring(bitdata, bits, dst.r#as());
                    if !next_instr_clobbers && bits != 0 && bits != 64 {
                        self.asm.emit(|e| e.shl_ri(bitdata, bits as i64));
                    }
                }
                Action::ExtractInteger => {
                    let bits = seg.size;
                    let flags = seg.flags;
                    let dst = seg.dst.expect("segment without dst");
                    if next_instr_clobbers && flags == 0 && bits < SMALL_BITS {
                        self.asm
                            .emit(|e| e.shr_ri(bitdata, (64 - bits) as i64 - TAG_IMMED1_SIZE));
                        self.asm.emit(|e| e.or_ri(bitdata, TAG_IMMED1_SMALL));
                        self.mov_arg_from_reg(dst, bitdata);
                    } else {
                        self.emit_extract_integer(bitdata, tmp, flags, bits, dst.r#as());
                        if !next_instr_clobbers && bits != 0 && bits != 64 {
                            self.asm.emit(|e| e.shl_ri(bitdata, bits as i64));
                        }
                    }
                    // bin_position is clobbered.
                    is_position_valid = false;
                }
                Action::ReadInteger => {
                    let dst = seg.dst.expect("segment without dst");
                    if !is_ctx_valid {
                        self.mov_arg_to_reg(ctx, ctx_arg);
                        is_ctx_valid = true;
                    }
                    // erts marks the position valid here; this action invalidates it.
                    if !is_position_valid {
                        self.asm
                            .emit(|e| e.mov_rm(bin_position, boxed(ctx, SUB_BITS_START)));
                    }
                    self.asm
                        .emit(|e| e.mov_rm(bin_base, boxed(ctx, SUB_BITS_BASE_FLAGS)));
                    self.asm
                        .emit(|e| e.and_ri(bin_base, !ERL_SUB_BITS_FLAG_MASK));
                    self.asm
                        .emit(|e| e.add_mi(boxed(ctx, SUB_BITS_START), seg.size as i64));
                    self.emit_read_integer(bin_base, bin_position, tmp, seg.flags, seg.size, dst);
                    is_position_valid = false;
                }
                Action::GetInteger => {
                    // Integer segments of more than 64 bits.
                    let dst = seg.dst.expect("segment without dst");
                    if !is_ctx_valid {
                        self.mov_arg_to_reg(ARG4, ctx_arg);
                    } else if ctx != ARG4 {
                        self.asm.emit(|e| e.mov_rr(ARG4, ctx));
                    }
                    let spec = Update::REDUCTIONS.union(Update::HEAP_ONLY_ALLOC);
                    let a = &mut self.asm;
                    a.emit_enter_runtime(spec);
                    a.emit(|e| e.mov_rr(ARG1, C_P));
                    a.emit(|e| e.mov_ri(ARG2, seg.size as i64));
                    a.emit(|e| e.mov_ri(ARG3, seg.flags as i64));
                    a.emit(|e| e.sub_ri(ARG4, i64::from(TAG_PRIMARY_BOXED)));
                    a.runtime_call(addr(erts_bs_get_integer_2 as *const ()));
                    a.emit_leave_runtime(spec);
                    self.mov_arg_from_reg(dst, RET);
                    is_ctx_valid = false;
                    is_position_valid = false;
                }
                Action::GetBitstring => {
                    assert!(seg.size > 64);
                    let dst = seg.dst.expect("segment without dst");
                    if is_ctx_valid {
                        self.asm.emit(|e| e.mov_rr(RET, ctx));
                    } else {
                        self.mov_arg_to_reg(RET, ctx_arg);
                    }
                    let a = &mut self.asm;
                    a.emit_enter_runtime(Update::HEAP_ONLY_ALLOC);
                    a.emit(|e| e.mov_rm(ARG5, boxed(RET, SUB_BITS_START)));
                    a.emit(|e| e.lea(ARG1, qword_ptr(C_P, process::HTOP)));
                    if seg.size > ERL_ONHEAP_BITS_LIMIT {
                        a.emit(|e| e.mov_rm(ARG2, boxed(RET, SUB_BITS_ORIG)));
                        a.emit(|e| e.mov_rr(ARG3, ARG2));
                        a.emit(|e| e.and_ri(ARG2, TAG_PTR_MASK));
                        a.emit(|e| e.and_ri(ARG3, !TAG_PTR_MASK));
                    }
                    a.emit(|e| e.mov_rm(ARG4, boxed(RET, SUB_BITS_BASE_FLAGS)));
                    a.emit(|e| e.and_ri(ARG4, !ERL_SUB_BITS_FLAG_MASK));
                    a.mov_imm(ARG6, seg.size);
                    a.emit(|e| e.add_mr(boxed(RET, SUB_BITS_START), ARG6));
                    a.runtime_call(addr(erts_build_sub_bitstring as *const ()));
                    a.emit_leave_runtime(Update::HEAP_ONLY_ALLOC);
                    self.mov_arg_from_reg(dst, RET);
                    is_ctx_valid = false;
                    is_position_valid = false;
                }
                Action::GetTail => {
                    let dst = seg.dst.expect("segment without dst");
                    if is_ctx_valid {
                        self.asm.emit(|e| e.mov_rr(ARG1, ctx));
                    } else {
                        self.mov_arg_to_reg(ARG1, ctx_arg);
                    }
                    self.safe_fragment_call_ga(GlobalLabels::BsGetTailShared);
                    self.mov_arg_from_reg(dst, RET);
                    is_ctx_valid = false;
                    is_position_valid = false;
                }
                Action::Skip => {
                    if !is_ctx_valid {
                        self.mov_arg_to_reg(ctx, ctx_arg);
                        is_ctx_valid = true;
                    }
                    // The compiler limits the size of any segment of a bs_match to 24 bits.
                    assert_eq!(seg.size >> 24, 0);
                    self.asm
                        .emit(|e| e.add_mi(boxed(ctx, SUB_BITS_START), seg.size as i64));
                    is_position_valid = false;
                }
                Action::Drop => {
                    let bits = seg.size;
                    if bits != 0 && bits != 64 {
                        self.asm.emit(|e| e.shl_ri(bitdata, bits as i64));
                    }
                }
            }
        }
    }
}
