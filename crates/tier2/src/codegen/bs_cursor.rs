//! Beyond erts: the match position of a tier-2 region's binary-matching ops.
//!
//! BeamAsm keeps a match context's position in `ErlSubBits.start` and every instruction reads
//! and advances it there (`emit_i_bs_match_test_heap` holds it in `bin_position` only between
//! the commands of one instruction). A region keeps it in a value of its own instead, the
//! context's *cursor*: the raw bit position, which the binary-matching ops read and advance in
//! place. It is never part of a re-execution point's registers; in memory it lives only in an
//! X home above every live register, outside the collector's root array. An
//! exit re-executes from a point whose baseline reads the context's position at that point, so
//! the exit stub writes it back: the cursor minus what the region advanced it by since the
//! point ([`CursorExit`]), as it materializes the point's registers. The loop of a scan thus
//! keeps its cursor in a register and never touches the context. Where a move of unknown size
//! (a dynamic one, or a `bs_set_position` to a position not read at the same point) lies
//! between a point and an exit to it, the cursor is written back (`BsCursorCommit`) right after
//! the point instead. It is also written back before the context leaves the region (a tail call
//! or a return passing it, or a loop phi that is not a context itself).
//!
//! [`insert_cursors`] adds the cursors to a [`FunctionIr`] before homes and registers are
//! assigned, so the allocator places them like any other value:
//! - a context that a binary-matching op reads gets one cursor value, loaded
//!   (`BsCursorLoad`) right after the context is defined, or merged by a phi beside a context
//!   phi; `bs_start_match` of a context that already has one shares it;
//! - every such op names the cursor as its `cursor` operand;
//! - a forward pass over the blocks finds where memory is behind a cursor and by how much at
//!   each exit, and commits it only where an exit cannot know that or the context escapes.
// Anchors: erts/emulator/beam/jit/x86/instr_bs.cpp (emit_i_bs_match_test_heap,
// emit_i_bs_get_position, emit_bs_set_position), erts/emulator/beam/erl_bits.h (ErlSubBits),
// OTP-29.1.1; V8 src/maglev (deopt state written back only at deopt points).

use super::CodegenError;
use super::homes::{covered_inst_exit, is_covered_terminator, is_opaque_op, stops_block};
use arinsal_opt_ir::{
    BsSize, FunctionIr, IrInst, IrOp, Phi, ReexecId, Terminator, TypeFact, ValueId, ValueInfo,
    ValueKind,
};
use smallvec::SmallVec;
use std::collections::{BTreeMap, HashMap, HashSet};

/// The match context a binary-matching op reads, if `op` is one.
pub(crate) fn bs_ctx(op: &IrOp) -> Option<ValueId> {
    op.match_ctx()
}

/// Whether `op` moves the position of its match context.
pub(crate) fn moves_cursor(op: &IrOp) -> bool {
    matches!(
        op,
        IrOp::BsGetInteger { .. }
            | IrOp::BsGetBinary { .. }
            | IrOp::BsGetFloat { .. }
            | IrOp::BsSkip { .. }
            | IrOp::BsMatchEq { .. }
            | IrOp::BsMatchString { .. }
            | IrOp::BsSetPosition { .. }
            | IrOp::BsGetUtf8 { .. }
            | IrOp::BsSkipUtf8 { .. }
            | IrOp::BsGetUtf16 { .. }
            | IrOp::BsSkipUtf16 { .. }
            | IrOp::BsValidateUnicodeRetract { .. }
    )
}

#[derive(Clone, Copy)]
enum Def {
    Param,
    Phi(usize, usize),
    Inst(usize, usize),
}

/// Where the pass inserts instructions in one block.
#[derive(Default, Clone)]
struct BlockPlan {
    /// After the block's leading re-execution point (or at its start).
    start: Vec<IrInst>,
    /// After instruction `i`.
    after: HashMap<usize, Vec<IrInst>>,
    /// Cursor phis.
    phis: Vec<Phi>,
}

