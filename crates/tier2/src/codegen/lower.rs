//! Lowering of a [`FunctionIr`] into native code via [`arinsal_beamasm::tier2_core`] and
//! [`arinsal_beamasm::tier2_exit`].
// Anchors: erts/emulator/beam/jit/x86/instr_common.cpp, instr_select.cpp, instr_arith.cpp;
// V8 `maglev-ir.cc` (CheckedSmiUntag: a checked value stays known for the dominated graph);
// V8 `maglev-code-generator.cc` (eager deopt stubs per ReexecPoint).

use super::bs_cursor::{bs_ctx, insert_cursors, moves_cursor};
use super::bs_peel::peel_loop_start_match;
use super::bs_position::sink_positions;
use super::heap::HeapPlan;
use super::homes::{
    HomePlan, ValueLoc, for_each_covered_succ, has_fail_edge, heap_bytes, is_covered_terminator,
    is_opaque_op, opaque_after_point, reg_to_home,
};
use super::lower_bs;
use super::{BaselineSmall, CodegenError, CodegenStats};
use crate::facts::{
    BlockFacts, FactStats, IdSet, TestOutcome, eval_op_result, eval_test, narrow_switch_default,
    narrow_test, switch_case_fact, try_fold_switch,
};
use crate::image::ImageOp;
use crate::install_rule::{PathEnd, PathRecords, PathVerdict};
use crate::regalloc::{RegAlloc, RegAllocStats};
use crate::self_loop::{LoopPlan, Rotation};
use arinsal_beamasm::BeamModuleAssembler;
use arinsal_beamasm::common::args::{ArgExport, ArgLabel, ArgVal};
use arinsal_beamasm::tier2_bif::TIER2_ELEMENT_CLOBBER;
use arinsal_beamasm::tier2_core::Label;
use arinsal_beamasm::tier2_core::{
    TIER2_MUL_ADD_CLOBBER, Tier2ArithBadarith, Tier2Clobber, Tier2EmitStats, Tier2Fact, Tier2Home,
    Tier2IntOp, Tier2IntUnaryOp, Tier2Loc, Tier2Operand, Tier2Test, tier2_int_arith_clobber,
    tier2_known_small, tier2_min_max_clobber, tier2_shift_limit, tier2_test_clobber,
};
use arinsal_beamasm::tier2_exit::{
    Tier2CursorCommit, Tier2ElidedFrames, Tier2EntryTargets, Tier2ExitState, Tier2FrameCounts,
};
use arinsal_opt_ir::{
    ArithOp, BlockId, Const, ExitReason, FunctionIr, IntRange, IrOp, MAX_TUPLE_ARITY, PureBifOp,
    ReexecId, SwitchDefault, SwitchKind, Terminator, TestOp, TypeFact, UnaryArithOp, ValueId,
    type_bits,
};
use arinsal_tier2_rt::{PcMapEntry, Speculation, TrapCounters};
use smallvec::SmallVec;
use std::collections::HashMap;

/// Whether `op` is lowered by [`lower_bs`]: a binary-matching op or a cursor op.
fn is_bs_lowered(op: &IrOp) -> bool {
    bs_ctx(op).is_some()
        || matches!(
            op,
            IrOp::BsStartMatch { .. } | IrOp::BsCursorLoad { .. } | IrOp::BsCursorCommit { .. }
        )
}

/// Converts a [`TypeFact`] into the compact [`Tier2Fact`] consumed by `tier2_core`.
pub(crate) fn to_tier2_fact(tf: TypeFact) -> Tier2Fact {
    let exact_tuple_arity = if tf.bits == type_bits::TUPLE && tf.tuple.exact {
        Some(tf.tuple.arity)
    } else {
        None
    };
    Tier2Fact {
        union_bits: tf.bits,
        min: tf.int_range.min,
        max: tf.int_range.max,
        exact_tuple_arity,
    }
}

/// Converts an IR [`TestOp`] into the matching [`Tier2Test`] for `tier2_core`.
pub(crate) fn to_tier2_test(test: TestOp) -> Tier2Test {
    match test {
        TestOp::IsSmall => Tier2Test::IsSmall,
        TestOp::IsInteger => Tier2Test::IsInteger,
        TestOp::IsFloat => Tier2Test::IsFloat,
        TestOp::IsNumber => Tier2Test::IsNumber,
        TestOp::IsAtom => Tier2Test::IsAtom,
        TestOp::IsPid => Tier2Test::IsPid,
        TestOp::IsReference => Tier2Test::IsReference,
        TestOp::IsPort => Tier2Test::IsPort,
        TestOp::IsNil => Tier2Test::IsNil,
        TestOp::IsBinary => Tier2Test::IsBinary,
        TestOp::IsBitstr => Tier2Test::IsBitstr,
        TestOp::IsList => Tier2Test::IsList,
        TestOp::IsNonemptyList => Tier2Test::IsNonemptyList,
        TestOp::IsTuple => Tier2Test::IsTuple,
        TestOp::IsBoolean => Tier2Test::IsBoolean,
        TestOp::IsFunction => Tier2Test::IsFunction,
        TestOp::IsFunction2 => Tier2Test::IsFunction2,
        TestOp::IsMap => Tier2Test::IsMap,
        TestOp::IsTupleOfArity(n) => Tier2Test::IsTupleOfArity(n),
        TestOp::TestArity(n) => Tier2Test::TestArity(n),
        TestOp::IsTaggedTuple { arity, tag } => Tier2Test::IsTaggedTuple { arity, tag },
        TestOp::IsLt => Tier2Test::IsLt,
        TestOp::IsGe => Tier2Test::IsGe,
        TestOp::IsEq => Tier2Test::IsEq,
        TestOp::IsNe => Tier2Test::IsNe,
        TestOp::IsEqExact => Tier2Test::IsEqExact,
        TestOp::IsNeExact => Tier2Test::IsNeExact,
        TestOp::IsIntInRange { min, max } => Tier2Test::IsIntInRange { min, max },
        TestOp::IsIntGe { min } => Tier2Test::IsIntGe { min },
        TestOp::IsSelfExport { export } => Tier2Test::IsSelfExport { export },
    }
}

pub(super) struct EdgeTrampoline {
    label: Label,
    moves: Vec<(Tier2Loc, Tier2Operand)>,
    /// Pending heap bytes the edge adds to `HTOP`.
    commit: i32,
    target: Label,
}

enum BadarithStubKind {
    Binary {
        op: Tier2IntOp,
        lhs: Tier2Operand,
        rhs: Tier2Operand,
    },
    Unary {
        op: Tier2IntUnaryOp,
        src: Tier2Operand,
    },
}

struct BadarithStub {
    /// Optional non-small dispatch label (absent for static non-number raises).
    non_small: Option<Label>,
    raise: Label,
    exit: Label,
    pending_heap: i32,
    baseline_pc: u32,
    kind: BadarithStubKind,
}

fn record_pc_entry(entries: &mut Vec<PcMapEntry>, offset: usize, baseline_pc: u32) {
    if baseline_pc == 0 {
        return;
    }
    let region_offset = offset as u32;
    if let Some(last) = entries.last_mut() {
        if last.region_offset == region_offset {
            last.baseline_offset = baseline_pc;
            return;
        }
        if last.baseline_offset == baseline_pc {
            return;
        }
    }
    entries.push(PcMapEntry {
        region_offset,
        baseline_offset: baseline_pc,
    });
}

fn binary_arith_always_badarith(op: ArithOp, lf: TypeFact, rf: TypeFact) -> bool {
    let valid = match op {
        ArithOp::Add | ArithOp::Sub | ArithOp::Mul | ArithOp::Div => type_bits::NUMBER,
        ArithOp::IntDiv
        | ArithOp::Rem
        | ArithOp::Band
        | ArithOp::Bor
        | ArithOp::Bxor
        | ArithOp::Bsl
        | ArithOp::Bsr => type_bits::INTEGER,
    };
    (lf.bits & valid == 0) || (rf.bits & valid == 0)
}

fn unary_arith_always_badarith(op: UnaryArithOp, sf: TypeFact) -> bool {
    let valid = match op {
        UnaryArithOp::Neg => type_bits::NUMBER,
        UnaryArithOp::Bnot => type_bits::INTEGER,
    };
    sf.bits & valid == 0
}

/// The out-of-line exit stubs of a region, one per distinct (re-execution point, register
/// snapshot, trap): exits that leave with the same values in the same places share a stub.
pub(super) struct ExitStubs {
    stubs: Vec<ExitStub>,
    /// The stubs of each re-execution point.
    of_point: HashMap<ReexecId, SmallVec<[usize; 2]>>,
    /// The `(block, instruction index)` whose exits are being emitted: the match positions an exit
    /// writes back depend on it.
    site: (usize, usize),
    /// The value registers the exits of `site` asked for so far read: baseline slots, and the
    /// contexts and cursors of match positions. The operation at `site` leaves them alone until
    /// its last exit.
    reads: SmallVec<[arinsal_beamasm::tier2_core::Tier2Reg; 6]>,
}

/// The out-of-line path of a heap test whose baseline state is complete: the collection the
/// baseline `test_heap` runs, from the same roots, with its own need and `Live`.
struct GcStub {
    label: Label,
    /// Baseline offset of the `test_heap`: the region PC map resolves the stub's call to it.
    baseline_pc: u32,
    /// The baseline's `X0..live-1` written back from where the region holds them.
    spill: Vec<(Tier2Loc, Tier2Operand)>,
    /// Words the baseline test asks for, and its `Live`.
    words: u32,
    live: u16,
    /// When the inline test asked for more than `words` (it covers later tests of the
    /// span): the exit taken when `words` alone fit, where the baseline runs the span's tests.
    fits_exit: Option<Label>,
    /// The roots back where the region code after the test reads them.
    reload: Vec<(Tier2Loc, Tier2Operand)>,
    resume: Label,
}

/// One exit stub: its re-execution point, the `(baseline slot, value location)` snapshot and
/// the match positions it writes back, its label, and its kind.
type ExitStub = (
    ReexecId,
    Vec<(Tier2Home, Tier2Operand)>,
    Vec<Tier2CursorCommit>,
    Label,
    StubKind,
);

/// What an exit stub counts.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StubKind {
    /// A planned exit: counts the elided frames it rebuilds.
    Planned,
    /// A trap: bumps its point's trap counter, and counts the frames it rebuilds.
    Trap,
}

impl ExitStubs {
    fn new() -> Self {
        Self {
            stubs: Vec::new(),
            of_point: HashMap::new(),
            site: (0, 0),
            reads: SmallVec::new(),
        }
    }

    /// Starts the emission of the operation at `site`.
    fn begin(&mut self, site: (usize, usize)) {
        self.site = site;
        self.reads.clear();
    }

    /// Whether an exit of the current operation reads the register `r`.
    fn reads(&self, r: arinsal_beamasm::tier2_core::Tier2Reg) -> bool {
        self.reads.contains(&r)
    }

    /// The stub label of a planned exit to `r` from the allocator's current state: a reduction
    /// or heap check, an uncovered operation, a raise.
    pub(super) fn label(
        &mut self,
        ba: &mut BeamModuleAssembler,
        ra: &RegAlloc<'_>,
        r: ReexecId,
    ) -> Label {
        self.stub(ba, ra, r, StubKind::Planned)
    }

    /// The stub label of a trap to `r` from the allocator's current state: the exit of a failed
    /// test the region speculated on (a typed loop head's entry test, a guard, a small operand or
    /// result). It counts against the region's trap limit.
    fn trap(&mut self, ba: &mut BeamModuleAssembler, ra: &RegAlloc<'_>, r: ReexecId) -> Label {
        self.stub(ba, ra, r, StubKind::Trap)
    }

    fn stub(
        &mut self,
        ba: &mut BeamModuleAssembler,
        ra: &RegAlloc<'_>,
        r: ReexecId,
        kind: StubKind,
    ) -> Label {
        let slots = ra.exit_state(r);
        let cursors = ra.exit_cursors(self.site, r);
        let sources = slots.iter().map(|&(_, src)| src);
        self.reads.extend(
            sources
                .chain(cursors.iter().flat_map(|c| [c.ctx, c.cursor]))
                .filter_map(|src| match src {
                    Tier2Operand::Reg(g) => Some(g),
                    _ => None,
                }),
        );
        let of_point = self.of_point.entry(r).or_default();
        if let Some(&(_, _, _, l, _)) = of_point
            .iter()
            .map(|&k| &self.stubs[k])
            .find(|(_, ss, sc, _, sk)| *ss == slots && *sc == cursors && *sk == kind)
        {
            return l;
        }
        let l = ba.tier2_new_label();
        of_point.push(self.stubs.len());
        self.stubs.push((r, slots, cursors, l, kind));
        l
    }
}

