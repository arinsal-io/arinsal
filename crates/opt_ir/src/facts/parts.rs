//! Atom, tuple, cons-tail, and bitstring-unit components of [`super::TypeFact`].
// Anchor: `lib/compiler/src/beam_types.erl`, OTP-29.1.1.

use super::{FALSE_WORD, TRUE_WORD};

/// Refinement metadata for the `ATOM` component of a [`TypeFact`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AtomInfo {
    /// Any atom.
    Any,
    /// `true` or `false`.
    Boolean,
    /// Single tagged atom immediate word.
    Exact(u64),
}

impl AtomInfo {
    pub const fn is_bool_word(w: u64) -> bool {
        w == TRUE_WORD || w == FALSE_WORD
    }

    pub const fn meet(self, other: Self) -> Option<Self> {
        match (self, other) {
            (Self::Any, x) | (x, Self::Any) => Some(x),
            (Self::Boolean, Self::Boolean) => Some(Self::Boolean),
            (Self::Boolean, Self::Exact(w)) | (Self::Exact(w), Self::Boolean) => {
                if Self::is_bool_word(w) {
                    Some(Self::Exact(w))
                } else {
                    None
                }
            }
            (Self::Exact(a), Self::Exact(b)) => {
                if a == b {
                    Some(Self::Exact(a))
                } else {
                    None
                }
            }
        }
    }

    pub const fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::Exact(a), Self::Exact(b)) if a == b => Self::Exact(a),
            (Self::Exact(a), Self::Exact(b)) if Self::is_bool_word(a) && Self::is_bool_word(b) => {
                Self::Boolean
            }
            (Self::Boolean, Self::Boolean) => Self::Boolean,
            (Self::Boolean, Self::Exact(w)) | (Self::Exact(w), Self::Boolean)
                if Self::is_bool_word(w) =>
            {
                Self::Boolean
            }
            _ => Self::Any,
        }
    }

    pub const fn subtract(self, excluded: Self) -> Option<Self> {
        match (self, excluded) {
            (_, Self::Any) => None,
            (Self::Boolean, Self::Boolean) => None,
            (Self::Exact(w), Self::Boolean) => {
                if Self::is_bool_word(w) {
                    None
                } else {
                    Some(Self::Exact(w))
                }
            }
            (Self::Exact(a), Self::Exact(b)) => {
                if a == b {
                    None
                } else {
                    Some(Self::Exact(a))
                }
            }
            (Self::Boolean, Self::Exact(w)) => {
                if w == TRUE_WORD {
                    Some(Self::Exact(FALSE_WORD))
                } else if w == FALSE_WORD {
                    Some(Self::Exact(TRUE_WORD))
                } else {
                    Some(Self::Boolean)
                }
            }
            (Self::Any, Self::Boolean | Self::Exact(_)) => Some(Self::Any),
        }
    }
}

/// Refinement metadata for the `TUPLE` component of a [`TypeFact`].
// Anchor: `#t_tuple{size, exact, elements}` in `lib/compiler/src/beam_types.hrl`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TupleInfo {
    /// Minimum arity (or exact arity when `exact == true`).
    pub arity: u32,
    /// Whether `arity` is exact (`true`) or a lower bound (`false`, `>= arity`).
    pub exact: bool,
    /// Known first-element tag atom word (when `arity >= 1` and proven).
    pub tag: Option<u64>,
}

impl TupleInfo {
    pub const ANY: Self = Self {
        arity: 0,
        exact: false,
        tag: None,
    };

