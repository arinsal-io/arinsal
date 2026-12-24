//! The interpreter: one [`FunctionIr`] on model terms, with its exits continued in the IR no pass
//! has touched.

use super::region::Region;
use super::value::{V, atom_text, boolean, cmp, from_term, immed, int, is_small, list, member};
use crate::codegen::homes::{
    HomePlan, has_fail_edge, is_covered_terminator, is_opaque_op, stops_block,
};
use crate::image::{ModuleImage, ReplayedModule};
use arinsal_beamops::beam_opcodes::op_i_bs_create_bin_jItd;
use arinsal_opt_ir::{
    ArithOp, BSF_LITTLE, BSF_NATIVE, BSF_SIGNED, BlockId, BsCreateSegment, BsSize, Const,
    FunctionIr, IrOp, PureBifOp, ReexecId, SwitchDefault, SwitchKind, Terminator, TestOp,
    UnaryArithOp, ValueId,
};
use num_bigint::BigInt;
use num_traits::{FromPrimitive, Signed, ToPrimitive, Zero};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;

/// What a run of a function ends with. `depth` counts the frames of body calls left on the stack.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Outcome {
    Value(String),
    /// The baseline instruction that raises, with its operands.
    Fails(String, usize),
    /// A call the model does not know, with its arguments: the run stops there.
    Leaves(String, usize),
}

enum End {
    Value(V),
    Fails(String, usize),
    Leaves(String, usize),
}

/// Why a run says nothing about the pass or proves it wrong.
#[derive(Debug)]
pub(super) enum Stop {
    /// Out of steps, or an operation outside the model.
    Skipped(&'static str),
    Broken(String),
}

type Step<T> = Result<T, Stop>;

fn broken<T>(what: String) -> Step<T> {
    Err(Stop::Broken(what))
}

/// A match context: all bits of its binary and the position in them.
#[derive(Clone)]
struct Ctx {
    bits: Rc<Vec<bool>>,
    pos: usize,
}

/// The module: its functions as built, before any pass.
pub(super) struct Program<'a> {
    pub replayed: &'a ReplayedModule,
    /// The module's string table.
    pub strings: &'a [u8],
    pub reference: HashMap<u32, Rc<FunctionIr>>,
}

impl Program<'_> {
    fn image(&self) -> &ModuleImage {
        &self.replayed.image
    }
}

/// How a run of the IR after a pass differs from one of the reference.
#[derive(Clone, Copy)]
pub(super) struct Optimized<'a> {
    pub ir: &'a FunctionIr,
    pub reference: &'a FunctionIr,
    /// The lowering's plan for the final IR: it exits where the region's code does.
    pub plan: Option<&'a Region>,
    /// Leaves for the baseline at the n-th operation that may, whatever its operands.
    pub exit_at: Option<usize>,
}

/// Which of the operations of one baseline instruction this is (`i_rem_div` is two).
fn operation(op: &IrOp) -> String {
    match op {
        IrOp::Arith { op, .. } => format!("{op:?}"),
        _ => String::new(),
    }
}

/// Whether the region raises `badarith` for this operation instead of leaving for the baseline.
fn raises(op: &IrOp, operands: &[V]) -> bool {
    let number = |v: &V| matches!(v, V::Int(_) | V::Float(_));
    match op {
        IrOp::Arith { op, raises, .. } => {
            let zero = matches!(op, ArithOp::IntDiv | ArithOp::Rem)
                && matches!(&operands[1], V::Int(i) if i.is_zero());
            *raises && (zero || !operands.iter().all(number))
        }
        IrOp::UnaryArith { raises, .. } => *raises && !operands.iter().all(number),
        _ => false,
    }
}

/// The edges a run took, by function entry label, each with how often up to three.
pub(super) type Taken = BTreeSet<(u32, BlockId, usize, u8)>;

pub(super) struct Machine<'a> {
    program: &'a Program<'a>,
    ctxs: Vec<Ctx>,
    pub events: Vec<String>,
    pub taken: Taken,
    fuel: usize,
    calls: usize,
    /// The region the function's entry leads to, from the baseline's calls and loop too.
    region: Option<Optimized<'a>>,
    /// Operations of the region that may leave it, run so far.
    may_exit: usize,
    /// Executions per operation of optimized IR.
    pub covered: &'a mut BTreeMap<String, u64>,
    /// Per operation in detail, how often the region ran it and how often it left for the
    /// baseline to run it. Counted for the region of a function that is installed.
    pub region_ops: Option<&'a mut BTreeMap<String, [u64; 2]>>,
    pub exits: usize,
}

enum Done {
    Dst(Option<V>),
    Failed,
    /// Leaves the function with a call outside the model.
    Leaves(String),
}

fn name_of(op: &impl std::fmt::Debug) -> String {
    let text = format!("{op:?}");
    let end = text.find([' ', '(', '{']).unwrap_or(text.len());
    text[..end].to_owned()
}

struct Frame<'a> {
    ir: &'a FunctionIr,
    env: Vec<Option<V>>,
}

impl Frame<'_> {
    fn get(&self, v: ValueId) -> Step<V> {
        match &self.env[v.index()] {
            Some(value) => Ok(value.clone()),
            None => broken(format!("v{} read where it has no value", v.0)),
        }
    }

    fn all<'v>(&self, vs: impl IntoIterator<Item = &'v ValueId>) -> Step<Vec<V>> {
        vs.into_iter().map(|&v| self.get(v)).collect()
    }
}

impl<'a> Machine<'a> {
    pub(super) fn new(program: &'a Program<'a>, covered: &'a mut BTreeMap<String, u64>) -> Self {
        Self {
            program,
            ctxs: Vec::new(),
            events: Vec::new(),
            taken: Taken::new(),
            fuel: 20_000,
            calls: 0,
            region: None,
            may_exit: 0,
            covered,
            region_ops: None,
            exits: 0,
        }
    }

    /// Runs `ir` on `args`; `region` is `None` for the reference itself.
    pub(super) fn call(
        &mut self,
        ir: &FunctionIr,
        args: &[V],
        region: Option<Optimized<'a>>,
    ) -> Step<Outcome> {
        self.region = region;
        Ok(match self.enter(ir, args, region)? {
            End::Value(v) => Outcome::Value(self.show(&v)),
            End::Fails(what, depth) => Outcome::Fails(what, depth),
            End::Leaves(what, depth) => Outcome::Leaves(what, depth),
        })
    }

    fn show(&self, v: &V) -> String {
        match v {
            V::Atom(w) => atom_text(*w).to_owned(),
            V::Int(i) => i.to_string(),
            V::Float(f) => format!("{f:?}"),
            V::Tuple(e) => format!("{{{}}}", self.show_all(e)),
            V::Cons(c) => format!("[{}|{}]", self.show(&c.0), self.show(&c.1)),
            V::Bits(b) => b
                .iter()
                .fold("#".to_owned(), |s, &b| s + if b { "1" } else { "0" }),
            V::Ctx(c) => {
                let c = &self.ctxs[*c];
                format!("ctx@{}/{}", c.pos, c.bits.len())
            }
            other => format!("{other:?}"),
        }
    }

    fn show_all(&self, vs: &[V]) -> String {
        vs.iter()
            .map(|v| self.show(v))
            .collect::<Vec<_>>()
            .join(",")
    }

