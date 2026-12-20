//! Unit tests of the self loop pass over hand-built IR in the shape the builder builds self loops:
//! the preheader `B0` (region entry), the loop head `B1` (phis, `check_yield`, the first test) and
//! the blocks behind it, one of which jumps back to `B1`.

use super::*;
use arinsal_opt_ir::{
    ArithOp, Block, BlockId, Const, FunctionIr, IrInst, IrOp, Phi, ReexecId, ReexecKind,
    ReexecPoint, Terminator, TestOp, TypeFact, ValueId, ValueInfo, ValueKind,
};
use smallvec::smallvec;

fn v(i: u32) -> ValueId {
    ValueId(i)
}

fn inst(dst: Option<u32>, op: IrOp) -> IrInst {
    IrInst {
        dst: dst.map(v),
        op,
        baseline_pc: 0x30,
    }
}

fn block(id: u32, phis: Vec<Phi>, insts: Vec<IrInst>, term: Terminator) -> Block {
    Block {
        id: BlockId(id),
        beam_label: None,
        is_loop_header: !phis.is_empty(),
        facts: smallvec![],
        phis,
        insts,
        term,
        removed_checks: 0,
    }
}

fn reexec(id: u32, block: u32, regs: &[(u16, u32)]) -> ReexecPoint {
    ReexecPoint {
        id: ReexecId(id),
        kind: if id == 0 {
            ReexecKind::RegionEntry
        } else {
            ReexecKind::LoopHead
        },
        block: BlockId(block),
        baseline_pc: 0x30,
        fcalls_delta: i32::from(id != 0),
        frame_size: 0,
        regs: regs.iter().map(|&(r, x)| (r, v(x))).collect(),
        cached: smallvec![],
    }
}

/// A two-argument self loop with `n` values: `B0 -> B1`, head phis `v2 = [v0, next0]` and
/// `v3 = [v1, next1]` (back edges from `latch`), the head ends in `head_term`.
fn loop_ir(
    n: u32,
    next: (u32, u32),
    latch: u32,
    head_term: Terminator,
    rest: Vec<Block>,
) -> FunctionIr {
    let phi = |dst: u32, reg: u16, init: u32, next: u32| Phi {
        dst: v(dst),
        reg: Some(reg),
        inputs: smallvec![(BlockId(0), v(init)), (BlockId(latch), v(next))],
    };
    let mut blocks = vec![
        block(
            0,
            vec![],
            vec![inst(None, IrOp::Reexec(ReexecId(0)))],
            Terminator::Jump(BlockId(1)),
        ),
        block(
            1,
            vec![phi(2, 0, 0, next.0), phi(3, 1, 1, next.1)],
            vec![
                inst(None, IrOp::Reexec(ReexecId(1))),
                inst(
                    None,
                    IrOp::CheckYield {
                        cost: 1,
                        reexec: ReexecId(1),
                    },
                ),
            ],
            head_term,
        ),
    ];
    blocks.extend(rest);
    FunctionIr {
        module: 0,
        function: 0,
        arity: 2,
        func_label: 1,
        entry_label: 2,
        entry: BlockId(0),
        self_loop_head: Some(BlockId(1)),
        cons_loop: None,
        params: vec![(0, v(0)), (1, v(1))],
        consts: Vec::new(),
        values: (0..n)
            .map(|_| ValueInfo {
                kind: ValueKind::Tagged,
                type_index: 0,
                ty: TypeFact::ANY,
            })
            .collect(),
        reexecs: vec![
            reexec(0, 0, &[(0, 0), (1, 1)]),
            reexec(1, 1, &[(0, 2), (1, 3)]),
        ],
        blocks,
    }
}

fn arith(op: ArithOp, lhs: u32, rhs: u32) -> IrOp {
    IrOp::Arith {
        op,
        lhs: v(lhs),
        rhs: v(rhs),
        reexec: Some(ReexecId(1)),
        raises: true,
    }
}

