//! OTP 29 arithmetic over small integers, bignums, and floats.
// Port of erts/emulator/beam/erl_arith.c, OTP-29.1.1.

#![deny(unsafe_code)]
#[cfg(test)]
use arinsal_term_test_symbols as _;

pub mod big;

use arinsal_term::{HeapAlloc, MAX_SMALL, MIN_SMALL, Term, TermBuilder, TermError};
use std::sync::Arc;

#[cfg(test)]
use arinsal_term_test_symbols as _;

/// An arithmetic exception or a request to collect garbage and retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArithError {
    /// `error:badarith`.
    Badarith,
    /// `error:badarg`.
    Badarg,
    /// `error:system_limit`.
    SystemLimit,
    /// Retry with at least this many free heap words.
    HeapFull { need_words: usize },
}

/// Result of an arithmetic BIF.
pub type ArithResult = Result<Term, ArithError>;

/// Estimate OTP's reduction charge for a bignum arithmetic operation.
///
/// Port of `bump_reds_linear` and `bump_reds_quadratic` in `erl_arith.c`, plus `BUMP_REDS` in
/// `bif.h` and the bignum arithmetic instruction in `arith_instrs.tab`, OTP-29.1.1. `args` must
/// be the operation's original integer operands.
pub fn reduction_charge(operation: &str, args: &[Term]) -> u32 {
    const WORDS_PER_REDUCTION: usize = 16;
    const MAX_REDUCTIONS: usize = 4_000;
    let words = |term: Term| {
        term.as_small()
            .map(|_| 1)
            .or_else(|| term.bignum_digit_count())
    };
    let linear = |size: usize| {
        if size >= MAX_REDUCTIONS * WORDS_PER_REDUCTION {
            MAX_REDUCTIONS as u32
        } else {
            (size / WORDS_PER_REDUCTION + 1) as u32
        }
    };
    let quadratic = |left: usize, right: usize| {
        if left >= MAX_REDUCTIONS * WORDS_PER_REDUCTION
            || right >= MAX_REDUCTIONS * WORDS_PER_REDUCTION
        {
            MAX_REDUCTIONS as u32
        } else {
            (left.saturating_mul(right) / WORDS_PER_REDUCTION + 1) as u32
        }
    };
    let (Some(&left), right) = (args.first(), args.get(1)) else {
        return 0;
    };
    let Some(left_words) = words(left) else {
        return 0;
    };
    let Some(right) = right.copied() else {
        return match operation {
            "bnot" if left.bignum_digit_count().is_some() => linear(left_words + 2),
            "-" if left.bignum_digit_count().is_some() => linear(left_words),
            _ => 0,
        };
    };
    let Some(right_words) = words(right) else {
        return 0;
    };
    let has_bignum = left.bignum_digit_count().is_some() || right.bignum_digit_count().is_some();
    if matches!(operation, "bsl" | "bsr") {
        let Some(count) = right.as_small() else {
            return if left.as_small() == Some(0) {
                0
            } else {
                MAX_REDUCTIONS as u32
            };
        };
        if count == 0 || left.as_small() == Some(0) {
            return 0;
        }
        let shift_left = (count >= 0) == (operation == "bsl");
        let amount = count.unsigned_abs().min(usize::MAX as u64) as usize;
        let result_words = if shift_left {
            left_words.saturating_add(amount / 64)
        } else if left.bignum_digit_count().is_some() {
            left_words.saturating_sub(amount / 64).max(3)
        } else {
            return 0;
        };
        return linear(result_words + 2);
    }
    if !has_bignum {
        return 0;
    }
    match operation {
        "+" if left.as_small() == Some(0) || right.as_small() == Some(0) => 0,
        "+" => linear(left_words.max(right_words) + 2),
        "-" if right.as_small() == Some(0) => 0,
        "-" => linear(left_words.max(right_words) + 1),
        "*" if matches!(left.as_small(), Some(0 | 1))
            || matches!(right.as_small(), Some(0 | 1)) =>
        {
            0
        }
        "*" if left.as_small() == Some(0) || right.as_small() == Some(0) => 0,
        "*" => quadratic(left_words, right_words),
        "band" | "bor" | "bxor" => linear(left_words.max(right_words) + 2),
        "div" | "rem" => {
            // Port of erts/emulator/beam/erl_arith.c:1208-1213 (big_ucomp branch), OTP-29.1.1.
            if arinsal_term::integer_magnitude_cmp(left, right) != Some(std::cmp::Ordering::Greater)
            {
                0
            } else {
                quadratic(left_words.saturating_sub(right_words) + 1, right_words)
            }
        }
        _ => 0,
    }
}