/// The small-integer interval a value can hold given `tf`, or `None` when no small integer
/// is possible (the operation always exits).
fn small_range(tf: TypeFact) -> Option<IntRange> {
    if tf.bits & type_bits::INTEGER == 0 {
        return None;
    }
    tf.int_range.meet(IntRange::SMALL)
}

/// Result interval of a small-integer `op` whose operands lie in `l` and `r`, as the region runs
/// it: a `bsl` leaves for a count it does not shift by ([`shift_count_range`]) before it shifts.
fn region_range(op: ArithOp, lhs: TypeFact, l: IntRange, r: IntRange) -> IntRange {
    match op {
        ArithOp::Bsl => l.bsl(shift_count_range(lhs, r)),
        _ => arith_range(op, l, r),
    }
}

/// The counts in `r` by which the region shifts `lhs` to the left; `r` where it always leaves.
fn shift_count_range(lhs: TypeFact, r: IntRange) -> IntRange {
    let limit = tier2_known_small(to_tier2_fact(lhs)).map_or(63, tier2_shift_limit);
    let counts = IntRange {
        min: Some(0),
        max: Some(limit),
    };
    r.meet(counts).unwrap_or(r)
}

/// Result interval of a small-integer `op` whose operands lie in `l` and `r`.
fn arith_range(op: ArithOp, l: IntRange, r: IntRange) -> IntRange {
    match op {
        ArithOp::Add => l.bounds_add(r),
        ArithOp::Sub => l.bounds_sub(r),
        ArithOp::Mul => l.bounds_mul(r),
        ArithOp::IntDiv => l.int_div(r),
        ArithOp::Rem => l.bounds_rem(r),
        ArithOp::Band => l.band(r),
        ArithOp::Bor => l.bor(r),
        ArithOp::Bxor => l.bxor(r),
        ArithOp::Bsl => l.bsl(r),
        ArithOp::Bsr => l.bsr(r),
        ArithOp::Div => IntRange::ANY,
    }
}

fn to_tier2_int_op(op: ArithOp) -> Tier2IntOp {
    match op {
        ArithOp::Add => Tier2IntOp::Add,
        ArithOp::Sub => Tier2IntOp::Sub,
        ArithOp::Mul => Tier2IntOp::Mul,
        ArithOp::IntDiv => Tier2IntOp::IntDiv,
        ArithOp::Rem => Tier2IntOp::Rem,
        ArithOp::Band => Tier2IntOp::Band,
        ArithOp::Bor => Tier2IntOp::Bor,
        ArithOp::Bxor => Tier2IntOp::Bxor,
        ArithOp::Bsl => Tier2IntOp::Bsl,
        ArithOp::Bsr => Tier2IntOp::Bsr,
        ArithOp::Div => unreachable!("`/` is not a small-integer op"),
    }
}

/// Facts known on entry to a block from its already-emitted covered predecessors: the join of
/// the facts on every incoming edge (a value proved small by a region tag test on every path
/// stays small), or nothing when a predecessor is not emitted yet (a loop back edge). An
/// emitted predecessor that recorded no edge into the block never takes it (its branch was
/// decided the other way, or its path exits first), so it adds nothing to the join.
pub(crate) fn incoming_facts(
    plan: &HomePlan,
    b: usize,
    edge_facts: &HashMap<(usize, usize), (BlockFacts, IdSet)>,
    done: &[bool],
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
) -> (BlockFacts, IdSet) {
    // The function entry is an implicit predecessor of the entry block.
    if plan.entry == b {
        return (BlockFacts::default(), IdSet::default());
    }
    let preds = &plan.preds[b];
    let mut acc: Option<(BlockFacts, IdSet)> = None;
    for p in preds {
        let Some((f, spec)) = edge_facts.get(&(p.index(), b)) else {
            if done[p.index()] {
                continue;
            }
            return (BlockFacts::default(), IdSet::default());
        };
        acc = Some(match acc {
            None => (f.clone(), spec.clone()),
            Some((af, aspec)) => (af.join(f, base_ty), aspec.intersect(spec)),
        });
    }
    acc.unwrap_or_default()
}

/// The reachable blocks in reverse postorder, so that every predecessor over a forward edge is
/// emitted (and has recorded its edge facts) before its successor. The depth-first walk visits
/// successors last to first, so a block's first successor (the success path of a test, which
/// BEAM code falls through to, as BeamAsm emits it) follows it whenever it has no other
/// unemitted predecessor, and the branch to it is elided.
pub(crate) fn emission_order(ir: &FunctionIr, plan: &HomePlan) -> Vec<usize> {
    let nb = ir.blocks.len();
    let succs = |b: usize| {
        let mut out: Vec<usize> = Vec::new();
        let blk = &ir.blocks[b];
        if plan.block_stop[b].is_none() && is_covered_terminator(blk) {
            for_each_covered_succ(blk, |s| out.push(s.index()));
        }
        out
    };
    let mut seen = vec![false; nb];
    let mut post = Vec::with_capacity(nb);
    // (block, successors still to visit): popped from the back, so the first successor last.
    let mut stack: Vec<(usize, Vec<usize>)> = vec![(plan.entry, succs(plan.entry))];
    seen[plan.entry] = true;
    while let Some((b, pending)) = stack.last_mut() {
        if let Some(s) = pending.pop() {
            if !seen[s] {
                seen[s] = true;
                stack.push((s, succs(s)));
            }
        } else {
            post.push(*b);
            stack.pop();
        }
    }
    post.reverse();
    debug_assert!(post.iter().all(|&b| plan.reachable[b]));
    debug_assert_eq!(post.len(), plan.reachable.iter().filter(|&&r| r).count());
    post
}

/// The facts on each covered edge out of `blk` when its terminator runs with `cur`, as the
/// emitted terminator takes them: a decided branch takes one side, a switch passes `cur` to
/// every target.
pub(crate) fn term_edge_facts(
    blk: &arinsal_opt_ir::Block,
    cur: &BlockFacts,
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
) -> SmallVec<[(usize, BlockFacts); 2]> {
    let mut out = SmallVec::new();
    match &blk.term {
        Terminator::Jump(t) => out.push((t.index(), cur.clone())),
        Terminator::GuardFailBranch { ok_bb, fail_bb } => {
            out.push((ok_bb.index(), cur.clone()));
            if has_fail_edge(blk) {
                out.push((fail_bb.index(), cur.clone()));
            }
        }
        Terminator::Branch {
            test,
            args,
            then_bb,
            else_bb,
        } => match eval_test(*test, args, cur, base_ty) {
            TestOutcome::AlwaysTrue => out.push((then_bb.index(), cur.clone())),
            TestOutcome::AlwaysFalse => out.push((else_bb.index(), cur.clone())),
            // Both sides reaching one block are one edge of the map: it gets the join of the two
            // narrowings, as the facts fixpoint records it.
            TestOutcome::Unknown if then_bb == else_bb => {
                let (then_f, else_f) = narrow_test(*test, args, cur, base_ty);
                out.push((then_bb.index(), then_f.join(&else_f, base_ty)));
            }
            TestOutcome::Unknown => {
                let (then_f, else_f) = narrow_test(*test, args, cur, base_ty);
                out.push((then_bb.index(), then_f));
                out.push((else_bb.index(), else_f));
            }
        },
        // An arm has the value of its case and the default none of the cases' values. Arms that
        // reach one block are one edge of the map: it gets the join.
        Terminator::Switch {
            src,
            kind,
            cases,
            default,
        } => {
            let mut push = |to: BlockId, arm: BlockFacts| match out
                .iter_mut()
                .find(|(t, _): &&mut (usize, BlockFacts)| *t == to.index())
            {
                Some((_, joined)) => *joined = joined.join(&arm, base_ty),
                None => out.push((to.index(), arm)),
            };
            for &(c, t) in cases.iter() {
                let case = switch_case_fact(*kind, c);
                let mut arm = cur.clone();
                if !cur.get(*src, base_ty).meet(case).is_none() {
                    arm.narrow(*src, case, base_ty);
                }
                push(t, arm);
            }
            if let SwitchDefault::Block(t) = *default {
                push(t, narrow_switch_default(*src, *kind, cases, cur, base_ty));
            }
        }
        _ => {}
    }
    out
}

/// The facts on each covered edge out of block `b` as emission records them: its entry facts
/// (`entry`, else the join over the recorded `edges` into it from the `done` blocks), narrowed by its static facts,
/// through [`facts_after`] for each covered instruction and [`term_edge_facts`]. `None` when
/// no path through `b` reaches a covered terminator (an exit ends it). `visit` sees each
/// instruction with the facts before it.
pub(crate) fn block_out_facts(
    ir: &FunctionIr,
    plan: &HomePlan,
    b: usize,
    edges: &HashMap<(usize, usize), (BlockFacts, IdSet)>,
    done: &[bool],
    entry: Option<&BlockFacts>,
    visit: &mut impl FnMut(&arinsal_opt_ir::IrInst, &BlockFacts),
) -> Option<SmallVec<[(usize, BlockFacts); 2]>> {
    let base_ty = |id: ValueId| ir.values[id.index()].ty;
    let blk = &ir.blocks[b];
    let mut cur = match entry {
        Some(f) => f.clone(),
        None => incoming_facts(plan, b, edges, done, base_ty).0,
    };
    for &(v, tf) in &blk.facts {
        cur.narrow(v, tf, base_ty);
    }
    let mut spec = IdSet::default();
    for inst in &blk.insts[..plan.block_stop[b].unwrap_or(blk.insts.len())] {
        visit(inst, &cur);
        if !facts_after(inst, &mut cur, &mut spec, base_ty) {
            return None;
        }
    }
    if plan.block_stop[b].is_some() || !is_covered_terminator(blk) {
        return None;
    }
    Some(term_edge_facts(blk, &cur, base_ty))
}

/// The highest X slot any value's home or any re-execution point names.
fn max_x_slot(ir: &FunctionIr, plan: &HomePlan) -> u32 {
    let homes = plan.locs.iter().filter_map(|l| match l {
        Some(ValueLoc::Home(Tier2Home::X(x))) => Some(*x),
        _ => None,
    });
    let points = ir
        .reexecs
        .iter()
        .flat_map(|r| &r.regs)
        .filter(|&&(reg, _)| reg < arinsal_opt_ir::Y0)
        .map(|&(reg, _)| u32::from(reg));
    // A tail call writes its arguments to `X0..` before the frames are rebuilt.
    let tail_args = ir.blocks.iter().filter_map(|b| match &b.term {
        Terminator::TailCallLocal { args, .. } | Terminator::TailCallExt { args, .. } => {
            u32::try_from(args.len()).ok()?.checked_sub(1)
        }
        _ => None,
    });
    homes.chain(points).chain(tail_args).max().unwrap_or(0)
}

/// What lowering a region produces besides its code: statistics, the PC map, the return loops'
/// resume points with the continuation offset each stands for, and the trap counters the code
/// writes, which live as long as it does.
pub type LoweredRegion = (
    CodegenStats,
    Vec<PcMapEntry>,
    Vec<(Label, u32)>,
    TrapCounters,
);

