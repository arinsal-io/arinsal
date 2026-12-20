//! Beyond erts: per-value type-fact lattice for the optimizing JIT tier.
//!
//! Models Erlang term types as a bounded lattice with a `u16` tag bitset matching
//! `BEAM_TYPE_*` (`erts/emulator/beam/beam_types.h`) plus canonical refinement metadata
//! (integer bounds, atom/boolean/exact atom, tuple arity/exactness/tag, cons tail shape,
//! bitstring size unit, fun arity).
// Anchors: OTP `lib/compiler/src/beam_types.erl`, `lib/compiler/src/beam_types.hrl`,
// `lib/compiler/src/beam_bounds.erl`, and `erts/emulator/beam/beam_types.h`, OTP-29.1.1.

use crate::ir::Const;
use arinsal_term::{MAX_SMALL, MIN_SMALL, Term, TermKind, atoms};
use std::fmt;

mod parts;
mod range;

pub use parts::{AtomInfo, BsCtxInfo, ConsTail, TupleInfo};
use parts::{gcd_u16, lcm_u16};
pub use range::IntRange;
/// `BEAM_TYPE_*` tag union bits (`erts/emulator/beam/beam_types.h`).
pub mod type_bits {
    pub const NONE: u16 = 0;
    pub const ATOM: u16 = 1 << 0;
    pub const BITSTRING: u16 = 1 << 1;
    pub const CONS: u16 = 1 << 2;
    pub const FLOAT: u16 = 1 << 3;
    pub const FUN: u16 = 1 << 4;
    pub const INTEGER: u16 = 1 << 5;
    pub const MAP: u16 = 1 << 6;
    pub const NIL: u16 = 1 << 7;
    pub const PID: u16 = 1 << 8;
    pub const PORT: u16 = 1 << 9;
    pub const REFERENCE: u16 = 1 << 10;
    pub const TUPLE: u16 = 1 << 11;
    pub const RECORD: u16 = 1 << 12;

    pub const ANY: u16 = (1 << 13) - 1;
    pub const NUMBER: u16 = INTEGER | FLOAT;
    pub const LIST: u16 = CONS | NIL;
    pub const IDENTIFIER: u16 = PID | PORT | REFERENCE;
}

/// Tagged immediate word for the atom `false`.
pub const FALSE_WORD: u64 = Term::atom(atoms::FALSE).tagged_word();
/// Tagged immediate word for the atom `true`.
pub const TRUE_WORD: u64 = Term::atom(atoms::TRUE).tagged_word();
/// Tagged immediate word for `[]`.
pub const NIL_WORD: u64 = Term::NIL.tagged_word();

/// Maximum tuple arity in ERTS (`MAX_ARITYVAL`, `(1 << 24) - 1`).
pub const MAX_TUPLE_ARITY: i64 = (1 << 24) - 1;

/// Whether `v` fits in a 64-bit ERTS small integer (`[MIN_SMALL, MAX_SMALL]`).
#[inline]
pub const fn is_small_int(v: i64) -> bool {
    v >= MIN_SMALL && v <= MAX_SMALL
}

/// Bounded type-fact lattice for SSA values.
///
/// Canonical invariant: any refinement field whose corresponding bit in `bits` is unset is
/// reset to its unconstrained default by [`TypeFact::normalize`], so `==` is exact lattice
/// equality.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TypeFact {
    /// Possible term types (`type_bits::*`). `0` is bottom (`NONE`); `ANY` is top/unknown.
    pub bits: u16,
    /// Integer bounds (active when `bits & INTEGER != 0`).
    pub int_range: IntRange,
    /// Atom refinement (active when `bits & ATOM != 0`).
    pub atom: AtomInfo,
    /// Tuple refinement (active when `bits & TUPLE != 0`).
    pub tuple: TupleInfo,
    /// Cons-tail refinement (active when `bits & CONS != 0`).
    pub cons_tail: ConsTail,
    /// Bitstring size unit (active when `bits & BITSTRING != 0`; multiple of 8 => binary).
    pub bitstring_unit: u16,
    /// Fun arity (active when `bits & FUN != 0`).
    pub fun_arity: Option<u16>,
}

