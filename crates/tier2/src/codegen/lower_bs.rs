//! Lowering of the binary-matching ops of a region via [`arinsal_beamasm::tier2_bs`].
//!
//! Each op reads and advances its context's cursor ([`super::bs_cursor`]); the room and value
//! tests jump to the op's fail label: the region's fail edge of a `GuardFailBranch` (as
//! `emit_i_bs_match_test_heap` branches to its fail label), or the exit to the op's
//! re-execution point when the baseline's fail label is outside the region.
// Anchors: erts/emulator/beam/jit/x86/instr_bs.cpp (emit_i_bs_start_match3,
// emit_i_bs_match_test_heap, emit_bs_get_tail, emit_i_bs_get_position, emit_bs_set_position,
// emit_i_bs_skip_bits2), OTP-29.1.1.

use super::bs_cursor::{is_bs_guard_block, moves_cursor};
use super::homes::{HomePlan, heap_bytes};
use super::lower::{EdgeTrampoline, ExitStubs, edge_label, to_tier2_fact};
use crate::facts::BlockFacts;
use crate::regalloc::RegAlloc;
use arinsal_beamasm::BeamModuleAssembler;
use arinsal_beamasm::tier2_core::Label;
use arinsal_beamasm::tier2_core::{Tier2Clobber, Tier2EmitStats, Tier2Loc};
use arinsal_opt_ir::{Block, BlockId, BsSize, IrInst, IrOp, Terminator, TypeFact, ValueId};
use std::collections::HashMap;

/// The value registers the emitter of a binary-matching op writes: none, except the runtime
/// call that builds a sub-bitstring of more than 64 bits (the reads keep rcx, their shift
/// count, in a scratch register).
pub(super) fn bs_clobber(op: &IrOp) -> Tier2Clobber {
    match *op {
        IrOp::BsGetBinary {
            size: BsSize::ConstBits(bits),
            ..
        } if bits > 64 => Tier2Clobber::ALL,
        _ => Tier2Clobber::SCRATCH,
    }
}

/// A small, room-proved integer extraction can use a bit window shared with its neighbors.
fn integer_segment(inst: &IrInst) -> Option<(ValueId, ValueId, u64, u64)> {
    match inst.op {
        IrOp::BsGetInteger {
            ctx,
            cursor: Some(cursor),
            size: BsSize::ConstBits(bits),
            flags,
            checked: false,
            ..
        } => Some((ctx, cursor, bits, u64::from(flags))),
        _ => None,
    }
}

/// Lowers the consecutive integer extractions of a single match as one read of up to 64 bits.
/// A check, safepoint or new baseline instruction ends the window.
// Port of erts/emulator/beam/jit/beam_jit_bs.cpp (beam_jit_opt_bsm_segments,
// GetInteger → Read + ExtractInteger), OTP-29.1.1.
pub(super) fn emit_integer_read(
    ba: &mut BeamModuleAssembler,
    ra: &mut RegAlloc<'_>,
    blk: &Block,
    start: usize,
    limit: usize,
) -> Option<usize> {
    let first = &blk.insts[start];
    let (ctx, cursor, mut width, _) = integer_segment(first)?;
    let mut end = start + 1;
    for inst in &blk.insts[end..limit] {
        let Some((next_ctx, next_cursor, bits, _)) = integer_segment(inst) else {
            break;
        };
        if inst.baseline_pc != first.baseline_pc
            || (next_ctx, next_cursor) != (ctx, cursor)
            || width + bits > 64
        {
            break;
        }
        width += bits;
        end += 1;
    }
    if end == start + 1 {
        return None;
    }

    let scratch = Tier2Clobber::SCRATCH;
    ra.clobber(scratch);
    let ctx_op = ra.use_value(ctx, start, scratch);
    let cursor_op = ra.use_value(cursor, start, scratch);
    ba.emit_tier2_parallel_moves(&ra.take_moves());
    ba.emit_tier2_bs_integer_read(
        ctx_op,
        Tier2Loc::of_operand(cursor_op).expect("cursor"),
        width,
    );
    if width != 0 {
        ra.mark_dirty(cursor);
    }
    for (i, inst) in blk.insts.iter().enumerate().take(end).skip(start) {
        ra.end_inst(i);
        let dst = ra.define(inst.dst.expect("integer segment defines"), i);
        let (_, _, bits, flags) = integer_segment(inst).expect("integer extraction");
        ba.emit_tier2_bs_integer_extract(dst, bits, flags, i + 1 == end);
    }
    Some(end)
}