/// Lowers `ir` into `ba` (without finalizing/relocating). `image_ops` are the function's replayed
/// instructions, which opaque instructions are emitted from ([`super::homes::is_opaque_op`]).
#[allow(clippy::too_many_arguments)]
#[inline(never)]
pub fn emit_ir_into_assembler(
    ba: &mut BeamModuleAssembler,
    ir: &FunctionIr,
    targets: Tier2EntryTargets,
    code_hdr: usize,
    installed_labels: &HashMap<u32, usize>,
    build_stats: FactStats,
    baseline_small: &HashMap<u32, BaselineSmall>,
    image_ops: &[ImageOp],
    speculation: Speculation,
) -> Result<LoweredRegion, CodegenError> {
    // The binary-matching ops keep their contexts' positions in cursors. A loop over a binary
    // starts its match on the entry edges, so its cursor is a loop value.
    // Each pass's output is lowered as it stands: an IR a pass left malformed is rejected.
    let started = peel_loop_start_match(ir);
    started.verify().map_err(CodegenError::BrokenIr)?;
    let (peeled, bs_positions_dropped) = sink_positions(&started);
    peeled.verify().map_err(CodegenError::BrokenIr)?;
    let (with_cursors, cursor_exits) = insert_cursors(&peeled)?;
    with_cursors.verify().map_err(CodegenError::BrokenIr)?;
    let ir = &with_cursors;
    // One counter per point of the code emitted: the passes above add points.
    let trap = TrapCounters::new(ir.reexecs.len());
    let plan = HomePlan::build_with_cursor_exits(ir, cursor_exits)?;
    let heap = HeapPlan::build(ir, &plan)?;
    // A loop that builds a list front to back keeps its entry's heap top in the X slot above every
    // register the function's state names.
    let elided = ir.cons_loop.map(|c| Tier2ElidedFrames {
        base_slot: 1 + max_x_slot(ir, &plan),
        return_address: code_hdr + c.return_pc as usize,
        counts: Tier2FrameCounts {
            kept: trap.frames_kept_addr(),
            rebuilt: trap.frames_rebuilt_addr(),
        },
    });
    // A region raises `badarith` itself only where its stack is erts' stack: inside a loop that
    // builds a list, erts has the elided frames there, so the exit rebuilds them and the
    // baseline raises.
    let direct_raises = elided.is_none();
    let nb = ir.blocks.len();
    let mut ra = RegAlloc::new(ir, &plan);
    let lp = LoopPlan::build(ir, &plan, speculation);
    // The self loop's back edges re-run its head when that leaves the loop body on the taken side
    // of the branch.
    let rotated_head = lp.as_ref().and_then(|lp| {
        let Terminator::Branch { test, .. } = ir.blocks[lp.head].term else {
            return None;
        };
        match lp.rotation? {
            Rotation::Else => Some(lp.head),
            Rotation::Then => to_tier2_test(test).has_pass_form().then_some(lp.head),
        }
    });

    // What each emitted block removes and how it ends, for the install rule.
    let mut paths = PathRecords::new(nb);
    // Every entry runs the linked prologue's `jmp rel32` on top of the `jmp short` the baseline
    // prologue also runs, and the trap limit's entry count.
    paths.entry_added = ba.emit_tier2_ir_entry(ArgLabel::new(ir.entry_label), targets);
    paths.entry_added += ba.emit_tier2_trap_count(trap.entries_addr());
    debug_assert_eq!(paths.entry_added, super::REGION_ENTRY_ADDED);

    let block_labels: Vec<Label> = (0..nb).map(|_| ba.tier2_new_label()).collect();
    let mut exits = ExitStubs::new();

    let emitted_order = emission_order(ir, &plan);
    let mut trampolines: Vec<EdgeTrampoline> = Vec::new();
    let mut badarith_stubs: Vec<BadarithStub> = Vec::new();
    let mut gc_stubs: Vec<GcStub> = Vec::new();
    let mut pc_entries: Vec<PcMapEntry> = Vec::new();
    // The return loops' resume points with the continuation each stands for.
    let mut resume_points: Vec<(Label, u32)> = Vec::new();
    let mut emit_stats = Tier2EmitStats::default();
    let mut stats = CodegenStats {
        all_native: plan.all_native,
        blocks_emitted: emitted_order.len(),
        exits_emitted: 0,
        uncovered_exits: plan.uncovered_exits,
        guards_omitted: build_stats.guards_eliminated,
        branches_folded: build_stats.branches_folded,
        switches_folded: build_stats.switches_folded,
        dead_switch_arms_omitted: 0,
        subchecks_omitted: 0,
        code_size: 0,
        body_code_size: 0,
        arith_ops_emitted: 0,
        arith_static_exits: 0,
        tag_tests_emitted: 0,
        tag_tests_removed_by_speculation: 0,
        list_tuple_ops_emitted: 0,
        heap_checks_emitted: 0,
        heap_checks_combined: 0,
        heap_gc_points: 0,
        type_tests_emitted: 0,
        type_tests_removed_by_speculation: 0,
        regalloc: RegAllocStats::default(),
        direct_raises_emitted: 0,
        loop_typed_phis: lp.as_ref().map_or(0, |lp| lp.typed.len()),
        loop_speculation: lp.as_ref().map_or(Speculation::Off, |lp| lp.speculation),
        loop_rotated: rotated_head.is_some(),
        paths: PathVerdict::default(),
        bs_ops_emitted: 0,
        bs_cursor_commits: 0,
        bs_position_removed: 0,
        bs_position_added: 0,
        range_checks_added: 0,
        bs_positions_dropped,
        bifs_emitted: 0,
        bif_args_stored: 0,
        opaque_ops_emitted: 0,
        opaque_state_moves: 0,
        opaque_cursor_reloads: 0,
    };
    // The BEAM labels the opaque instructions branch to, bound to the baseline labels.
    let mut opaque_labels: Vec<ArgLabel> = Vec::new();
    let mut opaque_error_thunks = Vec::new();
    let mut call_light_bif = None;

    let base_ty = |id: ValueId| ir.values[id.index()].ty;
    let body_start = ba.tier2_offset();
    // Facts on each emitted CFG edge, with the values proved small only by a region tag test or
    // overflow check on the way (typed speculation).
    let mut edge_facts: HashMap<(usize, usize), (BlockFacts, IdSet)> = HashMap::new();
    // Speculated values of the call prediction (not counted).
    let mut pred_spec: IdSet = IdSet::default();

    // Blocks already emitted (or found dead), whose edges are all recorded.
    let mut done = vec![false; nb];
    for (order_pos, &b) in emitted_order.iter().enumerate() {
        if let Some(&prev) = order_pos.checked_sub(1).and_then(|k| emitted_order.get(k)) {
            done[prev] = true;
        }
        let blk = &ir.blocks[b];
        let next_emitted = emitted_order.get(order_pos + 1).copied();
        ba.tier2_bind(block_labels[b]);
        if !ra.begin_block(b) {
            // Every edge into `b` was folded away while emitting its predecessors.
            stats.blocks_emitted -= 1;
            continue;
        }
        paths.order.push(b);
        if let Some(frames) = elided.filter(|_| b == ir.entry.index()) {
            ba.emit_tier2_cons_loop_enter(frames);
        }
        let removed_before = removed_checks(&stats);
        let added_before = added_work(&stats);
        // The baseline binary-matching instruction the last cursor op came from, and whether
        // its position store is counted.
        let mut bs_inst: Option<(u32, bool)> = None;
        // The rotated copy of the head a back edge emits: counted once, at the head.
        let mut removed_by_head_copy = 0;
        if lp.as_ref().is_some_and(|lp| lp.head == b) {
            let carried = blk
                .phis
                .iter()
                .filter(|phi| ra.in_register(phi.dst))
                .count();
            paths.back_edge_removed =
                u32::try_from(carried).expect("phi count") + u32::from(rotated_head == Some(b));
        }
        paths.blocks[b].commits = blk.insts[..plan.block_stop[b].unwrap_or(blk.insts.len())]
            .iter()
            .any(|i| matches!(i.op, IrOp::Reexec(_)));
        // How the block ends unless its terminator says otherwise.
        let mut end = PathEnd::Exit;
        let mut succs: SmallVec<[usize; 2]> = SmallVec::new();

        // Seed per-block facts from the dominating edges (at the self loop head, the typed
        // phis every edge into it proves), then from `Block::facts`.
        let (mut cur_facts, mut spec_small) = match &lp {
            Some(lp) if lp.head == b => (lp.head_facts(ir), lp.typed_small()),
            _ => incoming_facts(&plan, b, &edge_facts, &done, base_ty),
        };
        // The block's own facts alone, to tell tests that only region checks proved.
        let mut static_facts = BlockFacts::default();
        for &(v, tf) in &blk.facts {
            cur_facts.narrow(v, tf, base_ty);
            static_facts.narrow(v, tf, base_ty);
        }
        let limit = plan.block_stop[b].unwrap_or(blk.insts.len());
        mark_calls(
            &plan,
            &mut ra,
            blk,
            limit,
            &cur_facts,
            &mut pred_spec,
            base_ty,
        );

        // Edges of this block's terminator that need moves or a heap commit go through a
        // trampoline, shared per target.
        let mut edge_tramp_cache: HashMap<BlockId, Label> = HashMap::new();

        // Heap bytes built since the dominating re-execution point, not yet added to `HTOP`.
        let mut pending = plan.entry_pending[b];

        // Emit covered instructions up to the first uncovered op.
        let mut block_terminated = false;
        // The `get_tl` (or `get_hd`) a `get_list` pair already emitted.
        let mut fused = None;
        let mut bs_read_end = 0;
        for (i, inst) in blk.insts[..limit].iter().enumerate() {
            if fused == Some(i) || i < bs_read_end {
                continue;
            }
            exits.begin((b, i));
            ba.tier2_check_pending_stubs();
            record_pc_entry(&mut pc_entries, ba.tier2_offset(), inst.baseline_pc);
            // Every operation declares the value registers it writes (`ra.clobber`, through
            // `use_*`); the ones that declare none write only `TMP1`.
            ra.begin_inst(Tier2Clobber::NONE);
            match &inst.op {
                IrOp::Reexec(_) => {
                    ba.emit_tier2_commit_htop(pending);
                    pending = 0;
                }
                IrOp::TestHeap {
                    words,
                    live,
                    regs,
                    frame_size,
                } => {
                    if let Some(ask) = heap.checks[b][i] {
                        let r = plan.inst_exit[b][i].expect("test_heap exit point");
                        let exit = exits.label(ba, &ra, r);
                        // The baseline state here is complete when the region has built
                        // nothing uncommitted and every value read later is a root.
                        let roots: SmallVec<[(Tier2Home, ValueId); 8]> =
                            regs.iter().map(|&(reg, v)| (reg_to_home(reg), v)).collect();
                        let gc =
                            // Inside a loop that builds a list, erts has the elided frames on its
                            // stack: never complete.
                            (elided.is_none()
                                && *frame_size == 0
                                && pending == 0
                                && regs.len() == usize::from(*live))
                                .then(|| ra.gc_reload(i, &roots))
                                .flatten();
                        match gc {
                            Some(reload) => {
                                let retest = ba.tier2_new_label();
                                ba.tier2_bind(retest);
                                let label = ba.tier2_new_label();
                                ba.emit_tier2_heap_check(pending, ask, label);
                                let after = ba.tier2_new_label();
                                ba.tier2_bind(after);
                                let fits_exit = (ask > *words).then_some(exit);
                                gc_stubs.push(GcStub {
                                    label,
                                    baseline_pc: inst.baseline_pc,
                                    spill: roots
                                        .iter()
                                        .map(|&(slot, v)| {
                                            (Tier2Loc::Home(slot), ra.flush_operand(v, slot))
                                        })
                                        .collect(),
                                    words: *words,
                                    live: *live,
                                    fits_exit,
                                    reload,
                                    // After a collection the baseline test passes; a larger
                                    // combined test runs again.
                                    resume: if fits_exit.is_some() { retest } else { after },
                                });
                                stats.heap_gc_points += 1;
                            }
                            None => ba.emit_tier2_heap_check(pending, ask, exit),
                        }
                        stats.heap_checks_emitted += 1;
                    } else {
                        stats.heap_checks_combined += 1;
                    }
                    ra.end_inst(i);
                }
                IrOp::Allocate { slots, .. } => {
                    if let Some(ask) = heap.checks[b][i] {
                        let r = plan.inst_exit[b][i].expect("allocate exit point");
                        let exit = exits.label(ba, &ra, r);
                        ba.emit_tier2_heap_check(pending, ask, exit);
                        stats.heap_checks_emitted += 1;
                    } else {
                        stats.heap_checks_combined += 1;
                    }
                    ba.emit_tier2_allocate_frame(*slots);
                    // The baseline writes every Y slot (moves, `init_yregs`) before anything
                    // that can collect or raise scans the frame; the region keeps Y values in
                    // registers past such points, so the new frame holds terms from the start:
                    // a raise or a collection never reads a word an earlier frame left there.
                    let ys: SmallVec<[Tier2Home; 8]> =
                        (0..u32::from(*slots)).map(Tier2Home::Y).collect();
                    ba.emit_tier2_init_yregs(&ys);
                }
                IrOp::ClearUniqMap => ba.emit_clear_uniq_map(),
                IrOp::InitYRegs(regs) => {
                    let ys: SmallVec<[Tier2Home; 4]> =
                        regs.iter().map(|&r| reg_to_home(r)).collect();
                    ba.emit_tier2_init_yregs(&ys);
                }
                IrOp::PureBif {
                    op: bif @ (PureBifOp::Min | PureBifOp::Max),
                    args,
                    ..
                } => {
                    let dst = inst.dst.expect("min/max defines a value");
                    let facts = arg_facts(args, &cur_facts, base_ty);
                    let clobber =
                        tier2_min_max_clobber(to_tier2_fact(facts[0]), to_tier2_fact(facts[1]));
                    let ops = use_operands(ba, &mut ra, args, i, clobber);
                    ra.end_inst(i);
                    let held = ra.held_values();
                    let dst = ra.define(dst, i);
                    ba.emit_tier2_min_max(
                        matches!(bif, PureBifOp::Max),
                        dst,
                        (ops[0], to_tier2_fact(facts[0])),
                        (ops[1], to_tier2_fact(facts[1])),
                        &held,
                        &mut emit_stats,
                    );
                    facts_after(inst, &mut cur_facts, &mut spec_small, base_ty);
                }
                IrOp::GuardBif { bif_fn, args, .. } => {
                    let dst = inst.dst.expect("a BIF defines a value");
                    let ops = use_operands(ba, &mut ra, args, i, Tier2Clobber::ALL);
                    let fail = bif_fail_label(
                        ba,
                        &mut ra,
                        &plan,
                        &mut exits,
                        lower_bs::FailEdge {
                            cache: &mut edge_tramp_cache,
                            trampolines: &mut trampolines,
                            block_labels: &block_labels,
                        },
                        lower_bs::Site { b, blk, i },
                    );
                    ra.end_inst(i);
                    let dst = ra.define(dst, i);
                    stats.bif_args_stored += ba.emit_tier2_guard_bif(dst, &ops, *bif_fn, fail);
                    stats.bifs_emitted += 1;
                }
                IrOp::PureBif {
                    op: PureBifOp::Element,
                    args,
                    ..
                } => {
                    let dst = inst.dst.expect("element/2 defines a value");
                    let facts = arg_facts(args, &cur_facts, base_ty);
                    if let [Some(pos), ..] = baseline_small_at(baseline_small, inst) {
                        let (own, tuple) = (to_tier2_fact(facts[0]), to_tier2_fact(facts[1]));
                        let inside = |min: Option<i64>, max: Option<i64>| {
                            tuple.exact_tuple_arity.is_some_and(|n| {
                                min.is_some_and(|m| m >= 1)
                                    && max.is_some_and(|m| m <= i64::from(n))
                            })
                        };
                        stats.range_checks_added += usize::from(!own.always_small())
                            + usize::from(inside(pos.min, pos.max) && !inside(own.min, own.max));
                    }
                    let ops = use_operands(ba, &mut ra, args, i, TIER2_ELEMENT_CLOBBER);
                    let fail = bif_fail_label(
                        ba,
                        &mut ra,
                        &plan,
                        &mut exits,
                        lower_bs::FailEdge {
                            cache: &mut edge_tramp_cache,
                            trampolines: &mut trampolines,
                            block_labels: &block_labels,
                        },
                        lower_bs::Site { b, blk, i },
                    );
                    ra.end_inst(i);
                    let dst = ra.define(dst, i);
                    ba.emit_tier2_element(
                        dst,
                        (ops[0], to_tier2_fact(facts[0])),
                        (ops[1], to_tier2_fact(facts[1])),
                        fail,
                        &mut emit_stats,
                    );
                    stats.bifs_emitted += 1;
                    facts_after(inst, &mut cur_facts, &mut spec_small, base_ty);
                    continue;
                }
                IrOp::GetHd(src) | IrOp::GetTl(src) => {
                    let dst = inst.dst.expect("get_hd/get_tl defines a value");
                    let tail = matches!(inst.op, IrOp::GetTl(_));
                    // BEAM `get_list` builds the two halves next to each other; BeamAsm emits
                    // them as one instruction that reads the cell once.
                    let pair = blk.insts[..limit]
                        .get(i + 1)
                        .and_then(|next| match next.op {
                            IrOp::GetTl(s) if !tail && s == *src => next.dst,
                            IrOp::GetHd(s) if tail && s == *src => next.dst,
                            _ => None,
                        });
                    if let Some(other) = pair {
                        let (hd, tl) = if tail { (other, dst) } else { (dst, other) };
                        let src_op = use_one(ba, &mut ra, *src, i + 1, Tier2Clobber::NONE);
                        ra.end_inst(i + 1);
                        let [hd, tl] = ra.define_all([hd, tl], i + 1);
                        ba.emit_tier2_get_list(hd, tl, src_op);
                        fused = Some(i + 1);
                        stats.list_tuple_ops_emitted += 2;
                    } else {
                        let src_op = use_one(ba, &mut ra, *src, i, Tier2Clobber::NONE);
                        ra.end_inst(i);
                        let dst = ra.define(dst, i);
                        ba.emit_tier2_get_list_field(dst, src_op, tail);
                        stats.list_tuple_ops_emitted += 1;
                    }
                    continue;
                }
                IrOp::GetTupleElement { tuple, index } => {
                    let dst = inst.dst.expect("get_tuple_element defines a value");
                    let src_op = use_one(ba, &mut ra, *tuple, i, Tier2Clobber::NONE);
                    ra.end_inst(i);
                    let dst = ra.define(dst, i);
                    ba.emit_tier2_get_tuple_element(dst, src_op, *index);
                    stats.list_tuple_ops_emitted += 1;
                }
                IrOp::MakeCons { head, tail } => {
                    let dst = inst.dst.expect("put_list defines a value");
                    let ops = use_plain_operands(ba, &mut ra, &[*head, *tail], i);
                    ra.end_inst(i);
                    let dst = ra.define(dst, i);
                    ba.emit_tier2_put_cons(dst, ops[0], ops[1], pending);
                    pending += heap_bytes(&inst.op);
                    stats.list_tuple_ops_emitted += 1;
                }
                IrOp::ConsCell { head } => {
                    let r = plan.inst_exit[b][i].expect("cons cell exit point");
                    let exit = exits.label(ba, &ra, r);
                    let ops = use_plain_operands(ba, &mut ra, &[*head], i);
                    ra.end_inst(i);
                    ba.emit_tier2_cons_cell(ops[0], pending, exit);
                    pending += heap_bytes(&inst.op);
                    stats.list_tuple_ops_emitted += 1;
                    stats.heap_checks_emitted += 1;
                }
                IrOp::MakeTuple(elems) => {
                    let dst = inst.dst.expect("put_tuple2 defines a value");
                    let ops = use_plain_operands(ba, &mut ra, elems, i);
                    ra.end_inst(i);
                    let dst = ra.define(dst, i);
                    ba.emit_tier2_put_tuple(dst, &ops, pending);
                    pending += heap_bytes(&inst.op);
                    stats.list_tuple_ops_emitted += 1;
                }
                IrOp::CheckYield { cost, reexec } => {
                    let exit = exits.label(ba, &ra, *reexec);
                    ba.emit_tier2_check_yield(*cost, exit);
                }
                IrOp::Guard {
                    test,
                    args,
                    reexec,
                    reason,
                } => {
                    // The baseline has no test of a claim. One for a small integer takes the place
                    // of the tag test in the region's own comparison behind it.
                    let claimed = *reason != ExitReason::FunctionClause;
                    count_type_test(*test, args, &cur_facts, &static_facts, base_ty, &mut stats);
                    match eval_test(*test, args, &cur_facts, base_ty) {
                        TestOutcome::AlwaysTrue => {
                            stats.guards_omitted += usize::from(!claimed);
                        }
                        TestOutcome::AlwaysFalse => {
                            stats.guards_omitted += usize::from(!claimed);
                            let exit = exits.label(ba, &ra, *reexec);
                            ba.tier2_jump(exit);
                            // A guard of the baseline fails only to `function_clause`.
                            end = if claimed {
                                PathEnd::Exit
                            } else {
                                PathEnd::Raise
                            };
                            block_terminated = true;
                            break;
                        }
                        TestOutcome::Unknown => {
                            stats.range_checks_added +=
                                usize::from(*reason == ExitReason::ClaimedSign);
                            let ops = use_test_operands(
                                ba,
                                &mut ra,
                                to_tier2_test(*test),
                                args,
                                i,
                                &cur_facts,
                                base_ty,
                            );
                            let exit = exits.trap(ba, &ra, *reexec);
                            ba.emit_tier2_test(
                                to_tier2_test(*test),
                                &ops,
                                exit,
                                &ra.held_values(),
                                &mut emit_stats,
                            );
                            facts_after(inst, &mut cur_facts, &mut spec_small, base_ty);
                        }
                    }
                }
                IrOp::Arith {
                    op,
                    lhs,
                    rhs,
                    raises,
                    ..
                } => {
                    let r = plan.inst_exit[b][i].expect("arith exit point");
                    let dst = inst.dst.expect("arith defines a value");
                    let lf = cur_facts.get(*lhs, base_ty);
                    let rf = cur_facts.get(*rhs, base_ty);
                    let (Some(lr), Some(rr)) = (small_range(lf), small_range(rf)) else {
                        let exit = exits.label(ba, &ra, r);
                        if *raises
                            && direct_raises
                            && inst.baseline_pc != 0
                            && *op != ArithOp::Div
                            && binary_arith_always_badarith(*op, lf, rf)
                        {
                            let raise = ba.tier2_new_label();
                            badarith_stubs.push(BadarithStub {
                                non_small: None,
                                raise,
                                exit,
                                pending_heap: pending,
                                baseline_pc: inst.baseline_pc,
                                kind: BadarithStubKind::Binary {
                                    op: to_tier2_int_op(*op),
                                    lhs: ra.operand(*lhs),
                                    rhs: ra.operand(*rhs),
                                },
                            });
                            stats.direct_raises_emitted += 1;
                            ba.tier2_jump(raise);
                        } else {
                            // An operand is never a small integer: the baseline always runs it.
                            stats.arith_static_exits += 1;
                            ba.tier2_jump(exit);
                        }
                        block_terminated = true;
                        break;
                    };
                    let res = region_range(*op, lf, lr, rr);
                    // `rem` shares erts' quotient overflow exit (see `emit_tier2_int_arith`).
                    let no_overflow = match op {
                        ArithOp::Rem => lr.int_div(rr).is_small(),
                        _ => res.is_small(),
                    };
                    let baseline = baseline_small_at(baseline_small, inst);
                    let baseline_result = match (op, baseline) {
                        // `is_bsl_small` holds for no negative operand.
                        (ArithOp::Bsl, [Some(l), Some(_), _]) if l.min.is_none_or(|m| m < 0) => {
                            false
                        }
                        (_, [Some(l), Some(r), _]) => arith_range(*op, l, r).is_small(),
                        _ => false,
                    };
                    count_operand_checks(
                        &[(*lhs, lf), (*rhs, rf)],
                        baseline,
                        &spec_small,
                        &mut stats,
                    );
                    stats.range_checks_added += usize::from(baseline_result && !no_overflow);
                    let iop = to_tier2_int_op(*op);
                    let clobber = tier2_int_arith_clobber(iop, ra.operand(*lhs), ra.operand(*rhs));
                    let ops = use_operands(ba, &mut ra, &[*lhs, *rhs], i, clobber);
                    let exit = exits.trap(ba, &ra, r);
                    // The raise stubs read the operands where this instruction reads them: the
                    // emitter writes no operand location before its tag and divisor checks.
                    let badarith = if *raises && direct_raises && inst.baseline_pc != 0 {
                        let non_small = ba.tier2_new_label();
                        let raise = ba.tier2_new_label();
                        badarith_stubs.push(BadarithStub {
                            non_small: Some(non_small),
                            raise,
                            exit,
                            pending_heap: pending,
                            baseline_pc: inst.baseline_pc,
                            kind: BadarithStubKind::Binary {
                                op: iop,
                                lhs: ops[0],
                                rhs: ops[1],
                            },
                        });
                        stats.direct_raises_emitted += 1;
                        Some(Tier2ArithBadarith {
                            non_small,
                            div_zero: raise,
                        })
                    } else {
                        None
                    };
                    ra.end_inst(i);
                    let dst_loc = ra.define(dst, i);
                    // The result may be built in its register before the last check when no
                    // exit reads that register, or it held an operand (restored on overflow).
                    let early_dst = match dst_loc {
                        Tier2Loc::Reg(d) => !exits.reads(d) || ops.contains(&Tier2Operand::Reg(d)),
                        Tier2Loc::Home(_) => false,
                    };
                    stats.tag_tests_emitted += ba.emit_tier2_int_arith_with_badarith(
                        iop,
                        dst_loc,
                        (ops[0], to_tier2_fact(lf)),
                        (ops[1], to_tier2_fact(rf)),
                        no_overflow,
                        early_dst,
                        exit,
                        badarith,
                        &mut emit_stats,
                    );
                    stats.arith_ops_emitted += 1;
                    facts_after(inst, &mut cur_facts, &mut spec_small, base_ty);
                    continue;
                }
                IrOp::MulAdd {
                    lhs, rhs, addend, ..
                } => {
                    let r = plan.inst_exit[b][i].expect("arith exit point");
                    let dst = inst.dst.expect("arith defines a value");
                    let fs = [*lhs, *rhs, *addend].map(|v| cur_facts.get(v, base_ty));
                    let (Some(lr), Some(rr), Some(ar)) =
                        (small_range(fs[0]), small_range(fs[1]), small_range(fs[2]))
                    else {
                        stats.arith_static_exits += 1;
                        let exit = exits.label(ba, &ra, r);
                        ba.tier2_jump(exit);
                        block_terminated = true;
                        break;
                    };
                    // The product must be small on its own (the region checks it before the
                    // addition), so both partial ranges must fit.
                    let prod = lr.bounds_mul(rr);
                    let res = prod.bounds_add(ar);
                    let baseline = baseline_small_at(baseline_small, inst);
                    let baseline_result = match baseline {
                        [Some(l), Some(r), Some(a)] => {
                            let prod = l.bounds_mul(r);
                            prod.is_small() && prod.bounds_add(a).is_small()
                        }
                        _ => false,
                    };
                    let no_overflow = prod.is_small() && res.is_small();
                    count_operand_checks(
                        &[(*lhs, fs[0]), (*rhs, fs[1]), (*addend, fs[2])],
                        baseline,
                        &spec_small,
                        &mut stats,
                    );
                    stats.range_checks_added += usize::from(baseline_result && !no_overflow);
                    let ops = use_operands(
                        ba,
                        &mut ra,
                        &[*lhs, *rhs, *addend],
                        i,
                        TIER2_MUL_ADD_CLOBBER,
                    );
                    let exit = exits.trap(ba, &ra, r);
                    ra.end_inst(i);
                    let dst_loc = ra.define(dst, i);
                    stats.tag_tests_emitted += ba.emit_tier2_int_mul_add(
                        dst_loc,
                        (ops[0], to_tier2_fact(fs[0])),
                        (ops[1], to_tier2_fact(fs[1])),
                        (ops[2], to_tier2_fact(fs[2])),
                        no_overflow,
                        exit,
                        &mut emit_stats,
                    );
                    stats.arith_ops_emitted += 1;
                    facts_after(inst, &mut cur_facts, &mut spec_small, base_ty);
                    continue;
                }
                IrOp::UnaryArith {
                    op, src, raises, ..
                } => {
                    let r = plan.inst_exit[b][i].expect("arith exit point");
                    let dst = inst.dst.expect("arith defines a value");
                    let sf = cur_facts.get(*src, base_ty);
                    let top = match op {
                        UnaryArithOp::Neg => Tier2IntUnaryOp::Neg,
                        UnaryArithOp::Bnot => Tier2IntUnaryOp::Bnot,
                    };
                    let Some(sr) = small_range(sf) else {
                        let exit = exits.label(ba, &ra, r);
                        if *raises
                            && direct_raises
                            && inst.baseline_pc != 0
                            && unary_arith_always_badarith(*op, sf)
                        {
                            let raise = ba.tier2_new_label();
                            badarith_stubs.push(BadarithStub {
                                non_small: None,
                                raise,
                                exit,
                                pending_heap: pending,
                                baseline_pc: inst.baseline_pc,
                                kind: BadarithStubKind::Unary {
                                    op: top,
                                    src: ra.operand(*src),
                                },
                            });
                            stats.direct_raises_emitted += 1;
                            ba.tier2_jump(raise);
                        } else {
                            stats.arith_static_exits += 1;
                            ba.tier2_jump(exit);
                        }
                        block_terminated = true;
                        break;
                    };
                    let res = match op {
                        UnaryArithOp::Neg => sr.bounds_neg(),
                        UnaryArithOp::Bnot => sr.bnot(),
                    };
                    let baseline = baseline_small_at(baseline_small, inst);
                    // Only a negation can overflow.
                    let baseline_result = baseline[0]
                        .is_some_and(|s| *op == UnaryArithOp::Neg && s.bounds_neg().is_small());
                    count_operand_checks(&[(*src, sf)], baseline, &spec_small, &mut stats);
                    stats.range_checks_added += usize::from(baseline_result && !res.is_small());
                    let src_op = use_one(ba, &mut ra, *src, i, Tier2Clobber::SCRATCH);
                    let exit = exits.trap(ba, &ra, r);
                    let non_small_badarith = if *raises && direct_raises && inst.baseline_pc != 0 {
                        let non_small = ba.tier2_new_label();
                        let raise = ba.tier2_new_label();
                        badarith_stubs.push(BadarithStub {
                            non_small: Some(non_small),
                            raise,
                            exit,
                            pending_heap: pending,
                            baseline_pc: inst.baseline_pc,
                            kind: BadarithStubKind::Unary {
                                op: top,
                                src: src_op,
                            },
                        });
                        stats.direct_raises_emitted += 1;
                        Some(non_small)
                    } else {
                        None
                    };
                    ra.end_inst(i);
                    let dst_loc = ra.define(dst, i);
                    stats.tag_tests_emitted += ba.emit_tier2_int_unary_with_badarith(
                        top,
                        dst_loc,
                        (src_op, to_tier2_fact(sf)),
                        res.is_small(),
                        exit,
                        non_small_badarith,
                        &mut emit_stats,
                    );
                    stats.arith_ops_emitted += 1;
                    facts_after(inst, &mut cur_facts, &mut spec_small, base_ty);
                    continue;
                }
                op if is_opaque_op(op) => {
                    // The instruction runs from the state of the point right before it, written to
                    // the baseline registers, and the values read after it come back from the
                    // baseline registers of the point after it.
                    let r_at = plan.inst_exit[b][i].expect("opaque op point");
                    let r_after = opaque_after_point(ir, b, i)
                        .unwrap_or_else(|| unreachable!("HomePlan keeps the op's point after it"));
                    debug_assert_eq!(pending, 0, "the point before an opaque op commits HTOP");
                    // The instruction whose code is at the offset (a `line` before it has
                    // none and starts there too).
                    let first = image_ops.partition_point(|op| op.code.start < inst.baseline_pc);
                    let image_op = image_ops[first..]
                        .iter()
                        .take_while(|op| op.code.start == inst.baseline_pc)
                        .find(|op| !op.code.is_empty())
                        .ok_or(CodegenError::MissingImageOp {
                            pc: inst.baseline_pc,
                        })?;
                    // Materialize the baseline state directly from the incoming locations.
                    // Its calls may collect, so only the after-point owns live terms afterwards.
                    for c in ra.exit_cursors((b, i), r_at) {
                        ba.emit_tier2_bs_cursor_commit_at(c.ctx, c.cursor, c.delta);
                    }
                    let spill: Vec<(Tier2Loc, Tier2Operand)> = ra
                        .exit_state(r_at)
                        .into_iter()
                        .map(|(slot, src)| (Tier2Loc::Home(slot), src))
                        .collect();
                    stats.opaque_state_moves += count_move_instructions(&spill);
                    ba.emit_tier2_parallel_moves(&spill);
                    ra.clobber_opaque();
                    let baseline = code_hdr + image_op.code.start as usize
                        ..code_hdr + image_op.code.end as usize;
                    let (labels, error_thunk) = ba.emit_tier2_opaque(
                        image_op.specific,
                        &image_op.args,
                        baseline,
                        &mut call_light_bif,
                    );
                    opaque_labels.extend(labels);
                    opaque_error_thunks.extend(error_thunk);
                    ra.end_inst(i);
                    let dst = inst.dst.map(|d| (d, ra.define(d, i)));
                    let cursors = plan.opaque_cursor_reloads(ir, b, i);
                    let reload = ra.opaque_reload(i, r_after, dst, &cursors);
                    stats.opaque_state_moves += count_move_instructions(&reload);
                    ba.emit_tier2_parallel_moves(&reload);
                    // The region's match positions, from the contexts now in their homes.
                    for (to, ctx, delta) in ra.opaque_cursor_reload(i, &cursors) {
                        ba.emit_tier2_bs_cursor_reload(to, ctx, delta);
                        stats.opaque_state_moves += 1;
                        stats.opaque_cursor_reloads += 1;
                    }
                    stats.opaque_ops_emitted += 1;
                    facts_after(inst, &mut cur_facts, &mut spec_small, base_ty);
                    continue;
                }
                op if is_bs_lowered(op) => {
                    if let Some(end) = lower_bs::emit_integer_read(ba, &mut ra, blk, i, limit) {
                        bs_read_end = end;
                        stats.bs_ops_emitted += end - i;
                        count_bs_position(op, inst.baseline_pc, &mut bs_inst, &mut stats);
                        continue;
                    }
                    lower_bs::emit_bs_op(
                        ba,
                        &mut ra,
                        &plan,
                        &mut exits,
                        lower_bs::FailEdge {
                            cache: &mut edge_tramp_cache,
                            trampolines: &mut trampolines,
                            block_labels: &block_labels,
                        },
                        lower_bs::Site { b, blk, i },
                        &mut pending,
                        &cur_facts,
                        base_ty,
                        &mut emit_stats,
                    );
                    stats.bs_ops_emitted += 1;
                    stats.bs_cursor_commits +=
                        usize::from(matches!(op, IrOp::BsCursorCommit { .. }));
                    count_bs_position(op, inst.baseline_pc, &mut bs_inst, &mut stats);
                    continue;
                }
                _ => unreachable!("uncovered op before block_stop"),
            }
            ra.end_inst(i);
        }

        if block_terminated {
            paths.blocks[b].end = end;
            paths.blocks[b].removed = removed_in_block(&stats, removed_before, 0, blk);
            paths.blocks[b].added = added_in_block(&stats, added_before);
            continue;
        }
        exits.begin((b, limit));

        // If this block hit an uncovered op or terminator, exit to its dominating ReexecPoint.
        if plan.block_stop[b].is_some() || !is_covered_terminator(blk) {
            let r = plan.stop_reexec[b].ok_or(CodegenError::MissingReexec(blk.id))?;
            let exit = exits.label(ba, &ra, r);
            ba.tier2_jump(exit);
            paths.blocks[b].end = PathEnd::Exit;
            paths.blocks[b].removed = removed_in_block(&stats, removed_before, 0, blk);
            paths.blocks[b].added = added_in_block(&stats, added_before);
            continue;
        }

        // Emit covered terminator; its uses come after the last instruction.
        let term_pos = limit;
        end = PathEnd::Edges;
        for (to, f) in term_edge_facts(blk, &cur_facts, base_ty) {
            edge_facts.insert((b, to), (f, spec_small.clone()));
            succs.push(to);
        }
        // A test or a jump declares what it writes itself; the other terminators (returns,
        // tail calls, switches) use the emitter scratch.
        ra.begin_inst(match blk.term {
            Terminator::Jump(_)
            | Terminator::GuardFailBranch { .. }
            | Terminator::Branch { .. } => Tier2Clobber::NONE,
            _ => Tier2Clobber::SCRATCH,
        });
        ba.emit_tier2_parallel_moves(&ra.take_moves());
        'term: {
            match &blk.term {
                Terminator::Jump(target) | Terminator::GuardFailBranch { ok_bb: target, .. } => {
                    if let Some(lp) = &lp {
                        if b == lp.preheader && target.index() == lp.head {
                            // The entry edge proves the typed phis' types.
                            paths.entry_added += emit_entry_types(
                                ba,
                                &mut ra,
                                ir,
                                lp,
                                &mut exits,
                                term_pos,
                                &cur_facts,
                                &mut emit_stats,
                            );
                        } else if target.index() == lp.head
                            && !lp.back_edge_proves(ir, blk.id, &cur_facts)
                        {
                            // The head runs without the checks the typed phis stand for.
                            return Err(CodegenError::BackEdgeUnproven(blk.id));
                        }
                    }
                    if rotated_head == Some(target.index())
                        && Some(b) != lp.as_ref().map(|l| l.preheader)
                    {
                        let lp = lp.as_ref().expect("rotated loop");
                        let moves = ra.edge_moves(blk.id, *target);
                        if !moves.is_empty() {
                            ba.emit_tier2_parallel_moves(&moves);
                        }
                        ba.emit_tier2_commit_htop(edge_commit(&plan, blk.id, *target));
                        let before_copy = removed_checks(&stats);
                        emit_rotated_head(
                            ba,
                            &mut ra,
                            ir,
                            &plan,
                            lp,
                            &mut exits,
                            &block_labels,
                            &mut trampolines,
                            &mut pred_spec,
                            &mut stats,
                            &mut emit_stats,
                            next_emitted,
                            targets.baseline_entry,
                        );
                        removed_by_head_copy = removed_checks(&stats) - before_copy;
                    } else {
                        emit_inline_jump(
                            ba,
                            &mut ra,
                            &plan,
                            blk.id,
                            *target,
                            &block_labels,
                            next_emitted,
                        );
                    }
                }
                Terminator::Branch {
                    test,
                    args,
                    then_bb,
                    else_bb,
                } => {
                    count_type_test(*test, args, &cur_facts, &static_facts, base_ty, &mut stats);
                    emit_branch(
                        ba,
                        &mut ra,
                        &plan,
                        &block_labels,
                        &mut trampolines,
                        &mut stats,
                        &mut emit_stats,
                        blk.id,
                        (*test, args),
                        (*then_bb, *else_bb),
                        &cur_facts,
                        term_pos,
                        next_emitted,
                        false,
                        targets.baseline_entry,
                    );
                }
                Terminator::Switch {
                    src,
                    kind,
                    cases,
                    default,
                } => {
                    if let Some(folded) = try_fold_switch(*src, *kind, cases, &cur_facts, base_ty) {
                        stats.switches_folded += 1;
                        succs.clear();
                        match folded {
                            Ok(target_bb) => {
                                succs.push(target_bb.index());
                                emit_inline_jump(
                                    ba,
                                    &mut ra,
                                    &plan,
                                    blk.id,
                                    target_bb,
                                    &block_labels,
                                    next_emitted,
                                );
                            }
                            Err(()) => match *default {
                                SwitchDefault::Block(def_bb) => {
                                    succs.push(def_bb.index());
                                    emit_inline_jump(
                                        ba,
                                        &mut ra,
                                        &plan,
                                        blk.id,
                                        def_bb,
                                        &block_labels,
                                        next_emitted,
                                    );
                                }
                                SwitchDefault::Exit(r) => {
                                    let exit = exits.label(ba, &ra, r);
                                    ba.tier2_jump(exit);
                                    // A switch fails only to raise.
                                    end = PathEnd::Raise;
                                }
                            },
                        }
                        break 'term;
                    }

                    let src_op = use_one(ba, &mut ra, *src, term_pos, Tier2Clobber::SCRATCH);
                    let src_tf = cur_facts.get(*src, base_ty);
                    let src_t2 = to_tier2_fact(src_tf);
                    let mut edge = |ba: &mut BeamModuleAssembler, ra: &mut RegAlloc<'_>, to| {
                        edge_label(
                            ba,
                            ra,
                            &plan,
                            &mut edge_tramp_cache,
                            &mut trampolines,
                            &block_labels,
                            blk.id,
                            to,
                        )
                    };
                    let default_lbl = match *default {
                        SwitchDefault::Block(def_bb) => edge(ba, &mut ra, def_bb),
                        SwitchDefault::Exit(r) => exits.label(ba, &ra, r),
                    };

                    match *kind {
                        SwitchKind::Val => {
                            let mut live_cases: Vec<(u64, Label)> = Vec::with_capacity(cases.len());
                            for &(c, target_bb) in cases {
                                let cf = switch_case_fact(SwitchKind::Val, c);
                                if !cf.is_any() && src_tf.meet(cf).is_none() {
                                    stats.dead_switch_arms_omitted += 1;
                                    continue;
                                }
                                let Const::Immed(w) = c else {
                                    unreachable!("non-immed filtered in is_native_terminator");
                                };
                                let lbl = edge(ba, &mut ra, target_bb);
                                live_cases.push((w, lbl));
                            }
                            ba.emit_tier2_select_val(src_op, default_lbl, &live_cases);
                        }
                        SwitchKind::TupleArity => {
                            let mut live_cases: Vec<(u64, Label)> = Vec::with_capacity(cases.len());
                            for &(c, target_bb) in cases {
                                let cf = switch_case_fact(SwitchKind::TupleArity, c);
                                if !cf.is_any() && src_tf.meet(cf).is_none() {
                                    stats.dead_switch_arms_omitted += 1;
                                    continue;
                                }
                                let w = match c {
                                    Const::Immed(w) | Const::Word(w) => w,
                                    _ => unreachable!("filtered in is_native_terminator"),
                                };
                                let lbl = edge(ba, &mut ra, target_bb);
                                live_cases.push((w, lbl));
                            }
                            ba.emit_tier2_select_tuple_arity(
                                src_op,
                                src_t2,
                                default_lbl,
                                &live_cases,
                                &mut emit_stats,
                            );
                        }
                        SwitchKind::JumpOnVal { base } => {
                            let mut targets_lbl: Vec<Label> = Vec::with_capacity(cases.len());
                            for &(_, target_bb) in cases {
                                targets_lbl.push(edge(ba, &mut ra, target_bb));
                            }
                            ba.emit_tier2_jump_on_val(
                                src_op,
                                src_t2,
                                base,
                                default_lbl,
                                &targets_lbl,
                                &mut emit_stats,
                            );
                        }
                    }
                }
                Terminator::Return(val) => {
                    end = PathEnd::Leave { recursive: false };
                    ba.emit_tier2_commit_htop(pending);
                    let val = ra.flush_operand(*val, Tier2Home::X(0));
                    match elided {
                        Some(frames) => {
                            let ret_loop = ba.emit_tier2_cons_loop_return(val, frames);
                            // The return loop runs the continuation's steps and resumes there: its
                            // PCs, the resume point's among them, resolve to the continuation.
                            let continuation = u32::try_from(frames.return_address - code_hdr)
                                .expect("continuation inside its module instance");
                            record_pc_entry(&mut pc_entries, ba.tier2_offset(), continuation);
                            let resume = ba.emit_tier2_cons_frames_return(frames, ret_loop);
                            resume_points.push((resume, continuation));
                        }
                        None => ba.emit_tier2_return(val),
                    }
                }
                Terminator::TailCallLocal {
                    target_label,
                    recursive,
                    args,
                } => {
                    end = PathEnd::Leave {
                        recursive: *recursive,
                    };
                    ba.emit_tier2_commit_htop(pending);
                    let ops = flush_args(&ra, args);
                    ba.emit_tier2_tail_call_local(ArgLabel::new(*target_label), &ops, elided);
                }
                Terminator::TailCallExt { export, args } => {
                    end = PathEnd::Leave { recursive: false };
                    ba.emit_tier2_commit_htop(pending);
                    let ops = flush_args(&ra, args);
                    let exp: ArgExport = ArgVal::export(*export).r#as();
                    ba.emit_tier2_tail_call_ext(exp, &ops, elided);
                }
                Terminator::ExitToBaseline { reexec, reason } => {
                    // Every other reason raises, or is a wrong claim: no hot path.
                    end = if *reason == ExitReason::ClaimedSign {
                        PathEnd::Exit
                    } else {
                        PathEnd::Raise
                    };
                    let exit = exits.label(ba, &ra, *reexec);
                    ba.tier2_jump(exit);
                }
                _ => unreachable!("uncovered terminator handled above"),
            }
        }
        paths.blocks[b].end = end;
        paths.blocks[b].succs = succs;
        paths.blocks[b].removed =
            removed_in_block(&stats, removed_before, removed_by_head_copy, blk);
        paths.blocks[b].added = added_in_block(&stats, added_before);
    }
    stats.paths = crate::install_rule::verdict(ir, &paths);

    // Emit out-of-line phi-edge trampolines.
    for tramp in trampolines {
        ba.tier2_check_pending_stubs();
        ba.tier2_bind(tramp.label);
        ba.emit_tier2_parallel_moves(&tramp.moves);
        ba.emit_tier2_commit_htop(tramp.commit);
        ba.tier2_jump(tramp.target);
    }
    stats.body_code_size = ba.tier2_offset() - body_start;

    // One exit stub per distinct exit state.
    stats.exits_emitted = exits.stubs.len();
    for (r_id, slots, cursors, label, kind) in exits.stubs {
        let reexec = ir.reexec(r_id);
        ba.tier2_check_pending_stubs();
        record_pc_entry(&mut pc_entries, ba.tier2_offset(), reexec.baseline_pc);
        let baseline_pc = code_hdr + reexec.baseline_pc as usize;
        let trap_count = (kind == StubKind::Trap).then(|| trap.exit_addr(r_id.index()));
        // A schedule-out at the loop head: the process resumes in the region through the linked
        // prologue, and the region's return loop returns the frames.
        let schedules_out = targets.baseline_test_yield == Some(baseline_pc);
        let state = Tier2ExitState {
            // Every point but the region entry lies inside the loop.
            elided: elided
                .filter(|_| reexec.block != ir.entry)
                .map(|frames| Tier2ElidedFrames {
                    // A schedule-out's frames are returned by the region it resumes in: they
                    // count as completed, so they do not tip the balance of rebuilt against
                    // completed frames.
                    counts: if schedules_out {
                        Tier2FrameCounts {
                            rebuilt: frames.counts.kept,
                            ..frames.counts
                        }
                    } else {
                        frames.counts
                    },
                    ..frames
                }),
            slots,
            cursors,
            trap_count,
            leave_frame: schedules_out,
            cached: reexec
                .cached
                .iter()
                .map(|&(reg, id)| (reg_to_home(reg), id))
                .collect(),
            baseline_pc,
            fcalls_delta: reexec.fcalls_delta,
        };
        ba.emit_tier2_reexec_exit_stub(label, &state);
    }

    // Emit the collections of heap tests. Each stub maps to its `test_heap`, so `c_p->i` (the
    // fragment's return address) resolves to the baseline instruction.
    for stub in gc_stubs {
        ba.tier2_check_pending_stubs();
        record_pc_entry(&mut pc_entries, ba.tier2_offset(), stub.baseline_pc);
        ba.tier2_bind(stub.label);
        if let Some(fits) = stub.fits_exit {
            ba.emit_tier2_heap_fits(stub.words, fits);
        }
        ba.emit_tier2_parallel_moves(&stub.spill);
        ba.emit_tier2_garbage_collect(stub.words, stub.live);
        ba.emit_tier2_parallel_moves(&stub.reload);
        ba.tier2_jump(stub.resume);
    }

    // Emit cold body-context `badarith` raise stubs. Each raises at its baseline instruction's
    // CP-aligned address in the module's code, as `emit_raise_exception(Label I, ...)`, so the
    // exception PC, `c_p->i` and the saved stack trace hold module code only.
    for stub in badarith_stubs {
        ba.tier2_check_pending_stubs();
        if let Some(non_small) = stub.non_small {
            ba.tier2_bind(non_small);
            match stub.kind {
                BadarithStubKind::Binary { lhs, rhs, .. } => {
                    ba.emit_tier2_arith_non_small_dispatch(&[lhs, rhs], stub.exit, stub.raise);
                }
                BadarithStubKind::Unary { src, .. } => {
                    ba.emit_tier2_arith_non_small_dispatch(&[src], stub.exit, stub.raise);
                }
            }
        }
        let raise_pc =
            code_hdr + super::align_baseline_offset(image_ops, stub.baseline_pc) as usize;
        ba.tier2_bind(stub.raise);
        match stub.kind {
            BadarithStubKind::Binary { op, lhs, rhs } => {
                ba.emit_tier2_raise_int_badarith(op, lhs, rhs, stub.pending_heap, raise_pc);
            }
            BadarithStubKind::Unary { op, src } => {
                ba.emit_tier2_raise_unary_badarith(op, src, stub.pending_heap, raise_pc);
            }
        }
    }

    // The fail labels of opaque instructions continue in the baseline; their raises leave from
    // the baseline instruction.
    for label in opaque_labels {
        let target = *installed_labels
            .get(&label.get())
            .ok_or(CodegenError::MissingLabel { label: label.get() })?;
        ba.tier2_check_pending_stubs();
        ba.emit_tier2_external_label_stub(label, target);
    }
    for (label, at) in opaque_error_thunks {
        ba.tier2_check_pending_stubs();
        ba.emit_tier2_baseline_error_thunk(label, at);
    }
    if let Some(paths) = call_light_bif {
        ba.tier2_check_pending_stubs();
        ba.emit_tier2_light_bif_tail(paths);
    }

    // Emit external BEAM label stubs for non-self local tail calls.
    for &label in &plan.external_labels {
        let target = *installed_labels
            .get(&label)
            .ok_or(CodegenError::MissingLabel { label })?;
        ba.tier2_check_pending_stubs();
        ba.emit_tier2_external_label_stub(ArgLabel::new(label), target);
    }

    stats.subchecks_omitted = emit_stats.subchecks_omitted;
    stats.regalloc = ra.stats;
    Ok((stats, pc_entries, resume_points, trap))
}

