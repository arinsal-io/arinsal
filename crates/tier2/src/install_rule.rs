//! Beyond erts: the install rule per path. A region is installed only if, on a hot path, it removes
//! baseline instructions, and costs more than baseline on none. The code generator records, per
//! emitted block, the baseline checks it and the builder removed there, how the block's code ends
//! and which edges it can take ([`PathRecords`]), and what every entry into the region adds; this
//! module walks the paths a hot function repeats and decides ([`PathVerdict`]).
//!
//! The hot paths are the ones the function's recursion runs. From a loop head: the iterations
//! (paths back to the head, or out to baseline code that leads back to it). From the entry,
//! charged with what an entry adds: every path when the function has no recursion at all, and
//! otherwise the paths that reach a recursion edge, a body-recursive self call or a local tail
//! call whose target calls this function back (a recursion through several functions enters
//! this one at its entry on every round). A path that leaves for baseline code at an operation
//! the region does not contain makes the baseline re-run everything since that exit's
//! re-execution point, so it keeps only what came before; one that keeps nothing costs more
//! than baseline (the region's work, the exit stub, the work again). Paths that only raise
//! (`function_clause` and the other failing guards) are on no hot path.
// Anchors: a path-blind count would install regions that exit on their hot path;
// erts/emulator/beam/jit/x86/instr_call.cpp
// (emit_i_call_only: the self call a rotated back edge replaces), OTP-29.1.1.

use arinsal_opt_ir::{FunctionIr, IrOp, Terminator};
use smallvec::SmallVec;

/// How a block's region code ends.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PathEnd {
    /// The block is not emitted: no path reaches it.
    #[default]
    NotEmitted,
    /// To baseline code at the dominating re-execution point: an operation or terminator the
    /// region does not contain, or an arithmetic operation whose operand is never small.
    Exit,
    /// Only by raising: a guard that always fails, an `ExitToBaseline` terminator.
    Raise,
    /// Out of the function: a return or a tail call; `recursive` for a local tail call whose
    /// target calls this function back.
    Leave { recursive: bool },
    /// Over its taken edges.
    Edges,
}

/// One emitted block of a region, as the code generator emitted it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PathBlock {
    pub end: PathEnd,
    /// Baseline checks removed in the block's code.
    pub removed: u32,
    /// Instructions the block's code adds to the baseline's, including cursor accesses and
    /// copies into or out of baseline registers.
    pub added: u32,
    /// Whether the block starts at a re-execution point (a later exit keeps what came before).
    pub commits: bool,
    /// The covered edges the block's code can take, for [`PathEnd::Edges`].
    pub succs: SmallVec<[usize; 2]>,
}

/// The per-block records of one region, filled by the code generator.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PathRecords {
    pub blocks: Vec<PathBlock>,
    /// The blocks in emission order (every forward edge goes to a later block).
    pub order: Vec<usize>,
    /// Instructions every entry into the region runs that the baseline entry does not: the
    /// linked prologue's jump to the region and the self loop's entry type tests.
    pub entry_added: u32,
    /// Baseline instructions each covered back edge into the self loop head removes: the
    /// self call's jump when the head is rotated, and one load per loop-carried value the
    /// head receives in a register (the baseline reads it from its X register).
    pub back_edge_removed: u32,
}

impl PathRecords {
    /// Records for a function of `nb` blocks.
    pub fn new(nb: usize) -> Self {
        Self {
            blocks: vec![PathBlock::default(); nb],
            order: Vec::with_capacity(nb),
            entry_added: 0,
            back_edge_removed: 0,
        }
    }
}

/// The install rule's reading of a region's hot paths.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PathVerdict {
    /// Hot paths found.
    pub hot_paths: usize,
    /// The most baseline instructions one hot path removes, net of what it adds.
    pub best_removed: i64,
    /// Hot paths that cost more than baseline: they add more than they remove, or leave for
    /// baseline code having removed nothing they keep.
    pub losing_paths: usize,
}

impl PathVerdict {
    /// The install rule: some hot path removes baseline instructions and none costs more than
    /// baseline.
    pub const fn admits(&self) -> bool {
        self.best_removed > 0 && self.losing_paths == 0
    }

    fn path(&mut self, net: i64, exits: bool) {
        self.hot_paths += 1;
        self.best_removed = self.best_removed.max(net);
        if net < 0 || (exits && net == 0) {
            self.losing_paths += 1;
        }
    }
}