    fn enter(
        &mut self,
        ir: &FunctionIr,
        args: &[V],
        optimized: Option<Optimized<'_>>,
    ) -> Step<End> {
        let mut frame = self.frame(ir);
        for (&(_, v), arg) in ir.params.iter().zip(args) {
            frame.env[v.index()] = Some(arg.clone());
        }
        self.run(frame, ir.entry, 0, optimized)
    }

    fn call_label(&mut self, label: u32, args: &[V]) -> Step<End> {
        let Some(ir) = self.program.reference.get(&label).cloned() else {
            return Ok(End::Leaves(
                format!("local call to L{label}({})", self.show_all(args)),
                0,
            ));
        };
        self.calls += 1;
        if self.calls > 200 {
            return Err(Stop::Skipped("deep recursion"));
        }
        let end = match self.region {
            Some(o) if o.ir.entry_label == label => self.enter(o.ir, args, Some(o)),
            _ => self.enter(&ir, args, None),
        };
        self.calls -= 1;
        end
    }

    fn frame<'f>(&self, ir: &'f FunctionIr) -> Frame<'f> {
        let mut env = vec![None; ir.values.len()];
        for &(v, c) in &ir.consts {
            env[v.index()] = Some(self.constant(c));
        }
        Frame { ir, env }
    }

    fn constant(&self, c: Const) -> V {
        match c {
            Const::Immed(w) => immed(w),
            Const::Literal(i) => from_term(arinsal_beam::beamfile_get_literal(
                &self.program.replayed.stp.beam,
                i,
            )),
            Const::Word(_) => V::Word,
            other => V::Opaque(format!("{other:?}")),
        }
    }

    /// The baseline from `r`: the reference from the same baseline instruction, with the
    /// registers the exit restored.
    fn leave(&mut self, from: &Frame<'_>, r: ReexecId, reference: &FunctionIr) -> Step<End> {
        self.exits += 1;
        let point = from.ir.reexec(r);
        let mut frame = self.frame(reference);
        let Some((to, at)) = reference.blocks.iter().find_map(|blk| {
            let at = blk.insts.iter().position(|i| {
                matches!(i.op, IrOp::Reexec(q)
                    if reference.reexec(q).baseline_pc == point.baseline_pc)
            })?;
            Some((blk.id, at))
        }) else {
            return broken(format!("no baseline point at {}", point.baseline_pc));
        };
        let IrOp::Reexec(q) = reference.block(to).insts[at].op else {
            unreachable!("the position of a point")
        };
        for &(reg, v) in &reference.reexec(q).regs {
            let Some(&(_, own)) = point.regs.iter().find(|&&(own, _)| own == reg) else {
                return broken(format!("exit {} does not restore register {reg}", r.0));
            };
            let value = from.get(own)?;
            if let Some(old) = &frame.env[v.index()]
                && self.show(old) != self.show(&value)
            {
                return broken(format!(
                    "exit {}: v{} is {} and {}",
                    r.0,
                    v.0,
                    self.show(old),
                    self.show(&value)
                ));
            }
            frame.env[v.index()] = Some(value);
        }
        self.run(frame, to, at + 1, None)
    }

    fn check(&self, frame: &Frame<'_>, v: ValueId, value: &V) -> Step<()> {
        let ty = frame.ir.values[v.index()].ty;
        if member(value, ty) {
            return Ok(());
        }
        broken(format!("v{} = {} is no {ty:?}", v.0, self.show(value)))
    }

    #[allow(clippy::too_many_lines)]
    fn run(
        &mut self,
        mut frame: Frame<'_>,
        mut at: BlockId,
        mut from: usize,
        optimized: Option<Optimized<'_>>,
    ) -> Step<End> {
        let ir = frame.ir;
        // The elements a loop that builds its list front to back has written so far.
        let mut cells: Vec<V> = Vec::new();
        // Each context's position at the last execution of each point.
        let mut last_point = None;
        let mut pred = at;
        let mut positions: HashMap<ReexecId, Vec<usize>> = HashMap::new();
        let end = 'run: loop {
            let blk = ir.block(at);
            let b = at.index();
            for times in 1..=3 {
                if self.taken.insert((ir.entry_label, pred, b, times)) {
                    break;
                }
            }
            let region = optimized.and_then(|o| o.plan);
            let plan = region.map(|r| &r.homes);
            for (v, fact) in &blk.facts {
                // A run that starts at a point has no values the block does not read.
                let Some(value) = &frame.env[v.index()] else {
                    continue;
                };
                if from == 0 && !member(value, *fact) {
                    return broken(format!(
                        "bb{b}: v{} = {} is no {fact:?}",
                        v.0,
                        self.show(value)
                    ));
                }
            }
            let mut exit: Option<(ReexecId, usize)> = None;
            let mut failed = false;
            for (i, inst) in blk.insts.iter().enumerate().skip(from) {
                self.fuel = match self.fuel.checked_sub(1) {
                    Some(fuel) => fuel,
                    None => return Err(Stop::Skipped("out of steps")),
                };
                let op = &inst.op;
                if let Some(plan) = plan
                    && plan.block_stop[b] == Some(i)
                {
                    let Some(r) = plan.stop_reexec[b] else {
                        return broken(format!("bb{b}.{i} stops without a point"));
                    };
                    // The region leaves at the last point before what it does not cover.
                    let mut rest = blk.insts[i..].iter().map(|inst| &inst.op);
                    let uncovered = rest.find(|op| stops_block(ir, blk.id, op));
                    self.count(uncovered.unwrap_or(op), 1);
                    exit = Some((r, i));
                    break;
                }
                if let Some(region) = region {
                    self.check_facts(&frame, region, b, i)?;
                }
                if let IrOp::Reexec(r) = op {
                    last_point = Some(*r);
                    positions.insert(*r, self.ctxs.iter().map(|c| c.pos).collect());
                    continue;
                }
                let target = match (plan, op) {
                    (Some(plan), _) => plan.inst_exit[b][i],
                    (None, IrOp::BsStartMatch { reexec, .. }) if optimized.is_some() => {
                        reexec.or(last_point)
                    }
                    _ => op.reexec_ref(),
                };
                if let (Some(o), Some(r)) = (optimized, target) {
                    self.may_exit += 1;
                    if o.exit_at == Some(self.may_exit) {
                        exit = Some((r, i));
                        break;
                    }
                }
                if optimized.is_some() {
                    *self.covered.entry(name_of(op)).or_default() += 1;
                }
                if plan.is_some() {
                    self.count(op, 0);
                }
                if let (Some(plan), true, Some(r)) = (plan, is_opaque_op(op), target) {
                    self.write_back(&frame, plan, (b, i), r)?;
                }
                if let IrOp::ConsCell { head } = op {
                    cells.push(frame.get(*head)?);
                    continue;
                }
                if let IrOp::CallLocal {
                    target_label, args, ..
                } = op
                {
                    let args = frame.all(args)?;
                    match self.call_label(*target_label, &args)? {
                        End::Value(v) => {
                            self.define(&mut frame, inst.dst, Some(v))?;
                            continue;
                        }
                        End::Fails(what, depth) => break 'run End::Fails(what, depth + 1),
                        End::Leaves(what, depth) => break 'run End::Leaves(what, depth + 1),
                    }
                }
                match self.step(
                    &mut frame,
                    (op, inst.baseline_pc),
                    (optimized.is_some(), plan.is_some()),
                )? {
                    Done::Dst(v) => self.define(&mut frame, inst.dst, v)?,
                    Done::Leaves(what) => break 'run End::Leaves(what, 0),
                    Done::Failed => {
                        let last = i + 1 == blk.insts.len();
                        let branches = last
                            && matches!(blk.term, Terminator::GuardFailBranch { .. })
                            && (plan.is_none() || has_fail_edge(blk));
                        // A context not yet started is the baseline's to build.
                        let builds = match op {
                            IrOp::BsStartMatch { src, .. } => {
                                optimized.is_some() && matches!(frame.get(*src)?, V::Bits(_))
                            }
                            _ => false,
                        };
                        if branches && !builds {
                            failed = true;
                        } else if let Some(r) = target {
                            let mut operands = Vec::new();
                            op.for_each_use(|v| operands.push(v));
                            let operands = frame.all(&operands)?;
                            // The region raises itself where it is told it may.
                            if optimized.is_none()
                                || (ir.cons_loop.is_none() && raises(op, &operands))
                            {
                                break 'run End::Fails(
                                    format!(
                                        "{}: {} {}",
                                        inst.baseline_pc,
                                        operation(op),
                                        self.show_all(&operands)
                                    ),
                                    0,
                                );
                            }
                            exit = Some((r, i));
                            break;
                        } else {
                            return broken(format!("bb{b}.{i} {op:?} fails and cannot exit"));
                        }
                    }
                }
            }
            if let Some(plan) = plan
                && exit.is_none()
                && (plan.block_stop[b] == Some(blk.insts.len()) || !is_covered_terminator(blk))
            {
                let Some(r) = plan.stop_reexec[b] else {
                    return broken(format!("bb{b} stops without a point"));
                };
                exit = Some((r, blk.insts.len()));
            }
            let mut next = None;
            if exit.is_none() {
                if let Some(region) = region {
                    self.check_facts(&frame, region, b, blk.insts.len())?;
                }
                if optimized.is_some() {
                    *self.covered.entry(name_of(&blk.term)).or_default() += 1;
                }
                if let (Some(_), Terminator::Branch { test, .. }) = (plan, &blk.term) {
                    self.count_as(name_of(test), 0);
                }
                match &blk.term {
                    Terminator::Jump(to) => {
                        next = Some(*to);
                        // The preheader tests the entry values of the loop's typed phis.
                        if let Some(lp) = region.and_then(|r| r.loop_plan.as_ref())
                            && (lp.preheader, lp.head) == (b, to.index())
                        {
                            for typed in &lp.typed {
                                if !holds(typed.test, &[frame.get(typed.input)?])? {
                                    exit = Some((lp.entry_reexec, blk.insts.len()));
                                }
                            }
                        }
                    }
                    Terminator::Branch {
                        test,
                        args,
                        then_bb,
                        else_bb,
                    } => {
                        let args = frame.all(args)?;
                        next = Some(if holds(*test, &args)? {
                            *then_bb
                        } else {
                            *else_bb
                        });
                    }
                    Terminator::GuardFailBranch { ok_bb, fail_bb } => {
                        next = Some(if failed { *fail_bb } else { *ok_bb });
                    }
                    Terminator::Switch {
                        src,
                        kind,
                        cases,
                        default,
                    } => {
                        let src = frame.get(*src)?;
                        let hit = cases
                            .iter()
                            .find(|(c, _)| self.selects(*kind, *c, &src))
                            .map(|&(_, to)| to);
                        match (hit, default) {
                            (Some(to), _) => next = Some(to),
                            (None, SwitchDefault::Block(to)) => next = Some(*to),
                            (None, SwitchDefault::Exit(r)) => {
                                if optimized.is_none() {
                                    break End::Fails(format!("bb{b}: {}", self.show(&src)), 0);
                                }
                                exit = Some((*r, blk.insts.len()));
                            }
                        }
                    }
                    Terminator::Return(v) => break End::Value(frame.get(*v)?),
                    Terminator::TailCallLocal {
                        target_label, args, ..
                    } => {
                        let args = frame.all(args)?;
                        break self.call_label(*target_label, &args)?;
                    }
                    Terminator::TailCallExt { export, args } => {
                        let args = frame.all(args)?;
                        break match self.external(*export, &args) {
                            Some(v) => End::Value(v),
                            None => End::Leaves(self.unknown(*export, &args), 0),
                        };
                    }
                    Terminator::ExitToBaseline { reexec, .. } => {
                        if optimized.is_none() {
                            let point = ir.reexec(*reexec);
                            let regs = frame.all(point.regs.iter().map(|(_, v)| v))?;
                            break End::Fails(format!("bb{b}: {}", self.show_all(&regs)), 0);
                        }
                        exit = Some((*reexec, blk.insts.len()));
                    }
                    other => {
                        let mut args = Vec::new();
                        other.for_each_use(|v| args.push(v));
                        let args = frame.all(&args)?;
                        break End::Leaves(
                            format!("{} {}", name_of(other), self.show_all(&args)),
                            0,
                        );
                    }
                }
            }
            if let Some((r, i)) = exit {
                let o = optimized.expect("only a region exits");
                match o.plan {
                    Some(region) => self.write_back(&frame, &region.homes, (b, i), r)?,
                    None => {
                        if let Some(at_point) = positions.get(&r) {
                            for (ctx, &pos) in self.ctxs.iter_mut().zip(at_point) {
                                ctx.pos = pos;
                            }
                        }
                    }
                }
                break self.leave(&frame, r, o.reference)?;
            }
            let to = next.expect("a successor");
            let phis = &ir.block(to).phis;
            let mut merged = Vec::with_capacity(phis.len());
            for phi in phis {
                let Some(&(_, v)) = phi.inputs.iter().find(|&&(p, _)| p == at) else {
                    return broken(format!("v{} has no input from bb{b}", phi.dst.0));
                };
                // A register the merge does not read may hold nothing on one path.
                merged.push((phi.dst, frame.env[v.index()].clone()));
            }
            for (dst, value) in merged {
                if let Some(value) = &value {
                    self.check(&frame, dst, value)?;
                }
                frame.env[dst.index()] = value;
            }
            // The baseline's back edge jumps to the function's entry, which leads to the region.
            if let (None, Some(o)) = (optimized, self.region)
                && ir.entry_label == o.ir.entry_label
                && ir.self_loop_head == Some(to)
                && at != ir.entry
            {
                let args =
                    o.ir.params
                        .iter()
                        .map(|(reg, _)| {
                            let phi = phis.iter().find(|phi| phi.reg == Some(*reg));
                            frame.get(phi.map_or(ValueId(u32::MAX), |phi| phi.dst))
                        })
                        .collect::<Step<Vec<V>>>()?;
                break self.enter(o.ir, &args, Some(o))?;
            }
            (pred, at, from) = (at, to, 0);
        };
        Ok(match end {
            End::Value(v) => End::Value(list(cells.into_iter(), v)),
            End::Fails(what, depth) => End::Fails(what, depth + cells.len()),
            End::Leaves(what, depth) => End::Leaves(what, depth + cells.len()),
        })
    }

    /// The facts the code before instruction `i` of block `b` is emitted with.
    fn check_facts(&self, frame: &Frame<'_>, region: &Region, b: usize, i: usize) -> Step<()> {
        let Some(facts) = region.facts[b].get(i) else {
            return broken(format!("bb{b}.{i} runs, but no code is emitted for it"));
        };
        let mut wrong = Ok(());
        facts.for_each_entry(|v, fact| {
            if let Some(value) = &frame.env[v.index()]
                && !member(value, fact)
            {
                wrong = broken(format!(
                    "bb{b}.{i} is emitted for v{} of {fact:?}: {}",
                    v.0,
                    self.show(value)
                ));
            }
        });
        wrong
    }

    /// Counts `op` as run by the region (`by` 0) or left to the baseline (1).
    fn count(&mut self, op: &IrOp, by: usize) {
        if self.region_ops.is_none() {
            return;
        }
        match op {
            IrOp::Guard { test, .. } => self.count_as(name_of(test), by),
            IrOp::Arith { op, .. } => self.count_as(format!("{op:?}"), by),
            IrOp::PureBif { op, .. } => self.count_as(format!("value {op:?}"), by),
            IrOp::GuardBif { bif_fn, .. } => {
                self.count_as(format!("bif {}", guard_bif_name(*bif_fn)), by);
            }
            IrOp::CallLightBif { export, .. } => {
                let (module, function) = self.program.image().import_names[*export as usize];
                let name = format!("{}:{}", atom_text(module), atom_text(function));
                self.count_as(name, by);
            }
            IrOp::BsCreateBin { segments, .. } => {
                for segment in segments {
                    self.count_as(format!("construct {}", atom_text(segment.kind_atom)), by);
                }
            }
            op => self.count_as(name_of(op), by),
        }
    }

    fn count_as(&mut self, name: String, by: usize) {
        if let Some(counts) = &mut self.region_ops {
            counts.entry(name).or_default()[by] += 1;
        }
    }

    fn define(&mut self, frame: &mut Frame<'_>, dst: Option<ValueId>, v: Option<V>) -> Step<()> {
        match (dst, v) {
            (Some(dst), Some(v)) => {
                self.check(frame, dst, &v)?;
                frame.env[dst.index()] = Some(v);
                Ok(())
            }
            (Some(dst), None) => broken(format!("v{} is defined by no value", dst.0)),
            (None, _) => Ok(()),
        }
    }

    /// Writes the cursors behind an exit back to their contexts.
    fn write_back(
        &mut self,
        frame: &Frame<'_>,
        plan: &HomePlan,
        site: (usize, usize),
        r: ReexecId,
    ) -> Step<()> {
        for e in plan.cursor_exits.of(site.0, site.1, r) {
            let (V::Ctx(ctx), V::Int(cursor)) = (frame.get(e.ctx)?, frame.get(e.cursor)?) else {
                return broken(format!("write-back of v{} is no cursor", e.cursor.0));
            };
            let Some(pos) = (cursor - e.delta).to_usize() else {
                return broken("write-back before the binary".to_owned());
            };
            self.ctxs[ctx].pos = pos;
        }
        Ok(())
    }

    fn selects(&self, kind: SwitchKind, case: Const, src: &V) -> bool {
        match (kind, case) {
            (SwitchKind::TupleArity, Const::Immed(w) | Const::Word(w)) => {
                matches!(src, V::Tuple(e) if e.len() as u64 == w >> 6)
            }
            (SwitchKind::JumpOnVal { .. }, Const::Word(w)) => {
                cmp(&int(w as i64), src, true).is_eq()
            }
            (_, case) => match self.constant(case) {
                V::Word => false,
                case => cmp(&case, src, true).is_eq(),
            },
        }
    }

    fn unknown(&self, export: u32, args: &[V]) -> String {
        format!("import {export}({})", self.show_all(args))
    }

    /// The effects the model knows: a send, whose value is the message.
    fn external(&mut self, export: u32, args: &[V]) -> Option<V> {
        let (module, function) = self.program.image().import_names[export as usize];
        match (atom_text(module), atom_text(function), args) {
            ("erlang", "send", [to, message]) => {
                let event = format!("{} ! {}", self.show(to), self.show(message));
                self.events.push(event);
                Some(message.clone())
            }
            // Any function of the term will do.
            ("erlang", "phash2", [term, V::Int(range)]) if range.is_positive() => {
                let hash = self
                    .show(term)
                    .bytes()
                    .fold(7u32, |h, b| h.wrapping_mul(31).wrapping_add(b.into()));
                Some(V::Int(BigInt::from(hash >> 5) % range))
            }
            _ => None,
        }
    }

    #[allow(clippy::too_many_lines)]
    fn step(
        &mut self,
        frame: &mut Frame<'_>,
        (op, pc): (&IrOp, u32),
        (optimized, region): (bool, bool),
    ) -> Step<Done> {
        let value = |v: V| Ok(Done::Dst(Some(v)));
        let maybe = |v: Option<V>| Ok(v.map_or(Done::Failed, |v| Done::Dst(Some(v))));
        let small = |vs: &[&V]| !region || vs.iter().all(|v| is_small(v));
        match op {
            IrOp::CheckYield { .. }
            | IrOp::TestHeap { .. }
            | IrOp::Allocate { .. }
            | IrOp::Deallocate { .. }
            | IrOp::Trim { .. }
            | IrOp::InitYRegs(_)
            | IrOp::Yield
            | IrOp::ClearUniqMap => {
                let mut uses = Vec::new();
                op.for_each_use(|v| uses.push(v));
                frame.all(&uses)?;
                Ok(Done::Dst(None))
            }
            IrOp::Guard { test, args, .. } => Ok(if holds(*test, &frame.all(args)?)? {
                Done::Dst(None)
            } else {
                Done::Failed
            }),
            IrOp::GetHd(v) | IrOp::GetTl(v) => match frame.get(*v)? {
                V::Cons(c) => value(if matches!(op, IrOp::GetHd(_)) {
                    c.0.clone()
                } else {
                    c.1.clone()
                }),
                other => broken(format!("{op:?} of {}", self.show(&other))),
            },
            IrOp::MakeCons { head, tail } => {
                value(V::Cons(Rc::new((frame.get(*head)?, frame.get(*tail)?))))
            }
            IrOp::GetTupleElement { tuple, index } => match frame.get(*tuple)? {
                V::Tuple(e) if (*index as usize) < e.len() => value(e[*index as usize].clone()),
                other => broken(format!("{op:?} of {}", self.show(&other))),
            },
            IrOp::MakeTuple(e) => value(V::Tuple(Rc::new(frame.all(e)?))),
            IrOp::Arith {
                op: arith,
                lhs,
                rhs,
                ..
            } => {
                let (l, r) = (frame.get(*lhs)?, frame.get(*rhs)?);
                if !small(&[&l, &r]) {
                    return Ok(Done::Failed);
                }
                maybe(binary(*arith, &l, &r)?.filter(|v| small(&[v])))
            }
            IrOp::MulAdd {
                lhs, rhs, addend, ..
            } => {
                let (l, r, a) = (frame.get(*lhs)?, frame.get(*rhs)?, frame.get(*addend)?);
                if !small(&[&l, &r, &a]) {
                    return Ok(Done::Failed);
                }
                let Some(product) = binary(ArithOp::Mul, &l, &r)? else {
                    return Ok(Done::Failed);
                };
                maybe(binary(ArithOp::Add, &product, &a)?.filter(|v| small(&[v])))
            }
            IrOp::UnaryArith { op: unary, src, .. } => {
                let src = frame.get(*src)?;
                if !small(&[&src]) {
                    return Ok(Done::Failed);
                }
                let result = match (unary, src) {
                    (UnaryArithOp::Neg, V::Int(i)) => Some(V::Int(-i)),
                    (UnaryArithOp::Neg, V::Float(f)) => Some(V::Float(-f)),
                    (UnaryArithOp::Bnot, V::Int(i)) => Some(V::Int(-i - 1)),
                    _ => None,
                };
                maybe(result.filter(|v| small(&[v])))
            }
            IrOp::PureBif { op: pure, args, .. } => {
                let args = frame.all(args)?;
                maybe(pure_bif(*pure, &args)?)
            }
            IrOp::GuardBif { bif_fn, args, .. } => {
                let args = frame.all(args)?;
                maybe(self.guard_bif(*bif_fn, &args)?)
            }
            IrOp::CallLightBif { export, args, .. } | IrOp::CallExt { export, args, .. } => {
                let args = frame.all(args)?;
                Ok(match self.external(*export, &args) {
                    Some(v) => Done::Dst(Some(v)),
                    None => Done::Leaves(self.unknown(*export, &args)),
                })
            }
            IrOp::CallFun { .. } | IrOp::Apply { .. } | IrOp::Send { .. } => {
                let mut uses = Vec::new();
                op.for_each_use(|v| uses.push(v));
                let args = frame.all(&uses)?;
                Ok(Done::Leaves(format!(
                    "{} {}",
                    name_of(op),
                    self.show_all(&args)
                )))
            }
            IrOp::BsStartMatch { src, .. } => match frame.get(*src)? {
                V::Ctx(c) => value(V::Ctx(c)),
                V::Bits(bits) if !optimized => {
                    self.ctxs.push(Ctx { bits, pos: 0 });
                    value(V::Ctx(self.ctxs.len() - 1))
                }
                _ => Ok(Done::Failed),
            },
            IrOp::BsCreateBin { segments, .. } => {
                let mut strings = self.strings_of(pc).into_iter();
                let mut bits = Vec::new();
                for segment in segments {
                    let Some(part) = construct(frame, segment, &mut strings)? else {
                        return Ok(Done::Failed);
                    };
                    bits.extend(part);
                }
                value(V::Bits(Rc::new(bits)))
            }
            IrOp::BsInitWritable { size } => {
                frame.get(*size)?;
                value(V::Bits(Rc::new(Vec::new())))
            }
            _ => self.binary_op(frame, op),
        }
    }

    /// The bits of the string segments of the binary construction at `pc`: the IR leaves them to
    /// the baseline's operands.
    fn strings_of(&self, pc: u32) -> Vec<Vec<bool>> {
        let ops = &self.program.image().ops;
        let at = ops.partition_point(|op| op.code.start < pc);
        let op = ops[at..]
            .iter()
            .find(|op| op.specific as usize == op_i_bs_create_bin_jItd as usize)
            .expect("the construction's instruction");
        let string = arinsal_term::Term::atom(arinsal_term::atoms::STRING).tagged_word();
        let segments = op.args[4..].chunks(6);
        segments
            .filter(|segment| segment[0].val == string)
            .map(|segment| {
                // The offset is a word, the size a term.
                let V::Int(bytes) = immed(segment[5].val) else {
                    panic!("the size of a string segment");
                };
                let (from, bytes) = (segment[4].val as usize, bytes.to_usize().expect("a size"));
                bits_of(&self.program.strings[from..from + bytes])
            })
            .collect()
    }

    /// The operations on a match context, from its cursor when they name one.
    fn binary_op(&mut self, frame: &mut Frame<'_>, op: &IrOp) -> Step<Done> {
        if let IrOp::BsCursorCommit { ctx, cursor } = *op {
            let (V::Ctx(c), V::Int(pos)) = (frame.get(ctx)?, frame.get(cursor)?) else {
                return broken(format!("{op:?} is no cursor"));
            };
            self.ctxs[c].pos = pos.to_usize().expect("a position");
            return Ok(Done::Dst(None));
        }
        let ctx = match *op {
            IrOp::BsCursorLoad { ctx } => ctx,
            _ => op.match_ctx().ok_or(Stop::Skipped("operation"))?,
        };
        let V::Ctx(c) = frame.get(ctx)? else {
            return broken(format!("{op:?}: v{} is no context", ctx.0));
        };
        let cursor = op.bs_cursor();
        let pos = match cursor {
            Some(q) => match frame.get(q)? {
                V::Int(pos) => pos.to_usize().expect("a position"),
                other => return broken(format!("{op:?} from {}", self.show(&other))),
            },
            None => self.ctxs[c].pos,
        };
        let bits = self.ctxs[c].bits.clone();
        if pos > bits.len() {
            return broken(format!("{op:?} past the end"));
        }
        let left = bits.len() - pos;
        let size_of = |size: BsSize| -> Step<Option<usize>> {
            Ok(match size {
                BsSize::ConstBits(bits) => usize::try_from(bits).ok(),
                BsSize::Dynamic { size, unit } => match frame.get(size)? {
                    V::Int(n) => n.to_usize().and_then(|n| n.checked_mul(unit.into())),
                    _ => None,
                },
            })
        };
        let number = |from: &[bool]| {
            from.iter()
                .fold(BigInt::zero(), |acc, &b| acc * 2 + u8::from(b))
        };
        let mut advance = 0;
        let mut unchecked = false;
        let result = match *op {
            IrOp::BsCursorLoad { .. } | IrOp::BsGetPosition { .. } => Some(Some(int(pos as i64))),
            IrOp::BsEnsureAtLeast { bits, unit, .. } => (left as u64 >= bits
                && (left as u64 - bits).is_multiple_of(u64::from(unit.max(1))))
            .then_some(None),
            IrOp::BsEnsureExactly { bits, .. } => (left as u64 == bits).then_some(None),
            IrOp::BsGetInteger {
                size,
                flags,
                checked,
                ..
            } => {
                unchecked = !checked;
                size_of(size)?.filter(|&n| n <= left).map(|n| {
                    advance = n;
                    let ordered = in_order(&bits[pos..pos + n], flags);
                    let v = number(&ordered);
                    Some(V::Int(
                        if flags & BSF_SIGNED != 0 && ordered.first() == Some(&true) {
                            v - (BigInt::from(1) << n)
                        } else {
                            v
                        },
                    ))
                })
            }
            IrOp::BsGetBinary { size, checked, .. } => {
                unchecked = !checked;
                size_of(size)?.filter(|&n| n <= left).map(|n| {
                    advance = n;
                    Some(V::Bits(Rc::new(bits[pos..pos + n].to_vec())))
                })
            }
            IrOp::BsGetBinaryAll { unit, .. } => {
                left.is_multiple_of(unit.max(1).into()).then(|| {
                    advance = left;
                    Some(V::Bits(Rc::new(bits[pos..].to_vec())))
                })
            }
            IrOp::BsGetTail { .. } => Some(Some(V::Bits(Rc::new(bits[pos..].to_vec())))),
            IrOp::BsSkip { size, checked, .. } => {
                unchecked = !checked;
                size_of(size)?.filter(|&n| n <= left).map(|n| {
                    advance = n;
                    None
                })
            }
            IrOp::BsMatchEq { bits: n, value, .. } => {
                let n = n as usize;
                (n <= left && number(&bits[pos..pos + n]) == BigInt::from(value)).then(|| {
                    advance = n;
                    None
                })
            }
            IrOp::BsSetPosition { pos: to, .. } => {
                let V::Int(to) = frame.get(to)? else {
                    return broken(format!("{op:?} to no position"));
                };
                let to = to.to_usize().expect("a position");
                self.move_to(frame, c, cursor, to);
                return Ok(Done::Dst(None));
            }
            IrOp::BsMatchString {
                bits: n,
                str_offset,
                ..
            } => {
                let n = n as usize;
                let from = str_offset as usize;
                let string = bits_of(&self.program.strings[from..from + n.div_ceil(8)]);
                (n <= left && bits[pos..pos + n] == string[..n]).then(|| {
                    advance = n;
                    None
                })
            }
            IrOp::BsGetFloat { size, flags, .. } => size_of(size)?
                .filter(|&n| n <= left && matches!(n, 16 | 32 | 64))
                .and_then(|n| {
                    advance = n;
                    let ordered = in_order(&bits[pos..pos + n], flags);
                    let word = number(&ordered).to_u64().expect("at most 64 bits");
                    let float = match n {
                        16 => half_to_f64(word as u16),
                        32 => f32::from_bits(word as u32).into(),
                        _ => f64::from_bits(word),
                    };
                    float.is_finite().then_some(Some(V::Float(float)))
                }),
            IrOp::BsGetUtf8 { .. } | IrOp::BsSkipUtf8 { .. } => {
                utf8_char(&bits[pos..]).map(|(char, n)| {
                    advance = n;
                    matches!(op, IrOp::BsGetUtf8 { .. }).then(|| int(char.into()))
                })
            }
            IrOp::BsGetUtf16 { flags, .. } | IrOp::BsSkipUtf16 { flags, .. } => {
                utf16_char(&bits[pos..], flags).map(|(char, n)| {
                    advance = n;
                    matches!(op, IrOp::BsGetUtf16 { .. }).then(|| int(char.into()))
                })
            }
            IrOp::BsValidateUnicodeRetract { val, .. } => {
                if scalar(&frame.get(val)?).is_some() {
                    return Ok(Done::Dst(None));
                }
                self.move_to(frame, c, cursor, pos - 32);
                return Ok(Done::Failed);
            }
            _ => return Err(Stop::Skipped("bit syntax operation")),
        };
        match result {
            Some(v) => {
                if advance != 0 {
                    self.move_to(frame, c, cursor, pos + advance);
                }
                Ok(Done::Dst(v))
            }
            None if unchecked => broken(format!("{op:?} unchecked with {left} bits left")),
            None => Ok(Done::Failed),
        }
    }

    fn move_to(&mut self, frame: &mut Frame<'_>, ctx: usize, cursor: Option<ValueId>, to: usize) {
        match cursor {
            Some(q) => frame.env[q.index()] = Some(int(to as i64)),
            None => self.ctxs[ctx].pos = to,
        }
    }

    /// A guard BIF.
    fn guard_bif(&self, bif_fn: u64, args: &[V]) -> Step<Option<V>> {
        let name = guard_bif_name(bif_fn);
        let truth = |v: &V| match v {
            V::Atom(w) if atom_text(*w) == "true" => Some(true),
            V::Atom(w) if atom_text(*w) == "false" => Some(false),
            _ => None,
        };
        let both = |f: fn(bool, bool) -> bool| Some(boolean(f(truth(&args[0])?, truth(&args[1])?)));
        let test = |op| holds(op, args).map(|b| Some(boolean(b)));
        let known = match (name.as_str(), args) {
            ("hd", [a]) => pure_bif(PureBifOp::Hd, std::slice::from_ref(a))?,
            ("tl", [a]) => pure_bif(PureBifOp::Tl, std::slice::from_ref(a))?,
            ("byte_size", [a]) => pure_bif(PureBifOp::ByteSize, std::slice::from_ref(a))?,
            ("bit_size", [a]) => pure_bif(PureBifOp::BitSize, std::slice::from_ref(a))?,
            ("tuple_size", [a]) => pure_bif(PureBifOp::TupleSize, std::slice::from_ref(a))?,
            ("element", [_, _]) => pure_bif(PureBifOp::Element, args)?,
            ("length", [a]) => {
                let (mut rest, mut n) = (a, 0);
                while let V::Cons(c) = rest {
                    (rest, n) = (&c.1, n + 1);
                }
                matches!(rest, V::Nil).then(|| int(n))
            }
            ("abs", [V::Int(i)]) => Some(V::Int(i.abs())),
            ("abs", [V::Float(f)]) => Some(V::Float(f.abs())),
            ("abs", _) => None,
            ("round", [V::Float(f)]) => BigInt::from_f64(f.round()).map(V::Int),
            ("trunc", [V::Float(f)]) => BigInt::from_f64(f.trunc()).map(V::Int),
            ("ceil", [V::Float(f)]) => BigInt::from_f64(f.ceil()).map(V::Int),
            ("floor", [V::Float(f)]) => BigInt::from_f64(f.floor()).map(V::Int),
            ("round" | "trunc" | "ceil" | "floor", [a]) => {
                matches!(a, V::Int(_)).then(|| a.clone())
            }
            ("float", [a]) => to_float(a).map(V::Float),
            ("map_size" | "map_get" | "is_map_key", _) => {
                return Err(Stop::Skipped("map"));
            }
            ("not", [a]) => truth(a).map(|a| boolean(!a)),
            ("and", _) => both(|a, b| a && b),
            ("or", _) => both(|a, b| a || b),
            ("xor", _) => both(|a, b| a != b),
            ("is_integer", [a, V::Int(low), V::Int(high)]) => {
                Some(boolean(matches!(a, V::Int(i) if low <= i && i <= high)))
            }
            ("is_integer", [_]) => test(TestOp::IsInteger)?,
            ("is_float", [_]) => test(TestOp::IsFloat)?,
            ("is_number", [_]) => test(TestOp::IsNumber)?,
            ("is_atom", [_]) => test(TestOp::IsAtom)?,
            ("is_list", [_]) => test(TestOp::IsList)?,
            ("is_tuple", [_]) => test(TestOp::IsTuple)?,
            ("is_binary", [_]) => test(TestOp::IsBinary)?,
            ("==" | "/=" | "=<" | ">", [a, b]) => {
                let order = cmp(a, b, false);
                Some(boolean(match name.as_str() {
                    "==" => order.is_eq(),
                    "/=" => order.is_ne(),
                    "=<" => order.is_le(),
                    _ => order.is_gt(),
                }))
            }
            ("=:=", [_, _]) => test(TestOp::IsEqExact)?,
            ("=/=", [_, _]) => test(TestOp::IsNeExact)?,
            ("<", [_, _]) => test(TestOp::IsLt)?,
            (">=", [_, _]) => test(TestOp::IsGe)?,
            ("is_bitstring", [_]) => test(TestOp::IsBitstr)?,
            ("is_boolean", [_]) => test(TestOp::IsBoolean)?,
            ("is_pid", [_]) => test(TestOp::IsPid)?,
            ("is_port", [_]) => test(TestOp::IsPort)?,
            ("is_reference", [_]) => test(TestOp::IsReference)?,
            ("is_map", [_]) => test(TestOp::IsMap)?,
            ("is_function", [_]) => test(TestOp::IsFunction)?,
            ("min", [_, _]) => pure_bif(PureBifOp::Min, args)?,
            ("max", [_, _]) => pure_bif(PureBifOp::Max, args)?,
            ("self", []) => Some(V::Pid),
            ("+", [a, b]) => binary(ArithOp::Add, a, b)?,
            ("-", [a, b]) => binary(ArithOp::Sub, a, b)?,
            ("*", [a, b]) => binary(ArithOp::Mul, a, b)?,
            ("/", [a, b]) => binary(ArithOp::Div, a, b)?,
            ("div", [a, b]) => binary(ArithOp::IntDiv, a, b)?,
            ("rem", [a, b]) => binary(ArithOp::Rem, a, b)?,
            ("binary_part", [V::Bits(bits), V::Int(from), V::Int(len)])
                if bits.len().is_multiple_of(8) =>
            {
                // A negative length takes the bytes before the position.
                let (first, last) = (
                    from.min(&(from + len)).clone(),
                    from.max(&(from + len)).clone(),
                );
                match (first.to_usize(), last.to_usize()) {
                    (Some(first), Some(last)) if last * 8 <= bits.len() => {
                        Some(V::Bits(Rc::new(bits[first * 8..last * 8].to_vec())))
                    }
                    _ => None,
                }
            }
            ("binary_part", [_, _, _]) => None,
            _ => return Err(Stop::Skipped("guard BIF")),
        };
        Ok(known)
    }
}

