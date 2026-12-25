//! Bignum addition and subtraction: the digit-vector loops and the mixed small/big entry points.
//!
//! Port of erts/emulator/beam/big.c (`I_add`, `I_sub`, `D_add`, `D_sub`, `B_plus_minus`, `big_plus`, `big_minus`)
//! and erts/emulator/beam/erl_arith.c (`erts_mixed_plus`, `erts_unary_minus`), OTP-29.1.1.

use super::convert::to_double;
use super::{ArithError, ArithResult, NEG_BIG, POS_BIG};
use super::{
    Digits, FLOAT, Output, TAG_BOXED, TAG_IMMED1, big_norm, boxed_val, get_double,
    heap_frag_only_alloc, i_comp, i_comp_digits, integer_size, make_boxed, maybe_shrink,
    put_double, read, small_to_big, with_integer, with_pair, write,
};
use arinsal_term::{HeapAlloc, ProcessHeap, Term, exc};
use std::cmp::Ordering;

// Port of erts/emulator/beam/big.c (DSUMc), OTP-29.1.1.
#[inline(always)]
pub(super) fn dsum_c(x: u64, y: u64, carry: u64) -> (u64, u64) {
    let sum = x as u128 + y as u128 + carry as u128;
    (sum as u64, (sum >> 64) as u64)
}

// Port of erts/emulator/beam/big.c (DSUBb), OTP-29.1.1.
#[inline(always)]
pub(super) fn dsub_b(x: u64, y: u64, borrow: u64) -> (u64, u64) {
    let subtrahend = y.wrapping_add(borrow);
    let carry = u64::from(subtrahend < borrow);
    let difference = x.wrapping_sub(subtrahend);
    (difference, carry + u64::from(difference > x))
}

// Port of erts/emulator/beam/big.c (I_add), OTP-29.1.1.
fn i_add(x: &[u64], y: &[u64], output: &mut Output) -> usize {
    debug_assert!(x.len() >= y.len());
    let mut carry = 0;
    for (index, (&xd, &yd)) in x.iter().zip(y).enumerate() {
        let (sum, next) = dsum_c(xd, yd, carry);
        output.write(index, sum);
        carry = next;
    }
    for (offset, &digit) in x[y.len()..].iter().enumerate() {
        let (sum, next) = digit.overflowing_add(carry);
        output.write(y.len() + offset, sum);
        carry = u64::from(next);
    }
    if carry != 0 {
        output.write(x.len(), 1);
        x.len() + 1
    } else {
        x.len()
    }
}

// Port of erts/emulator/beam/big.c (D_add), OTP-29.1.1.
pub(super) fn d_add(x: &[u64], mut carry: u64, output: &mut Output) -> usize {
    for (index, &digit) in x.iter().enumerate() {
        let (sum, next) = digit.overflowing_add(carry);
        output.write(index, sum);
        carry = u64::from(next);
    }
    if carry != 0 {
        output.write(x.len(), 1);
        x.len() + 1
    } else {
        x.len()
    }
}

// Port of erts/emulator/beam/big.c (I_sub), OTP-29.1.1.
fn i_sub(x: &[u64], y: &[u64], output: &mut Output) -> usize {
    debug_assert!(i_comp(x, y) != Ordering::Less);
    let mut borrow = 0;
    for (index, (&xd, &yd)) in x.iter().zip(y).enumerate() {
        let (difference, next) = dsub_b(xd, yd, borrow);
        output.write(index, difference);
        borrow = next;
    }
    for (offset, &digit) in x[y.len()..].iter().enumerate() {
        let (difference, next) = digit.overflowing_sub(borrow);
        output.write(y.len() + offset, difference);
        borrow = u64::from(next);
    }
    let mut size = x.len();
    while size > 1 && output.read(size - 1) == 0 {
        size -= 1;
    }
    size
}

// Port of erts/emulator/beam/big.c (D_sub), OTP-29.1.1.
pub(super) fn d_sub(x: &[u64], mut borrow: u64, output: &mut Output) -> usize {
    for (index, &digit) in x.iter().enumerate() {
        let (difference, next) = digit.overflowing_sub(borrow);
        output.write(index, difference);
        borrow = u64::from(next);
    }
    let mut size = x.len();
    while size > 1 && output.read(size - 1) == 0 {
        size -= 1;
    }
    size
}

