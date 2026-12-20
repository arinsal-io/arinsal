//! Shared specific-instruction decoding for binary matching and opaque binary construction
//! (`bs_*`, identical on x86_64 and aarch64).
// Anchors: `erts/emulator/beam/jit/{x86,arm}/ops.tab`, `erts/emulator/beam/jit/beam_jit_bs.cpp`,
// and `erts/emulator/beam/jit/x86/instr_bs.cpp`, OTP-29.1.1.

use super::{
    BuildError, Decoded, DecodedBsCreateSegment, DecodedBsSize, DecodedOp, Src, decode_label,
    decode_reg, decode_src, decode_typed_reg, decode_word, op_name,
};
use crate::image::{ImageOp, ModuleImage};
use arinsal_beamasm::common::args::{ArgVal, Type};
use arinsal_beamops::beam_opcodes::*;
use arinsal_opt_ir::Const;
use arinsal_term::{Term, atoms};

fn decode_byte_ptr(arg: ArgVal, op: &ImageOp, idx: usize) -> Result<u64, BuildError> {
    if arg.ty == Type::BytePtr || arg.ty == Type::Word {
        Ok(arg.val)
    } else {
        Err(BuildError::MalformedOperand {
            specific: op.specific,
            name: op_name(op.specific),
            op_index: idx,
        })
    }
}

fn decode_bs_size(
    sz_arg: ArgVal,
    unit: u16,
    op: &ImageOp,
    idx: usize,
) -> Result<DecodedBsSize, BuildError> {
    let src = decode_src(sz_arg, op, idx)?;
    if let Src::Const(Const::Immed(w)) = src
        && w & 0xf == 0xf
    {
        let signed = (w as i64) >> 4;
        if signed >= 0
            && let Some(bits) = (signed as u64).checked_mul(u64::from(unit))
        {
            return Ok(DecodedBsSize::ConstBits(bits));
        }
    }
    Ok(DecodedBsSize::Dynamic { size: src, unit })
}

fn decode_bs_match_flags(
    arg: ArgVal,
    image: &ModuleImage,
    op: &ImageOp,
    idx: usize,
) -> Result<u8, BuildError> {
    match arg.ty {
        Type::Immediate if arg.val == Term::NIL.tagged_word() => Ok(0),
        Type::Literal => Ok(image.literal_bs_flags(arg.val as i64)),
        Type::Word => Ok(arg.val as u8),
        _ => Err(BuildError::MalformedOperand {
            specific: op.specific,
            name: op_name(op.specific),
            op_index: idx,
        }),
    }
}

/// A segment's live count, `None` for `[]` (the segment needs no heap test before it).
/// `ERL_SUB_BITS_SIZE` (erl_bits.h): words of an `ErlSubBits`.
pub(crate) const ERL_SUB_BITS_SIZE: u32 = 5;
/// `BUILD_SUB_BITSTRING_HEAP_NEED` (erl_bits.h):
/// `MAX(ERL_SUB_BITS_SIZE, heap_bits_size(ERL_ONHEAP_BITS_LIMIT))`.
pub(crate) const BUILD_SUB_BITSTRING_HEAP_NEED: u32 = 2 + 64 / 8;
/// `SMALL_BITS` on 64-bit ERTS.
const SMALL_BITS: u64 = 60;
/// `ERL_ONHEAP_BITS_LIMIT` (erl_bits.h).
const ONHEAP_BITS_LIMIT: u64 = 64 * 8;

/// Heap words an integer segment of `bits` builds: `BIG_NEED_FOR_BITS` when it may not be a
/// small.
// Port of erts/emulator/beam/jit/beam_jit_bs.cpp (beam_jit_opt_bsm_segments), OTP-29.1.1.
pub(crate) fn bs_int_heap_need(bits: u64) -> u32 {
    if bits >= SMALL_BITS {
        u32::try_from(bits.div_ceil(64) + 1).expect("segment size")
    } else {
        0
    }
}

/// Heap words of a bitstring of `bits` extracted from a match context.
// Port of erts/emulator/beam/erl_bits.h (erts_extracted_bitstring_size), OTP-29.1.1.
pub(crate) fn extracted_bitstring_size(bits: u64) -> u32 {
    if bits <= ONHEAP_BITS_LIMIT {
        u32::try_from(2 + bits.div_ceil(8).div_ceil(8)).expect("on-heap size")
    } else {
        ERL_SUB_BITS_SIZE
    }
}

