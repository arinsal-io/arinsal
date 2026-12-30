//! Reachability, dominating re-execution points, SSA liveness, and interference-safe BEAM home
//! assignment for lowering.
// Anchors: V8 `maglev-code-generator.cc` (eager deopt states).

use super::CodegenError;
use super::bs_cursor::{self, CursorExit, CursorExits};
use crate::build::extracted_bitstring_size;
use crate::liveness::{LiveSet, Liveness, Reads};
use arinsal_beamasm::tier2_bs::{TIER2_BS_MAX_IMM_BITS, tier2_bs_integer_is_small};
use arinsal_beamasm::tier2_core::{Tier2Home, Tier2Operand};
use arinsal_opt_ir::{
    ArithOp, Block, BlockId, BsSize, Const, FunctionIr, IrOp, PureBifOp, ReexecId, ReexecKind, Reg,
    SwitchKind, Terminator, ValueId, Y0,
};
use smallvec::SmallVec;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

/// Maximum usable X register index (`SCRATCH_X_REG` is 1023).
const MAX_X_HOME: u32 = 1022;

/// The memory location of an SSA [`ValueId`]: its BEAM X home (the spill slot the register register
/// allocator writes it back to) or its constant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ValueLoc {
    Home(Tier2Home),
    Const(Const),
}

impl ValueLoc {
    pub(crate) fn to_operand(self) -> Tier2Operand {
        match self {
            Self::Home(h) => Tier2Operand::Home(h),
            Self::Const(Const::Immed(w)) => Tier2Operand::Immed(w),
            Self::Const(Const::Literal(idx)) => Tier2Operand::Literal(idx),
            Self::Const(Const::Word(w)) => Tier2Operand::Word(w),
            Self::Const(Const::Export(e)) => Tier2Operand::Word(u64::from(e)),
            Self::Const(Const::FunEntry(f)) => Tier2Operand::Word(u64::from(f)),
        }
    }
}

/// Converts a BEAM register index (`< Y0` = X, `>= Y0` = Y) into a [`Tier2Home`].
#[inline]
pub(crate) fn reg_to_home(reg: Reg) -> Tier2Home {
    if reg < Y0 {
        Tier2Home::X(u32::from(reg))
    } else {
        Tier2Home::Y(u32::from(reg - Y0))
    }
}

/// Returns whether an [`IrOp`] is lowered natively.
pub(crate) fn is_native_op(op: &IrOp) -> bool {
    matches!(
        op,
        IrOp::Reexec(_) | IrOp::CheckYield { .. } | IrOp::Guard { .. } | IrOp::ClearUniqMap
    )
}

/// Returns whether an integer [`ArithOp`] is lowered on small integers. `/` always produces a float
/// and stays in the baseline until floats are lowered.
pub(crate) const fn is_small_arith_op(op: ArithOp) -> bool {
    !matches!(op, ArithOp::Div)
}

/// Returns whether an [`IrOp`] is lowered natively. Where the baseline reads a claim of the `Type`
/// chunk for one, `build/ssa/claims.rs` must know it.
pub(crate) fn is_covered_op(op: &IrOp) -> bool {
    match op {
        IrOp::Arith { op, .. } => is_small_arith_op(*op),
        IrOp::UnaryArith { .. }
        | IrOp::MulAdd { .. }
        | IrOp::GetHd(_)
        | IrOp::GetTl(_)
        | IrOp::GetTupleElement { .. }
        | IrOp::MakeCons { .. }
        | IrOp::ConsCell { .. }
        | IrOp::MakeTuple(_)
        | IrOp::TestHeap { .. }
        | IrOp::Allocate { .. }
        | IrOp::InitYRegs(_)
        | IrOp::PureBif {
            op: PureBifOp::Min | PureBifOp::Max | PureBifOp::Element,
            ..
        }
        | IrOp::GuardBif { .. } => true,
        _ if is_opaque_op(op) => true,
        IrOp::BsCursorLoad { .. } | IrOp::BsCursorCommit { .. } => true,
        _ if bs_cursor::bs_ctx(op).is_some() || matches!(op, IrOp::BsStartMatch { .. }) => {
            is_covered_bs_op(op)
        }
        _ => is_native_op(op),
    }
}

/// Whether `op` runs in the region through its baseline emitter with the exact baseline state (a
/// light BIF call with the baseline frame): the region writes the state of the re-execution point
/// before it to the baseline registers, runs the instruction as the baseline does (it may collect
/// with its own `Live`, fail to its baseline label or raise), and reloads every value it reads
/// afterwards from the baseline registers of the point after it. [`HomePlan`] leaves it opaque (an
/// exit to the point before it) where a value read after it is in no baseline register there.
pub(crate) fn is_opaque_op(op: &IrOp) -> bool {
    matches!(
        op,
        IrOp::BsCreateBin { .. } | IrOp::BsInitWritable { .. } | IrOp::CallLightBif { .. }
    )
}