impl Default for TypeFact {
    fn default() -> Self {
        Self::ANY
    }
}

impl TypeFact {
    /// Bottom (unreachable / empty type).
    pub const NONE: Self = Self {
        bits: type_bits::NONE,
        int_range: IntRange::ANY,
        atom: AtomInfo::Any,
        tuple: TupleInfo::ANY,
        cons_tail: ConsTail::Any,
        bitstring_unit: 1,
        fun_arity: None,
    };

    /// Top (unknown / any Erlang term).
    pub const ANY: Self = Self {
        bits: type_bits::ANY,
        int_range: IntRange::ANY,
        atom: AtomInfo::Any,
        tuple: TupleInfo::ANY,
        cons_tail: ConsTail::Any,
        bitstring_unit: 1,
        fun_arity: None,
    };

    pub const INTEGER: Self = Self::from_bits(type_bits::INTEGER);
    pub const FLOAT: Self = Self::from_bits(type_bits::FLOAT);
    pub const NUMBER: Self = Self::from_bits(type_bits::NUMBER);
    pub const ATOM: Self = Self::from_bits(type_bits::ATOM);
    pub const NIL: Self = Self::from_bits(type_bits::NIL);
    pub const CONS: Self = Self::from_bits(type_bits::CONS);
    pub const LIST: Self = Self::from_bits(type_bits::LIST);
    pub const TUPLE: Self = Self::from_bits(type_bits::TUPLE);
    pub const MAP: Self = Self::from_bits(type_bits::MAP);
    pub const BITSTRING: Self = Self::from_bits(type_bits::BITSTRING);
    pub const FUN: Self = Self::from_bits(type_bits::FUN);
    pub const PID: Self = Self::from_bits(type_bits::PID);
    pub const PORT: Self = Self::from_bits(type_bits::PORT);
    pub const REFERENCE: Self = Self::from_bits(type_bits::REFERENCE);
    pub const IDENTIFIER: Self = Self::from_bits(type_bits::IDENTIFIER);
    pub const RECORD: Self = Self::from_bits(type_bits::RECORD);

    pub const BOOLEAN: Self = Self {
        bits: type_bits::ATOM,
        atom: AtomInfo::Boolean,
        ..Self::NONE
    };

    pub const BINARY: Self = Self {
        bits: type_bits::BITSTRING,
        bitstring_unit: 8,
        ..Self::NONE
    };

    pub const SMALL_ANY: Self = Self {
        bits: type_bits::INTEGER,
        int_range: IntRange::SMALL,
        ..Self::NONE
    };

    pub const PROPER_LIST: Self = Self {
        bits: type_bits::LIST,
        cons_tail: ConsTail::ProperList,
        ..Self::NONE
    };

    #[inline]
    pub const fn from_bits(bits: u16) -> Self {
        Self {
            bits: bits & type_bits::ANY,
            ..Self::NONE
        }
    }

    #[inline]
    pub const fn integer_range(range: IntRange) -> Self {
        Self {
            bits: type_bits::INTEGER,
            int_range: range,
            ..Self::NONE
        }
    }

    #[inline]
    pub const fn small(min: i64, max: i64) -> Self {
        if min > max {
            return Self::NONE;
        }
        Self {
            bits: type_bits::INTEGER,
            int_range: IntRange {
                min: Some(min),
                max: Some(max),
            },
            ..Self::NONE
        }
    }

    #[inline]
    pub const fn small_exact(v: i64) -> Self {
        Self::small(v, v)
    }

    #[inline]
    pub const fn atom_exact(word: u64) -> Self {
        Self {
            bits: type_bits::ATOM,
            atom: AtomInfo::Exact(word),
            ..Self::NONE
        }
    }

