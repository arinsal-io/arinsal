//! Result-type transfer, operand-fact narrowing, constant folding, and switch folding.
// Anchors: `lib/compiler/src/beam_ssa_type.erl` and `beam_bounds.erl`, OTP-29.1.1.

use super::{BlockFacts, TestOutcome, eval_test};
use arinsal_opt_ir::{
    ArithOp, AtomInfo, BSF_SIGNED, BlockId, BsSize, ConsTail, Const, FALSE_WORD, IntRange, IrOp,
    MAX_TUPLE_ARITY, PureBifOp, SwitchKind, TRUE_WORD, TestOp, TypeFact, UnaryArithOp, ValueId,
    is_small_int, type_bits,
};
use arinsal_term::{MAX_SMALL, Term};

/// Computes the exact result [`TypeFact`] for an IR instruction given active `facts`.
pub fn eval_op_result(
    op: &IrOp,
    facts: &BlockFacts,
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
) -> TypeFact {
    match op {
        IrOp::GetHd(_) => TypeFact::ANY,
        IrOp::GetTl(src) => {
            let f = facts.get(*src, base_ty);
            if f.bits & type_bits::CONS == 0 {
                return TypeFact::ANY;
            }
            match f.cons_tail {
                ConsTail::Nil => TypeFact::NIL,
                ConsTail::NonemptyProperList => TypeFact::cons(ConsTail::ProperList),
                ConsTail::Cons => TypeFact::cons(ConsTail::Any),
                ConsTail::ProperList => TypeFact::PROPER_LIST,
                ConsTail::Any => TypeFact::ANY,
            }
        }
        IrOp::MakeCons { tail, .. } => {
            let tf = facts.get(*tail, base_ty);
            let shape = if tf.bits == type_bits::NIL {
                ConsTail::Nil
            } else if tf.bits == type_bits::CONS {
                if tf.cons_tail.is_proper() {
                    ConsTail::NonemptyProperList
                } else {
                    ConsTail::Cons
                }
            } else if tf.bits == type_bits::LIST && tf.cons_tail.is_proper() {
                ConsTail::ProperList
            } else {
                ConsTail::Any
            };
            TypeFact::cons(shape)
        }
        IrOp::GetTupleElement { tuple, index } => {
            if *index == 0 {
                let tf = facts.get(*tuple, base_ty);
                if tf.bits & type_bits::TUPLE != 0
                    && let Some(tag) = tf.tuple.tag
                {
                    return TypeFact::atom_exact(tag);
                }
            }
            TypeFact::ANY
        }
        IrOp::MakeTuple(elems) => {
            let tag = elems.first().and_then(|&v| {
                let f = facts.get(v, base_ty);
                if f.bits == type_bits::ATOM {
                    match f.atom {
                        AtomInfo::Exact(w) => Some(w),
                        _ => None,
                    }
                } else {
                    None
                }
            });
            TypeFact::tuple_exact(elems.len() as u32, tag)
        }
        IrOp::Arith { op, lhs, rhs, .. } => eval_arith_type(*op, *lhs, *rhs, facts, base_ty),
        IrOp::MulAdd {
            lhs, rhs, addend, ..
        } => {
            let mul_ty = eval_arith_type(ArithOp::Mul, *lhs, *rhs, facts, base_ty);
            let add_ty = facts.get(*addend, base_ty);
            eval_add_facts(mul_ty, add_ty)
        }
        IrOp::UnaryArith { op, src, .. } => {
            let f = facts.get(*src, base_ty);
            match op {
                UnaryArithOp::Neg => {
                    if f.bits == type_bits::INTEGER {
                        TypeFact::integer_range(f.int_range.bounds_neg())
                    } else if f.bits == type_bits::FLOAT {
                        TypeFact::FLOAT
                    } else {
                        TypeFact::NUMBER
                    }
                }
                UnaryArithOp::Bnot => {
                    if f.bits & type_bits::INTEGER != 0 {
                        TypeFact::integer_range(f.int_range.bnot())
                    } else {
                        TypeFact::INTEGER
                    }
                }
            }
        }
        IrOp::PureBif { op, args, .. } => eval_pure_bif_type(*op, args, facts, base_ty),
        IrOp::GuardBif { bif_fn, args, .. } => {
            super::bif_types::guard_bif_type(*bif_fn, args, facts, base_ty)
        }
        IrOp::BsStartMatch { src, .. } => {
            let sf = facts.get(*src, base_ty);
            let unit = if sf.bits & type_bits::BITSTRING != 0 {
                sf.bitstring_unit
            } else {
                1
            };
            TypeFact::bitstring(unit)
        }
        IrOp::BsGetInteger { size, flags, .. } => {
            let const_bits = match *size {
                BsSize::ConstBits(b) => Some(b),
                BsSize::Dynamic { size: sz, unit } => facts
                    .get(sz, base_ty)
                    .singleton_small()
                    .filter(|&n| n >= 0)
                    .and_then(|n| (n as u64).checked_mul(u64::from(unit))),
            };
            let signed = (*flags & BSF_SIGNED) != 0;
            match (const_bits, signed) {
                (Some(0), _) => TypeFact::small_exact(0),
                (Some(bits), false) if bits <= 59 => TypeFact::small(0, (1i64 << bits) - 1),
                (Some(_), false) | (None, false) => TypeFact::integer_range(IntRange {
                    min: Some(0),
                    max: None,
                }),
                (Some(bits), true) if bits <= 60 => {
                    let half = 1i64 << (bits - 1);
                    TypeFact::small(-half, half - 1)
                }
                (Some(_), true) | (None, true) => TypeFact::INTEGER,
            }
        }
        IrOp::BsGetBinary { size, unit, .. } => {
            let eff_unit = match *size {
                BsSize::ConstBits(b) if b.is_multiple_of(8) => 8,
                _ => *unit,
            };
            TypeFact::bitstring(eff_unit)
        }
        IrOp::BsGetBinaryAll { unit, .. } => TypeFact::bitstring(*unit),
        IrOp::BsGetTail { ctx, .. } => TypeFact::bitstring(facts.bs_ctx(*ctx).remaining_unit),
        IrOp::BsGetFloat { .. } => TypeFact::FLOAT,
        IrOp::BsGetPosition { .. } => TypeFact::small(0, MAX_SMALL),
        IrOp::BsGetUtf8 { .. } | IrOp::BsGetUtf16 { .. } => TypeFact::small(0, 0x10_FFFF),
        IrOp::BsCreateBin { .. } => TypeFact::BITSTRING,
        IrOp::BsInitWritable { .. } => TypeFact::BINARY,
        _ => TypeFact::ANY,
    }
}

