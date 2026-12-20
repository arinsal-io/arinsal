//! Shared specific-instruction decoding: labels, moves, type tests, switches,
//! frames/heaps, lists, tuples, and records.

use super::{
    BuildError, Decoded, DecodedOp, Src, decode_const, decode_label, decode_opt_label, decode_reg,
    decode_slots, decode_src, decode_tuple_pos, decode_word,
};
use crate::image::ImageOp;
use arinsal_beamops::beam_opcodes::*;
use arinsal_opt_ir::{Const, SwitchKind, TestOp};
use arinsal_term::Term;
use smallvec::{SmallVec, smallvec};

pub(super) fn decode_basic_op(
    op: &ImageOp,
    i: usize,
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
        op_clear_uniq_map => push(out, DecodedOp::ClearUniqMap),
        // Labels & metadata no-ops
        op_label_L | op_aligned_label_Lt => {
            push(out, DecodedOp::Label(decode_label(a[0], op, i)?));
        }
        op_line_I
        | op_executable_line_II
        | op_i_debug_line_IIt
        | op_i_line_breakpoint_trampoline
        | op_nif_start
        | op_load_tuple_ptr_s => {
            push(out, DecodedOp::Nop);
        }

        // Moves & swaps
        op_i_move_sd => {
            push(
                out,
                DecodedOp::Move {
                    src: decode_src(a[0], op, i)?,
                    dst: decode_reg(a[1], op, i)?,
                },
            );
        }
        op_swap_dd => {
            push(
                out,
                DecodedOp::Swap(decode_reg(a[0], op, i)?, decode_reg(a[1], op, i)?),
            );
        }

        // Type tests & comparisons
        op_is_integer_fs => push_test1(out, op, i, TestOp::IsInteger)?,
        op_is_float_fs => push_test1(out, op, i, TestOp::IsFloat)?,
        op_is_number_fs => push_test1(out, op, i, TestOp::IsNumber)?,
        op_is_atom_fs => push_test1(out, op, i, TestOp::IsAtom)?,
        op_is_pid_fs => push_test1(out, op, i, TestOp::IsPid)?,
        op_is_reference_fs => push_test1(out, op, i, TestOp::IsReference)?,
        op_is_port_fs => push_test1(out, op, i, TestOp::IsPort)?,
        op_is_nil_fS => push_test1(out, op, i, TestOp::IsNil)?,
        op_is_binary_fs => push_test1(out, op, i, TestOp::IsBinary)?,
        op_is_bitstring_fs => push_test1(out, op, i, TestOp::IsBitstr)?,
        op_is_list_fs => push_test1(out, op, i, TestOp::IsList)?,
        op_is_nonempty_list_fS => push_test1(out, op, i, TestOp::IsNonemptyList)?,
        op_i_is_tuple_fs => push_test1(out, op, i, TestOp::IsTuple)?,
        op_is_boolean_fs => push_test1(out, op, i, TestOp::IsBoolean)?,
        op_is_function_fS => push_test1(out, op, i, TestOp::IsFunction)?,
        op_is_map_fs => push_test1(out, op, i, TestOp::IsMap)?,
        op_is_function2_fss => push_is_function2(out, op, i)?,
        op_is_lt_fss => push_test2(out, op, i, TestOp::IsLt)?,
        op_is_ge_fss => push_test2(out, op, i, TestOp::IsGe)?,
        op_is_eq_fss => push_test2(out, op, i, TestOp::IsEq)?,
        op_is_ne_fss => push_test2(out, op, i, TestOp::IsNe)?,
        op_is_eq_exact_fss => push_test2(out, op, i, TestOp::IsEqExact)?,
        op_is_ne_exact_fss => push_test2(out, op, i, TestOp::IsNeExact)?,
        op_i_is_tuple_of_arity_fsA => {
            let fail = decode_label(a[0], op, i)?;
            let src = decode_src(a[1], op, i)?;
            let arity = (decode_word(a[2], op, i)? >> 6) as u32;
            push(
                out,
                DecodedOp::Test {
                    fail,
                    test: TestOp::IsTupleOfArity(arity),
                    args: smallvec![src],
                },
            );
        }
        op_i_is_tuple_of_arity_ff_ffsA => {
            let f1 = decode_label(a[0], op, i)?;
            let f2 = decode_label(a[1], op, i)?;
            let src = decode_src(a[2], op, i)?;
            let arity = (decode_word(a[3], op, i)? >> 6) as u32;
            push(
                out,
                DecodedOp::Test {
                    fail: f1,
                    test: TestOp::IsTuple,
                    args: smallvec![src],
                },
            );
            push(
                out,
                DecodedOp::Test {
                    fail: f2,
                    test: TestOp::TestArity(arity),
                    args: smallvec![src],
                },
            );
        }
        op_i_test_arity_fsA => {
            let fail = decode_label(a[0], op, i)?;
            let src = decode_src(a[1], op, i)?;
            let arity = (decode_word(a[2], op, i)? >> 6) as u32;
            push(
                out,
                DecodedOp::Test {
                    fail,
                    test: TestOp::TestArity(arity),
                    args: smallvec![src],
                },
            );
        }
        op_i_is_tagged_tuple_fsAa => {
            let fail = decode_label(a[0], op, i)?;
            let src = decode_src(a[1], op, i)?;
            let arity = (decode_word(a[2], op, i)? >> 6) as u32;
            let tag = a[3].val;
            push(
                out,
                DecodedOp::Test {
                    fail,
                    test: TestOp::IsTaggedTuple { arity, tag },
                    args: smallvec![src],
                },
            );
        }
        op_i_is_tagged_tuple_ff_ffsAa => {
            let f1 = decode_label(a[0], op, i)?;
            let f2 = decode_label(a[1], op, i)?;
            let src = decode_src(a[2], op, i)?;
            let arity = (decode_word(a[3], op, i)? >> 6) as u32;
            let tag = a[4].val;
            push(
                out,
                DecodedOp::Test {
                    fail: f1,
                    test: TestOp::IsTuple,
                    args: smallvec![src],
                },
            );
            push(
                out,
                DecodedOp::Test {
                    fail: f2,
                    test: TestOp::IsTaggedTuple { arity, tag },
                    args: smallvec![src],
                },
            );
        }
        op_is_int_in_range_fScc => {
            let fail = decode_label(a[0], op, i)?;
            let src = decode_src(a[1], op, i)?;
            push(
                out,
                DecodedOp::Test {
                    fail,
                    test: TestOp::IsIntInRange {
                        min: a[2].val,
                        max: a[3].val,
                    },
                    args: smallvec![src],
                },
            );
        }
        op_is_int_ge_fSc => {
            let fail = decode_label(a[0], op, i)?;
            let src = decode_src(a[1], op, i)?;
            push(
                out,
                DecodedOp::Test {
                    fail,
                    test: TestOp::IsIntGe { min: a[2].val },
                    args: smallvec![src],
                },
            );
        }
        op_is_in_range_ffScc => {
            let f1 = decode_label(a[0], op, i)?;
            let f2 = decode_label(a[1], op, i)?;
            let src = decode_src(a[2], op, i)?;
            let min = decode_src(a[3], op, i)?;
            let max = decode_src(a[4], op, i)?;
            push(
                out,
                DecodedOp::Test {
                    fail: f1,
                    test: TestOp::IsGe,
                    args: smallvec![src, min],
                },
            );
            push(
                out,
                DecodedOp::Test {
                    fail: f2,
                    test: TestOp::IsGe,
                    args: smallvec![max, src],
                },
            );
        }
        op_is_ge_lt_ffScc => {
            let f1 = decode_label(a[0], op, i)?;
            let f2 = decode_label(a[1], op, i)?;
            let src = decode_src(a[2], op, i)?;
            let a_const = decode_src(a[3], op, i)?;
            let b_const = decode_src(a[4], op, i)?;
            push(
                out,
                DecodedOp::Test {
                    fail: f1,
                    test: TestOp::IsGe,
                    args: smallvec![src, a_const],
                },
            );
            // ops.tab fuses `is_ge Small Src A | is_lt Large B Src`: the second test is
            // `B < Src`, as `emit_is_ge_lt` compares (`cmp ARG3, ARG1; jge Fail2`).
            push(
                out,
                DecodedOp::Test {
                    fail: f2,
                    test: TestOp::IsLt,
                    args: smallvec![b_const, src],
                },
            );
        }
        op_is_ge_ge_ffScc => {
            let f1 = decode_label(a[0], op, i)?;
            let f2 = decode_label(a[1], op, i)?;
            let src = decode_src(a[2], op, i)?;
            let lo = decode_src(a[3], op, i)?;
            let hi = decode_src(a[4], op, i)?;
            push(
                out,
                DecodedOp::Test {
                    fail: f1,
                    test: TestOp::IsGe,
                    args: smallvec![src, lo],
                },
            );
            push(
                out,
                DecodedOp::Test {
                    fail: f2,
                    test: TestOp::IsGe,
                    args: smallvec![src, hi],
                },
            );
        }

        // Jumps & selects
        op_jump_f => {
            push(out, DecodedOp::Jump(decode_label(a[0], op, i)?));
        }
        op_i_select_val_bins_sfI
        | op_i_select_val_bins_snI
        | op_i_select_val_lins_sfI
        | op_i_select_val_lins_snI => {
            let src = decode_src(a[0], op, i)?;
            let fail = decode_opt_label(a[1], op, i)?;
            let rest = &a[3..];
            let count = rest.len() / 2;
            let mut cases = SmallVec::with_capacity(count);
            for k in 0..count {
                let val = decode_const(rest[k], op, i)?;
                let lbl = decode_label(rest[count + k], op, i)?;
                cases.push((val, lbl));
            }
            push(
                out,
                DecodedOp::Switch {
                    src,
                    kind: SwitchKind::Val,
                    fail,
                    cases,
                },
            );
        }
        op_i_select_tuple_arity_SfI => {
            let src = decode_src(a[0], op, i)?;
            let fail = Some(decode_label(a[1], op, i)?);
            let rest = &a[3..];
            let count = rest.len() / 2;
            let mut cases = SmallVec::with_capacity(count);
            for k in 0..count {
                let val = decode_const(rest[k], op, i)?;
                let lbl = decode_label(rest[count + k], op, i)?;
                cases.push((val, lbl));
            }
            push(
                out,
                DecodedOp::Switch {
                    src,
                    kind: SwitchKind::TupleArity,
                    fail,
                    cases,
                },
            );
        }
        op_i_jump_on_val_sfWI | op_i_jump_on_val_snWI => {
            let src = decode_src(a[0], op, i)?;
            let fail = decode_opt_label(a[1], op, i)?;
            let base = decode_word(a[2], op, i)?;
            let rest = &a[4..];
            let mut cases = SmallVec::with_capacity(rest.len());
            for (k, &lbl_arg) in rest.iter().enumerate() {
                let lbl = decode_label(lbl_arg, op, i)?;
                cases.push((Const::Word(base.wrapping_add(k as u64)), lbl));
            }
            push(
                out,
                DecodedOp::Switch {
                    src,
                    kind: SwitchKind::JumpOnVal { base },
                    fail,
                    cases,
                },
            );
        }

        // Frame & heap
        op_allocate_tt => {
            push(
                out,
                DecodedOp::Allocate {
                    slots: decode_slots(a[0], op, i)?,
                    heap_words: 0,
                    live: decode_slots(a[1], op, i)?,
                },
            );
        }
        op_allocate_heap_tIt => {
            push(
                out,
                DecodedOp::Allocate {
                    slots: decode_slots(a[0], op, i)?,
                    heap_words: decode_word(a[1], op, i)? as u32,
                    live: decode_slots(a[2], op, i)?,
                },
            );
        }
        op_deallocate_t => {
            push(
                out,
                DecodedOp::Deallocate {
                    slots: decode_slots(a[0], op, i)?,
                },
            );
        }
        op_test_heap_It => {
            push(
                out,
                DecodedOp::TestHeap {
                    words: decode_word(a[0], op, i)? as u32,
                    live: decode_slots(a[1], op, i)?,
                },
            );
        }
        op_init_yregs_I => {
            let mut regs = SmallVec::with_capacity(a.len().saturating_sub(1));
            for &arg in &a[1..] {
                regs.push(decode_reg(arg, op, i)?);
            }
            push(out, DecodedOp::InitYRegs(regs));
        }

        // Lists
        op_get_list_Sdd => {
            push(
                out,
                DecodedOp::GetList {
                    src: decode_src(a[0], op, i)?,
                    hd: Some(decode_reg(a[1], op, i)?),
                    tl: Some(decode_reg(a[2], op, i)?),
                },
            );
        }
        op_get_hd_Sd => {
            push(
                out,
                DecodedOp::GetList {
                    src: decode_src(a[0], op, i)?,
                    hd: Some(decode_reg(a[1], op, i)?),
                    tl: None,
                },
            );
        }
        op_get_tl_Sd => {
            push(
                out,
                DecodedOp::GetList {
                    src: decode_src(a[0], op, i)?,
                    hd: None,
                    tl: Some(decode_reg(a[1], op, i)?),
                },
            );
        }

        // Tuples & records
        op_i_get_tuple_element_sPS => {
            push(
                out,
                DecodedOp::GetTupleElement {
                    tuple: decode_src(a[0], op, i)?,
                    index: decode_tuple_pos(a[1], op, i)?,
                    dst: decode_reg(a[2], op, i)?,
                },
            );
        }
        op_get_two_tuple_elements_sPSS => {
            push(
                out,
                DecodedOp::GetTwoTupleElements {
                    tuple: decode_src(a[0], op, i)?,
                    index: decode_tuple_pos(a[1], op, i)?,
                    dst1: decode_reg(a[2], op, i)?,
                    dst2: decode_reg(a[3], op, i)?,
                },
            );
        }
        op_get_tuple_element_swap_sPdd => {
            push(
                out,
                DecodedOp::GetTupleElementSwap {
                    tuple: decode_src(a[0], op, i)?,
                    index: decode_tuple_pos(a[1], op, i)?,
                    dst: decode_reg(a[2], op, i)?,
                    other_dst: decode_reg(a[3], op, i)?,
                },
            );
        }
        op_put_tuple2_SA => {
            let dst = decode_reg(a[0], op, i)?;
            let mut elems = SmallVec::with_capacity(a.len().saturating_sub(2));
            for &arg in &a[2..] {
                elems.push(decode_src(arg, op, i)?);
            }
            push(out, DecodedOp::MakeTuple { dst, elems });
        }

        _ => return Ok(false),
    }
    Ok(true)
}

