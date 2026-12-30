//! Facts against values of every type: no test, switch or set operation of the lattice loses a
//! value that is there. The rules for types have no other source than the terms themselves, since
//! the module's `Type` chunk is not one (`arinsal_tier2::facts`).

use arinsal_opt_ir::{
    ConsTail, Const, IntRange, SwitchKind, TestOp, TypeFact, ValueId, type_bits as t,
};
use arinsal_term::{MAX_SMALL, MIN_SMALL, Term, atoms};
use arinsal_tier2::facts::{
    BlockFacts, TestOutcome, eval_test, narrow_switch_default, narrow_test, try_fold_switch,
};
// `bif_table` is defined by the VM.
use arinsal_vm as _;

const OK: u64 = Term::atom(atoms::OK).tagged_word();
const ERROR: u64 = Term::atom(atoms::ERROR).tagged_word();
const TRUE: u64 = Term::atom(atoms::TRUE).tagged_word();

#[derive(Clone, Copy)]
enum Number {
    Int(i64),
    Float(f64),
}

/// A term, as far as a test can see it.
#[derive(Clone, Copy)]
struct Value {
    name: &'static str,
    /// What is known of it when everything is.
    fact: TypeFact,
    number: Option<Number>,
    /// Terms of one type with the same number here are equal for `==`.
    equal: u8,
}

fn int(name: &'static str, n: i64) -> Value {
    Value {
        name,
        fact: TypeFact::integer_range(IntRange::exact(n)),
        number: Some(Number::Int(n)),
        equal: 0,
    }
}

fn float(name: &'static str, x: f64) -> Value {
    Value {
        name,
        fact: TypeFact::FLOAT,
        number: Some(Number::Float(x)),
        equal: 0,
    }
}

fn other(name: &'static str, fact: TypeFact, equal: u8) -> Value {
    Value {
        name,
        fact,
        number: None,
        equal,
    }
}

fn values() -> Vec<Value> {
    vec![
        int("-1", -1),
        int("0", 0),
        int("1", 1),
        int("5", 5),
        int("the largest small", MAX_SMALL),
        int("one more", MAX_SMALL + 1),
        int("one less than the least small", MIN_SMALL - 1),
        float("-1.0", -1.0),
        float("1.0", 1.0),
        float("2.5", 2.5),
        float("1.0e30", 1.0e30),
        other("ok", TypeFact::atom_exact(OK), 1),
        other("error", TypeFact::atom_exact(ERROR), 2),
        other("true", TypeFact::atom_exact(TRUE), 3),
        other("[]", TypeFact::NIL, 0),
        other("[1]", TypeFact::cons(ConsTail::Nil), 1),
        other("[1.0]", TypeFact::cons(ConsTail::Nil), 1),
        other("[1, 2]", TypeFact::cons(ConsTail::NonemptyProperList), 2),
        other("[1 | 2]", TypeFact::cons(ConsTail::Any), 3),
        other("{}", TypeFact::tuple_exact(0, None), 1),
        other("{1}", TypeFact::tuple_exact(1, None), 2),
        other("{1.0}", TypeFact::tuple_exact(1, None), 2),
        other("{ok}", TypeFact::tuple_exact(1, Some(OK)), 3),
        other("{ok, 1}", TypeFact::tuple_exact(2, Some(OK)), 4),
        other("{error, 1}", TypeFact::tuple_exact(2, Some(ERROR)), 5),
        other("#{}", TypeFact::MAP, 1),
        other("<<1>>", TypeFact::bitstring(8), 1),
        other("<<1:3>>", TypeFact::bitstring(1), 2),
        other("fun/1", TypeFact::fun(Some(1)), 1),
        other("fun/2", TypeFact::fun(Some(2)), 2),
        other("a pid", TypeFact::PID, 1),
        other("a port", TypeFact::PORT, 1),
        other("a reference", TypeFact::REFERENCE, 1),
    ]
}

/// Facts of one value and of either of two, whole types and everything.
fn facts(values: &[Value]) -> Vec<TypeFact> {
    let mut facts = vec![
        TypeFact::ANY,
        TypeFact::NUMBER,
        TypeFact::LIST,
        TypeFact::BOOLEAN,
        TypeFact::SMALL_ANY,
        TypeFact::tuple_min(1),
    ];
    for (i, v) in values.iter().enumerate() {
        facts.push(v.fact);
        facts.push(TypeFact::from_bits(v.fact.bits));
        // Steps that have no common factor with each other pair all types within the list.
        for step in [1, 2, 7, 12, 19] {
            facts.push(v.fact.join(values[(i + step) % values.len()].fact));
        }
    }
    facts.sort_by_key(|f| format!("{f:?}"));
    facts.dedup();
    facts
}

fn has(fact: TypeFact, v: &Value) -> bool {
    v.fact.is_subtype_of(fact)
}