/// What the pass knows of one cursor at a program point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Cur {
    /// The context in memory may not hold the cursor: a commit precedes any reader of it.
    dirty: bool,
    /// The context in memory holds the cursor's value at the dominating re-execution point:
    /// an exit to that point writes nothing back.
    exact: bool,
    /// The cursor minus its value at the dominating re-execution point, in bits, when known:
    /// an exit to that point writes the difference back.
    delta: Option<i64>,
}

impl Cur {
    /// A cursor just loaded from its context.
    const LOADED: Self = Self {
        dirty: false,
        exact: true,
        delta: Some(0),
    };

    fn join(self, other: Self) -> Self {
        Self {
            dirty: self.dirty || other.dirty,
            exact: self.exact && other.exact,
            delta: if self.delta == other.delta {
                self.delta
            } else {
                None
            },
        }
    }
}

/// The pass state at a program point.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct State {
    /// The dominating re-execution point (`None` where paths from different ones meet).
    epoch: Option<ReexecId>,
    /// Every cursor defined on the way here.
    cursors: BTreeMap<ValueId, Cur>,
    /// `bs_get_position` results of this epoch: their cursor and offset from its value at the
    /// epoch's point.
    positions: BTreeMap<ValueId, (ValueId, i64)>,
}

impl State {
    /// Merges the state of another incoming edge; `forced` collects the cursors a point must
    /// commit eagerly because paths from different points meet while memory is behind.
    fn join(&mut self, other: &Self, forced: &mut HashSet<(ReexecId, ValueId)>) {
        if self.epoch != other.epoch {
            for s in [&*self, other] {
                if let Some(e) = s.epoch {
                    for (&q, c) in &s.cursors {
                        if !c.exact {
                            forced.insert((e, q));
                        }
                    }
                }
            }
            self.epoch = None;
        }
        for (&q, &c) in &other.cursors {
            self.cursors
                .entry(q)
                .and_modify(|s| *s = s.join(c))
                .or_insert(c);
        }
        self.positions
            .retain(|v, p| other.positions.get(v) == Some(p));
    }
}

/// The states a block leaves with: on its edges, and on the fail edge of a binary guard op
/// ending it, which leaves before the op moves its cursor (`emit_i_bs_match_test_heap` jumps to
/// its fail label before it advances the position).
#[derive(Clone, Debug, PartialEq, Eq)]
struct BlockOut {
    out: State,
    fail: Option<State>,
}

/// One cursor an exit stub writes back: `ctx.start := cursor - delta`, the cursor's value at
/// the exit's re-execution point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CursorExit {
    pub(crate) reexec: ReexecId,
    pub(crate) ctx: ValueId,
    pub(crate) cursor: ValueId,
    pub(crate) delta: i64,
}

/// The cursors the exits of each site write back, by `(block, instruction index)`; the index
/// of the block's first op not emitted (or its instruction count) is the block's own exit.
#[derive(Clone, Debug, Default)]
pub(crate) struct CursorExits {
    at: HashMap<(usize, usize), SmallVec<[CursorExit; 1]>>,
}

impl CursorExits {
    /// The write-backs of an exit to `r` at instruction `i` of block `b`.
    pub(crate) fn of(&self, b: usize, i: usize, r: ReexecId) -> impl Iterator<Item = CursorExit> {
        self.at
            .get(&(b, i))
            .into_iter()
            .flatten()
            .copied()
            .filter(move |e| e.reexec == r)
    }

    /// Adds the values an exit to `r` at instruction `i` of block `b` reads.
    pub(crate) fn add_uses(&self, b: usize, i: usize, r: ReexecId, set: &mut HashSet<ValueId>) {
        for e in self.of(b, i, r) {
            set.insert(e.ctx);
            set.insert(e.cursor);
        }
    }
}

/// What one run over the blocks found: the write-backs of every exit, and the cursors whose
/// point must commit them eagerly (an exit after a move of unknown size).
#[derive(Default)]
struct Sink {
    exits: CursorExits,
    forced: HashSet<(ReexecId, ValueId)>,
}