fn eval_add_facts(fl: TypeFact, fr: TypeFact) -> TypeFact {
    if fl.bits == type_bits::INTEGER && fr.bits == type_bits::INTEGER {
        TypeFact::integer_range(fl.int_range.bounds_add(fr.int_range))
    } else if fl.bits == type_bits::FLOAT || fr.bits == type_bits::FLOAT {
        TypeFact::FLOAT
    } else {
        TypeFact::NUMBER
    }
}

pub(super) fn eval_arith_type(
    op: ArithOp,
    lhs: ValueId,
    rhs: ValueId,
    facts: &BlockFacts,
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
) -> TypeFact {
    let fl = facts.get(lhs, base_ty);
    let fr = facts.get(rhs, base_ty);
    let rl = if fl.bits & type_bits::INTEGER != 0 {
        fl.int_range
    } else {
        IntRange::ANY
    };
    let rr = if fr.bits & type_bits::INTEGER != 0 {
        fr.int_range
    } else {
        IntRange::ANY
    };
    match op {
        ArithOp::Add => eval_add_facts(fl, fr),
        ArithOp::Sub => {
            if fl.bits == type_bits::INTEGER && fr.bits == type_bits::INTEGER {
                TypeFact::integer_range(rl.bounds_sub(rr))
            } else if fl.bits == type_bits::FLOAT || fr.bits == type_bits::FLOAT {
                TypeFact::FLOAT
            } else {
                TypeFact::NUMBER
            }
        }
        ArithOp::Mul => {
            if fl.bits == type_bits::INTEGER && fr.bits == type_bits::INTEGER {
                TypeFact::integer_range(rl.bounds_mul(rr))
            } else if fl.bits == type_bits::FLOAT || fr.bits == type_bits::FLOAT {
                TypeFact::FLOAT
            } else {
                TypeFact::NUMBER
            }
        }
        ArithOp::Div => TypeFact::FLOAT,
        ArithOp::IntDiv => TypeFact::integer_range(rl.int_div(rr)),
        ArithOp::Rem => TypeFact::integer_range(rl.bounds_rem(rr)),
        ArithOp::Band => TypeFact::integer_range(rl.band(rr)),
        ArithOp::Bor => TypeFact::integer_range(rl.bor(rr)),
        ArithOp::Bxor => TypeFact::integer_range(rl.bxor(rr)),
        ArithOp::Bsr => TypeFact::integer_range(rl.bsr(rr)),
        ArithOp::Bsl => TypeFact::integer_range(rl.bsl(rr)),
    }
}