/// Estimate OTP's reduction charge for the multiplication fast path.
///
/// Port of `bump_reds_quadratic` in `erts/emulator/beam/erl_arith.c`, OTP-29.1.1. The direct
/// form keeps the operand sizes gathered once, as `erts_mixed_times` does before `big_times`.
pub fn mul_reduction_charge(left: Term, right: Term) -> u32 {
    let left_small = left.as_small();
    let right_small = right.as_small();
    if matches!(left_small, Some(0 | 1)) || matches!(right_small, Some(0 | 1)) {
        return 0;
    }

    let left_words = left_small.map(|_| 1).or_else(|| left.bignum_digit_count());
    let right_words = right_small
        .map(|_| 1)
        .or_else(|| right.bignum_digit_count());
    let (Some(left_words), Some(right_words)) = (left_words, right_words) else {
        return 0;
    };
    if left_small.is_some() && right_small.is_some() {
        return 0;
    }

    mul_reduction_charge_words(left_words, right_words)
}

/// Charge `bump_reds_quadratic` from sizes already gathered by the multiply dispatch.
///
/// Port of `bump_reds_quadratic` in `erts/emulator/beam/erl_arith.c:74-84`, OTP-29.1.1.
#[inline(always)]
pub fn mul_reduction_charge_words(left_words: usize, right_words: usize) -> u32 {
    const MAX_REDUCTIONS: u32 = 4_000;
    const MAX_SIZE: usize = 4_000 * 16;
    if left_words >= MAX_SIZE || right_words >= MAX_SIZE {
        MAX_REDUCTIONS
    } else {
        (left_words * right_words / 16 + 1) as u32
    }
}

/// The integer multiply/add path's quadratic reduction charge, including zero and unit factors.
// Port of erts/emulator/beam/erl_arith.c:991 (`erts_mul_add`), OTP-29.1.1.
pub fn mul_add_reduction_charge(left: Term, right: Term) -> u32 {
    let (Some(left_words), Some(right_words)) = (integer_words(left), integer_words(right)) else {
        return 0;
    };
    mul_reduction_charge_words(left_words, right_words)
}

fn integer_words(term: Term) -> Option<usize> {
    term.as_small()
        .map(|_| 1)
        .or_else(|| term.bignum_digit_count())
}

/// Divide two integers in one quotient/remainder pass and report its erts reduction charge.
// Port of `erts_int_div_rem` in erts/emulator/beam/erl_arith.c, OTP-29.1.1.
pub fn integer_div_rem<H: HeapAlloc + ?Sized>(
    a: Term,
    b: Term,
    heap: &mut H,
) -> (Result<(Term, Term), ArithError>, u32) {
    let charge = int_div_rem_reduction_charge(a, b);
    let result = big::div_rem(a, b, heap);
    (result, charge)
}

/// Estimate `bump_reds_quadratic` for the fused integer quotient/remainder operation.
// Port of the estimate in erts/emulator/beam/erl_arith.c:1208-1213, OTP-29.1.1.
pub fn int_div_rem_reduction_charge(a: Term, b: Term) -> u32 {
    let (Some(left_words), Some(right_words)) = (integer_words(a), integer_words(b)) else {
        return 0;
    };
    if arinsal_term::integer_magnitude_cmp(a, b) != Some(std::cmp::Ordering::Greater) {
        return 0;
    }
    mul_reduction_charge_words(left_words.saturating_sub(right_words) + 1, right_words)
}

/// `A * B + C` for three integers, with one `HeapFragOnlyAlloc` result reservation.
// Port of erts/emulator/beam/erl_arith.c:919-1013 (`erts_mul_add`) and
// erts/emulator/beam/big.c:3854-3879 (`big_mul_add`), OTP-29.1.1.
pub fn integer_mul_add<H: HeapAlloc + ?Sized>(
    a: Term,
    b: Term,
    c: Term,
    heap: &mut H,
) -> ArithResult {
    big::mul_add(a, b, c, heap)
}