/// `lists:sum/2`: `B3` takes the head and tail of `v2` and adds the head to `v3`.
fn sum_ir() -> FunctionIr {
    let head = Terminator::Branch {
        test: TestOp::IsNonemptyList,
        args: smallvec![v(2)],
        then_bb: BlockId(3),
        else_bb: BlockId(2),
    };
    let rest = vec![
        block(
            2,
            vec![],
            vec![inst(
                None,
                IrOp::Guard {
                    test: TestOp::IsNil,
                    args: smallvec![v(2)],
                    reexec: ReexecId(1),
                },
            )],
            Terminator::Return(v(3)),
        ),
        block(
            3,
            vec![],
            vec![
                inst(Some(4), IrOp::GetHd(v(2))),
                inst(Some(5), IrOp::GetTl(v(2))),
                inst(Some(6), arith(ArithOp::Add, 3, 4)),
            ],
            Terminator::Jump(BlockId(1)),
        ),
    ];
    loop_ir(7, (5, 6), 3, head, rest)
}

/// `ints(0, Acc) -> Acc; ints(N, Acc) -> ints(N - 1, Acc + N)`: the loop continues on the
/// head test's else side `B2`.
fn ints_ir() -> FunctionIr {
    let head = Terminator::Branch {
        test: TestOp::IsEqExact,
        args: smallvec![v(2), v(4)],
        then_bb: BlockId(3),
        else_bb: BlockId(2),
    };
    let rest = vec![
        block(
            2,
            vec![],
            vec![
                inst(Some(6), arith(ArithOp::Sub, 2, 5)),
                inst(Some(7), arith(ArithOp::Add, 3, 2)),
            ],
            Terminator::Jump(BlockId(1)),
        ),
        block(3, vec![], vec![], Terminator::Return(v(3))),
    ];
    let mut ir = loop_ir(8, (6, 7), 2, head, rest);
    ir.consts = vec![
        (
            v(4),
            Const::Immed(arinsal_term::Term::make_small(0).tagged_word()),
        ),
        (
            v(5),
            Const::Immed(arinsal_term::Term::make_small(1).tagged_word()),
        ),
    ];
    ir
}

fn ops(ir: &FunctionIr, b: usize) -> Vec<Option<ValueId>> {
    ir.blocks[b].insts.iter().map(|i| i.dst).collect()
}

/// The tail of a list loop moves after the addition whose exit still reads the list, so the
/// list dies at the tail load.
#[test]
fn sink_moves_the_tail_after_the_exiting_add() {
    let mut ir = sum_ir();
    sink_loop_carried(&mut ir);
    assert_eq!(ops(&ir, 3), vec![Some(v(4)), Some(v(6)), Some(v(5))]);
}

/// `N - 1` moves after `Acc + N`, the other reader of `N`; `Acc + N` stays (nothing after it
/// reads `Acc`).
#[test]
fn sink_moves_the_counter_after_its_last_reader() {
    let mut ir = ints_ir();
    sink_loop_carried(&mut ir);
    assert_eq!(ops(&ir, 2), vec![Some(v(7)), Some(v(6))]);
}

/// A definition whose phi nothing reads after it, or that a later instruction reads, stays.
#[test]
fn sink_keeps_definitions_already_at_the_phis_last_use() {
    let mut ir = ints_ir();
    // `Acc + N` first: `N - 1` is already the last reader of `N`.
    ir.blocks[2].insts.swap(0, 1);
    let before = ops(&ir, 2);
    sink_loop_carried(&mut ir);
    assert_eq!(ops(&ir, 2), before);

    // The tail is read by the addition after it (`T + Acc`, a nonsense loop but valid IR).
    let mut ir = sum_ir();
    ir.blocks[3].insts[2].op = arith(ArithOp::Add, 3, 5);
    let before = ops(&ir, 3);
    sink_loop_carried(&mut ir);
    assert_eq!(ops(&ir, 3), before);
}

mod plan_tests {
    use super::*;
    use crate::codegen::homes::HomePlan;

    fn plan(ir: &FunctionIr) -> LoopPlan {
        let homes = HomePlan::build(ir).expect("home plan");
        LoopPlan::build(ir, &homes, true).expect("a self loop")
    }

    fn typed(lp: &LoopPlan) -> Vec<(ValueId, TestOp)> {
        lp.typed.iter().map(|t| (t.phi, t.test)).collect()
    }

