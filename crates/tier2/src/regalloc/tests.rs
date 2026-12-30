//! Unit tests of the register allocator, driven with the protocol of the lowering
//! (`codegen/lower.rs`) over hand-built IR, without an assembler.

use super::*;
use arinsal_beamasm::tier2_core::{TIER2_VALUE_REGS, Tier2Clobber, Tier2Home, Tier2Loc, Tier2Reg};
use arinsal_opt_ir::{
    ArithOp, Block, BlockId, FunctionIr, IrInst, IrOp, Phi, ReexecId, ReexecKind, ReexecPoint,
    Terminator, TestOp, TypeFact, ValueId, ValueInfo, ValueKind,
};
use smallvec::smallvec;

/// The `k`-th value register in the target's order of preference ([`TIER2_VALUE_REGS`]).
fn r(k: usize) -> Tier2Reg {
    TIER2_VALUE_REGS[k]
}

/// The number of value registers.
const NREGS: usize = TIER2_VALUE_REGS.len();

/// The value registers the emitters' scratch ([`Tier2Clobber::SCRATCH`]) leaves alone: they
/// come first in the order of preference.
fn non_scratch() -> usize {
    let n = TIER2_VALUE_REGS
        .iter()
        .take_while(|&&reg| !Tier2Clobber::SCRATCH.clobbers(reg))
        .count();
    assert!(
        TIER2_VALUE_REGS[n..]
            .iter()
            .all(|&reg| Tier2Clobber::SCRATCH.clobbers(reg)),
        "the scratch registers come last"
    );
    n
}

fn x(i: u32) -> Tier2Home {
    Tier2Home::X(i)
}

