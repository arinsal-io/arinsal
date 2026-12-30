//! Unit tests of `arinsal_tier2::facts` and `arinsal_opt_ir::facts`:
//! lattice laws, every fact source, branch narrowing, joins, loop-phi fixpoint (with widening
//! & narrowing), constant folding (arithmetic, bitwise, comparisons, `select_*`, type tests),
//! and `json:string_ascii/7` unsupported-op confirmation.

mod common;

use arinsal_opt_ir::{
    ArithOp, Block, BlockId, ConsTail, Const, ExitReason, FALSE_WORD, FunctionIr, IntRange, IrInst,
    IrOp, NIL_WORD, Phi, PureBifOp, ReexecId, ReexecKind, ReexecPoint, SwitchDefault, SwitchKind,
    TRUE_WORD, Terminator, TestOp, TypeFact, UnaryArithOp, ValueId, ValueInfo, ValueKind,
};
use arinsal_term::{MAX_SMALL, MIN_SMALL, Term};
use arinsal_tier2::facts::{BlockFacts, TestOutcome, eval_test, narrow_test, optimize_ir};
use similar_asserts::assert_eq;
use smallvec::{SmallVec, smallvec};

const SMALL: fn(i64) -> Const = |v| Const::Immed(Term::make_small(v).tagged_word());
const ATOM_OK: u64 = Term::atom(arinsal_term::atoms::OK).tagged_word();
const ATOM_ERROR: u64 = Term::atom(arinsal_term::atoms::ERROR).tagged_word();

/// Helper to build small hand-constructed `FunctionIr` graphs for unit tests.
struct HandIr {
    ir: FunctionIr,
}

impl HandIr {
    fn new(arity: u16) -> Self {
        let mut ir = FunctionIr {
            module: 0,
            function: 0,
            arity,
            func_label: 1,
            entry_label: 2,
            entry: BlockId(0),
            self_loop_head: None,
            cons_loop: None,
            params: Vec::new(),
            consts: Vec::new(),
            values: Vec::new(),
            reexecs: Vec::new(),
            blocks: Vec::new(),
        };
        for r in 0..arity {
            let v = ValueId(ir.values.len() as u32);
            ir.values.push(ValueInfo {
                kind: ValueKind::Tagged,
                ty: TypeFact::ANY,
            });
            ir.params.push((r, v));
        }
        Self { ir }
    }

    fn set_ty(&mut self, v: ValueId, ty: TypeFact) {
        self.ir.values[v.index()].ty = ty;
    }

    fn val(&mut self, ty: TypeFact) -> ValueId {
        let v = ValueId(self.ir.values.len() as u32);
        self.ir.values.push(ValueInfo {
            kind: ValueKind::Tagged,
            ty,
        });
        v
    }

    fn cnst(&mut self, c: Const) -> ValueId {
        let v = self.val(TypeFact::from_const(c));
        self.ir.consts.push((v, c));
        v
    }

    fn block(&mut self, is_loop_header: bool) -> BlockId {
        let id = BlockId(self.ir.blocks.len() as u32);
        self.ir.blocks.push(Block {
            id,
            beam_label: None,
            is_loop_header,
            facts: SmallVec::new(),
            phis: Vec::new(),
            insts: Vec::new(),
            term: Terminator::Jump(id),
            removed_checks: 0,
        });
        id
    }

    fn reexec(
        &mut self,
        block: BlockId,
        kind: ReexecKind,
        regs: SmallVec<[(u16, ValueId); 8]>,
    ) -> ReexecId {
        let id = ReexecId(self.ir.reexecs.len() as u32);
        self.ir.reexecs.push(ReexecPoint {
            id,
            kind,
            block,
            baseline_pc: 0,
            fcalls_delta: 0,
            frame_size: 0,
            regs,
            cached: SmallVec::new(),
        });
        self.emit(block, None, IrOp::Reexec(id));
        id
    }

    fn emit(&mut self, block: BlockId, dst: Option<ValueId>, op: IrOp) {
        self.ir.blocks[block.index()].insts.push(IrInst {
            dst,
            op,
            baseline_pc: 0,
        });
    }

    fn phi(
        &mut self,
        block: BlockId,
        dst: ValueId,
        reg: u16,
        inputs: SmallVec<[(BlockId, ValueId); 2]>,
    ) {
        self.ir.blocks[block.index()].phis.push(Phi {
            dst,
            reg: Some(reg),
            inputs,
        });
    }

    fn term(&mut self, block: BlockId, term: Terminator) {
        self.ir.blocks[block.index()].term = term;
    }

    fn finish(self) -> FunctionIr {
        self.ir
            .verify()
            .expect("hand-built IR must verify before optimize");
        self.ir
    }
}