pub(super) fn eval_pure_bif_type(
    op: PureBifOp,
    args: &[ValueId],
    facts: &BlockFacts,
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
) -> TypeFact {
    match op {
        PureBifOp::Min => {
            let fa = facts.get(args[0], base_ty);
            let fb = facts.get(args[1], base_ty);
            if fa.bits == type_bits::INTEGER && fb.bits == type_bits::INTEGER {
                TypeFact::integer_range(fa.int_range.min_of(fb.int_range))
            } else {
                fa.join(fb)
            }
        }
        PureBifOp::Max => {
            let fa = facts.get(args[0], base_ty);
            let fb = facts.get(args[1], base_ty);
            if fa.bits == type_bits::INTEGER && fb.bits == type_bits::INTEGER {
                TypeFact::integer_range(fa.int_range.max_of(fb.int_range))
            } else {
                fa.join(fb)
            }
        }
        PureBifOp::Hd => TypeFact::ANY,
        PureBifOp::Tl => eval_op_result(&IrOp::GetTl(args[0]), facts, base_ty),
        PureBifOp::Element => {
            if facts.get(args[0], base_ty).singleton_small() == Some(1) {
                let tf = facts.get(args[1], base_ty);
                if tf.bits & type_bits::TUPLE != 0
                    && let Some(tag) = tf.tuple.tag
                {
                    return TypeFact::atom_exact(tag);
                }
            }
            TypeFact::ANY
        }
        PureBifOp::TupleSize => {
            let tf = facts.get(args[0], base_ty);
            if tf.bits & type_bits::TUPLE != 0 && tf.tuple.exact {
                TypeFact::small_exact(i64::from(tf.tuple.arity))
            } else {
                TypeFact::small(0, MAX_TUPLE_ARITY)
            }
        }
        PureBifOp::ByteSize | PureBifOp::BitSize => TypeFact::integer_range(IntRange {
            min: Some(0),
            max: None,
        }),
        PureBifOp::IsEqExact | PureBifOp::IsNeExact | PureBifOp::IsGe | PureBifOp::IsLt => {
            TypeFact::BOOLEAN
        }
        PureBifOp::Node0 | PureBifOp::Node1 => TypeFact::ATOM,
        PureBifOp::SelfPid => TypeFact::PID,
    }
}

