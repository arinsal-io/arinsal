//! Static evaluation and edge narrowing of [`arinsal_opt_ir::TestOp`] against type facts.
// Anchors: `lib/compiler/src/beam_ssa_type.erl` and `beam_bounds.erl`, OTP-29.1.1.

use super::{BlockFacts, TestOutcome};
use arinsal_opt_ir::{AtomInfo, IntRange, TestOp, TypeFact, ValueId, type_bits};

/// Evaluates `test(args)` against dominating `facts` and `base_ty`.
pub fn eval_test(
    test: TestOp,
    args: &[ValueId],
    facts: &BlockFacts,
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
) -> TestOutcome {
    let f0 = || facts.get(args[0], base_ty);
    match test {
        TestOp::IsSmall => {
            let f = f0();
            if f.always_small() {
                TestOutcome::AlwaysTrue
            } else if f.bits & type_bits::INTEGER == 0
                || f.int_range.meet(IntRange::SMALL).is_none()
            {
                TestOutcome::AlwaysFalse
            } else {
                TestOutcome::Unknown
            }
        }
        TestOp::IsInteger => eval_tag_only(f0(), type_bits::INTEGER),
        TestOp::IsFloat => eval_tag_only(f0(), type_bits::FLOAT),
        TestOp::IsNumber => eval_tag_only(f0(), type_bits::NUMBER),
        TestOp::IsAtom => eval_tag_only(f0(), type_bits::ATOM),
        TestOp::IsPid => eval_tag_only(f0(), type_bits::PID),
        TestOp::IsReference => eval_tag_only(f0(), type_bits::REFERENCE),
        TestOp::IsPort => eval_tag_only(f0(), type_bits::PORT),
        TestOp::IsNil => eval_tag_only(f0(), type_bits::NIL),
        TestOp::IsBitstr => eval_tag_only(f0(), type_bits::BITSTRING),
        TestOp::IsList => eval_tag_only(f0(), type_bits::LIST),
        TestOp::IsNonemptyList => eval_tag_only(f0(), type_bits::CONS),
        TestOp::IsTuple => eval_tag_only(f0(), type_bits::TUPLE),
        TestOp::IsFunction => eval_tag_only(f0(), type_bits::FUN),
        TestOp::IsMap => eval_tag_only(f0(), type_bits::MAP),
        TestOp::IsBinary => {
            let f = f0();
            if f.bits == type_bits::BITSTRING && f.bitstring_unit.is_multiple_of(8) {
                TestOutcome::AlwaysTrue
            } else if f.bits & type_bits::BITSTRING == 0 {
                TestOutcome::AlwaysFalse
            } else {
                TestOutcome::Unknown
            }
        }
        TestOp::IsBoolean => {
            let f = f0();
            if f.bits == type_bits::ATOM {
                match f.atom {
                    AtomInfo::Boolean => TestOutcome::AlwaysTrue,
                    AtomInfo::Exact(w) if AtomInfo::is_bool_word(w) => TestOutcome::AlwaysTrue,
                    AtomInfo::Exact(_) => TestOutcome::AlwaysFalse,
                    AtomInfo::Any => TestOutcome::Unknown,
                }
            } else if f.bits & type_bits::ATOM == 0 {
                TestOutcome::AlwaysFalse
            } else {
                TestOutcome::Unknown
            }
        }
        TestOp::IsTupleOfArity(arity) => {
            let f = f0();
            if f.bits & type_bits::TUPLE == 0 {
                return TestOutcome::AlwaysFalse;
            }
            let arity_ok = if f.tuple.exact {
                f.tuple.arity == arity
            } else {
                arity >= f.tuple.arity
            };
            if !arity_ok {
                TestOutcome::AlwaysFalse
            } else if f.bits == type_bits::TUPLE && f.tuple.exact && f.tuple.arity == arity {
                TestOutcome::AlwaysTrue
            } else {
                TestOutcome::Unknown
            }
        }
        TestOp::TestArity(arity) => {
            let f = f0();
            if f.bits & type_bits::TUPLE == 0 {
                return TestOutcome::AlwaysFalse;
            }
            if f.tuple.exact {
                if f.tuple.arity == arity && f.bits == type_bits::TUPLE {
                    TestOutcome::AlwaysTrue
                } else if f.tuple.arity != arity {
                    TestOutcome::AlwaysFalse
                } else {
                    TestOutcome::Unknown
                }
            } else if arity < f.tuple.arity {
                TestOutcome::AlwaysFalse
            } else {
                TestOutcome::Unknown
            }
        }
        TestOp::IsTaggedTuple { arity, tag } => {
            let f = f0();
            if f.bits & type_bits::TUPLE == 0 {
                return TestOutcome::AlwaysFalse;
            }
            let arity_impossible = (f.tuple.exact && f.tuple.arity != arity)
                || (!f.tuple.exact && arity < f.tuple.arity);
            let tag_impossible = f.tuple.tag.is_some_and(|t| t != tag);
            if arity_impossible || tag_impossible {
                TestOutcome::AlwaysFalse
            } else if f.bits == type_bits::TUPLE
                && f.tuple.exact
                && f.tuple.arity == arity
                && f.tuple.tag == Some(tag)
            {
                TestOutcome::AlwaysTrue
            } else {
                TestOutcome::Unknown
            }
        }
        TestOp::IsFunction2 => {
            let ff = facts.get(args[0], base_ty);
            let fa = facts.get(args[1], base_ty);
            if ff.bits & type_bits::FUN == 0 || fa.bits & type_bits::INTEGER == 0 {
                return TestOutcome::AlwaysFalse;
            }
            if let Some(n) = fa.singleton_small() {
                if !(0..=255).contains(&n) {
                    return TestOutcome::AlwaysFalse;
                }
                if ff.bits == type_bits::FUN
                    && let Some(a) = ff.fun_arity
                {
                    return if i64::from(a) == n {
                        TestOutcome::AlwaysTrue
                    } else {
                        TestOutcome::AlwaysFalse
                    };
                }
            }
            TestOutcome::Unknown
        }
        TestOp::IsIntInRange { min, max } => {
            let lo = (min as i64) >> 4;
            let hi = (max as i64) >> 4;
            let f = f0();
            if f.bits & type_bits::INTEGER == 0 {
                return TestOutcome::AlwaysFalse;
            }
            if f.int_range.max.is_some_and(|m| m < lo) || f.int_range.min.is_some_and(|m| m > hi) {
                return TestOutcome::AlwaysFalse;
            }
            if f.bits == type_bits::INTEGER
                && f.int_range.min.is_some_and(|m| m >= lo)
                && f.int_range.max.is_some_and(|m| m <= hi)
            {
                return TestOutcome::AlwaysTrue;
            }
            TestOutcome::Unknown
        }
        // The export's address is runtime state, no fact decides it.
        TestOp::IsSelfExport { .. } => TestOutcome::Unknown,
        TestOp::IsIntGe { min } => {
            let lo = (min as i64) >> 4;
            let f = f0();
            if f.bits & type_bits::INTEGER == 0 {
                return TestOutcome::AlwaysFalse;
            }
            if f.int_range.max.is_some_and(|m| m < lo) {
                return TestOutcome::AlwaysFalse;
            }
            if f.bits == type_bits::INTEGER && f.int_range.min.is_some_and(|m| m >= lo) {
                return TestOutcome::AlwaysTrue;
            }
            TestOutcome::Unknown
        }
        TestOp::IsEqExact => eval_eq_exact(args[0], args[1], facts, base_ty),
        TestOp::IsNeExact => invert_outcome(eval_eq_exact(args[0], args[1], facts, base_ty)),
        TestOp::IsEq => eval_eq(args[0], args[1], facts, base_ty),
        TestOp::IsNe => invert_outcome(eval_eq(args[0], args[1], facts, base_ty)),
        TestOp::IsLt => eval_lt(args[0], args[1], facts, base_ty),
        TestOp::IsGe => invert_outcome(eval_lt(args[0], args[1], facts, base_ty)),
    }
}