#[test]
fn lattice_algebraic_laws() {
    let samples = [
        TypeFact::NONE,
        TypeFact::ANY,
        TypeFact::small(0, 0),
        TypeFact::small(0, 10),
        TypeFact::small(5, 20),
        TypeFact::small(-5, 5),
        TypeFact::SMALL_ANY,
        TypeFact::INTEGER,
        TypeFact::FLOAT,
        TypeFact::NUMBER,
        TypeFact::ATOM,
        TypeFact::BOOLEAN,
        TypeFact::atom_exact(TRUE_WORD),
        TypeFact::atom_exact(FALSE_WORD),
        TypeFact::atom_exact(ATOM_OK),
        TypeFact::NIL,
        TypeFact::CONS,
        TypeFact::cons(ConsTail::Nil),
        TypeFact::cons(ConsTail::ProperList),
        TypeFact::cons(ConsTail::NonemptyProperList),
        TypeFact::cons(ConsTail::Cons),
        TypeFact::LIST,
        TypeFact::PROPER_LIST,
        TypeFact::TUPLE,
        TypeFact::tuple_min(2),
        TypeFact::tuple_exact(3, None),
        TypeFact::tuple_exact(3, Some(ATOM_OK)),
        TypeFact::tuple_exact(3, Some(ATOM_ERROR)),
        TypeFact::MAP,
        TypeFact::BITSTRING,
        TypeFact::BINARY,
        TypeFact::bitstring(16),
        TypeFact::FUN,
        TypeFact::fun(Some(2)),
        TypeFact::PID,
        TypeFact::PORT,
        TypeFact::REFERENCE,
        TypeFact::IDENTIFIER,
        TypeFact::ATOM.join(TypeFact::tuple_exact(2, Some(ATOM_OK))),
    ];

    for &a in &samples {
        assert_eq!(a.join(a), a, "join idempotence failed for {a}");
        assert_eq!(a.meet(a), a, "meet idempotence failed for {a}");
        assert_eq!(a.join(TypeFact::NONE), a, "join bottom failed for {a}");
        assert_eq!(a.meet(TypeFact::ANY), a, "meet top failed for {a}");
        assert_eq!(a.join(TypeFact::ANY), TypeFact::ANY);
        assert_eq!(a.meet(TypeFact::NONE), TypeFact::NONE);
        for &b in &samples {
            assert_eq!(
                a.join(b),
                b.join(a),
                "join commutativity failed for {a}, {b}"
            );
            assert_eq!(
                a.meet(b),
                b.meet(a),
                "meet commutativity failed for {a}, {b}"
            );
            // Subtype monotonicity: `meet(a, b) <= a <= join(a, b)`.
            assert!(
                a.meet(b).is_subtype_of(a),
                "meet not lower bound for {a}, {b}"
            );
            assert!(
                a.is_subtype_of(a.join(b)),
                "join not upper bound for {a}, {b}"
            );
        }
    }
    // Spot-check associativity on tricky combinations.
    for &a in &samples[..18] {
        for &b in &samples[..18] {
            for &c in &samples[..18] {
                assert_eq!(
                    a.join(b).join(c),
                    a.join(b.join(c)),
                    "join associativity failed for {a}, {b}, {c}"
                );
                assert_eq!(
                    a.meet(b).meet(c),
                    a.meet(b.meet(c)),
                    "meet associativity failed for {a}, {b}, {c}"
                );
            }
        }
    }
}

#[test]
fn guard_elimination_all_fact_sources() {
    let mut h = HandIr::new(4);
    let b0 = h.block(false);
    let p0 = ValueId(0);
    let p1 = ValueId(1);
    let p2 = ValueId(2);
    let p3 = ValueId(3);
    h.set_ty(p0, TypeFact::small(0, 100));
    h.set_ty(p1, TypeFact::small(1, 50));
    h.set_ty(p2, TypeFact::PORT);
    h.set_ty(p3, TypeFact::REFERENCE);
    let r0 = h.reexec(
        b0,
        ReexecKind::RegionEntry,
        smallvec![(0, p0), (1, p1), (2, p2), (3, p3)],
    );

    // 1. Small int add with known range eliminates `IsSmall`, `IsInteger`, `IsNumber`, `IsIntInRange`.
    let sum = h.val(TypeFact::ANY);
    h.emit(
        b0,
        Some(sum),
        IrOp::Arith {
            op: ArithOp::Add,
            lhs: p0,
            rhs: p1,
            reexec: Some(r0),
            raises: true,
        },
    );
    h.emit(
        b0,
        None,
        IrOp::Guard {
            test: TestOp::IsSmall,
            args: smallvec![sum],
            reexec: r0,
            reason: ExitReason::FunctionClause,
        },
    );
    h.emit(
        b0,
        None,
        IrOp::Guard {
            test: TestOp::IsInteger,
            args: smallvec![sum],
            reexec: r0,
            reason: ExitReason::FunctionClause,
        },
    );
    h.emit(
        b0,
        None,
        IrOp::Guard {
            test: TestOp::IsNumber,
            args: smallvec![sum],
            reexec: r0,
            reason: ExitReason::FunctionClause,
        },
    );
    h.emit(
        b0,
        None,
        IrOp::Guard {
            test: TestOp::IsIntInRange {
                min: Term::make_small(1).tagged_word(),
                max: Term::make_small(150).tagged_word(),
            },
            args: smallvec![sum],
            reexec: r0,
            reason: ExitReason::FunctionClause,
        },
    );

    // 3. Proper list cons chain -> `GetTl` -> `IsNonemptyList` eliminated!
    let nil = h.cnst(Const::Immed(NIL_WORD));
    let c1 = h.val(TypeFact::ANY);
    h.emit(
        b0,
        Some(c1),
        IrOp::MakeCons {
            head: p0,
            tail: nil,
        },
    );
    let c2 = h.val(TypeFact::ANY);
    h.emit(b0, Some(c2), IrOp::MakeCons { head: p1, tail: c1 });
    let tl = h.val(TypeFact::ANY);
    h.emit(b0, Some(tl), IrOp::GetTl(c2));
    h.emit(
        b0,
        None,
        IrOp::Guard {
            test: TestOp::IsNonemptyList,
            args: smallvec![tl],
            reexec: r0,
            reason: ExitReason::FunctionClause,
        },
    );
    let tl2 = h.val(TypeFact::ANY);
    h.emit(b0, Some(tl2), IrOp::GetTl(tl));
    h.emit(
        b0,
        None,
        IrOp::Guard {
            test: TestOp::IsList,
            args: smallvec![tl2],
            reexec: r0,
            reason: ExitReason::FunctionClause,
        },
    );

    // 4. Tuple construction + repeated `IsTuple` / `TestArity` / `IsTaggedTuple` eliminated.
    let ok = h.cnst(Const::Immed(ATOM_OK));
    let tup = h.val(TypeFact::ANY);
    h.emit(b0, Some(tup), IrOp::MakeTuple(smallvec![ok, sum]));
    h.emit(
        b0,
        None,
        IrOp::Guard {
            test: TestOp::IsTuple,
            args: smallvec![tup],
            reexec: r0,
            reason: ExitReason::FunctionClause,
        },
    );
    h.emit(
        b0,
        None,
        IrOp::Guard {
            test: TestOp::TestArity(2),
            args: smallvec![tup],
            reexec: r0,
            reason: ExitReason::FunctionClause,
        },
    );
    h.emit(
        b0,
        None,
        IrOp::Guard {
            test: TestOp::IsTupleOfArity(2),
            args: smallvec![tup],
            reexec: r0,
            reason: ExitReason::FunctionClause,
        },
    );
    h.emit(
        b0,
        None,
        IrOp::Guard {
            test: TestOp::IsTaggedTuple {
                arity: 2,
                tag: ATOM_OK,
            },
            args: smallvec![tup],
            reexec: r0,
            reason: ExitReason::FunctionClause,
        },
    );

    // 5. Pid, Port, Reference, Atom/Boolean.
    let pid = h.val(TypeFact::ANY);
    h.emit(
        b0,
        Some(pid),
        IrOp::PureBif {
            op: PureBifOp::SelfPid,
            args: SmallVec::new(),
            reexec: None,
        },
    );
    h.emit(
        b0,
        None,
        IrOp::Guard {
            test: TestOp::IsPid,
            args: smallvec![pid],
            reexec: r0,
            reason: ExitReason::FunctionClause,
        },
    );
    h.emit(
        b0,
        None,
        IrOp::Guard {
            test: TestOp::IsPort,
            args: smallvec![p2],
            reexec: r0,
            reason: ExitReason::FunctionClause,
        },
    );
    h.emit(
        b0,
        None,
        IrOp::Guard {
            test: TestOp::IsReference,
            args: smallvec![p3],
            reexec: r0,
            reason: ExitReason::FunctionClause,
        },
    );
    h.emit(
        b0,
        None,
        IrOp::Guard {
            test: TestOp::IsAtom,
            args: smallvec![ok],
            reexec: r0,
            reason: ExitReason::FunctionClause,
        },
    );

    h.term(b0, Terminator::Return(tup));

    let mut ir = h.finish();
    let stats = optimize_ir(&mut ir);
    ir.verify().expect("verify after optimize");

    assert_eq!(stats.guards_before, 14);
    assert_eq!(
        stats.guards_after, 0,
        "all 14 guards should be eliminated:\n{ir}"
    );
    assert_eq!(stats.guards_eliminated, 14);
    assert_eq!(ir.values[sum.index()].ty, TypeFact::small(1, 150));
}