/// Baseline checks the code generator has removed so far: tests and switch arms that facts
/// decided, and arithmetic tag tests that only a dominating region check made unnecessary
/// (`subchecks_omitted` is not counted: it includes tests the baseline omits too, for literal
/// and `Type`-chunk operands).
fn removed_checks(stats: &CodegenStats) -> u32 {
    u32::try_from(
        stats.guards_omitted
            + stats.branches_folded
            + stats.switches_folded
            + stats.dead_switch_arms_omitted
            + stats.tag_tests_removed_by_speculation
            + stats.heap_checks_combined
            + stats.bs_position_removed,
    )
    .expect("check count")
}

/// Instructions the region added in a block since `before`.
fn added_in_block(stats: &CodegenStats, before: usize) -> u32 {
    u32::try_from(added_work(stats) - before).expect("access count")
}

/// The instructions the region adds over the baseline so far: match-position accesses, an
/// argument vector a BIF call fills, moves to and from an opaque op's baseline slots, and checks
/// that the baseline leaves out because of a range in the `Type` chunk (one for each).
fn added_work(stats: &CodegenStats) -> usize {
    stats.bs_position_added
        + stats.bif_args_stored
        + stats.opaque_state_moves
        + stats.range_checks_added
}

/// Instructions needed by the copies in `moves`, before any cycle-breaking moves. A store
/// without an encodable register or immediate source first reads the word into `TMP1`
/// (`emit_tier2_move`). Baseline emitters already have their operands in the BEAM slots.
fn count_move_instructions(moves: &[(Tier2Loc, Tier2Operand)]) -> usize {
    moves
        .iter()
        .map(|&(dst, src)| match (dst, src) {
            _ if Tier2Loc::of_operand(src) == Some(dst) => 0,
            (Tier2Loc::Reg(_), _) | (_, Tier2Operand::Reg(_)) => 1,
            (Tier2Loc::Home(_), Tier2Operand::Immed(w) | Tier2Operand::Word(w))
                if i32::try_from(w as i64).is_ok() =>
            {
                1
            }
            (Tier2Loc::Home(_), _) => 2,
        })
        .sum()
}

