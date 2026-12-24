//! Beyond erts: the loop head of a self tail call.
//!
//! The IR builder already turns a self tail call (`i_call_only`, `i_call_last` to the function's
//! own entry) into a back edge to the loop head, whose phis carry the argument registers and whose
//! `check_yield` charges the one reduction the baseline call charges in `i_test_yield`. This module
//! adds what makes the loop cheaper than the baseline call without changing what any baseline state
//! looks like:
//!
//! - **Typed loop phis.** [`LoopPlan::build`] assumes, for each phi a test or arithmetic in the
//!   loop reads, the type the back edges give it (a small integer, a tuple of one arity, a
//!   cons) and propagates the codegen's own facts (`lower::facts_after`, the same transfer
//!   emission uses, region checks included) around the loop under that assumption. A phi whose
//!   back-edge input is not proved to have the assumed type on every back edge loses its
//!   assumption, and the propagation reruns until no assumption is dropped: a fact that does
//!   not hold on the back edge is never assumed. The entry edge proves the surviving types
//!   with one test each in the preheader, exiting to the region entry (the baseline function
//!   entry, before anything ran) when a value has another type. Inside the loop the tag tests
//!   on those phis go.
//! - **Rotation.** A back edge re-runs the loop head's reduction test and branch in place
//!   instead of jumping to the head, so a list loop ends each iteration with `dec FCALLS; jle;
//!   test; je body` and no `jmp`. The branch jumps to the loop body on the taken side: on its
//!   failing side when the body is the else successor, with the test's jump-on-pass form when
//!   it is the then successor.
//! - **Sunk loop-carried values.** [`sink_loop_carried`] moves the definition of a back-edge
//!   input computed from the phi it replaces (`T` of `[_ | T]`, `N - 1`) to the end of its block,
//!   after the iteration's exits: the old value dies at the definition, so the register
//!   allocator gives the new one the phi's register and the back edge moves nothing.
//!
//! Reductions, exits, tracing and code loading stay as the baseline call: the reduction test exits
//! to the loop head's re-execution point (the function entry with FCALLS one higher), so the
//! baseline `i_test_yield` charges the call and yields there with the same X registers. A
//! breakpoint or trace pattern set on the function unlinks the region and its thread-progress wait
//! completes only after the looping process was scheduled out, which a region does only through a
//! baseline exit; so after `erlang:trace_pattern/3` returns, every call is traced exactly as in
//! erts (`erl_bif_trace.c` staged breakpoints). Code loading needs nothing: a local self call never
//! changes instance, in erts either.
//!
//! A self tail call through the export (`i_call_ext_only`/`i_call_ext_last` naming the
//! function's own `{M, F, A}`, `?MODULE:f(...)`) is a back edge only while the export resolves
//! to this function: the builder ends the block with the `IsSelfExport` test, which loads
//! `export->addresses[active_code_ix]` as `i_call_ext_only` does and compares it with the
//! function's entry. A global call trace (the export points to its trace trampoline), a newer
//! instance of the module and `save_calls` (`active_code_ix` is `ERTS_SAVE_CALLS_CODE_IX`)
//! fail it, and the region makes the call exactly as `i_call_ext_only` would.
// Anchors: V8 `maglev-graph-builder.cc` loop phis with types merged at the back edge
// (`MergePointInterpreterFrameState::MergeLoop`, a phi whose back-edge type does not fit is
// re-typed, never assumed); LLVM `LoopRotation.cpp` (rotate the header test to the latch).

use arinsal_opt_ir::{Block, BlockId, FunctionIr, IrInst, IrOp, Terminator, ValueId};

/// Whether `op` may move later in its block: a pure operation, or one whose only effect is an
/// exit to a re-execution point that dominates its original position (so the state it exits
/// with holds wherever it runs later in the block).
fn movable(op: &IrOp) -> bool {
    matches!(
        op,
        IrOp::GetHd(_)
            | IrOp::GetTl(_)
            | IrOp::GetTupleElement { .. }
            | IrOp::Arith { .. }
            | IrOp::MulAdd { .. }
            | IrOp::UnaryArith { .. }
    )
}