#[test]
fn soundness_negative_improper_cons_and_non_binary_bitstring() {
    let mut h = HandIr::new(2);
    let b0 = h.block(false);
    let p_cons = ValueId(0);
    let p_bits = ValueId(1);
    // `p_cons` is a Cons whose tail is unknown (possibly improper), `p_bits` is a unit-1 bitstring.
    h.set_ty(p_cons, TypeFact::CONS);
    h.set_ty(p_bits, TypeFact::BITSTRING);
    let r0 = h.reexec(
        b0,
        ReexecKind::RegionEntry,
        smallvec![(0, p_cons), (1, p_bits)],
    );

    let tl = h.val(TypeFact::ANY);
    h.emit(b0, Some(tl), IrOp::GetTl(p_cons));
    // Must NOT be eliminated: tail of an arbitrary cons cell might not be a list.
    h.emit(
        b0,
        None,
        IrOp::Guard {
            test: TestOp::IsList,
            args: smallvec![tl],
            reexec: r0,
            reason: ExitReason::FunctionClause,
        },
    );
    // `IsBitstr` IS eliminated (unit-1 bitstring), but `IsBinary` MUST STAY (not multiple of 8).
    h.emit(
        b0,
        None,
        IrOp::Guard {
            test: TestOp::IsBitstr,
            args: smallvec![p_bits],
            reexec: r0,
            reason: ExitReason::FunctionClause,
        },
    );
    h.emit(
        b0,
        None,
        IrOp::Guard {
            test: TestOp::IsBinary,
            args: smallvec![p_bits],
            reexec: r0,
            reason: ExitReason::FunctionClause,
        },
    );
    h.term(b0, Terminator::Return(tl));

    let mut ir = h.finish();
    let stats = optimize_ir(&mut ir);
    ir.verify().expect("verify");

    assert_eq!(stats.guards_before, 3);
    assert_eq!(stats.guards_eliminated, 1);
    assert_eq!(stats.guards_after, 2);
}

#[test]
fn branch_narrowing_and_boolean_subtraction() {
    let mut h = HandIr::new(2);
    let b0 = h.block(false);
    let b_then = h.block(false);
    let b_else = h.block(false);
    let p_list = ValueId(0);
    let p_bool = ValueId(1);
    h.set_ty(p_list, TypeFact::LIST);
    h.set_ty(p_bool, TypeFact::BOOLEAN);
    let r0 = h.reexec(
        b0,
        ReexecKind::RegionEntry,
        smallvec![(0, p_list), (1, p_bool)],
    );
    let c_true = h.cnst(Const::Immed(TRUE_WORD));
    let c_false = h.cnst(Const::Immed(FALSE_WORD));

    // Branch on `IsNonemptyList(p_list)` -> else narrows `LIST \ CONS = NIL`!
    h.term(
        b0,
        Terminator::Branch {
            test: TestOp::IsNonemptyList,
            args: smallvec![p_list],
            then_bb: b_then,
            else_bb: b_else,
        },
    );

    // Then: `p_list` is Cons -> guard `IsNonemptyList` dropped; branch on `p_bool =:= true`.
    let b_t1 = h.block(false);
    let b_t2 = h.block(false);
    h.emit(
        b_then,
        None,
        IrOp::Guard {
            test: TestOp::IsNonemptyList,
            args: smallvec![p_list],
            reexec: r0,
            reason: ExitReason::FunctionClause,
        },
    );
    h.term(
        b_then,
        Terminator::Branch {
            test: TestOp::IsEqExact,
            args: smallvec![p_bool, c_true],
            then_bb: b_t1,
            else_bb: b_t2,
        },
    );
    h.emit(
        b_t1,
        None,
        IrOp::Guard {
            test: TestOp::IsEqExact,
            args: smallvec![p_bool, c_true],
            reexec: r0,
            reason: ExitReason::FunctionClause,
        },
    );
    h.term(b_t1, Terminator::Return(p_bool));

    // Else of `p_bool =:= true` narrows `Boolean \ {true} = {false}` -> `IsEqExact(p_bool, false)` dropped!
    h.emit(
        b_t2,
        None,
        IrOp::Guard {
            test: TestOp::IsEqExact,
            args: smallvec![p_bool, c_false],
            reexec: r0,
            reason: ExitReason::FunctionClause,
        },
    );
    h.term(b_t2, Terminator::Return(p_bool));

    // Else of `IsNonemptyList(p_list)` -> `IsNil(p_list)` dropped!
    h.emit(
        b_else,
        None,
        IrOp::Guard {
            test: TestOp::IsNil,
            args: smallvec![p_list],
            reexec: r0,
            reason: ExitReason::FunctionClause,
        },
    );
    h.term(b_else, Terminator::Return(p_list));

    let mut ir = h.finish();
    let stats = optimize_ir(&mut ir);
    ir.verify().expect("verify");

    assert_eq!(stats.guards_before, 4);
    assert_eq!(
        stats.guards_after, 0,
        "all 4 narrowed guards should be dropped:\n{ir}"
    );
}