    #[inline]
    pub const fn cons(tail: ConsTail) -> Self {
        Self {
            bits: type_bits::CONS,
            cons_tail: tail,
            ..Self::NONE
        }
    }

    #[inline]
    pub const fn tuple_min(arity: u32) -> Self {
        Self {
            bits: type_bits::TUPLE,
            tuple: TupleInfo {
                arity,
                exact: false,
                tag: None,
            },
            ..Self::NONE
        }
    }

    #[inline]
    pub const fn tuple_exact(arity: u32, tag: Option<u64>) -> Self {
        Self {
            bits: type_bits::TUPLE,
            tuple: TupleInfo {
                arity,
                exact: true,
                tag,
            },
            ..Self::NONE
        }
    }

    #[inline]
    pub const fn bitstring(unit: u16) -> Self {
        Self {
            bits: type_bits::BITSTRING,
            bitstring_unit: if unit == 0 { 1 } else { unit },
            ..Self::NONE
        }
    }

    #[inline]
    pub const fn fun(arity: Option<u16>) -> Self {
        Self {
            bits: type_bits::FUN,
            fun_arity: arity,
            ..Self::NONE
        }
    }

    /// Type fact for an IR constant (`Const`). Literals return `ANY` unless classified via
    /// [`Self::from_term`] from the module's literal table.
    pub fn from_const(c: Const) -> Self {
        match c {
            Const::Immed(w) => {
                if w == NIL_WORD {
                    Self::NIL
                } else if w & 0xf == 0xf {
                    Self::small_exact((w as i64) >> 4)
                } else if w & 0x3f == 0x0b {
                    Self::atom_exact(w)
                } else if w & 0xf == 0x3 {
                    Self::PID
                } else if w & 0xf == 0x7 {
                    Self::PORT
                } else {
                    Self::ANY
                }
            }
            Const::FunEntry(_) => Self::FUN,
            Const::Literal(_) | Const::Word(_) | Const::Export(_) => Self::ANY,
        }
    }

    /// Exact type fact for a live BEAM literal [`Term`].
    pub fn from_term(term: Term) -> Self {
        match term.classify() {
            TermKind::Nil => Self::NIL,
            TermKind::Atom => Self::atom_exact(term.tagged_word()),
            TermKind::Number => {
                if let Some(v) = term.as_small() {
                    Self::small_exact(v)
                } else if term.float_value().is_some() {
                    Self::FLOAT
                } else {
                    Self::INTEGER
                }
            }
            TermKind::Pid => Self::PID,
            TermKind::Port => Self::PORT,
            TermKind::Ref => Self::REFERENCE,
            TermKind::Fun => Self::FUN,
            TermKind::Map => Self::MAP,
            TermKind::Record => Self::RECORD,
            TermKind::Bitstring => {
                let unit = match arinsal_term::erl_bits::bitstring_bit_len(term) {
                    Some(bits) if bits.is_multiple_of(8) => 8,
                    _ => 1,
                };
                Self::bitstring(unit)
            }
            TermKind::Tuple => {
                if let Some(arity) = arinsal_term::erl_term::tuple_arity(term) {
                    let tag = arinsal_term::erl_term::tuple_element(term, 0)
                        .filter(|e| e.is_atom())
                        .map(|e| e.tagged_word());
                    Self::tuple_exact(arity as u32, tag)
                } else {
                    Self::TUPLE
                }
            }
            TermKind::List => {
                let mut len = 0usize;
                let proper = arinsal_term::erl_term::for_each_list_term(term, |_| {
                    len += 1;
                    if len >= 64 { Err(()) } else { Ok(()) }
                })
                .is_ok();
                let shape = match (proper, len) {
                    (true, 1) => ConsTail::Nil,
                    (true, n) if n >= 2 => ConsTail::NonemptyProperList,
                    _ => ConsTail::Any,
                };
                Self::cons(shape)
            }
            _ => Self::ANY,
        }
    }