/// Applies operand facts proven when `op` succeeds without failing/raising.
pub fn apply_op_operand_facts(
    op: &IrOp,
    facts: &mut BlockFacts,
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
) {
    match op {
        IrOp::GetHd(v) | IrOp::GetTl(v) => {
            facts.narrow(*v, TypeFact::CONS, base_ty);
        }
        IrOp::GetTupleElement { tuple, index } => {
            facts.narrow(
                *tuple,
                TypeFact::tuple_min(index.saturating_add(1)),
                base_ty,
            );
        }
        IrOp::Arith { op, lhs, rhs, .. } => match op {
            ArithOp::Add | ArithOp::Sub | ArithOp::Mul | ArithOp::Div => {
                facts.narrow(*lhs, TypeFact::NUMBER, base_ty);
                facts.narrow(*rhs, TypeFact::NUMBER, base_ty);
            }
            ArithOp::IntDiv | ArithOp::Rem => {
                facts.narrow(*lhs, TypeFact::INTEGER, base_ty);
                facts.narrow(*rhs, TypeFact::INTEGER, base_ty);
                let rf = facts.get(*rhs, base_ty);
                let sub = rf.subtract(TypeFact::small_exact(0));
                facts.narrow(*rhs, sub, base_ty);
            }
            ArithOp::Band | ArithOp::Bor | ArithOp::Bxor | ArithOp::Bsl | ArithOp::Bsr => {
                facts.narrow(*lhs, TypeFact::INTEGER, base_ty);
                facts.narrow(*rhs, TypeFact::INTEGER, base_ty);
            }
        },
        IrOp::MulAdd {
            lhs, rhs, addend, ..
        } => {
            facts.narrow(*lhs, TypeFact::NUMBER, base_ty);
            facts.narrow(*rhs, TypeFact::NUMBER, base_ty);
            facts.narrow(*addend, TypeFact::NUMBER, base_ty);
        }
        IrOp::UnaryArith { op, src, .. } => match op {
            UnaryArithOp::Neg => {
                facts.narrow(*src, TypeFact::NUMBER, base_ty);
            }
            UnaryArithOp::Bnot => {
                facts.narrow(*src, TypeFact::INTEGER, base_ty);
            }
        },
        IrOp::PureBif { op, args, .. } => match op {
            PureBifOp::Hd | PureBifOp::Tl => {
                facts.narrow(args[0], TypeFact::CONS, base_ty);
            }
            PureBifOp::Element => {
                facts.narrow(
                    args[0],
                    TypeFact::integer_range(IntRange {
                        min: Some(1),
                        max: None,
                    }),
                    base_ty,
                );
                facts.narrow(args[1], TypeFact::tuple_min(1), base_ty);
            }
            PureBifOp::TupleSize => {
                facts.narrow(args[0], TypeFact::TUPLE, base_ty);
            }
            PureBifOp::ByteSize | PureBifOp::BitSize => {
                facts.narrow(args[0], TypeFact::BITSTRING, base_ty);
            }
            PureBifOp::Node1 => {
                facts.narrow(args[0], TypeFact::IDENTIFIER, base_ty);
            }
            _ => {}
        },
        IrOp::BsStartMatch { src, .. } => {
            facts.narrow(*src, TypeFact::BITSTRING, base_ty);
        }
        IrOp::BsEnsureAtLeast {
            ctx, bits, unit, ..
        } => {
            let next = facts.bs_ctx(*ctx).ensure_at_least(*bits, *unit);
            facts.set_bs_ctx(*ctx, next);
        }
        IrOp::BsEnsureExactly { ctx, bits, .. } => {
            let next = facts.bs_ctx(*ctx).ensure_exactly(*bits);
            facts.set_bs_ctx(*ctx, next);
        }
        IrOp::BsGetInteger { ctx, size, .. }
        | IrOp::BsGetBinary { ctx, size, .. }
        | IrOp::BsGetFloat { ctx, size, .. }
        | IrOp::BsSkip { ctx, size, .. } => {
            let next = match *size {
                BsSize::ConstBits(bits) => facts.bs_ctx(*ctx).advance_const(bits),
                BsSize::Dynamic { size: sz, unit } => {
                    facts.narrow(
                        sz,
                        TypeFact::integer_range(IntRange {
                            min: Some(0),
                            max: None,
                        }),
                        base_ty,
                    );
                    let sf = facts.get(sz, base_ty);
                    let min_bits = sf
                        .int_range
                        .min
                        .filter(|&v| v >= 0)
                        .and_then(|v| (v as u64).checked_mul(u64::from(unit)))
                        .unwrap_or(0);
                    let max_bits = sf
                        .int_range
                        .max
                        .filter(|&v| v >= 0)
                        .and_then(|v| (v as u64).checked_mul(u64::from(unit)));
                    facts.bs_ctx(*ctx).advance_dynamic(min_bits, max_bits, unit)
                }
            };
            facts.set_bs_ctx(*ctx, next);
        }
        IrOp::BsGetBinaryAll { ctx, .. } => {
            let next = facts.bs_ctx(*ctx).consumed_all();
            facts.set_bs_ctx(*ctx, next);
        }
        IrOp::BsMatchEq { ctx, bits, .. } | IrOp::BsMatchString { ctx, bits, .. } => {
            let next = facts.bs_ctx(*ctx).advance_const(*bits);
            facts.set_bs_ctx(*ctx, next);
        }
        IrOp::BsSetPosition { ctx, pos, .. } => {
            let pf = facts.get(*pos, base_ty);
            let pmin = pf.int_range.min.filter(|&v| v >= 0).map(|v| v as u64);
            let pmax = pf.int_range.max.filter(|&v| v >= 0).map(|v| v as u64);
            let next = facts.bs_ctx(*ctx).set_position(pmin, pmax);
            facts.set_bs_ctx(*ctx, next);
        }
        IrOp::BsGetUtf8 { ctx, .. } | IrOp::BsSkipUtf8 { ctx, .. } => {
            let next = facts.bs_ctx(*ctx).advance_dynamic(8, Some(32), 8);
            facts.set_bs_ctx(*ctx, next);
        }
        IrOp::BsGetUtf16 { ctx, .. } | IrOp::BsSkipUtf16 { ctx, .. } => {
            let next = facts.bs_ctx(*ctx).advance_dynamic(16, Some(32), 16);
            facts.set_bs_ctx(*ctx, next);
        }
        IrOp::BsValidateUnicodeRetract { val, .. } => {
            facts.narrow(*val, TypeFact::small(0, 0x10_FFFF), base_ty);
        }
        _ => {}
    }
}