// TermBuilder is sized; this proxy preserves the frozen ?Sized heap API.
struct HeapProxy<'a, H: HeapAlloc + ?Sized>(&'a mut H);
impl<H: HeapAlloc + ?Sized> HeapAlloc for HeapProxy<'_, H> {
    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        self.0.alloc(words)
    }
    fn alloc_halloc(&mut self, words: usize) -> Option<*mut u64> {
        self.0.alloc_halloc(words)
    }
    fn alloc_halloc_with_extra(&mut self, words: usize, extra: usize) -> Option<*mut u64> {
        self.0.alloc_halloc_with_extra(words, extra)
    }
    fn alloc_with_extra(&mut self, words: usize, extra: usize) -> Option<*mut u64> {
        self.0.alloc_with_extra(words, extra)
    }
    fn alloc_fragment_only(&mut self, words: usize) -> Option<*mut u64> {
        self.0.alloc_fragment_only(words)
    }
    #[inline(always)]
    fn shrink_fragment_tail(&mut self, start: *mut u64, allocated: usize, used: usize) {
        self.0.shrink_fragment_tail(start, allocated, used)
    }
    fn words_left(&self) -> Option<usize> {
        self.0.words_left()
    }
    fn retain_binary(&mut self, binary: Arc<arinsal_term::RefcBinary>) {
        self.0.retain_binary(binary)
    }
    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        writable: bool,
        overhead_words: u64,
        owner: Option<arinsal_term::OwnedBinaryRef>,
    ) {
        self.0
            .link_bin_ref(bin_ref, writable, overhead_words, owner)
    }
    fn add_bin_vheap(&mut self, words: u64) {
        self.0.add_bin_vheap(words)
    }
    fn retain_writable_binary(&mut self, binary: Arc<arinsal_term::WritableBinary>) {
        self.0.retain_writable_binary(binary)
    }
    fn retain_writable_binary_with_apparent_size(
        &mut self,
        binary: Arc<arinsal_term::WritableBinary>,
        apparent_size_bits: usize,
    ) {
        self.0
            .retain_writable_binary_with_apparent_size(binary, apparent_size_bits)
    }
    fn update_writable_binary_overhead(
        &mut self,
        source: Term,
        old_size_bits: usize,
        new_size_bits: usize,
    ) {
        self.0
            .update_writable_binary_overhead(source, old_size_bits, new_size_bits)
    }
    fn supports_writable_binary(&self) -> bool {
        self.0.supports_writable_binary()
    }
    fn link_external_binary(
        &mut self,
        bin_ref: *mut u64,
        binary: Arc<arinsal_term::ExternalBinary>,
    ) {
        self.0.link_external_binary(bin_ref, binary)
    }
    fn supports_external_binary(&self) -> bool {
        self.0.supports_external_binary()
    }
    fn link_node(&mut self, thing: *mut u64, node: arinsal_term::Node) {
        self.0.link_node(thing, node)
    }
    fn link_magic_ref(&mut self, thing: *mut u64, owner: arinsal_term::MagicBin) {
        self.0.link_magic_ref(thing, owner)
    }
    fn supports_magic(&self) -> bool {
        self.0.supports_magic()
    }
    fn release(&mut self, end: *mut u64, start: *mut u64) {
        self.0.release(end, start)
    }
}

fn construction_error(error: TermError) -> ArithError {
    match error {
        TermError::SystemLimit => ArithError::SystemLimit,
        TermError::BadArg | TermError::Unsupported(_) => ArithError::Badarg,
        _ => ArithError::SystemLimit,
    }
}
fn floating<H: HeapAlloc + ?Sized>(value: f64, heap: &mut H) -> ArithResult {
    if !value.is_finite() {
        return Err(ArithError::Badarith);
    }
    TermBuilder::new(&mut HeapProxy(heap))
        .float(value)
        .map_err(construction_error)
}
fn is_integer(term: Term) -> bool {
    term.as_small().is_some() || term.bignum_digit_count().is_some()
}
fn as_float(term: Term) -> Option<f64> {
    term.float_value()
}
fn number_float(term: Term) -> Result<f64, ArithError> {
    if let Some(f) = as_float(term) {
        return Ok(f);
    }
    if let Some(value) = term.as_small() {
        return Ok(value as f64);
    }
    // Port of erts/emulator/beam/big.c:2412-2525 (big_to_double), OTP-29.1.1.
    big::to_double(term).ok_or(ArithError::Badarith)
}