/// The function name of a guard BIF.
fn guard_bif_name(bif_fn: u64) -> String {
    crate::facts::ubif2mfa(bif_fn).map_or_else(
        || "unknown".to_owned(),
        |(_, name, _)| arinsal_term::global_atoms().text(name).to_owned(),
    )
}

/// The bits of `bytes`, most significant first.
fn bits_of(bytes: &[u8]) -> Vec<bool> {
    bytes
        .iter()
        .flat_map(|byte| (0..8).rev().map(move |k| byte >> k & 1 == 1))
        .collect()
}

/// The low `n` bits of `v`, most significant first.
fn low_bits(v: &BigInt, n: usize) -> Vec<bool> {
    let v: BigInt = v & ((BigInt::from(1) << n) - 1u8);
    (0..n as u64).rev().map(|k| v.bit(k)).collect()
}

/// A field with its most significant bit first, or such bits as the field: little endian takes
/// whole bytes from the least significant, the rest on top.
fn in_order(field: &[bool], flags: u8) -> Vec<bool> {
    if flags & (BSF_LITTLE | BSF_NATIVE) != 0 {
        field.chunks(8).rev().flatten().copied().collect()
    } else {
        field.to_vec()
    }
}

/// The number as the field of a little endian segment: the bits left over from whole bytes are
/// the top ones and come last.
fn field_of(v: &BigInt, n: usize, flags: u8) -> Vec<bool> {
    let bits = low_bits(v, n);
    if flags & (BSF_LITTLE | BSF_NATIVE) != 0 {
        bits.rchunks(8).flatten().copied().collect()
    } else {
        bits
    }
}