/// The bits `op` advances its cursor by, when constant.
fn const_advance(op: &IrOp) -> Option<i64> {
    let bits = match *op {
        IrOp::BsGetInteger {
            size: BsSize::ConstBits(b),
            ..
        }
        | IrOp::BsGetBinary {
            size: BsSize::ConstBits(b),
            ..
        }
        | IrOp::BsGetFloat {
            size: BsSize::ConstBits(b),
            ..
        }
        | IrOp::BsSkip {
            size: BsSize::ConstBits(b),
            ..
        }
        | IrOp::BsMatchEq { bits: b, .. }
        | IrOp::BsMatchString { bits: b, .. } => b,
        _ => return None,
    };
    i64::try_from(bits).ok()
}

/// The re-execution point the op at `i` of `blk` exits to from the region, when it may: as
/// [`homes`](super::homes) assigns it, except for a binary guard op ending its block, whose
/// fail edge stays in the region.
fn exit_target(
    blk: &arinsal_opt_ir::Block,
    i: usize,
    epoch: Option<ReexecId>,
) -> Result<Option<ReexecId>, CodegenError> {
    let op = &blk.insts[i].op;
    if i + 1 == blk.insts.len()
        && is_bs_guard_block(blk)
        && !matches!(op, IrOp::BsStartMatch { .. })
    {
        return Ok(None);
    }
    covered_inst_exit(op, epoch, blk.id)
}

struct Pass<'a> {
    ir: &'a FunctionIr,
    /// Cursor of each tracked context.
    cursor: HashMap<ValueId, ValueId>,
    /// Contexts sharing each cursor.
    members: HashMap<ValueId, SmallVec<[ValueId; 2]>>,
    /// Predecessors of each block.
    preds: Vec<Vec<usize>>,
    /// The block defining each cursor (its load or its phi).
    def_block: HashMap<ValueId, usize>,
    /// Phis whose result reaches a use that can observe a match position.
    position_users: HashSet<ValueId>,
    /// Immediate dominators ([`FunctionIr::dominators`]).
    idom: Vec<usize>,
    /// The (point, cursor) pairs committed right after the point rather than by its exits.
    eager: HashSet<(ReexecId, ValueId)>,
}