/// Net removals carried along the paths into a block: the most and the fewest in total, and
/// the most and the fewest committed by a re-execution point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Carried {
    max_total: i64,
    min_total: i64,
    max_kept: i64,
    min_kept: i64,
}

impl Carried {
    const fn start(added: i64) -> Self {
        Self {
            max_total: -added,
            min_total: -added,
            max_kept: -added,
            min_kept: -added,
        }
    }

    fn merge(self, o: Self) -> Self {
        Self {
            max_total: self.max_total.max(o.max_total),
            min_total: self.min_total.min(o.min_total),
            max_kept: self.max_kept.max(o.max_kept),
            min_kept: self.min_kept.min(o.min_kept),
        }
    }
}

/// Whether block `b` calls the function itself (body recursion).
fn has_self_call(ir: &FunctionIr, b: usize) -> bool {
    ir.blocks[b].insts.iter().any(|i| {
        matches!(
            i.op,
            IrOp::CallLocal { is_self: true, .. } | IrOp::CallExt { is_self: true, .. }
        )
    })
}

/// Whether block `b` ends in a local tail call whose target calls this function back.
fn has_recursive_tail_call(ir: &FunctionIr, b: usize) -> bool {
    matches!(
        ir.blocks[b].term,
        Terminator::TailCallLocal {
            recursive: true,
            ..
        }
    )
}

/// Whether block `from` reaches, over every edge of the IR (the baseline's paths too), a self
/// call, a recursive tail call or an edge into `head`, without passing `head`.
fn recurs(ir: &FunctionIr, from: usize, head: Option<usize>) -> bool {
    let mut seen = vec![false; ir.blocks.len()];
    let mut work = vec![from];
    while let Some(b) = work.pop() {
        if seen[b] {
            continue;
        }
        seen[b] = true;
        if has_self_call(ir, b) || has_recursive_tail_call(ir, b) {
            return true;
        }
        let mut back = false;
        ir.blocks[b].term.for_each_succ(|s| {
            if Some(s.index()) == head {
                back = true;
            } else {
                work.push(s.index());
            }
        });
        if back {
            return true;
        }
    }
    false
}

/// Applies the install rule's path walks to the region of `ir` recorded in `rec`.
pub fn verdict(ir: &FunctionIr, rec: &PathRecords) -> PathVerdict {
    let emitted = |b: usize| rec.blocks[b].end != PathEnd::NotEmitted;
    let self_head = ir.self_loop_head.map(|h| h.index());
    let mut heads: Vec<usize> = self_head
        .into_iter()
        .chain(
            ir.blocks
                .iter()
                .filter(|b| b.is_loop_header)
                .map(|b| b.id.index()),
        )
        .collect();
    heads.sort_unstable();
    heads.dedup();
    let blocks = 0..ir.blocks.len();
    let body_recursive = blocks.clone().any(|b| has_self_call(ir, b));
    let tail_recursive = blocks.clone().any(|b| has_recursive_tail_call(ir, b));
    let mut out = PathVerdict::default();
    for &h in heads.iter().filter(|&&h| emitted(h)) {
        let walk = Walk {
            ir,
            rec,
            heads: &heads,
            head: Some(h),
            self_head,
            every: false,
        };
        walk.run(h, 0, &mut out);
    }
    if heads.is_empty() || body_recursive || tail_recursive {
        let walk = Walk {
            ir,
            rec,
            heads: &heads,
            head: self_head,
            self_head,
            every: heads.is_empty() && !body_recursive && !tail_recursive,
        };
        walk.run(ir.entry.index(), i64::from(rec.entry_added), &mut out);
    }
    out
}