/// The re-execution point right after the opaque op at instruction `i` of block `b`: the
/// next instruction's, or, for an op with a fail label that ends its block, the one its
/// success block starts with (the baseline falls through to that instruction).
pub(crate) fn opaque_after_point(ir: &FunctionIr, b: usize, i: usize) -> Option<ReexecId> {
    let blk = &ir.blocks[b];
    let first = |insts: &[arinsal_opt_ir::IrInst]| match insts.first().map(|n| &n.op) {
        Some(IrOp::Reexec(r)) => Some(*r),
        _ => None,
    };
    match (&blk.insts[i + 1..], &blk.term) {
        ([], Terminator::GuardFailBranch { ok_bb, .. }) => first(&ir.block(*ok_bb).insts),
        (rest, _) => first(rest),
    }
}

/// Whether `op` in block `b` ends the block's coverage whatever the opaque ops around it do: an
/// uncovered op, or one that leaves a cons loop. The block then exits right after its last
/// re-execution point before `op` (at its start without one), which
/// [`bs_cursor`](super::bs_cursor) writes the match positions back for.
pub(crate) fn stops_block(ir: &FunctionIr, b: BlockId, op: &IrOp) -> bool {
    !is_covered_op(op) || leaves_cons_loop(ir, b, op)
}

/// Whether `op` in block `b` ends the region's coverage inside a loop that builds a list front to
/// back. The cells stand for erts frames only while nothing else is on the heap above them or on
/// the stack: so the only baseline state an exit inside the loop returns to is the loop head's (the
/// function entry, the element's arguments), and a point after the current element committed terms
/// or a frame (an `allocate`, a call, a merge after one) is not covered. The path exits to the loop
/// head with what it built dropped, and the baseline runs it from the function entry.
fn leaves_cons_loop(ir: &FunctionIr, b: BlockId, op: &IrOp) -> bool {
    ir.cons_loop.is_some()
        && b != ir.entry
        && match *op {
            IrOp::Reexec(r) => ir.reexec(r).kind != ReexecKind::LoopHead,
            IrOp::Allocate { .. }
            | IrOp::Deallocate { .. }
            | IrOp::Trim { .. }
            | IrOp::InitYRegs(_) => true,
            _ => false,
        }
}

/// Whether a binary-matching op is lowered natively: the shapes BeamAsm's
/// `emit_i_bs_match_test_heap` handles inline (constant sizes, integers that are always smalls,
/// units that are powers of two), the position ops, and the context's start. The others stay opaque
/// and the region exits to their re-execution point: dynamic sizes, floats, UTF-8/16, strings,
/// bignum integers, and `get_tail`, whose term size is known only at run time (a region adds to
/// `HTOP` only amounts it knows when it emits them).
fn is_covered_bs_op(op: &IrOp) -> bool {
    let imm = |bits: u64| bits <= TIER2_BS_MAX_IMM_BITS;
    if bs_cursor::bs_ctx(op).is_some() && op.bs_cursor().is_none() {
        return false;
    }
    match *op {
        IrOp::BsStartMatch { .. } => true,
        IrOp::BsEnsureAtLeast { bits, unit, .. } => {
            imm(bits) && (unit as u64).is_power_of_two() && unit <= 256
        }
        IrOp::BsEnsureExactly { bits, .. } => imm(bits),
        IrOp::BsGetInteger {
            size: BsSize::ConstBits(bits),
            ..
        } => tier2_bs_integer_is_small(bits),
        IrOp::BsGetBinary {
            size: BsSize::ConstBits(bits),
            ..
        } => imm(bits),
        IrOp::BsSkip {
            size: BsSize::ConstBits(bits),
            ..
        } => imm(bits),
        IrOp::BsMatchEq { bits, .. } => bits <= 64,
        IrOp::BsGetPosition { .. } | IrOp::BsSetPosition { .. } => true,
        _ => false,
    }
}

/// Bytes a covered op builds on the heap.
pub(crate) fn heap_bytes(op: &IrOp) -> i32 {
    match op {
        IrOp::MakeCons { .. } | IrOp::ConsCell { .. } => 16,
        IrOp::MakeTuple(elems) => 8 * (1 + i32::try_from(elems.len()).expect("tuple arity")),
        IrOp::BsGetBinary {
            size: BsSize::ConstBits(bits),
            ..
        } => 8 * i32::try_from(extracted_bitstring_size(*bits)).expect("segment words"),
        _ => 0,
    }
}