impl Pass<'_> {
    /// The context of cursor `q` that the point `r`'s live registers hold.
    fn member_in(&self, r: ReexecId, q: ValueId) -> Option<ValueId> {
        let regs = &self.ir.reexec(r).regs;
        self.members[&q]
            .iter()
            .copied()
            .find(|c| regs.iter().any(|&(_, v)| v == *c))
    }

    /// Records the write-backs of an exit to `r` from `st` at `site`: each cursor whose context
    /// the point holds and whose memory is behind. A move of unknown size since the point
    /// makes the point commit the cursor eagerly.
    fn exit(&self, r: ReexecId, st: &State, site: (usize, usize), sink: &mut Sink) {
        for (&q, c) in &st.cursors {
            let Some(ctx) = self.member_in(r, q) else {
                continue;
            };
            if c.exact {
                continue;
            }
            match (st.epoch, c.delta) {
                (Some(e), Some(delta)) if e == r => {
                    sink.exits.at.entry(site).or_default().push(CursorExit {
                        reexec: r,
                        ctx,
                        cursor: q,
                        delta,
                    });
                }
                (Some(e), _) => {
                    sink.forced.insert((e, q));
                }
                // Paths from different points met here: `State::join` forced their commits.
                (None, _) => {}
            }
        }
    }

    /// The commits before block `b`'s terminator: a dirty cursor whose context a flush
    /// passes on, or that feeds a phi of the successor that is not a context with a cursor.
    fn end_commits(&self, b: usize, st: &State) -> Result<Vec<(ValueId, ValueId)>, CodegenError> {
        let blk = &self.ir.blocks[b];
        let dirty = |q: &ValueId| st.cursors.get(q).is_some_and(|c| c.dirty);
        let mut out: Vec<(ValueId, ValueId)> = Vec::new();
        let flush = |v: ValueId, out: &mut Vec<(ValueId, ValueId)>| {
            if let Some(&q) = self.cursor.get(&v)
                && dirty(&q)
                && !out.iter().any(|&(_, o)| o == q)
            {
                out.push((v, q));
            }
        };
        match &blk.term {
            Terminator::Return(v) => flush(*v, &mut out),
            Terminator::TailCallLocal { args, .. } | Terminator::TailCallExt { args, .. } => {
                for &a in args {
                    flush(a, &mut out);
                }
            }
            _ => {}
        }
        let mut escape = Vec::new();
        blk.term.for_each_succ(|s| escape.push(s.index()));
        for s in escape {
            for phi in &self.ir.blocks[s].phis {
                if self.cursor.contains_key(&phi.dst) || !self.position_users.contains(&phi.dst) {
                    continue;
                }
                for &(p, v) in &phi.inputs {
                    if p.index() != b {
                        continue;
                    }
                    let Some(&q) = self.cursor.get(&v) else {
                        continue;
                    };
                    if !dirty(&q) {
                        continue;
                    }
                    // The commit is exact only where the edge is the block's one exit and the
                    // successor starts a new re-execution point: an exit before that point
                    // still needs the old position in memory.
                    let single = matches!(blk.term, Terminator::Jump(_));
                    let starts_reexec = matches!(
                        self.ir.blocks[s].insts.first().map(|i| &i.op),
                        Some(IrOp::Reexec(_))
                    );
                    if !single || !starts_reexec {
                        return Err(CodegenError::BsCursorEscape(blk.id));
                    }
                    if !out.iter().any(|&(_, o)| o == q) {
                        out.push((v, q));
                    }
                }
            }
        }
        Ok(out)
    }

    /// The state block `b` starts with, from the exit states of its predecessors, the cursor
    /// phis of `plan` taking the state of their inputs.
    fn entry_state(
        &self,
        b: usize,
        plan: &BlockPlan,
        outs: &[Option<BlockOut>],
        forced: &mut HashSet<(ReexecId, ValueId)>,
    ) -> Option<State> {
        let mut acc: Option<State> = (b == self.ir.entry.index()).then(State::default);
        // A block starting with a re-execution point sets its own before any exit.
        let mut scratch = HashSet::new();
        let forced = if matches!(
            self.ir.blocks[b].insts.first().map(|i| &i.op),
            Some(IrOp::Reexec(_))
        ) {
            &mut scratch
        } else {
            forced
        };
        for &p in &self.preds[b] {
            let Some(bo) = &outs[p] else { continue };
            let out = match (&bo.fail, &self.ir.blocks[p].term) {
                (Some(fail), Terminator::GuardFailBranch { ok_bb, fail_bb })
                    if fail_bb.index() == b && ok_bb.index() != b =>
                {
                    fail
                }
                _ => &bo.out,
            };
            let mut s = out.clone();
            for phi in &plan.phis {
                let input = phi
                    .inputs
                    .iter()
                    .find(|&&(pb, _)| pb.index() == p)
                    .and_then(|&(_, v)| out.cursors.get(&v).copied());
                if let Some(c) = input {
                    s.cursors.insert(phi.dst, c);
                }
            }
            match &mut acc {
                Some(a) => a.join(&s, forced),
                None => acc = Some(s),
            }
        }
        acc
    }

    /// Runs block `b` from `st` (its entry state) with the plan's loads and the commits the
    /// state asks for; returns the exit states (`None` when the region exits inside the block)
    /// and the rebuilt instructions.
    fn run_block(
        &self,
        b: usize,
        plan: &BlockPlan,
        mut st: State,
        sink: &mut Sink,
    ) -> Result<(Option<BlockOut>, Vec<IrInst>), CodegenError> {
        let blk = &self.ir.blocks[b];
        // A cursor whose definition does not dominate the block's start (a load later in the
        // block, or in no block on the way here) holds no position here: a loop entered again
        // loads it anew.
        st.cursors.retain(|q, _| {
            let d = self.def_block[q];
            (d != b || plan.phis.iter().any(|p| p.dst == *q))
                && FunctionIr::dominates(&self.idom, d, b)
        });
        let mut out: Vec<IrInst> = Vec::new();
        let leading_reexec = matches!(blk.insts.first().map(|i| &i.op), Some(IrOp::Reexec(_)));
        let pc_of = |i: usize| blk.insts.get(i).map_or(0, |inst| inst.baseline_pc);
        let push_loads = |out: &mut Vec<IrInst>, st: &mut State, loads: &[IrInst]| {
            for load in loads {
                st.cursors
                    .insert(load.dst.expect("cursor load defines"), Cur::LOADED);
                out.push(load.clone());
            }
        };
        // Where the block exits when an op stops it, and the state there: right after its last
        // re-execution point so far, before that point's commits and loads (at its start
        // without one), as `HomePlan` stops it. The exit writes back what memory lacks there,
        // not what it lacks at the stopping op: the ops between them do not run.
        let mut stop_at = (0, st.clone());
        if !leading_reexec {
            push_loads(&mut out, &mut st, &plan.start);
        }
        let mut stopped = false;
        let mut fail = None;
        for (i, inst) in blk.insts.iter().enumerate() {
            let mut inst = inst.clone();
            let q = bs_ctx(&inst.op).and_then(|c| self.cursor.get(&c).copied());
            if let Some(q) = q {
                inst.op.set_bs_cursor(q);
            }
            if !stopped {
                // An op that stops the block exits to the dominating point at `stop_at`; the rest
                // of the block runs in the baseline (it keeps its cursors for the IR's sake only).
                // An opaque op stops it only where `HomePlan` leaves the op opaque (always when no
                // point is right before it), and otherwise exits as a covered op below.
                let stops = stops_block(self.ir, blk.id, &inst.op);
                let (site, ref at) = stop_at;
                if (stops || (is_opaque_op(&inst.op) && site != out.len()))
                    && let Some(r) = at.epoch
                {
                    self.exit(r, at, (b, site), sink);
                }
                stopped = stops;
            }
            if stopped {
                out.push(inst);
                if let Some(loads) = plan.after.get(&i) {
                    out.extend(loads.iter().cloned());
                }
                continue;
            }
            // Where paths from different points meet (no epoch), `State::join` forced the
            // commits; [`HomePlan`](super::homes::HomePlan) reports a point that is missing.
            if let Ok(Some(r)) = exit_target(blk, i, st.epoch) {
                self.exit(r, &st, (b, out.len()), sink);
            }
            if q.is_none()
                && !matches!(
                    inst.op,
                    IrOp::Reexec(_) | IrOp::BsStartMatch { .. } | IrOp::TestHeap { .. }
                )
            {
                // A covered op other than a context's own may not read a context whose
                // position the memory does not hold. A heap test's registers are only the
                // roots of its collection, which moves a context without reading its
                // position (`erl_gc.c` → `erl_bits.h` `erl_sub_bits_update_moved`).
                let mut bad = false;
                inst.op.for_each_use(|v| {
                    bad |= self
                        .cursor
                        .get(&v)
                        .is_some_and(|q| st.cursors.get(q).is_some_and(|c| c.dirty));
                });
                if bad {
                    return Err(CodegenError::BsCursorEscape(blk.id));
                }
            }
            if i + 1 == blk.insts.len() && is_bs_guard_block(blk) {
                fail = Some(st.clone());
            }
            if let Some(q) = q
                && let Some(c) = st.cursors.get_mut(&q)
            {
                match inst.op {
                    IrOp::BsGetPosition { .. } => {
                        if let (Some(d), Some(dst)) = (c.delta, inst.dst) {
                            st.positions.insert(dst, (q, d));
                        }
                    }
                    IrOp::BsSetPosition { pos, .. } => {
                        c.dirty = true;
                        c.delta = st
                            .positions
                            .get(&pos)
                            .filter(|&&(pq, _)| pq == q)
                            .map(|&(_, d)| d);
                    }
                    ref op if moves_cursor(op) => {
                        c.dirty = true;
                        c.delta = c.delta.zip(const_advance(op)).map(|(d, k)| d + k);
                    }
                    _ => {}
                }
            }
            let reexec = match inst.op {
                IrOp::Reexec(r) => Some(r),
                _ => None,
            };
            out.push(inst);
            if let Some(r) = reexec {
                st.epoch = Some(r);
                st.positions.clear();
                let mut at = st.clone();
                for (&q, c) in &mut at.cursors {
                    c.exact = self.member_in(r, q).is_none() || !c.dirty;
                    c.delta = Some(0);
                }
                stop_at = (out.len(), at);
                let keys: Vec<ValueId> = st.cursors.keys().copied().collect();
                for q in keys {
                    let held = self.member_in(r, q);
                    let c = st.cursors.get_mut(&q).expect("tracked cursor");
                    if let Some(ctx) = held
                        && c.dirty
                        && self.eager.contains(&(r, q))
                    {
                        out.push(commit(ctx, q, pc_of(i)));
                        c.dirty = false;
                    }
                    c.exact = held.is_none() || !c.dirty;
                    c.delta = Some(0);
                }
                if i == 0 && leading_reexec {
                    push_loads(&mut out, &mut st, &plan.start);
                }
            }
            if let Some(loads) = plan.after.get(&i) {
                push_loads(&mut out, &mut st, loads);
            }
        }
        if stopped {
            return Ok((None, out));
        }
        // A `GuardFailBranch` block has two successors: a commit there is never exact, so
        // `end_commits` refuses it.
        for (c, q) in self.end_commits(b, &st)? {
            let cur = st.cursors.get_mut(&q).expect("tracked cursor");
            cur.dirty = false;
            cur.exact = cur.delta == Some(0);
            out.push(commit(c, q, pc_of(blk.insts.len().saturating_sub(1))));
        }
        // A jump into a loop head may exit at its end: the entry edge tests the loop's typed phis
        // and leaves to the preheader's point (`LoopPlan::entry_reexec`).
        let term_exit = match blk.term {
            _ if !is_covered_terminator(blk) => st.epoch,
            Terminator::Jump(t) if self.ir.blocks[t.index()].is_loop_header => {
                blk.insts.iter().find_map(|i| match i.op {
                    IrOp::Reexec(r) => Some(r),
                    _ => None,
                })
            }
            ref term => term.reexec_ref(),
        };
        if let Some(r) = term_exit {
            self.exit(r, &st, (b, out.len()), sink);
        }
        Ok((Some(BlockOut { out: st, fail }), out))
    }
}