/// The decision the install rule can take from the IR before any code is generated: `false` when no
/// hot path can remove baseline work even if every check the code generator may fold or omit is
/// removed, so the region would never be installed. Every path the walks count visits a block at
/// most once and is charged its entry's additions when it starts at the entry, so the sum of every
/// block's most removable checks, plus the most a back edge into the self loop head removes, bounds
/// the best path from above.
// Anchor: HotSpot `share/opto/compile.cpp` (Compile::Compile bails out before code generation
// once the method is known not to pay off).
#[inline(never)]
pub fn may_remove_work(ir: &FunctionIr, entry_added: u32) -> bool {
    use arinsal_opt_ir::IrOp as Op;
    let mut most: i64 = 0;
    for blk in &ir.blocks {
        most += i64::from(blk.removed_checks);
        // The baseline binary-matching instruction the last op came from.
        let mut bs_pc = None;
        for inst in &blk.insts {
            // What `lower.rs` counts as removed: a decided guard, an operand tag test a
            // dominating region check made unnecessary, a heap test an earlier one covers.
            most += match inst.op {
                Op::Guard { .. } | Op::UnaryArith { .. } | Op::TestHeap { .. } => 1,
                Op::Allocate { .. } => 1,
                Op::Arith { .. } => 2,
                Op::MulAdd { .. } => 3,
                // `element/2`'s small, boxed and range tests (`emit_tier2_element`).
                Op::PureBif {
                    op: arinsal_opt_ir::PureBifOp::Element,
                    ..
                } => 3,
                _ => 0,
            };
            // A binary-matching instruction's position load and store, which a cursor
            // replaces (`lower.rs` `count_bs_position`).
            if inst.op.match_ctx().is_some() && bs_pc != Some(inst.baseline_pc) {
                bs_pc = Some(inst.baseline_pc);
                most += 2;
            }
        }
        // The `bs_start_match3` of a loop head over a binary moves onto the entry edges
        // (`codegen/bs_peel.rs`): its context test leaves every iteration.
        if blk.is_loop_header
            && blk
                .insts
                .iter()
                .any(|i| matches!(i.op, Op::BsStartMatch { .. }))
        {
            most += 1;
        }
        most += match &blk.term {
            Terminator::Branch { .. } => 1,
            // A folded switch, or each arm the facts rule out.
            Terminator::Switch { cases, .. } => 1 + cases.len() as i64,
            _ => 0,
        };
    }
    let heads = ir.self_loop_head.is_some() || ir.blocks.iter().any(|b| b.is_loop_header);
    if let Some(h) = ir.self_loop_head {
        // The rotated head's jump and one load per register-carried phi.
        most += 1 + ir.blocks[h.index()].phis.len() as i64;
    }
    // Without a loop head the only walk starts at the entry, charged with its additions.
    if !heads {
        most -= i64::from(entry_added);
    }
    most > 0
}

/// One walk over the paths from a start.
struct Walk<'a> {
    ir: &'a FunctionIr,
    rec: &'a PathRecords,
    heads: &'a [usize],
    /// The loop head whose back edges end an iteration.
    head: Option<usize>,
    self_head: Option<usize>,
    /// Every path that does not raise is hot (a function without recursion).
    every: bool,
}

impl Walk<'_> {
    fn run(&self, start: usize, added: i64, out: &mut PathVerdict) {
        let (ir, rec) = (self.ir, self.rec);
        let mut into: Vec<Option<Carried>> = vec![None; ir.blocks.len()];
        into[start] = Some(Carried::start(added));
        let Some(from) = rec.order.iter().position(|&b| b == start) else {
            return;
        };
        for &b in &rec.order[from..] {
            let Some(mut c) = into[b] else {
                continue;
            };
            let blk = &rec.blocks[b];
            if blk.commits {
                c.max_kept = c.max_total;
                c.min_kept = c.min_total;
            }
            let net = i64::from(blk.removed) - i64::from(blk.added);
            c.max_total += net;
            c.min_total += net;
            match blk.end {
                PathEnd::NotEmitted | PathEnd::Raise => {}
                PathEnd::Exit => {
                    if self.every || recurs(ir, b, self.head) {
                        out.path(c.max_kept, true);
                        if c.max_kept != c.min_kept {
                            out.path(c.min_kept, true);
                        }
                    }
                }
                PathEnd::Leave { recursive } => {
                    if self.every || recursive {
                        out.path(c.max_total, false);
                        if c.max_total != c.min_total {
                            out.path(c.min_total, false);
                        }
                    }
                }
                PathEnd::Edges => {
                    // The entry's edge into the self loop head starts the first iteration.
                    let entry_edge = b == ir.entry.index();
                    for &s in &blk.succs {
                        if Some(s) == self.head && !entry_edge {
                            // An iteration that stays in the region.
                            let back = if Some(s) == self.self_head {
                                i64::from(rec.back_edge_removed)
                            } else {
                                0
                            };
                            out.path(c.max_total + back, false);
                            if c.max_total != c.min_total {
                                out.path(c.min_total + back, false);
                            }
                        } else if !self.heads.contains(&s) || Some(s) == self.head {
                            into[s] = Some(into[s].map_or(c, |prev| prev.merge(c)));
                        }
                        // An edge into another loop's head starts that loop's own walk.
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