fn push_test1(
    out: &mut Vec<Decoded>,
    op: &ImageOp,
    idx: usize,
    test: TestOp,
) -> Result<(), BuildError> {
    let fail = decode_label(op.args[0], op, idx)?;
    let src = decode_src(op.args[1], op, idx)?;
    out.push(Decoded {
        op: DecodedOp::Test {
            fail,
            test,
            args: smallvec![src],
        },
        pc: op.code.start,
        end_pc: op.code.end,
    });
    Ok(())
}

/// `is_function2`: with a literal small arity erts compares the fun header with that arity cast
/// to `unsigned` (and fails above `MAX_ARG`), so the decoded literal is the cast value; a
/// register arity goes through `erl_is_function`, which compares the exact value. Both then
/// have the exact-arity semantics the facts and the lowering implement.
// Port of erts/emulator/beam/jit/x86/instr_common.cpp (emit_is_function2:
// `unsigned arity = Arity.as<ArgSmall>().getUnsigned()`), OTP-29.1.1.
fn push_is_function2(out: &mut Vec<Decoded>, op: &ImageOp, idx: usize) -> Result<(), BuildError> {
    let fail = decode_label(op.args[0], op, idx)?;
    let fun = decode_src(op.args[1], op, idx)?;
    let arity = match decode_src(op.args[2], op, idx)? {
        Src::Const(Const::Immed(word)) => {
            match Term::from_immed_word(word).and_then(Term::as_small) {
                Some(n) => Src::Const(Const::Immed(
                    Term::make_small(i64::from(n as u32)).tagged_word(),
                )),
                None => Src::Const(Const::Immed(word)),
            }
        }
        src => src,
    };
    out.push(Decoded {
        op: DecodedOp::Test {
            fail,
            test: TestOp::IsFunction2,
            args: smallvec![fun, arity],
        },
        pc: op.code.start,
        end_pc: op.code.end,
    });
    Ok(())
}

fn push_test2(
    out: &mut Vec<Decoded>,
    op: &ImageOp,
    idx: usize,
    test: TestOp,
) -> Result<(), BuildError> {
    let fail = decode_label(op.args[0], op, idx)?;
    let s1 = decode_src(op.args[1], op, idx)?;
    let s2 = decode_src(op.args[2], op, idx)?;
    out.push(Decoded {
        op: DecodedOp::Test {
            fail,
            test,
            args: smallvec![s1, s2],
        },
        pc: op.code.start,
        end_pc: op.code.end,
    });
    Ok(())
}