/// Counts what a lowered binary-matching op of baseline instruction `pc` changes in match
/// position accesses: the baseline instruction reads the position once and, when it moves
/// it, writes it once (`instr_bs.cpp` `emit_i_bs_match`, `emit_bs_get_*`); the region keeps it
/// in the cursor and adds a load where a context gets its cursor and a store where it commits.
/// `last` is the instruction the previous op came from, and whether its store is counted.
fn count_bs_position(op: &IrOp, pc: u32, last: &mut Option<(u32, bool)>, stats: &mut CodegenStats) {
    match op {
        IrOp::BsCursorLoad { .. } | IrOp::BsCursorCommit { .. } => stats.bs_position_added += 1,
        _ if bs_ctx(op).is_some() => {
            if last.is_none_or(|(p, _)| p != pc) {
                *last = Some((pc, false));
                stats.bs_position_removed += 1;
            }
            if moves_cursor(op)
                && let Some((_, stored)) = last
                && !*stored
            {
                *stored = true;
                stats.bs_position_removed += 1;
            }
        }
        _ => {}
    }
}

/// The baseline checks removed in `blk`'s code: by the builder, and by the code generator since
/// `before` except in the rotated copy of the loop head (`head_copy`, counted at the head).
fn removed_in_block(
    stats: &CodegenStats,
    before: u32,
    head_copy: u32,
    blk: &arinsal_opt_ir::Block,
) -> u32 {
    removed_checks(stats) - before - head_copy + blk.removed_checks
}