/// Whether `blk` ends with a guard op whose fail edge the region branches to as erts does: a
/// binary-matching guard op (`emit_i_bs_match_test_heap`), a guard BIF (`emit_i_bif` jumps
/// to its fail label on a non-value) or `element/2` (`emit_bif_element`).
pub(crate) fn has_fail_edge(blk: &Block) -> bool {
    bs_cursor::is_bs_guard_block(blk)
        || matches!(blk.term, Terminator::GuardFailBranch { .. })
            && blk.insts.last().is_some_and(|i| {
                matches!(
                    i.op,
                    IrOp::GuardBif { .. }
                        | IrOp::PureBif {
                            op: PureBifOp::Element,
                            ..
                        }
                )
            })
}

/// Returns whether `blk`'s terminator is lowered natively. A `GuardFailBranch` is covered
/// when the guard operation ending the block is a covered arithmetic op: the region computes
/// it or exits to the dominating re-execution point, so only its success edge is taken.
/// A guard op with a fail edge ([`has_fail_edge`]) is covered with both edges: it branches to
/// its fail label as the baseline instruction does.
pub(crate) fn is_covered_terminator(blk: &Block) -> bool {
    match blk.term {
        Terminator::GuardFailBranch { .. } => blk.insts.last().is_some_and(|i| {
            // An opaque op fails to its baseline label itself (`emit_i_bs_create_bin`), so
            // only its success edge is a region edge.
            matches!(
                i.op,
                IrOp::Arith { .. }
                    | IrOp::UnaryArith { .. }
                    | IrOp::MulAdd { .. }
                    | IrOp::BsCreateBin { .. }
            ) && is_covered_op(&i.op)
                || has_fail_edge(blk) && is_covered_op(&i.op)
        }),
        ref term => is_native_terminator(term),
    }
}

/// The re-execution point a covered `op` exits to, given the dominating point `cur_r`.
pub(crate) fn covered_inst_exit(
    op: &IrOp,
    cur_r: Option<ReexecId>,
    at: BlockId,
) -> Result<Option<ReexecId>, CodegenError> {
    Ok(match *op {
        // A guard-context arithmetic op (no `reexec` of its own) exits to the dominating
        // point: the baseline redoes the guard and takes its fail label.
        IrOp::Arith { reexec, .. }
        | IrOp::UnaryArith { reexec, .. }
        | IrOp::MulAdd { reexec, .. } => {
            Some(reexec.or(cur_r).ok_or(CodegenError::MissingReexec(at))?)
        }
        // A heap test that fails re-executes from the dominating point, so the baseline
        // `test_heap` runs the collection.
        IrOp::TestHeap { .. } | IrOp::Allocate { .. } | IrOp::ConsCell { .. } => {
            Some(cur_r.ok_or(CodegenError::MissingReexec(at))?)
        }
        // A source that is not yet a match context re-executes from the dominating point: the
        // baseline `bs_start_match3` builds the context.
        IrOp::BsStartMatch { reexec, .. } => {
            Some(reexec.or(cur_r).ok_or(CodegenError::MissingReexec(at))?)
        }
        // The point right before an opaque op: the state the op runs from.
        IrOp::BsCreateBin { .. } | IrOp::BsInitWritable { .. } | IrOp::CallLightBif { .. } => {
            Some(cur_r.ok_or(CodegenError::MissingReexec(at))?)
        }
        // `min`/`max` compare generically in the region and never exit.
        IrOp::PureBif {
            op: PureBifOp::Min | PureBifOp::Max,
            ..
        } => None,
        ref op => op.reexec_ref(),
    })
}

/// Calls `f` for every successor of a covered `blk` that region code can branch to.
pub(crate) fn for_each_covered_succ(blk: &Block, mut f: impl FnMut(BlockId)) {
    match blk.term {
        Terminator::GuardFailBranch { ok_bb, fail_bb } => {
            f(ok_bb);
            if has_fail_edge(blk) {
                f(fail_bb);
            }
        }
        ref term => term.for_each_succ(f),
    }
}

/// Returns whether a [`Terminator`] is lowered natively.
pub(crate) fn is_native_terminator(term: &Terminator) -> bool {
    match term {
        Terminator::Jump(_)
        | Terminator::Branch { .. }
        | Terminator::Return(_)
        | Terminator::TailCallLocal { .. }
        | Terminator::TailCallExt { .. }
        | Terminator::ExitToBaseline { .. } => true,
        Terminator::Switch { kind, cases, .. } => match kind {
            SwitchKind::Val => cases.iter().all(|(c, _)| matches!(c, Const::Immed(_))),
            SwitchKind::TupleArity => cases
                .iter()
                .all(|(c, _)| matches!(c, Const::Immed(_) | Const::Word(_))),
            SwitchKind::JumpOnVal { .. } => true,
        },
        Terminator::GuardFailBranch { .. }
        | Terminator::TailCallBifMfa { .. }
        | Terminator::TailCallFun { .. }
        | Terminator::TailApply { .. } => false,
    }
}