fn half_to_f64(half: u16) -> f64 {
    let (sign, exponent, fraction) = (half >> 15, half >> 10 & 31, f64::from(half & 1023));
    let magnitude = match exponent {
        0 => fraction * 2f64.powi(-24),
        31 => return f64::INFINITY,
        e => (1.0 + fraction / 1024.0) * 2f64.powi(i32::from(e) - 15),
    };
    if sign == 1 { -magnitude } else { magnitude }
}

/// A Unicode scalar value.
fn scalar(v: &V) -> Option<char> {
    match v {
        V::Int(i) => i.to_u32().and_then(char::from_u32),
        _ => None,
    }
}

fn bytes_at(bits: &[bool], n: usize) -> Option<Vec<u8>> {
    let byte = |b: &[bool]| b.iter().fold(0u8, |acc, &bit| acc << 1 | u8::from(bit));
    Some(bits.get(..n * 8)?.chunks(8).map(byte).collect())
}

/// The first character of UTF-8 text and its length in bits.
fn utf8_char(bits: &[bool]) -> Option<(u32, usize)> {
    (1..=4).find_map(|n| {
        let bytes = bytes_at(bits, n)?;
        let char = std::str::from_utf8(&bytes).ok()?.chars().next()?;
        Some((char.into(), n * 8))
    })
}