/// Marks the positions of `blk` (entered with `facts`) whose operation the allocator should
/// treat as a call, predicted with the facts each position will have.
#[allow(clippy::too_many_arguments)]
fn mark_calls(
    plan: &HomePlan,
    ra: &mut RegAlloc<'_>,
    blk: &arinsal_opt_ir::Block,
    limit: usize,
    facts: &BlockFacts,
    pred_spec: &mut IdSet,
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
) {
    let mut pred_facts = facts.clone();
    *pred_spec = IdSet::default();
    for p in 0..=limit {
        if predicted_call(plan, blk, p, limit, &pred_facts, base_ty) {
            ra.mark_call(p);
        }
        if p == limit || !facts_after(&blk.insts[p], &mut pred_facts, pred_spec, base_ty) {
            break;
        }
    }
}

/// Emits, at the end of the self loop's preheader, the test of each typed phi's entry value,
/// exiting to the region entry when one has another type.
#[allow(clippy::too_many_arguments)]
fn emit_entry_types(
    ba: &mut BeamModuleAssembler,
    ra: &mut RegAlloc<'_>,
    ir: &FunctionIr,
    lp: &LoopPlan,
    exits: &mut ExitStubs,
    term_pos: usize,
    facts: &BlockFacts,
    emit_stats: &mut Tier2EmitStats,
) -> u32 {
    let base_ty = |id: ValueId| ir.values[id.index()].ty;
    let mut facts = facts.clone();
    let mut emitted = 0;
    for tp in &lp.typed {
        let args = [tp.input];
        if eval_test(tp.test, &args, &facts, base_ty) == TestOutcome::AlwaysTrue {
            continue;
        }
        let test = to_tier2_test(tp.test);
        let ops = use_test_operands(ba, ra, test, &args, term_pos, &facts, base_ty);
        let exit = exits.trap(ba, ra, lp.entry_reexec);
        ba.emit_tier2_test(test, &ops, exit, &ra.held_values(), emit_stats);
        facts = narrow_test(tp.test, &args, &facts, base_ty).0;
        // A range is a tag test and a comparison.
        emitted += 1 + u32::from(tp.is_ranged());
    }
    emitted
}