#[test]
fn join_merges_facts_and_phi_types() {
    let mut h = HandIr::new(2);
    let b0 = h.block(false);
    let b_left = h.block(false);
    let b_right = h.block(false);
    let b_join = h.block(false);
    let p_flag = ValueId(0);
    let p_x = ValueId(1);
    let r0 = h.reexec(
        b0,
        ReexecKind::RegionEntry,
        smallvec![(0, p_flag), (1, p_x)],
    );
    let c0 = h.cnst(SMALL(0));
    let c1 = h.cnst(SMALL(1));

    h.term(
        b0,
        Terminator::Branch {
            test: TestOp::IsAtom,
            args: smallvec![p_flag],
            then_bb: b_left,
            else_bb: b_right,
        },
    );

    // Left narrows `p_x` to `Integer`; right narrows `p_x` to `Float`.
    h.emit(
        b_left,
        None,
        IrOp::Guard {
            test: TestOp::IsInteger,
            args: smallvec![p_x],
            reexec: r0,
            reason: ExitReason::FunctionClause,
        },
    );
    h.term(b_left, Terminator::Jump(b_join));

    h.emit(
        b_right,
        None,
        IrOp::Guard {
            test: TestOp::IsFloat,
            args: smallvec![p_x],
            reexec: r0,
            reason: ExitReason::FunctionClause,
        },
    );
    h.term(b_right, Terminator::Jump(b_join));

    // At join: `p_x` is `Number` (join of Integer & Float), `phi_v` is `Small(0..=1)`.
    let phi_v = h.val(TypeFact::ANY);
    h.phi(b_join, phi_v, 0, smallvec![(b_left, c0), (b_right, c1)]);
    h.emit(
        b_join,
        None,
        IrOp::Guard {
            test: TestOp::IsNumber,
            args: smallvec![p_x],
            reexec: r0,
            reason: ExitReason::FunctionClause,
        },
    );
    h.emit(
        b_join,
        None,
        IrOp::Guard {
            test: TestOp::IsSmall,
            args: smallvec![phi_v],
            reexec: r0,
            reason: ExitReason::FunctionClause,
        },
    );
    // `IsInteger(p_x)` must NOT be dropped because right edge was Float!
    h.emit(
        b_join,
        None,
        IrOp::Guard {
            test: TestOp::IsInteger,
            args: smallvec![p_x],
            reexec: r0,
            reason: ExitReason::FunctionClause,
        },
    );
    h.term(b_join, Terminator::Return(phi_v));

    let mut ir = h.finish();
    let stats = optimize_ir(&mut ir);
    ir.verify().expect("verify");

    assert_eq!(ir.values[phi_v.index()].ty, TypeFact::small(0, 1));
    assert_eq!(stats.guards_before, 5);
    assert_eq!(stats.guards_eliminated, 2); // IsNumber(p_x) and IsSmall(phi_v)
    assert_eq!(stats.guards_after, 3); // IsInteger in left, IsFloat in right, IsInteger in join
}

