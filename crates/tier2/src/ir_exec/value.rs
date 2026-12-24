//! Terms of the IR interpreter: a model of its own, so that no runtime code computes both sides
//! of a comparison.

use arinsal_opt_ir::{ConsTail, IntRange, TypeFact, is_small_int, type_bits};
use arinsal_term::{Term, TermKind, global_atoms};
use num_bigint::BigInt;
use num_traits::{FromPrimitive, Signed, ToPrimitive};
use std::cmp::Ordering;
use std::rc::Rc;

#[derive(Clone, Debug)]
pub(super) enum V {
    Int(BigInt),
    Float(f64),
    /// An atom's term word.
    Atom(u64),
    /// The process running the program.
    Pid,
    Tuple(Rc<Vec<V>>),
    Nil,
    Cons(Rc<(V, V)>),
    /// A bitstring, most significant bit first.
    Bits(Rc<Vec<bool>>),
    /// A match context, by its index in the machine.
    Ctx(usize),
    /// An untagged machine word (arity, hash, offset).
    Word,
    /// A constant the model does not look into (map, fun, export).
    Opaque(String),
}

pub(super) fn int(v: i64) -> V {
    V::Int(BigInt::from(v))
}

pub(super) fn boolean(b: bool) -> V {
    V::Atom(if b {
        arinsal_opt_ir::TRUE_WORD
    } else {
        arinsal_opt_ir::FALSE_WORD
    })
}

pub(super) fn atom(name: &str) -> V {
    V::Atom(Term::atom(global_atoms().intern(name).expect("atom")).tagged_word())
}

pub(super) fn list(elems: impl DoubleEndedIterator<Item = V>, tail: V) -> V {
    elems.rev().fold(tail, |t, h| V::Cons(Rc::new((h, t))))
}

pub(super) fn atom_text(word: u64) -> &'static str {
    let atom = Term::from_immed_word(word).and_then(|t| t.as_atom());
    global_atoms().text(atom.expect("atom word"))
}

/// The value of a term word that is no pointer.
pub(super) fn immed(word: u64) -> V {
    match Term::from_immed_word(word) {
        Some(term) => from_term(term),
        None => V::Word,
    }
}

pub(super) fn from_term(term: Term) -> V {
    match term.classify() {
        TermKind::Nil => V::Nil,
        TermKind::Atom => V::Atom(term.tagged_word()),
        TermKind::Number => {
            if let Some(v) = term.as_small() {
                int(v)
            } else if let Some(f) = term.float_value() {
                V::Float(f)
            } else {
                let big = arinsal_term::raw::with_bignum_digits(term, |digits, negative| {
                    let magnitude = digits
                        .iter()
                        .rev()
                        .fold(BigInt::from(0), |acc, &d| (acc << 64) + d);
                    if negative { -magnitude } else { magnitude }
                });
                V::Int(big.expect("bignum"))
            }
        }
        TermKind::Tuple => {
            let arity = arinsal_term::erl_term::tuple_arity(term).expect("tuple");
            V::Tuple(Rc::new(
                (0..arity)
                    .map(|i| {
                        from_term(arinsal_term::erl_term::tuple_element(term, i).expect("element"))
                    })
                    .collect(),
            ))
        }
        TermKind::List => {
            let cons = arinsal_term::raw::Cons::try_from(term).expect("cons");
            V::Cons(Rc::new((from_term(cons.head()), from_term(cons.tail()))))
        }
        TermKind::Bitstring => {
            let bits = arinsal_term::erl_bits::bitstring_bit_len(term).expect("bitstring");
            let mut bytes = vec![0u8; bits.div_ceil(8)];
            arinsal_term::erl_bits::copy_bitstring_range(term, 0, &mut bytes, bits)
                .expect("bitstring bytes");
            V::Bits(Rc::new(
                (0..bits)
                    .map(|i| bytes[i / 8] >> (7 - i % 8) & 1 == 1)
                    .collect(),
            ))
        }
        kind => V::Opaque(format!("{kind:?}")),
    }
}