/// Whether a movable operation may pass `op`: `op` is pure, or only exits to a re-execution
/// point that dominates it (whose state cannot hold the moved value, defined before it).
/// Re-execution markers, heap and frame operations and anything with an effect stay ordered.
/// Arithmetic that a failing operation moved past is told so ([`run_ahead`]).
fn passable(op: &IrOp) -> bool {
    movable(op)
        || matches!(
            op,
            IrOp::Guard { .. } | IrOp::MakeCons { .. } | IrOp::MakeTuple(_)
        )
}

/// `op` now runs before an operation the baseline runs first, and that one may fail. `op` may
/// then neither raise itself (the baseline raises for the other operation) nor use the
/// compiler's types of its operands, which hold only once the other one succeeded
/// (`{gc_bif,'bxor',_,_,[A,B],_}`, then `{gc_bif,'+',_,_,[{tr,A,integer},{tr,B,integer}],_}`):
/// it exits, and the baseline runs both in their order.
fn run_ahead(op: &mut IrOp) {
    if let IrOp::Arith { raises, .. } | IrOp::UnaryArith { raises, .. } = op {
        *raises = false;
    }
}

/// Whether `op` fails on some operands.
fn can_fail(op: &IrOp) -> bool {
    matches!(
        op,
        IrOp::Arith { .. } | IrOp::MulAdd { .. } | IrOp::UnaryArith { .. }
    )
}

/// Moves each back-edge input of the self loop head that is computed from the phi it replaces,
/// while the phi is still read after it (by an instruction or the exit state of one), to the
/// end of its block, keeping the moved definitions in their order (see the module
/// documentation). `func.self_loop_head` names the loop; other blocks are left alone.
pub fn sink_loop_carried(func: &mut FunctionIr) {
    let Some(head) = func.self_loop_head else {
        return;
    };
    // Per back-edge block, (phi dst, input) of every phi of the head.
    let mut carried: Vec<(BlockId, Vec<(ValueId, ValueId)>)> = Vec::new();
    for phi in &func.blocks[head.index()].phis {
        for &(from, v) in &phi.inputs {
            if !matches!(func.blocks[from.index()].term, Terminator::Jump(t) if t == head) {
                continue;
            }
            match carried.iter_mut().find(|(b, _)| *b == from) {
                Some((_, list)) => list.push((phi.dst, v)),
                None => carried.push((from, vec![(phi.dst, v)])),
            }
        }
    }
    for (from, list) in carried {
        let reexecs: Vec<(arinsal_opt_ir::ReexecId, Vec<ValueId>)> = func
            .reexecs
            .iter()
            .map(|r| (r.id, r.regs.iter().map(|&(_, v)| v).collect()))
            .collect();
        let exit_reads = |op: &IrOp, v: ValueId| {
            op.reexec_ref().is_some_and(|r| {
                reexecs
                    .iter()
                    .any(|(id, regs)| *id == r && regs.contains(&v))
            })
        };
        let blk = &mut func.blocks[from.index()];
        let moved: Vec<usize> = list
            .iter()
            .filter_map(|&(phi, v)| sink_position(blk, phi, v, &exit_reads))
            .collect();
        if moved.is_empty() {
            continue;
        }
        let insts = std::mem::take(&mut blk.insts);
        let (mut keep, mut tail): (Vec<_>, Vec<_>) = (Vec::new(), Vec::new());
        for (k, mut inst) in insts.into_iter().enumerate() {
            if moved.contains(&k) {
                tail.push(inst);
            } else {
                if tail.iter().any(|t: &IrInst| can_fail(&t.op)) {
                    run_ahead(&mut inst.op);
                }
                keep.push(inst);
            }
        }
        keep.extend(tail);
        blk.insts = keep;
    }
}