/// Returns `true` when every reachable block of `ir` uses only native ops and terminators (zero
/// uncovered-op exits).
pub fn is_all_native_ir(ir: &FunctionIr) -> bool {
    if ir.blocks.is_empty() {
        return false;
    }
    let mut visited = vec![false; ir.blocks.len()];
    let mut work = VecDeque::new();
    visited[ir.entry.index()] = true;
    work.push_back(ir.entry);
    while let Some(bid) = work.pop_front() {
        let blk = ir.block(bid);
        if blk.insts.iter().any(|i| !is_native_op(&i.op)) || !is_native_terminator(&blk.term) {
            return false;
        }
        blk.term.for_each_succ(|s| {
            if !visited[s.index()] {
                visited[s.index()] = true;
                work.push_back(s);
            }
        });
    }
    true
}

/// Precomputed lowering plan for a [`FunctionIr`]: reachable native blocks, early-exit stops,
/// active re-execution points, external tail-call labels, and interference-safe SSA homes.
pub(crate) struct HomePlan {
    pub reachable: Vec<bool>,
    /// Index of the first uncovered op in block `b`, or `None` if all ops in `b` are covered.
    pub block_stop: Vec<Option<usize>>,
    /// Dominating [`ReexecId`] to exit through when `block_stop[b].is_some()` or terminator is
    /// uncovered.
    pub stop_reexec: Vec<Option<ReexecId>>,
    /// External BEAM labels referenced by reachable `TailCallLocal` terminators.
    pub external_labels: BTreeSet<u32>,
    /// Assigned location for every reachable/used `ValueId`.
    pub locs: Vec<Option<ValueLoc>>,
    /// Index of the entry block.
    pub entry: usize,
    /// Covered predecessor edges of every reachable block.
    pub preds: Vec<Vec<BlockId>>,
    /// Re-execution point each covered instruction exits to (`None` when it cannot exit).
    pub inst_exit: Vec<Vec<Option<ReexecId>>>,
    /// Heap bytes built since the dominating re-execution point and not yet added to `HTOP`, on
    /// entry to each reachable block.
    pub entry_pending: Vec<i32>,
    /// Pending heap bytes added to `HTOP` on a covered edge into a block that starts with a
    /// re-execution point.
    pub edge_commit: HashMap<(usize, usize), i32>,
    /// Values live on entry to each reachable block, after its phis, in ascending order (the
    /// register allocator reads it to build register states at joins).
    pub live_in: Vec<Vec<ValueId>>,
    /// Values live at the end of each reachable block, phi inputs of its edges included.
    pub live_out: Vec<Vec<ValueId>>,
    /// Whether every reachable block was covered without any uncovered-op exit.
    pub all_native: bool,
    /// Number of reachable blocks that ended early on an uncovered op or terminator.
    pub uncovered_exits: usize,
    /// The match positions each exit writes back.
    pub(crate) cursor_exits: CursorExits,
}

impl HomePlan {
    /// Computes the reachable native subgraph and assigns non-interfering BEAM X homes to all live
    /// SSA values (keeping every value referenced by any reachable [`ReexecPoint`] intact).
    #[cfg(test)]
    pub(crate) fn build(ir: &FunctionIr) -> Result<Self, CodegenError> {
        Self::build_with_cursor_exits(ir, CursorExits::default())
    }

    /// [`Self::build`] for an IR with cursors ([`bs_cursor::insert_cursors`]): its exits also
    /// read the contexts and cursors whose positions they write back.
    pub(crate) fn build_with_cursor_exits(
        ir: &FunctionIr,
        cursor_exits: CursorExits,
    ) -> Result<Self, CodegenError> {
        // An opaque op left opaque ends its block, which changes liveness before it: repeat
        // until every remaining one keeps the values read after it in baseline registers.
        let mut opaque_stops = HashSet::new();
        loop {
            let plan = Self::build_stopping(ir, cursor_exits.clone(), &opaque_stops)?;
            let stale = plan.opaque_sites_left_stale(ir);
            if stale.is_empty() {
                return Ok(plan);
            }
            opaque_stops.extend(stale);
        }
    }