#[test]
fn loop_phi_bounded_countdown_and_growing_counter_widening() {
    // Loop 1: `N` starts at 100, loops while `N >= 1` with `N' = N - 1`; `Acc` starts at 0 with
    // `Acc' = Acc + 1`.
    // - `N` should converge (via widening + Tarski narrowing) to `Small(0..=100)` -> `IsSmall(N)` dropped!
    // - `Acc` should widen to `Integer(0..=+inf)` -> `IsInteger(Acc)` and `IsIntGe(Acc, 0)` dropped,
    //   but `IsSmall(Acc)` MUST STAY (could overflow into a bignum)!
    let mut h = HandIr::new(0);
    let b_pre = h.block(false);
    let b_head = h.block(true);
    let b_body = h.block(false);
    let b_exit = h.block(false);
    let c0 = h.cnst(SMALL(0));
    let c1 = h.cnst(SMALL(1));
    let c100 = h.cnst(SMALL(100));

    let _r0 = h.reexec(b_pre, ReexecKind::RegionEntry, SmallVec::new());
    h.term(b_pre, Terminator::Jump(b_head));

    let phi_n = h.val(TypeFact::ANY);
    let phi_acc = h.val(TypeFact::ANY);
    let n_next = h.val(TypeFact::ANY);
    let acc_next = h.val(TypeFact::ANY);
    h.phi(b_head, phi_n, 0, smallvec![(b_pre, c100), (b_body, n_next)]);
    h.phi(
        b_head,
        phi_acc,
        1,
        smallvec![(b_pre, c0), (b_body, acc_next)],
    );
    let r_loop = h.reexec(
        b_head,
        ReexecKind::LoopHead,
        smallvec![(0, phi_n), (1, phi_acc)],
    );
    h.emit(
        b_head,
        None,
        IrOp::Guard {
            test: TestOp::IsSmall,
            args: smallvec![phi_n],
            reexec: r_loop,
            reason: ExitReason::FunctionClause,
        },
    );
    h.emit(
        b_head,
        None,
        IrOp::Guard {
            test: TestOp::IsInteger,
            args: smallvec![phi_acc],
            reexec: r_loop,
            reason: ExitReason::FunctionClause,
        },
    );
    h.emit(
        b_head,
        None,
        IrOp::Guard {
            test: TestOp::IsIntGe {
                min: Term::make_small(0).tagged_word(),
            },
            args: smallvec![phi_acc],
            reexec: r_loop,
            reason: ExitReason::FunctionClause,
        },
    );
    h.emit(
        b_head,
        None,
        IrOp::Guard {
            test: TestOp::IsSmall,
            args: smallvec![phi_acc],
            reexec: r_loop,
            reason: ExitReason::FunctionClause,
        },
    );
    h.term(
        b_head,
        Terminator::Branch {
            test: TestOp::IsIntGe {
                min: Term::make_small(1).tagged_word(),
            },
            args: smallvec![phi_n],
            then_bb: b_body,
            else_bb: b_exit,
        },
    );

    h.emit(
        b_body,
        Some(n_next),
        IrOp::Arith {
            op: ArithOp::Sub,
            lhs: phi_n,
            rhs: c1,
            reexec: Some(r_loop),
            raises: true,
        },
    );
    h.emit(
        b_body,
        Some(acc_next),
        IrOp::Arith {
            op: ArithOp::Add,
            lhs: phi_acc,
            rhs: c1,
            reexec: Some(r_loop),
            raises: true,
        },
    );
    h.term(b_body, Terminator::Jump(b_head));
    h.term(b_exit, Terminator::Return(phi_acc));

    let mut ir = h.finish();
    let stats = optimize_ir(&mut ir);
    ir.verify().expect("verify");

    // Because `guard IsSmall(phi_acc)` sits inside the loop before `Acc + 1`, any iteration
    // reaching the back-edge satisfied `Acc <= MAX_SMALL`, so Tarski narrowing proves the exact
    // tight bound `0..=(MAX_SMALL + 1)` — which still exceeds `MAX_SMALL`, so `IsSmall(phi_acc)`
    // stays!
    assert_eq!(ir.values[phi_n.index()].ty, TypeFact::small(0, 100));
    assert_eq!(
        ir.values[phi_acc.index()].ty,
        TypeFact::integer_range(IntRange {
            min: Some(0),
            max: Some(MAX_SMALL + 1),
        })
    );
    assert!(!ir.values[phi_acc.index()].ty.always_small());
    assert_eq!(stats.guards_before, 4);
    assert_eq!(stats.guards_eliminated, 3); // IsSmall(N), IsInteger(Acc), IsIntGe(Acc, 0)
    assert_eq!(stats.guards_after, 1); // IsSmall(Acc) stays!

    // Without an `IsSmall` guard inside the loop body, `Acc' = Acc + 1` widens to `0..=+inf`.
    let mut h2 = HandIr::new(1);
    let p_flag = ValueId(0);
    let b_pre = h2.block(false);
    let b_head = h2.block(true);
    let b_body = h2.block(false);
    let b_exit = h2.block(false);
    let c0 = h2.cnst(SMALL(0));
    let c1 = h2.cnst(SMALL(1));
    let _r0 = h2.reexec(b_pre, ReexecKind::RegionEntry, smallvec![(0, p_flag)]);
    h2.term(b_pre, Terminator::Jump(b_head));
    let phi_acc = h2.val(TypeFact::ANY);
    let acc_next = h2.val(TypeFact::ANY);
    h2.phi(
        b_head,
        phi_acc,
        1,
        smallvec![(b_pre, c0), (b_body, acc_next)],
    );
    let r_loop = h2.reexec(
        b_head,
        ReexecKind::LoopHead,
        smallvec![(0, p_flag), (1, phi_acc)],
    );
    h2.term(
        b_head,
        Terminator::Branch {
            test: TestOp::IsAtom,
            args: smallvec![p_flag],
            then_bb: b_body,
            else_bb: b_exit,
        },
    );
    h2.emit(
        b_body,
        Some(acc_next),
        IrOp::Arith {
            op: ArithOp::Add,
            lhs: phi_acc,
            rhs: c1,
            reexec: Some(r_loop),
            raises: true,
        },
    );
    h2.term(b_body, Terminator::Jump(b_head));
    h2.emit(
        b_exit,
        None,
        IrOp::Guard {
            test: TestOp::IsSmall,
            args: smallvec![phi_acc],
            reexec: r_loop,
            reason: ExitReason::FunctionClause,
        },
    );
    h2.term(b_exit, Terminator::Return(phi_acc));
    let mut ir2 = h2.finish();
    let stats2 = optimize_ir(&mut ir2);
    ir2.verify().expect("verify");
    assert_eq!(
        ir2.values[phi_acc.index()].ty,
        TypeFact::integer_range(IntRange {
            min: Some(0),
            max: None,
        })
    );
    assert_eq!(stats2.guards_after, 1);
}

#[test]
fn loop_phi_proper_list_drops_is_nil_at_exit() {
    let mut h = HandIr::new(1);
    let b_pre = h.block(false);
    let b_head = h.block(true);
    let b_body = h.block(false);
    let b_exit = h.block(false);
    let p0 = ValueId(0);
    h.set_ty(p0, TypeFact::PROPER_LIST);
    let _r0 = h.reexec(b_pre, ReexecKind::RegionEntry, smallvec![(0, p0)]);
    h.term(b_pre, Terminator::Jump(b_head));

    let phi_l = h.val(TypeFact::ANY);
    let tl = h.val(TypeFact::ANY);
    h.phi(b_head, phi_l, 0, smallvec![(b_pre, p0), (b_body, tl)]);
    let r_loop = h.reexec(b_head, ReexecKind::LoopHead, smallvec![(0, phi_l)]);
    h.term(
        b_head,
        Terminator::Branch {
            test: TestOp::IsNonemptyList,
            args: smallvec![phi_l],
            then_bb: b_body,
            else_bb: b_exit,
        },
    );

    h.emit(b_body, Some(tl), IrOp::GetTl(phi_l));
    h.term(b_body, Terminator::Jump(b_head));

    h.emit(
        b_exit,
        None,
        IrOp::Guard {
            test: TestOp::IsNil,
            args: smallvec![phi_l],
            reexec: r_loop,
            reason: ExitReason::FunctionClause,
        },
    );
    h.term(b_exit, Terminator::Return(phi_l));

    let mut ir = h.finish();
    let stats = optimize_ir(&mut ir);
    ir.verify().expect("verify");

    assert_eq!(ir.values[phi_l.index()].ty, TypeFact::PROPER_LIST);
    assert_eq!(stats.guards_before, 1);
    assert_eq!(
        stats.guards_after, 0,
        "IsNil on proper-list exit should drop:\n{ir}"
    );
}