fn inst(dst: Option<ValueId>, op: IrOp) -> IrInst {
    IrInst {
        dst,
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

fn reexec(id: u32, block: u32, regs: &[(u16, ValueId)]) -> ReexecPoint {
    ReexecPoint {
        id: ReexecId(id),
        kind: if id == 0 {
            ReexecKind::RegionEntry
        } else {
            ReexecKind::LoopHead
        },
        block: BlockId(block),
        baseline_pc: 0x30,
        fcalls_delta: 1,
        frame_size: 0,
        regs: regs.iter().copied().collect(),
        cached: smallvec![],
    }
}

/// An IR with `n` tagged values, the first `arity` of them the parameters.
fn ir_with_values(arity: u16, n: u32) -> FunctionIr {
    FunctionIr {
        module: 0,
        function: 0,
        arity,
        func_label: 1,
        entry_label: 2,
        entry: BlockId(0),
        self_loop_head: None,
        cons_loop: None,
        params: (0..arity).map(|r| (r, ValueId(u32::from(r)))).collect(),
        consts: Vec::new(),
        values: (0..n)
            .map(|_| ValueInfo {
                kind: ValueKind::Tagged,
                ty: TypeFact::ANY,
            })
            .collect(),
        reexecs: Vec::new(),
        blocks: Vec::new(),
    }
}

fn v(i: u32) -> ValueId {
    ValueId(i)
}

/// `lists:sum/2` as the builder builds it: a loop head `B1` with the phis of X0 and X1, the cons
/// path `B3` back to it, and the `[]` path `B2` returning the sum.
fn sum_ir() -> FunctionIr {
    let mut ir = ir_with_values(2, 7);
    ir.self_loop_head = Some(BlockId(1));
    ir.reexecs = vec![
        reexec(0, 0, &[(0, v(0)), (1, v(1))]),
        reexec(1, 1, &[(0, v(2)), (1, v(3))]),
    ];
    let phi = |dst: u32, reg: u16, init: u32, next: u32| Phi {
        dst: v(dst),
        reg: Some(reg),
        inputs: smallvec![(BlockId(0), v(init)), (BlockId(3), v(next))],
    };
    ir.blocks = vec![
        block(
            0,
            vec![],
            vec![inst(None, IrOp::Reexec(ReexecId(0)))],
            Terminator::Jump(BlockId(1)),
        ),
        block(
            1,
            vec![phi(2, 0, 0, 5), phi(3, 1, 1, 6)],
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
            Terminator::Branch {
                test: TestOp::IsNonemptyList,
                args: smallvec![v(2)],
                then_bb: BlockId(3),
                else_bb: BlockId(2),
            },
        ),
        block(
            2,
            vec![],
            vec![inst(
                None,
                IrOp::Guard {
                    test: TestOp::IsNil,
                    args: smallvec![v(2)],
                    reexec: ReexecId(1),
                    reason: arinsal_opt_ir::ExitReason::FunctionClause,
                },
            )],
            Terminator::Return(v(3)),
        ),
        block(
            3,
            vec![],
            vec![
                inst(Some(v(4)), IrOp::GetHd(v(2))),
                inst(Some(v(5)), IrOp::GetTl(v(2))),
                inst(
                    Some(v(6)),
                    IrOp::Arith {
                        op: ArithOp::Add,
                        lhs: v(3),
                        rhs: v(4),
                        reexec: Some(ReexecId(1)),
                        raises: true,
                    },
                ),
            ],
            Terminator::Jump(BlockId(1)),
        ),
    ];
    ir.blocks[1].is_loop_header = true;
    ir.verify().expect("sum IR verifies");
    ir
}

fn reg(r: Tier2Reg) -> Tier2Loc {
    Tier2Loc::Reg(r)
}

fn op_reg(r: Tier2Reg) -> Tier2Operand {
    Tier2Operand::Reg(r)
}

fn home_op(h: Tier2Home) -> Tier2Operand {
    Tier2Operand::Home(h)
}

/// The loop phis of `lists:sum/2` take registers on the entry edge (loaded from X0/X1), the
/// sum defined on the back edge takes its phi's register, only the tail needs a back-edge move,
/// and every exit of the loop rebuilds X0/X1 from the registers.
#[test]
fn loop_phis_live_in_registers_and_the_back_edge_conforms() {
    let ir = sum_ir();
    let plan = HomePlan::build(&ir).expect("plan");
    let mut ra = RegAlloc::new(&ir, &plan);

    assert!(ra.begin_block(0));
    ra.end_inst(0);
    let entry_edge = ra.edge_moves(BlockId(0), BlockId(1));
    assert_eq!(
        entry_edge,
        vec![(reg(r(0)), home_op(x(0))), (reg(r(1)), home_op(x(1)))]
    );

    assert!(ra.begin_block(1));
    // CheckYield: the exit writes X0/X1 from the phi registers.
    assert_eq!(
        ra.exit_state(ReexecId(1)),
        vec![(x(0), op_reg(r(0))), (x(1), op_reg(r(1)))]
    );
    ra.end_inst(0);
    ra.end_inst(1);
    assert_eq!(ra.use_value(v(2), 2, Tier2Clobber::SCRATCH), op_reg(r(0)));
    assert!(ra.take_moves().is_empty());
    // Both successors have this block as their only predecessor: no moves.
    assert!(ra.edge_moves(BlockId(1), BlockId(2)).is_empty());
    assert!(ra.edge_moves(BlockId(1), BlockId(3)).is_empty());

    assert!(ra.begin_block(3));
    // get_list: the list stays live for the addition's exit, so head and tail take new
    // registers.
    assert_eq!(ra.use_value(v(2), 1, Tier2Clobber::SCRATCH), op_reg(r(0)));
    ra.end_inst(1);
    assert_eq!(ra.define(v(4), 1), reg(r(2)));
    assert_eq!(ra.define(v(5), 1), reg(r(3)));
    // The addition: operands in registers, its exit reads the loop state from r(0)/r(1).
    assert_eq!(ra.use_value(v(3), 2, Tier2Clobber::SCRATCH), op_reg(r(1)));
    assert_eq!(ra.use_value(v(4), 2, Tier2Clobber::SCRATCH), op_reg(r(2)));
    assert_eq!(
        ra.exit_state(ReexecId(1)),
        vec![(x(0), op_reg(r(0))), (x(1), op_reg(r(1)))]
    );
    ra.end_inst(2);
    // The list, the old sum and the head die here; the new sum takes the register its phi
    // has (hint), freed by the old sum.
    assert_eq!(ra.state().register_of(v(2)), None);
    assert_eq!(ra.define(v(6), 2), reg(r(1)));
    // Back edge: only the tail moves into the list phi's register.
    assert_eq!(
        ra.edge_moves(BlockId(3), BlockId(1)),
        vec![(reg(r(0)), op_reg(r(3)))]
    );

    assert!(ra.begin_block(2));
    assert_eq!(ra.use_value(v(2), 0, Tier2Clobber::SCRATCH), op_reg(r(0)));
    ra.end_inst(0);
    // Return: X0 is written from the sum's register.
    assert_eq!(ra.flush_operand(v(3), x(0)), op_reg(r(1)));
    assert_eq!(ra.stats.defs_in_registers, 3);
    assert_eq!(ra.stats.spill_stores, 0);
}

/// A straight-line block `v1 = hd(v0)`, `v2 = tl(v0)`, then a `test` guard on `v1` (and
/// `extra_args`) and a return of `v2`.
fn straight_ir(test: TestOp, extra_args: &[ValueId], n: u32) -> FunctionIr {
    let mut ir = ir_with_values(1, n);
    ir.reexecs = vec![reexec(0, 0, &[(0, v(0))])];
    let mut args: SmallVec<[ValueId; 2]> = smallvec![v(1)];
    args.extend_from_slice(extra_args);
    ir.blocks = vec![block(
        0,
        vec![],
        vec![
            inst(None, IrOp::Reexec(ReexecId(0))),
            inst(Some(v(1)), IrOp::GetHd(v(0))),
            inst(Some(v(2)), IrOp::GetTl(v(0))),
            inst(
                None,
                IrOp::Guard {
                    test,
                    args,
                    reexec: ReexecId(0),
                    reason: arinsal_opt_ir::ExitReason::FunctionClause,
                },
            ),
        ],
        Terminator::Return(v(2)),
    )];
    ir.verify().expect("straight IR verifies");
    ir
}

use smallvec::SmallVec;

/// An operation that calls out of line (a generic comparison) writes every value register:
/// the dirty values live across it are stored to their homes first, the registers are empty
/// after it, and its exit reads the homes.
#[test]
fn clobbering_call_spills_dirty_values_and_its_exit_reads_homes() {
    let ir = straight_ir(TestOp::IsEqExact, &[v(0)], 3);
    let plan = HomePlan::build(&ir).expect("plan");
    let mut ra = RegAlloc::new(&ir, &plan);
    assert!(ra.begin_block(0));
    ra.end_inst(0);
    // The comparison reads the parameter again: it is loaded once into a register (clean).
    assert_eq!(ra.use_value(v(0), 2, Tier2Clobber::SCRATCH), op_reg(r(0)));
    assert_eq!(ra.take_moves(), vec![(reg(r(0)), home_op(x(0)))]);
    assert_eq!(ra.stats.reloads, 1);
    ra.end_inst(2);
    let hd = ra.define(v(1), 2);
    let tl = ra.define(v(2), 2);
    assert_eq!((hd, tl), (reg(r(1)), reg(r(2))));
    // Only the dirty values are stored; the clean parameter's home is current.
    ra.clobber(Tier2Clobber::ALL);
    let homes = |v: ValueId| match plan.loc(v) {
        Ok(crate::codegen::homes::ValueLoc::Home(h)) => h,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        ra.take_moves(),
        vec![
            (Tier2Loc::Home(homes(v(1))), op_reg(r(1))),
            (Tier2Loc::Home(homes(v(2))), op_reg(r(2))),
        ]
    );
    assert_eq!(ra.stats.spill_stores, 2);
    assert_eq!(ra.state(), &RegState::default());
    // No reload into a register the call writes.
    assert_eq!(
        ra.use_value(v(1), 3, Tier2Clobber::ALL),
        home_op(homes(v(1)))
    );
    assert!(ra.take_moves().is_empty());
    assert_eq!(ra.exit_state(ReexecId(0)), vec![(x(0), home_op(x(0)))]);
}

/// A definition first read after a predicted call is defined in its home: no register, so no
/// store before the call and no reload after it. One read before the call keeps the register.
#[test]
fn definition_first_read_after_a_call_stays_in_its_home() {
    let ir = straight_ir(TestOp::IsEqExact, &[v(0)], 3);
    let plan = HomePlan::build(&ir).expect("plan");
    let homes = |v: ValueId| match plan.loc(v) {
        Ok(crate::codegen::homes::ValueLoc::Home(h)) => h,
        other => panic!("{other:?}"),
    };
    let mut ra = RegAlloc::new(&ir, &plan);
    assert!(ra.begin_block(0));
    ra.mark_call(3);
    ra.end_inst(0);
    ra.end_inst(2);
    // `v1` is read only by the call, `v2` only by the return after it.
    assert_eq!(ra.define(v(1), 2), Tier2Loc::Home(homes(v(1))));
    assert_eq!(ra.define(v(2), 2), Tier2Loc::Home(homes(v(2))));
    ra.clobber(Tier2Clobber::ALL);
    assert!(ra.take_moves().is_empty());
    assert_eq!((ra.stats.defs_in_memory, ra.stats.spill_stores), (2, 0));

    // Without the call the guard reads `v1` and `v2` is live to the return: both get registers.
    let mut ra = RegAlloc::new(&ir, &plan);
    assert!(ra.begin_block(0));
    ra.end_inst(0);
    ra.end_inst(2);
    assert!(matches!(ra.define(v(1), 2), Tier2Loc::Reg(_)));
    assert!(matches!(ra.define(v(2), 2), Tier2Loc::Reg(_)));
}

/// An IR whose `n` definitions (`get_hd` of the parameter) are all live into one tuple, with
/// the allocator entered and the `n` definitions placed.
fn n_live_values(n: u32) -> (FunctionIr, HomePlan) {
    let mut ir = ir_with_values(1, n + 2);
    ir.reexecs = vec![reexec(0, 0, &[(0, v(0))])];
    let mut insts = vec![inst(None, IrOp::Reexec(ReexecId(0)))];
    for d in 1..=n {
        insts.push(inst(Some(v(d)), IrOp::GetHd(v(0))));
    }
    insts.push(inst(
        Some(v(n + 1)),
        IrOp::MakeTuple((1..=n).map(v).collect::<Vec<_>>().into()),
    ));
    ir.blocks = vec![block(0, vec![], insts, Terminator::Return(v(n + 1)))];
    ir.verify().expect("verifies");
    let plan = HomePlan::build(&ir).expect("plan");
    (ir, plan)
}

/// An operation that writes no value register ([`Tier2Clobber::NONE`]) keeps values in the emitter
/// scratch registers and may place its result there; one that writes the scratch
/// ([`Tier2Clobber::SCRATCH`]) moves the values out first and never places its result there.
#[test]
fn scratch_clobber_frees_the_scratch_and_none_keeps_them() {
    let ns = non_scratch();
    let (ir, plan) = n_live_values(NREGS as u32);
    let mut ra = RegAlloc::new(&ir, &plan);
    assert!(ra.begin_block(0));
    ra.end_inst(0);
    for i in 1..=ns {
        ra.begin_inst(Tier2Clobber::NONE);
        ra.end_inst(i);
        assert!(matches!(ra.define(v(i as u32), i), Tier2Loc::Reg(_)));
    }
    // The next definition writes the scratch: it lands in none of the scratch registers,
    // which are free; it stays in memory.
    let (d, e) = (ns + 1, ns + 2);
    ra.begin_inst(Tier2Clobber::SCRATCH);
    assert!(ra.take_moves().is_empty());
    ra.end_inst(d);
    assert!(matches!(ra.define(v(d as u32), d), Tier2Loc::Home(_)));
    // The one after writes none: it takes the first scratch register.
    ra.begin_inst(Tier2Clobber::NONE);
    ra.end_inst(e);
    assert_eq!(ra.define(v(e as u32), e), reg(r(ns)));
    // A scratch-writing operation moves it out: no register is free, so it is stored.
    let held = ra.cur.clone();
    ra.begin_inst(Tier2Clobber::SCRATCH);
    let moves = ra.take_moves();
    assert_eq!(moves.len(), 1);
    assert!(matches!(moves[0], (Tier2Loc::Home(_), from) if from == op_reg(r(ns))));
    assert_eq!(ra.state().register_of(v(e as u32)), None);
    // A word comparison or a tag test writes none: the value stays in its register.
    ra.cur = held;
    ra.begin_inst(Tier2Clobber::NONE);
    assert!(ra.take_moves().is_empty());
    assert_eq!(ra.state().register_of(v(e as u32)), Some(r(ns)));
}

/// A test that calls out only on its slow path (the comparisons) declares the scratch, and is
/// handed every other value register holding a value with that value's home, which it spills there
/// around the call.
#[test]
fn slow_path_call_spills_the_held_values_to_their_homes() {
    let (ir, plan) = n_live_values(NREGS as u32);
    let mut ra = RegAlloc::new(&ir, &plan);
    assert!(ra.begin_block(0));
    ra.end_inst(0);
    for i in 1..=NREGS {
        ra.begin_inst(Tier2Clobber::NONE);
        ra.end_inst(i);
        ra.define(v(i as u32), i);
    }
    ra.begin_inst(Tier2Clobber::SCRATCH);
    ra.take_moves();
    let held = ra.held_values();
    assert_eq!(
        held.iter().map(|h| h.reg).collect::<Vec<_>>(),
        (0..non_scratch()).map(r).collect::<Vec<_>>(),
        "the spilled set is what the scratch eviction left"
    );
    for h in &held {
        let value = (1..=NREGS as u32)
            .map(v)
            .find(|&x| ra.operand(x) == Tier2Operand::Reg(h.reg))
            .expect("a held register holds a value");
        assert_eq!(h.home, ra.home(value), "{h:?}");
        // A fresh definition in a register has no current home yet.
        assert!(h.dirty, "{h:?}");
    }
    // A call that writes everything leaves nothing to spill on its slow path.
    ra.begin_inst(Tier2Clobber::ALL);
    ra.take_moves();
    assert!(ra.held_values().is_empty());
}

/// With every register holding a live value, a new definition stays in its memory home.
#[test]
fn register_pressure_leaves_a_definition_in_its_home() {
    let n = NREGS + 1;
    let (ir, plan) = n_live_values(n as u32);
    let mut ra = RegAlloc::new(&ir, &plan);
    assert!(ra.begin_block(0));
    ra.end_inst(0);
    for i in 1..n {
        ra.begin_inst(Tier2Clobber::NONE);
        ra.end_inst(i);
        assert!(matches!(ra.define(v(i as u32), i), Tier2Loc::Reg(_)));
    }
    ra.begin_inst(Tier2Clobber::NONE);
    ra.end_inst(n);
    let last = ra.define(v(n as u32), n);
    assert!(matches!(last, Tier2Loc::Home(Tier2Home::X(_))));
    assert_eq!(ra.stats.defs_in_memory, 1);
    // The tuple reads every element where it is.
    ra.begin_inst(Tier2Clobber::NONE);
    let ops: Vec<_> = (1..=n as u32)
        .map(|d| ra.use_value(v(d), n + 1, Tier2Clobber::NONE))
        .collect();
    assert_eq!(&ops[..NREGS], &TIER2_VALUE_REGS.map(op_reg));
    assert_eq!(ops[NREGS], last.operand());
    // Everything dies at the tuple. Its result is only returned, and the return writes X0,
    // its home: it is built there, not in the free registers.
    ra.end_inst(n + 1);
    assert_eq!(ra.define(v(n as u32 + 1), n + 1), Tier2Loc::Home(x(0)));
}

/// A flush reads a value from its home when the home already is the target slot and current;
/// a dirty register value is read from the register.
#[test]
fn flush_and_exit_maps_read_current_locations() {
    let ir = straight_ir(TestOp::IsAtom, &[], 3);
    let plan = HomePlan::build(&ir).expect("plan");
    let mut ra = RegAlloc::new(&ir, &plan);
    assert!(ra.begin_block(0));
    ra.end_inst(0);
    // The parameter is in X0 (its home): the exit needs no move.
    assert_eq!(ra.exit_state(ReexecId(0)), vec![(x(0), home_op(x(0)))]);
    ra.use_value(v(0), 2, Tier2Clobber::SCRATCH);
    ra.end_inst(2);
    ra.define(v(1), 2);
    let tl = ra.define(v(2), 2);
    // The guard's exit still needs the parameter, current in X0.
    assert_eq!(ra.exit_state(ReexecId(0)), vec![(x(0), home_op(x(0)))]);
    ra.end_inst(3);
    // The return writes X0 from the tail's register.
    assert_eq!(ra.flush_operand(v(2), x(0)), tl.operand());
    assert!(matches!(tl, Tier2Loc::Reg(_)));
}

/// At a join the first emitted edge fixes the state; a later edge with the value in memory
/// loads it into the register the join expects, and one with a dirty value the join expects in
/// memory stores it.
#[test]
fn join_edges_conform_to_the_first_edge() {
    // B0: v1 = hd(v0); branch is_atom(v1) -> B1 | B2; B1, B2 -> B3; B3 returns v1.
    let mut ir = ir_with_values(1, 2);
    ir.reexecs = vec![reexec(0, 0, &[(0, v(0))])];
    ir.blocks = vec![
        block(
            0,
            vec![],
            vec![
                inst(None, IrOp::Reexec(ReexecId(0))),
                inst(Some(v(1)), IrOp::GetHd(v(0))),
            ],
            Terminator::Branch {
                test: TestOp::IsAtom,
                args: smallvec![v(1)],
                then_bb: BlockId(1),
                else_bb: BlockId(2),
            },
        ),
        block(1, vec![], vec![], Terminator::Jump(BlockId(3))),
        block(2, vec![], vec![], Terminator::Jump(BlockId(3))),
        block(3, vec![], vec![], Terminator::Return(v(1))),
    ];
    ir.verify().expect("verifies");
    let plan = HomePlan::build(&ir).expect("plan");
    let mut ra = RegAlloc::new(&ir, &plan);
    assert!(ra.begin_block(0));
    ra.end_inst(0);
    ra.end_inst(1);
    assert_eq!(ra.define(v(1), 1), reg(r(0)));
    assert!(ra.edge_moves(BlockId(0), BlockId(1)).is_empty());
    assert!(ra.edge_moves(BlockId(0), BlockId(2)).is_empty());

    // B1 reaches the join first with v1 dirty in a register: the join keeps it there.
    assert!(ra.begin_block(1));
    assert!(ra.edge_moves(BlockId(1), BlockId(3)).is_empty());

    // B2 after a spill (as a clobbering call leaves it): v1 only in memory, loaded on the edge.
    assert!(ra.begin_block(2));
    ra.clobber(Tier2Clobber::ALL);
    let home = match plan.loc(v(1)) {
        Ok(crate::codegen::homes::ValueLoc::Home(h)) => h,
        other => panic!("{other:?}"),
    };
    assert_eq!(ra.take_moves(), vec![(Tier2Loc::Home(home), op_reg(r(0)))]);
    assert_eq!(
        ra.edge_moves(BlockId(2), BlockId(3)),
        vec![(reg(r(0)), home_op(home))]
    );

    assert!(ra.begin_block(3));
    assert_eq!(ra.flush_operand(v(1), x(0)), op_reg(r(0)));
}

/// On x86-64, rcx and rdx are written by the count and division shapes, besides the emitter scratch:
/// their values move to a free register those shapes keep, or are stored when none is free.
#[cfg(target_arch = "x86_64")]
#[test]
fn count_divide_moves_values_out_of_rcx_and_rdx() {
    use arinsal_x64::enc::{RAX, RCX, RDI, RDX, RSI};
    // Eight live values fill every register.
    let (ir, plan) = n_live_values(8);
    let mut ra = RegAlloc::new(&ir, &plan);
    assert!(ra.begin_block(0));
    ra.end_inst(0);
    let mut placed = Vec::new();
    for i in 1..=8 {
        ra.begin_inst(Tier2Clobber::NONE);
        ra.end_inst(i);
        placed.push(ra.define(v(i as u32), i));
    }
    assert_eq!(placed, TIER2_VALUE_REGS.map(reg).to_vec());
    // Dirty values in rcx, rdx and the scratch with no free register: stored, registers
    // emptied.
    let mut full = ra.cur.clone();
    ra.begin_inst(Tier2Clobber::COUNT_DIVIDE);
    let moves = ra.take_moves();
    assert_eq!(moves.len(), 5);
    assert!(
        moves
            .iter()
            .all(|(to, from)| matches!(to, Tier2Loc::Home(_))
                && [RCX, RDX, RSI, RDI, RAX].map(op_reg).contains(from))
    );
    for d in 4..=8 {
        assert_eq!(ra.state().register_of(v(d)), None);
    }
    assert_eq!(ra.state().register_of(v(1)), Some(r(0)));

    // With r11 free, the rcx value moves there instead of being stored.
    full.held[2] = None;
    ra.cur = full;
    ra.begin_inst(Tier2Clobber::COUNT_DIVIDE);
    let moves = ra.take_moves();
    assert_eq!(moves[0], (reg(r(2)), op_reg(RCX)));
    assert_eq!(ra.state().register_of(v(4)), Some(r(2)));
    assert!(matches!(moves[1], (Tier2Loc::Home(_), from) if from == op_reg(RDX)));
}
