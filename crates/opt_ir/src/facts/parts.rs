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
