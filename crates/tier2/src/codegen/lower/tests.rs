//! Unit tests of the facts the lowering carries over switches, `element/2` and shifts.

use super::*;
use arinsal_opt_ir::IrInst;
use arinsal_term::{MAX_SMALL, Term};
use smallvec::smallvec;

fn v(i: u32) -> ValueId {
    ValueId(i)
}

fn small(i: i64) -> Const {
    Const::Immed(Term::make_small(i).tagged_word())
}

/// Of `v0`; every other value is unknown.
fn facts(of: TypeFact) -> (BlockFacts, impl Fn(ValueId) -> TypeFact + Copy) {
    let base_ty = |_| TypeFact::ANY;
    let mut facts = BlockFacts::default();
    facts.narrow(v(0), of, base_ty);
    (facts, base_ty)
}

/// An arm has the value of its case, arms with one target the join of theirs, and the default the
/// values that no case takes from its ends.
#[test]
fn switch_edges_carry_the_values_of_their_cases() {
    let switch = |default| arinsal_opt_ir::Block {
        id: BlockId(0),
        beam_label: None,
        is_loop_header: false,
        facts: smallvec![],
        phis: vec![],
        insts: vec![],
        term: Terminator::Switch {
            src: v(0),
            kind: SwitchKind::Val,
            cases: [(0, 1), (9, 1), (1, 2), (7, 2)]
                .into_iter()
                .map(|(c, to)| (small(c), BlockId(to)))
                .collect(),
            default: SwitchDefault::Block(BlockId(default)),
        },
        removed_checks: 0,
    };
    let of = |default| {
        let (cur, base_ty) = facts(TypeFact::small(0, 8));
        term_edge_facts(&switch(default), &cur, base_ty)
            .into_iter()
            .map(|(to, f)| (to, f.get(v(0), base_ty)))
            .collect::<Vec<_>>()
    };
    let [one, two, rest] = &of(3)[..] else {
        panic!("three edges");
    };
    // The case 9 never matches a value in 0..=8: its arm says nothing new, and so does the join.
    assert_eq!(*one, (1, TypeFact::small(0, 8)));
    assert_eq!(*two, (2, TypeFact::small(1, 7)));
    assert_eq!(*rest, (3, TypeFact::small(2, 8)));
    // A default that shares its block with arms is one edge with them.
    assert_eq!(of(2)[1..], [(2, TypeFact::small(1, 8))]);
}

fn after(of: TypeFact, op: IrOp) -> Option<(TypeFact, TypeFact)> {
    let (mut cur, base_ty) = facts(of);
    let inst = IrInst {
        dst: Some(v(2)),
        op,
        baseline_pc: 0,
    };
    facts_after(&inst, &mut cur, &mut IdSet::default(), base_ty)
        .then(|| (cur.get(v(0), base_ty), cur.get(v(1), base_ty)))
}

/// An `element/2` that leaves the region for a wrong position proves the position and the tuple;
/// one with a fail label goes on with them.
#[test]
fn a_position_that_read_an_element_is_one_of_the_tuple() {
    let element = |reexec| IrOp::PureBif {
        op: PureBifOp::Element,
        args: smallvec![v(0), v(1)],
        reexec,
    };
    let body = || element(Some(ReexecId(0)));
    let any_tuple = TypeFact::small(1, MAX_TUPLE_ARITY);
    let position = after(TypeFact::ANY, body());
    assert_eq!(position, Some((any_tuple, TypeFact::TUPLE)));
    assert_eq!(
        after(TypeFact::small(-3, 5), body()).map(|f| f.0),
        Some(TypeFact::small(1, 5))
    );
    // The last element of a tuple of a known size is one of its elements.
    let (mut cur, base_ty) = facts(TypeFact::ANY);
    cur.narrow(v(1), TypeFact::tuple_exact(4, None), base_ty);
    let inst = IrInst {
        dst: Some(v(2)),
        op: body(),
        baseline_pc: 0,
    };
    assert!(facts_after(&inst, &mut cur, &mut IdSet::default(), base_ty));
    assert_eq!(cur.get(v(0), base_ty), TypeFact::small(1, 4));
    // A position that is never one leaves its facts alone.
    assert_eq!(
        after(TypeFact::small(-3, 0), body()).map(|f| f.0),
        Some(TypeFact::small(-3, 0))
    );
    assert_eq!(
        after(TypeFact::ANY, element(None)),
        Some((TypeFact::ANY, TypeFact::ANY))
    );
}

/// The count of a `bsl` that did not leave the region is within the limit of its left operand.
#[test]
fn a_shift_by_more_than_the_known_integer_takes_leaves_the_region() {
    let any = IntRange::SMALL;
    let counts = |min, max| IntRange {
        min: Some(min),
        max: Some(max),
    };
    assert_eq!(
        shift_count_range(TypeFact::small_exact(1), any),
        counts(0, 58)
    );
    assert_eq!(
        shift_count_range(TypeFact::small_exact(MAX_SMALL), any),
        counts(0, 0)
    );
    assert_eq!(shift_count_range(TypeFact::small(1, 2), any), counts(0, 63));
    assert_eq!(
        shift_count_range(TypeFact::small_exact(1), counts(60, 70)),
        counts(60, 70)
    );
    let one = TypeFact::small_exact(1);
    assert_eq!(
        region_range(ArithOp::Bsl, one, one.int_range, any),
        counts(1, 1 << 58)
    );
}