/// Folds binary integer/bitwise arithmetic when both operands are known small-int singletons
/// and the exact Erlang result fits in a tagged small integer.
pub fn try_fold_arith(
    op: ArithOp,
    lhs: ValueId,
    rhs: ValueId,
    facts: &BlockFacts,
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
) -> Option<Const> {
    let a = facts.get(lhs, base_ty).singleton_small()?;
    let b = facts.get(rhs, base_ty).singleton_small()?;
    let res: i128 = match op {
        ArithOp::Add => i128::from(a) + i128::from(b),
        ArithOp::Sub => i128::from(a) - i128::from(b),
        ArithOp::Mul => i128::from(a) * i128::from(b),
        ArithOp::Div => return None, // Always produces a boxed float.
        ArithOp::IntDiv => {
            if b == 0 {
                return None;
            }
            i128::from(a) / i128::from(b)
        }
        ArithOp::Rem => {
            if b == 0 {
                return None;
            }
            i128::from(a) % i128::from(b)
        }
        ArithOp::Band => i128::from(a & b),
        ArithOp::Bor => i128::from(a | b),
        ArithOp::Bxor => i128::from(a ^ b),
        ArithOp::Bsl => fold_shift_left(a, b)?,
        ArithOp::Bsr => fold_shift_right(a, b)?,
    };
    let small = i64::try_from(res).ok()?;
    is_small_int(small).then(|| Const::Immed(Term::make_small(small).tagged_word()))
}

fn fold_shift_left(a: i64, shift: i64) -> Option<i128> {
    if shift < 0 {
        return fold_shift_right(a, shift.checked_neg()?);
    }
    if a == 0 {
        return Some(0);
    }
    if shift >= 64 {
        return None;
    }
    Some(i128::from(a) << (shift as u32))
}