/// The index of `v`'s definition in `blk` when it may and should move to the block end: it
/// reads `phi`, is movable past every later instruction, nothing later reads `v`, and `phi`
/// is still read later (by an instruction, or for a definition that cannot exit, by the state
/// a later instruction exits with: `exit_reads`), so moving it ends `phi`'s life at `v`'s
/// definition.
fn sink_position(
    blk: &Block,
    phi: ValueId,
    v: ValueId,
    exit_reads: &impl Fn(&IrOp, ValueId) -> bool,
) -> Option<usize> {
    let k = blk.insts.iter().position(|i| i.dst == Some(v))?;
    let reads = |op: &IrOp, x: ValueId| {
        let mut found = false;
        op.for_each_use(|u| found |= u == x);
        found
    };
    if !reads(&blk.insts[k].op, phi) || !movable(&blk.insts[k].op) {
        return None;
    }
    let later = &blk.insts[k + 1..];
    let blocked = later
        .iter()
        .any(|i: &IrInst| reads(&i.op, v) || !passable(&i.op));
    // An exiting definition keeps `phi` live through any later exit anyway; it moves only past
    // an operand read, so two exiting definitions do not each move past the other's exit.
    let pure = blk.insts[k].op.reexec_ref().is_none();
    let phi_read_later = later
        .iter()
        .any(|i| reads(&i.op, phi) || (pure && exit_reads(&i.op, phi)));
    (!blocked && phi_read_later).then_some(k)
}

pub(crate) use plan::{LoopPlan, Rotation};

mod plan {
    use crate::codegen::homes::{HomePlan, for_each_covered_succ, is_covered_terminator};
    use crate::codegen::lower::{block_out_facts, emission_order};
    use crate::facts::BlockFacts;
    use arinsal_opt_ir::{
        BlockId, FunctionIr, IrOp, ReexecId, Terminator, TestOp, TypeFact, ValueId, type_bits,
    };
    use std::collections::{HashMap, HashSet};