fn load(ctx: ValueId, cursor: ValueId, baseline_pc: u32) -> IrInst {
    IrInst {
        dst: Some(cursor),
        op: IrOp::BsCursorLoad { ctx },
        baseline_pc,
    }
}

fn commit(ctx: ValueId, cursor: ValueId, baseline_pc: u32) -> IrInst {
    IrInst {
        dst: None,
        op: IrOp::BsCursorCommit { ctx, cursor },
        baseline_pc,
    }
}

/// Returns `ir` with a cursor for every match context its binary-matching ops read (see the
/// module documentation), or `ir` unchanged when it has none, with the write-backs of its exits.
pub(crate) fn insert_cursors(ir: &FunctionIr) -> Result<(FunctionIr, CursorExits), CodegenError> {
    let nb = ir.blocks.len();
    let mut tracked: HashSet<ValueId> = HashSet::new();
    for blk in &ir.blocks {
        for inst in &blk.insts {
            if let Some(c) = bs_ctx(&inst.op) {
                tracked.insert(c);
            }
        }
    }
    if tracked.is_empty() {
        return Ok((ir.clone(), CursorExits::default()));
    }

    // A context phi merges contexts: each input gets a cursor too, merged by a cursor phi. A
    // constant input is never a context (the builder's value of a register on a path that
    // does not return, such as one through `erlang:error/3`): it has no cursor.
    let consts: HashSet<ValueId> = ir.consts.iter().map(|&(v, _)| v).collect();
    let mut closed = false;
    while !closed {
        closed = true;
        for blk in &ir.blocks {
            for phi in &blk.phis {
                if tracked.contains(&phi.dst) {
                    for &(_, v) in &phi.inputs {
                        if !consts.contains(&v) {
                            closed &= !tracked.insert(v);
                        }
                    }
                }
            }
        }
    }

    let mut defs: HashMap<ValueId, Def> = HashMap::new();
    for &(_, v) in &ir.params {
        defs.insert(v, Def::Param);
    }
    for (b, blk) in ir.blocks.iter().enumerate() {
        for (k, phi) in blk.phis.iter().enumerate() {
            defs.insert(phi.dst, Def::Phi(b, k));
        }
        for (i, inst) in blk.insts.iter().enumerate() {
            if let Some(d) = inst.dst {
                defs.insert(d, Def::Inst(b, i));
            }
        }
    }
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); nb];
    for (b, blk) in ir.blocks.iter().enumerate() {
        blk.term.for_each_succ(|s| preds[s.index()].push(b));
    }

    // A phi that only carries a root does not expose the match position. The collector
    // relocates the context without reading its position (erl_gc.c, erl_sub_bits_update_moved
    // in erl_bits.h, OTP-29.1.1). Follow observable uses through phi inputs instead.
    let mut uses = Vec::new();
    for blk in &ir.blocks {
        for inst in &blk.insts {
            if !matches!(inst.op, IrOp::TestHeap { .. }) {
                inst.op.for_each_use(|v| uses.push(v));
            }
        }
        blk.term.for_each_use(|v| uses.push(v));
    }
    uses.extend(
        ir.reexecs
            .iter()
            .flat_map(|r| r.regs.iter().map(|&(_, v)| v)),
    );
    let mut position_users = HashSet::new();
    while let Some(v) = uses.pop() {
        if let Some(&Def::Phi(b, k)) = defs.get(&v)
            && position_users.insert(v)
        {
            uses.extend(ir.blocks[b].phis[k].inputs.iter().map(|&(_, v)| v));
        }
    }

    let mut values = ir.values.clone();
    let new_cursor = |values: &mut Vec<ValueInfo>| {
        let id = ValueId(u32::try_from(values.len()).expect("value count"));
        values.push(ValueInfo {
            kind: ValueKind::Tagged,
            type_index: 0,
            ty: TypeFact::ANY,
        });
        id
    };

    // Cursors, in block order (reverse postorder: a context is defined before its uses).
    let mut cursor: HashMap<ValueId, ValueId> = HashMap::new();
    let mut plans: Vec<BlockPlan> = vec![BlockPlan::default(); nb];
    let mut ctx_phis: Vec<(usize, usize, ValueId)> = Vec::new();
    let mut order: Vec<ValueId> = tracked.iter().copied().collect();
    order.sort_unstable_by_key(|v| match defs.get(v) {
        Some(Def::Param) | None => (0, 0, v.0),
        Some(Def::Phi(b, _)) => (*b + 1, 0, v.0),
        Some(Def::Inst(b, i)) => (*b + 1, *i + 1, v.0),
    });
    for c in order {
        match defs.get(&c).copied() {
            Some(Def::Param) => {
                let q = new_cursor(&mut values);
                let pc = ir.blocks[ir.entry.index()]
                    .insts
                    .first()
                    .map_or(0, |i| i.baseline_pc);
                plans[ir.entry.index()].start.push(load(c, q, pc));
                cursor.insert(c, q);
            }
            Some(Def::Phi(b, k)) => {
                let q = new_cursor(&mut values);
                ctx_phis.push((b, k, q));
                cursor.insert(c, q);
            }
            Some(Def::Inst(b, i)) => {
                let blk = &ir.blocks[b];
                let inst = &blk.insts[i];
                if let IrOp::BsStartMatch { src, .. } = inst.op
                    && let Some(&q) = cursor.get(&src)
                {
                    // A context matched again is the same object (erts reuses it): it keeps
                    // its cursor. Only a value that is a context on every path may share it.
                    if ir.values[src.index()].kind != ValueKind::MatchCtx {
                        return Err(CodegenError::BsCursorEscape(blk.id));
                    }
                    cursor.insert(c, q);
                    continue;
                }
                let q = new_cursor(&mut values);
                let l = load(c, q, inst.baseline_pc);
                match blk.term {
                    Terminator::GuardFailBranch { ok_bb, .. } if i + 1 == blk.insts.len() => {
                        // Defined by the block's guard op: loaded where its success path starts.
                        if preds[ok_bb.index()].len() != 1 {
                            return Err(CodegenError::BsCursorEscape(blk.id));
                        }
                        plans[ok_bb.index()].start.push(l);
                    }
                    _ => plans[b].after.entry(i).or_default().push(l),
                }
                cursor.insert(c, q);
            }
            None => return Err(CodegenError::UnassignedValue(c)),
        }
    }

    // Cursor phis beside context phis, merging the cursors of the incoming contexts. The
    // cursor of a constant input is the constant itself: no op reads a position there.
    for &(b, k, q) in &ctx_phis {
        let phi = &ir.blocks[b].phis[k];
        let inputs = phi
            .inputs
            .iter()
            .map(|&(p, v)| (p, cursor.get(&v).copied().unwrap_or(v)))
            .collect();
        plans[b].phis.push(Phi {
            dst: q,
            reg: None,
            inputs,
        });
    }

    let mut members: HashMap<ValueId, SmallVec<[ValueId; 2]>> = HashMap::new();
    let mut by_ctx: Vec<(ValueId, ValueId)> = cursor.iter().map(|(&c, &q)| (c, q)).collect();
    by_ctx.sort_unstable();
    for (c, q) in by_ctx {
        members.entry(q).or_default().push(c);
    }
    let mut def_block: HashMap<ValueId, usize> = HashMap::new();
    for (b, plan) in plans.iter().enumerate() {
        let loads = plan.start.iter().chain(plan.after.values().flatten());
        for q in loads
            .filter_map(|l| l.dst)
            .chain(plan.phis.iter().map(|p| p.dst))
        {
            def_block.insert(q, b);
        }
    }
    let mut pass = Pass {
        ir,
        cursor,
        members,
        preds,
        def_block,
        position_users,
        idom: ir.dominators(),
        eager: HashSet::new(),
    };

    // Run the blocks forward to a fixpoint; then once more to rebuild them, and again with
    // every point an exit forced to commit eagerly, until no exit forces another.
    loop {
        let mut outs: Vec<Option<BlockOut>> = vec![None; nb];
        let mut ins: Vec<Option<State>> = vec![None; nb];
        let mut changed = true;
        while changed {
            changed = false;
            for b in 0..nb {
                let mut scratch = HashSet::new();
                let Some(entry) = pass.entry_state(b, &plans[b], &outs, &mut scratch) else {
                    continue;
                };
                if ins[b].as_ref() == Some(&entry) {
                    continue;
                }
                let (out, _) = pass.run_block(b, &plans[b], entry.clone(), &mut Sink::default())?;
                ins[b] = Some(entry);
                outs[b] = out;
                changed = true;
            }
        }
        let mut sink = Sink::default();
        let mut out = ir.clone();
        out.values = values.clone();
        for (b, (plan, blk)) in plans.iter().zip(&mut out.blocks).enumerate() {
            let entry = pass
                .entry_state(b, plan, &outs, &mut sink.forced)
                .unwrap_or_default();
            let (_, insts) = pass.run_block(b, plan, entry, &mut sink)?;
            blk.insts = insts;
            blk.phis.extend(plan.phis.iter().cloned());
        }
        if sink.forced.is_subset(&pass.eager) {
            return Ok((out, sink.exits));
        }
        pass.eager.extend(sink.forced);
    }
}
/// Whether `blk` ends in a binary-matching guard op (`GuardFailBranch`): both of its edges are
/// taken in the region, as `emit_i_bs_match_test_heap` branches to its fail label.
pub(crate) fn is_bs_guard_block(blk: &arinsal_opt_ir::Block) -> bool {
    matches!(blk.term, Terminator::GuardFailBranch { .. })
        && blk
            .insts
            .last()
            .is_some_and(|i| bs_ctx(&i.op).is_some() || matches!(i.op, IrOp::BsStartMatch { .. }))
}