    pub const fn meet(self, other: Self) -> Option<Self> {
        let (arity, exact) = match (self.exact, other.exact) {
            (true, true) => {
                if self.arity != other.arity {
                    return None;
                }
                (self.arity, true)
            }
            (true, false) => {
                if self.arity < other.arity {
                    return None;
                }
                (self.arity, true)
            }
            (false, true) => {
                if other.arity < self.arity {
                    return None;
                }
                (other.arity, true)
            }
            (false, false) => (
                if self.arity > other.arity {
                    self.arity
                } else {
                    other.arity
                },
                false,
            ),
        };
        let tag = match (self.tag, other.tag) {
            (Some(a), Some(b)) => {
                if a != b {
                    return None;
                }
                Some(a)
            }
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        if tag.is_some() && exact && arity == 0 {
            return None;
        }
        let arity = if tag.is_some() && arity == 0 {
            1
        } else {
            arity
        };
        Some(Self { arity, exact, tag })
    }

    pub const fn join(self, other: Self) -> Self {
        let exact = self.exact && other.exact && self.arity == other.arity;
        let arity = if self.arity < other.arity {
            self.arity
        } else {
            other.arity
        };
        let tag = match (self.tag, other.tag) {
            (Some(a), Some(b)) if a == b => Some(a),
            _ => None,
        };
        Self { arity, exact, tag }
    }

    pub const fn widen(self, next: Self) -> Self {
        let j = self.join(next);
        let arity = if !j.exact && j.arity < self.arity {
            0
        } else {
            j.arity
        };
        Self {
            arity,
            exact: j.exact,
            tag: j.tag,
        }
    }
}

/// Tail shape of a `CONS` cell (`#t_cons{terminator}` in `beam_types.hrl`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ConsTail {
    /// Tail may be any Erlang term (improper list possible).
    Any,
    /// Tail is guaranteed to be a proper list (`[]` or proper cons).
    ProperList,
    /// Tail is guaranteed to be a non-empty proper list (`cons` whose tail is proper).
    NonemptyProperList,
    /// Tail is guaranteed to be `[]`.
    Nil,
    /// Tail is guaranteed to be a cons cell (possibly improper).
    Cons,
}

impl ConsTail {
    pub const fn is_proper(self) -> bool {
        matches!(
            self,
            Self::Nil | Self::ProperList | Self::NonemptyProperList
        )
    }

    pub const fn meet(self, other: Self) -> Option<Self> {
        use ConsTail::*;
        match (self, other) {
            (a, b) if a as u8 == b as u8 => Some(a),
            (Any, x) | (x, Any) => Some(x),
            (ProperList, Nil) | (Nil, ProperList) => Some(Nil),
            (ProperList, NonemptyProperList) | (NonemptyProperList, ProperList) => {
                Some(NonemptyProperList)
            }
            (ProperList, Cons) | (Cons, ProperList) => Some(NonemptyProperList),
            (Cons, NonemptyProperList) | (NonemptyProperList, Cons) => Some(NonemptyProperList),
            (Nil, Cons) | (Cons, Nil) | (Nil, NonemptyProperList) | (NonemptyProperList, Nil) => {
                None
            }
            _ => None,
        }
    }

    pub const fn join(self, other: Self) -> Self {
        use ConsTail::*;
        match (self, other) {
            (a, b) if a as u8 == b as u8 => a,
            (Any, _) | (_, Any) => Any,
            (Nil, ProperList)
            | (ProperList, Nil)
            | (Nil, NonemptyProperList)
            | (NonemptyProperList, Nil)
            | (ProperList, NonemptyProperList)
            | (NonemptyProperList, ProperList) => ProperList,
            (Cons, NonemptyProperList) | (NonemptyProperList, Cons) => Cons,
            (Nil, Cons) | (Cons, Nil) | (ProperList, Cons) | (Cons, ProperList) => Any,
            _ => Any,
        }
    }
}

pub(super) const fn gcd_u16(mut a: u16, mut b: u16) -> u16 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    if a == 0 { 1 } else { a }
}

pub(super) const fn lcm_u16(a: u16, b: u16) -> u16 {
    let g = gcd_u16(a, b);
    let l = (a as u32 / g as u32) * (b as u32);
    if l > 256 {
        // Keep divisibility by 8 if either operand is byte-aligned.
        if a.is_multiple_of(8) || b.is_multiple_of(8) {
            8
        } else {
            1
        }
    } else if l == 0 {
        1
    } else {
        l as u16
    }
}

