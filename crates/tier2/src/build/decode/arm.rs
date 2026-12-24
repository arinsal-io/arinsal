//! AArch64 specific-instruction decoding (`erts/emulator/beam/jit/arm/ops.tab`).

use super::{
    BuildError, Decoded, DecodedOp, Src, decode_import_arity, decode_label, decode_reg,
    decode_slots, decode_src, op_name,
};
use crate::image::ImageOp;
use arinsal_beamasm::common::args::ArgVal;
use arinsal_beamops::beam_opcodes::*;
use arinsal_beamops::{bif_id, bif_table};
use arinsal_opt_ir::{ArithOp, PureBifOp, UnaryArithOp, Y0};
use smallvec::smallvec;
use std::collections::HashMap;

/// The operands of an integer arithmetic instruction, whose BEAM Type-chunk types the
/// baseline's `instr_arith.cpp` reads (`always_one_of`) to drop its operand tag tests.
pub(crate) fn arith_operand_args(op: &ImageOp) -> Option<(ArgVal, Option<ArgVal>)> {
    let a = &op.args;
    match op.specific {
        op_i_plus_jIssd | op_i_minus_jIssd | op_i_int_div_jIssd | op_i_rem_jIssd
        | op_i_bsl_jIssd | op_i_bsr_jIssd | op_i_band_jIssd | op_i_bor_jIssd | op_i_bxor_jIssd => {
            Some((*a.get(2)?, Some(*a.get(3)?)))
        }
        op_i_unary_minus_jIsd | op_i_bnot_jIsd => Some((*a.get(2)?, None)),
        _ => None,
    }
}

