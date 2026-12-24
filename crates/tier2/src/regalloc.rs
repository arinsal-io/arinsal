//! Beyond erts: single-pass register allocation for tier-2 regions.
//!
//! One forward pass over the region's blocks in emission (layout) order keeps SSA values in the
//! general registers BeamAsm leaves free ([`TIER2_VALUE_REGS`]). The state is only "which
//! register holds which value, and whether the value's memory home is current": a value in no
//! register is in its BEAM X home (the interference-safe slot of [`HomePlan`]), which is its
//! spill slot. A definition takes a free register (the one a loop phi it feeds wants, else the
//! first free one) or, when none is free, stays in its home. A definition that would be stored
//! before any read stays in its home too: one whose first read in its block comes after a call
//! that writes every value register (the call would store it), or that the block's end (an exit,
//! a return, a tail call) only writes to the BEAM slot that is its home. A register is freed
//! after the last use of its value. An operation that writes value registers (a runtime or fragment call, the
//! count and division shapes of the arithmetic emitter) first moves or spills the values there.
//!
//! The baseline state stays exact at every boundary: an exit, wherever it leaves, rebuilds exactly
//! the BEAM X/Y registers of its re-execution point from the register snapshot of the exiting
//! instruction ([`RegAlloc::exit_state`], emitted by `beamasm/src/x86/tier2_exit.rs`); a return and
//! a tail call write their argument registers from the values' current locations. At a join (a
//! block with several covered predecessors or with phis, a loop head among them) the first emitted
//! edge fixes the register state and every later edge conforms to it with one parallel move.
//!
//! Values stay tagged in registers: BEAM's tagged-small arithmetic costs at most one instruction
//! per operation over untagged words, and a tagged value needs no work at any flush.
// Anchors: V8 src/maglev/maglev-regalloc.cc (StraightForwardRegisterAllocator: a single forward
// pass over the blocks, register state merged at control-flow joins, spills on demand around
// nodes that clobber registers, register hints from phis); Go
// src/cmd/compile/internal/ssa/regalloc.go:5-25 (linear scan over blocks in layout order,
// desired registers, a value spilled to one slot that stays valid, fixup moves on merge
// edges).

use crate::codegen::bs_cursor::CursorExit;
use crate::codegen::homes::{HomePlan, ValueLoc, reg_to_home};
use crate::liveness::is_live;
use arinsal_beamasm::tier2_core::{
    TIER2_VALUE_REGS, Tier2Clobber, Tier2Held, Tier2Home, Tier2Loc, Tier2Operand,
};
use arinsal_beamasm::tier2_exit::Tier2CursorCommit;
use arinsal_opt_ir::{BlockId, FunctionIr, ReexecId, Terminator, ValueId};
use smallvec::SmallVec;
use std::collections::HashMap;

/// Number of value registers.
const NREGS: usize = TIER2_VALUE_REGS.len();

/// A value held in a register. `dirty` means its memory home is not current.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Held {
    value: ValueId,
    dirty: bool,
}

/// Register contents at one program point. A value is in at most one register; a value in no
/// register is current in its home.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RegState {
    held: [Option<Held>; NREGS],
}

impl RegState {
    fn reg_of(&self, v: ValueId) -> Option<usize> {
        self.held
            .iter()
            .position(|h| h.is_some_and(|h| h.value == v))
    }

    fn free_reg(&self, avoid: Tier2Clobber) -> Option<usize> {
        (0..NREGS).find(|&k| self.held[k].is_none() && !avoid.clobbers(TIER2_VALUE_REGS[k]))
    }

    /// The register holding `v`, if any.
    #[cfg(test)]
    pub(crate) fn register_of(&self, v: ValueId) -> Option<arinsal_beamasm::tier2_core::Tier2Reg> {
        self.reg_of(v).map(|k| TIER2_VALUE_REGS[k])
    }

    /// Whether `v`'s home is current (`v` is in no register, or its register copy is clean).
    pub(crate) fn home_current(&self, v: ValueId) -> bool {
        self.reg_of(v)
            .is_none_or(|k| !self.held[k].expect("held").dirty)
    }
}

