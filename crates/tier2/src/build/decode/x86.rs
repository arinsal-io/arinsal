//! x86-64 specific-instruction decoding (`erts/emulator/beam/jit/x86/ops.tab`).

use super::{
    BuildError, Decoded, DecodedOp, decode_label, decode_reg, decode_slots, decode_src, op_name,
};
use crate::image::ImageOp;
use arinsal_beamasm::common::args::ArgVal;
use arinsal_beamops::beam_opcodes::*;
use arinsal_opt_ir::{ArithOp, PureBifOp, TestOp, UnaryArithOp};
use smallvec::smallvec;
use std::collections::HashMap;

/// The operands of an integer arithmetic instruction, whose BEAM Type-chunk types the
/// baseline's `instr_arith.cpp` reads (`always_one_of`) to drop its operand tag tests.
pub(crate) fn arith_operand_args(op: &ImageOp) -> Option<(ArgVal, Option<ArgVal>)> {
    let a = &op.args;
    match op.specific {
        op_i_plus_ssjd | op_i_minus_ssjd | op_i_rem_ssjd | op_i_bsl_ssjd | op_i_bsr_ssjd
        | op_i_band_ssjd => Some((*a.first()?, Some(*a.get(1)?))),
        op_i_int_div_jssd | op_i_bor_jssd | op_i_bxor_jssd => Some((*a.get(1)?, Some(*a.get(2)?))),
        op_i_unary_minus_sjd => Some((*a.first()?, None)),
        op_i_bnot_jsd => Some((*a.get(1)?, None)),
        _ => None,
    }
}

