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
//! - **Ranged loop phis.** What only the callers know of a small integer is its range: the offset
//!   that is added to an index, a counter that starts at or above zero. The loop's own uses say
//!   which range would save it a check in every iteration, and `wanted_ranges` asks for exactly
//!   that: `[1 - a, n - b]` for a `P` where `P + D` with `D` in `[a, b]` is an index into a tuple
//!   of `n` elements, and zero or more for a counter that is counted down. The entry test then
//!   compares the range where it tested the tag. The back edges have to prove it as they prove a
//!   type; a range that one of them does not prove is given up for the type alone. Whether the
//!   compiler claims such a range in the `Type` chunk plays no part.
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
    use crate::facts::{BlockFacts, IdSet};
    use arinsal_opt_ir::{
        ArithOp, BlockId, FunctionIr, IntRange, IrInst, IrOp, PureBifOp, ReexecId, Terminator,
        TestOp, TypeFact, ValueId, type_bits,
    };
    use arinsal_term::{MAX_SMALL, Term};
    use arinsal_tier2_rt::Speculation;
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

    impl TypedPhi {
        /// Whether the phi carries less than all small integers.
        pub(crate) fn is_ranged(&self) -> bool {
            matches!(self.test, TestOp::IsIntInRange { .. })
        }

        /// Assumes that the phi, a small integer, is in `range`.
        fn assume(&mut self, range: IntRange) {
            let (Some(min), Some(max)) = (range.min, range.max) else {
                return;
            };
            self.fact = TypeFact::small(min, max);
            self.test = TestOp::IsIntInRange {
                min: Term::make_small(min).tagged_word(),
                max: Term::make_small(max).tagged_word(),
            };
        }

        /// Gives the range up for the type.
        fn assume_small(&mut self) {
            self.fact = TypeFact::SMALL_ANY;
            self.test = TestOp::IsSmall;
        }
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
        /// The lowest level at which all of `typed` is assumed.
        pub speculation: Speculation,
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
        /// covered. `speculation` says whether phis are typed, and whether they carry ranges:
        /// the recompile of a region whose exits stormed assumes less.
        pub(crate) fn build(
            ir: &FunctionIr,
            plan: &HomePlan,
            speculation: Speculation,
        ) -> Option<Self> {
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
            let (tested, positions) = consumed_values(ir, plan);
            let base_ty = |v: ValueId| ir.values[v.index()].ty;

            // Candidates: what the back edges give each consumed phi with nothing assumed.
            let (back, _) =
                back_edge_facts(ir, plan, &order, h, &BlockFacts::default(), &mut |_, _| {});
            let mut typed: Vec<TypedPhi> = Vec::new();
            for (pi, phi) in head.phis.iter().enumerate() {
                // What only an `element/2` reads goes with the ranges, so that a storm of it does
                // not cost the loop the types of its arithmetic.
                let level = if tested.contains(&phi.dst) {
                    Speculation::Types
                } else if positions.contains(&phi.dst) {
                    Speculation::Ranges
                } else {
                    continue;
                };
                if level > speculation {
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

            let carried = |phi: ValueId| {
                let pi = head.phis.iter().position(|p| p.dst == phi);
                let pi = pi.expect("typed phi");
                latches.iter().map(move |&l| (l, input_on(pi, l)))
            };
            let invariant = |phi: ValueId| carried(phi).all(|(_, v)| v == Some(phi));

            // Fixpoint: drop every assumption a back edge does not prove under the others. The
            // last round, which keeps them all, has read off the ranges to ask for.
            let (reached, mut taken, wanted) = loop {
                let assumed = head_facts(&typed, base_ty);
                let mut wanted = WantedRanges::new(
                    typed
                        .iter()
                        .filter(|tp| {
                            speculation >= Speculation::Ranges && tp.fact == TypeFact::SMALL_ANY
                        })
                        .map(|tp| (tp.phi, invariant(tp.phi))),
                );
                let (back, taken) =
                    back_edge_facts(ir, plan, &order, h, &assumed, &mut |inst, facts| {
                        wanted.visit(inst, facts, base_ty);
                    });
                let before = typed.len();
                typed.retain(|tp| {
                    carried(tp.phi).all(|(l, v)| match back.get(&l) {
                        // The back edge is not taken under the assumptions.
                        None => true,
                        Some(facts) => {
                            v.is_some_and(|v| facts.get(v, base_ty).is_subtype_of(tp.fact))
                        }
                    })
                });
                if typed.len() == before {
                    // Types under which no back edge is taken would only make the loop exit
                    // at its entry test: none are kept, and the edges are those taken without.
                    if back.is_empty() && !typed.is_empty() {
                        typed.clear();
                        continue;
                    }
                    break (back.len(), taken, wanted);
                }
            };

            if speculation >= Speculation::Ranges {
                for tp in &mut typed {
                    if let Some(range) = wanted.of(tp.phi)
                        && !base_ty(tp.input)
                            .meet(TypeFact::integer_range(range))
                            .is_none()
                    {
                        tp.assume(range);
                    }
                }
                while typed.iter().any(TypedPhi::is_ranged) {
                    let assumed = head_facts(&typed, base_ty);
                    let (back, ranged_taken) =
                        back_edge_facts(ir, plan, &order, h, &assumed, &mut |_, _| {});
                    let mut given_up = false;
                    for tp in typed.iter_mut().filter(|tp| tp.is_ranged()) {
                        // A range under which an iteration ends otherwise is no saved check but
                        // another loop.
                        let proved = back.len() == reached
                            && carried(tp.phi).all(|(l, v)| {
                                back.get(&l).is_none_or(|facts| {
                                    v.is_some_and(|v| facts.get(v, base_ty).is_subtype_of(tp.fact))
                                })
                            });
                        if !proved {
                            tp.assume_small();
                            given_up = true;
                        }
                    }
                    if !given_up {
                        taken = ranged_taken;
                        break;
                    }
                }
            }

            let rotation = rotation(ir, plan, h, &taken);
            let assumed = typed.iter().map(|tp| {
                if tp.is_ranged() || !tested.contains(&tp.phi) {
                    Speculation::Ranges
                } else {
                    Speculation::Types
                }
            });
            Some(Self {
                speculation: assumed.max().unwrap_or(Speculation::Off),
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
        pub(crate) fn typed_small(&self) -> IdSet {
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

    /// A value of an iteration that is `P + d` or `d - P` for a loop constant `P`, with the range
    /// of `d`.
    #[derive(Clone, Copy)]
    struct Offset {
        phi: ValueId,
        negated: bool,
        by: IntRange,
    }

    /// The ranges of loop phis that would save the loop a check, read off its uses of them.
    struct WantedRanges {
        /// The small phis, whether each is the same in all iterations, and the range wanted.
        phis: Vec<(ValueId, bool, Option<IntRange>)>,
        /// The sums and differences of a loop constant and values of a known range.
        offsets: HashMap<ValueId, Offset>,
    }

    impl WantedRanges {
        fn new(phis: impl Iterator<Item = (ValueId, bool)>) -> Self {
            let phis: Vec<_> = phis.map(|(phi, constant)| (phi, constant, None)).collect();
            let itself = |phi| Offset {
                phi,
                negated: false,
                by: IntRange::exact(0),
            };
            let constants = phis.iter().filter(|p| p.1);
            Self {
                offsets: constants.map(|p| (p.0, itself(p.0))).collect(),
                phis,
            }
        }

        fn of(&self, phi: ValueId) -> Option<IntRange> {
            self.phis.iter().find(|p| p.0 == phi)?.2
        }

        fn is_counter(&self, v: ValueId) -> bool {
            self.phis.iter().any(|p| p.0 == v && !p.1)
        }

        /// Adds `range`, unless nothing would be left of what is wanted already.
        fn want(&mut self, phi: ValueId, range: IntRange) {
            let entry = self.phis.iter_mut().find(|p| p.0 == phi);
            let (_, _, own) = entry.expect("a small phi");
            if let Some(range) = range.meet(own.unwrap_or(IntRange::SMALL)) {
                *own = Some(range);
            }
        }

        /// An operation of the loop with the facts before it.
        fn visit(
            &mut self,
            inst: &IrInst,
            facts: &BlockFacts,
            base_ty: impl Fn(ValueId) -> TypeFact + Copy,
        ) {
            if self.phis.is_empty() {
                return;
            }
            let range = |v: ValueId| facts.get(v, base_ty).int_range;
            match &inst.op {
                IrOp::Arith {
                    op: op @ (ArithOp::Add | ArithOp::Sub),
                    lhs,
                    rhs,
                    ..
                } => {
                    let add = *op == ArithOp::Add;
                    let (l, r) = (range(*lhs), range(*rhs));
                    // A counter that is counted down and starts at zero or above stays there where
                    // the loop ends before zero is passed: the difference cannot overflow.
                    let step = if add { r.bounds_neg() } else { r };
                    if self.is_counter(*lhs)
                        && step.singleton().is_some_and(|c| c > 0)
                        && !l.bounds_sub(step).is_small()
                    {
                        let from_zero = IntRange {
                            min: Some(0),
                            max: Some(MAX_SMALL),
                        };
                        self.want(*lhs, from_zero);
                    }
                    let (left, right) = (self.offsets.get(lhs), self.offsets.get(rhs));
                    let offset = match (left, right) {
                        (Some(&o), _) => Offset {
                            by: if add {
                                o.by.bounds_add(r)
                            } else {
                                o.by.bounds_sub(r)
                            },
                            ..o
                        },
                        (None, Some(&o)) if add => Offset {
                            by: l.bounds_add(o.by),
                            ..o
                        },
                        (None, Some(&o)) => Offset {
                            phi: o.phi,
                            negated: !o.negated,
                            by: l.bounds_sub(o.by),
                        },
                        (None, None) => return,
                    };
                    if let Some(dst) = inst.dst {
                        self.offsets.insert(dst, offset);
                    }
                }
                IrOp::PureBif {
                    op: PureBifOp::Element,
                    args,
                    ..
                } => {
                    let tuple = facts.get(args[1], base_ty);
                    let own = range(args[0]);
                    let n = i64::from(tuple.tuple.arity);
                    if tuple.bits != type_bits::TUPLE
                        || !tuple.tuple.exact
                        || own.min.is_some_and(|m| m >= 1) && own.max.is_some_and(|m| m <= n)
                    {
                        return;
                    }
                    // The phis for which the index is in `1..=n` whatever `d` is.
                    if let Some(&Offset { phi, negated, by }) = self.offsets.get(&args[0])
                        && let (Some(a), Some(b)) = (by.min, by.max)
                    {
                        let ends = if negated {
                            (b.checked_sub(n), a.checked_sub(1))
                        } else {
                            (1i64.checked_sub(a), n.checked_sub(b))
                        };
                        if let (Some(min), Some(max)) = ends
                            && min <= max
                        {
                            self.want(
                                phi,
                                IntRange {
                                    min: Some(min),
                                    max: Some(max),
                                },
                            );
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// The values a test or an arithmetic operation of a covered block reads, and those an
    /// `element/2` reads: the ones a type carried across the back edge can save a check on.
    fn consumed_values(ir: &FunctionIr, plan: &HomePlan) -> (HashSet<ValueId>, HashSet<ValueId>) {
        let mut tested = HashSet::new();
        let mut positions = HashSet::new();
        for (b, blk) in ir.blocks.iter().enumerate() {
            if !plan.reachable[b] {
                continue;
            }
            let limit = plan.block_stop[b].unwrap_or(blk.insts.len());
            for inst in &blk.insts[..limit] {
                let readers = match inst.op {
                    IrOp::Guard { .. }
                    | IrOp::Arith { .. }
                    | IrOp::MulAdd { .. }
                    | IrOp::UnaryArith { .. } => &mut tested,
                    IrOp::PureBif {
                        op: PureBifOp::Element,
                        ..
                    } => &mut positions,
                    _ => continue,
                };
                inst.op.for_each_use(|v| {
                    readers.insert(v);
                });
            }
            if plan.block_stop[b].is_none()
                && matches!(
                    blk.term,
                    Terminator::Branch { .. } | Terminator::Switch { .. }
                )
            {
                blk.term.for_each_use(|v| {
                    tested.insert(v);
                });
            }
        }
        (tested, positions)
    }

    /// The facts on each covered back edge into `head` when the head starts with `assumed`,
    /// propagated over the covered blocks in emission order with the emission's own transfer,
    /// and every edge the emitted code can take. A back edge missing from the map is not
    /// taken. `visit` sees each instruction with the facts before it.
    fn back_edge_facts(
        ir: &FunctionIr,
        plan: &HomePlan,
        order: &[usize],
        head: usize,
        assumed: &BlockFacts,
        visit: &mut impl FnMut(&IrInst, &BlockFacts),
    ) -> (HashMap<usize, BlockFacts>, HashSet<(usize, usize)>) {
        let mut edges: HashMap<(usize, usize), (BlockFacts, IdSet)> = HashMap::new();
        let mut back = HashMap::new();
        let mut done = vec![false; ir.blocks.len()];
        for &b in order {
            let entry = (b == head).then_some(assumed);
            let out = block_out_facts(ir, plan, b, &edges, &done, entry, visit);
            done[b] = true;
            let Some(out) = out else {
                continue;
            };
            for (to, facts) in out {
                if to == head && b != plan.entry {
                    back.insert(b, facts.clone());
                }
                edges.insert((b, to), (facts, IdSet::default()));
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