/// Allocation counters of one region.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RegAllocStats {
    /// Definitions given a register.
    pub defs_in_registers: usize,
    /// Definitions left in their memory home (no register free, or stored before any read).
    pub defs_in_memory: usize,
    /// Stores of a register value to its home (before a clobbering operation or on a join
    /// edge that wants it in memory).
    pub spill_stores: usize,
    /// Loads of a home into a register for a value used again later.
    pub reloads: usize,
}

/// Where a block reads a value.
#[derive(Clone, Copy, Debug, Default)]
struct BlockReads {
    /// [`RegAlloc::entered`] of the block.
    block: u32,
    /// The first and last operand use of the value: positions of instructions, the terminator's
    /// is `limit`. None when only exits read it.
    first: Option<u32>,
    last: Option<u32>,
    /// The first position after which the value is not live: the last one that reads it, exits
    /// included; past the terminator for a value live at the end of the block.
    live_to: u32,
}

/// The allocator, driven by the lowering in emission order: [`Self::begin_block`] at each
/// block and [`Self::mark_call`], then per instruction [`Self::clobber`] (if the operation writes value registers),
/// [`Self::use_value`] for its operands, [`Self::exit_state`] for its exit,
/// [`Self::end_inst`], [`Self::define`]; [`Self::edge_moves`] on every covered edge. The moves
/// it asks for are collected and drained by [`Self::take_moves`] before the operation is
/// emitted.
pub(crate) struct RegAlloc<'a> {
    ir: &'a FunctionIr,
    plan: &'a HomePlan,
    cur: RegState,
    /// Register state on entry to each block, fixed by its first emitted incoming edge.
    entry: Vec<Option<RegState>>,
    /// Where the current block reads each value it reads or passes on, by [`Self::entered`].
    // OTP 29.1.1 lib/compiler/src/beam_ssa_pre_codegen.erl (live_interval_blk_is, update_used).
    reads: Vec<BlockReads>,
    /// Counts the blocks entered: what `reads` holds of another block does not count.
    entered: u32,
    /// The values that may be live where the block is being emitted: those live on entry, and
    /// the results of its instructions before `defined`.
    maybe_live: Vec<ValueId>,
    defined: usize,
    /// Positions of the current block (terminator at `limit`) whose operation is predicted to
    /// write every value register (a runtime or fragment call), in ascending order.
    calls: Vec<usize>,
    /// The current block and its `limit`.
    block: usize,
    limit: usize,
    /// Phis each value feeds: `(block, phi index)`.
    phi_users: HashMap<ValueId, Vec<(usize, usize)>>,
    moves: Vec<(Tier2Loc, Tier2Operand)>,
    /// The registers the operation being lowered writes ([`Self::begin_inst`] and every
    /// [`Self::clobber`] since): its operands are not loaded there and its results not placed
    /// there.
    inst_clobber: Tier2Clobber,
    pub(crate) stats: RegAllocStats,
}

impl<'a> RegAlloc<'a> {
    pub(crate) fn new(ir: &'a FunctionIr, plan: &'a HomePlan) -> Self {
        let mut entry = vec![None; ir.blocks.len()];
        // Region entry: the parameters are in their X registers, nothing is in a register.
        entry[plan.entry] = Some(RegState::default());
        let mut phi_users: HashMap<ValueId, Vec<(usize, usize)>> = HashMap::new();
        for (b, blk) in ir.blocks.iter().enumerate() {
            if !plan.reachable[b] {
                continue;
            }
            for (i, phi) in blk.phis.iter().enumerate() {
                for &(_, v) in &phi.inputs {
                    let users = phi_users.entry(v).or_default();
                    // A phi may read a value on many edges.
                    if users.last() != Some(&(b, i)) {
                        users.push((b, i));
                    }
                }
            }
        }
        Self {
            ir,
            plan,
            cur: RegState::default(),
            entry,
            reads: vec![BlockReads::default(); ir.values.len()],
            entered: 0,
            maybe_live: Vec::new(),
            defined: 0,
            calls: Vec::new(),
            block: 0,
            limit: 0,
            phi_users,
            moves: Vec::new(),
            inst_clobber: Tier2Clobber::NONE,
            stats: RegAllocStats::default(),
        }
    }

