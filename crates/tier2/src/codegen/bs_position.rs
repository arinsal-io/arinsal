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
use smallvec::SmallVec;
use std::collections::{BTreeMap, HashMap, HashSet};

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
    /// The read defining `pos` in block `def`.
    fn of(ir: &FunctionIr, pos: ValueId, def: usize) -> Self {
        let insts = &ir.blocks[def].insts;
        let at = insts
            .iter()
            .position(|inst| inst.dst == Some(pos))
            .expect("a read is dropped by its own sinking alone");
        let IrOp::BsGetPosition { ctx, .. } = insts[at].op else {
            unreachable!("a position is defined by its read");
        };
        Self { pos, ctx, def, at }
    }

    /// Whether `op` leaves `ctx` at the position `pos` holds.
    fn keeps(&self, ir: &FunctionIr, op: &IrOp) -> bool {
        match *op {
            IrOp::BsSetPosition { ctx, pos, .. } => ctx == self.ctx && pos == self.pos,
            ref op => keeps_positions(ir, op),
        }
    }

    /// Whether `ctx` is at `pos` on entry to `block`, on every path from the read. `unmoved` holds
    /// the blocks known to be entered so.
    ///
    /// Walks back from the block to the read, which dominates it, and stops at the first edge
    /// behind which the position has moved: the work is that of the paths between a read and its
    /// uses, not of the function.
    fn is_unmoved_on_entry(
        &self,
        ir: &FunctionIr,
        preds: &[SmallVec<[usize; 2]>],
        block: usize,
        unmoved: &mut HashSet<usize>,
    ) -> bool {
        if block == self.def || unmoved.contains(&block) {
            return true;
        }
        let mut seen = HashSet::from([block]);
        let mut work = vec![block];
        while let Some(s) = work.pop() {
            for &p in &preds[s] {
                let (out, fail) = self.run(ir, p, true);
                let blk = &ir.blocks[p];
                let state = match blk.term {
                    Terminator::GuardFailBranch { ok_bb, fail_bb } if fail_bb.index() == s => {
                        // Both edges of the guard may lead to the block.
                        fail && (out || ok_bb != fail_bb)
                    }
                    _ => out,
                };
                if !state {
                    return false;
                }
                if p != self.def && !unmoved.contains(&p) && seen.insert(p) {
                    work.push(p);
                }
            }
        }
        unmoved.extend(seen);
        true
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

/// Returns `ir` with its position reads computed where they are read (see the module
/// documentation), and the number of position instructions dropped.
pub(crate) fn sink_positions(ir: &FunctionIr) -> (FunctionIr, usize) {
    let mut out = ir.clone();
    // The reads by block, and the blocks that read each term. The edits keep the blocks, the
    // edges and the blocks a term is read in.
    let mut reads: Vec<(ValueId, usize)> = Vec::new();
    for (b, blk) in ir.blocks.iter().enumerate() {
        let positions = blk.insts.iter().filter_map(|inst| match inst.op {
            IrOp::BsGetPosition { .. } => inst.dst,
            _ => None,
        });
        reads.extend(positions.map(|pos| (pos, b)));
    }
    if reads.is_empty() {
        return (out, 0);
    }
    let mut users: HashMap<ValueId, Vec<usize>> =
        reads.iter().map(|&(pos, _)| (pos, Vec::new())).collect();
    for b in 0..ir.blocks.len() {
        for_each_read_in(ir, b, |v| {
            if let Some(blocks) = users.get_mut(&v)
                && blocks.last() != Some(&b)
            {
                blocks.push(b);
            }
        });
    }
    let mut preds: Vec<SmallVec<[usize; 2]>> = vec![SmallVec::new(); ir.blocks.len()];
    for (b, blk) in ir.blocks.iter().enumerate() {
        blk.term.for_each_succ(|s| preds[s.index()].push(b));
    }
    let mut sunk: HashSet<ValueId> = HashSet::new();
    let mut dropped = 0;
    for (pos, def) in reads {
        let read = Read::of(&out, pos, def);
        let (n, gone) = sink_read(&mut out, &preds, &read, &users[&pos]);
        dropped += n;
        if gone {
            sunk.insert(pos);
        }
    }
    for blk in &mut out.blocks {
        blk.facts.retain(|(v, _)| !sunk.contains(v));
    }
    (out, dropped)
}

/// Visits the values block `b` reads: phi inputs, operands, the registers of its
/// re-execution points and the terminator's operands.
fn for_each_read_in(ir: &FunctionIr, b: usize, mut f: impl FnMut(ValueId)) {
    let blk = &ir.blocks[b];
    for phi in &blk.phis {
        phi.inputs.iter().for_each(|&(_, v)| f(v));
    }
    for inst in &blk.insts {
        inst.op.for_each_use(&mut f);
        if let IrOp::Reexec(r) = inst.op {
            ir.reexec(r).regs.iter().for_each(|&(_, v)| f(v));
        }
    }
    blk.term.for_each_use(&mut f);
}

/// What happens to one instruction of the read's IR.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Edit {
    /// The read itself, or a `bs_set_position` back to its term: dropped.
    Drop,
    /// A heap test whose roots hold the term: reads it anew right before.
    Reread,
}

/// Sinks `read`, whose term the blocks `users` read (see the module documentation). Returns the
/// number of instructions dropped, and whether the read itself is one of them.
fn sink_read(
    ir: &mut FunctionIr,
    preds: &[SmallVec<[usize; 2]>],
    read: &Read,
    users: &[usize],
) -> (usize, bool) {
    let mut unmoved = HashSet::new();
    let mut edits: BTreeMap<(usize, usize), Edit> = BTreeMap::new();
    let mut pinned = false;
    for &b in users {
        let blk = &ir.blocks[b];
        for phi in &blk.phis {
            pinned |= phi.inputs.iter().any(|&(_, v)| v == read.pos);
        }
        blk.term.for_each_use(|v| pinned |= v == read.pos);
        let mut state = read.is_unmoved_on_entry(ir, preds, b, &mut unmoved);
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
    let dropped = edits.values().filter(|&&e| e == Edit::Drop).count();
    let info = ir.values[read.pos.index()];
    let def_pc = ir.blocks[read.def].insts[read.at].baseline_pc;
    let mut blocks: Vec<usize> = edits.keys().map(|&(b, _)| b).collect();
    blocks.dedup();
    for b in blocks {
        let blk = &mut ir.blocks[b];
        let mut insts = Vec::with_capacity(blk.insts.len() + 1);
        for (i, mut inst) in std::mem::take(&mut blk.insts).into_iter().enumerate() {
            match edits.get(&(b, i)) {
                // Each dropped instruction is a baseline position read or store the path no longer
                // runs (install rule).
                Some(Edit::Drop) => blk.removed_checks += 1,
                Some(Edit::Reread) => {
                    let fresh = ValueId(u32::try_from(ir.values.len()).expect("value count"));
                    ir.values.push(info);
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
    (dropped, !pinned)
}