    /// Canonicalizes refinement fields for unset bits so `==` is exact lattice equality.
    #[inline]
    pub const fn normalize(mut self) -> Self {
        self.bits &= type_bits::ANY;
        if self.bits & type_bits::INTEGER == 0 {
            self.int_range = IntRange::ANY;
        }
        if self.bits & type_bits::ATOM == 0 {
            self.atom = AtomInfo::Any;
        }
        if self.bits & type_bits::TUPLE == 0 {
            self.tuple = TupleInfo::ANY;
        }
        if self.bits & type_bits::CONS == 0 {
            self.cons_tail = ConsTail::Any;
        }
        if self.bits & type_bits::BITSTRING == 0 || self.bitstring_unit == 0 {
            self.bitstring_unit = 1;
        }
        if self.bits & type_bits::FUN == 0 {
            self.fun_arity = None;
        }
        self
    }

    #[inline]
    pub const fn is_none(self) -> bool {
        self.bits == type_bits::NONE
    }

    #[inline]
    pub const fn is_any(self) -> bool {
        self.bits == type_bits::ANY
            && self.int_range.min.is_none()
            && self.int_range.max.is_none()
            && matches!(self.atom, AtomInfo::Any)
            && self.tuple.arity == 0
            && !self.tuple.exact
            && self.tuple.tag.is_none()
            && matches!(self.cons_tail, ConsTail::Any)
            && self.bitstring_unit == 1
            && self.fun_arity.is_none()
    }

    /// Whether this value is guaranteed to be a tagged 64-bit small integer.
    #[inline]
    pub const fn always_small(self) -> bool {
        self.bits == type_bits::INTEGER && self.int_range.is_small()
    }

    /// Exact small-integer value when this fact uniquely identifies one small integer.
    #[inline]
    pub const fn singleton_small(self) -> Option<i64> {
        if self.bits == type_bits::INTEGER {
            match self.int_range.singleton() {
                Some(v) if is_small_int(v) => Some(v),
                _ => None,
            }
        } else {
            None
        }
    }

    /// Exact tagged immediate word when this fact uniquely identifies one immediate term
    /// (`[]`, an exact atom, or a singleton small integer).
    #[inline]
    pub const fn singleton_immed(self) -> Option<u64> {
        match self.bits {
            type_bits::NIL => Some(NIL_WORD),
            type_bits::ATOM => match self.atom {
                AtomInfo::Exact(w) => Some(w),
                _ => None,
            },
            type_bits::INTEGER => match self.int_range.singleton() {
                Some(v) if is_small_int(v) => Some(Term::make_small(v).tagged_word()),
                _ => None,
            },
            _ => None,
        }
    }

    /// Whether this value is strictly a subtype of `other` (or equal): `self <= other`.
    #[inline]
    pub const fn is_subtype_of(self, other: Self) -> bool {
        let j = self.join(other);
        j.bits == other.bits
            && j.int_range.min.is_none() == other.int_range.min.is_none()
            && j.int_range.max.is_none() == other.int_range.max.is_none()
            && matches!(
                (j.int_range.min, other.int_range.min),
                (None, None) | (Some(_), Some(_))
            )
            && Self::eq_const(j, other)
    }

    const fn eq_const(a: Self, b: Self) -> bool {
        a.bits == b.bits
            && opt_i64_eq(a.int_range.min, b.int_range.min)
            && opt_i64_eq(a.int_range.max, b.int_range.max)
            && atom_info_eq(a.atom, b.atom)
            && a.tuple.arity == b.tuple.arity
            && a.tuple.exact == b.tuple.exact
            && opt_u64_eq(a.tuple.tag, b.tuple.tag)
            && (a.cons_tail as u8) == (b.cons_tail as u8)
            && a.bitstring_unit == b.bitstring_unit
            && opt_u16_eq(a.fun_arity, b.fun_arity)
    }