/// The first character of UTF-16 text and its length in bits.
fn utf16_char(bits: &[bool], flags: u8) -> Option<(u32, usize)> {
    [2, 4].into_iter().find_map(|n| {
        let units = bytes_at(bits, n)?;
        let units = units.as_chunks::<2>().0.iter().map(|&unit| {
            if flags & (BSF_LITTLE | BSF_NATIVE) != 0 {
                u16::from_le_bytes(unit)
            } else {
                u16::from_be_bytes(unit)
            }
        });
        let char = char::decode_utf16(units).next()?.ok()?;
        (char.len_utf16() * 2 == n).then(|| (char.into(), n * 8))
    })
}

/// The bits of one segment of a binary under construction, none where its value or size is wrong.
fn construct(
    frame: &Frame<'_>,
    segment: &BsCreateSegment,
    strings: &mut impl Iterator<Item = Vec<bool>>,
) -> Step<Option<Vec<bool>>> {
    let kind = atom_text(segment.kind_atom);
    if kind == "string" {
        return Ok(strings.next());
    }
    let src = frame.get(segment.src.expect("a segment's value"))?;
    let size = segment.size.map(|size| frame.get(size)).transpose()?;
    let bits = match &size {
        Some(V::Int(n)) => match n.to_usize() {
            Some(n) if n < 1 << 20 => Some(n * usize::from(segment.unit)),
            Some(_) => return Err(Stop::Skipped("large segment")),
            None => return Ok(None),
        },
        // `all`, or no size at all.
        Some(V::Atom(_)) | None => None,
        Some(_) => return Ok(None),
    };
    let flags = segment.flags;
    Ok(match (kind, &src, bits) {
        ("integer", V::Int(v), Some(n)) => Some(field_of(v, n, flags)),
        ("float", _, Some(n)) => to_float(&src).and_then(|f| {
            let word = match n {
                64 => f.to_bits(),
                32 if (f as f32).is_finite() => u64::from((f as f32).to_bits()),
                // Any field of that size that depends on the number alone will do.
                16 if f.abs() < 65504.0 => (f as f32).to_bits() as u64 >> 13 & 0x3fff,
                _ => return None,
            };
            Some(field_of(&BigInt::from(word), n, flags))
        }),
        ("binary" | "append" | "private_append", V::Bits(b), Some(n)) => {
            b.get(..n).map(<[bool]>::to_vec)
        }
        ("binary" | "append" | "private_append", V::Bits(b), None) => b
            .len()
            .is_multiple_of(usize::from(segment.unit.max(1)))
            .then(|| b.to_vec()),
        ("utf8", v, _) => scalar(v).map(|c| bits_of(c.encode_utf8(&mut [0; 4]).as_bytes())),
        ("utf16", v, _) => scalar(v).map(|c| {
            let mut out = Vec::new();
            for unit in c.encode_utf16(&mut [0; 2]) {
                out.extend(field_of(&BigInt::from(*unit), 16, flags));
            }
            out
        }),
        ("utf32", v, _) => scalar(v).map(|c| field_of(&BigInt::from(u32::from(c)), 32, flags)),
        _ => None,
    })
}

