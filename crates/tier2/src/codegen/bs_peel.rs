//! Beyond erts: the first `bs_start_match` of a binary-matching loop moves onto the loop's entry
//! edges.
//!
//! A self loop over a binary (`f(<<C, R/binary>>, ..) -> f(R, ..)`) starts its head with
//! `i_bs_start_match3` of the loop register: the entry binary on the first iteration, the
//! match context the back edge passes on every later one. `emit_i_bs_start_match3` on a match
//! context only reuses it, so the region starts the match once on each entry edge and the loop
//! runs on the context alone: its head phi becomes a context phi, and the context's cursor a
//! value of the loop that never goes through memory ([`super::bs_cursor`]). The baseline is
//! unchanged: an exit at the loop head re-executes its `bs_start_match3` with the context, as
//! the baseline loop does from its second iteration on.
// Anchors: erts/emulator/beam/jit/x86/instr_bs.cpp (emit_i_bs_start_match3: a match context is
// reused), OTP-29.1.1.

use arinsal_opt_ir::{
    Block, BlockId, FunctionIr, IrInst, IrOp, ReexecId, Terminator, ValueId, ValueKind,
};
use smallvec::SmallVec;
use std::collections::HashMap;

/// The re-execution point dominating the end of block `b`.
fn reexec_at_end(ir: &FunctionIr, idom: &[usize], mut b: usize) -> Option<ReexecId> {
    loop {
        let found = ir.blocks[b].insts.iter().rev().find_map(|i| match i.op {
            IrOp::Reexec(r) => Some(r),
            _ => None,
        });
        if found.is_some() {
            return found;
        }
        if b == ir.entry.index() || idom[b] == b {
            return None;
        }
        b = idom[b];
    }
}