    /// Greatest lower bound (adding knowledge: type tests, Type chunk hints).
    pub const fn meet(self, other: Self) -> Self {
        let mut bits = self.bits & other.bits;
        if bits == 0 {
            return Self::NONE;
        }
        let int_range = if bits & type_bits::INTEGER != 0 {
            match self.int_range.meet(other.int_range) {
                Some(r) => r,
                None => {
                    bits &= !type_bits::INTEGER;
                    IntRange::ANY
                }
            }
        } else {
            IntRange::ANY
        };
        let atom = if bits & type_bits::ATOM != 0 {
            match self.atom.meet(other.atom) {
                Some(a) => a,
                None => {
                    bits &= !type_bits::ATOM;
                    AtomInfo::Any
                }
            }
        } else {
            AtomInfo::Any
        };
        let tuple = if bits & type_bits::TUPLE != 0 {
            match self.tuple.meet(other.tuple) {
                Some(t) => t,
                None => {
                    bits &= !type_bits::TUPLE;
                    TupleInfo::ANY
                }
            }
        } else {
            TupleInfo::ANY
        };
        let cons_tail = if bits & type_bits::CONS != 0 {
            match self.cons_tail.meet(other.cons_tail) {
                Some(c) => c,
                None => {
                    bits &= !type_bits::CONS;
                    ConsTail::Any
                }
            }
        } else {
            ConsTail::Any
        };
        let bitstring_unit = if bits & type_bits::BITSTRING != 0 {
            lcm_u16(self.bitstring_unit, other.bitstring_unit)
        } else {
            1
        };
        let fun_arity = if bits & type_bits::FUN != 0 {
            match (self.fun_arity, other.fun_arity) {
                (Some(a), Some(b)) => {
                    if a == b {
                        Some(a)
                    } else {
                        bits &= !type_bits::FUN;
                        None
                    }
                }
                (Some(a), None) | (None, Some(a)) => Some(a),
                (None, None) => None,
            }
        } else {
            None
        };
        Self {
            bits,
            int_range,
            atom,
            tuple,
            cons_tail,
            bitstring_unit,
            fun_arity,
        }
        .normalize()
    }

    /// Least upper bound (merging control-flow paths and phi inputs).
    pub const fn join(self, other: Self) -> Self {
        if self.bits == 0 {
            return other.normalize();
        }
        if other.bits == 0 {
            return self.normalize();
        }
        let bits = self.bits | other.bits;
        let int_range = match (
            self.bits & type_bits::INTEGER != 0,
            other.bits & type_bits::INTEGER != 0,
        ) {
            (true, true) => self.int_range.join(other.int_range),
            (true, false) => self.int_range,
            (false, true) => other.int_range,
            (false, false) => IntRange::ANY,
        };
        let atom = match (
            self.bits & type_bits::ATOM != 0,
            other.bits & type_bits::ATOM != 0,
        ) {
            (true, true) => self.atom.join(other.atom),
            (true, false) => self.atom,
            (false, true) => other.atom,
            (false, false) => AtomInfo::Any,
        };
        let tuple = match (
            self.bits & type_bits::TUPLE != 0,
            other.bits & type_bits::TUPLE != 0,
        ) {
            (true, true) => self.tuple.join(other.tuple),
            (true, false) => self.tuple,
            (false, true) => other.tuple,
            (false, false) => TupleInfo::ANY,
        };
        let cons_tail = match (
            self.bits & type_bits::CONS != 0,
            other.bits & type_bits::CONS != 0,
        ) {
            (true, true) => self.cons_tail.join(other.cons_tail),
            (true, false) => self.cons_tail,
            (false, true) => other.cons_tail,
            (false, false) => ConsTail::Any,
        };
        let bitstring_unit = match (
            self.bits & type_bits::BITSTRING != 0,
            other.bits & type_bits::BITSTRING != 0,
        ) {
            (true, true) => gcd_u16(self.bitstring_unit, other.bitstring_unit),
            (true, false) => self.bitstring_unit,
            (false, true) => other.bitstring_unit,
            (false, false) => 1,
        };
        let fun_arity = match (
            self.bits & type_bits::FUN != 0,
            other.bits & type_bits::FUN != 0,
        ) {
            (true, true) => match (self.fun_arity, other.fun_arity) {
                (Some(a), Some(b)) if a == b => Some(a),
                _ => None,
            },
            (true, false) => self.fun_arity,
            (false, true) => other.fun_arity,
            (false, false) => None,
        };
        Self {
            bits,
            int_range,
            atom,
            tuple,
            cons_tail,
            bitstring_unit,
            fun_arity,
        }
        .normalize()
    }