    /// The opaque ops (as `(block, index)`) after which the region reads a value that is in
    /// no baseline register of the re-execution point following the op: the op may move it
    /// (a collection) or the baseline does not keep it, so the op must stay opaque.
    fn opaque_sites_left_stale(&self, ir: &FunctionIr) -> Vec<(usize, usize)> {
        let mut stale = Vec::new();
        let mut cur = LiveSet::new(ir.values.len());
        for (b, blk) in ir.blocks.iter().enumerate() {
            let limit = self.block_stop[b].unwrap_or(blk.insts.len());
            if !self.reachable[b] || !blk.insts[..limit].iter().any(|i| is_opaque_op(&i.op)) {
                continue;
            }
            cur.assign(&self.live_out[b]);
            self.for_each_end_read(ir, b, |v| cur.insert(v));
            for (i, inst) in blk.insts[..limit].iter().enumerate().rev() {
                if is_opaque_op(&inst.op) {
                    let point = |k: usize| match blk.insts.get(k).map(|n| &n.op) {
                        Some(IrOp::Reexec(r)) => Some(*r),
                        _ => None,
                    };
                    let cursors = self.opaque_cursor_reloads(ir, b, i);
                    let reloadable = i.checked_sub(1).and_then(point).is_some()
                        && opaque_after_point(ir, b, i).is_some_and(|r| {
                            let regs = &ir.reexec(r).regs;
                            cur.values().iter().all(|v| {
                                regs.iter().any(|&(_, u)| u == *v)
                                    || cursors.iter().any(|e| e.cursor == *v)
                            })
                        });
                    if !reloadable {
                        stale.push((b, i));
                    }
                }
                if let Some(d) = inst.dst {
                    cur.remove(d);
                }
                self.for_each_read(ir, b, i, |v| cur.insert(v));
            }
        }
        stale
    }

    fn is_const(&self, v: ValueId) -> bool {
        matches!(self.locs[v.index()], Some(ValueLoc::Const(_)))
    }

    /// The values an exit to `r` at instruction `i` of block `b` reads: the point's live
    /// registers, and the contexts and cursors whose positions it writes back.
    fn for_each_exit_read(
        &self,
        ir: &FunctionIr,
        (b, i): (usize, usize),
        r: ReexecId,
        mut f: impl FnMut(ValueId),
    ) {
        for &(_, v) in &ir.reexec(r).regs {
            if !self.is_const(v) {
                f(v);
            }
        }
        self.cursor_exits.for_each_use(b, i, r, f);
    }

    /// The values the covered instruction `i` of block `b` and its exit read.
    pub(crate) fn for_each_read(
        &self,
        ir: &FunctionIr,
        b: usize,
        i: usize,
        mut f: impl FnMut(ValueId),
    ) {
        ir.blocks[b].insts[i].op.for_each_use(|v| {
            if !self.is_const(v) {
                f(v);
            }
        });
        if let Some(r) = self.inst_exit[b][i] {
            self.for_each_exit_read(ir, (b, i), r, f);
        }
    }

    /// The values the end of block `b` reads: its terminator and the terminator's exit, or the
    /// exit before the first uncovered operation.
    pub(crate) fn for_each_end_read(&self, ir: &FunctionIr, b: usize, mut f: impl FnMut(ValueId)) {
        let blk = &ir.blocks[b];
        let limit = self.block_stop[b].unwrap_or(blk.insts.len());
        let exit = if self.block_stop[b].is_some() || !is_covered_terminator(blk) {
            self.stop_reexec[b]
        } else {
            blk.term.for_each_use(|v| {
                if !self.is_const(v) {
                    f(v);
                }
            });
            blk.term.reexec_ref()
        };
        if let Some(r) = exit {
            self.for_each_exit_read(ir, (b, limit), r, f);
        }
    }

    /// Liveness of the values that are no constants in the reachable covered code.
    fn liveness(&self, ir: &FunctionIr) -> Liveness {
        let mut reads = Reads::new(ir.values.len());
        for (b, blk) in ir.blocks.iter().enumerate() {
            if !self.reachable[b] {
                continue;
            }
            for phi in &blk.phis {
                reads.define_phi(phi.dst, b);
                for &(p, v) in &phi.inputs {
                    // Only the edges the region takes read.
                    if self.preds[b].contains(&p) && !self.is_const(v) {
                        reads.read_on_edge(v, p.index());
                    }
                }
            }
            let limit = self.block_stop[b].unwrap_or(blk.insts.len());
            for (i, inst) in blk.insts[..limit].iter().enumerate() {
                self.for_each_read(ir, b, i, |v| reads.read(v, b));
                if let Some(d) = inst.dst {
                    reads.define(d, b);
                }
            }
            self.for_each_end_read(ir, b, |v| reads.read(v, b));
        }
        reads.solve(|b| self.preds[b].iter().map(|p| p.index()), ir.blocks.len())
    }