#[inline]
fn eval_tag_only(f: TypeFact, mask: u16) -> TestOutcome {
    if f.bits == 0 {
        TestOutcome::Unknown
    } else if f.bits & !mask == 0 {
        TestOutcome::AlwaysTrue
    } else if f.bits & mask == 0 {
        TestOutcome::AlwaysFalse
    } else {
        TestOutcome::Unknown
    }
}

#[inline]
fn invert_outcome(o: TestOutcome) -> TestOutcome {
    match o {
        TestOutcome::AlwaysTrue => TestOutcome::AlwaysFalse,
        TestOutcome::AlwaysFalse => TestOutcome::AlwaysTrue,
        TestOutcome::Unknown => TestOutcome::Unknown,
    }
}

fn eval_eq_exact(
    a: ValueId,
    b: ValueId,
    facts: &BlockFacts,
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
) -> TestOutcome {
    if a == b {
        return TestOutcome::AlwaysTrue;
    }
    let fa = facts.get(a, base_ty);
    let fb = facts.get(b, base_ty);
    if fa.meet(fb).is_none() {
        return TestOutcome::AlwaysFalse;
    }
    if let (Some(wa), Some(wb)) = (fa.singleton_immed(), fb.singleton_immed()) {
        return if wa == wb {
            TestOutcome::AlwaysTrue
        } else {
            TestOutcome::AlwaysFalse
        };
    }
    TestOutcome::Unknown
}

