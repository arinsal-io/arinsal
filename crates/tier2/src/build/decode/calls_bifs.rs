//! Shared specific-instruction decoding: pure/guard BIFs, `mul_add`, calls (local, external,
//! fun, light BIF), returns, send, apply, yields, and error exits.

use super::Src;
use super::{
    BuildError, Decoded, DecodedOp, decode_const, decode_import_arity, decode_label, decode_reg,
    decode_slots, decode_src, decode_word,
};
use crate::image::ImageOp;
use arinsal_beamasm::common::args::ArgVal;
use arinsal_beamops::beam_opcodes::*;
use arinsal_opt_ir::{ExitReason, PureBifOp, Y0};
use smallvec::{SmallVec, smallvec};
use std::collections::HashMap;

/// The operands, in the order of the IR operation's, of the instructions beside
/// [`arith_operand_args`](super::arith_operand_args)' whose checks the baseline leaves out by the
/// range of an operand: `i_mul_add` and the position of `element/2`.
pub(crate) fn range_checked_args(op: &ImageOp) -> Option<[Option<ArgVal>; 3]> {
    let a = &op.args;
    match op.specific {
        op_i_mul_add_jssssd => Some([a.get(1).copied(), a.get(2).copied(), a.get(4).copied()]),
        op_bif_element_jssd => Some([a.get(1).copied(), None, None]),
        _ => None,
    }
}