pub(super) fn decode_arch_op(
    op: &ImageOp,
    i: usize,
    _local_arities: &HashMap<u32, u16>,
    _import_arities: &[u16],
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
        op_move_two_words_sdsd => {
            push(DecodedOp::MoveTwo {
                s1: decode_src(a[0], op, i)?,
                d1: decode_reg(a[1], op, i)?,
                s2: decode_src(a[2], op, i)?,
                d2: decode_reg(a[3], op, i)?,
            });
        }
        op_i_trim_t => {
            push(DecodedOp::Trim {
                slots: decode_slots(a[0], op, i)?,
            });
        }
        op_is_nonempty_list_get_list_fSdd => {
            let fail = decode_label(a[0], op, i)?;
            let src = decode_src(a[1], op, i)?;
            let hd = decode_reg(a[2], op, i)?;
            let tl = decode_reg(a[3], op, i)?;
            push(DecodedOp::Test {
                fail,
                test: TestOp::IsNonemptyList,
                args: smallvec![src],
            });
            push(DecodedOp::GetList {
                src,
                hd: Some(hd),
                tl: Some(tl),
            });
        }
        op_is_nonempty_list_get_hd_fSd => {
            let fail = decode_label(a[0], op, i)?;
            let src = decode_src(a[1], op, i)?;
            let hd = decode_reg(a[2], op, i)?;
            push(DecodedOp::Test {
                fail,
                test: TestOp::IsNonemptyList,
                args: smallvec![src],
            });
            push(DecodedOp::GetList {
                src,
                hd: Some(hd),
                tl: None,
            });
        }
        op_is_nonempty_list_get_tl_fSd => {
            let fail = decode_label(a[0], op, i)?;
            let src = decode_src(a[1], op, i)?;
            let tl = decode_reg(a[2], op, i)?;
            push(DecodedOp::Test {
                fail,
                test: TestOp::IsNonemptyList,
                args: smallvec![src],
            });
            push(DecodedOp::GetList {
                src,
                hd: None,
                tl: Some(tl),
            });
        }
        op_put_cons_ss => {
            push(DecodedOp::PutCons {
                head: decode_src(a[0], op, i)?,
                tail: decode_src(a[1], op, i)?,
            });
        }
        op_append_cons_Is => {
            push(DecodedOp::AppendCons {
                head: decode_src(a[1], op, i)?,
            });
        }
        op_store_cons_Id => {
            push(DecodedOp::StoreCons {
                dst: decode_reg(a[1], op, i)?,
            });
        }
        // x86 arithmetic: `ssjd` (`lhs, rhs, fail, dst`)
        op_i_plus_ssjd => push(decode_arith_ssjd(ArithOp::Add, op, i)?),
        op_i_minus_ssjd => push(decode_arith_ssjd(ArithOp::Sub, op, i)?),
        op_i_rem_ssjd => push(decode_arith_ssjd(ArithOp::Rem, op, i)?),
        op_i_bsl_ssjd => push(decode_arith_ssjd(ArithOp::Bsl, op, i)?),
        op_i_bsr_ssjd => push(decode_arith_ssjd(ArithOp::Bsr, op, i)?),
        op_i_band_ssjd => push(decode_arith_ssjd(ArithOp::Band, op, i)?),
        // x86 arithmetic: `jssd` (`fail, lhs, rhs, dst`)
        op_i_m_div_jssd => push(decode_arith_jssd(ArithOp::Div, op, i)?),
        op_i_int_div_jssd => push(decode_arith_jssd(ArithOp::IntDiv, op, i)?),
        op_i_bor_jssd => push(decode_arith_jssd(ArithOp::Bor, op, i)?),
        op_i_bxor_jssd => push(decode_arith_jssd(ArithOp::Bxor, op, i)?),
        // x86 unary arithmetic: `sjd` (`src, fail, dst`)
        op_i_unary_minus_sjd => {
            push(DecodedOp::UnaryArith {
                op: UnaryArithOp::Neg,
                src: decode_src(a[0], op, i)?,
                fail: decode_label(a[1], op, i)?,
                dst: decode_reg(a[2], op, i)?,
            });
        }
        op_i_bnot_jsd => {
            push(DecodedOp::UnaryArith {
                op: UnaryArithOp::Bnot,
                fail: decode_label(a[0], op, i)?,
                src: decode_src(a[1], op, i)?,
                dst: decode_reg(a[2], op, i)?,
            });
        }
        // x86 fused div/rem
        op_i_div_rem_ssjdd => {
            push(DecodedOp::DivRem {
                first: ArithOp::IntDiv,
                lhs: decode_src(a[0], op, i)?,
                rhs: decode_src(a[1], op, i)?,
                fail: decode_label(a[2], op, i)?,
                quo: decode_reg(a[3], op, i)?,
                rem: decode_reg(a[4], op, i)?,
            });
        }
        op_i_rem_div_ssjdd => {
            push(DecodedOp::DivRem {
                first: ArithOp::Rem,
                lhs: decode_src(a[0], op, i)?,
                rhs: decode_src(a[1], op, i)?,
                fail: decode_label(a[2], op, i)?,
                rem: decode_reg(a[3], op, i)?,
                quo: decode_reg(a[4], op, i)?,
            });
        }
        // x86 size BIFs (`b j s d` / `b j S d`)
        op_bif_bit_size_bjsd => {
            push(DecodedOp::PureBif {
                op: PureBifOp::BitSize,
                fail: decode_label(a[1], op, i)?,
                args: smallvec![decode_src(a[2], op, i)?],
                dst: decode_reg(a[3], op, i)?,
            });
        }
        op_bif_byte_size_bjsd => {
            push(DecodedOp::PureBif {
                op: PureBifOp::ByteSize,
                fail: decode_label(a[1], op, i)?,
                args: smallvec![decode_src(a[2], op, i)?],
                dst: decode_reg(a[3], op, i)?,
            });
        }
        op_bif_tuple_size_bjSd => {
            push(DecodedOp::PureBif {
                op: PureBifOp::TupleSize,
                fail: decode_label(a[1], op, i)?,
                args: smallvec![decode_src(a[2], op, i)?],
                dst: decode_reg(a[3], op, i)?,
            });
        }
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

fn decode_arith_ssjd(aop: ArithOp, op: &ImageOp, i: usize) -> Result<DecodedOp, BuildError> {
    Ok(DecodedOp::Arith {
        op: aop,
        lhs: decode_src(op.args[0], op, i)?,
        rhs: decode_src(op.args[1], op, i)?,
        fail: decode_label(op.args[2], op, i)?,
        dst: decode_reg(op.args[3], op, i)?,
    })
}

fn decode_arith_jssd(aop: ArithOp, op: &ImageOp, i: usize) -> Result<DecodedOp, BuildError> {
    Ok(DecodedOp::Arith {
        op: aop,
        fail: decode_label(op.args[0], op, i)?,
        lhs: decode_src(op.args[1], op, i)?,
        rhs: decode_src(op.args[2], op, i)?,
        dst: decode_reg(op.args[3], op, i)?,
    })
}