/// Flow-sensitive match-context state tracked per `ValueId` in `BlockFacts`.
///
/// Models the logical fields of an ERTS `ErlSubBits` match context (`base`, `size`, `offset`):
/// - `min_remaining` / `max_remaining`: proven bounds on `size - offset` (remaining bits).
/// - `remaining_unit`: proven divisibility unit of remaining bits (`remaining % unit == 0`, >= 1).
/// - `offset_min` / `offset_max`: proven bounds on bit `offset` from match start.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BsCtxInfo {
    pub min_remaining: u64,
    pub max_remaining: Option<u64>,
    pub remaining_unit: u16,
    pub offset_min: u64,
    pub offset_max: Option<u64>,
}

impl BsCtxInfo {
    pub const ANY: Self = Self {
        min_remaining: 0,
        max_remaining: None,
        remaining_unit: 1,
        offset_min: 0,
        offset_max: None,
    };

    #[inline]
    pub const fn is_any(self) -> bool {
        self.min_remaining == 0
            && self.max_remaining.is_none()
            && self.remaining_unit <= 1
            && self.offset_min == 0
            && self.offset_max.is_none()
    }

    /// Context state right after `i_bs_start_match3` on a bitstring with `unit`.
    #[inline]
    pub const fn start(unit: u16) -> Self {
        Self {
            min_remaining: 0,
            max_remaining: None,
            remaining_unit: if unit == 0 { 1 } else { unit },
            offset_min: 0,
            offset_max: None,
        }
    }

    /// Updates state after `ensure_at_least(bits, unit)` succeeds.
    #[inline]
    pub const fn ensure_at_least(self, bits: u64, unit: u16) -> Self {
        let min_remaining = if bits > self.min_remaining {
            bits
        } else {
            self.min_remaining
        };
        let remaining_unit = if unit > 1 && bits.is_multiple_of(unit as u64) {
            lcm_u16(self.remaining_unit, unit)
        } else {
            self.remaining_unit
        };
        Self {
            min_remaining,
            remaining_unit,
            ..self
        }
    }

    /// Updates state after `ensure_exactly(bits)` or `bs_test_tail2(bits)` succeeds.
    #[inline]
    pub const fn ensure_exactly(self, bits: u64) -> Self {
        let min_remaining = if bits > self.min_remaining {
            bits
        } else {
            self.min_remaining
        };
        let max_remaining = match self.max_remaining {
            Some(m) if m < bits => Some(m),
            _ => Some(bits),
        };
        let remaining_unit = if bits.is_multiple_of(8) {
            lcm_u16(self.remaining_unit, 8)
        } else {
            self.remaining_unit
        };
        Self {
            min_remaining,
            max_remaining,
            remaining_unit,
            ..self
        }
    }

    /// Whether a check for `remaining >= bits && (remaining - bits) % unit == 0` is guaranteed
    /// to succeed without testing at runtime.
    #[inline]
    pub const fn can_satisfy(self, bits: u64, unit: u16) -> bool {
        if self.min_remaining < bits {
            return false;
        }
        if unit <= 1 {
            return true;
        }
        bits.is_multiple_of(unit as u64) && self.remaining_unit.is_multiple_of(unit)
    }

    /// Whether `ensure_exactly(bits)` is guaranteed to succeed.
    #[inline]
    pub const fn can_satisfy_exact(self, bits: u64) -> bool {
        self.min_remaining == bits && matches!(self.max_remaining, Some(m) if m == bits)
    }