    /// The pairs of values that are live together, each a definition of the covered code with a
    /// value it must not share a home with.
    fn interferences(&self, ir: &FunctionIr) -> Interferences {
        let mut pairs = Vec::new();
        // Entry params are simultaneously live at entry.
        for (i, &(_, a)) in ir.params.iter().enumerate() {
            pairs.extend(ir.params[i + 1..].iter().map(|&(_, b)| (a, b)));
        }
        let mut cur = LiveSet::new(ir.values.len());
        for (b, blk) in ir.blocks.iter().enumerate() {
            if !self.reachable[b] {
                continue;
            }
            // At a block's phi header, all phis are defined simultaneously and interfere with each
            // other and with every value live-in to the block (after phis).
            for (i, phi) in blk.phis.iter().enumerate() {
                pairs.extend(blk.phis[i + 1..].iter().map(|other| (phi.dst, other.dst)));
                pairs.extend(self.live_in[b].iter().map(|&w| (phi.dst, w)));
            }
            // A value defined by a covered op interferes with every value live after its
            // definition (the op writes its home only after its last exit check, so values the
            // op reads, or its exit state, may share the home).
            cur.assign(&self.live_out[b]);
            self.for_each_end_read(ir, b, |v| cur.insert(v));
            let limit = self.block_stop[b].unwrap_or(blk.insts.len());
            for (i, inst) in blk.insts[..limit].iter().enumerate().rev() {
                if let Some(d) = inst.dst {
                    cur.remove(d);
                    pairs.extend(cur.values().iter().map(|&w| (d, w)));
                }
                self.for_each_read(ir, b, i, |v| cur.insert(v));
            }
        }
        Interferences::new(ir.values.len(), &pairs)
    }

    /// The home of `v`: `preferred` when no value it interferes with has it, else the first X
    /// home that is free among them.
    fn free_home(
        &self,
        v: ValueId,
        interferes: &Interferences,
        preferred: Option<u32>,
    ) -> Result<ValueLoc, CodegenError> {
        let mut taken = [0u64; (MAX_X_HOME as usize + 1).div_ceil(64)];
        for u in interferes.of(v) {
            if let Some(ValueLoc::Home(Tier2Home::X(x))) = self.locs[u.index()] {
                taken[x as usize / 64] |= 1 << (x % 64);
            }
        }
        let free = |x: &u32| taken[*x as usize / 64] >> (x % 64) & 1 == 0;
        preferred
            .filter(free)
            .or_else(|| (0..=MAX_X_HOME).find(free))
            .map(|x| ValueLoc::Home(Tier2Home::X(x)))
            .ok_or(CodegenError::TooManyHomes)
    }

    /// The cursors the region reads back from their contexts after the opaque op at
    /// instruction `i` of block `b` (`emit_tier2_bs_cursor_reload`): the ones the commit
    /// before the op writes back whose context is in a baseline register of the point after
    /// it, so the reload finds the context wherever a collection inside the op moved it. A
    /// position is no term (no collection root can hold it), and erts keeps it in the
    /// context itself (`ErlSubBits.start`), which the op does not change.
    pub(crate) fn opaque_cursor_reloads(
        &self,
        ir: &FunctionIr,
        b: usize,
        i: usize,
    ) -> SmallVec<[CursorExit; 2]> {
        let (Some(r_at), Some(r_after)) = (
            self.inst_exit[b].get(i).copied().flatten(),
            opaque_after_point(ir, b, i),
        ) else {
            return SmallVec::new();
        };
        let regs = &ir.reexec(r_after).regs;
        self.cursor_exits
            .of(b, i, r_at)
            .filter(|e| {
                regs.iter().any(|&(_, u)| u == e.ctx) && !regs.iter().any(|&(_, u)| u == e.cursor)
            })
            .collect()
    }