/// Convert an Erlang integer or float to a finite `f64` using OTP arithmetic rules.
pub fn number_to_f64(term: Term) -> Result<f64, ArithError> {
    number_float(term)
}

fn float_binary<H: HeapAlloc + ?Sized>(
    a: Term,
    b: Term,
    heap: &mut H,
    float_op: impl FnOnce(f64, f64) -> f64,
) -> ArithResult {
    if as_float(a).is_some() || as_float(b).is_some() {
        floating(float_op(number_float(a)?, number_float(b)?), heap)
    } else {
        Err(ArithError::Badarith)
    }
}
fn is_nonnegative_integer(term: Term) -> bool {
    term.as_small().is_some_and(|value| value >= 0)
        || term.as_small().is_none()
            && term.bignum_digit_count().is_some()
            && !term.is_negative_bignum()
}
/// `A + B`.
pub fn add<H: HeapAlloc + ?Sized>(a: Term, b: Term, heap: &mut H) -> ArithResult {
    if let (Some(x), Some(y)) = (a.as_small(), b.as_small()) {
        if let Some(value) = x.checked_add(y)
            && let Some(term) = Term::small(value)
        {
            return Ok(term);
        }
        return big::add(a, b, heap);
    }
    // erts_mixed_plus applies zero identities only after tag dispatch accepts integers.
    if a.as_small() == Some(0) && is_integer(b) {
        return Ok(b);
    }
    if b.as_small() == Some(0) && is_integer(a) {
        return Ok(a);
    }
    if let Some(k) = b.as_small().filter(|value| *value >= 0)
        && is_nonnegative_integer(a)
    {
        return big::plus_small(a, k as u64, heap);
    }
    if let Some(k) = a.as_small().filter(|value| *value >= 0)
        && is_nonnegative_integer(b)
    {
        return big::plus_small(b, k as u64, heap);
    }
    if is_integer(a) && is_integer(b) {
        return big::add(a, b, heap);
    }
    // Port of erts/emulator/beam/erl_arith.c:358 (erts_mixed_plus), OTP-29.1.1.
    float_binary(a, b, heap, |x, y| x + y)
}
/// `A - B`.
pub fn sub<H: HeapAlloc + ?Sized>(a: Term, b: Term, heap: &mut H) -> ArithResult {
    if let (Some(x), Some(y)) = (a.as_small(), b.as_small()) {
        if let Some(value) = x.checked_sub(y)
            && let Some(term) = Term::small(value)
        {
            return Ok(term);
        }
        return big::sub(a, b, heap);
    }
    // erts_mixed_minus reaches its zero identity only for integer operands.
    if b.as_small() == Some(0) && is_integer(a) {
        return Ok(a);
    }
    if is_integer(a) && is_integer(b) {
        return big::sub(a, b, heap);
    }
    // Port of erts/emulator/beam/erl_arith.c:571 (erts_mixed_minus), OTP-29.1.1.
    float_binary(a, b, heap, |x, y| x - y)
}
/// `A * B`.
pub fn mul<H: HeapAlloc + ?Sized>(a: Term, b: Term, heap: &mut H) -> ArithResult {
    mul_with_charge(a, b, heap).0
}