/// Moves the guard `bs_start_match` ending loop head `h` (its source the head's phi `k`) onto
/// the loop's one entry edge, in `out`; returns whether it did.
///
/// On a back edge the source is the context the start made in the previous iteration, which
/// `emit_i_bs_start_match3` reuses without taking its fail edge, so only the entry edge can
/// fail. The entry edge gets a block `E` with the start and its fail edge, which goes to a
/// block `F` and on to the head's fail block; its success edge goes through a block of its own
/// to the head. `F` runs the head's reduction check, which the
/// fail path passed through in the head: every path charges what it charged before, and an
/// exit from `F` re-executes the head's baseline instruction at a copy of the head's point
/// holding the entry values (the start is pure, so the check may follow it). The fail block
/// is then reached from the entry edge only: it, and each block it leads to (all dominated by
/// it, else nothing is peeled), reads the entry values in place of the head's phis.
// Anchors: erts/emulator/beam/jit/x86/instr_bs.cpp (emit_i_bs_start_match3: a match context is
// reused, the fail label taken only for a non-bitstring), OTP-29.1.1.
fn peel_guard_start(
    ir: &FunctionIr,
    idom: &[usize],
    preds: &[Vec<usize>],
    h: usize,
    k: usize,
    out: &mut FunctionIr,
) -> bool {
    let head = &ir.blocks[h];
    let Terminator::GuardFailBranch { ok_bb, fail_bb } = head.term else {
        return false;
    };
    let start = head.insts.last().expect("the head ends with its start");
    let (
        Some(ctx),
        IrOp::BsStartMatch {
            live, heap_need, ..
        },
    ) = (start.dst, &start.op)
    else {
        return false;
    };
    let back = |p: usize| FunctionIr::dominates(idom, h, p);
    let phi = &head.phis[k];
    // Every back edge passes the context; one entry edge, its predecessor's only exit.
    let entries: Vec<(BlockId, ValueId)> = phi
        .inputs
        .iter()
        .copied()
        .filter(|&(p, _)| !back(p.index()))
        .collect();
    let [(entry, entry_src)] = entries[..] else {
        return false;
    };
    let entry_reexec = reexec_at_end(ir, idom, entry.index());
    if !phi
        .inputs
        .iter()
        .all(|&(p, v)| !back(p.index()) || v == ctx)
        || !matches!(ir.blocks[entry.index()].term, Terminator::Jump(_))
        || entry_reexec.is_none()
    {
        return false;
    }
    // The head holds only its point and reduction check before the start.
    let lead = &head.insts[..head.insts.len() - 1];
    let [point, check] = lead else { return false };
    let (IrOp::Reexec(head_reexec), IrOp::CheckYield { cost, .. }) = (&point.op, &check.op) else {
        return false;
    };
    // The fail block is entered from the head alone, and leads only to blocks it dominates.
    let f = fail_bb.index();
    if f == ok_bb.index() || preds[f] != [h] {
        return false;
    }
    let mut closed: Vec<usize> = vec![f];
    let mut seen = vec![false; ir.blocks.len()];
    seen[f] = true;
    let mut work = vec![f];
    while let Some(b) = work.pop() {
        let mut ok = true;
        ir.blocks[b].term.for_each_succ(|s| {
            let s = s.index();
            ok &= FunctionIr::dominates(idom, f, s);
            if !seen[s] {
                seen[s] = true;
                closed.push(s);
                work.push(s);
            }
        });
        if !ok {
            return false;
        }
    }

    // The entry values of the head's phis.
    let entry_of: HashMap<ValueId, ValueId> = head
        .phis
        .iter()
        .filter_map(|p| {
            p.inputs
                .iter()
                .find(|&&(b, _)| b == entry)
                .map(|&(_, v)| (p.dst, v))
        })
        .collect();
    let rename = |v: &mut ValueId| {
        if let Some(&w) = entry_of.get(v) {
            *v = w;
        }
    };

    let nb = u32::try_from(ir.blocks.len()).expect("block count");
    let (e, fb, ok) = (BlockId(nb), BlockId(nb + 1), BlockId(nb + 2));
    let peeled = ValueId(u32::try_from(out.values.len()).expect("value count"));
    out.values.push(ir.values[ctx.index()]);
    let mut point_f = ir.reexec(*head_reexec).clone();
    point_f.id = ReexecId(u32::try_from(out.reexecs.len()).expect("reexec count"));
    point_f.block = fb;
    point_f.regs.iter_mut().for_each(|(_, v)| rename(v));
    let point_id = point_f.id;
    out.reexecs.push(point_f);
    out.blocks.push(Block {
        id: e,
        beam_label: None,
        is_loop_header: false,
        facts: SmallVec::new(),
        phis: Vec::new(),
        insts: vec![IrInst {
            dst: Some(peeled),
            op: IrOp::BsStartMatch {
                src: entry_src,
                live: *live,
                heap_need: *heap_need,
                reexec: entry_reexec,
            },
            baseline_pc: start.baseline_pc,
        }],
        term: Terminator::GuardFailBranch {
            ok_bb: ok,
            fail_bb: fb,
        },
        removed_checks: 0,
    });
    out.blocks.push(Block {
        id: fb,
        beam_label: None,
        is_loop_header: false,
        facts: SmallVec::new(),
        phis: Vec::new(),
        insts: vec![
            IrInst {
                dst: None,
                op: IrOp::Reexec(point_id),
                baseline_pc: point.baseline_pc,
            },
            IrInst {
                dst: None,
                op: IrOp::CheckYield {
                    cost: *cost,
                    reexec: point_id,
                },
                baseline_pc: check.baseline_pc,
            },
        ],
        term: Terminator::Jump(fail_bb),
        removed_checks: 0,
    });
    // The success edge has a block of its own, where the new context's cursor is loaded
    // (`bs_cursor`): the head has the back edges too.
    out.blocks.push(Block {
        id: ok,
        beam_label: None,
        is_loop_header: false,
        facts: SmallVec::new(),
        phis: Vec::new(),
        insts: Vec::new(),
        term: Terminator::Jump(BlockId(h as u32)),
        removed_checks: 0,
    });
    if let Terminator::Jump(t) = &mut out.blocks[entry.index()].term {
        *t = e;
    }
    let head_out = &mut out.blocks[h];
    for p in &mut head_out.phis {
        for (b, v) in &mut p.inputs {
            if *b == entry {
                *b = ok;
                if p.dst == phi.dst {
                    *v = peeled;
                }
            }
        }
    }
    head_out.insts.pop();
    head_out.term = Terminator::Jump(ok_bb);
    // Each iteration no longer runs the start's context test (install rule).
    head_out.removed_checks += 1;
    for p in &mut out.blocks[f].phis {
        for (b, v) in &mut p.inputs {
            if b.index() == h {
                *b = fb;
                rename(v);
            }
        }
    }
    let mut points: Vec<ReexecId> = Vec::new();
    for &b in &closed {
        let blk = &mut out.blocks[b];
        for p in &mut blk.phis {
            for (_, v) in &mut p.inputs {
                rename(v);
            }
        }
        // The head's point holds the head's phis: the fail path exits to its copy instead.
        let retarget = |r: Option<&mut ReexecId>| {
            if let Some(r) = r.filter(|r| **r == *head_reexec) {
                *r = point_id;
            }
        };
        for inst in &mut blk.insts {
            inst.op.for_each_use_mut(|v| rename(v));
            retarget(inst.op.reexec_mut());
            if let IrOp::Reexec(r) = inst.op {
                points.push(r);
            }
        }
        blk.term.for_each_use_mut(|v| rename(v));
        retarget(blk.term.reexec_mut());
        for (v, _) in &mut blk.facts {
            rename(v);
        }
        blk.facts.sort_by_key(|&(v, _)| v);
        blk.facts.dedup_by_key(|&mut (v, _)| v);
    }
    for r in points {
        let point = &mut out.reexecs[r.0 as usize];
        point.regs.iter_mut().for_each(|(_, v)| rename(v));
    }
    true
}

