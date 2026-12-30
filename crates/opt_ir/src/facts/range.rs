//! Inclusive integer interval arithmetic for [`super::TypeFact`].
// Anchor: `lib/compiler/src/beam_bounds.erl`, OTP-29.1.1.

use super::is_small_int;
use arinsal_term::{MAX_SMALL, MIN_SMALL};

/// Inclusive integer interval (`None` = unbounded `-inf` / `+inf`).
// Anchor: `lib/compiler/src/beam_bounds.erl`, OTP-29.1.1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct IntRange {
    pub min: Option<i64>,
    pub max: Option<i64>,
}

impl IntRange {
    /// Unbounded integer (`-inf..=+inf`).
    pub const ANY: Self = Self {
        min: None,
        max: None,
    };

    /// Full 64-bit small-integer range (`[MIN_SMALL, MAX_SMALL]`).
    pub const SMALL: Self = Self {
        min: Some(MIN_SMALL),
        max: Some(MAX_SMALL),
    };

    /// Exact singleton integer `[v, v]`.
    #[inline]
    pub const fn exact(v: i64) -> Self {
        Self {
            min: Some(v),
            max: Some(v),
        }
    }

    /// Inclusive bounded interval `[min, max]`, returning `None` if empty (`min > max`).
    #[inline]
    pub const fn new(min: Option<i64>, max: Option<i64>) -> Option<Self> {
        match (min, max) {
            (Some(lo), Some(hi)) if lo > hi => None,
            _ => Some(Self { min, max }),
        }
    }

    /// Whether every integer in this range fits in a tagged ERTS small integer.
    #[inline]
    pub const fn is_small(self) -> bool {
        match (self.min, self.max) {
            (Some(lo), Some(hi)) => is_small_int(lo) && is_small_int(hi),
            _ => false,
        }
    }

    /// Exact singleton value when `min == max == Some(v)`.
    #[inline]
    pub const fn singleton(self) -> Option<i64> {
        match (self.min, self.max) {
            (Some(lo), Some(hi)) if lo == hi => Some(lo),
            _ => None,
        }
    }

    /// Whether this range contains `v`.
    #[inline]
    pub const fn contains(self, v: i64) -> bool {
        let ge_min = match self.min {
            Some(lo) => v >= lo,
            None => true,
        };
        let le_max = match self.max {
            Some(hi) => v <= hi,
            None => true,
        };
        ge_min && le_max
    }