    /// Both phis of the int loop come back small (the arithmetic exits otherwise), so both are
    /// typed, and the loop continues on the head's else side.
    #[test]
    fn int_loop_types_both_phis_and_rotates_on_else() {
        let lp = plan(&ints_ir());
        assert_eq!(
            typed(&lp),
            vec![(v(2), TestOp::IsSmall), (v(3), TestOp::IsSmall)]
        );
        assert_eq!(lp.typed[0].input, v(0));
        assert_eq!(lp.rotation, Some(Rotation::Else));
        assert!(
            lp.head_facts(&ints_ir())
                .get(v(3), |_| TypeFact::ANY)
                .always_small()
        );
    }

    /// The sum is typed; the list is not (its back-edge input is a tail of unknown type). The
    /// loop continues on the head's then side.
    #[test]
    fn sum_types_the_accumulator_only_and_rotates_on_then() {
        let lp = plan(&sum_ir());
        assert_eq!(typed(&lp), vec![(v(3), TestOp::IsSmall)]);
        assert_eq!(lp.rotation, Some(Rotation::Then));
        assert_eq!(lp.entry_reexec, ReexecId(0));
    }

    /// A type the back edge does not prove is never assumed: the accumulator of a loop that
    /// adds the list head but passes the list's tail back as the accumulator is not typed (the
    /// head would be: the addition exits unless it is small).
    #[test]
    fn a_type_the_back_edge_does_not_prove_is_dropped() {
        let mut ir = sum_ir();
        let Phi { inputs, .. } = &mut ir.blocks[1].phis[1];
        inputs[1].1 = v(5);
        let lp = plan(&ir);
        assert_eq!(typed(&lp), vec![]);
    }

    /// A phi with different types on two back edges is not typed.
    #[test]
    fn different_types_on_two_back_edges_are_not_typed() {
        let mut ir = ints_ir();
        // B2 branches: even path back with `Acc + N` (small), odd path back with `[N | Acc]`.
        ir.values.push(ValueInfo {
            kind: ValueKind::Tagged,
            type_index: 0,
            ty: TypeFact::ANY,
        });
        let b2 = &mut ir.blocks[2];
        b2.term = Terminator::Branch {
            test: TestOp::IsLt,
            args: smallvec![v(6), v(4)],
            then_bb: BlockId(4),
            else_bb: BlockId(5),
        };
        ir.blocks
            .push(block(4, vec![], vec![], Terminator::Jump(BlockId(1))));
        ir.blocks.push(block(
            5,
            vec![],
            vec![inst(
                Some(8),
                IrOp::MakeCons {
                    head: v(2),
                    tail: v(3),
                },
            )],
            Terminator::Jump(BlockId(1)),
        ));
        for (k, (from, input)) in [(0usize, (4, 6)), (0, (5, 6)), (1, (4, 7)), (1, (5, 8))] {
            let phi = &mut ir.blocks[1].phis[k];
            phi.inputs.retain(|(b, _)| *b != BlockId(2));
            phi.inputs.push((BlockId(from), v(input)));
        }
        let lp = plan(&ir);
        // `N - 1` is small on both back edges; the accumulator is small on one, a cons on the
        // other.
        assert_eq!(typed(&lp), vec![(v(2), TestOp::IsSmall)]);
    }

    /// Types under which no back edge is taken are not kept: the loop would only exit at its
    /// entry test.
    #[test]
    fn types_that_leave_no_back_edge_are_not_kept() {
        let mut ir = sum_ir();
        // Accumulator passed back as `[H | Acc]` (a cons) but tested small in the body.
        ir.blocks[3].insts[2] = inst(
            Some(6),
            IrOp::MakeCons {
                head: v(4),
                tail: v(3),
            },
        );
        ir.blocks[3].insts.insert(
            0,
            inst(
                None,
                IrOp::Guard {
                    test: TestOp::IsSmall,
                    args: smallvec![v(3)],
                    reexec: ReexecId(1),
                },
            ),
        );
        let lp = plan(&ir);
        assert_eq!(typed(&lp), vec![]);
    }
}