fn rank(v: &V) -> u8 {
    match v {
        V::Int(_) | V::Float(_) => 0,
        V::Atom(_) => 1,
        V::Pid => 5,
        V::Tuple(_) => 6,
        V::Opaque(_) => 7,
        V::Nil => 8,
        V::Cons(_) => 9,
        V::Bits(_) => 10,
        V::Ctx(_) | V::Word => panic!("no term: {v:?}"),
    }
}

fn cmp_int_float(i: &BigInt, f: f64) -> Ordering {
    let whole = BigInt::from_f64(f.trunc()).expect("finite float");
    i.cmp(&whole)
        .then_with(|| 0.0f64.partial_cmp(&(f - f.trunc())).expect("finite float"))
}

/// Erlang's term order; `exact` also orders an integer before the float equal to it.
pub(super) fn cmp(a: &V, b: &V, exact: bool) -> Ordering {
    match (a, b) {
        (V::Int(x), V::Int(y)) => x.cmp(y),
        (V::Float(x), V::Float(y)) if exact => x.total_cmp(y),
        (V::Float(x), V::Float(y)) => x.partial_cmp(y).expect("finite float"),
        (V::Int(x), V::Float(y)) => cmp_int_float(x, *y).then(if exact {
            Ordering::Less
        } else {
            Ordering::Equal
        }),
        (V::Float(_), V::Int(_)) => cmp(b, a, exact).reverse(),
        (V::Atom(x), V::Atom(y)) => atom_text(*x).as_bytes().cmp(atom_text(*y).as_bytes()),
        (V::Tuple(x), V::Tuple(y)) => x.len().cmp(&y.len()).then_with(|| {
            x.iter()
                .zip(y.iter())
                .map(|(x, y)| cmp(x, y, exact))
                .find(|o| o.is_ne())
                .unwrap_or(Ordering::Equal)
        }),
        (V::Cons(x), V::Cons(y)) => cmp(&x.0, &y.0, exact).then_with(|| cmp(&x.1, &y.1, exact)),
        (V::Bits(x), V::Bits(y)) => x.cmp(y),
        (V::Opaque(x), V::Opaque(y)) => x.cmp(y),
        _ => rank(a).cmp(&rank(b)),
    }
}

/// Whether `v` is a member of the set `fact` stands for.
pub(super) fn member(v: &V, fact: TypeFact) -> bool {
    let own = match v {
        V::Ctx(_) | V::Word | V::Opaque(_) => return true,
        V::Int(i) => TypeFact::integer_range(match i.to_i64() {
            Some(v) => IntRange::exact(v),
            None if i.is_negative() => IntRange {
                min: None,
                max: Some(i64::MIN),
            },
            None => IntRange {
                min: Some(i64::MAX),
                max: None,
            },
        }),
        V::Float(_) => TypeFact::FLOAT,
        V::Atom(w) => TypeFact::atom_exact(*w),
        V::Pid => TypeFact::PID,
        V::Tuple(e) => TypeFact::tuple_exact(
            e.len() as u32,
            match e.first() {
                Some(V::Atom(w)) => Some(*w),
                _ => None,
            },
        ),
        V::Nil => TypeFact::NIL,
        V::Cons(c) => {
            let (mut tail, mut cells) = (&c.1, 0);
            while let V::Cons(next) = tail {
                tail = &next.1;
                cells += 1;
            }
            TypeFact::cons(match (tail, cells) {
                (V::Nil, 0) => ConsTail::Nil,
                (V::Nil, _) => ConsTail::NonemptyProperList,
                (_, 0) => ConsTail::Any,
                _ => ConsTail::Cons,
            })
        }
        V::Bits(b) => {
            return fact.bits & type_bits::BITSTRING != 0
                && (fact.bitstring_unit < 2 || b.len().is_multiple_of(fact.bitstring_unit.into()));
        }
    };
    own.is_subtype_of(fact)
}

pub(super) fn is_small(v: &V) -> bool {
    matches!(v, V::Int(i) if i.to_i64().is_some_and(is_small_int))
}