    /// Advances the match context by a constant number of bits.
    #[inline]
    pub const fn advance_const(self, bits: u64) -> Self {
        let u = if self.remaining_unit == 0 {
            1
        } else {
            self.remaining_unit
        };
        let rem_mod = (bits % u as u64) as u16;
        let remaining_unit = if rem_mod == 0 { u } else { gcd_u16(u, rem_mod) };
        Self {
            min_remaining: self.min_remaining.saturating_sub(bits),
            max_remaining: match self.max_remaining {
                Some(m) => Some(m.saturating_sub(bits)),
                None => None,
            },
            remaining_unit,
            offset_min: self.offset_min.saturating_add(bits),
            offset_max: match self.offset_max {
                Some(m) => m.checked_add(bits),
                None => None,
            },
        }
    }

    /// Advances the match context by a dynamic bit count in `[min_bits, max_bits]` with `unit`.
    #[inline]
    pub const fn advance_dynamic(self, min_bits: u64, max_bits: Option<u64>, unit: u16) -> Self {
        let min_remaining = match max_bits {
            Some(mb) => self.min_remaining.saturating_sub(mb),
            None => 0,
        };
        let max_remaining = match self.max_remaining {
            Some(m) => Some(m.saturating_sub(min_bits)),
            None => None,
        };
        let u = if unit == 0 { 1 } else { unit };
        let remaining_unit = gcd_u16(self.remaining_unit, u);
        let offset_max = match (self.offset_max, max_bits) {
            (Some(a), Some(b)) => a.checked_add(b),
            _ => None,
        };
        Self {
            min_remaining,
            max_remaining,
            remaining_unit,
            offset_min: self.offset_min.saturating_add(min_bits),
            offset_max,
        }
    }

    /// Updates state after `bs_get_binary_all2` consumes the entire remainder.
    #[inline]
    pub const fn consumed_all(self) -> Self {
        Self {
            min_remaining: 0,
            max_remaining: Some(0),
            remaining_unit: 8,
            offset_min: self.offset_min,
            offset_max: None,
        }
    }

    /// Resets remaining bounds after `bs_set_position`.
    #[inline]
    pub const fn set_position(self, pos_min: Option<u64>, pos_max: Option<u64>) -> Self {
        Self {
            min_remaining: 0,
            max_remaining: None,
            remaining_unit: 1,
            offset_min: match pos_min {
                Some(p) => p,
                None => 0,
            },
            offset_max: pos_max,
        }
    }

    #[inline]
    pub const fn join(self, other: Self) -> Self {
        let min_remaining = if self.min_remaining < other.min_remaining {
            self.min_remaining
        } else {
            other.min_remaining
        };
        let max_remaining = match (self.max_remaining, other.max_remaining) {
            (Some(a), Some(b)) => Some(if a > b { a } else { b }),
            _ => None,
        };
        let offset_min = if self.offset_min < other.offset_min {
            self.offset_min
        } else {
            other.offset_min
        };
        let offset_max = match (self.offset_max, other.offset_max) {
            (Some(a), Some(b)) => Some(if a > b { a } else { b }),
            _ => None,
        };
        Self {
            min_remaining,
            max_remaining,
            remaining_unit: gcd_u16(self.remaining_unit, other.remaining_unit),
            offset_min,
            offset_max,
        }
    }

    #[inline]
    pub const fn widen(self, next: Self) -> Self {
        let min_remaining = if next.min_remaining < self.min_remaining {
            0
        } else {
            self.min_remaining
        };
        let max_remaining = match (self.max_remaining, next.max_remaining) {
            (Some(a), Some(b)) if b <= a => Some(a),
            _ => None,
        };
        let offset_min = if next.offset_min < self.offset_min {
            0
        } else {
            self.offset_min
        };
        let offset_max = match (self.offset_max, next.offset_max) {
            (Some(a), Some(b)) if b <= a => Some(a),
            _ => None,
        };
        Self {
            min_remaining,
            max_remaining,
            remaining_unit: gcd_u16(self.remaining_unit, next.remaining_unit),
            offset_min,
            offset_max,
        }
    }
}