    /// The function being allocated.
    pub(crate) fn ir(&self) -> &'a FunctionIr {
        self.ir
    }

    fn is_const(&self, v: ValueId) -> bool {
        matches!(self.plan.locs[v.index()], Some(ValueLoc::Const(_)))
    }

    fn home(&self, v: ValueId) -> Tier2Home {
        match self.plan.loc(v) {
            Ok(ValueLoc::Home(h)) => h,
            other => unreachable!("v{} has no memory home: {other:?}", v.0),
        }
    }

    /// What the current block reads of `v`.
    fn reads_of(&self, v: ValueId) -> BlockReads {
        let reads = self.reads[v.index()];
        if reads.block == self.entered {
            reads
        } else {
            BlockReads::default()
        }
    }

    /// Whether `v`, defined at or before position `i` of the current block, is read after it.
    fn live_after(&self, v: ValueId, i: usize) -> bool {
        self.reads_of(v).live_to as usize > i
    }

    /// The values live after position `i` of the current block, in ascending order. The
    /// positions asked for only grow.
    fn all_live_after(&mut self, i: usize) -> Vec<ValueId> {
        let insts = &self.ir.blocks[self.block].insts[self.defined..=i];
        self.maybe_live.extend(insts.iter().filter_map(|n| n.dst));
        self.defined = i + 1;
        let mut live = std::mem::take(&mut self.maybe_live);
        live.retain(|&v| self.live_after(v, i));
        live.sort_unstable();
        self.maybe_live.clone_from(&live);
        live
    }

    /// Enters block `b`: takes the state its first incoming edge fixed and notes where the block
    /// reads each value (the terminator is position `limit`, the index of the first uncovered
    /// instruction or the instruction count).
    ///
    /// Returns `false` when no edge into `b` was emitted: every path to it was folded away by
    /// the facts at emission (a decided branch, guard or switch), so `b` is dead code.
    pub(crate) fn begin_block(&mut self, b: usize) -> bool {
        let Some(entry) = self.entry[b].clone() else {
            return false;
        };
        self.cur = entry;
        let (ir, plan) = (self.ir, self.plan);
        let blk = &ir.blocks[b];
        let limit = plan.block_stop[b].unwrap_or(blk.insts.len());
        self.entered += 1;
        let entered = self.entered;
        let reads = &mut self.reads;
        let mut at = |v: ValueId, p: usize, operand: bool| {
            let p = u32::try_from(p).expect("block length");
            let of = &mut reads[v.index()];
            if of.block != entered {
                *of = BlockReads {
                    block: entered,
                    ..BlockReads::default()
                };
            }
            if operand {
                of.first.get_or_insert(p);
                of.last = Some(p);
            }
            of.live_to = p;
        };
        for (i, inst) in blk.insts[..limit].iter().enumerate() {
            plan.for_each_read(ir, b, i, |v| at(v, i, false));
            inst.op.for_each_use(|v| at(v, i, true));
        }
        plan.for_each_end_read(ir, b, |v| at(v, limit, false));
        if plan.block_stop[b].is_none()
            && matches!(
                blk.term,
                Terminator::Branch { .. } | Terminator::Switch { .. }
            )
        {
            blk.term.for_each_use(|v| at(v, limit, true));
        }
        plan.live_out[b]
            .iter()
            .for_each(|&v| at(v, limit + 1, false));
        self.maybe_live.clone_from(&plan.live_in[b]);
        self.defined = 0;
        self.block = b;
        self.limit = limit;
        self.calls.clear();
        true
    }

    /// Marks position `p` of the current block as an operation the lowering predicts to write
    /// every value register ([`Tier2Clobber::ALL`]). The prediction only places values:
    /// [`Self::clobber`] still frees the registers each operation really writes.
    pub(crate) fn mark_call(&mut self, p: usize) {
        debug_assert!(self.calls.last().is_none_or(|&last| last < p));
        self.calls.push(p);
    }

    /// Whether `v`, defined at position `i` of the current block, is stored to its home before
    /// anything reads it: a call comes first, or the block's end only writes it to its home.
    fn stored_before_read(&self, v: ValueId, i: usize) -> bool {
        let read = self.reads_of(v).first.map(|p| p as usize);
        debug_assert!(read.is_none_or(|p| p > i), "read before its definition");
        let call = self.calls.get(self.calls.partition_point(|&p| p <= i));
        match (call, read) {
            // The operands of a call are stored for it.
            (Some(&call), Some(read)) => call <= read,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => self.end_writes_home(v),
        }
    }

    /// Whether the end of the current block (an exit, a return or a tail call) writes `v` to the
    /// BEAM slot that is its home.
    fn end_writes_home(&self, v: ValueId) -> bool {
        let blk = &self.ir.blocks[self.block];
        let home = self.home(v);
        let in_exit = |r: ReexecId| {
            self.ir
                .reexec(r)
                .regs
                .iter()
                .any(|&(reg, u)| u == v && reg_to_home(reg) == home)
        };
        let in_args = |args: &[ValueId]| {
            args.iter()
                .enumerate()
                .any(|(k, &u)| u == v && home == Tier2Home::X(k as u32))
        };
        if self.plan.block_stop[self.block].is_some()
            || !crate::codegen::homes::is_covered_terminator(blk)
        {
            return self.plan.stop_reexec[self.block].is_some_and(in_exit);
        }
        match &blk.term {
            Terminator::Return(u) => *u == v && home == Tier2Home::X(0),
            Terminator::TailCallLocal { args, .. } | Terminator::TailCallExt { args, .. } => {
                in_args(args)
            }
            Terminator::ExitToBaseline { reexec, .. } => in_exit(*reexec),
            _ => false,
        }
    }

    /// Where `v` is now, as an operand (no moves).
    pub(crate) fn operand(&self, v: ValueId) -> Tier2Operand {
        if let Some(k) = self.cur.reg_of(v) {
            return Tier2Operand::Reg(TIER2_VALUE_REGS[k]);
        }
        self.plan
            .loc(v)
            .map(ValueLoc::to_operand)
            .unwrap_or_else(|e| unreachable!("{e}"))
    }

    /// The operand for a use of `v` by instruction `i`. A value in memory that a later
    /// instruction of the block reads again is loaded into a free register first (the load
    /// replaces the emitter's own), unless the operation writes `avoid`.
    pub(crate) fn use_value(&mut self, v: ValueId, i: usize, avoid: Tier2Clobber) -> Tier2Operand {
        let avoid = avoid.union(self.inst_clobber);
        if self.is_const(v) || self.cur.reg_of(v).is_some() || avoid.is_all() {
            return self.operand(v);
        }
        if self.reads_of(v).last.is_some_and(|last| last as usize > i)
            && let Some(k) = self.cur.free_reg(avoid)
        {
            self.moves.push((
                Tier2Loc::Reg(TIER2_VALUE_REGS[k]),
                Tier2Operand::Home(self.home(v)),
            ));
            self.cur.held[k] = Some(Held {
                value: v,
                dirty: false,
            });
            self.stats.reloads += 1;
        }
        self.operand(v)
    }

    /// Starts the lowering of one operation (an instruction or a terminator) that writes
    /// `what` ([`Self::clobber`]).
    pub(crate) fn begin_inst(&mut self, what: Tier2Clobber) {
        self.inst_clobber = Tier2Clobber::NONE;
        self.clobber(what);
    }

    /// Frees the registers an operation writes before it runs: values there move to a free
    /// register it keeps, or are stored to their homes. Its results are not placed there.
    pub(crate) fn clobber(&mut self, what: Tier2Clobber) {
        self.inst_clobber = self.inst_clobber.union(what);
        let what = self.inst_clobber;
        for (k, &gp) in TIER2_VALUE_REGS.iter().enumerate() {
            let Some(h) = self.cur.held[k] else { continue };
            if !what.clobbers(gp) {
                continue;
            }
            self.cur.held[k] = None;
            if let Some(to) = self.cur.free_reg(what) {
                self.moves
                    .push((Tier2Loc::Reg(TIER2_VALUE_REGS[to]), Tier2Operand::Reg(gp)));
                self.cur.held[to] = Some(h);
            } else if h.dirty {
                self.moves
                    .push((Tier2Loc::Home(self.home(h.value)), Tier2Operand::Reg(gp)));
                self.stats.spill_stores += 1;
            }
        }
    }

    /// Discards the registers of an opaque op once its baseline state has been written.
    /// `opaque_reload` restores its live values from the baseline slots after the op.
    pub(crate) fn clobber_opaque(&mut self) {
        debug_assert!(self.moves.is_empty());
        self.inst_clobber = Tier2Clobber::ALL;
        self.cur.held.fill(None);
    }

    /// Records that the operation now emitted writes `v`'s location in place (a binary
    /// op advancing its context's cursor): a register copy no longer matches its home.
    pub(crate) fn mark_dirty(&mut self, v: ValueId) {
        if let Some(k) = self.cur.reg_of(v) {
            self.cur.held[k] = Some(Held {
                value: v,
                dirty: true,
            });
        }
    }

    /// Drains the moves requested since the last call, in order.
    pub(crate) fn take_moves(&mut self) -> Vec<(Tier2Loc, Tier2Operand)> {
        std::mem::take(&mut self.moves)
    }

    /// Where a flush writing `v` to the BEAM slot `dst` reads it: nothing to move when its
    /// current home is that slot, else its register, else its home.
    pub(crate) fn flush_operand(&self, v: ValueId, dst: Tier2Home) -> Tier2Operand {
        if !self.is_const(v) && self.cur.home_current(v) && self.home(v) == dst {
            return Tier2Operand::Home(dst);
        }
        self.operand(v)
    }

    /// The baseline state an exit to `r` rebuilds from here: every live register of the point
    /// with where its value is now.
    pub(crate) fn exit_state(&self, r: ReexecId) -> Vec<(Tier2Home, Tier2Operand)> {
        self.ir
            .reexec(r)
            .regs
            .iter()
            .map(|&(reg, v)| {
                let slot = reg_to_home(reg);
                (slot, self.flush_operand(v, slot))
            })
            .collect()
    }

    /// Where the values of a collection's roots go back to after it moved them: for each `(slot,
    /// v)` of `roots` that the code after instruction `i` reads, the register holding `v` and its
    /// home when that is current. `None` when a value read after `i` is not among the roots, or
    /// lives in a Y home: the collection would leave it stale.
    pub(crate) fn gc_reload(
        &mut self,
        i: usize,
        roots: &[(Tier2Home, ValueId)],
    ) -> Option<Vec<(Tier2Loc, Tier2Operand)>> {
        let mut moves = Vec::new();
        // Ascending: the order of the moves is the order of the emitted reloads.
        for v in self.all_live_after(i) {
            let &(slot, _) = roots.iter().find(|&&(_, r)| r == v)?;
            let home = self.home(v);
            if matches!(home, Tier2Home::Y(_)) {
                return None;
            }
            if let Some(k) = self.cur.reg_of(v) {
                moves.push((Tier2Loc::Reg(TIER2_VALUE_REGS[k]), Tier2Operand::Home(slot)));
            }
            if self.cur.home_current(v) && home != slot {
                moves.push((Tier2Loc::Home(home), Tier2Operand::Home(slot)));
            }
        }
        Some(moves)
    }

    /// Where the values read after the opaque instruction `i` come back from: each from its
    /// baseline register at the point `after` that follows the instruction, into the register `dst`
    /// names for the instruction's result, else into its home. The instruction wrote every value
    /// register, so no other value is in one. The `cursors` the caller reads back from their
    /// contexts are not among them ([`HomePlan::opaque_cursor_reloads`]).
    pub(crate) fn opaque_reload(
        &mut self,
        i: usize,
        after: ReexecId,
        dst: Option<(ValueId, Tier2Loc)>,
        cursors: &[CursorExit],
    ) -> Vec<(Tier2Loc, Tier2Operand)> {
        let regs = &self.ir.reexec(after).regs;
        self.all_live_after(i)
            .into_iter()
            .filter(|&v| !cursors.iter().any(|e| e.cursor == v))
            .filter_map(|v| {
                let &(reg, _) = regs.iter().find(|&&(_, u)| u == v).unwrap_or_else(|| {
                    unreachable!(
                        "HomePlan keeps v{} in a baseline register after the op",
                        v.0
                    )
                });
                let to = match dst {
                    Some((d, loc)) if d == v => loc,
                    _ => Tier2Loc::Home(self.home(v)),
                };
                let from = Tier2Operand::Home(reg_to_home(reg));
                (Tier2Loc::of_operand(from) != Some(to)).then_some((to, from))
            })
            .collect()
    }

    /// The cursors read after the opaque instruction `i` that come back from their contexts,
    /// once [`Self::opaque_reload`]'s moves put the contexts in their homes: `(cursor home,
    /// context, delta)` for `emit_tier2_bs_cursor_reload`.
    pub(crate) fn opaque_cursor_reload(
        &self,
        i: usize,
        cursors: &[CursorExit],
    ) -> Vec<(Tier2Loc, Tier2Operand, i64)> {
        cursors
            .iter()
            .filter(|e| self.live_after(e.cursor, i))
            .map(|e| {
                (
                    Tier2Loc::Home(self.home(e.cursor)),
                    self.operand(e.ctx),
                    e.delta,
                )
            })
            .collect()
    }

    /// The match positions an exit to `r` at `site` (`(block, instruction index)`) writes back from
    /// here: each context with where its cursor is now and how far the cursor moved since the
    /// point.
    pub(crate) fn exit_cursors(&self, site: (usize, usize), r: ReexecId) -> Vec<Tier2CursorCommit> {
        self.plan
            .cursor_exits
            .of(site.0, site.1, r)
            .map(|e| Tier2CursorCommit {
                ctx: self.operand(e.ctx),
                cursor: self.operand(e.cursor),
                delta: e.delta,
            })
            .collect()
    }

    /// Frees the registers of values that die at instruction `i`.
    pub(crate) fn end_inst(&mut self, i: usize) {
        for k in 0..NREGS {
            if let Some(h) = self.cur.held[k]
                && !self.live_after(h.value, i)
            {
                self.cur.held[k] = None;
            }
        }
    }

    /// The register a loop phi fed by `v` wants, when its block's state is already fixed.
    fn hint(&self, v: ValueId) -> Option<usize> {
        self.phi_users.get(&v)?.iter().find_map(|&(b, i)| {
            let phi = &self.ir.blocks[b].phis[i];
            self.entry[b].as_ref()?.reg_of(phi.dst)
        })
    }

    /// Places `v`, defined by instruction `i` (after [`Self::end_inst`] freed its dying
    /// operands): the register its loop phi wants if free, else the first free register, else
    /// its home. A value nobody reads, or stored before any read, stays in its home.
    pub(crate) fn define(&mut self, v: ValueId, i: usize) -> Tier2Loc {
        if !self.live_after(v, i) {
            return Tier2Loc::Home(self.home(v));
        }
        if self.stored_before_read(v, i) {
            self.stats.defs_in_memory += 1;
            return Tier2Loc::Home(self.home(v));
        }
        let avoid = self.inst_clobber;
        let k = self
            .hint(v)
            .filter(|&k| self.cur.held[k].is_none() && !avoid.clobbers(TIER2_VALUE_REGS[k]))
            .or_else(|| self.cur.free_reg(avoid));
        match k {
            Some(k) => {
                self.cur.held[k] = Some(Held {
                    value: v,
                    dirty: true,
                });
                self.stats.defs_in_registers += 1;
                Tier2Loc::Reg(TIER2_VALUE_REGS[k])
            }
            None => {
                self.stats.defs_in_memory += 1;
                Tier2Loc::Home(self.home(v))
            }
        }
    }

    /// Places the values `vs` that instruction `i` defines together ([`Self::define`] each),
    /// the ones a loop phi wants a register for first, so a loop-carried value gets the phi's
    /// register even when a value defined beside it would take it.
    pub(crate) fn define_all<const N: usize>(
        &mut self,
        vs: [ValueId; N],
        i: usize,
    ) -> [Tier2Loc; N] {
        let mut out = [Tier2Loc::Home(Tier2Home::X(0)); N];
        let hinted: [bool; N] = vs.map(|v| self.hint(v).is_some());
        for pass in [true, false] {
            for k in 0..N {
                if hinted[k] == pass {
                    out[k] = self.define(vs[k], i);
                }
            }
        }
        out
    }

    /// The state block `to` starts with when entered from the current state: the registers of
    /// the values live into it, and for a join its phis in free registers (the register the
    /// phi's input on this edge already holds, when the input dies on the edge).
    fn join_state(&self, from: BlockId, to: usize) -> RegState {
        let blk = &self.ir.blocks[to];
        let live_in = &self.plan.live_in[to];
        let phi_dsts: Vec<ValueId> = blk.phis.iter().map(|p| p.dst).collect();
        let mut st = RegState::default();
        for k in 0..NREGS {
            if let Some(h) = self.cur.held[k]
                && is_live(live_in, h.value)
                && !phi_dsts.contains(&h.value)
            {
                st.held[k] = Some(h);
            }
        }
        for phi in &blk.phis {
            if !is_live(live_in, phi.dst) {
                continue;
            }
            let input = phi
                .inputs
                .iter()
                .find(|&&(p, _)| p == from)
                .map(|&(_, v)| v);
            let reuse = input
                .and_then(|v| self.cur.reg_of(v))
                .filter(|&k| st.held[k].is_none());
            if let Some(k) = reuse.or_else(|| st.free_reg(Tier2Clobber::NONE)) {
                st.held[k] = Some(Held {
                    value: phi.dst,
                    dirty: true,
                });
            }
        }
        st
    }

    /// The parallel moves on the covered edge `from -> to` taken from the current state: the
    /// values live into `to` brought to the registers (and homes) its entry state expects, and
    /// its phis. The first edge into `to` fixes that state.
    pub(crate) fn edge_moves(
        &mut self,
        from: BlockId,
        to: BlockId,
    ) -> Vec<(Tier2Loc, Tier2Operand)> {
        let t = to.index();
        if self.entry[t].is_none() {
            let single = self.plan.preds[t].iter().all(|&p| p == from);
            let st = if single && self.ir.blocks[t].phis.is_empty() {
                let mut st = self.cur.clone();
                for k in 0..NREGS {
                    if st.held[k].is_some_and(|h| !is_live(&self.plan.live_in[t], h.value)) {
                        st.held[k] = None;
                    }
                }
                st
            } else {
                self.join_state(from, t)
            };
            self.entry[t] = Some(st);
        }
        let target = self.entry[t].clone().expect("entry state fixed");
        let blk = &self.ir.blocks[t];
        let is_phi = |v: ValueId| blk.phis.iter().any(|p| p.dst == v);
        let mut moves = Vec::new();
        // Values the target expects current in memory.
        for (held, &gp) in self.cur.held.iter().zip(&TIER2_VALUE_REGS) {
            let Some(h) = *held else { continue };
            if !h.dirty || !is_live(&self.plan.live_in[t], h.value) || is_phi(h.value) {
                continue;
            }
            if target.home_current(h.value) {
                moves.push((Tier2Loc::Home(self.home(h.value)), Tier2Operand::Reg(gp)));
                self.stats.spill_stores += 1;
            }
        }
        // Values the target expects in a register.
        for (k, (held, &gp)) in target.held.iter().zip(&TIER2_VALUE_REGS).enumerate() {
            let Some(h) = *held else { continue };
            if is_phi(h.value) || self.cur.reg_of(h.value) == Some(k) {
                continue;
            }
            moves.push((Tier2Loc::Reg(gp), self.operand(h.value)));
        }
        // Phis.
        for phi in &blk.phis {
            let Some(&(_, src)) = phi.inputs.iter().find(|&&(p, _)| p == from) else {
                continue;
            };
            let dst = match target.reg_of(phi.dst) {
                Some(k) => Tier2Loc::Reg(TIER2_VALUE_REGS[k]),
                None => match self.plan.loc(phi.dst) {
                    Ok(ValueLoc::Home(h)) => Tier2Loc::Home(h),
                    _ => continue,
                },
            };
            let src = self.operand(src);
            if Tier2Loc::of_operand(src) != Some(dst) {
                moves.push((dst, src));
            }
        }
        moves
    }

    /// The value registers holding a value now, with each value's home and whether that home is
    /// stale: what a call made only on an operation's slow path spills to the homes and reloads
    /// around itself, as [`Self::clobber`] would on every path.
    pub(crate) fn held_values(&self) -> SmallVec<[Tier2Held; 8]> {
        (0..NREGS)
            .filter_map(|k| {
                self.cur.held[k].map(|h| Tier2Held {
                    reg: TIER2_VALUE_REGS[k],
                    home: self.home(h.value),
                    dirty: h.dirty,
                })
            })
            .collect()
    }

    /// Whether `v` is in a register now (the install rule counts loop-carried values that a
    /// loop head receives in registers).
    pub(crate) fn in_register(&self, v: ValueId) -> bool {
        self.cur.reg_of(v).is_some()
    }

    /// The current state (for tests and statistics).
    #[cfg(test)]
    pub(crate) fn state(&self) -> &RegState {
        &self.cur
    }
}

#[cfg(test)]
mod tests;