    /// [`Self::build_with_cursor_exits`] with the opaque ops at `opaque_stops` ending their
    /// blocks.
    fn build_stopping(
        ir: &FunctionIr,
        cursor_exits: CursorExits,
        opaque_stops: &HashSet<(usize, usize)>,
    ) -> Result<Self, CodegenError> {
        let nb = ir.blocks.len();
        if nb == 0 {
            return Err(CodegenError::EmptyFunction);
        }

        // 1. Discover reachable native blocks and first uncovered op per block.
        let mut reachable = vec![false; nb];
        let mut block_stop = vec![None; nb];
        let mut pred_of: Vec<Vec<BlockId>> = vec![Vec::new(); nb];
        let mut work = VecDeque::new();
        reachable[ir.entry.index()] = true;
        work.push_back(ir.entry);

        while let Some(bid) = work.pop_front() {
            let blk = ir.block(bid);
            // An uncovered op exits to the last re-execution point before it, where the baseline
            // redoes everything after that point: the block stops right after the point (at its
            // start without one), so the region does no work the exit would discard.
            let stop = blk
                .insts
                .iter()
                .enumerate()
                .position(|(i, inst)| {
                    stops_block(ir, bid, &inst.op) || opaque_stops.contains(&(bid.index(), i))
                })
                .map(|s| {
                    blk.insts[..s]
                        .iter()
                        .rposition(|inst| matches!(inst.op, IrOp::Reexec(_)))
                        .map_or(0, |p| p + 1)
                });
            block_stop[bid.index()] = stop;
            if stop.is_none() && is_covered_terminator(blk) {
                for_each_covered_succ(blk, |succ| {
                    pred_of[succ.index()].push(bid);
                    if !reachable[succ.index()] {
                        reachable[succ.index()] = true;
                        work.push_back(succ);
                    }
                });
            }
        }

        // 2. Propagate dominating ReexecId across reachable blocks (in RPO order).
        let mut exit_reexec: Vec<Option<ReexecId>> = vec![None; nb];
        let mut stop_reexec: Vec<Option<ReexecId>> = vec![None; nb];
        let mut inst_exit: Vec<Vec<Option<ReexecId>>> = vec![Vec::new(); nb];
        for b in 0..nb {
            if !reachable[b] {
                continue;
            }
            let blk = &ir.blocks[b];
            let mut cur_r = pred_of[b].iter().find_map(|p| exit_reexec[p.index()]);
            let limit = block_stop[b].unwrap_or(blk.insts.len());
            for inst in &blk.insts[..limit] {
                if let IrOp::Reexec(r) = inst.op {
                    cur_r = Some(r);
                }
                let exit = covered_inst_exit(&inst.op, cur_r, blk.id)?;
                inst_exit[b].push(exit);
            }
            stop_reexec[b] = cur_r;
            exit_reexec[b] = cur_r;
        }

        // 2b. Pending heap bytes: a region advances `HTOP` only at re-execution points, so every
        //     covered edge into a block carries the same pending bytes unless the block starts
        //     with a re-execution point, where the edge commits them (the builder adds a merge
        //     point when paths built different amounts).
        let mut entry_pending: Vec<Option<i32>> = vec![None; nb];
        let mut edge_commit: HashMap<(usize, usize), i32> = HashMap::new();
        let starts_with_reexec = |b: BlockId| {
            block_stop[b.index()] != Some(0)
                && matches!(ir.block(b).insts.first(), Some(i) if matches!(i.op, IrOp::Reexec(_)))
        };
        entry_pending[ir.entry.index()] = Some(0);
        let mut heap_work = VecDeque::from([ir.entry]);
        while let Some(bid) = heap_work.pop_front() {
            let b = bid.index();
            let blk = ir.block(bid);
            let mut pending = entry_pending[b].expect("queued block has entry pending");
            let limit = block_stop[b].unwrap_or(blk.insts.len());
            for inst in &blk.insts[..limit] {
                if matches!(inst.op, IrOp::Reexec(_)) {
                    pending = 0;
                }
                pending += heap_bytes(&inst.op);
            }
            if block_stop[b].is_some() || !is_covered_terminator(blk) {
                continue;
            }
            let mut mismatch = None;
            for_each_covered_succ(blk, |succ| {
                let into = if starts_with_reexec(succ) {
                    edge_commit.insert((b, succ.index()), pending);
                    0
                } else {
                    pending
                };
                match entry_pending[succ.index()] {
                    None => {
                        entry_pending[succ.index()] = Some(into);
                        heap_work.push_back(succ);
                    }
                    Some(p) if p != into => mismatch = Some(succ),
                    Some(_) => {}
                }
            });
            if let Some(succ) = mismatch {
                return Err(CodegenError::HeapMismatch(succ));
            }
        }
        let entry_pending: Vec<i32> = entry_pending.into_iter().map(|p| p.unwrap_or(0)).collect();

        // 3. Collect external labels and uncovered exits.
        let mut external_labels = BTreeSet::new();
        let mut uncovered_exits = 0usize;

        for b in 0..nb {
            if !reachable[b] {
                continue;
            }
            let blk = &ir.blocks[b];
            if block_stop[b].is_some() || !is_covered_terminator(blk) {
                stop_reexec[b].ok_or(CodegenError::MissingReexec(blk.id))?;
                uncovered_exits += 1;
            } else if let Terminator::TailCallLocal { target_label, .. } = blk.term {
                external_labels.insert(target_label);
            }
        }
        let all_native = uncovered_exits == 0;

        let mut locs: Vec<Option<ValueLoc>> = vec![None; ir.values.len()];
        for &(v, c) in &ir.consts {
            locs[v.index()] = Some(ValueLoc::Const(c));
        }
        let mut plan = Self {
            reachable,
            block_stop,
            stop_reexec,
            external_labels,
            locs,
            entry: ir.entry.index(),
            preds: pred_of,
            inst_exit,
            entry_pending,
            edge_commit,
            live_in: Vec::new(),
            live_out: Vec::new(),
            all_native,
            uncovered_exits,
            cursor_exits,
        };
        // 4. Backward liveness over the values of the reachable native subgraph.
        let live = plan.liveness(ir);
        plan.live_in = live.live_in;
        plan.live_out = live.live_out;

        // 5. The values that are live together.
        let interferes = plan.interferences(ir);

        // 6. Assign fixed X homes to entry params, then preferred (or first conflict-free) X homes
        //    to all reachable phis.
        for &(reg, v) in &ir.params {
            plan.locs[v.index()] = Some(ValueLoc::Home(reg_to_home(reg)));
        }
        for (b, blk) in ir.blocks.iter().enumerate() {
            if !plan.reachable[b] {
                continue;
            }
            for phi in &blk.phis {
                if plan.locs[phi.dst.index()].is_none() {
                    let preferred = phi.reg.filter(|&r| r < Y0).map(u32::from);
                    plan.locs[phi.dst.index()] =
                        Some(plan.free_home(phi.dst, &interferes, preferred)?);
                }
            }
        }

        // 7. Homes of values defined by covered ops: the X register the value flows to (a
        //    phi it feeds, the return register, a tail-call argument, its BEAM register at a
        //    re-execution point), else the first conflict-free X home.
        let mut preferred: HashMap<ValueId, u32> = HashMap::new();
        for (b, blk) in ir.blocks.iter().enumerate() {
            if !plan.reachable[b] {
                continue;
            }
            match &blk.term {
                Terminator::Return(v) => {
                    preferred.entry(*v).or_insert(0);
                }
                Terminator::TailCallLocal { args, .. } | Terminator::TailCallExt { args, .. } => {
                    for (i, v) in args.iter().enumerate() {
                        preferred.entry(*v).or_insert(i as u32);
                    }
                }
                _ => {}
            }
            for phi in &blk.phis {
                if let Some(Tier2Home::X(x)) = plan.locs[phi.dst.index()].and_then(|l| match l {
                    ValueLoc::Home(h) => Some(h),
                    ValueLoc::Const(_) => None,
                }) {
                    for &(_, v) in &phi.inputs {
                        preferred.entry(v).or_insert(x);
                    }
                }
            }
        }
        for r in &ir.reexecs {
            for &(reg, v) in &r.regs {
                if reg < Y0 {
                    preferred.entry(v).or_insert(u32::from(reg));
                }
            }
        }
        for (b, blk) in ir.blocks.iter().enumerate() {
            if !plan.reachable[b] {
                continue;
            }
            let limit = plan.block_stop[b].unwrap_or(blk.insts.len());
            for v in blk.insts[..limit].iter().filter_map(|inst| inst.dst) {
                if plan.locs[v.index()].is_none() {
                    let preferred = preferred.get(&v).copied();
                    plan.locs[v.index()] = Some(plan.free_home(v, &interferes, preferred)?);
                }
            }
        }
        Ok(plan)
    }