fn eval_eq(
    a: ValueId,
    b: ValueId,
    facts: &BlockFacts,
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
) -> TestOutcome {
    if a == b {
        return TestOutcome::AlwaysTrue;
    }
    let fa = facts.get(a, base_ty);
    let fb = facts.get(b, base_ty);
    if let (Some(wa), Some(wb)) = (fa.singleton_immed(), fb.singleton_immed()) {
        return if wa == wb {
            TestOutcome::AlwaysTrue
        } else {
            TestOutcome::AlwaysFalse
        };
    }
    // Under `==`, integers and floats can compare equal (`1 == 1.0`).
    let relax_num = |bits: u16| {
        if bits & type_bits::NUMBER != 0 {
            bits | type_bits::NUMBER
        } else {
            bits
        }
    };
    if relax_num(fa.bits) & relax_num(fb.bits) == 0 {
        return TestOutcome::AlwaysFalse;
    }
    if fa.bits == type_bits::INTEGER
        && fb.bits == type_bits::INTEGER
        && fa.int_range.meet(fb.int_range).is_none()
    {
        return TestOutcome::AlwaysFalse;
    }
    if fa.bits == type_bits::ATOM && fb.bits == type_bits::ATOM && fa.atom.meet(fb.atom).is_none() {
        return TestOutcome::AlwaysFalse;
    }
    if fa.bits == type_bits::TUPLE
        && fb.bits == type_bits::TUPLE
        && fa.tuple.meet(fb.tuple).is_none()
    {
        return TestOutcome::AlwaysFalse;
    }
    TestOutcome::Unknown
}

/// Erlang total term order rank interval `[min_rank, max_rank]` for standard types.
/// Returns `None` if `bits` is empty or includes `RECORD`.
fn term_order_rank_range(bits: u16) -> Option<(u8, u8)> {
    if bits == 0 || bits & type_bits::RECORD != 0 {
        return None;
    }
    // number < atom < ref < fun < port < pid < tuple < map < nil < cons < bitstring
    const RANKS: [(u16, u8); 11] = [
        (type_bits::NUMBER, 0),
        (type_bits::ATOM, 1),
        (type_bits::REFERENCE, 2),
        (type_bits::FUN, 3),
        (type_bits::PORT, 4),
        (type_bits::PID, 5),
        (type_bits::TUPLE, 6),
        (type_bits::MAP, 7),
        (type_bits::NIL, 8),
        (type_bits::CONS, 9),
        (type_bits::BITSTRING, 10),
    ];
    let mut lo = u8::MAX;
    let mut hi = 0u8;
    for (mask, rank) in RANKS {
        if bits & mask != 0 {
            lo = lo.min(rank);
            hi = hi.max(rank);
        }
    }
    (lo <= hi).then_some((lo, hi))
}