/// Returns `ir` with the `bs_start_match` of every loop head whose back edges all pass its
/// context moved onto the head's entry edges (see the module documentation).
pub(crate) fn peel_loop_start_match(ir: &FunctionIr) -> FunctionIr {
    let nb = ir.blocks.len();
    let idom = ir.dominators();
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); nb];
    for (b, blk) in ir.blocks.iter().enumerate() {
        blk.term.for_each_succ(|s| preds[s.index()].push(b));
    }
    let mut out = ir.clone();
    let mut subst: HashMap<ValueId, ValueId> = HashMap::new();
    // The head phis that became context phis.
    let mut heads: Vec<ValueId> = Vec::new();
    for h in 0..nb {
        let head = &ir.blocks[h];
        if !head.is_loop_header {
            continue;
        }
        // The head's first op that is not a re-execution point or a reduction check.
        let Some((i, inst)) = head
            .insts
            .iter()
            .enumerate()
            .find(|(_, i)| !matches!(i.op, IrOp::Reexec(_) | IrOp::CheckYield { .. }))
        else {
            continue;
        };
        let IrOp::BsStartMatch {
            src,
            live,
            heap_need,
            ..
        } = inst.op
        else {
            continue;
        };
        let Some(ctx) = inst.dst else { continue };
        let Some(k) = head.phis.iter().position(|p| p.dst == src) else {
            continue;
        };
        // A start that ends its block with a fail edge (`bs_start_match3` of a value that may
        // be no bitstring): only the loop's entry may take that edge.
        if i + 1 == head.insts.len() && matches!(head.term, Terminator::GuardFailBranch { .. }) {
            if peel_guard_start(ir, &idom, &preds, h, k, &mut out) {
                out.values[src.index()] = ir.values[ctx.index()];
                subst.insert(ctx, src);
                heads.push(src);
            }
            continue;
        }
        let phi = &head.phis[k];
        let back = |p: usize| FunctionIr::dominates(&idom, h, p);
        // Every back edge passes the context; every entry edge is its predecessor's only exit.
        let peelable = phi.inputs.iter().all(|&(p, v)| {
            if back(p.index()) {
                v == ctx
            } else {
                matches!(ir.blocks[p.index()].term, Terminator::Jump(_))
                    && reexec_at_end(ir, &idom, p.index()).is_some()
            }
        }) && phi.inputs.iter().any(|&(p, _)| !back(p.index()));
        if !peelable {
            continue;
        }
        let info = ir.values[ctx.index()];
        let mut inputs = phi.inputs.clone();
        for (p, v) in &mut inputs {
            if back(p.index()) {
                *v = src;
                continue;
            }
            let peeled = ValueId(u32::try_from(out.values.len()).expect("value count"));
            out.values.push(info);
            let reexec = reexec_at_end(ir, &idom, p.index());
            out.blocks[p.index()].insts.push(IrInst {
                dst: Some(peeled),
                op: IrOp::BsStartMatch {
                    src: *v,
                    live,
                    heap_need,
                    reexec,
                },
                baseline_pc: inst.baseline_pc,
            });
            *v = peeled;
        }
        out.blocks[h].phis[k].inputs = inputs;
        out.blocks[h].insts.remove(i);
        // Each iteration no longer runs the start's context test (install rule).
        out.blocks[h].removed_checks += 1;
        out.values[src.index()] = info;
        debug_assert_eq!(info.kind, ValueKind::MatchCtx);
        subst.insert(ctx, src);
        heads.push(src);
    }
    if subst.is_empty() {
        return out;
    }
    // A peeled guard start added its blocks after the others.
    if out.blocks.len() != nb {
        out.renumber_rpo();
    }
    // A head phi whose entry edges pass one context is that context.
    for blk in &mut out.blocks {
        blk.phis.retain(|phi| {
            if !heads.contains(&phi.dst) {
                return true;
            }
            let mut outside = phi
                .inputs
                .iter()
                .map(|&(_, v)| v)
                .filter(|&v| v != phi.dst && subst.get(&v) != Some(&phi.dst));
            let Some(first) = outside.next() else {
                return true;
            };
            if outside.all(|v| v == first) {
                subst.insert(phi.dst, first);
                return false;
            }
            true
        });
    }
    let resolve = |mut v: ValueId| {
        while let Some(&w) = subst.get(&v) {
            v = w;
        }
        v
    };
    for blk in &mut out.blocks {
        for phi in &mut blk.phis {
            for (_, v) in &mut phi.inputs {
                *v = resolve(*v);
            }
        }
        for inst in &mut blk.insts {
            inst.op.for_each_use_mut(|v| *v = resolve(*v));
        }
        blk.term.for_each_use_mut(|v| *v = resolve(*v));
        for (v, _) in &mut blk.facts {
            *v = resolve(*v);
        }
        blk.facts.sort_by_key(|&(v, _)| v);
        blk.facts.dedup_by_key(|&mut (v, _)| v);
    }
    for r in &mut out.reexecs {
        for (_, v) in &mut r.regs {
            *v = resolve(*v);
        }
    }
    out
}