fn to_float(v: &V) -> Option<f64> {
    match v {
        V::Int(i) => i.to_f64().filter(|f| f.is_finite()),
        V::Float(f) => Some(*f),
        _ => None,
    }
}

fn binary(op: ArithOp, l: &V, r: &V) -> Step<Option<V>> {
    if let (V::Int(l), V::Int(r)) = (l, r) {
        let shift = |v: &BigInt, by: &BigInt| -> Step<Option<V>> {
            let Some(by) = by.to_i64().filter(|n| n.abs() < 4096) else {
                return Err(Stop::Skipped("large shift"));
            };
            Ok(Some(V::Int(if by >= 0 { v << by } else { v >> -by })))
        };
        return Ok(Some(V::Int(match op {
            ArithOp::Add => l + r,
            ArithOp::Sub => l - r,
            ArithOp::Mul => l * r,
            ArithOp::IntDiv | ArithOp::Rem | ArithOp::Div if r.is_zero() => return Ok(None),
            ArithOp::IntDiv => l / r,
            ArithOp::Rem => l % r,
            ArithOp::Band => l & r,
            ArithOp::Bor => l | r,
            ArithOp::Bxor => l ^ r,
            ArithOp::Bsl => return shift(l, r),
            ArithOp::Bsr => return shift(l, &-r),
            ArithOp::Div => {
                let (Some(l), Some(r)) = (l.to_f64(), r.to_f64()) else {
                    return Ok(None);
                };
                return Ok(Some(l / r).filter(|f| f.is_finite()).map(V::Float));
            }
        })));
    }
    let (Some(l), Some(r)) = (to_float(l), to_float(r)) else {
        return Ok(None);
    };
    let result = match op {
        ArithOp::Add => l + r,
        ArithOp::Sub => l - r,
        ArithOp::Mul => l * r,
        ArithOp::Div => l / r,
        _ => return Ok(None),
    };
    Ok(Some(result).filter(|f| f.is_finite()).map(V::Float))
}