pub(super) fn decode_arch_op(
    op: &ImageOp,
    i: usize,
    local_arities: &HashMap<u32, u16>,
    import_arities: &[u16],
    out: &mut Vec<Decoded>,
) -> Result<(), BuildError> {
    let a = &op.args;
    let pc = op.code.start;
    let end_pc = op.code.end;
    let mut push = |dop: DecodedOp| {
        out.push(Decoded {
            op: dop,
            pc,
            end_pc,
        });
    };
    match op.specific {
        op_i_flush_stubs | op_mark_unreachable => push(DecodedOp::Nop),
        op_trim_tt => {
            push(DecodedOp::Trim {
                slots: decode_slots(a[0], op, i)?,
            });
        }
        op_store_two_values_sdsd | op_load_two_xregs_dxdx => {
            push(DecodedOp::MoveTwo {
                s1: decode_src(a[0], op, i)?,
                d1: decode_reg(a[1], op, i)?,
                s2: decode_src(a[2], op, i)?,
                d2: decode_reg(a[3], op, i)?,
            });
        }
        op_swap2_ddd => {
            let (r1, r2, r3) = (
                decode_reg(a[0], op, i)?,
                decode_reg(a[1], op, i)?,
                decode_reg(a[2], op, i)?,
            );
            push(DecodedOp::Swap(r1, r2));
            push(DecodedOp::Swap(r2, r3));
        }
        op_swap3_dddd => {
            let (r1, r2, r3, r4) = (
                decode_reg(a[0], op, i)?,
                decode_reg(a[1], op, i)?,
                decode_reg(a[2], op, i)?,
                decode_reg(a[3], op, i)?,
            );
            push(DecodedOp::Swap(r1, r2));
            push(DecodedOp::Swap(r2, r3));
            push(DecodedOp::Swap(r3, r4));
        }
        op_swap4_ddddd => {
            let (r1, r2, r3, r4, r5) = (
                decode_reg(a[0], op, i)?,
                decode_reg(a[1], op, i)?,
                decode_reg(a[2], op, i)?,
                decode_reg(a[3], op, i)?,
                decode_reg(a[4], op, i)?,
            );
            push(DecodedOp::Swap(r1, r2));
            push(DecodedOp::Swap(r2, r3));
            push(DecodedOp::Swap(r3, r4));
            push(DecodedOp::Swap(r4, r5));
        }
        op_move_trim_sdt => {
            push(DecodedOp::Move {
                src: decode_src(a[0], op, i)?,
                dst: decode_reg(a[1], op, i)?,
            });
            push(DecodedOp::Trim {
                slots: decode_slots(a[2], op, i)?,
            });
        }
        op_move_two_trim_ydydt => {
            push(DecodedOp::MoveTwo {
                s1: decode_src(a[0], op, i)?,
                d1: decode_reg(a[1], op, i)?,
                s2: decode_src(a[2], op, i)?,
                d2: decode_reg(a[3], op, i)?,
            });
            push(DecodedOp::Trim {
                slots: decode_slots(a[4], op, i)?,
            });
        }
        op_move_call_last_ydft => {
            push(DecodedOp::Move {
                src: decode_src(a[0], op, i)?,
                dst: decode_reg(a[1], op, i)?,
            });
            let target = decode_label(a[2], op, i)?;
            let arity = *local_arities
                .get(&target)
                .ok_or(BuildError::ForeignLabel(target))?;
            let dealloc = decode_slots(a[3], op, i)?;
            push(DecodedOp::TailCallLocal {
                target,
                arity,
                dealloc: Some(dealloc),
            });
        }
        op_move_call_ext_last_ydet => {
            push(DecodedOp::Move {
                src: decode_src(a[0], op, i)?,
                dst: decode_reg(a[1], op, i)?,
            });
            let export = a[2].val as u32;
            let arity = decode_import_arity(import_arities, export, op, i)?;
            let dealloc = decode_slots(a[3], op, i)?;
            push(DecodedOp::TailCallExt {
                export,
                arity,
                dealloc: Some(dealloc),
            });
        }
        op_move_deallocate_return => {
            push(DecodedOp::Move {
                src: Src::Reg(Y0, 0),
                dst: 0,
            });
            push(DecodedOp::Deallocate { slots: 1 });
            push(DecodedOp::Return);
        }
        op_put_list_ssd => {
            push(DecodedOp::PutList {
                head: decode_src(a[0], op, i)?,
                tail: decode_src(a[1], op, i)?,
                dst: decode_reg(a[2], op, i)?,
            });
        }
        op_put_list2_sssd => {
            let dst = decode_reg(a[3], op, i)?;
            // `put_list2 Hd1 Hd2 Tl Dst` builds `[Hd2 | [Hd1 | Tl]]` (emit_put_list2).
            push(DecodedOp::PutCons {
                head: decode_src(a[0], op, i)?,
                tail: decode_src(a[2], op, i)?,
            });
            push(DecodedOp::AppendCons {
                head: decode_src(a[1], op, i)?,
            });
            push(DecodedOp::StoreCons { dst });
        }
        op_put_list_deallocate_ssdt => {
            push(DecodedOp::PutList {
                head: decode_src(a[0], op, i)?,
                tail: decode_src(a[1], op, i)?,
                dst: decode_reg(a[2], op, i)?,
            });
            push(DecodedOp::Deallocate {
                slots: decode_slots(a[3], op, i)?,
            });
        }
        // arm arithmetic: `j I s s d` (`fail, live, lhs, rhs, dst`)
        op_i_plus_jIssd => push(decode_arith_jissd(ArithOp::Add, op, i)?),
        op_i_minus_jIssd => push(decode_arith_jissd(ArithOp::Sub, op, i)?),
        op_i_m_div_jIssd => push(decode_arith_jissd(ArithOp::Div, op, i)?),
        op_i_int_div_jIssd => push(decode_arith_jissd(ArithOp::IntDiv, op, i)?),
        op_i_rem_jIssd => push(decode_arith_jissd(ArithOp::Rem, op, i)?),
        op_i_bsl_jIssd => push(decode_arith_jissd(ArithOp::Bsl, op, i)?),
        op_i_bsr_jIssd => push(decode_arith_jissd(ArithOp::Bsr, op, i)?),
        op_i_band_jIssd => push(decode_arith_jissd(ArithOp::Band, op, i)?),
        op_i_bor_jIssd => push(decode_arith_jissd(ArithOp::Bor, op, i)?),
        op_i_bxor_jIssd => push(decode_arith_jissd(ArithOp::Bxor, op, i)?),
        op_i_unary_minus_jIsd => {
            push(DecodedOp::UnaryArith {
                op: UnaryArithOp::Neg,
                fail: decode_label(a[0], op, i)?,
                src: decode_src(a[2], op, i)?,
                dst: decode_reg(a[3], op, i)?,
            });
        }
        op_i_bnot_jIsd => {
            push(DecodedOp::UnaryArith {
                op: UnaryArithOp::Bnot,
                fail: decode_label(a[0], op, i)?,
                src: decode_src(a[2], op, i)?,
                dst: decode_reg(a[3], op, i)?,
            });
        }
        op_i_div_rem_jIssdd => {
            push(DecodedOp::DivRem {
                first: ArithOp::IntDiv,
                fail: decode_label(a[0], op, i)?,
                lhs: decode_src(a[2], op, i)?,
                rhs: decode_src(a[3], op, i)?,
                quo: decode_reg(a[4], op, i)?,
                rem: decode_reg(a[5], op, i)?,
            });
        }
        op_i_rem_div_jIssdd => {
            push(DecodedOp::DivRem {
                first: ArithOp::Rem,
                fail: decode_label(a[0], op, i)?,
                lhs: decode_src(a[2], op, i)?,
                rhs: decode_src(a[3], op, i)?,
                rem: decode_reg(a[4], op, i)?,
                quo: decode_reg(a[5], op, i)?,
            });
        }
        // arm BIFs
        op_bif_bit_size_jsd => {
            push(DecodedOp::PureBif {
                op: PureBifOp::BitSize,
                fail: decode_label(a[0], op, i)?,
                args: smallvec![decode_src(a[1], op, i)?],
                dst: decode_reg(a[2], op, i)?,
            });
        }
        op_bif_byte_size_jsd => {
            push(DecodedOp::PureBif {
                op: PureBifOp::ByteSize,
                fail: decode_label(a[0], op, i)?,
                args: smallvec![decode_src(a[1], op, i)?],
                dst: decode_reg(a[2], op, i)?,
            });
        }
        op_bif_tuple_size_jSd => {
            push(DecodedOp::PureBif {
                op: PureBifOp::TupleSize,
                fail: decode_label(a[0], op, i)?,
                args: smallvec![decode_src(a[1], op, i)?],
                dst: decode_reg(a[2], op, i)?,
            });
        }
        // arm/ops.tab specializes tl/1, and/2, or/2 and not/1 (`bif_tl`, `bif_and`, `bif_or`,
        // `bif_not`) where x86/ops.tab keeps `i_bif1`/`i_bif2` with `bif_table[BIF_x].f`: the
        // region lowers both as that call of the erts BIF.
        op_bif_tl_sd => push(DecodedOp::GuardBif {
            bif_fn: bif_fn(bif_id("tl_1")),
            fail: 0,
            args: smallvec![decode_src(a[0], op, i)?],
            dst: decode_reg(a[1], op, i)?,
        }),
        op_bif_and_jssd => push(DecodedOp::GuardBif {
            bif_fn: bif_fn(bif_id("and_2")),
            fail: decode_label(a[0], op, i)?,
            args: smallvec![decode_src(a[1], op, i)?, decode_src(a[2], op, i)?],
            dst: decode_reg(a[3], op, i)?,
        }),
        op_bif_or_jssd => push(DecodedOp::GuardBif {
            bif_fn: bif_fn(bif_id("or_2")),
            fail: decode_label(a[0], op, i)?,
            args: smallvec![decode_src(a[1], op, i)?, decode_src(a[2], op, i)?],
            dst: decode_reg(a[3], op, i)?,
        }),
        op_bif_not_jSd => push(DecodedOp::GuardBif {
            bif_fn: bif_fn(bif_id("not_1")),
            fail: decode_label(a[0], op, i)?,
            args: smallvec![decode_src(a[1], op, i)?],
            dst: decode_reg(a[2], op, i)?,
        }),
        _ => {
            return Err(BuildError::UnsupportedOp {
                specific: op.specific,
                name: op_name(op.specific),
                op_index: i,
            });
        }
    }
    Ok(())
}

fn decode_arith_jissd(aop: ArithOp, op: &ImageOp, i: usize) -> Result<DecodedOp, BuildError> {
    Ok(DecodedOp::Arith {
        op: aop,
        fail: decode_label(op.args[0], op, i)?,
        lhs: decode_src(op.args[2], op, i)?,
        rhs: decode_src(op.args[3], op, i)?,
        dst: decode_reg(op.args[4], op, i)?,
    })
}

/// `bif_table[id].f`, the operand the x86 `i_bif1`/`i_bif2` carry for the same BIF
/// (`stp->bif_imports[i]->f`, erts/emulator/beam/jit/asm_load.c `beam_load_emit_op` case 'b').
fn bif_fn(id: u16) -> u64 {
    bif_table[usize::from(id)].f as usize as u64
}