    /// Loop-phi widening: joins `self` with `next` and drops growing integer/tuple bounds.
    pub const fn widen(self, next: Self) -> Self {
        if self.bits == 0 {
            return next.normalize();
        }
        let j = self.join(next);
        let int_range = if self.bits & type_bits::INTEGER != 0 && j.bits & type_bits::INTEGER != 0 {
            self.int_range.widen(j.int_range)
        } else {
            j.int_range
        };
        let tuple = if self.bits & type_bits::TUPLE != 0 && j.bits & type_bits::TUPLE != 0 {
            self.tuple.widen(j.tuple)
        } else {
            j.tuple
        };
        Self {
            int_range,
            tuple,
            ..j
        }
        .normalize()
    }

    /// Sound over-approximation of `self \ excluded` (used on false branch edges).
    pub const fn subtract(self, excluded: Self) -> Self {
        if self.bits == 0 || excluded.bits == 0 {
            return self.normalize();
        }
        // Only remove a type bit when `excluded` covers ALL values of that type bit
        // (or refines that component specifically).
        let mut out = self;

        // Simple tag bits without sub-refinements.
        const SIMPLE_BITS: u16 = type_bits::FLOAT
            | type_bits::MAP
            | type_bits::NIL
            | type_bits::PID
            | type_bits::PORT
            | type_bits::REFERENCE
            | type_bits::RECORD;
        out.bits &= !(excluded.bits & SIMPLE_BITS);

        // INTEGER
        if out.bits & type_bits::INTEGER != 0 && excluded.bits & type_bits::INTEGER != 0 {
            if excluded.int_range.min.is_none() && excluded.int_range.max.is_none() {
                out.bits &= !type_bits::INTEGER;
            } else if let Some(v) = excluded.int_range.singleton() {
                match out.int_range.subtract_singleton(v) {
                    Some(r) => out.int_range = r,
                    None => out.bits &= !type_bits::INTEGER,
                }
            } else {
                // Subtracting a half-open or bounded interval when it covers one end of `out`.
                let covers_lo = match (out.int_range.min, excluded.int_range.min) {
                    (_, None) => true,
                    (Some(a), Some(e)) => e <= a,
                    (None, Some(_)) => false,
                };
                let covers_hi = match (out.int_range.max, excluded.int_range.max) {
                    (_, None) => true,
                    (Some(b), Some(e)) => e >= b,
                    (None, Some(_)) => false,
                };
                if covers_lo && covers_hi {
                    out.bits &= !type_bits::INTEGER;
                } else if covers_lo {
                    if let Some(ehi) = excluded.int_range.max {
                        match IntRange::new(ehi.checked_add(1), out.int_range.max) {
                            Some(r) => out.int_range = r,
                            None => out.bits &= !type_bits::INTEGER,
                        }
                    }
                } else if covers_hi && let Some(elo) = excluded.int_range.min {
                    match IntRange::new(out.int_range.min, elo.checked_sub(1)) {
                        Some(r) => out.int_range = r,
                        None => out.bits &= !type_bits::INTEGER,
                    }
                }
            }
        }

        // ATOM
        if out.bits & type_bits::ATOM != 0 && excluded.bits & type_bits::ATOM != 0 {
            match out.atom.subtract(excluded.atom) {
                Some(a) => out.atom = a,
                None => out.bits &= !type_bits::ATOM,
            }
        }

        // CONS
        if out.bits & type_bits::CONS != 0
            && excluded.bits & type_bits::CONS != 0
            && matches!(excluded.cons_tail, ConsTail::Any)
        {
            out.bits &= !type_bits::CONS;
        }

        // TUPLE
        if out.bits & type_bits::TUPLE != 0 && excluded.bits & type_bits::TUPLE != 0 {
            let covers_all_tuples =
                !excluded.tuple.exact && excluded.tuple.arity == 0 && excluded.tuple.tag.is_none();
            let exact_match = excluded.tuple.exact
                && out.tuple.exact
                && out.tuple.arity == excluded.tuple.arity
                && (excluded.tuple.tag.is_none() || opt_u64_eq(out.tuple.tag, excluded.tuple.tag));
            if covers_all_tuples || exact_match {
                out.bits &= !type_bits::TUPLE;
            }
        }

        // BITSTRING
        if out.bits & type_bits::BITSTRING != 0
            && excluded.bits & type_bits::BITSTRING != 0
            && (excluded.bitstring_unit == 1
                || out.bitstring_unit.is_multiple_of(excluded.bitstring_unit))
        {
            out.bits &= !type_bits::BITSTRING;
        }

        // FUN
        if out.bits & type_bits::FUN != 0
            && excluded.bits & type_bits::FUN != 0
            && (excluded.fun_arity.is_none() || opt_u16_eq(out.fun_arity, excluded.fun_arity))
        {
            out.bits &= !type_bits::FUN;
        }

        out.normalize()
    }