/// Emits the self loop head again at the end of a back edge whose moves already brought the
/// registers to the head's entry state: its reduction test and its branch, the loop body on the
/// branch's taken side (loop rotation).
#[allow(clippy::too_many_arguments)]
fn emit_rotated_head(
    ba: &mut BeamModuleAssembler,
    ra: &mut RegAlloc<'_>,
    ir: &FunctionIr,
    plan: &HomePlan,
    lp: &LoopPlan,
    exits: &mut ExitStubs,
    block_labels: &[Label],
    trampolines: &mut Vec<EdgeTrampoline>,
    pred_spec: &mut IdSet,
    stats: &mut CodegenStats,
    emit_stats: &mut Tier2EmitStats,
    next_emitted: Option<usize>,
    self_entry: usize,
) {
    let base_ty = |id: ValueId| ir.values[id.index()].ty;
    let h = lp.head;
    let blk = &ir.blocks[h];
    let entered = ra.begin_block(h);
    debug_assert!(entered, "the head's entry state is fixed by the preheader");
    let mut facts = lp.head_facts(ir);
    for &(v, tf) in &blk.facts {
        facts.narrow(v, tf, base_ty);
    }
    let limit = blk.insts.len();
    mark_calls(plan, ra, blk, limit, &facts, pred_spec, base_ty);
    let mut pending = plan.entry_pending[h];
    for (i, inst) in blk.insts.iter().enumerate() {
        // The head's own exits: the positions they write back are the head's.
        exits.begin((h, i));
        match inst.op {
            IrOp::Reexec(_) => {
                ba.emit_tier2_commit_htop(pending);
                pending = 0;
            }
            IrOp::CheckYield { cost, reexec } => {
                let exit = exits.label(ba, ra, reexec);
                ba.emit_tier2_check_yield(cost, exit);
            }
            _ => unreachable!("a rotated head only charges reductions"),
        }
        ra.end_inst(i);
    }
    let Terminator::Branch {
        test,
        args,
        then_bb,
        else_bb,
    } = &blk.term
    else {
        unreachable!("a rotated head ends in a branch");
    };
    emit_branch(
        ba,
        ra,
        plan,
        block_labels,
        trampolines,
        stats,
        emit_stats,
        blk.id,
        (*test, args),
        (*then_bb, *else_bb),
        &facts,
        limit,
        next_emitted,
        lp.rotation == Some(Rotation::Then),
        self_entry,
    );
}

/// Emits a two-way branch of block `from` with the facts `facts` at its terminator
/// (position `term_pos`): a decided test jumps to its side; otherwise the test jumps to the else
/// side when it fails, or with `jump_on_pass` to the then side when it holds, and the other
/// side follows (a jump unless it is `next_emitted`).
#[allow(clippy::too_many_arguments)]
fn emit_branch(
    ba: &mut BeamModuleAssembler,
    ra: &mut RegAlloc<'_>,
    plan: &HomePlan,
    block_labels: &[Label],
    trampolines: &mut Vec<EdgeTrampoline>,
    stats: &mut CodegenStats,
    emit_stats: &mut Tier2EmitStats,
    from: BlockId,
    (test, args): (TestOp, &[ValueId]),
    (then_bb, else_bb): (BlockId, BlockId),
    facts: &BlockFacts,
    term_pos: usize,
    next_emitted: Option<usize>,
    jump_on_pass: bool,
    self_entry: usize,
) {
    let ir = ra.ir();
    let base_ty = |id: ValueId| ir.values[id.index()].ty;
    let mut cache: HashMap<BlockId, Label> = HashMap::new();
    match eval_test(test, args, facts, base_ty) {
        TestOutcome::AlwaysTrue | TestOutcome::AlwaysFalse => {
            stats.branches_folded += 1;
            let to = if eval_test(test, args, facts, base_ty) == TestOutcome::AlwaysTrue {
                then_bb
            } else {
                else_bb
            };
            emit_inline_jump(ba, ra, plan, from, to, block_labels, next_emitted);
        }
        TestOutcome::Unknown => {
            let t2 = to_tier2_test(test);
            let ops = use_test_operands(ba, ra, t2, args, term_pos, facts, base_ty);
            let (taken, rest) = if jump_on_pass {
                (then_bb, else_bb)
            } else {
                (else_bb, then_bb)
            };
            let lbl = edge_label(
                ba,
                ra,
                plan,
                &mut cache,
                trampolines,
                block_labels,
                from,
                taken,
            );
            if let Tier2Test::IsSelfExport { export } = t2 {
                debug_assert!(!jump_on_pass, "a self export back edge is no rotated head");
                ba.emit_tier2_self_export_test(export, self_entry, lbl);
            } else if jump_on_pass {
                ba.emit_tier2_test_pass(t2, &ops, lbl);
            } else {
                ba.emit_tier2_test(t2, &ops, lbl, &ra.held_values(), emit_stats);
            }
            emit_inline_jump(ba, ra, plan, from, rest, block_labels, next_emitted);
        }
    }
}

/// Emits the moves of the edge `from -> to`, the heap commit, and the jump (elided when `to` is
/// the next emitted block).
fn emit_inline_jump(
    ba: &mut BeamModuleAssembler,
    ra: &mut RegAlloc<'_>,
    plan: &HomePlan,
    from: BlockId,
    to: BlockId,
    block_labels: &[Label],
    next_emitted: Option<usize>,
) {
    let moves = ra.edge_moves(from, to);
    if !moves.is_empty() {
        ba.emit_tier2_parallel_moves(&moves);
    }
    ba.emit_tier2_commit_htop(edge_commit(plan, from, to));
    if next_emitted != Some(to.index()) {
        ba.tier2_jump(block_labels[to.index()]);
    }
}

/// The branch target of the edge `from -> to`: the block itself, or a trampoline (shared per
/// target) carrying the edge's moves and heap commit.
#[allow(clippy::too_many_arguments)]
pub(super) fn edge_label(
    ba: &mut BeamModuleAssembler,
    ra: &mut RegAlloc<'_>,
    plan: &HomePlan,
    cache: &mut HashMap<BlockId, Label>,
    trampolines: &mut Vec<EdgeTrampoline>,
    block_labels: &[Label],
    from: BlockId,
    to: BlockId,
) -> Label {
    if let Some(&lbl) = cache.get(&to) {
        return lbl;
    }
    let moves = ra.edge_moves(from, to);
    let commit = edge_commit(plan, from, to);
    let lbl = if moves.is_empty() && commit == 0 {
        block_labels[to.index()]
    } else {
        let tramp = ba.tier2_new_label();
        trampolines.push(EdgeTrampoline {
            label: tramp,
            moves,
            commit,
            target: block_labels[to.index()],
        });
        tramp
    };
    cache.insert(to, lbl);
    lbl
}

/// The fail label of the BIF at `site`: its block's fail edge when it ends a guard block (the
/// baseline jumps to its fail label), else the exit to its re-execution point, where the
/// baseline instruction runs the BIF again and raises (`i_bif_body_shared`,
/// `handle_element_error`).
fn bif_fail_label(
    ba: &mut BeamModuleAssembler,
    ra: &mut RegAlloc<'_>,
    plan: &HomePlan,
    exits: &mut ExitStubs,
    edge: lower_bs::FailEdge<'_>,
    site: lower_bs::Site<'_>,
) -> Label {
    let lower_bs::Site { b, blk, i } = site;
    match blk.term {
        Terminator::GuardFailBranch { fail_bb, .. }
            if i + 1 == blk.insts.len() && has_fail_edge(blk) =>
        {
            edge_label(
                ba,
                ra,
                plan,
                edge.cache,
                edge.trampolines,
                edge.block_labels,
                blk.id,
                fail_bb,
            )
        }
        _ => {
            let r = plan.inst_exit[b][i].expect("a body BIF exits to its re-execution point");
            exits.label(ba, ra, r)
        }
    }
}