#[test]
fn loop_phi_soundness_unknown_backedge_widens_to_any() {
    // Entry passes `0` (Small), but back-edge passes result of an unknown `CallExt` (`ANY`).
    // Loop phi MUST widen to `ANY` and MUST NOT drop `IsInteger` inside the loop!
    let mut h = HandIr::new(1);
    let b_pre = h.block(false);
    let b_head = h.block(true);
    let b_body = h.block(false);
    let b_exit = h.block(false);
    let p0 = ValueId(0);
    let c0 = h.cnst(SMALL(0));
    let _r0 = h.reexec(b_pre, ReexecKind::RegionEntry, smallvec![(0, p0)]);
    h.term(b_pre, Terminator::Jump(b_head));

    let phi_acc = h.val(TypeFact::ANY);
    let call_res = h.val(TypeFact::ANY);
    h.phi(
        b_head,
        phi_acc,
        0,
        smallvec![(b_pre, c0), (b_body, call_res)],
    );
    let r_loop = h.reexec(b_head, ReexecKind::LoopHead, smallvec![(0, phi_acc)]);
    h.emit(
        b_head,
        None,
        IrOp::Guard {
            test: TestOp::IsInteger,
            args: smallvec![phi_acc],
            reexec: r_loop,
            reason: ExitReason::FunctionClause,
        },
    );
    h.term(
        b_head,
        Terminator::Branch {
            test: TestOp::IsAtom,
            args: smallvec![p0],
            then_bb: b_body,
            else_bb: b_exit,
        },
    );

    h.emit(
        b_body,
        Some(call_res),
        IrOp::CallExt {
            export: 0,
            is_self: false,
            args: smallvec![phi_acc],
        },
    );
    let _r_after = h.reexec(b_body, ReexecKind::AfterImpure, smallvec![(0, call_res)]);
    h.term(b_body, Terminator::Jump(b_head));
    h.term(b_exit, Terminator::Return(phi_acc));

    let mut ir = h.finish();
    let stats = optimize_ir(&mut ir);
    ir.verify().expect("verify");

    assert_eq!(ir.values[phi_acc.index()].ty, TypeFact::ANY);
    assert_eq!(stats.guards_before, 1);
    assert_eq!(stats.guards_eliminated, 0);
    assert_eq!(stats.guards_after, 1);
}

#[test]
fn constant_folding_arith_bitwise_cmp_select_and_type_tests() {
    let mut h = HandIr::new(0);
    let b0 = h.block(false);
    let b_case1 = h.block(false);
    let b_case2 = h.block(false);
    let b_def = h.block(false);
    let r0 = h.reexec(b0, ReexecKind::RegionEntry, SmallVec::new());

    let c10 = h.cnst(SMALL(10));
    let c3 = h.cnst(SMALL(3));
    let c_neg7 = h.cnst(SMALL(-7));
    let c2 = h.cnst(SMALL(2));
    let c0 = h.cnst(SMALL(0));
    let c_max = h.cnst(SMALL(MAX_SMALL));
    let c_min = h.cnst(SMALL(MIN_SMALL));

    // Arithmetic: 10 + 3 = 13; 13 * 2 = 26; -7 div 2 = -3; -7 rem 2 = -1; -( -3 ) = 3
    let v_add = h.val(TypeFact::ANY);
    h.emit(
        b0,
        Some(v_add),
        IrOp::Arith {
            op: ArithOp::Add,
            lhs: c10,
            rhs: c3,
            reexec: Some(r0),
            raises: true,
        },
    );
    let v_mul = h.val(TypeFact::ANY);
    h.emit(
        b0,
        Some(v_mul),
        IrOp::Arith {
            op: ArithOp::Mul,
            lhs: v_add,
            rhs: c2,
            reexec: Some(r0),
            raises: true,
        },
    );
    let v_div = h.val(TypeFact::ANY);
    h.emit(
        b0,
        Some(v_div),
        IrOp::Arith {
            op: ArithOp::IntDiv,
            lhs: c_neg7,
            rhs: c2,
            reexec: Some(r0),
            raises: true,
        },
    );
    let v_rem = h.val(TypeFact::ANY);
    h.emit(
        b0,
        Some(v_rem),
        IrOp::Arith {
            op: ArithOp::Rem,
            lhs: c_neg7,
            rhs: c2,
            reexec: Some(r0),
            raises: true,
        },
    );
    let v_neg = h.val(TypeFact::ANY);
    h.emit(
        b0,
        Some(v_neg),
        IrOp::UnaryArith {
            op: UnaryArithOp::Neg,
            src: v_div,
            reexec: Some(r0),
            raises: true,
        },
    );

    // Bitwise: (26 band 15) bor 1 = 11; (11 bxor 3) bsl 1 = 16; 16 bsr 2 = 4; bnot 4 = -5
    let c15 = h.cnst(SMALL(15));
    let c1 = h.cnst(SMALL(1));
    let v_and = h.val(TypeFact::ANY);
    h.emit(
        b0,
        Some(v_and),
        IrOp::Arith {
            op: ArithOp::Band,
            lhs: v_mul,
            rhs: c15,
            reexec: Some(r0),
            raises: true,
        },
    );
    let v_or = h.val(TypeFact::ANY);
    h.emit(
        b0,
        Some(v_or),
        IrOp::Arith {
            op: ArithOp::Bor,
            lhs: v_and,
            rhs: c1,
            reexec: Some(r0),
            raises: true,
        },
    );
    let v_xor = h.val(TypeFact::ANY);
    h.emit(
        b0,
        Some(v_xor),
        IrOp::Arith {
            op: ArithOp::Bxor,
            lhs: v_or,
            rhs: v_neg,
            reexec: Some(r0),
            raises: true,
        },
    );
    let v_bsl = h.val(TypeFact::ANY);
    h.emit(
        b0,
        Some(v_bsl),
        IrOp::Arith {
            op: ArithOp::Bsl,
            lhs: v_xor,
            rhs: c1,
            reexec: Some(r0),
            raises: true,
        },
    );
    let v_bsr = h.val(TypeFact::ANY);
    h.emit(
        b0,
        Some(v_bsr),
        IrOp::Arith {
            op: ArithOp::Bsr,
            lhs: v_bsl,
            rhs: c2,
            reexec: Some(r0),
            raises: true,
        },
    );
    let v_bnot = h.val(TypeFact::ANY);
    h.emit(
        b0,
        Some(v_bnot),
        IrOp::UnaryArith {
            op: UnaryArithOp::Bnot,
            src: v_bsr,
            reexec: Some(r0),
            raises: true,
        },
    );

    // Comparison BIF on constants: -5 < -1 -> true.
    let v_lt = h.val(TypeFact::ANY);
    h.emit(
        b0,
        Some(v_lt),
        IrOp::PureBif {
            op: PureBifOp::IsLt,
            args: smallvec![v_bnot, v_rem],
            reexec: None,
        },
    );
    // Type test on folded constant `v_lt` (`true`): `IsBoolean` dropped!
    h.emit(
        b0,
        None,
        IrOp::Guard {
            test: TestOp::IsBoolean,
            args: smallvec![v_lt],
            reexec: r0,
            reason: ExitReason::FunctionClause,
        },
    );

    // Soundness: division by zero and small overflow must NOT fold!
    let v_div0 = h.val(TypeFact::ANY);
    h.emit(
        b0,
        Some(v_div0),
        IrOp::Arith {
            op: ArithOp::IntDiv,
            lhs: c10,
            rhs: c0,
            reexec: Some(r0),
            raises: true,
        },
    );
    let v_ovf = h.val(TypeFact::ANY);
    h.emit(
        b0,
        Some(v_ovf),
        IrOp::Arith {
            op: ArithOp::Add,
            lhs: c_max,
            rhs: c1,
            reexec: Some(r0),
            raises: true,
        },
    );
    let v_und = h.val(TypeFact::ANY);
    h.emit(
        b0,
        Some(v_und),
        IrOp::Arith {
            op: ArithOp::Sub,
            lhs: c_min,
            rhs: c1,
            reexec: Some(r0),
            raises: true,
        },
    );

    // `select_val` (`Switch`) on folded constant `v_bsr` (= 4) folds to `Jump(b_case2)`!
    h.term(
        b0,
        Terminator::Switch {
            src: v_bsr,
            kind: SwitchKind::Val,
            cases: smallvec![(SMALL(2), b_case1), (SMALL(4), b_case2)],
            default: SwitchDefault::Block(b_def),
        },
    );
    h.term(b_case1, Terminator::Return(v_div0));
    h.term(b_case2, Terminator::Return(v_bnot));
    h.term(b_def, Terminator::Return(v_ovf));

    let mut ir = h.finish();
    let stats = optimize_ir(&mut ir);
    ir.verify().expect("verify");

    assert_eq!(stats.constants_folded, 12);
    assert_eq!(stats.guards_eliminated, 1);
    assert_eq!(stats.switches_folded, 1);
    // Only `b0` and `b_case2` survive (dead `b_case1` and `b_def` dropped by `cleanup_cfg`).
    assert_eq!(ir.blocks.len(), 2);
    // Returned value must be the folded constant `-5`.
    let ret_val = match ir.blocks[1].term {
        Terminator::Return(v) => v,
        ref other => panic!("expected Return, got {other:?}"),
    };
    assert_eq!(ir.values[ret_val.index()].ty, TypeFact::small_exact(-5));
    // Non-foldable ops (`div 0`, `MAX_SMALL + 1`, `MIN_SMALL - 1`) remain in `b0`.
    let arith_left = ir.blocks[0]
        .insts
        .iter()
        .filter(|i| matches!(i.op, IrOp::Arith { .. }))
        .count();
    assert_eq!(arith_left, 3);
    let _ = v_und;
}