    /// Formats this fact concisely using `atom_name` for exact atom tags.
    pub fn fmt_with(&self, atom_name: &impl Fn(u64) -> Option<String>) -> String {
        if self.bits == 0 {
            return "none".to_owned();
        }
        if self.is_any() {
            return "any".to_owned();
        }
        // Compact negated form for `ANY \ {single tag}` (e.g. `!cons`, `!nil`).
        let missing = type_bits::ANY & !self.bits;
        if missing.count_ones() == 1
            && self.int_range == IntRange::ANY
            && self.atom == AtomInfo::Any
            && self.tuple == TupleInfo::ANY
            && self.cons_tail == ConsTail::Any
            && self.bitstring_unit == 1
            && self.fun_arity.is_none()
        {
            return format!("!{}", tag_name(missing));
        }

        let mut parts: Vec<String> = Vec::new();
        let mut bits = self.bits;

        if bits & type_bits::NUMBER == type_bits::NUMBER && self.int_range == IntRange::ANY {
            parts.push("number".to_owned());
            bits &= !type_bits::NUMBER;
        }
        if bits & type_bits::LIST == type_bits::LIST {
            match self.cons_tail {
                ConsTail::ProperList | ConsTail::Nil | ConsTail::NonemptyProperList => {
                    parts.push("list(proper)".to_owned());
                }
                _ => parts.push("list".to_owned()),
            }
            bits &= !type_bits::LIST;
        }
        if bits & type_bits::INTEGER != 0 {
            if self.int_range == IntRange::ANY {
                parts.push("int".to_owned());
            } else if let Some(v) = self.int_range.singleton() {
                if is_small_int(v) {
                    parts.push(format!("small({v})"));
                } else {
                    parts.push(format!("int({v})"));
                }
            } else {
                let prefix = if self.int_range.is_small() {
                    "small"
                } else {
                    "int"
                };
                let lo = self
                    .int_range
                    .min
                    .map_or_else(|| "-inf".to_owned(), |v| v.to_string());
                let hi = self
                    .int_range
                    .max
                    .map_or_else(|| "+inf".to_owned(), |v| v.to_string());
                parts.push(format!("{prefix}({lo}..={hi})"));
            }
        }
        if bits & type_bits::FLOAT != 0 {
            parts.push("float".to_owned());
        }
        if bits & type_bits::ATOM != 0 {
            match self.atom {
                AtomInfo::Any => parts.push("atom".to_owned()),
                AtomInfo::Boolean => parts.push("bool".to_owned()),
                AtomInfo::Exact(w) => {
                    let s = atom_name(w).unwrap_or_else(|| format!("atom({w:#x})"));
                    parts.push(format!("atom({s})"));
                }
            }
        }
        if bits & type_bits::NIL != 0 {
            parts.push("nil".to_owned());
        }
        if bits & type_bits::CONS != 0 {
            match self.cons_tail {
                ConsTail::Any => parts.push("cons".to_owned()),
                ConsTail::ProperList => parts.push("cons(proper)".to_owned()),
                ConsTail::NonemptyProperList => parts.push("cons(nonempty_proper)".to_owned()),
                ConsTail::Nil => parts.push("cons(nil)".to_owned()),
                ConsTail::Cons => parts.push("cons(cons)".to_owned()),
            }
        }
        if bits & type_bits::TUPLE != 0 {
            let mut s = if self.tuple.exact {
                format!("tuple/{}", self.tuple.arity)
            } else if self.tuple.arity > 0 {
                format!("tuple(>={})", self.tuple.arity)
            } else {
                "tuple".to_owned()
            };
            if let Some(tag) = self.tuple.tag {
                let t = atom_name(tag).unwrap_or_else(|| format!("{tag:#x}"));
                s.push_str(&format!("[{t}]"));
            }
            parts.push(s);
        }
        if bits & type_bits::MAP != 0 {
            parts.push("map".to_owned());
        }
        if bits & type_bits::BITSTRING != 0 {
            if self.bitstring_unit.is_multiple_of(8) {
                if self.bitstring_unit == 8 {
                    parts.push("binary".to_owned());
                } else {
                    parts.push(format!("binary(u={})", self.bitstring_unit));
                }
            } else if self.bitstring_unit == 1 {
                parts.push("bitstring".to_owned());
            } else {
                parts.push(format!("bitstring(u={})", self.bitstring_unit));
            }
        }
        if bits & type_bits::FUN != 0 {
            match self.fun_arity {
                Some(a) => parts.push(format!("fun/{a}")),
                None => parts.push("fun".to_owned()),
            }
        }
        if bits & type_bits::PID != 0 {
            parts.push("pid".to_owned());
        }
        if bits & type_bits::PORT != 0 {
            parts.push("port".to_owned());
        }
        if bits & type_bits::REFERENCE != 0 {
            parts.push("ref".to_owned());
        }
        if bits & type_bits::RECORD != 0 {
            parts.push("record".to_owned());
        }
        parts.join("|")
    }
}