/// Multiply and return the effort charge from the sizes used by tag dispatch.
///
/// Port of `erts_mixed_times` and `bump_reds_quadratic` in `erl_arith.c`, OTP-29.1.1.
#[inline(always)]
pub fn mul_with_charge<H: HeapAlloc + ?Sized>(
    a: Term,
    b: Term,
    heap: &mut H,
) -> (ArithResult, u32) {
    let a_small = a.as_small();
    let b_small = b.as_small();
    if as_float(a).is_some() || as_float(b).is_some() {
        return (float_binary(a, b, heap, |x, y| x * y), 0);
    }
    if !is_integer(a) || !is_integer(b) {
        return (Err(ArithError::Badarith), 0);
    }
    if a_small == Some(0) || b_small == Some(0) {
        return (Ok(Term::small(0).unwrap()), 0);
    }
    if a_small == Some(1) {
        return (Ok(b), 0);
    }
    if b_small == Some(1) {
        return (Ok(a), 0);
    }
    let left_size = integer_words(a).unwrap_or(1);
    let right_size = integer_words(b).unwrap_or(1);
    let charge = if a_small.is_some() && b_small.is_some() {
        0
    } else {
        mul_reduction_charge_words(left_size, right_size)
    };
    (big::mul(a, b, heap), charge)
}
/// `A / B`, always a float.
pub fn fdiv<H: HeapAlloc + ?Sized>(a: Term, b: Term, heap: &mut H) -> ArithResult {
    // Port of erts/emulator/beam/erl_arith.c:1015 (erts_mixed_div), OTP-29.1.1.
    floating(number_float(a)? / number_float(b)?, heap)
}
/// `A div B`, truncated toward zero.
pub fn int_div<H: HeapAlloc + ?Sized>(a: Term, b: Term, heap: &mut H) -> ArithResult {
    if !is_integer(a) || !is_integer(b) {
        return Err(ArithError::Badarith);
    }
    // Port of erts/emulator/beam/erl_arith.c:122 (div_2), OTP-29.1.1.
    big::div_rem(a, b, heap).map(|(quotient, _)| quotient)
}
/// `A rem B`, with the dividend's sign.
pub fn rem<H: HeapAlloc + ?Sized>(a: Term, b: Term, heap: &mut H) -> ArithResult {
    if !is_integer(a) || !is_integer(b) {
        return Err(ArithError::Badarith);
    }
    // Port of erts/emulator/beam/erl_arith.c:145 (rem_2), OTP-29.1.1.
    big::div_rem(a, b, heap).map(|(_, remainder)| remainder)
}
/// `A band B`.
pub fn band<H: HeapAlloc + ?Sized>(a: Term, b: Term, heap: &mut H) -> ArithResult {
    if let (Some(x), Some(y)) = (a.as_small(), b.as_small()) {
        return Ok(Term::small(x & y).unwrap());
    }
    big::band(a, b, heap)
}
/// `A bor B`.
pub fn bor<H: HeapAlloc + ?Sized>(a: Term, b: Term, heap: &mut H) -> ArithResult {
    if let (Some(x), Some(y)) = (a.as_small(), b.as_small()) {
        return Ok(Term::small(x | y).unwrap());
    }
    big::bor(a, b, heap)
}
/// `A bxor B`.
pub fn bxor<H: HeapAlloc + ?Sized>(a: Term, b: Term, heap: &mut H) -> ArithResult {
    if let (Some(x), Some(y)) = (a.as_small(), b.as_small()) {
        return Ok(Term::small(x ^ y).unwrap());
    }
    big::bxor(a, b, heap)
}
fn shift<H: HeapAlloc + ?Sized>(a: Term, b: Term, heap: &mut H, right: bool) -> ArithResult {
    if !is_integer(a) || !is_integer(b) {
        return Err(ArithError::Badarith);
    }
    // Port of erts/emulator/beam/erl_arith.c (erts_shift), OTP-29.1.1.
    let mut count = if let Some(value) = b.as_small() {
        if right {
            value.checked_neg().unwrap_or(i64::MAX)
        } else {
            value
        }
    } else if right {
        if b.is_negative_bignum() {
            MAX_SMALL
        } else {
            MIN_SMALL
        }
    } else if b.is_negative_bignum() {
        MIN_SMALL
    } else {
        if a.as_small() == Some(0) {
            return Ok(a);
        }
        return Err(ArithError::SystemLimit);
    };
    if right && b.as_small().is_none() {
        count = if b.is_negative_bignum() {
            MAX_SMALL
        } else {
            MIN_SMALL
        };
    }
    if let Some(value) = a.as_small() {
        if count == 0 || value == 0 {
            return Ok(a);
        }
        if count < 0 {
            let amount = count.unsigned_abs();
            if amount >= 59 {
                return Ok(Term::small(if value < 0 { -1 } else { 0 }).unwrap());
            }
            return Ok(Term::small(value >> amount).unwrap());
        }
        if count < 59 {
            let shifted = (value as i128) << count;
            if let Ok(shifted) = i64::try_from(shifted)
                && let Some(term) = Term::small(shifted)
            {
                return Ok(term);
            }
        }
    } else if count == 0 {
        return Ok(a);
    }
    if count == i64::MIN {
        return Err(ArithError::SystemLimit);
    }
    let result = big::lshift(a, count, heap)?;
    Ok(result)
}
/// `A bsl B`.
pub fn bsl<H: HeapAlloc + ?Sized>(a: Term, b: Term, heap: &mut H) -> ArithResult {
    shift(a, b, heap, false)
}
/// `A bsr B`.
pub fn bsr<H: HeapAlloc + ?Sized>(a: Term, b: Term, heap: &mut H) -> ArithResult {
    shift(a, b, heap, true)
}
/// Unary minus.
pub fn neg<H: HeapAlloc + ?Sized>(a: Term, heap: &mut H) -> ArithResult {
    if let Some(v) = as_float(a) {
        return floating(-v, heap);
    }
    if let Some(value) = a.as_small() {
        let negative = value.wrapping_neg();
        if let Some(term) = Term::small(negative) {
            return Ok(term);
        }
        return big::from_i64(negative, heap);
    }
    if a.bignum_digit_count().is_some() {
        return big::copy_sign(a, !a.is_negative_bignum(), heap);
    }
    Err(ArithError::Badarith)
}
/// Unary plus.
pub fn plus<H: HeapAlloc + ?Sized>(a: Term, _heap: &mut H) -> ArithResult {
    if is_integer(a) || as_float(a).is_some() {
        Ok(a)
    } else {
        Err(ArithError::Badarith)
    }
}
/// Absolute value.
pub fn abs<H: HeapAlloc + ?Sized>(a: Term, heap: &mut H) -> ArithResult {
    // Port of erts/emulator/beam/erl_bif_guard.c:57 (abs_1), OTP-29.1.1.
    if let Some(v) = as_float(a) {
        return if v.is_sign_negative() {
            floating(v.abs(), heap)
        } else {
            Ok(a)
        };
    }
    if let Some(value) = a.as_small() {
        if value >= 0 {
            return Ok(a);
        }
        let magnitude = value.wrapping_neg();
        if let Some(term) = Term::small(magnitude) {
            return Ok(term);
        }
        return big::from_i64(magnitude, heap);
    }
    if a.bignum_digit_count().is_some() {
        if a.is_negative_bignum() {
            big::copy_sign(a, false, heap)
        } else {
            Ok(a)
        }
    } else {
        Err(ArithError::Badarg)
    }
}
/// Bitwise complement.
pub fn bnot<H: HeapAlloc + ?Sized>(a: Term, heap: &mut H) -> ArithResult {
    if let Some(value) = a.as_small() {
        return Ok(Term::small(!value).unwrap());
    }
    big::bnot(a, heap)
}
/// `float(A)`.
pub fn to_float<H: HeapAlloc + ?Sized>(a: Term, heap: &mut H) -> ArithResult {
    // Port of erts/emulator/beam/erl_bif_guard.c:107 (float_1), OTP-29.1.1.
    if as_float(a).is_some() {
        return Ok(a);
    }
    floating(number_float(a).map_err(|_| ArithError::Badarg)?, heap)
}
fn float_integer<H: HeapAlloc + ?Sized>(
    a: Term,
    heap: &mut H,
    op: impl FnOnce(f64) -> f64,
) -> ArithResult {
    if is_integer(a) {
        return Ok(a);
    }
    let v = op(as_float(a).ok_or(ArithError::Badarg)?);
    big::from_double(v, heap)
}
/// `trunc(A)`.
pub fn trunc<H: HeapAlloc + ?Sized>(a: Term, heap: &mut H) -> ArithResult {
    float_integer(a, heap, f64::trunc)
}
/// `round(A)`, ties away from zero.
pub fn round<H: HeapAlloc + ?Sized>(a: Term, heap: &mut H) -> ArithResult {
    float_integer(a, heap, f64::round)
}
/// `ceil(A)`.
pub fn ceil<H: HeapAlloc + ?Sized>(a: Term, heap: &mut H) -> ArithResult {
    float_integer(a, heap, f64::ceil)
}
/// `floor(A)`.
pub fn floor<H: HeapAlloc + ?Sized>(a: Term, heap: &mut H) -> ArithResult {
    float_integer(a, heap, f64::floor)
}
fn base_value(base: Term) -> Result<u32, ArithError> {
    base.as_small()
        .filter(|b| (2..=36).contains(b))
        .map(|b| b as u32)
        .ok_or(ArithError::Badarg)
}
fn text(int: Term, base: Term) -> Result<String, ArithError> {
    let radix = base_value(base)?;
    if let Some(value) = int.as_small() {
        let mut buffer = [0_u8; 128];
        return Ok(String::from_utf8(format_small(value, radix, &mut buffer).to_vec()).unwrap());
    }
    big::to_string(int, radix as usize).ok_or(ArithError::Badarg)
}
/// `integer_to_list(Int, Base)`.
pub fn integer_to_list<H: HeapAlloc + ?Sized>(int: Term, base: Term, heap: &mut H) -> ArithResult {
    integer_to_list_radix(int, base_value(base)?, heap)
}

