//! Beyond erts: a `bs_get_position` result is computed where it is read, not where the baseline
//! reads the position.
//!
//! erlc reads a match context's position (`bs_get_position`) at the start of a clause so that
//! the clause's fail label can restore it (`bs_set_position`) for the next clause.
//! `emit_i_bs_get_position` tags `ErlSubBits.start` into an X register on every pass, though
//! only the fail paths read it. In a region the position is the context's cursor
//! ([`super::bs_cursor`]); where the cursor has not moved since the read, the position term and
//! the cursor are the same value:
//! - a `bs_set_position` back to that term sets the cursor to its own value and is dropped;
//! - a heap test whose collection roots hold the term reads it anew from the cursor, right
//!   before the test;
//! - the read itself is dropped once nothing else reads its term.
//!
//! A read whose term an exit, a phi, a terminator or any other op uses stays where it is. So
//! does every use on a path where the cursor may have moved: a moving binary-matching op (on
//! its success edge only: `emit_i_bs_match_test_heap` jumps to its fail label before it
//! advances the position), a `bs_set_position` to another term, or any other op reading a
//! context. The baseline is unchanged, and every re-execution point sees the registers erts
//! has there: no point holds a dropped term.
// Anchors: erts/emulator/beam/jit/x86/instr_bs.cpp (emit_i_bs_get_position,
// emit_bs_set_position, emit_i_bs_match_test_heap), erts/emulator/beam/erl_bits.h
// (ErlSubBits.start), OTP-29.1.1.

use super::bs_cursor::{is_bs_guard_block, moves_cursor};
use arinsal_opt_ir::{FunctionIr, IrInst, IrOp, Terminator, ValueId, ValueKind};
use std::collections::HashMap;

/// Whether `op` keeps the position of every match context: it reads none, or reads one only
/// to test its size, to read its position, or as a collection root.
fn keeps_positions(ir: &FunctionIr, op: &IrOp) -> bool {
    match op {
        IrOp::BsEnsureAtLeast { .. }
        | IrOp::BsEnsureExactly { .. }
        | IrOp::BsGetPosition { .. }
        | IrOp::TestHeap { .. }
        | IrOp::Reexec(_)
        | IrOp::CheckYield { .. } => true,
        _ if moves_cursor(op) => false,
        _ => {
            let mut reads_ctx = false;
            op.for_each_use(|v| reads_ctx |= ir.values[v.index()].kind == ValueKind::MatchCtx);
            !reads_ctx
        }
    }
}

/// The read `pos` of `ctx`'s position at instruction `at` of block `def`.
struct Read {
    pos: ValueId,
    ctx: ValueId,
    def: usize,
    at: usize,
}

impl Read {
    /// Whether `op` leaves `ctx` at the position `pos` holds.
    fn keeps(&self, ir: &FunctionIr, op: &IrOp) -> bool {
        match *op {
            IrOp::BsSetPosition { ctx, pos, .. } => ctx == self.ctx && pos == self.pos,
            ref op => keeps_positions(ir, op),
        }
    }

    /// Per block, whether `ctx` is at `pos` on entry, on every path from the read: a forward
    /// "all paths" problem from the read, solved optimistically to its greatest fixpoint.
    fn unmoved_on_entry(&self, ir: &FunctionIr, idom: &[usize]) -> Vec<bool> {
        let nb = ir.blocks.len();
        let dominated: Vec<bool> = (0..nb)
            .map(|b| FunctionIr::dominates(idom, self.def, b))
            .collect();
        let mut entry = dominated.clone();
        let mut changed = true;
        while changed {
            changed = false;
            for b in 0..nb {
                if !dominated[b] {
                    continue;
                }
                let (out, fail) = self.run(ir, b, entry[b]);
                let blk = &ir.blocks[b];
                let fail_bb = match blk.term {
                    Terminator::GuardFailBranch { fail_bb, .. } => Some(fail_bb),
                    _ => None,
                };
                blk.term.for_each_succ(|s| {
                    let s = s.index();
                    let state = match fail_bb {
                        Some(f) if f.index() == s && is_ok_target(blk, s) => fail && out,
                        Some(f) if f.index() == s => fail,
                        _ => out,
                    };
                    if s != self.def && entry[s] && !state {
                        entry[s] = false;
                        changed = true;
                    }
                });
            }
        }
        entry
    }

    /// Runs block `b` from `on_entry`; returns whether `ctx` is at `pos` at its end, and on its
    /// fail edge (before the op ending a binary guard block, which fails before it moves).
    fn run(&self, ir: &FunctionIr, b: usize, on_entry: bool) -> (bool, bool) {
        let blk = &ir.blocks[b];
        let mut state = on_entry;
        let mut fail = on_entry;
        let n = blk.insts.len();
        for (i, inst) in blk.insts.iter().enumerate() {
            if b == self.def && i == self.at {
                state = true;
                fail = true;
                continue;
            }
            if i + 1 == n && is_bs_guard_block(blk) {
                fail = state;
            }
            state &= self.keeps(ir, &inst.op);
        }
        if !is_bs_guard_block(blk) {
            fail = state;
        }
        (state, fail)
    }
}