#[test]
fn select_tuple_arity_and_jump_on_val_fold() {
    // 1. `select_tuple_arity` on a known 3-tuple folds to the arity-3 arm.
    let mut h = HandIr::new(1);
    let b0 = h.block(false);
    let b2 = h.block(false);
    let b3 = h.block(false);
    let p0 = ValueId(0);
    h.set_ty(p0, TypeFact::tuple_exact(3, None));
    let r0 = h.reexec(b0, ReexecKind::RegionEntry, smallvec![(0, p0)]);
    let c2 = h.cnst(SMALL(2));
    let c3 = h.cnst(SMALL(3));
    h.term(
        b0,
        Terminator::Switch {
            src: p0,
            kind: SwitchKind::TupleArity,
            cases: smallvec![(Const::Immed(2 << 6), b2), (Const::Immed(3 << 6), b3),],
            default: SwitchDefault::Exit(r0),
        },
    );
    h.term(b2, Terminator::Return(c2));
    h.term(b3, Terminator::Return(c3));

    let mut ir = h.finish();
    let stats = optimize_ir(&mut ir);
    ir.verify().expect("verify");
    assert_eq!(stats.switches_folded, 1);
    assert_eq!(ir.blocks.len(), 2);
    assert_eq!(ir.blocks[1].term, Terminator::Return(c3));

    // 2. `jump_on_val` on an atom folds to `ExitToBaseline` default.
    let mut h2 = HandIr::new(1);
    let b0 = h2.block(false);
    let b_arm = h2.block(false);
    let p0 = ValueId(0);
    h2.set_ty(p0, TypeFact::ATOM);
    let r0 = h2.reexec(b0, ReexecKind::RegionEntry, smallvec![(0, p0)]);
    h2.term(
        b0,
        Terminator::Switch {
            src: p0,
            kind: SwitchKind::JumpOnVal { base: 0 },
            cases: smallvec![(Const::Word(0), b_arm)],
            default: SwitchDefault::Exit(r0),
        },
    );
    h2.term(b_arm, Terminator::Return(p0));

    let mut ir2 = h2.finish();
    let stats2 = optimize_ir(&mut ir2);
    ir2.verify().expect("verify");
    assert_eq!(stats2.switches_folded, 1);
    assert_eq!(ir2.blocks.len(), 1);
    assert_eq!(
        ir2.blocks[0].term,
        Terminator::ExitToBaseline {
            reexec: r0,
            reason: ExitReason::FunctionClause,
        }
    );
}