fn integer_to_list_radix<H: HeapAlloc + ?Sized>(int: Term, base: u32, heap: &mut H) -> ArithResult {
    // Port of erts/emulator/beam/bif.c:3266-3308 (integer_to_list) and
    // utils.c:2994-3055 (Sint_to_buf, buf_to_intlist), OTP-29.1.1.
    if let Some(value) = int.as_small() {
        let mut buf = [0_u8; 128];
        let digits = format_small(value, base, &mut buf);
        return ascii_to_list(digits, heap);
    }

    if !is_integer(int) {
        return Err(ArithError::Badarg);
    }
    big::to_list(int, base as usize, heap)
}

fn ascii_to_list<H: HeapAlloc + ?Sized>(bytes: &[u8], heap: &mut H) -> ArithResult {
    big::ascii_to_list(bytes, heap)
}
/// `integer_to_binary(Int, Base)`.
pub fn integer_to_binary<H: HeapAlloc + ?Sized>(
    int: Term,
    base: Term,
    heap: &mut H,
) -> ArithResult {
    // Port of erts/emulator/beam/binary.c:80-116 (integer_to_binary), OTP-29.1.1.
    // A small uses a stack buffer (`Sint_to_buf` into `char s[128]`), then
    // `erts_new_binary_from_data`. A bignum still goes through a digit string.
    let radix = base_value(base)?;
    if let Some(value) = int.as_small() {
        let mut buf = [0_u8; 128];
        let digits = format_small(value, radix, &mut buf);
        return TermBuilder::new(&mut HeapProxy(heap))
            .binary(digits)
            .map_err(construction_error);
    }
    let s = text(int, base)?;
    TermBuilder::new(&mut HeapProxy(heap))
        .binary(s.as_bytes())
        .map_err(construction_error)
}