// Port of erts/emulator/beam/big.c (I_sub), OTP-29.1.1.
pub(super) fn i_sub_raw(x: Digits, y: Digits, r: *mut u64) -> usize {
    let mut borrow = 0;
    for i in 0..y.len {
        let (value, next) = dsub_b(x.get(i), y.get(i), borrow);
        write(r, i, value);
        borrow = next;
    }
    for i in y.len..x.len {
        let value = x.get(i).wrapping_sub(borrow);
        borrow = u64::from(value > x.get(i));
        write(r, i, value);
    }
    let mut size = x.len;
    while size > 1 && read(r, size - 1) == 0 {
        size -= 1;
    }
    size
}

// Port of erts/emulator/beam/big.c (I_add), OTP-29.1.1.
pub(super) fn i_add_raw(x: Digits, y: Digits, r: *mut u64) -> usize {
    let (x, y) = if x.len >= y.len { (x, y) } else { (y, x) };
    let mut carry = 0;
    for i in 0..y.len {
        let (value, next) = dsum_c(x.get(i), y.get(i), carry);
        write(r, i, value);
        carry = next;
    }
    for i in y.len..x.len {
        let (value, next) = x.get(i).overflowing_add(carry);
        write(r, i, value);
        carry = u64::from(next);
    }
    if carry != 0 {
        write(r, x.len, 1);
        x.len + 1
    } else {
        x.len
    }
}

// Port of erts/emulator/beam/big.c (B_plus_minus), OTP-29.1.1.
pub(in super::super) fn plus_minus<H: HeapAlloc + ?Sized>(
    x: Term,
    y: Term,
    subtract: bool,
    heap: &mut H,
) -> ArithResult {
    let (Some(xlen), Some(ylen)) = (integer_size(x), integer_size(y)) else {
        return Err(ArithError::Badarith);
    };
    let mut output = Output::allocate(heap, xlen.max(ylen).saturating_add(1))?;
    let size = with_pair(x, y, |xd, xs, yd, mut ys| {
        if subtract {
            ys = !ys;
        }
        if xs == ys {
            if xd.len() >= yd.len() {
                (i_add(xd, yd, &mut output), xs)
            } else {
                (i_add(yd, xd, &mut output), xs)
            }
        } else {
            match i_comp(xd, yd) {
                Ordering::Equal => (0, false),
                Ordering::Greater => (i_sub(xd, yd, &mut output), xs),
                Ordering::Less => (i_sub(yd, xd, &mut output), ys),
            }
        }
    });
    let Some(size) = size else {
        output.discard(heap);
        return Err(ArithError::Badarith);
    };
    output.finish(heap, size.0, size.1)
}

// Port of erts/emulator/beam/erl_arith.c:358-501 (erts_mixed_plus), OTP-29.1.1.
#[inline(always)]
pub(crate) fn mixed_plus(x: Term, y: Term, heap: &mut ProcessHeap) -> Term {
    'badarith: {
        let (a, b) = match x.tagged_word() & 3 {
            TAG_IMMED1 => {
                let Some(a) = x.as_small() else {
                    break 'badarith;
                };
                match y.tagged_word() & 3 {
                    TAG_IMMED1 => {
                        let Some(b) = y.as_small() else {
                            break 'badarith;
                        };
                        let sum = a + b;
                        if let Some(small) = Term::small(sum) {
                            return small;
                        }
                        let hp = heap_frag_only_alloc(heap, 2);
                        let [header, digit] = small_to_big(sum);
                        write(hp, 0, header);
                        write(hp, 1, digit);
                        return make_boxed(hp);
                    }
                    TAG_BOXED => {
                        let y_ptr = boxed_val(y);
                        match read(y_ptr, 0) & 63 {
                            POS_BIG | NEG_BIG => {
                                if a == 0 {
                                    return y;
                                }
                                let small = small_to_big(a);
                                return mixed_big_plus(small.as_ptr(), y_ptr, heap);
                            }
                            FLOAT => (a as f64, get_double(y_ptr)),
                            _ => break 'badarith,
                        }
                    }
                    _ => break 'badarith,
                }
            }
            TAG_BOXED => {
                let x_ptr = boxed_val(x);
                match read(x_ptr, 0) & 63 {
                    POS_BIG | NEG_BIG => match y.tagged_word() & 3 {
                        TAG_IMMED1 => {
                            let Some(b) = y.as_small() else {
                                break 'badarith;
                            };
                            if b == 0 {
                                return x;
                            }
                            let small = small_to_big(b);
                            return mixed_big_plus(x_ptr, small.as_ptr(), heap);
                        }
                        TAG_BOXED => {
                            let y_ptr = boxed_val(y);
                            match read(y_ptr, 0) & 63 {
                                POS_BIG | NEG_BIG => return mixed_big_plus(x_ptr, y_ptr, heap),
                                FLOAT => {
                                    let Some(a) = to_double(x) else {
                                        break 'badarith;
                                    };
                                    (a, get_double(y_ptr))
                                }
                                _ => break 'badarith,
                            }
                        }
                        _ => break 'badarith,
                    },
                    FLOAT => match y.tagged_word() & 3 {
                        TAG_IMMED1 => {
                            let Some(b) = y.as_small() else {
                                break 'badarith;
                            };
                            (get_double(x_ptr), b as f64)
                        }
                        TAG_BOXED => {
                            let y_ptr = boxed_val(y);
                            match read(y_ptr, 0) & 63 {
                                POS_BIG | NEG_BIG => {
                                    let a = get_double(x_ptr);
                                    let Some(b) = to_double(y) else {
                                        break 'badarith;
                                    };
                                    (a, b)
                                }
                                FLOAT => (get_double(x_ptr), get_double(y_ptr)),
                                _ => break 'badarith,
                            }
                        }
                        _ => break 'badarith,
                    },
                    _ => break 'badarith,
                }
            }
            _ => break 'badarith,
        };
        let sum = a + b;
        if sum.is_finite() {
            return put_double(heap, sum);
        }
    }
    heap.abi.exc.freason = exc::EXC_BADARITH;
    Term::NON_VALUE
}