/// The place of the type in the order of terms.
fn rank(v: &Value) -> usize {
    const ORDER: [u16; 11] = [
        t::NUMBER,
        t::ATOM,
        t::REFERENCE,
        t::FUN,
        t::PORT,
        t::PID,
        t::TUPLE,
        t::MAP,
        t::NIL,
        t::CONS,
        t::BITSTRING,
    ];
    let place = ORDER.iter().position(|&bits| v.fact.bits & bits != 0);
    place.expect("every type has a place")
}

/// Whether `x < y`; `None` for two terms of one type whose order the model does not know.
fn less(x: &Value, y: &Value) -> Option<bool> {
    match (x.number, y.number) {
        (Some(Number::Int(a)), Some(Number::Int(b))) => Some(a < b),
        // No two of the numbers are so near to each other that the conversion changes the result.
        (Some(a), Some(b)) => Some(approx(a) < approx(b)),
        _ if rank(x) != rank(y) => Some(rank(x) < rank(y)),
        _ => (x.equal == y.equal).then_some(false),
    }
}

fn approx(n: Number) -> f64 {
    match n {
        Number::Int(n) => n as f64,
        Number::Float(x) => x,
    }
}

fn equal(x: &Value, y: &Value) -> bool {
    match (x.number, y.number) {
        (Some(Number::Int(a)), Some(Number::Int(b))) => a == b,
        (Some(a), Some(b)) => approx(a) == approx(b),
        _ => rank(x) == rank(y) && x.equal == y.equal,
    }
}

/// What a test of one term gives.
fn unary(test: TestOp, v: &Value) -> bool {
    let f = v.fact;
    let is = |bits: u16| f.bits & bits != 0;
    let small = |n: i64| (MIN_SMALL..=MAX_SMALL).contains(&n);
    let n = match v.number {
        Some(Number::Int(n)) => Some(n),
        _ => None,
    };
    let of = |word: u64| (word as i64) >> 4;
    match test {
        TestOp::IsSmall => n.is_some_and(small),
        TestOp::IsInteger => is(t::INTEGER),
        TestOp::IsFloat => is(t::FLOAT),
        TestOp::IsNumber => is(t::NUMBER),
        TestOp::IsAtom => is(t::ATOM),
        TestOp::IsPid => is(t::PID),
        TestOp::IsReference => is(t::REFERENCE),
        TestOp::IsPort => is(t::PORT),
        TestOp::IsNil => is(t::NIL),
        TestOp::IsBinary => v.name == "<<1>>",
        TestOp::IsBitstr => is(t::BITSTRING),
        TestOp::IsList => is(t::LIST),
        TestOp::IsNonemptyList => is(t::CONS),
        TestOp::IsTuple => is(t::TUPLE),
        TestOp::IsBoolean => v.name == "true",
        TestOp::IsFunction => is(t::FUN),
        TestOp::IsMap => is(t::MAP),
        TestOp::IsTupleOfArity(a) | TestOp::TestArity(a) => is(t::TUPLE) && f.tuple.arity == a,
        TestOp::IsTaggedTuple { arity, tag } => {
            is(t::TUPLE) && f.tuple.arity == arity && f.tuple.tag == Some(tag)
        }
        TestOp::IsIntInRange { min, max } => n.is_some_and(|n| of(min) <= n && n <= of(max)),
        TestOp::IsIntGe { min } => n.is_some_and(|n| of(min) <= n),
        _ => unreachable!("not a test of one term"),
    }
}

const A: ValueId = ValueId(0);
const B: ValueId = ValueId(1);

fn refuted_by(result: bool) -> TestOutcome {
    if result {
        TestOutcome::AlwaysFalse
    } else {
        TestOutcome::AlwaysTrue
    }
}

#[test]
fn a_test_of_one_term_keeps_every_value() {
    let small = |n: i64| Term::make_small(n).tagged_word();
    let tests = [
        TestOp::IsSmall,
        TestOp::IsInteger,
        TestOp::IsFloat,
        TestOp::IsNumber,
        TestOp::IsAtom,
        TestOp::IsPid,
        TestOp::IsReference,
        TestOp::IsPort,
        TestOp::IsNil,
        TestOp::IsBinary,
        TestOp::IsBitstr,
        TestOp::IsList,
        TestOp::IsNonemptyList,
        TestOp::IsTuple,
        TestOp::IsBoolean,
        TestOp::IsFunction,
        TestOp::IsMap,
        TestOp::IsTupleOfArity(1),
        TestOp::TestArity(1),
        TestOp::IsTaggedTuple { arity: 1, tag: OK },
        TestOp::IsTaggedTuple { arity: 2, tag: OK },
        TestOp::IsIntGe { min: small(0) },
        TestOp::IsIntInRange {
            min: small(0),
            max: small(1),
        },
    ];
    let values = values();
    let before = BlockFacts::default();
    for fact in facts(&values) {
        for test in tests {
            let outcome = eval_test(test, &[A], &before, |_| fact);
            let (yes, no) = narrow_test(test, &[A], &before, |_| fact);
            for v in values.iter().filter(|v| has(fact, v)) {
                // The loader has tested for a tuple before it tests the arity.
                if matches!(test, TestOp::TestArity(_)) && v.fact.bits != t::TUPLE {
                    continue;
                }
                let result = unary(test, v);
                let context = format!("{test:?} of {}, known as {fact:?}", v.name);
                assert_ne!(outcome, refuted_by(result), "{context}");
                let way = if result { &yes } else { &no };
                let left = way.get(A, |_| fact);
                assert!(has(left, v), "{context}: {result} leaves {left:?}");
            }
        }
    }
}