fn pure_bif(op: PureBifOp, args: &[V]) -> Step<Option<V>> {
    Ok(match (op, args) {
        (PureBifOp::Min, [a, b]) => Some(if cmp(a, b, false).is_le() { a } else { b }.clone()),
        (PureBifOp::Max, [a, b]) => Some(if cmp(a, b, false).is_ge() { a } else { b }.clone()),
        (PureBifOp::Hd, [V::Cons(c)]) => Some(c.0.clone()),
        (PureBifOp::Tl, [V::Cons(c)]) => Some(c.1.clone()),
        (PureBifOp::Element, [V::Int(i), V::Tuple(e)]) => i
            .to_usize()
            .and_then(|i| i.checked_sub(1))
            .and_then(|i| e.get(i).cloned()),
        (PureBifOp::TupleSize, [V::Tuple(e)]) => Some(int(e.len() as i64)),
        (PureBifOp::ByteSize, [V::Bits(b)]) => Some(int(b.len().div_ceil(8) as i64)),
        (PureBifOp::BitSize, [V::Bits(b)]) => Some(int(b.len() as i64)),
        (PureBifOp::ByteSize | PureBifOp::BitSize, [V::Ctx(_)]) => {
            return Err(Stop::Skipped("size of a context"));
        }
        (PureBifOp::SelfPid, []) => Some(V::Pid),
        (PureBifOp::Node0 | PureBifOp::Node1, _) => return Err(Stop::Skipped("node")),
        (PureBifOp::IsEqExact, [a, b]) => Some(boolean(cmp(a, b, true).is_eq())),
        (PureBifOp::IsNeExact, [a, b]) => Some(boolean(cmp(a, b, true).is_ne())),
        (PureBifOp::IsGe, [a, b]) => Some(boolean(cmp(a, b, false).is_ge())),
        (PureBifOp::IsLt, [a, b]) => Some(boolean(cmp(a, b, false).is_lt())),
        _ => None,
    })
}