// Port of erts/emulator/beam/erl_arith.c:432-445 (do_big) and big.c:3768 (big_plus),
// OTP-29.1.1.
fn mixed_big_plus(x: *const u64, y: *const u64, heap: &mut ProcessHeap) -> Term {
    let x_header = read(x, 0);
    let y_header = read(y, 0);
    let x = Digits {
        ptr: x.wrapping_add(1),
        len: (x_header >> 6) as usize,
    };
    let y = Digits {
        ptr: y.wrapping_add(1),
        len: (y_header >> 6) as usize,
    };
    let mut output = Output::allocate_fragment(heap, x.len.max(y.len) + 1);
    let (size, negative) = b_plus_minus_raw(
        x,
        x_header & 63 == NEG_BIG,
        y,
        y_header & 63 == NEG_BIG,
        &mut output,
    );
    let result = if size == 0 {
        Ok(Term::make_small(0))
    } else {
        big_norm(output.header, size, negative)
    };
    let words = output.capacity + 1;
    maybe_shrink(heap, output.header, result, words);
    crate::bump_reds_linear(heap, words);
    match result {
        Ok(term) => term,
        Err(_) => {
            heap.abi.exc.freason = exc::EXC_SYSTEM_LIMIT;
            Term::NON_VALUE
        }
    }
}

// Port of erts/emulator/beam/big.c (B_plus_minus), OTP-29.1.1.
pub(super) fn b_plus_minus_raw(
    x: Digits,
    x_negative: bool,
    y: Digits,
    y_negative: bool,
    output: &mut Output,
) -> (usize, bool) {
    if x_negative == y_negative {
        (i_add_raw(x, y, output.digits), x_negative)
    } else {
        match i_comp_digits(x, y) {
            Ordering::Equal => (0, false),
            Ordering::Greater => (i_sub_raw(x, y, output.digits), x_negative),
            Ordering::Less => (i_sub_raw(y, x, output.digits), y_negative),
        }
    }
}

// Port of erts/emulator/beam/erl_arith.c:542-550 (boxed unary minus), OTP-29.1.1.
pub(crate) fn unary_minus(x: Term, size: usize, p: &mut ProcessHeap) -> ArithResult {
    let mut output = Output::allocate_fragment(p, size);
    let zero = [0];
    let (size, negative) = with_integer(x, |digits, negative| {
        b_plus_minus_raw(
            Digits::from_slice(&zero),
            false,
            Digits::from_slice(digits),
            !negative,
            &mut output,
        )
    })
    .expect("erts_unary_minus passes a bignum");
    output.finish(p, size, negative)
}

// Port of erts/emulator/beam/big.c (big_plus_small), OTP-29.1.1.
pub(in super::super) fn plus_small<H: HeapAlloc + ?Sized>(
    x: Term,
    small: u64,
    heap: &mut H,
) -> ArithResult {
    let Some(len) = integer_size(x) else {
        return Err(ArithError::Badarith);
    };
    let mut output = Output::allocate(heap, len.saturating_add(1))?;
    let result = with_integer(x, |digits, sign| {
        if sign {
            (d_sub(digits, small, &mut output), true)
        } else {
            (d_add(digits, small, &mut output), false)
        }
    });
    let Some((size, negative)) = result else {
        output.discard(heap);
        return Err(ArithError::Badarith);
    };
    output.finish(heap, size, negative)
}