fn tag_name(bit: u16) -> &'static str {
    match bit {
        type_bits::ATOM => "atom",
        type_bits::BITSTRING => "bitstring",
        type_bits::CONS => "cons",
        type_bits::FLOAT => "float",
        type_bits::FUN => "fun",
        type_bits::INTEGER => "int",
        type_bits::MAP => "map",
        type_bits::NIL => "nil",
        type_bits::PID => "pid",
        type_bits::PORT => "port",
        type_bits::REFERENCE => "ref",
        type_bits::TUPLE => "tuple",
        type_bits::RECORD => "record",
        _ => "?",
    }
}

const fn opt_i64_eq(a: Option<i64>, b: Option<i64>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

const fn opt_u64_eq(a: Option<u64>, b: Option<u64>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

const fn opt_u16_eq(a: Option<u16>, b: Option<u16>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

const fn atom_info_eq(a: AtomInfo, b: AtomInfo) -> bool {
    match (a, b) {
        (AtomInfo::Any, AtomInfo::Any) | (AtomInfo::Boolean, AtomInfo::Boolean) => true,
        (AtomInfo::Exact(x), AtomInfo::Exact(y)) => x == y,
        _ => false,
    }
}

impl fmt::Display for TypeFact {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.fmt_with(&|_| None))
    }
}