    /// A loop phi typed by [`LoopPlan::build`]: the preheader proves `fact` of `input` with
    /// `test`, the back edges prove it of their inputs.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct TypedPhi {
        pub phi: ValueId,
        pub input: ValueId,
        pub fact: TypeFact,
        pub test: TestOp,
    }

    /// Which successor of the loop head's branch continues the loop (it reaches a back edge
    /// without passing the head); the rotated back edge jumps there.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Rotation {
        Then,
        Else,
    }

    /// The self loop of a region: its head, preheader, typed phis and rotation.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct LoopPlan {
        pub head: usize,
        pub preheader: usize,
        /// The preheader's re-execution point (the region entry), where a failed type test
        /// exits.
        pub entry_reexec: ReexecId,
        pub typed: Vec<TypedPhi>,
        /// `None` when the head is not rotated (it defines values, its branch reaches a back
        /// edge on both sides or on neither, or it ends otherwise).
        pub rotation: Option<Rotation>,
    }

    /// The loop type a phi can carry when the back edge gives it `tf`, with the test that
    /// proves it at the entry.
    fn shape_of(tf: TypeFact) -> Option<(TypeFact, TestOp)> {
        if tf.always_small() {
            Some((TypeFact::SMALL_ANY, TestOp::IsSmall))
        } else if tf.bits == type_bits::TUPLE && tf.tuple.exact {
            Some((
                TypeFact::tuple_exact(tf.tuple.arity, None),
                TestOp::IsTupleOfArity(tf.tuple.arity),
            ))
        } else if tf.bits == type_bits::CONS {
            Some((TypeFact::CONS, TestOp::IsNonemptyList))
        } else {
            None
        }
    }

    impl LoopPlan {
        /// Plans the self loop of `ir`, if its head is reachable and some back edge into it is
        /// covered. Without `speculate` no phi is typed: the recompile of a region whose exits
        /// stormed.
        pub(crate) fn build(ir: &FunctionIr, plan: &HomePlan, speculate: bool) -> Option<Self> {
            let h = ir.self_loop_head?.index();
            let pre = plan.entry;
            if !plan.reachable[h]
                || pre == h
                || plan.block_stop[pre].is_some()
                || !matches!(ir.blocks[pre].term, Terminator::Jump(t) if t.index() == h)
            {
                return None;
            }
            let latches: Vec<usize> = plan.preds[h]
                .iter()
                .map(|b| b.index())
                .filter(|&p| p != pre)
                .collect();
            if latches.is_empty() {
                return None;
            }
            let entry_reexec = ir.blocks[pre].insts.iter().find_map(|i| match i.op {
                IrOp::Reexec(r) => Some(r),
                _ => None,
            })?;
            let order = emission_order(ir, plan);
            let head = &ir.blocks[h];
            let input_on = |phi: usize, from: usize| {
                head.phis[phi]
                    .inputs
                    .iter()
                    .find(|&&(p, _)| p.index() == from)
                    .map(|&(_, v)| v)
            };
            let consumed = consumed_values(ir, plan);
            let base_ty = |v: ValueId| ir.values[v.index()].ty;

            // Candidates: what the back edges give each consumed phi with nothing assumed.
            let (back, _) = back_edge_facts(ir, plan, &order, h, &BlockFacts::default());
            let mut typed: Vec<TypedPhi> = Vec::new();
            for (pi, phi) in head.phis.iter().enumerate() {
                if !speculate || !consumed.contains(&phi.dst) {
                    continue;
                }
                let Some(input) = input_on(pi, pre) else {
                    continue;
                };
                let mut shape: Option<(TypeFact, TestOp)> = None;
                let mut ok = true;
                for &l in &latches {
                    let Some(facts) = back.get(&l) else { continue };
                    let Some(v) = input_on(pi, l) else {
                        ok = false;
                        break;
                    };
                    match (shape_of(facts.get(v, base_ty)), shape) {
                        (Some(s), None) => shape = Some(s),
                        (Some(s), Some(prev)) if s == prev => {}
                        _ => {
                            ok = false;
                            break;
                        }
                    }
                }
                let Some((fact, test)) = shape.filter(|_| ok) else {
                    continue;
                };
                // An entry value that can never pass the test would exit on every call.
                if base_ty(input).meet(fact).is_none() {
                    continue;
                }
                typed.push(TypedPhi {
                    phi: phi.dst,
                    input,
                    fact,
                    test,
                });
            }

            // Fixpoint: drop every assumption a back edge does not prove under the others.
            let taken = loop {
                let assumed = head_facts(&typed, base_ty);
                let (back, taken) = back_edge_facts(ir, plan, &order, h, &assumed);
                let before = typed.len();
                typed.retain(|tp| {
                    let pi = head
                        .phis
                        .iter()
                        .position(|p| p.dst == tp.phi)
                        .expect("typed phi");
                    latches.iter().all(|&l| match back.get(&l) {
                        // The back edge is not taken under the assumptions.
                        None => true,
                        Some(facts) => input_on(pi, l)
                            .is_some_and(|v| facts.get(v, base_ty).is_subtype_of(tp.fact)),
                    })
                });
                if typed.len() == before {
                    // Types under which no back edge is taken would only make the loop exit
                    // at its entry test: none are kept, and the edges are those taken without.
                    if back.is_empty() && !typed.is_empty() {
                        typed.clear();
                        continue;
                    }
                    break taken;
                }
            };

            let rotation = rotation(ir, plan, h, &taken);
            Some(Self {
                head: h,
                preheader: pre,
                entry_reexec,
                typed,
                rotation,
            })
        }

        /// The facts every edge into the head proves: the typed phis.
        pub(crate) fn head_facts(&self, ir: &FunctionIr) -> BlockFacts {
            head_facts(&self.typed, |v| ir.values[v.index()].ty)
        }

        /// The typed phis that are small integers (their tag tests are gone because of the
        /// loop's entry test, counted as speculation).
        pub(crate) fn typed_small(&self) -> HashSet<ValueId> {
            self.typed
                .iter()
                .filter(|tp| tp.fact.always_small())
                .map(|tp| tp.phi)
                .collect()
        }

        /// Whether the back edge from `from`, taken with `facts`, proves every typed phi's
        /// type of its input (what [`Self::build`] established; checked at emission).
        pub(crate) fn back_edge_proves(
            &self,
            ir: &FunctionIr,
            from: BlockId,
            facts: &BlockFacts,
        ) -> bool {
            let base_ty = |v: ValueId| ir.values[v.index()].ty;
            self.typed.iter().all(|tp| {
                ir.blocks[self.head]
                    .phis
                    .iter()
                    .find(|p| p.dst == tp.phi)
                    .and_then(|p| p.inputs.iter().find(|&&(b, _)| b == from))
                    .is_some_and(|&(_, v)| facts.get(v, base_ty).is_subtype_of(tp.fact))
            })
        }
    }

    fn head_facts(typed: &[TypedPhi], base_ty: impl Fn(ValueId) -> TypeFact + Copy) -> BlockFacts {
        let mut f = BlockFacts::default();
        for tp in typed {
            f.narrow(tp.phi, tp.fact, base_ty);
        }
        f
    }

    /// Values a test or an arithmetic operation of a covered block reads: the ones a type
    /// carried across the back edge can save a check on.
    fn consumed_values(ir: &FunctionIr, plan: &HomePlan) -> HashSet<ValueId> {
        let mut out = HashSet::new();
        for (b, blk) in ir.blocks.iter().enumerate() {
            if !plan.reachable[b] {
                continue;
            }
            let limit = plan.block_stop[b].unwrap_or(blk.insts.len());
            for inst in &blk.insts[..limit] {
                if matches!(
                    inst.op,
                    IrOp::Guard { .. }
                        | IrOp::Arith { .. }
                        | IrOp::MulAdd { .. }
                        | IrOp::UnaryArith { .. }
                ) {
                    inst.op.for_each_use(|v| {
                        out.insert(v);
                    });
                }
            }
            if plan.block_stop[b].is_none()
                && matches!(
                    blk.term,
                    Terminator::Branch { .. } | Terminator::Switch { .. }
                )
            {
                blk.term.for_each_use(|v| {
                    out.insert(v);
                });
            }
        }
        out
    }

    /// The facts on each covered back edge into `head` when the head starts with `assumed`,
    /// propagated over the covered blocks in emission order with the emission's own transfer,
    /// and every edge the emitted code can take. A back edge missing from the map is not
    /// taken.
    fn back_edge_facts(
        ir: &FunctionIr,
        plan: &HomePlan,
        order: &[usize],
        head: usize,
        assumed: &BlockFacts,
    ) -> (HashMap<usize, BlockFacts>, HashSet<(usize, usize)>) {
        let mut edges: HashMap<(usize, usize), (BlockFacts, HashSet<ValueId>)> = HashMap::new();
        let mut back = HashMap::new();
        let mut done = vec![false; ir.blocks.len()];
        for &b in order {
            let out = block_out_facts(ir, plan, b, &edges, &done, (b == head).then_some(assumed));
            done[b] = true;
            let Some(out) = out else {
                continue;
            };
            for (to, facts) in out {
                if to == head && b != plan.entry {
                    back.insert(b, facts.clone());
                }
                edges.insert((b, to), (facts, HashSet::new()));
            }
        }
        let taken = edges.into_keys().collect();
        (back, taken)
    }

    /// Which side of the head's branch continues the loop (reaches a back edge over `taken`
    /// edges without passing the head), when the head only charges the reduction and branches.
    fn rotation(
        ir: &FunctionIr,
        plan: &HomePlan,
        h: usize,
        taken: &HashSet<(usize, usize)>,
    ) -> Option<Rotation> {
        let head = &ir.blocks[h];
        if plan.block_stop[h].is_some()
            || !is_covered_terminator(head)
            || !head
                .insts
                .iter()
                .all(|i| matches!(i.op, IrOp::Reexec(_) | IrOp::CheckYield { .. }))
        {
            return None;
        }
        let Terminator::Branch {
            then_bb, else_bb, ..
        } = head.term
        else {
            return None;
        };
        let reaches = |from: BlockId| {
            let mut seen = vec![false; ir.blocks.len()];
            let mut work = vec![from.index()];
            while let Some(b) = work.pop() {
                if b == h || seen[b] || !plan.reachable[b] {
                    continue;
                }
                seen[b] = true;
                if taken.contains(&(b, h)) {
                    return true;
                }
                if plan.block_stop[b].is_none() && is_covered_terminator(&ir.blocks[b]) {
                    for_each_covered_succ(&ir.blocks[b], |s| {
                        if taken.contains(&(b, s.index())) {
                            work.push(s.index());
                        }
                    });
                }
            }
            false
        };
        match (reaches(then_bb), reaches(else_bb)) {
            (true, false) => Some(Rotation::Then),
            (false, true) => Some(Rotation::Else),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests;