fn decode_bsm_live(arg: ArgVal, op: &ImageOp, idx: usize) -> Result<Option<u16>, BuildError> {
    match arg.ty {
        Type::Immediate if arg.val == Term::NIL.tagged_word() => Ok(None),
        Type::Word => Ok(Some(arg.val as u16)),
        _ => Err(BuildError::MalformedOperand {
            specific: op.specific,
            name: op_name(op.specific),
            op_index: idx,
        }),
    }
}

fn decode_src_opt(arg: ArgVal, op: &ImageOp, idx: usize) -> Result<Option<Src>, BuildError> {
    match arg.ty {
        Type::XReg | Type::YReg | Type::Immediate | Type::Literal => {
            Ok(Some(decode_src(arg, op, idx)?))
        }
        Type::Word | Type::BytePtr => Ok(None),
        _ => Err(BuildError::MalformedOperand {
            specific: op.specific,
            name: op_name(op.specific),
            op_index: idx,
        }),
    }
}

struct BsMatchHeader {
    fail: u32,
    ctx: (arinsal_opt_ir::Reg, u32),
    need: u32,
    live: u16,
}

/// Decodes an `i_bs_match` / `i_bs_match_test_heap` flattened command list into individual
/// [`DecodedOp`]s (`beam_jit_bsm_init`, OTP-29.1.1).
fn decode_bs_match_commands(
    hdr: BsMatchHeader,
    list: &[ArgVal],
    op: &ImageOp,
    idx: usize,
    image: &ModuleImage,
    out: &mut Vec<Decoded>,
) -> Result<(), BuildError> {
    let BsMatchHeader {
        fail,
        ctx,
        need,
        live,
    } = hdr;
    let pc = op.code.start;
    let end_pc = op.code.end;
    // Each command with the live count it carries (`None` for `[]`) and the heap words it
    // builds, so the heap test lands where `beam_jit_opt_bsm_segments` puts it.
    let mut cmds: Vec<(DecodedOp, Option<u16>, u32)> = Vec::new();
    let push = |cmds: &mut Vec<(DecodedOp, Option<u16>, u32)>, dop: DecodedOp| {
        cmds.push((dop, None, 0));
    };
    let push_seg = |cmds: &mut Vec<(DecodedOp, Option<u16>, u32)>,
                    dop: DecodedOp,
                    live: Option<u16>,
                    need: u32| {
        cmds.push((dop, live, need));
    };
    let atom = |a| Term::atom(a).tagged_word();
    let am_ensure_at_least = atom(atoms::ENSURE_AT_LEAST);
    let am_ensure_exactly = atom(atoms::ENSURE_EXACTLY);
    let am_integer = atom(atoms::INTEGER);
    let am_binary = atom(atoms::BINARY);
    let am_get_tail = atom(atoms::GET_TAIL);
    let am_skip = atom(atoms::SKIP);
    let am_eq = atom(atoms::EQ);

    let mut cur = 0usize;
    while cur < list.len() {
        let cmd_arg = list[cur];
        if cmd_arg.ty != Type::Immediate {
            return Err(BuildError::MalformedOperand {
                specific: op.specific,
                name: op_name(op.specific),
                op_index: idx,
            });
        }
        let cmd = cmd_arg.val;
        cur += 1;
        let c = &list[cur..];
        if cmd == am_ensure_at_least {
            if c.len() < 2 {
                return Err(BuildError::MalformedOperand {
                    specific: op.specific,
                    name: op_name(op.specific),
                    op_index: idx,
                });
            }
            let bits = decode_word(c[0], op, idx)?;
            let unit = decode_word(c[1], op, idx)? as u16;
            cur += 2;
            push(
                &mut cmds,
                DecodedOp::BsEnsureAtLeast {
                    fail,
                    ctx,
                    bits,
                    unit,
                },
            );
        } else if cmd == am_ensure_exactly {
            if c.is_empty() {
                return Err(BuildError::MalformedOperand {
                    specific: op.specific,
                    name: op_name(op.specific),
                    op_index: idx,
                });
            }
            let bits = decode_word(c[0], op, idx)?;
            cur += 1;
            push(&mut cmds, DecodedOp::BsEnsureExactly { fail, ctx, bits });
        } else if cmd == am_integer || cmd == am_binary {
            if c.len() < 5 {
                return Err(BuildError::MalformedOperand {
                    specific: op.specific,
                    name: op_name(op.specific),
                    op_index: idx,
                });
            }
            let seg_live = decode_bsm_live(c[0], op, idx)?;
            let flags = decode_bs_match_flags(c[1], image, op, idx)?;
            let size = decode_word(c[2], op, idx)?;
            let unit = decode_word(c[3], op, idx)? as u16;
            let dst = decode_reg(c[4], op, idx)?;
            let total_bits = size.saturating_mul(u64::from(unit));
            cur += 5;
            if cmd == am_integer {
                push_seg(
                    &mut cmds,
                    DecodedOp::BsGetInteger {
                        fail: 0,
                        ctx,
                        live: seg_live.unwrap_or(0),
                        size: DecodedBsSize::ConstBits(total_bits),
                        flags,
                        dst,
                        in_bs_match: true,
                    },
                    seg_live,
                    bs_int_heap_need(total_bits),
                );
            } else {
                push_seg(
                    &mut cmds,
                    DecodedOp::BsGetBinary {
                        fail: 0,
                        ctx,
                        live: seg_live.unwrap_or(0),
                        size: DecodedBsSize::ConstBits(total_bits),
                        unit,
                        dst,
                        in_bs_match: true,
                    },
                    seg_live,
                    extracted_bitstring_size(total_bits),
                );
            }
        } else if cmd == am_get_tail {
            if c.len() < 3 {
                return Err(BuildError::MalformedOperand {
                    specific: op.specific,
                    name: op_name(op.specific),
                    op_index: idx,
                });
            }
            let seg_live = decode_word(c[0], op, idx)? as u16;
            // c[1] is the slot count (unused in OTP 26+).
            let dst = decode_reg(c[2], op, idx)?;
            cur += 3;
            push_seg(
                &mut cmds,
                DecodedOp::BsGetTail {
                    ctx,
                    live: seg_live,
                    dst,
                },
                Some(seg_live),
                BUILD_SUB_BITSTRING_HEAP_NEED,
            );
        } else if cmd == am_skip {
            if c.is_empty() {
                return Err(BuildError::MalformedOperand {
                    specific: op.specific,
                    name: op_name(op.specific),
                    op_index: idx,
                });
            }
            let bits = decode_word(c[0], op, idx)?;
            cur += 1;
            push(
                &mut cmds,
                DecodedOp::BsSkip {
                    fail: 0,
                    ctx,
                    size: DecodedBsSize::ConstBits(bits),
                    in_bs_match: true,
                },
            );
        } else if cmd == am_eq {
            if c.len() < 3 {
                return Err(BuildError::MalformedOperand {
                    specific: op.specific,
                    name: op_name(op.specific),
                    op_index: idx,
                });
            }
            // c[0] is live (unused for =:=).
            let bits = decode_word(c[1], op, idx)?;
            let value = decode_word(c[2], op, idx)?;
            cur += 3;
            push(
                &mut cmds,
                DecodedOp::BsMatchEq {
                    fail,
                    ctx,
                    bits,
                    value,
                },
            );
        } else {
            return Err(BuildError::MalformedOperand {
                specific: op.specific,
                name: op_name(op.specific),
                op_index: idx,
            });
        }
    }

    // Port of erts/emulator/beam/jit/beam_jit_bs.cpp (beam_jit_opt_bsm_segments),
    // OTP-29.1.1: one heap test for the instruction's need plus every segment's, before the
    // first segment that carries a live count; trailing when none does.
    let mut heap_need = need + cmds.iter().map(|&(_, _, n)| n).sum::<u32>();
    let decoded = |dop| Decoded {
        op: dop,
        pc,
        end_pc,
    };
    for (dop, seg_live, _) in cmds {
        if heap_need != 0
            && let Some(seg_live) = seg_live
        {
            out.push(decoded(DecodedOp::TestHeap {
                words: heap_need,
                live: seg_live,
            }));
            heap_need = 0;
        }
        out.push(decoded(dop));
    }
    if heap_need != 0 {
        out.push(decoded(DecodedOp::TestHeap {
            words: heap_need,
            live,
        }));
    }
    Ok(())
}