#[test]
fn a_comparison_keeps_every_pair_of_values() {
    let values = values();
    let facts = facts(&values);
    let members: Vec<Vec<&Value>> = facts
        .iter()
        .map(|&f| values.iter().filter(|v| has(f, v)).collect())
        .collect();
    let before = BlockFacts::default();
    for (&l, lefts) in facts.iter().zip(&members) {
        for (&r, rights) in facts.iter().zip(&members) {
            let ty = |v: ValueId| if v == A { l } else { r };
            for test in [
                TestOp::IsLt,
                TestOp::IsGe,
                TestOp::IsEq,
                TestOp::IsNe,
                TestOp::IsEqExact,
                TestOp::IsNeExact,
            ] {
                let outcome = eval_test(test, &[A, B], &before, ty);
                let (yes, no) = narrow_test(test, &[A, B], &before, ty);
                let ways = [&no, &yes].map(|f| (f.get(A, ty), f.get(B, ty)));
                for x in lefts {
                    for y in rights {
                        let result = match test {
                            TestOp::IsLt => less(x, y),
                            TestOp::IsGe => less(x, y).map(|b| !b),
                            TestOp::IsEq => Some(equal(x, y)),
                            TestOp::IsNe => Some(!equal(x, y)),
                            TestOp::IsEqExact => Some(x.name == y.name),
                            _ => Some(x.name != y.name),
                        };
                        let Some(result) = result else { continue };
                        let (left, right) = ways[usize::from(result)];
                        assert!(
                            outcome != refuted_by(result) && has(left, x) && has(right, y),
                            "{} {test:?} {} is {result}: {outcome:?}, {left:?}, {right:?} from \
                             {l:?} and {r:?}",
                            x.name,
                            y.name
                        );
                    }
                }
            }
            for v in &values {
                let (in_l, in_r) = (has(l, v), has(r, v));
                let context = || format!("{} in {l:?} and {r:?}", v.name);
                assert!(!(in_l && in_r) || has(l.meet(r), v), "meet: {}", context());
                assert!(!(in_l || in_r) || has(l.join(r), v), "join: {}", context());
                assert!(
                    !(in_l || in_r) || has(l.widen(r), v),
                    "widen: {}",
                    context()
                );
                // A fact that a value alone does not fill may be all that is known of it.
                let gone = in_r || !l.meet(v.fact.meet(r)).is_none();
                assert!(
                    !in_l || gone || has(l.subtract(r), v),
                    "less: {}",
                    context()
                );
            }
        }
    }
}

#[test]
fn a_switch_takes_the_case_of_the_value() {
    let small = |n: i64| Term::make_small(n).tagged_word();
    let arity = |n: u64| Const::Word(n << 6);
    let switches: [(SwitchKind, Vec<(Const, &str)>); 3] = [
        (
            SwitchKind::Val,
            vec![(Const::Immed(OK), "ok"), (Const::Immed(TRUE), "true")],
        ),
        (
            SwitchKind::Val,
            vec![
                (Const::Immed(small(0)), "0"),
                (Const::Immed(small(5)), "5"),
                (Const::Immed(small(-1)), "-1"),
            ],
        ),
        (
            SwitchKind::TupleArity,
            vec![(arity(1), "1"), (arity(0), "0")],
        ),
    ];
    let values = values();
    let before = BlockFacts::default();
    for fact in facts(&values) {
        for (kind, cases) in &switches {
            let taken = try_fold_switch(A, *kind, cases, &before, |_| fact);
            let default = narrow_switch_default(A, *kind, cases, &before, |_| fact);
            for v in values.iter().filter(|v| has(fact, v)) {
                let case = cases.iter().map(|&(_, name)| name).find(|&name| {
                    if *kind == SwitchKind::TupleArity {
                        v.fact.bits == t::TUPLE && v.fact.tuple.arity.to_string() == name
                    } else {
                        v.name == name
                    }
                });
                let context = format!("{} in {kind:?}, known as {fact:?}", v.name);
                if let Some(taken) = taken {
                    assert_eq!(taken.ok(), case, "{context}");
                }
                if case.is_none() {
                    assert!(has(default.get(A, |_| fact), v), "{context}: the default");
                }
            }
        }
    }
}