fn fold_shift_right(a: i64, shift: i64) -> Option<i128> {
    if shift < 0 {
        return fold_shift_left(a, shift.checked_neg()?);
    }
    if shift >= 64 {
        Some(if a < 0 { -1 } else { 0 })
    } else {
        Some(i128::from(a >> (shift as u32)))
    }
}

/// Folds `lhs * rhs + addend` when all three operands are known small-int singletons and the
/// result fits in a small integer.
pub fn try_fold_mul_add(
    lhs: ValueId,
    rhs: ValueId,
    addend: ValueId,
    facts: &BlockFacts,
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
) -> Option<Const> {
    let a = facts.get(lhs, base_ty).singleton_small()?;
    let b = facts.get(rhs, base_ty).singleton_small()?;
    let c = facts.get(addend, base_ty).singleton_small()?;
    let res = i128::from(a)
        .checked_mul(i128::from(b))?
        .checked_add(i128::from(c))?;
    let small = i64::try_from(res).ok()?;
    is_small_int(small).then(|| Const::Immed(Term::make_small(small).tagged_word()))
}

/// Folds unary `-x` or `bnot x` when `src` is a known small-int singleton.
pub fn try_fold_unary_arith(
    op: UnaryArithOp,
    src: ValueId,
    facts: &BlockFacts,
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
) -> Option<Const> {
    let a = facts.get(src, base_ty).singleton_small()?;
    let res: i128 = match op {
        UnaryArithOp::Neg => -i128::from(a),
        UnaryArithOp::Bnot => !i128::from(a),
    };
    let small = i64::try_from(res).ok()?;
    is_small_int(small).then(|| Const::Immed(Term::make_small(small).tagged_word()))
}