pub(super) fn decode_bs_op(
    op: &ImageOp,
    i: usize,
    image: &ModuleImage,
    out: &mut Vec<Decoded>,
) -> Result<bool, BuildError> {
    let a = &op.args;
    let pc = op.code.start;
    let end_pc = op.code.end;
    let push = |out: &mut Vec<Decoded>, dop: DecodedOp| {
        out.push(Decoded {
            op: dop,
            pc,
            end_pc,
        });
    };

    match op.specific {
        // `i_bs_start_match3 Src Live Fail Dst`
        op_i_bs_start_match3_Stjd => {
            let src = decode_typed_reg(a[0], op, i)?;
            let live = decode_word(a[1], op, i)? as u16;
            let fail = decode_label(a[2], op, i)?;
            let dst = decode_reg(a[3], op, i)?;
            push(
                out,
                DecodedOp::BsStartMatch {
                    src,
                    live,
                    fail,
                    dst,
                },
            );
        }
        // `i_bs_match Fail Ctx Commands...`
        op_i_bs_match_fS => {
            let hdr = BsMatchHeader {
                fail: decode_label(a[0], op, i)?,
                ctx: decode_typed_reg(a[1], op, i)?,
                need: 0,
                live: 0,
            };
            decode_bs_match_commands(hdr, &a[2..], op, i, image, out)?;
        }
        // `i_bs_match_test_heap Fail Ctx Need Live Commands...`
        op_i_bs_match_test_heap_fSIt => {
            let hdr = BsMatchHeader {
                fail: decode_label(a[0], op, i)?,
                ctx: decode_typed_reg(a[1], op, i)?,
                need: decode_word(a[2], op, i)? as u32,
                live: decode_word(a[3], op, i)? as u16,
            };
            decode_bs_match_commands(hdr, &a[4..], op, i, image, out)?;
        }
        // `i_bs_match_string Ctx Fail Bits Ptr`
        op_i_bs_match_string_SfWM => {
            let ctx = decode_typed_reg(a[0], op, i)?;
            let fail = decode_label(a[1], op, i)?;
            let bits = decode_word(a[2], op, i)?;
            let str_offset = decode_byte_ptr(a[3], op, i)?;
            push(
                out,
                DecodedOp::BsMatchString {
                    fail,
                    ctx,
                    bits,
                    str_offset,
                },
            );
        }
        // `bs_get_integer2 Fail Ctx Live Sz Unit Flags Dst`
        op_bs_get_integer2_fStsttd => {
            let fail = decode_label(a[0], op, i)?;
            let ctx = decode_typed_reg(a[1], op, i)?;
            let live = decode_word(a[2], op, i)? as u16;
            let unit = decode_word(a[4], op, i)? as u16;
            let size = decode_bs_size(a[3], unit, op, i)?;
            let flags = decode_word(a[5], op, i)? as u8;
            let dst = decode_reg(a[6], op, i)?;
            push(
                out,
                DecodedOp::BsGetInteger {
                    fail,
                    ctx,
                    live,
                    size,
                    flags,
                    dst,
                    in_bs_match: false,
                },
            );
        }
        // `bs_test_tail2 Fail Ctx Offset`
        op_bs_test_tail2_fSW => {
            let fail = decode_label(a[0], op, i)?;
            let ctx = decode_typed_reg(a[1], op, i)?;
            let bits = decode_word(a[2], op, i)?;
            push(out, DecodedOp::BsEnsureExactly { fail, ctx, bits });
        }
        // `bs_get_tail Ctx Dst Live`
        op_bs_get_tail_Sdt => {
            let ctx = decode_typed_reg(a[0], op, i)?;
            let dst = decode_reg(a[1], op, i)?;
            let live = decode_word(a[2], op, i)? as u16;
            // Port of erts/emulator/beam/jit/x86/instr_bs.cpp (emit_bs_get_tail): the heap
            // test comes first.
            push(
                out,
                DecodedOp::TestHeap {
                    words: BUILD_SUB_BITSTRING_HEAP_NEED,
                    live,
                },
            );
            push(out, DecodedOp::BsGetTail { ctx, live, dst });
        }
        // `i_bs_get_binary2 Ctx Fail Live Sz Unit Dst`
        op_i_bs_get_binary2_Sftstd => {
            let ctx = decode_typed_reg(a[0], op, i)?;
            let fail = decode_label(a[1], op, i)?;
            let live = decode_word(a[2], op, i)? as u16;
            let unit = decode_word(a[4], op, i)? as u16;
            let size = decode_bs_size(a[3], unit, op, i)?;
            let dst = decode_reg(a[5], op, i)?;
            // Port of erts/emulator/beam/jit/x86/instr_bs.cpp (emit_bs_get_binary): the heap
            // test of `BUILD_SUB_BITSTRING_HEAP_NEED` comes before the segment is built.
            push(
                out,
                DecodedOp::TestHeap {
                    words: BUILD_SUB_BITSTRING_HEAP_NEED,
                    live,
                },
            );
            push(
                out,
                DecodedOp::BsGetBinary {
                    fail,
                    ctx,
                    live,
                    size,
                    unit,
                    dst,
                    in_bs_match: false,
                },
            );
        }
        // `i_bs_get_binary_all2 Ctx Fail Live Unit Dst`
        op_i_bs_get_binary_all2_Sfttd => {
            let ctx = decode_typed_reg(a[0], op, i)?;
            let fail = decode_label(a[1], op, i)?;
            let live = decode_word(a[2], op, i)? as u16;
            let unit = decode_word(a[3], op, i)? as u16;
            let dst = decode_reg(a[4], op, i)?;
            push(
                out,
                DecodedOp::BsGetBinaryAll {
                    fail,
                    ctx,
                    live,
                    unit,
                    dst,
                },
            );
        }
        // `i_bs_get_bin_and_tail Ctx Fail Live Sz Unit Dst1 Dst2`
        op_i_bs_get_bin_and_tail_SftStdd => {
            let ctx = decode_typed_reg(a[0], op, i)?;
            let fail = decode_label(a[1], op, i)?;
            let live = decode_word(a[2], op, i)? as u16;
            let unit = decode_word(a[4], op, i)? as u16;
            let size = decode_bs_size(a[3], unit, op, i)?;
            let dst1 = decode_reg(a[5], op, i)?;
            let dst2 = decode_reg(a[6], op, i)?;
            push(
                out,
                DecodedOp::BsGetBinary {
                    fail,
                    ctx,
                    live,
                    size,
                    unit,
                    dst: dst1,
                    in_bs_match: false,
                },
            );
            push(
                out,
                DecodedOp::BsGetTail {
                    ctx,
                    live,
                    dst: dst2,
                },
            );
        }
        // `i_bs_get_float2 Ctx Fail Live Sz Flags Dst`
        op_i_bs_get_float2_Sftstd => {
            let ctx = decode_typed_reg(a[0], op, i)?;
            let fail = decode_label(a[1], op, i)?;
            let live = decode_word(a[2], op, i)? as u16;
            let raw_flags = decode_word(a[4], op, i)?;
            let unit = (raw_flags >> 3) as u16;
            let flags = (raw_flags & 7) as u8;
            let size = decode_bs_size(a[3], unit, op, i)?;
            let dst = decode_reg(a[5], op, i)?;
            push(
                out,
                DecodedOp::BsGetFloat {
                    fail,
                    ctx,
                    live,
                    size,
                    flags,
                    dst,
                },
            );
        }
        // `i_bs_skip_bits2 Ctx Sz Fail Unit`
        op_i_bs_skip_bits2_Ssft => {
            let ctx = decode_typed_reg(a[0], op, i)?;
            let fail = decode_label(a[2], op, i)?;
            let unit = decode_word(a[3], op, i)? as u16;
            let size = decode_bs_size(a[1], unit, op, i)?;
            push(
                out,
                DecodedOp::BsSkip {
                    fail,
                    ctx,
                    size,
                    in_bs_match: false,
                },
            );
        }
        // `i_bs_get_position Ctx Dst`
        op_i_bs_get_position_SS => {
            let ctx = decode_typed_reg(a[0], op, i)?;
            let dst = decode_reg(a[1], op, i)?;
            push(out, DecodedOp::BsGetPosition { ctx, dst });
        }
        // `bs_set_position Ctx Pos`
        op_bs_set_position_SS => {
            let ctx = decode_typed_reg(a[0], op, i)?;
            let pos = decode_typed_reg(a[1], op, i)?;
            push(out, DecodedOp::BsSetPosition { ctx, pos });
        }
        // `i_bs_get_utf8 Ctx Fail Dst`
        op_i_bs_get_utf8_Sfd => {
            let ctx = decode_typed_reg(a[0], op, i)?;
            let fail = decode_label(a[1], op, i)?;
            let dst = decode_reg(a[2], op, i)?;
            push(out, DecodedOp::BsGetUtf8 { fail, ctx, dst });
        }
        // `i_bs_skip_utf8 Ctx Fail`
        op_i_bs_skip_utf8_Sf => {
            let ctx = decode_typed_reg(a[0], op, i)?;
            let fail = decode_label(a[1], op, i)?;
            push(out, DecodedOp::BsSkipUtf8 { fail, ctx });
        }
        // `i_bs_get_utf16 Ctx Fail Flags Dst`
        op_i_bs_get_utf16_Sftd => {
            let ctx = decode_typed_reg(a[0], op, i)?;
            let fail = decode_label(a[1], op, i)?;
            let flags = decode_word(a[2], op, i)? as u8;
            let dst = decode_reg(a[3], op, i)?;
            push(
                out,
                DecodedOp::BsGetUtf16 {
                    fail,
                    ctx,
                    flags,
                    dst,
                },
            );
        }
        // `i_bs_skip_utf16 Ctx Fail Flags`
        op_i_bs_skip_utf16_Sft => {
            let ctx = decode_typed_reg(a[0], op, i)?;
            let fail = decode_label(a[1], op, i)?;
            let flags = decode_word(a[2], op, i)? as u8;
            push(out, DecodedOp::BsSkipUtf16 { fail, ctx, flags });
        }
        // `i_bs_validate_unicode_retract Fail Val Ctx`
        op_i_bs_validate_unicode_retract_jsS => {
            let fail = decode_label(a[0], op, i)?;
            let val = decode_src(a[1], op, i)?;
            let ctx = decode_typed_reg(a[2], op, i)?;
            push(out, DecodedOp::BsValidateUnicodeRetract { fail, val, ctx });
        }
        // `i_bs_create_bin Fail Alloc Live Dst Segments...`
        op_i_bs_create_bin_jItd => {
            let fail = decode_label(a[0], op, i)?;
            let alloc = decode_word(a[1], op, i)? as u32;
            let live = decode_word(a[2], op, i)? as u16;
            let dst = decode_reg(a[3], op, i)?;
            let seg_args = &a[4..];
            if !seg_args.len().is_multiple_of(6) {
                return Err(BuildError::MalformedOperand {
                    specific: op.specific,
                    name: op_name(op.specific),
                    op_index: i,
                });
            }
            let am_string = Term::atom(atoms::STRING).tagged_word();
            let mut segments = Vec::with_capacity(seg_args.len() / 6);
            for chunk in seg_args.as_chunks::<6>().0 {
                if chunk[0].ty != Type::Immediate {
                    return Err(BuildError::MalformedOperand {
                        specific: op.specific,
                        name: op_name(op.specific),
                        op_index: i,
                    });
                }
                let kind_atom = chunk[0].val;
                let unit = decode_word(chunk[2], op, i)? as u16;
                let flags = decode_word(chunk[3], op, i)? as u8;
                let (src, size) = if kind_atom == am_string {
                    (None, None)
                } else {
                    (
                        decode_src_opt(chunk[4], op, i)?,
                        decode_src_opt(chunk[5], op, i)?,
                    )
                };
                segments.push(DecodedBsCreateSegment {
                    kind_atom,
                    unit,
                    flags,
                    src,
                    size,
                });
            }
            push(
                out,
                DecodedOp::BsCreateBin {
                    fail,
                    alloc,
                    live,
                    dst,
                    segments: segments.into_boxed_slice(),
                },
            );
        }
        // `bs_init_writable` (implicit `x0 -> x0`)
        op_bs_init_writable => {
            push(out, DecodedOp::BsInitWritable);
        }
        _ => return Ok(false),
    }

    Ok(true)
}