fn eval_lt(
    a: ValueId,
    b: ValueId,
    facts: &BlockFacts,
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
) -> TestOutcome {
    if a == b {
        return TestOutcome::AlwaysFalse;
    }
    let fa = facts.get(a, base_ty);
    let fb = facts.get(b, base_ty);
    if fa.bits == type_bits::INTEGER && fb.bits == type_bits::INTEGER {
        if let (Some(amax), Some(bmin)) = (fa.int_range.max, fb.int_range.min)
            && amax < bmin
        {
            return TestOutcome::AlwaysTrue;
        }
        if let (Some(amin), Some(bmax)) = (fa.int_range.min, fb.int_range.max)
            && amin >= bmax
        {
            return TestOutcome::AlwaysFalse;
        }
        return TestOutcome::Unknown;
    }
    if let (Some((alo, ahi)), Some((blo, bhi))) = (
        term_order_rank_range(fa.bits),
        term_order_rank_range(fb.bits),
    ) {
        if ahi < blo {
            return TestOutcome::AlwaysTrue;
        }
        if alo > bhi {
            return TestOutcome::AlwaysFalse;
        }
    }
    TestOutcome::Unknown
}

/// Computes `(then_facts, else_facts)` by narrowing `facts` on the true and false edges of
/// `test(args)`.
pub fn narrow_test(
    test: TestOp,
    args: &[ValueId],
    facts: &BlockFacts,
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
) -> (BlockFacts, BlockFacts) {
    let mut then_f = facts.clone();
    let mut else_f = facts.clone();
    match test {
        TestOp::IsSmall => {
            let v = args[0];
            let cur = facts.get(v, base_ty);
            then_f.narrow(v, TypeFact::SMALL_ANY, base_ty);
            if cur.bits & type_bits::INTEGER != 0 && cur.int_range.is_small() {
                else_f.narrow(v, cur.subtract(TypeFact::INTEGER), base_ty);
            }
        }
        TestOp::IsInteger => narrow_exact_tag(
            args[0],
            TypeFact::INTEGER,
            &mut then_f,
            &mut else_f,
            base_ty,
        ),
        TestOp::IsFloat => {
            narrow_exact_tag(args[0], TypeFact::FLOAT, &mut then_f, &mut else_f, base_ty)
        }
        TestOp::IsNumber => {
            narrow_exact_tag(args[0], TypeFact::NUMBER, &mut then_f, &mut else_f, base_ty)
        }
        TestOp::IsAtom => {
            narrow_exact_tag(args[0], TypeFact::ATOM, &mut then_f, &mut else_f, base_ty)
        }
        TestOp::IsPid => {
            narrow_exact_tag(args[0], TypeFact::PID, &mut then_f, &mut else_f, base_ty)
        }
        TestOp::IsReference => narrow_exact_tag(
            args[0],
            TypeFact::REFERENCE,
            &mut then_f,
            &mut else_f,
            base_ty,
        ),
        TestOp::IsPort => {
            narrow_exact_tag(args[0], TypeFact::PORT, &mut then_f, &mut else_f, base_ty)
        }
        TestOp::IsNil => {
            narrow_exact_tag(args[0], TypeFact::NIL, &mut then_f, &mut else_f, base_ty)
        }
        TestOp::IsBitstr => narrow_exact_tag(
            args[0],
            TypeFact::BITSTRING,
            &mut then_f,
            &mut else_f,
            base_ty,
        ),
        TestOp::IsList => {
            narrow_exact_tag(args[0], TypeFact::LIST, &mut then_f, &mut else_f, base_ty)
        }
        TestOp::IsNonemptyList => {
            narrow_exact_tag(args[0], TypeFact::CONS, &mut then_f, &mut else_f, base_ty)
        }
        TestOp::IsTuple => {
            narrow_exact_tag(args[0], TypeFact::TUPLE, &mut then_f, &mut else_f, base_ty)
        }
        TestOp::IsFunction => {
            narrow_exact_tag(args[0], TypeFact::FUN, &mut then_f, &mut else_f, base_ty)
        }
        TestOp::IsMap => {
            narrow_exact_tag(args[0], TypeFact::MAP, &mut then_f, &mut else_f, base_ty)
        }
        TestOp::IsBinary => {
            then_f.narrow(args[0], TypeFact::BINARY, base_ty);
            // Non-binary bitstring fails `is_binary`, so do not subtract `BITSTRING` on else.
        }
        TestOp::IsBoolean => {
            let v = args[0];
            then_f.narrow(v, TypeFact::BOOLEAN, base_ty);
            let cur = else_f.get(v, base_ty);
            let sub = cur.subtract(TypeFact::BOOLEAN);
            else_f.narrow(v, sub, base_ty);
        }
        TestOp::IsTupleOfArity(arity) | TestOp::TestArity(arity) => {
            let v = args[0];
            then_f.narrow(v, TypeFact::tuple_exact(arity, None), base_ty);
            let cur = else_f.get(v, base_ty);
            if cur.bits & type_bits::TUPLE != 0 && cur.tuple.exact && cur.tuple.arity == arity {
                let sub = cur.subtract(TypeFact::tuple_exact(arity, None));
                else_f.narrow(v, sub, base_ty);
            }
        }
        TestOp::IsTaggedTuple { arity, tag } => {
            let v = args[0];
            then_f.narrow(v, TypeFact::tuple_exact(arity, Some(tag)), base_ty);
        }
        TestOp::IsFunction2 => {
            let fa = facts.get(args[1], base_ty);
            let arity = fa
                .singleton_small()
                .filter(|&n| (0..=255).contains(&n))
                .map(|n| n as u16);
            then_f.narrow(args[0], TypeFact::fun(arity), base_ty);
            then_f.narrow(args[1], TypeFact::small(0, 255), base_ty);
        }
        TestOp::IsIntInRange { min, max } => {
            let v = args[0];
            let lo = (min as i64) >> 4;
            let hi = (max as i64) >> 4;
            let range_ty = TypeFact::small(lo, hi);
            then_f.narrow(v, range_ty, base_ty);
            let cur = else_f.get(v, base_ty);
            if cur.bits == type_bits::INTEGER {
                let sub = cur.subtract(range_ty);
                else_f.narrow(v, sub, base_ty);
            }
        }
        TestOp::IsSelfExport { .. } => {}
        TestOp::IsIntGe { min } => {
            let v = args[0];
            let lo = (min as i64) >> 4;
            let ge_ty = TypeFact::integer_range(IntRange {
                min: Some(lo),
                max: None,
            });
            then_f.narrow(v, ge_ty, base_ty);
            let cur = else_f.get(v, base_ty);
            if cur.bits == type_bits::INTEGER {
                let sub = cur.subtract(ge_ty);
                else_f.narrow(v, sub, base_ty);
            }
        }
        TestOp::IsEqExact => narrow_eq_exact(args[0], args[1], &mut then_f, &mut else_f, base_ty),
        TestOp::IsNeExact => narrow_eq_exact(args[0], args[1], &mut else_f, &mut then_f, base_ty),
        TestOp::IsEq => {
            let (a, b) = (args[0], args[1]);
            let fa = facts.get(a, base_ty);
            let fb = facts.get(b, base_ty);
            let relax = |f: TypeFact| {
                if f.bits & type_bits::NUMBER != 0 {
                    TypeFact {
                        bits: f.bits | type_bits::NUMBER,
                        int_range: IntRange::ANY,
                        ..f
                    }
                    .normalize()
                } else {
                    f
                }
            };
            then_f.narrow(a, relax(fb), base_ty);
            then_f.narrow(b, relax(fa), base_ty);
        }
        TestOp::IsNe => {
            let (a, b) = (args[0], args[1]);
            let fa = facts.get(a, base_ty);
            let fb = facts.get(b, base_ty);
            let relax = |f: TypeFact| {
                if f.bits & type_bits::NUMBER != 0 {
                    TypeFact {
                        bits: f.bits | type_bits::NUMBER,
                        int_range: IntRange::ANY,
                        ..f
                    }
                    .normalize()
                } else {
                    f
                }
            };
            else_f.narrow(a, relax(fb), base_ty);
            else_f.narrow(b, relax(fa), base_ty);
        }
        TestOp::IsLt => narrow_int_relop_lt(args[0], args[1], &mut then_f, &mut else_f, base_ty),
        TestOp::IsGe => narrow_int_relop_lt(args[0], args[1], &mut else_f, &mut then_f, base_ty),
    }
    (then_f, else_f)
}