/// The edge state a binary guard op ending its block needs to branch to its fail block.
pub(super) struct FailEdge<'a> {
    pub(super) cache: &'a mut HashMap<BlockId, Label>,
    pub(super) trampolines: &'a mut Vec<EdgeTrampoline>,
    pub(super) block_labels: &'a [Label],
}

/// Where instruction `i` of block `b` sits.
pub(super) struct Site<'a> {
    pub(super) b: usize,
    pub(super) blk: &'a Block,
    pub(super) i: usize,
}

/// Emits the binary-matching or cursor op at `site`, ending the instruction in the allocator
/// (`end_inst`) and defining its value.
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_bs_op(
    ba: &mut BeamModuleAssembler,
    ra: &mut RegAlloc<'_>,
    plan: &HomePlan,
    exits: &mut ExitStubs,
    edge: FailEdge<'_>,
    site: Site<'_>,
    pending: &mut i32,
    facts: &BlockFacts,
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
    emit_stats: &mut Tier2EmitStats,
) {
    let Site { b, blk, i } = site;
    let inst = &blk.insts[i];
    let op = &inst.op;
    let clobber = bs_clobber(op);
    ra.clobber(clobber);
    let cursor = op.bs_cursor();
    let cursor_op = cursor.map(|q| ra.use_value(q, i, clobber));
    let use_v = |ra: &mut RegAlloc<'_>, v: ValueId| ra.use_value(v, i, clobber);

    // Operands first (their moves change the register state the fail edge leaves from).
    let (ctx_op, extra_op) = match *op {
        IrOp::BsStartMatch { src, .. } => (use_v(ra, src), None),
        IrOp::BsCursorLoad { ctx } => (use_v(ra, ctx), None),
        IrOp::BsCursorCommit { ctx, cursor } => (use_v(ra, ctx), Some(use_v(ra, cursor))),
        IrOp::BsSetPosition { ctx, pos, .. } => (use_v(ra, ctx), Some(use_v(ra, pos))),
        IrOp::BsEnsureAtLeast { ctx, .. }
        | IrOp::BsEnsureExactly { ctx, .. }
        | IrOp::BsGetInteger { ctx, .. }
        | IrOp::BsGetBinary { ctx, .. }
        | IrOp::BsSkip { ctx, .. }
        | IrOp::BsMatchEq { ctx, .. }
        | IrOp::BsGetPosition { ctx, .. } => (use_v(ra, ctx), None),
        _ => unreachable!("not a lowered binary op: {op:?}"),
    };
    ba.emit_tier2_parallel_moves(&ra.take_moves());

    // The fail label: the region's fail edge, else the exit of a fallible op.
    let guard_fail = match blk.term {
        Terminator::GuardFailBranch { fail_bb, .. }
            if i + 1 == blk.insts.len() && is_bs_guard_block(blk) =>
        {
            Some(fail_bb)
        }
        _ => None,
    };
    let fail = match guard_fail {
        Some(fail_bb) => Some(edge_label(
            ba,
            ra,
            plan,
            edge.cache,
            edge.trampolines,
            edge.block_labels,
            blk.id,
            fail_bb,
        )),
        None => op.reexec_ref().map(|r| exits.label(ba, ra, r)),
    };
    let cursor_loc = cursor_op.map(|c| Tier2Loc::of_operand(c).expect("a cursor has a location"));
    let must_fail = || fail.expect("a fallible binary op has a fail label");
    let checked = |c: bool| if c { Some(must_fail()) } else { None };

    match *op {
        IrOp::BsStartMatch { src, .. } => {
            let new_ctx = plan.inst_exit[b][i].expect("bs_start_match3 exit");
            let new_ctx = exits.label(ba, ra, new_ctx);
            let src_fact = to_tier2_fact(facts.get(src, base_ty));
            ra.end_inst(i);
            let dst = ra.define(inst.dst.expect("bs_start_match3 defines"), i);
            ba.emit_tier2_bs_start_match(dst, ctx_op, src_fact, fail, new_ctx, emit_stats);
            return;
        }
        IrOp::BsCursorLoad { .. } => {
            ra.end_inst(i);
            let dst = ra.define(inst.dst.expect("cursor load defines"), i);
            ba.emit_tier2_bs_cursor_load(dst, ctx_op);
            return;
        }
        IrOp::BsCursorCommit { .. } => {
            ba.emit_tier2_bs_cursor_commit(ctx_op, extra_op.expect("cursor operand"));
        }
        IrOp::BsGetPosition { .. } => {
            let cursor_op = cursor_op.expect("cursor");
            ra.end_inst(i);
            let dst = ra.define(inst.dst.expect("bs_get_position defines"), i);
            ba.emit_tier2_bs_get_position(dst, cursor_op);
            return;
        }
        IrOp::BsSetPosition { .. } => {
            ba.emit_tier2_bs_set_position(cursor_loc.expect("cursor"), extra_op.expect("position"));
        }
        IrOp::BsEnsureAtLeast { bits, unit, .. } => {
            ba.emit_tier2_bs_ensure_at_least(
                ctx_op,
                cursor_op.expect("cursor"),
                bits,
                u64::from(unit),
                must_fail(),
            );
        }
        IrOp::BsEnsureExactly { bits, .. } => {
            ba.emit_tier2_bs_ensure_exactly(ctx_op, cursor_op.expect("cursor"), bits, must_fail());
        }
        IrOp::BsSkip {
            size: BsSize::ConstBits(bits),
            checked: c,
            ..
        } => {
            ba.emit_tier2_bs_skip(ctx_op, cursor_loc.expect("cursor"), bits, checked(c));
        }
        IrOp::BsMatchEq { bits, value, .. } => {
            ba.emit_tier2_bs_match_eq(
                ctx_op,
                cursor_loc.expect("cursor"),
                bits,
                value,
                must_fail(),
            );
        }
        IrOp::BsGetInteger {
            size: BsSize::ConstBits(bits),
            flags,
            checked: c,
            ..
        } => {
            let check = checked(c);
            ra.end_inst(i);
            let dst = ra.define(inst.dst.expect("integer segment defines"), i);
            ba.emit_tier2_bs_get_integer(
                dst,
                ctx_op,
                cursor_loc.expect("cursor"),
                bits,
                u64::from(flags),
                check,
            );
            finish_cursor(ra, op, cursor);
            return;
        }
        IrOp::BsGetBinary {
            size: BsSize::ConstBits(bits),
            checked: c,
            ..
        } => {
            let check = checked(c);
            ra.end_inst(i);
            let dst = ra.define(inst.dst.expect("binary segment defines"), i);
            let cursor_loc = cursor_loc.expect("cursor");
            if bits <= 64 {
                ba.emit_tier2_bs_get_small_bitstring(
                    dst, ctx_op, cursor_loc, bits, *pending, check,
                );
                *pending += heap_bytes(op);
            } else {
                ba.emit_tier2_bs_get_sub_bitstring(dst, ctx_op, cursor_loc, bits, *pending, check);
                *pending += heap_bytes(op);
            }
            finish_cursor(ra, op, cursor);
            return;
        }
        _ => unreachable!("not a lowered binary op: {op:?}"),
    }
    finish_cursor(ra, op, cursor);
    ra.end_inst(i);
}

/// Marks the cursor an op advanced in place as differing from its home.
fn finish_cursor(ra: &mut RegAlloc<'_>, op: &IrOp, cursor: Option<ValueId>) {
    if moves_cursor(op)
        && let Some(q) = cursor
    {
        ra.mark_dirty(q);
    }
}