    pub(crate) fn loc(&self, v: ValueId) -> Result<ValueLoc, CodegenError> {
        self.locs
            .get(v.index())
            .copied()
            .flatten()
            .ok_or(CodegenError::UnassignedValue(v))
    }
}

/// The values each value is live together with.
struct Interferences {
    /// Where the neighbours of each value start in `with`, and the end.
    first: Vec<u32>,
    with: Vec<ValueId>,
}

impl Interferences {
    fn new(values: usize, pairs: &[(ValueId, ValueId)]) -> Self {
        let both = || {
            let turned = pairs.iter().map(|&(a, b)| (b, a));
            pairs.iter().copied().chain(turned).filter(|(a, b)| a != b)
        };
        let mut first = vec![0u32; values + 1];
        both().for_each(|(a, _)| first[a.index() + 1] += 1);
        for v in 0..values {
            first[v + 1] += first[v];
        }
        let mut next = first.clone();
        let mut with = vec![ValueId(0); first[values] as usize];
        for (a, b) in both() {
            with[next[a.index()] as usize] = b;
            next[a.index()] += 1;
        }
        Self { first, with }
    }

    fn of(&self, v: ValueId) -> &[ValueId] {
        &self.with[self.first[v.index()] as usize..self.first[v.index() + 1] as usize]
    }
}