fn holds(test: TestOp, args: &[V]) -> Step<bool> {
    let order = |exact| cmp(&args[0], &args[1], exact);
    if let Some(ctx @ V::Ctx(_)) = args.first() {
        return broken(format!("{test:?} of {ctx:?}"));
    }
    Ok(match (test, args.first()) {
        (TestOp::IsSelfExport { .. }, _) => true,
        (TestOp::IsLt, _) => order(false) == Ordering::Less,
        (TestOp::IsGe, _) => order(false) != Ordering::Less,
        (TestOp::IsEq, _) => order(false).is_eq(),
        (TestOp::IsNe, _) => order(false).is_ne(),
        (TestOp::IsEqExact, _) => order(true).is_eq(),
        (TestOp::IsNeExact, _) => order(true).is_ne(),
        (_, Some(V::Opaque(_))) => return Err(Stop::Skipped("test of a map or fun")),
        (TestOp::IsSmall, Some(v)) => is_small(v),
        (TestOp::IsInteger, Some(V::Int(_)))
        | (TestOp::IsFloat, Some(V::Float(_)))
        | (TestOp::IsNumber, Some(V::Int(_) | V::Float(_)))
        | (TestOp::IsAtom, Some(V::Atom(_)))
        | (TestOp::IsPid, Some(V::Pid))
        | (TestOp::IsNil, Some(V::Nil))
        | (TestOp::IsBitstr, Some(V::Bits(_)))
        | (TestOp::IsList, Some(V::Nil | V::Cons(_)))
        | (TestOp::IsNonemptyList, Some(V::Cons(_)))
        | (TestOp::IsTuple, Some(V::Tuple(_))) => true,
        (TestOp::IsBinary, Some(V::Bits(b))) => b.len().is_multiple_of(8),
        (TestOp::IsBoolean, Some(V::Atom(w))) => matches!(atom_text(*w), "true" | "false"),
        (TestOp::IsTupleOfArity(n) | TestOp::TestArity(n), Some(V::Tuple(e))) => {
            e.len() == n as usize
        }
        (TestOp::IsTaggedTuple { arity, tag }, Some(V::Tuple(e))) => {
            e.len() == arity as usize && matches!(e.first(), Some(V::Atom(w)) if *w == tag)
        }
        (TestOp::IsIntInRange { min, max }, Some(v @ V::Int(_))) => {
            cmp(&immed(min), v, true).is_le() && cmp(v, &immed(max), true).is_le()
        }
        (TestOp::IsIntGe { min }, Some(v @ V::Int(_))) => cmp(&immed(min), v, true).is_le(),
        _ => false,
    })
}