/// Decimal or other-base digits of a small, written into `buf` from the end.
// Port of erts/emulator/beam/utils.c:2994-3035 (`Sint_to_buf`), OTP-29.1.1.
fn format_small(value: i64, base: u32, buf: &mut [u8; 128]) -> &[u8] {
    const DIGITS: &[u8; 36] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let mut index = buf.len();
    let mut magnitude = value;
    let mut negative = false;
    if magnitude == 0 {
        index -= 1;
        buf[index] = b'0';
    } else if magnitude < 0 {
        negative = true;
        magnitude = -magnitude;
    }
    while magnitude != 0 {
        index -= 1;
        let digit = (magnitude % i64::from(base)) as usize;
        buf[index] = DIGITS[digit];
        magnitude /= i64::from(base);
    }
    if negative {
        index -= 1;
        buf[index] = b'-';
    }
    &buf[index..]
}
/// `list_to_integer(List, Base)`.
pub fn list_to_integer<H: HeapAlloc + ?Sized>(list: Term, base: Term, heap: &mut H) -> ArithResult {
    let radix = base_value(base)?;
    big::parse_bytes(&list_bytes(list)?, radix as usize, heap)
}
fn list_bytes(list: Term) -> Result<Vec<u8>, ArithError> {
    if list == Term::NIL {
        return Ok(Vec::new());
    }
    let mut bytes = Vec::new();
    let mut cursor = list;
    loop {
        let Ok(cons) = arinsal_term::raw::Cons::try_from(cursor) else {
            return Err(ArithError::Badarg);
        };
        let (head, tail) = cons.pair();
        let value = head.as_small().ok_or(ArithError::Badarg)?;
        bytes.push(u8::try_from(value).map_err(|_| ArithError::Badarg)?);
        cursor = tail;
        if cursor == Term::NIL {
            return Ok(bytes);
        }
    }
}
/// `binary_to_integer(Bin, Base)`.
pub fn binary_to_integer<H: HeapAlloc + ?Sized>(
    bin: Term,
    base: Term,
    heap: &mut H,
) -> ArithResult {
    let radix = base_value(base)?;
    let Some(view) = arinsal_term::raw::bif_arg_binary_ref(bin) else {
        return Err(ArithError::Badarg);
    };
    if !view.bit_len().is_multiple_of(8) {
        return Err(ArithError::Badarg);
    }
    let length = view.bit_len() / 8;
    let start = view.start_bit();
    if start.is_multiple_of(8) {
        let start = start / 8;
        big::parse_bytes(&view.bytes()[start..start + length], radix as usize, heap)
    } else {
        let mut aligned = Vec::with_capacity(length);
        for index in 0..length {
            let bit = start + index * 8;
            let first = view.bytes()[bit / 8];
            let next = view.bytes().get(bit / 8 + 1).copied().unwrap_or(0);
            aligned.push((first << (bit % 8)) | (next >> (8 - bit % 8)));
        }
        big::parse_bytes(&aligned, radix as usize, heap)
    }
}