/// Where the arguments of a call are read to write `X0..`.
fn flush_args(ra: &RegAlloc<'_>, args: &[ValueId]) -> SmallVec<[Tier2Operand; 4]> {
    args.iter()
        .enumerate()
        .map(|(i, &v)| ra.flush_operand(v, Tier2Home::X(i as u32)))
        .collect()
}

/// The facts of `args`.
fn arg_facts(
    args: &[ValueId],
    facts: &BlockFacts,
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
) -> SmallVec<[TypeFact; 3]> {
    args.iter().map(|&v| facts.get(v, base_ty)).collect()
}

/// Whether position `p` of `blk` (its terminator at `limit`) writes every value register with
/// the facts it has there. Comparisons that save their live registers keep their values.
fn predicted_call(
    plan: &HomePlan,
    blk: &arinsal_opt_ir::Block,
    p: usize,
    limit: usize,
    facts: &BlockFacts,
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
) -> bool {
    let test_clobber = |test: TestOp, args: &[ValueId]| {
        if !matches!(eval_test(test, args, facts, base_ty), TestOutcome::Unknown) {
            return Tier2Clobber::SCRATCH;
        }
        let current: SmallVec<[(Tier2Operand, Tier2Fact); 2]> = args
            .iter()
            // Only a constant operand matters to the prediction; a value is in its home.
            .map(|&v| {
                let op = plan.loc(v).map(crate::codegen::homes::ValueLoc::to_operand);
                (
                    op.unwrap_or_else(|e| unreachable!("{e}")),
                    to_tier2_fact(facts.get(v, base_ty)),
                )
            })
            .collect();
        tier2_test_clobber(to_tier2_test(test), &current)
    };
    let clobber = if p < limit {
        match &blk.insts[p].op {
            IrOp::Guard { test, args, .. } => test_clobber(*test, args),
            IrOp::GuardBif { .. } => Tier2Clobber::ALL,
            op if is_opaque_op(op) => Tier2Clobber::ALL,
            op => lower_bs::bs_clobber(op),
        }
    } else {
        match &blk.term {
            Terminator::Branch { test, args, .. }
                if p == blk.insts.len() && is_covered_terminator(blk) =>
            {
                test_clobber(*test, args)
            }
            _ => Tier2Clobber::SCRATCH,
        }
    };
    clobber == Tier2Clobber::ALL
}

/// Operand of one use by instruction `i` of an operation writing `clobber`, after the
/// allocator's moves for it are emitted.
fn use_one(
    ba: &mut BeamModuleAssembler,
    ra: &mut RegAlloc<'_>,
    v: ValueId,
    i: usize,
    clobber: Tier2Clobber,
) -> Tier2Operand {
    ra.clobber(clobber);
    let op = ra.use_value(v, i, clobber);
    ba.emit_tier2_parallel_moves(&ra.take_moves());
    op
}

/// Operands of instruction `i` that only stores them (`put_list`, `put_tuple2`): a value in
/// memory is stored from memory, never loaded for the store alone. The stores write only
/// `TMP1` ([`Tier2Clobber::NONE`]).
fn use_plain_operands(
    ba: &mut BeamModuleAssembler,
    ra: &mut RegAlloc<'_>,
    args: &[ValueId],
    i: usize,
) -> SmallVec<[Tier2Operand; 4]> {
    let ops = args
        .iter()
        .map(|&v| ra.use_value(v, i, Tier2Clobber::NONE))
        .collect();
    ba.emit_tier2_parallel_moves(&ra.take_moves());
    ops
}

/// Operands of instruction `i` of an operation writing `clobber`: the registers it writes are
/// freed first, then the operands are placed.
fn use_operands(
    ba: &mut BeamModuleAssembler,
    ra: &mut RegAlloc<'_>,
    args: &[ValueId],
    i: usize,
    clobber: Tier2Clobber,
) -> SmallVec<[Tier2Operand; 3]> {
    ra.clobber(clobber);
    let ops = args.iter().map(|&v| ra.use_value(v, i, clobber)).collect();
    ba.emit_tier2_parallel_moves(&ra.take_moves());
    ops
}

/// Operands and facts of a test at position `i`: the registers a generic comparison may write
/// are freed first ([`tier2_test_clobber`]).
fn use_test_operands(
    ba: &mut BeamModuleAssembler,
    ra: &mut RegAlloc<'_>,
    test: Tier2Test,
    args: &[ValueId],
    i: usize,
    facts: &BlockFacts,
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
) -> SmallVec<[(Tier2Operand, Tier2Fact); 2]> {
    let current: SmallVec<[(Tier2Operand, Tier2Fact); 2]> = args
        .iter()
        .map(|&v| (ra.operand(v), to_tier2_fact(facts.get(v, base_ty))))
        .collect();
    let clobber = tier2_test_clobber(test, &current);
    ra.clobber(clobber);
    let ops = args
        .iter()
        .map(|&v| {
            (
                ra.use_value(v, i, clobber),
                to_tier2_fact(facts.get(v, base_ty)),
            )
        })
        .collect();
    ba.emit_tier2_parallel_moves(&ra.take_moves());
    ops
}

/// Pending heap bytes the edge `from -> to` adds to `HTOP` (`to` starts with a re-execution
/// point).
fn edge_commit(plan: &HomePlan, from: BlockId, to: BlockId) -> i32 {
    plan.edge_commit
        .get(&(from.index(), to.index()))
        .copied()
        .unwrap_or(0)
}

/// Counts a list or tuple type test: emitted, or removed because a dominating region test
/// (not the block's static facts) decides it.
fn count_type_test(
    test: TestOp,
    args: &[ValueId],
    cur: &BlockFacts,
    static_facts: &BlockFacts,
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
    stats: &mut CodegenStats,
) {
    if !matches!(
        test,
        TestOp::IsList
            | TestOp::IsNonemptyList
            | TestOp::IsTuple
            | TestOp::IsTupleOfArity(_)
            | TestOp::TestArity(_)
            | TestOp::IsTaggedTuple { .. }
    ) {
        return;
    }
    match eval_test(test, args, cur, base_ty) {
        TestOutcome::Unknown => stats.type_tests_emitted += 1,
        _ if matches!(
            eval_test(test, args, static_facts, base_ty),
            TestOutcome::Unknown
        ) =>
        {
            stats.type_tests_removed_by_speculation += 1;
        }
        _ => {}
    }
}

/// The facts the rest of the block has after `inst` ran natively and passed (typed
/// speculation): a passed test narrows its operands; a small-integer operation leaves each
/// operand small within its own range and its result small within the result range. Returns
/// `false` when `inst` always leaves the region (a test that always fails, an operand that is
/// never a small integer).
pub(crate) fn facts_after(
    inst: &arinsal_opt_ir::IrInst,
    facts: &mut BlockFacts,
    spec_small: &mut IdSet,
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
) -> bool {
    match &inst.op {
        IrOp::Guard { test, args, .. } => match eval_test(*test, args, facts, base_ty) {
            TestOutcome::AlwaysTrue => true,
            TestOutcome::AlwaysFalse => false,
            TestOutcome::Unknown => {
                *facts = narrow_test(*test, args, facts, base_ty).0;
                true
            }
        },
        IrOp::Arith { op, lhs, rhs, .. } => {
            let (Some(lr), Some(rr)) = (
                small_range(facts.get(*lhs, base_ty)),
                small_range(facts.get(*rhs, base_ty)),
            ) else {
                return false;
            };
            let lf = facts.get(*lhs, base_ty);
            let res = region_range(*op, lf, lr, rr);
            let rr = match op {
                ArithOp::Bsl => shift_count_range(lf, rr),
                _ => rr,
            };
            speculate_small(*lhs, lr, facts, spec_small, base_ty);
            speculate_small(*rhs, rr, facts, spec_small, base_ty);
            speculate_result(inst, res, facts, spec_small, base_ty);
            true
        }
        IrOp::MulAdd {
            lhs, rhs, addend, ..
        } => {
            let ranges = [*lhs, *rhs, *addend].map(|v| small_range(facts.get(v, base_ty)));
            let [Some(lr), Some(rr), Some(ar)] = ranges else {
                return false;
            };
            let res = lr.bounds_mul(rr).bounds_add(ar);
            for (v, r) in [(*lhs, lr), (*rhs, rr), (*addend, ar)] {
                speculate_small(v, r, facts, spec_small, base_ty);
            }
            speculate_result(inst, res, facts, spec_small, base_ty);
            true
        }
        IrOp::UnaryArith { op, src, .. } => {
            let Some(sr) = small_range(facts.get(*src, base_ty)) else {
                return false;
            };
            let res = match op {
                UnaryArithOp::Neg => sr.bounds_neg(),
                UnaryArithOp::Bnot => sr.bnot(),
            };
            speculate_small(*src, sr, facts, spec_small, base_ty);
            speculate_result(inst, res, facts, spec_small, base_ty);
            true
        }
        // Past an `element/2` without a fail label the position is one of the tuple's: any other
        // leaves the region. One with a fail label goes on with the operands it failed on.
        IrOp::PureBif {
            op: PureBifOp::Element,
            args,
            reexec: Some(_),
        } => {
            let tuple = facts.get(args[1], base_ty).tuple;
            let positions = IntRange {
                min: Some(1),
                max: Some(if tuple.exact {
                    i64::from(tuple.arity)
                } else {
                    MAX_TUPLE_ARITY
                }),
            };
            // A position that is never one of them always leaves: nothing runs past it.
            let position = small_range(facts.get(args[0], base_ty));
            let Some(position) = position.and_then(|p| p.meet(positions)) else {
                return true;
            };
            speculate_small(args[0], position, facts, spec_small, base_ty);
            facts.narrow(args[1], TypeFact::TUPLE, base_ty);
            true
        }
        // `min`/`max` returns one of its operands: its result has their facts as the region
        // has them here, speculated small operands included.
        IrOp::PureBif {
            op: PureBifOp::Min | PureBifOp::Max,
            ..
        } => {
            let dst = inst.dst.expect("min/max defines a value");
            let res = eval_op_result(&inst.op, facts, base_ty);
            facts.narrow(dst, res, base_ty);
            true
        }
        _ => true,
    }
}

/// The result of a small-integer operation is small, within `res` where that fits.
fn speculate_result(
    inst: &arinsal_opt_ir::IrInst,
    res: IntRange,
    facts: &mut BlockFacts,
    spec_small: &mut IdSet,
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
) {
    let dst = inst.dst.expect("arithmetic defines a value");
    let res_small = res.meet(IntRange::SMALL).unwrap_or(IntRange::SMALL);
    speculate_small(dst, res_small, facts, spec_small, base_ty);
}

fn speculate_small(
    v: ValueId,
    range: IntRange,
    facts: &mut BlockFacts,
    spec_small: &mut IdSet,
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
) {
    if !to_tier2_fact(facts.get(v, base_ty)).always_small() {
        spec_small.insert(v);
    }
    facts.narrow(v, TypeFact::integer_range(range), base_ty);
}

/// The operands of `inst` that the baseline takes for small ([`baseline_small_operands`]).
///
/// [`baseline_small_operands`]: super::baseline_small_operands
fn baseline_small_at(
    baseline_small: &HashMap<u32, BaselineSmall>,
    inst: &arinsal_opt_ir::IrInst,
) -> BaselineSmall {
    baseline_small
        .get(&inst.baseline_pc)
        .copied()
        .unwrap_or_default()
}

/// Compares the tag tests of an operation's `operands`, each with its fact, with the baseline's.
/// Removed is one that the baseline has and that is gone here because a dominating region check
/// proved the operand small; added is one that a range of the `Type` chunk saves the baseline and
/// that the region cannot do without.
fn count_operand_checks(
    operands: &[(ValueId, TypeFact)],
    baseline: BaselineSmall,
    spec_small: &IdSet,
    stats: &mut CodegenStats,
) {
    for (&(v, fact), baseline) in operands.iter().zip(baseline) {
        match baseline {
            None if spec_small.contains(v) => stats.tag_tests_removed_by_speculation += 1,
            Some(_) if !to_tier2_fact(fact).always_small() => stats.range_checks_added += 1,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests;