#[test]
fn eq_vs_eq_exact_number_soundness() {
    let mut h = HandIr::new(2);
    let b0 = h.block(false);
    let p_int = ValueId(0);
    let p_flt = ValueId(1);
    h.set_ty(p_int, TypeFact::INTEGER);
    h.set_ty(p_flt, TypeFact::FLOAT);
    let r0 = h.reexec(
        b0,
        ReexecKind::RegionEntry,
        smallvec![(0, p_int), (1, p_flt)],
    );

    // `IsNeExact(int, float)` is ALWAYS TRUE (dropped), while `IsEq(int, float)` is UNKNOWN (kept: `1 == 1.0`).
    h.emit(
        b0,
        None,
        IrOp::Guard {
            test: TestOp::IsNeExact,
            args: smallvec![p_int, p_flt],
            reexec: r0,
            reason: ExitReason::FunctionClause,
        },
    );
    h.emit(
        b0,
        None,
        IrOp::Guard {
            test: TestOp::IsEq,
            args: smallvec![p_int, p_flt],
            reexec: r0,
            reason: ExitReason::FunctionClause,
        },
    );
    h.term(b0, Terminator::Return(p_int));

    let mut ir = h.finish();
    let stats = optimize_ir(&mut ir);
    ir.verify().expect("verify");
    assert_eq!(stats.guards_before, 2);
    assert_eq!(stats.guards_eliminated, 1);
    assert_eq!(stats.guards_after, 1);
}

#[test]
fn json_string_ascii_check() {
    // Confirm `json:string_ascii/7` status: it uses `bs_*` instructions not in the builder.
    arinsal_vm::nif_test_support::erl_init_test_runtime();
    {
        use arinsal_term::global_atoms;
        use arinsal_tier2::build::ModuleIndex;

        let mut cmd = arinsal_test_child::timeout();
        cmd.args([
            "30",
            "erl",
            "-noshell",
            "-eval",
            "io:format(\"~s\", [code:lib_dir(stdlib)]), halt().",
        ]);
        let out = arinsal_test_child::CommandExt::output_polled(&mut cmd)
            .expect("erl prints the stdlib dir");
        assert!(out.status.success(), "erl failed: {out:?}");
        let stdlib = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let bytes = std::fs::read(format!("{stdlib}/ebin/json.beam")).expect("read json.beam");
        let (recorded, _area, _source) = common::recorded(arinsal_vm::erts_bga(), &bytes);
        let image = recorded.image;
        assert!(
            image.types.len() > 1,
            "json.beam should retain a non-trivial Type chunk"
        );
        let index = ModuleIndex::new(&image);
        let target_atom = global_atoms().intern("string_ascii").expect("atom");
        let target_word = Term::atom(target_atom).tagged_word();
        let fi = (0..image.functions.len())
            .find(|&i| {
                image.function_ops(i).iter().any(|op| {
                    op.specific == arinsal_beamops::beam_opcodes::op_i_func_info_IaaI
                        && op.args[2].val == target_word
                        && op.args[3].val == 7
                })
            })
            .expect("json:string_ascii/7");
        let ir = index
            .build_function(&image, fi)
            .expect("json:string_ascii/7 builds with bs_* support");
        ir.verify().expect("json:string_ascii/7 verifies");
        assert!(ir.self_loop_head.is_some());
        let saw_56_small = ir.blocks.iter().flat_map(|b| &b.insts).any(|inst| {
            matches!(
                inst.op,
                IrOp::BsGetInteger {
                    size: arinsal_opt_ir::BsSize::ConstBits(56),
                    checked: false,
                    ..
                }
            ) && inst
                .dst
                .is_some_and(|d| ir.values[d.index()].ty.always_small())
        });
        assert!(
            saw_56_small,
            "expected unchecked 56-bit small BsGetInteger in json:string_ascii/7"
        );
    }
}

/// What a comparison of two integers proves about them, on both of its ways, and when it counts as
/// decided: against every pair of members of all ranges with ends in -4..=4 or none.
#[test]
fn comparisons_of_ranges_keep_every_pair_of_values() {
    let ends: Vec<Option<i64>> = [None].into_iter().chain((-4..=4).map(Some)).collect();
    let ranges: Vec<IntRange> = ends
        .iter()
        .flat_map(|&min| ends.iter().filter_map(move |&max| IntRange::new(min, max)))
        .collect();
    let small = |v: i64| Term::make_small(v).tagged_word();
    let (a, b) = (ValueId(0), ValueId(1));
    type Holds = fn(i64, i64) -> bool;
    let mut tests: Vec<(TestOp, Holds)> = vec![
        (TestOp::IsLt, |x, y| x < y),
        (TestOp::IsGe, |x, y| x >= y),
        (TestOp::IsEq, |x, y| x == y),
        (TestOp::IsNe, |x, y| x != y),
        (TestOp::IsEqExact, |x, y| x == y),
        (TestOp::IsNeExact, |x, y| x != y),
    ];
    tests.push((TestOp::IsIntGe { min: small(-2) }, |x, _| x >= -2));
    let range = TestOp::IsIntInRange {
        min: small(-2),
        max: small(3),
    };
    tests.push((range, |x, _| (-2..=3).contains(&x)));
    let facts = BlockFacts::default();
    for (test, holds) in tests {
        let unary = matches!(test, TestOp::IsIntGe { .. } | TestOp::IsIntInRange { .. });
        let args = if unary { &[a][..] } else { &[a, b][..] };
        for &l in &ranges {
            for &r in &ranges {
                let ty = |v: ValueId| TypeFact::integer_range(if v == a { l } else { r });
                let outcome = eval_test(test, args, &facts, ty);
                let (then_f, else_f) = narrow_test(test, args, &facts, ty);
                for x in (-7..=7).filter(|&x| l.contains(x)) {
                    for y in (-7..=7).filter(|&y| r.contains(y)) {
                        let taken = holds(x, y);
                        let refuted = if taken {
                            TestOutcome::AlwaysFalse
                        } else {
                            TestOutcome::AlwaysTrue
                        };
                        assert_ne!(outcome, refuted, "{test:?} {l:?} {r:?}: {x}, {y}");
                        let way = if taken { &then_f } else { &else_f };
                        for (v, n) in [(a, x), (b, y)] {
                            let fact = way.get(v, ty);
                            assert!(
                                TypeFact::small_exact(n).is_subtype_of(fact),
                                "{test:?} {l:?} {r:?}: {x}, {y} is {taken}, but {v:?} is {fact:?}"
                            );
                        }
                    }
                }
            }
        }
    }
}