pub(super) fn decode_ext_op(
    op: &ImageOp,
    i: usize,
    local_arities: &HashMap<u32, u16>,
    import_arities: &[u16],
    exit_imports: &[bool],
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
        // Shared mul_add
        op_i_mul_add_jssssd => {
            let fail = decode_label(a[0], op, i)?;
            let lhs = decode_src(a[1], op, i)?;
            let rhs = decode_src(a[2], op, i)?;
            let addend = decode_src(a[4], op, i)?;
            let dst = decode_reg(a[5], op, i)?;
            push(
                out,
                DecodedOp::MulAdd {
                    fail,
                    lhs,
                    rhs,
                    addend,
                    dst,
                },
            );
        }

        // Pure value BIFs (shared across x86 & arm)
        op_bif_hd_sd => {
            push(
                out,
                DecodedOp::PureBif {
                    op: PureBifOp::Hd,
                    fail: 0,
                    args: smallvec![decode_src(a[0], op, i)?],
                    dst: decode_reg(a[1], op, i)?,
                },
            );
        }
        op_bif_element_jssd => {
            push(
                out,
                DecodedOp::PureBif {
                    op: PureBifOp::Element,
                    fail: decode_label(a[0], op, i)?,
                    args: smallvec![decode_src(a[1], op, i)?, decode_src(a[2], op, i)?],
                    dst: decode_reg(a[3], op, i)?,
                },
            );
        }
        op_bif_node_jSd => {
            push(
                out,
                DecodedOp::PureBif {
                    op: PureBifOp::Node1,
                    fail: decode_label(a[0], op, i)?,
                    args: smallvec![decode_src(a[1], op, i)?],
                    dst: decode_reg(a[2], op, i)?,
                },
            );
        }
        op_bif_max_ssd => push_infallible_bif2(out, op, i, PureBifOp::Max)?,
        op_bif_min_ssd => push_infallible_bif2(out, op, i, PureBifOp::Min)?,
        op_bif_is_eq_exact_Ssd => push_infallible_bif2(out, op, i, PureBifOp::IsEqExact)?,
        op_bif_is_ne_exact_Ssd => push_infallible_bif2(out, op, i, PureBifOp::IsNeExact)?,
        op_bif_is_ge_ssd => push_infallible_bif2(out, op, i, PureBifOp::IsGe)?,
        op_bif_is_lt_ssd => push_infallible_bif2(out, op, i, PureBifOp::IsLt)?,
        op_self_d => {
            push(
                out,
                DecodedOp::PureBif {
                    op: PureBifOp::SelfPid,
                    fail: 0,
                    args: SmallVec::new(),
                    dst: decode_reg(a[0], op, i)?,
                },
            );
        }
        op_node_d => {
            push(
                out,
                DecodedOp::PureBif {
                    op: PureBifOp::Node0,
                    fail: 0,
                    args: SmallVec::new(),
                    dst: decode_reg(a[0], op, i)?,
                },
            );
        }
        op_nofail_bif1_sbd => {
            push(
                out,
                DecodedOp::GuardBif {
                    bif_fn: decode_word(a[1], op, i)?,
                    fail: 0,
                    args: smallvec![decode_src(a[0], op, i)?],
                    dst: decode_reg(a[2], op, i)?,
                },
            );
        }
        op_nofail_bif2_ssbd => {
            push(
                out,
                DecodedOp::GuardBif {
                    bif_fn: decode_word(a[2], op, i)?,
                    fail: 0,
                    args: smallvec![decode_src(a[0], op, i)?, decode_src(a[1], op, i)?],
                    dst: decode_reg(a[3], op, i)?,
                },
            );
        }
        op_i_bif1_sjbd => {
            push(
                out,
                DecodedOp::GuardBif {
                    bif_fn: decode_word(a[2], op, i)?,
                    fail: decode_label(a[1], op, i)?,
                    args: smallvec![decode_src(a[0], op, i)?],
                    dst: decode_reg(a[3], op, i)?,
                },
            );
        }
        op_i_bif2_ssjbd => {
            push(
                out,
                DecodedOp::GuardBif {
                    bif_fn: decode_word(a[3], op, i)?,
                    fail: decode_label(a[2], op, i)?,
                    args: smallvec![decode_src(a[0], op, i)?, decode_src(a[1], op, i)?],
                    dst: decode_reg(a[4], op, i)?,
                },
            );
        }
        op_i_bif3_sssjbd => {
            push(
                out,
                DecodedOp::GuardBif {
                    bif_fn: decode_word(a[4], op, i)?,
                    fail: decode_label(a[3], op, i)?,
                    args: smallvec![
                        decode_src(a[0], op, i)?,
                        decode_src(a[1], op, i)?,
                        decode_src(a[2], op, i)?,
                    ],
                    dst: decode_reg(a[5], op, i)?,
                },
            );
        }

        // Calls, returns, send, apply
        op_i_call_f => {
            let target = decode_label(a[0], op, i)?;
            let arity = *local_arities
                .get(&target)
                .ok_or(BuildError::ForeignLabel(target))?;
            push(out, DecodedOp::CallLocal { target, arity });
        }
        op_i_call_only_f => {
            let target = decode_label(a[0], op, i)?;
            let arity = *local_arities
                .get(&target)
                .ok_or(BuildError::ForeignLabel(target))?;
            push(
                out,
                DecodedOp::TailCallLocal {
                    target,
                    arity,
                    dealloc: None,
                },
            );
        }
        op_i_call_last_ft => {
            let target = decode_label(a[0], op, i)?;
            let arity = *local_arities
                .get(&target)
                .ok_or(BuildError::ForeignLabel(target))?;
            let dealloc = decode_slots(a[1], op, i)?;
            push(
                out,
                DecodedOp::TailCallLocal {
                    target,
                    arity,
                    dealloc: Some(dealloc),
                },
            );
        }
        op_i_call_ext_e => {
            let export = a[0].val as u32;
            let arity = decode_import_arity(import_arities, export, op, i)?;
            push(out, DecodedOp::CallExt { export, arity });
        }
        op_i_call_ext_only_e => {
            let export = a[0].val as u32;
            let arity = decode_import_arity(import_arities, export, op, i)?;
            push(
                out,
                DecodedOp::TailCallExt {
                    export,
                    arity,
                    dealloc: None,
                },
            );
        }
        op_i_call_ext_last_et => {
            let export = a[0].val as u32;
            let arity = decode_import_arity(import_arities, export, op, i)?;
            let dealloc = decode_slots(a[1], op, i)?;
            push(
                out,
                DecodedOp::TailCallExt {
                    export,
                    arity,
                    dealloc: Some(dealloc),
                },
            );
        }
        op_call_light_bif_be => {
            let bif_fn = decode_word(a[0], op, i)?;
            let export = a[1].val as u32;
            let arity = decode_import_arity(import_arities, export, op, i)?;
            if exit_imports[export as usize] {
                // The loader drops the `deallocate; return` after a BIF that always raises
                // (`call_ext_only Ar Bif | is_exit_bif(Bif) => allocate u Ar | call_light_bif
                // Bif`): the call ends its path, and the next label is no successor of it.
                push(
                    out,
                    DecodedOp::Exit {
                        reason: ExitReason::Raise,
                        uses: (0..arity).map(|r| Src::Reg(r, 0)).collect(),
                    },
                );
            } else {
                push(
                    out,
                    DecodedOp::CallLightBif {
                        bif_fn,
                        export,
                        arity,
                    },
                );
            }
        }
        op_call_bif_mfa_aaI => {
            let module = a[0].val;
            let function = a[1].val;
            let arity = decode_slots(a[2], op, i)?;
            push(
                out,
                DecodedOp::TailCallBifMfa {
                    module,
                    function,
                    arity,
                },
            );
        }
        // The marked forms call through the same baseline instruction and record its
        // return address and caller slot in the module's site table.
        op_i_call_fun_t | op_i_call_fun_linear_tt | op_i_call_fun_entry_ttt => {
            let arity = decode_slots(a[0], op, i)?;
            let linear_slot = a
                .get(1)
                .map(|&slot| decode_slots(slot, op, i).map(|y| Y0 + y))
                .transpose()?;
            push(
                out,
                DecodedOp::CallFun {
                    arity,
                    fun_reg: None,
                    tag: None,
                    linear_slot,
                },
            );
        }
        op_i_call_fun_last_tt => {
            let arity = decode_slots(a[0], op, i)?;
            let dealloc = decode_slots(a[1], op, i)?;
            push(
                out,
                DecodedOp::TailCallFun {
                    arity,
                    fun_reg: None,
                    tag: None,
                    dealloc: Some(dealloc),
                },
            );
        }
        op_i_call_fun2_atS
        | op_i_call_fun2_FtS
        | op_i_call_fun2_linear_atSt
        | op_i_call_fun2_linear_FtSt
        | op_i_call_fun2_entry_atStt
        | op_i_call_fun2_entry_FtStt => {
            let tag = decode_const(a[0], op, i)?;
            let arity = decode_slots(a[1], op, i)?;
            let fun_reg = decode_reg(a[2], op, i)?;
            let linear_slot = a
                .get(3)
                .map(|&slot| decode_slots(slot, op, i).map(|y| Y0 + y))
                .transpose()?;
            push(
                out,
                DecodedOp::CallFun {
                    arity,
                    fun_reg: Some(fun_reg),
                    tag: Some(tag),
                    linear_slot,
                },
            );
        }
        op_i_call_fun2_last_atSt | op_i_call_fun2_last_FtSt => {
            let tag = decode_const(a[0], op, i)?;
            let arity = decode_slots(a[1], op, i)?;
            let fun_reg = decode_reg(a[2], op, i)?;
            let dealloc = decode_slots(a[3], op, i)?;
            push(
                out,
                DecodedOp::TailCallFun {
                    arity,
                    fun_reg: Some(fun_reg),
                    tag: Some(tag),
                    dealloc: Some(dealloc),
                },
            );
        }
        op_apply_t => {
            let arity = decode_slots(a[0], op, i)?;
            push(
                out,
                DecodedOp::Apply {
                    arity,
                    fixed_arity: true,
                    has_module: true,
                },
            );
        }
        op_apply_last_tt => {
            let arity = decode_slots(a[0], op, i)?;
            let dealloc = decode_slots(a[1], op, i)?;
            push(
                out,
                DecodedOp::TailApply {
                    arity,
                    fixed_arity: true,
                    has_module: true,
                    dealloc: Some(dealloc),
                },
            );
        }
        op_i_apply => {
            push(
                out,
                DecodedOp::Apply {
                    arity: 3,
                    fixed_arity: false,
                    has_module: true,
                },
            );
        }
        op_i_apply_last_t => {
            let dealloc = decode_slots(a[0], op, i)?;
            push(
                out,
                DecodedOp::TailApply {
                    arity: 3,
                    fixed_arity: false,
                    has_module: true,
                    dealloc: Some(dealloc),
                },
            );
        }
        op_i_apply_only => {
            push(
                out,
                DecodedOp::TailApply {
                    arity: 3,
                    fixed_arity: false,
                    has_module: true,
                    dealloc: None,
                },
            );
        }
        op_i_apply_fun => {
            push(
                out,
                DecodedOp::Apply {
                    arity: 2,
                    fixed_arity: false,
                    has_module: false,
                },
            );
        }
        op_i_apply_fun_last_t => {
            let dealloc = decode_slots(a[0], op, i)?;
            push(
                out,
                DecodedOp::TailApply {
                    arity: 2,
                    fixed_arity: false,
                    has_module: false,
                    dealloc: Some(dealloc),
                },
            );
        }
        op_i_apply_fun_only => {
            push(
                out,
                DecodedOp::TailApply {
                    arity: 2,
                    fixed_arity: false,
                    has_module: false,
                    dealloc: None,
                },
            );
        }
        op_send => push(out, DecodedOp::Send),
        op_i_yield => push(out, DecodedOp::Yield),
        op_return => push(out, DecodedOp::Return),

        // Error exits (exiting to dominating ReexecPoint lets baseline raise with exact PC)
        op_badmatch_s => push(
            out,
            DecodedOp::Exit {
                reason: ExitReason::Badmatch,
                uses: smallvec![decode_src(a[0], op, i)?],
            },
        ),
        op_case_end_s => push(
            out,
            DecodedOp::Exit {
                reason: ExitReason::CaseEnd,
                uses: smallvec![decode_src(a[0], op, i)?],
            },
        ),
        op_if_end => push(
            out,
            DecodedOp::Exit {
                reason: ExitReason::IfEnd,
                uses: SmallVec::new(),
            },
        ),
        op_badrecord_s => push(
            out,
            DecodedOp::Exit {
                reason: ExitReason::Badrecord,
                uses: smallvec![decode_src(a[0], op, i)?],
            },
        ),
        op_raise_ss => push(
            out,
            DecodedOp::Exit {
                reason: ExitReason::Raise,
                uses: smallvec![decode_src(a[0], op, i)?, decode_src(a[1], op, i)?],
            },
        ),
        op_system_limit_body => push(
            out,
            DecodedOp::Exit {
                reason: ExitReason::SystemLimit,
                uses: SmallVec::new(),
            },
        ),
        op_i_lambda_error_t => push(
            out,
            DecodedOp::Exit {
                reason: ExitReason::LambdaError,
                uses: SmallVec::new(),
            },
        ),

        _ => return Ok(false),
    }
    Ok(true)
}

fn push_infallible_bif2(
    out: &mut Vec<Decoded>,
    op: &ImageOp,
    idx: usize,
    bop: PureBifOp,
) -> Result<(), BuildError> {
    out.push(Decoded {
        op: DecodedOp::PureBif {
            op: bop,
            fail: 0,
            args: smallvec![
                decode_src(op.args[0], op, idx)?,
                decode_src(op.args[1], op, idx)?,
            ],
            dst: decode_reg(op.args[2], op, idx)?,
        },
        pc: op.code.start,
        end_pc: op.code.end,
    });
    Ok(())
}