    /// Intersection (greatest lower bound); `None` when the ranges are disjoint.
    pub const fn meet(self, other: Self) -> Option<Self> {
        let min = match (self.min, other.min) {
            (Some(a), Some(b)) => Some(if a > b { a } else { b }),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        let max = match (self.max, other.max) {
            (Some(a), Some(b)) => Some(if a < b { a } else { b }),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        Self::new(min, max)
    }

    /// Convex hull (least upper bound).
    pub const fn join(self, other: Self) -> Self {
        let min = match (self.min, other.min) {
            (Some(a), Some(b)) => Some(if a < b { a } else { b }),
            _ => None,
        };
        let max = match (self.max, other.max) {
            (Some(a), Some(b)) => Some(if a > b { a } else { b }),
            _ => None,
        };
        Self { min, max }
    }

    /// Cousot-Cousot widening for loop fixpoint convergence: if an endpoint grows relative
    /// to `self`, drop that bound to infinity.
    pub const fn widen(self, next: Self) -> Self {
        let joined = self.join(next);
        let min = match (self.min, joined.min) {
            (Some(old), Some(cur)) if cur < old => None,
            (_, m) => m,
        };
        let max = match (self.max, joined.max) {
            (Some(old), Some(cur)) if cur > old => None,
            (_, m) => m,
        };
        Self { min, max }
    }

    /// Removes a single integer `v` when it sits at an endpoint; returns `None` if empty.
    pub const fn subtract_singleton(self, v: i64) -> Option<Self> {
        match (self.min, self.max) {
            (Some(lo), Some(hi)) if lo == v && hi == v => None,
            (Some(lo), max) if lo == v => Self::new(lo.checked_add(1), max),
            (min, Some(hi)) if hi == v => Self::new(min, hi.checked_sub(1)),
            _ => Some(self),
        }
    }

    /// Tight interval bounds for `self + other` (`beam_bounds:bounds('+', ...)`).
    pub fn bounds_add(self, other: Self) -> Self {
        let min = match (self.min, other.min) {
            (Some(a), Some(b)) => a.checked_add(b),
            _ => None,
        };
        let max = match (self.max, other.max) {
            (Some(a), Some(b)) => a.checked_add(b),
            _ => None,
        };
        Self { min, max }
    }

    /// Tight interval bounds for `self - other` (`beam_bounds:bounds('-', ...)`).
    pub fn bounds_sub(self, other: Self) -> Self {
        let min = match (self.min, other.max) {
            (Some(a), Some(b)) => a.checked_sub(b),
            _ => None,
        };
        let max = match (self.max, other.min) {
            (Some(a), Some(b)) => a.checked_sub(b),
            _ => None,
        };
        Self { min, max }
    }

    /// Tight interval bounds for `-self`.
    pub fn bounds_neg(self) -> Self {
        let min = self.max.and_then(i64::checked_neg);
        let max = self.min.and_then(i64::checked_neg);
        Self { min, max }
    }

    /// Tight interval bounds for `bnot self` (`-x - 1`).
    pub fn bnot(self) -> Self {
        let min = self.max.and_then(|b| b.checked_neg()?.checked_sub(1));
        let max = self.min.and_then(|a| a.checked_neg()?.checked_sub(1));
        Self { min, max }
    }

    /// Tight interval bounds for `self * other` (`beam_bounds:bounds('*', ...)`).
    pub fn bounds_mul(self, other: Self) -> Self {
        match (self.min, self.max, other.min, other.max) {
            (Some(a), Some(b), Some(c), Some(d)) => {
                let p1 = i128::from(a) * i128::from(c);
                let p2 = i128::from(a) * i128::from(d);
                let p3 = i128::from(b) * i128::from(c);
                let p4 = i128::from(b) * i128::from(d);
                let lo = p1.min(p2).min(p3).min(p4);
                let hi = p1.max(p2).max(p3).max(p4);
                Self {
                    min: i64::try_from(lo).ok(),
                    max: i64::try_from(hi).ok(),
                }
            }
            (Some(a), None, Some(c), None) if a >= 0 && c >= 0 => Self {
                min: a.checked_mul(c),
                max: None,
            },
            (Some(a), None, Some(c), Some(d)) if c >= 0 => {
                let lo = (i128::from(a) * i128::from(c)).min(i128::from(a) * i128::from(d));
                Self {
                    min: i64::try_from(lo).ok(),
                    max: None,
                }
            }
            (Some(c), Some(d), Some(a), None) if c >= 0 => {
                let lo = (i128::from(a) * i128::from(c)).min(i128::from(a) * i128::from(d));
                Self {
                    min: i64::try_from(lo).ok(),
                    max: None,
                }
            }
            _ => Self::ANY,
        }
    }

    /// Tight interval bounds for `self div other` (truncated toward zero; `other != 0`).
    pub fn int_div(self, other: Self) -> Self {
        match (self.min, self.max, other.min, other.max) {
            (Some(a), Some(b), Some(c), Some(d)) if c > 0 || d < 0 => {
                let q1 = i128::from(a) / i128::from(c);
                let q2 = i128::from(a) / i128::from(d);
                let q3 = i128::from(b) / i128::from(c);
                let q4 = i128::from(b) / i128::from(d);
                let lo = q1.min(q2).min(q3).min(q4);
                let hi = q1.max(q2).max(q3).max(q4);
                Self {
                    min: i64::try_from(lo).ok(),
                    max: i64::try_from(hi).ok(),
                }
            }
            (Some(a), Some(b), _, _) => {
                let m = i128::from(a).abs().max(i128::from(b).abs());
                Self {
                    min: i64::try_from(-m).ok(),
                    max: i64::try_from(m).ok(),
                }
            }
            _ => Self::ANY,
        }
    }

    /// Interval bounds for `self rem other`.
    ///
    /// Port of lib/compiler/src/beam_bounds.erl (rem_bounds), OTP-29.1.1: the magnitude is
    /// below the divisor's and the sign is the dividend's. Both of its rules apply at once
    /// here: the result also lies in the dividend's range extended to include zero.
    pub fn bounds_rem(self, other: Self) -> Self {
        let Some((c, d)) = other.min.zip(other.max) else {
            return Self::ANY;
        };
        let max_abs = i128::from(c).abs().max(i128::from(d).abs());
        if max_abs == 0 {
            return Self::ANY;
        }
        let bound = max_abs - 1;
        let lo = if self.min.is_some_and(|a| a >= 0) {
            0
        } else {
            -bound
        };
        let hi = if self.max.is_some_and(|b| b <= 0) {
            0
        } else {
            bound
        };
        // `inf_min(0, A)` and `inf_max(0, B)`: zero is a remainder of every dividend range.
        let lo = match self.min {
            Some(a) => lo.max(i128::from(a).min(0)),
            None => lo,
        };
        let hi = match self.max {
            Some(b) => hi.min(i128::from(b).max(0)),
            None => hi,
        };
        Self {
            min: i64::try_from(lo).ok(),
            max: i64::try_from(hi).ok(),
        }
    }

    /// Interval bounds for `self band other` (`beam_bounds:bounds('band', ...)`).
    pub fn band(self, other: Self) -> Self {
        match (self.min, self.max, other.min, other.max) {
            (Some(a), Some(b), Some(c), Some(d)) if a >= 0 && c >= 0 => {
                if a == b && c == d {
                    return Self::exact(a & c);
                }
                Self {
                    min: Some(0),
                    max: Some(b.min(d)),
                }
            }
            (_, _, Some(c), Some(d)) if c >= 0 => Self {
                min: Some(0),
                max: Some(d),
            },
            (Some(a), Some(b), _, _) if a >= 0 => Self {
                min: Some(0),
                max: Some(b),
            },
            _ => Self::ANY,
        }
    }

    /// Interval bounds for `self bor other` (`beam_bounds:bounds('bor', ...)`).
    pub fn bor(self, other: Self) -> Self {
        match (self.min, self.max, other.min, other.max) {
            (Some(a), Some(b), Some(c), Some(d)) if a >= 0 && c >= 0 => {
                if a == b && c == d {
                    return Self::exact(a | c);
                }
                let upper = next_pow2_mask((b as u64) | (d as u64));
                Self {
                    min: Some(a.max(c)),
                    max: i64::try_from(upper).ok(),
                }
            }
            _ => Self::ANY,
        }
    }

    /// Interval bounds for `self bxor other` (`beam_bounds:bounds('bxor', ...)`).
    pub fn bxor(self, other: Self) -> Self {
        match (self.min, self.max, other.min, other.max) {
            (Some(a), Some(b), Some(c), Some(d)) if a >= 0 && c >= 0 => {
                if a == b && c == d {
                    return Self::exact(a ^ c);
                }
                let upper = next_pow2_mask((b as u64) | (d as u64));
                Self {
                    min: Some(0),
                    max: i64::try_from(upper).ok(),
                }
            }
            _ => Self::ANY,
        }
    }

    /// Interval bounds for `self bsr other` (`beam_bounds:bounds('bsr', ...)`).
    pub fn bsr(self, other: Self) -> Self {
        let Some((c, d)) = other.min.zip(other.max) else {
            return Self::ANY;
        };
        if c < 0 {
            return Self::ANY;
        }
        let shift_r = |v: i64, s: i64| -> i64 {
            if s >= 64 {
                if v < 0 { -1 } else { 0 }
            } else {
                v >> (s as u32)
            }
        };
        let min = self.min.map(|a| shift_r(a, c).min(shift_r(a, d)));
        let max = self.max.map(|b| shift_r(b, c).max(shift_r(b, d)));
        Self { min, max }
    }

    /// Interval bounds for `self bsl other` (`beam_bounds:bounds('bsl', ...)`).
    pub fn bsl(self, other: Self) -> Self {
        let Some(c) = other.min.filter(|&c| c >= 0) else {
            return Self::ANY;
        };
        let shift_l = |v: i64, s: i64| -> Option<i64> {
            if v == 0 {
                return Some(0);
            }
            let s = u32::try_from(s).ok().filter(|&s| s < 64)?;
            i64::try_from(i128::from(v) << s).ok()
        };
        // A shift moves an integer away from zero, by the smallest count the least. A bound that
        // the largest count moves needs that count; one on the near side of zero holds without.
        let away = |v: i64| other.max.and_then(|d| shift_l(v, d));
        let near = |v: i64| shift_l(v, c).unwrap_or(v);
        Self {
            min: self
                .min
                .and_then(|a| if a >= 0 { Some(near(a)) } else { away(a) }),
            max: self
                .max
                .and_then(|b| if b <= 0 { Some(near(b)) } else { away(b) }),
        }
    }

    /// Tight interval bounds for `min(self, other)`.
    pub fn min_of(self, other: Self) -> Self {
        let min = match (self.min, other.min) {
            (Some(a), Some(b)) => Some(a.min(b)),
            _ => None,
        };
        let max = match (self.max, other.max) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        Self { min, max }
    }

    /// Tight interval bounds for `max(self, other)`.
    pub fn max_of(self, other: Self) -> Self {
        let min = match (self.min, other.min) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        let max = match (self.max, other.max) {
            (Some(a), Some(b)) => Some(a.max(b)),
            _ => None,
        };
        Self { min, max }
    }
}

/// Smallest all-ones bitmask `>= x` (e.g. `5 -> 7`, `0 -> 0`).
fn next_pow2_mask(x: u64) -> u64 {
    if x == 0 {
        0
    } else {
        u64::MAX >> x.leading_zeros()
    }
}

#[cfg(test)]
mod tests {
    use super::IntRange;

    /// `min..=max` for all `ends` and an unbounded side.
    fn ranges(ends: &[i64]) -> Vec<IntRange> {
        let ends: Vec<Option<i64>> = [None]
            .into_iter()
            .chain(ends.iter().copied().map(Some))
            .collect();
        let all = ends
            .iter()
            .flat_map(|&min| ends.iter().map(move |&max| (min, max)));
        all.filter_map(|(min, max)| IntRange::new(min, max))
            .collect()
    }

    /// Whether a result, a small integer or a large one, is in `r`.
    fn holds(r: IntRange, v: i128) -> bool {
        r.min.is_none_or(|lo| i128::from(lo) <= v) && r.max.is_none_or(|hi| v <= i128::from(hi))
    }

    /// `bsl`/`bsr` as BEAM computes them: a negative count shifts the other way. `None` when the
    /// result does not fit the test's integers.
    fn shift_left(x: i128, n: i128) -> Option<i128> {
        match u32::try_from(n) {
            Ok(n) if x == 0 || n < x.unsigned_abs().leading_zeros() => Some(x << n.min(127)),
            // No integer of the test has the room for a count above `u32` either.
            _ if n > 0 => (x == 0).then_some(0),
            _ => Some(x >> n.unsigned_abs().min(127)),
        }
    }

    type Binary = (
        &'static str,
        fn(IntRange, IntRange) -> IntRange,
        fn(i128, i128) -> Option<i128>,
    );

    const BINARY: [Binary; 12] = [
        ("+", IntRange::bounds_add, |x, y| Some(x + y)),
        ("-", IntRange::bounds_sub, |x, y| Some(x - y)),
        ("*", IntRange::bounds_mul, |x, y| Some(x * y)),
        ("div", IntRange::int_div, |x, y| (y != 0).then(|| x / y)),
        ("rem", IntRange::bounds_rem, |x, y| (y != 0).then(|| x % y)),
        ("band", IntRange::band, |x, y| Some(x & y)),
        ("bor", IntRange::bor, |x, y| Some(x | y)),
        ("bxor", IntRange::bxor, |x, y| Some(x ^ y)),
        ("bsl", IntRange::bsl, shift_left),
        ("bsr", IntRange::bsr, |x, y| shift_left(x, -y)),
        ("min", IntRange::min_of, |x, y| Some(x.min(y))),
        ("max", IntRange::max_of, |x, y| Some(x.max(y))),
    ];

    /// Every transfer function contains the result of every pair of members: a range that misses
    /// one makes the compiler fold a test that can go the other way.
    fn assert_sound(lefts: &[IntRange], rights: &[IntRange], members: &[i128]) {
        let of = |r: IntRange| members.iter().copied().filter(move |&v| holds(r, v));
        for (name, bounds, eval) in BINARY {
            for &l in lefts {
                for &r in rights {
                    let out = bounds(l, r);
                    for x in of(l) {
                        for v in of(r).filter_map(|y| eval(x, y)) {
                            assert!(holds(out, v), "{l:?} {name} {r:?} = {out:?} misses {v}");
                        }
                    }
                }
            }
        }
        for &r in lefts.iter().chain(rights) {
            for x in of(r) {
                assert!(holds(r.bounds_neg(), -x), "- {r:?} misses {x}");
                assert!(holds(r.bnot(), !x), "bnot {r:?} misses {x}");
            }
        }
    }

    /// A known positive integer shifted to the left by an unknown count stays at least itself: a
    /// `1 bsl N` is no zero divisor.
    #[test]
    fn a_shift_to_the_left_moves_away_from_zero() {
        let from = |min| IntRange {
            min: Some(min),
            max: None,
        };
        assert_eq!(IntRange::exact(1).bsl(from(0)), from(1));
        assert_eq!(IntRange::exact(3).bsl(from(2)), from(12));
        let below = IntRange {
            min: None,
            max: Some(-4),
        };
        assert_eq!(IntRange::exact(-1).bsl(from(2)), below);
        assert_eq!(IntRange::exact(1).bsl(from(-1)), IntRange::ANY);
    }

    /// All ranges with ends in -9..=9 or none: both signs, a power of two and the numbers beside
    /// it on each side of zero. An unbounded side has members past every end.
    #[test]
    fn bounds_of_small_ranges_contain_every_result() {
        let ends: Vec<i64> = (-9..=9).collect();
        let members: Vec<i128> = (-12..=12).chain([-33, -16, 16, 31]).collect();
        let ranges = ranges(&ends);
        assert_sound(&ranges, &ranges, &members);
    }

    /// Ranges that end where small integers, the bounds themselves and shift counts do.
    #[test]
    fn bounds_at_the_limits_contain_every_result() {
        let ends = [
            i64::MIN,
            i64::MIN + 1,
            -(1 << 60),
            -(1 << 59) - 1,
            -(1 << 59),
            -3,
            -1,
            0,
            1,
            5,
            (1 << 59) - 1,
            1 << 59,
            1 << 60,
            i64::MAX - 1,
            i64::MAX,
        ];
        let past = [-(1 << 63) - 5, -7, 4, 7, (1 << 58) + 3, (1 << 63) + 5];
        let members: Vec<i128> = ends.iter().map(|&e| e.into()).chain(past).collect();
        let wide = ranges(&ends);
        assert_sound(&wide, &wide, &members);

        let counts = [-64, -1, 0, 1, 4, 59, 60, 62, 63, 64, 100];
        let members: Vec<i128> = members
            .into_iter()
            .chain(counts.iter().map(|&n| n.into()))
            .chain([-200, 126, 200])
            .collect();
        assert_sound(&wide, &ranges(&counts), &members);
    }

    #[test]
    fn set_operations_keep_every_member() {
        let ends: Vec<i64> = (-5..=5).collect();
        let ranges = ranges(&ends);
        for &l in &ranges {
            for &r in &ranges {
                for v in -8..=8 {
                    let (in_l, in_r) = (holds(l, v), holds(r, v));
                    assert_eq!(
                        l.meet(r).is_some_and(|m| holds(m, v)),
                        in_l && in_r,
                        "{l:?} meet {r:?}: {v}"
                    );
                    if in_l || in_r {
                        assert!(holds(l.join(r), v), "{l:?} join {r:?} misses {v}");
                        assert!(holds(l.widen(r), v), "{l:?} widen {r:?} misses {v}");
                    }
                }
            }
            for gone in -6..=6 {
                for v in (-8..=8).filter(|&v| holds(l, v) && v != i128::from(gone)) {
                    assert!(
                        l.subtract_singleton(gone).is_some_and(|m| holds(m, v)),
                        "{l:?} without {gone} misses {v}"
                    );
                }
            }
        }
    }

    /// The cases `beam_bounds:rem_bounds/2` documents: zero is a remainder of every dividend
    /// range, and the sign is the dividend's.
    #[test]
    fn rem_bounds_keep_zero() {
        let rem = |l: IntRange, r: IntRange| l.bounds_rem(r);
        let at_least_one = IntRange {
            min: Some(1),
            max: None,
        };
        assert_eq!(
            rem(at_least_one, IntRange::exact(3)),
            IntRange {
                min: Some(0),
                max: Some(2)
            }
        );
        let five_to_ten = IntRange {
            min: Some(5),
            max: Some(10),
        };
        assert_eq!(
            rem(five_to_ten, IntRange::exact(3)),
            IntRange {
                min: Some(0),
                max: Some(2)
            }
        );
        let negative = IntRange {
            min: Some(-10),
            max: Some(-5),
        };
        assert_eq!(
            rem(negative, IntRange::exact(3)),
            IntRange {
                min: Some(-2),
                max: Some(0)
            }
        );
        let one_to_two = IntRange {
            min: Some(1),
            max: Some(2),
        };
        assert_eq!(
            rem(one_to_two, IntRange::exact(100)),
            IntRange {
                min: Some(0),
                max: Some(2)
            }
        );
    }
}