fn narrow_exact_tag(
    v: ValueId,
    tag_ty: TypeFact,
    then_f: &mut BlockFacts,
    else_f: &mut BlockFacts,
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
) {
    then_f.narrow(v, tag_ty, base_ty);
    let cur = else_f.get(v, base_ty);
    let sub = cur.subtract(tag_ty);
    else_f.narrow(v, sub, base_ty);
}

fn narrow_eq_exact(
    a: ValueId,
    b: ValueId,
    eq_f: &mut BlockFacts,
    ne_f: &mut BlockFacts,
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
) {
    let fa = eq_f.get(a, base_ty);
    let fb = eq_f.get(b, base_ty);
    eq_f.narrow(a, fb, base_ty);
    eq_f.narrow(b, fa, base_ty);
    if fb.singleton_immed().is_some() {
        let sub = fa.subtract(fb);
        ne_f.narrow(a, sub, base_ty);
    }
    if fa.singleton_immed().is_some() {
        let sub = fb.subtract(fa);
        ne_f.narrow(b, sub, base_ty);
    }
}

fn narrow_int_relop_lt(
    a: ValueId,
    b: ValueId,
    lt_f: &mut BlockFacts,
    ge_f: &mut BlockFacts,
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
) {
    let fa = lt_f.get(a, base_ty);
    let fb = lt_f.get(b, base_ty);
    if fa.bits != type_bits::INTEGER || fb.bits != type_bits::INTEGER {
        return;
    }
    // `a < b` => a <= b.max - 1, b >= a.min + 1
    if let Some(hi) = fb.int_range.max.and_then(|x| x.checked_sub(1)) {
        lt_f.narrow(
            a,
            TypeFact::integer_range(IntRange {
                min: None,
                max: Some(hi),
            }),
            base_ty,
        );
    }
    if let Some(lo) = fa.int_range.min.and_then(|x| x.checked_add(1)) {
        lt_f.narrow(
            b,
            TypeFact::integer_range(IntRange {
                min: Some(lo),
                max: None,
            }),
            base_ty,
        );
    }
    // `a >= b` => a >= b.min, b <= a.max
    if let Some(lo) = fb.int_range.min {
        ge_f.narrow(
            a,
            TypeFact::integer_range(IntRange {
                min: Some(lo),
                max: None,
            }),
            base_ty,
        );
    }
    if let Some(hi) = fa.int_range.max {
        ge_f.narrow(
            b,
            TypeFact::integer_range(IntRange {
                min: None,
                max: Some(hi),
            }),
            base_ty,
        );
    }
}