/// `integer_to_list(Int)` in decimal.
pub fn integer_to_list_decimal<H: HeapAlloc + ?Sized>(int: Term, heap: &mut H) -> ArithResult {
    integer_to_list_radix(int, 10, heap)
}
/// `integer_to_binary(Int)` in decimal.
pub fn integer_to_binary_decimal<H: HeapAlloc + ?Sized>(int: Term, heap: &mut H) -> ArithResult {
    // Port of erts/emulator/beam/binary.c:80-99 (`integer_to_binary`'s small decimal path),
    // OTP-29.1.1. The /1 BIF supplies base 10 directly rather than decoding a base argument.
    if let Some(value) = int.as_small() {
        let mut buf = [0_u8; 128];
        let digits = format_small(value, 10, &mut buf);
        return TermBuilder::new(&mut HeapProxy(heap))
            .binary(digits)
            .map_err(construction_error);
    }
    integer_to_binary(int, Term::small(10).unwrap(), heap)
}
/// `list_to_integer(List)` in decimal.
pub fn list_to_integer_decimal<H: HeapAlloc + ?Sized>(list: Term, heap: &mut H) -> ArithResult {
    list_to_integer(list, Term::small(10).unwrap(), heap)
}
/// `binary_to_integer(Bin)` in decimal.
pub fn binary_to_integer_decimal<H: HeapAlloc + ?Sized>(bin: Term, heap: &mut H) -> ArithResult {
    binary_to_integer(bin, Term::small(10).unwrap(), heap)
}

#[cfg(test)]
mod arithmetic_reduction_tests {
    use super::reduction_charge;
    use arinsal_term::{Term, VecHeap};

    #[test]
    fn arith_red_max_bignum_division_uses_the_context_cap() {
        let value = vec![u64::MAX; 65_535];
        let mut heap = VecHeap::new();
        let left = super::big::from_digits(&value, false, &mut heap).unwrap();
        let right = Term::small(7).unwrap();
        assert_eq!(left.bignum_digit_count(), Some(65_535));
        assert_eq!(reduction_charge("div", &[left, right]), 4_000);
    }
}