/// Whether `s` is also the success edge of `blk` (both edges of a guard branch to one block).
fn is_ok_target(blk: &arinsal_opt_ir::Block, s: usize) -> bool {
    matches!(blk.term, Terminator::GuardFailBranch { ok_bb, .. } if ok_bb.index() == s)
}

/// Returns `ir` with its position reads computed where they are read (see the module
/// documentation), and the number of position instructions dropped.
pub(crate) fn sink_positions(ir: &FunctionIr) -> (FunctionIr, usize) {
    let positions: Vec<ValueId> = ir
        .blocks
        .iter()
        .flat_map(|blk| blk.insts.iter())
        .filter(|inst| matches!(inst.op, IrOp::BsGetPosition { .. }))
        .filter_map(|inst| inst.dst)
        .collect();
    if positions.is_empty() {
        return (ir.clone(), 0);
    }
    // Instruction edits keep the blocks and edges, so the dominator tree holds throughout.
    let idom = ir.dominators();
    let mut cur = ir.clone();
    let mut dropped = 0;
    for pos in positions {
        if let Some(read) = find_read(&cur, pos) {
            let (next, n) = sink_read(&cur, &idom, &read);
            cur = next;
            dropped += n;
        }
    }
    (cur, dropped)
}

/// The read defining `pos` in `ir`, if it is still there.
fn find_read(ir: &FunctionIr, pos: ValueId) -> Option<Read> {
    ir.blocks.iter().enumerate().find_map(|(b, blk)| {
        blk.insts
            .iter()
            .enumerate()
            .find_map(|(i, inst)| match inst.op {
                IrOp::BsGetPosition { ctx, .. } if inst.dst == Some(pos) => Some(Read {
                    pos,
                    ctx,
                    def: b,
                    at: i,
                }),
                _ => None,
            })
    })
}

/// What happens to one instruction of the read's IR.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Edit {
    /// The read itself, or a `bs_set_position` back to its term: dropped.
    Drop,
    /// A heap test whose roots hold the term: reads it anew right before.
    Reread,
}

/// Returns `ir` with `read` sunk (see the module documentation), and the number of
/// instructions dropped.
fn sink_read(ir: &FunctionIr, idom: &[usize], read: &Read) -> (FunctionIr, usize) {
    let unmoved = read.unmoved_on_entry(ir, idom);
    let mut edits: HashMap<(usize, usize), Edit> = HashMap::new();
    let mut pinned = false;
    for (b, blk) in ir.blocks.iter().enumerate() {
        for phi in &blk.phis {
            pinned |= phi.inputs.iter().any(|&(_, v)| v == read.pos);
        }
        blk.term.for_each_use(|v| pinned |= v == read.pos);
        let mut state = unmoved[b];
        for (i, inst) in blk.insts.iter().enumerate() {
            if b == read.def && i == read.at {
                state = true;
                continue;
            }
            let mut used = false;
            inst.op.for_each_use(|v| used |= v == read.pos);
            if let IrOp::Reexec(r) = inst.op {
                pinned |= ir.reexec(r).regs.iter().any(|&(_, v)| v == read.pos);
            }
            if used {
                match inst.op {
                    IrOp::BsSetPosition { ctx, .. } if state && ctx == read.ctx => {
                        edits.insert((b, i), Edit::Drop);
                    }
                    IrOp::TestHeap { .. } if state => {
                        edits.insert((b, i), Edit::Reread);
                    }
                    _ => pinned = true,
                }
            }
            state &= read.keeps(ir, &inst.op);
        }
    }
    if pinned {
        // The term is still read: only the `bs_set_position`s back to it go.
        edits.retain(|_, e| *e == Edit::Drop);
    } else {
        edits.insert((read.def, read.at), Edit::Drop);
    }
    if edits.is_empty() {
        return (ir.clone(), 0);
    }
    let dropped = edits.values().filter(|&&e| e == Edit::Drop).count();
    let info = ir.values[read.pos.index()];
    let def_pc = ir.blocks[read.def].insts[read.at].baseline_pc;
    let mut out = ir.clone();
    for (b, blk) in out.blocks.iter_mut().enumerate() {
        let mut insts = Vec::with_capacity(blk.insts.len() + 1);
        for (i, mut inst) in std::mem::take(&mut blk.insts).into_iter().enumerate() {
            match edits.get(&(b, i)) {
                // Each dropped instruction is a baseline position read or store the path no longer
                // runs (install rule).
                Some(Edit::Drop) => blk.removed_checks += 1,
                Some(Edit::Reread) => {
                    let fresh = ValueId(u32::try_from(out.values.len()).expect("value count"));
                    out.values.push(info);
                    if let IrOp::TestHeap { regs, .. } = &mut inst.op {
                        regs.iter_mut()
                            .filter(|(_, v)| *v == read.pos)
                            .for_each(|(_, v)| *v = fresh);
                    }
                    insts.push(IrInst {
                        dst: Some(fresh),
                        op: IrOp::BsGetPosition {
                            ctx: read.ctx,
                            cursor: None,
                        },
                        baseline_pc: def_pc,
                    });
                    insts.push(inst);
                }
                None => insts.push(inst),
            }
        }
        blk.insts = insts;
    }
    if !pinned {
        for blk in &mut out.blocks {
            blk.facts.retain(|&mut (v, _)| v != read.pos);
        }
    }
    (out, dropped)
}
