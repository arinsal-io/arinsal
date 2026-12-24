//! What the lowering decides from the final IR before it emits code: where a region stops and
//! exits, the loop's typed phis, and the facts each instruction is emitted with, which decide the
//! tag tests and overflow checks its code leaves out.

use crate::codegen::homes::HomePlan;
use crate::codegen::lower::{
    emission_order, facts_after, incoming_facts, narrow_by_op_hints, term_edge_facts,
};
use crate::facts::BlockFacts;
use crate::self_loop::LoopPlan;
use arinsal_opt_ir::{FunctionIr, TypeFact, ValueId};
use std::collections::{HashMap, HashSet};

pub(super) struct Region {
    pub homes: HomePlan,
    pub loop_plan: Option<LoopPlan>,
    /// The facts before each instruction of each block and before its terminator. Shorter where
    /// an instruction always leaves the region, empty for a block no edge reaches.
    pub facts: Vec<Vec<BlockFacts>>,
}

impl Region {
    /// The walk of [`emit_ir_into_assembler`](crate::codegen::emit_ir_into_assembler) over
    /// `ir` with the functions it takes its facts from.
    pub(super) fn new(
        ir: &FunctionIr,
        homes: HomePlan,
        op_hints: &HashMap<u32, [TypeFact; 2]>,
    ) -> Self {
        let base_ty = |v: ValueId| ir.values[v.index()].ty;
        let nb = ir.blocks.len();
        let loop_plan = LoopPlan::build(ir, &homes, true);
        let mut facts = vec![Vec::new(); nb];
        let mut edges: HashMap<(usize, usize), (BlockFacts, HashSet<ValueId>)> = HashMap::new();
        let mut done = vec![false; nb];
        for b in emission_order(ir, &homes) {
            let blk = &ir.blocks[b];
            let head = loop_plan.as_ref().filter(|lp| lp.head == b);
            let reached = b == homes.entry
                || homes.preds[b]
                    .iter()
                    .any(|p| edges.contains_key(&(p.index(), b)));
            if !reached {
                done[b] = true;
                continue;
            }
            let (mut cur, mut small) = match head {
                Some(lp) => (lp.head_facts(ir), lp.typed_small()),
                None => incoming_facts(&homes, b, &edges, &done, base_ty),
            };
            for &(v, fact) in &blk.facts {
                cur.narrow(v, fact, base_ty);
            }
            let limit = homes.block_stop[b].unwrap_or(blk.insts.len());
            let mut passes = true;
            for inst in &blk.insts[..limit] {
                narrow_by_op_hints(inst, &mut cur, op_hints, base_ty);
                facts[b].push(cur.clone());
                passes = facts_after(inst, &mut cur, &mut small, base_ty);
                if !passes {
                    break;
                }
            }
            if passes {
                facts[b].push(cur.clone());
                if homes.block_stop[b].is_none() {
                    for (to, facts) in term_edge_facts(blk, &cur, base_ty) {
                        edges.insert((b, to), (facts, small.clone()));
                    }
                }
            }
            done[b] = true;
        }
        Self {
            homes,
            loop_plan,
            facts,
        }
    }
}