/// Folds pure guard/value BIFs whose result is statically known.
pub fn try_fold_pure_bif(
    op: PureBifOp,
    args: &[ValueId],
    facts: &BlockFacts,
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
) -> Option<Const> {
    match op {
        PureBifOp::IsEqExact => {
            outcome_to_bool_const(eval_test(TestOp::IsEqExact, args, facts, base_ty))
        }
        PureBifOp::IsNeExact => {
            outcome_to_bool_const(eval_test(TestOp::IsNeExact, args, facts, base_ty))
        }
        PureBifOp::IsGe => outcome_to_bool_const(eval_test(TestOp::IsGe, args, facts, base_ty)),
        PureBifOp::IsLt => outcome_to_bool_const(eval_test(TestOp::IsLt, args, facts, base_ty)),
        PureBifOp::Min => {
            let a = facts.get(args[0], base_ty).singleton_small()?;
            let b = facts.get(args[1], base_ty).singleton_small()?;
            Some(Const::Immed(Term::make_small(a.min(b)).tagged_word()))
        }
        PureBifOp::Max => {
            let a = facts.get(args[0], base_ty).singleton_small()?;
            let b = facts.get(args[1], base_ty).singleton_small()?;
            Some(Const::Immed(Term::make_small(a.max(b)).tagged_word()))
        }
        PureBifOp::TupleSize => {
            let tf = facts.get(args[0], base_ty);
            if tf.bits == type_bits::TUPLE && tf.tuple.exact {
                Some(Const::Immed(
                    Term::make_small(i64::from(tf.tuple.arity)).tagged_word(),
                ))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn outcome_to_bool_const(o: TestOutcome) -> Option<Const> {
    match o {
        TestOutcome::AlwaysTrue => Some(Const::Immed(TRUE_WORD)),
        TestOutcome::AlwaysFalse => Some(Const::Immed(FALSE_WORD)),
        TestOutcome::Unknown => None,
    }
}

/// Converts a `Switch` arm constant into the exact [`TypeFact`] matched by that arm.
pub fn switch_case_fact(kind: SwitchKind, c: Const) -> TypeFact {
    match kind {
        SwitchKind::Val => TypeFact::from_const(c),
        SwitchKind::TupleArity => match c {
            Const::Immed(w) | Const::Word(w) => TypeFact::tuple_exact((w >> 6) as u32, None),
            _ => TypeFact::TUPLE,
        },
        SwitchKind::JumpOnVal { .. } => match c {
            Const::Word(w) => TypeFact::small_exact(w as i64),
            Const::Immed(w) if w & 0xf == 0xf => TypeFact::small_exact((w as i64) >> 4),
            _ => TypeFact::INTEGER,
        },
    }
}

/// Attempts to fold a [`Terminator::Switch`] when `src`'s dominating fact uniquely decides the
/// target arm or rules out all arms (falling through to `default`).
pub fn try_fold_switch<T: Copy>(
    src: ValueId,
    kind: SwitchKind,
    cases: &[(Const, T)],
    facts: &BlockFacts,
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
) -> Option<Result<T, ()>> {
    let f = facts.get(src, base_ty);
    match kind {
        SwitchKind::Val => {
            if let Some(w) = f.singleton_immed() {
                let mut saw_non_immed = false;
                for &(c, target) in cases {
                    match c {
                        Const::Immed(cw) if cw == w => return Some(Ok(target)),
                        Const::Immed(_) => {}
                        _ => saw_non_immed = true,
                    }
                }
                if !saw_non_immed {
                    return Some(Err(()));
                }
                return None;
            }
            // If `src` is disjoint from every case constant, it must take `default`.
            let all_impossible = cases.iter().all(|&(c, _)| {
                let cf = TypeFact::from_const(c);
                !cf.is_any() && f.meet(cf).is_none()
            });
            all_impossible.then_some(Err(()))
        }
        SwitchKind::TupleArity => {
            if f.bits & type_bits::TUPLE == 0 {
                return Some(Err(()));
            }
            if f.bits == type_bits::TUPLE && f.tuple.exact {
                for &(c, target) in cases {
                    let arity = match c {
                        Const::Immed(w) | Const::Word(w) => (w >> 6) as u32,
                        _ => continue,
                    };
                    if arity == f.tuple.arity {
                        return Some(Ok(target));
                    }
                }
                return Some(Err(()));
            }
            None
        }
        SwitchKind::JumpOnVal { .. } => {
            if f.bits & type_bits::INTEGER == 0 {
                return Some(Err(()));
            }
            if let Some(n) = f.singleton_small() {
                for &(c, target) in cases {
                    let case_n = match c {
                        Const::Word(w) => w as i64,
                        Const::Immed(w) if w & 0xf == 0xf => (w as i64) >> 4,
                        _ => continue,
                    };
                    if case_n == n {
                        return Some(Ok(target));
                    }
                }
                return Some(Err(()));
            }
            // Disjoint integer range -> default.
            let all_impossible = cases.iter().all(|&(c, _)| {
                let cf = switch_case_fact(kind, c);
                f.meet(cf).is_none()
            });
            all_impossible.then_some(Err(()))
        }
    }
}

/// Narrows `facts` for the default edge of a `Switch` by subtracting every singleton case.
pub fn narrow_switch_default<T>(
    src: ValueId,
    kind: SwitchKind,
    cases: &[(Const, T)],
    facts: &BlockFacts,
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
) -> BlockFacts {
    let mut out = facts.clone();
    for &(c, _) in cases {
        let cf = switch_case_fact(kind, c);
        if cf.singleton_immed().is_some()
            || (kind == SwitchKind::TupleArity && cf.bits == type_bits::TUPLE && cf.tuple.exact)
        {
            let cur = out.get(src, base_ty);
            let sub = cur.subtract(cf);
            out.narrow(src, sub, base_ty);
        }
    }
    out
}

/// A Type-chunk operand hint attached to `(block, inst_idx)` for `value` during SSA building.
#[derive(Clone, Copy, Debug)]
pub(crate) struct OperandHint {
    pub block: BlockId,
    pub inst_idx: usize,
    pub value: ValueId,
    pub fact: TypeFact,
}
