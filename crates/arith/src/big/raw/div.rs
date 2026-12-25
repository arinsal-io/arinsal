//! Bignum division: single-digit, schoolbook (Knuth D) and recursive Burnikel-Ziegler, with quotient/remainder normalisation.
//!
//! Port of erts/emulator/beam/big.c (`D_div`, `I_div`, `big_div_rem`, the `bz_*` helpers), OTP-29.1.1.

use super::add_sub::dsub_b;
use super::bitwise::i_lshift_ptr;
use super::convert::ucompare;
use super::mul::i_operation_mul;
use super::to_text::TmpBuf;
use super::{ArithError, NEG_BIG, POS_BIG};
use super::{
    BIG_ARITY_MAX, Digits, TAG_BOXED, heap_frag_only_alloc, integer_size, read, with_pair, write,
};
use arinsal_term::{MAX_SMALL, ProcessHeap, Term};
use std::cmp::Ordering;

const BZ_DIV_THRESHOLD: usize = 8;

const BZ_DIV_QUOTIENT_THRESHOLD: usize = 64;

// Port of erts/emulator/beam/big.c (D_mulsub), OTP-29.1.1.
fn d_mulsub(
    x: *const u64,
    xl: usize,
    digit: u64,
    y: *const u64,
    yl: usize,
    result: *mut u64,
) -> usize {
    debug_assert!(xl == yl || xl == yl + 1);
    let mut carry = 0_u64;
    let mut borrow = 0_u64;
    for index in 0..yl {
        let product = digit as u128 * read(y, index) as u128 + carry as u128;
        carry = (product >> 64) as u64;
        let x_digit = read(x, index);
        let first = x_digit.wrapping_sub(product as u64);
        let borrow_a = u64::from(first > x_digit);
        let value = first.wrapping_sub(borrow);
        let borrow_b = u64::from(value > first);
        write(result, index, value);
        borrow = borrow_a + borrow_b;
    }
    if xl == yl {
        if carry != 0 || borrow != 0 {
            return 0;
        }
    } else {
        let x_digit = read(x, yl);
        let value = x_digit.wrapping_sub(carry).wrapping_sub(borrow);
        borrow = u64::from(value > x_digit);
        write(result, yl, value);
    }
    if borrow != 0 {
        return 0;
    }
    let mut size = xl;
    while size > 1 && read(result, size - 1) == 0 {
        size -= 1;
    }
    size
}

// Port of erts/emulator/beam/big.c:1102 (D_div), OTP-29.1.1.
pub(super) fn d_div(
    x: *const u64,
    xl: usize,
    divisor: u64,
    quotient: *mut u64,
    remainder: *mut u64,
) -> usize {
    let mut x_index = xl - 1;
    let mut rem = read(x, x_index);
    let mut size = xl;
    if divisor > rem {
        if xl == 1 {
            write(remainder, 0, rem);
            write(quotient, 0, 0);
            return 1;
        }
        size -= 1;
    }
    for q_index in (0..size).rev() {
        let low = if divisor > rem {
            x_index -= 1;
            read(x, x_index)
        } else {
            std::mem::take(&mut rem)
        };
        let numerator = (u128::from(rem) << 64) | u128::from(low);
        let digit = (numerator / u128::from(divisor)) as u64;
        rem = low.wrapping_sub(divisor.wrapping_mul(digit));
        write(quotient, q_index, digit);
    }
    write(remainder, 0, rem);
    size
}

// Port of erts/emulator/beam/big.c (I_comp), OTP-29.1.1.
fn compare_ptr(x: *const u64, xl: usize, y: *const u64, yl: usize) -> Ordering {
    match xl.cmp(&yl) {
        Ordering::Equal => (0..xl)
            .rev()
            .map(|i| read(x, i).cmp(&read(y, i)))
            .find(|order| *order != Ordering::Equal)
            .unwrap_or(Ordering::Equal),
        order => order,
    }
}

// Port of erts/emulator/beam/big.c (I_sub), OTP-29.1.1.
pub(super) fn i_sub_ptr(
    x: *const u64,
    xl: usize,
    y: *const u64,
    yl: usize,
    result: *mut u64,
) -> usize {
    debug_assert!(compare_ptr(x, xl, y, yl) != Ordering::Less);
    let mut borrow = 0_u64;
    for index in 0..yl {
        let (value, next) = dsub_b(read(x, index), read(y, index), borrow);
        write(result, index, value);
        borrow = next;
    }
    for index in yl..xl {
        let x_digit = read(x, index);
        let value = x_digit.wrapping_sub(borrow);
        borrow = u64::from(value > x_digit);
        write(result, index, value);
    }
    let mut size = xl;
    while size > 1 && read(result, size - 1) == 0 {
        size -= 1;
    }
    size
}

// Port of erts/emulator/beam/big.c (D_sub), OTP-29.1.1.
fn d_sub_ptr(x: *const u64, xl: usize, digit: u64, result: *mut u64) -> usize {
    let mut borrow = digit;
    for index in 0..xl {
        let x_digit = read(x, index);
        let value = x_digit.wrapping_sub(borrow);
        borrow = u64::from(value > x_digit);
        write(result, index, value);
    }
    let mut size = xl;
    while size > 1 && read(result, size - 1) == 0 {
        size -= 1;
    }
    size
}

// Port of erts/emulator/beam/big.c (Z_sub), OTP-29.1.1.
fn z_sub_ptr(y: *const u64, yl: usize, result: *mut u64) -> usize {
    let mut borrow = 0_u64;
    for index in 0..yl {
        let digit = read(y, index);
        let (value, next) = dsub_b(0, digit, borrow);
        write(result, index, value);
        borrow = next;
    }
    let mut size = yl;
    while size > 1 && read(result, size - 1) == 0 {
        size -= 1;
    }
    size
}

// Port of erts/emulator/beam/big.c (I_div), OTP-29.1.1.
fn i_div(
    x: *const u64,
    xl: usize,
    y: *const u64,
    yl: usize,
    q: *mut u64,
    r: *mut u64,
    remainder_size: &mut usize,
) -> usize {
    if x != r.cast_const() {
        for i in 0..xl {
            write(r, i, read(x, i));
        }
    }
    // SAFETY: the quotient and dividend regions have at least xl+1 and xl words respectively.
    let mut rp = unsafe { r.add(xl - yl) };
    // SAFETY: the quotient allocation has xl-yl+1 words.
    let mut qp = unsafe { q.add(xl - yl) };
    let mut quotient_size = 0;
    let mut r_size = xl;
    let divisor_high = read(y, yl - 1);
    let divisor_next = read(y, yl - 2);
    for i in 0..(xl - yl + 1) {
        write(q, i, 0);
    }
    let first_high = read(rp, yl - 1);
    let first_next = read(rp, yl - 2);
    if divisor_high < first_high || divisor_high == first_high && divisor_next <= first_next {
        quotient_size = 1;
    }
    let mut remainder_negative = false;
    while compare_ptr(r, r_size, y, yl) != Ordering::Less {
        let mut numerator_size = yl;
        let high = read(rp, yl - 1);
        let next = read(rp, yl - 2);
        let quotient_digit = if divisor_high < high {
            let numerator = (high as u128) << 64 | next as u128;
            (numerator / (((divisor_high as u128) << 64) | divisor_next as u128)) as u64
        } else if divisor_high > high {
            let numerator = (high as u128) << 64 | next as u128;
            let digit = (numerator / divisor_high as u128) as u64;
            numerator_size += 1;
            // SAFETY: `rp` and `qp` are moved within the caller-reserved x and q spans.
            unsafe {
                rp = rp.sub(1);
                qp = qp.sub(1);
            }
            quotient_size += 1;
            digit
        } else if divisor_next <= next {
            1
        } else {
            numerator_size += 1;
            // SAFETY: `rp` and `qp` are moved within the caller-reserved x and q spans.
            unsafe {
                rp = rp.sub(1);
                qp = qp.sub(1);
            }
            quotient_size += 1;
            u64::MAX
        };
        quotient_size = if remainder_negative {
            d_sub_ptr(qp, quotient_size.max(1), quotient_digit, qp)
        } else {
            let mut carry = quotient_digit;
            let mut index = 0;
            while carry != 0 {
                let (sum, next) = read(qp, index).overflowing_add(carry);
                write(qp, index, sum);
                carry = u64::from(next);
                index += 1;
            }
            quotient_size.max(index)
        };
        let reduced = d_mulsub(rp, numerator_size, quotient_digit, y, yl, rp);
        let normalized_size = if reduced == 0 {
            let difference_size = z_sub_ptr(r, r_size, r);
            if numerator_size > r_size - difference_size {
                numerator_size - (r_size - difference_size)
            } else {
                1
            }
        } else {
            reduced
        };
        if reduced == 0 {
            remainder_negative = !remainder_negative;
        }
        let normalized_size = if normalized_size == 1 && read(rp, 0) == 0 {
            0
        } else {
            normalized_size
        };
        let adjust = yl - normalized_size;
        // SAFETY: the loop's normalized remainder and quotient ranges remain within their reserved spans.
        unsafe {
            rp = rp.sub(adjust);
            qp = qp.sub(adjust);
        }
        r_size -= numerator_size - normalized_size;
        quotient_size += adjust;
    }
    if qp as usize >= q as usize {
        quotient_size += (qp as usize - q as usize) / std::mem::size_of::<u64>();
    } else {
        quotient_size -= (q as usize - qp as usize) / std::mem::size_of::<u64>();
    }
    if r_size == 0 {
        r_size = 1;
    }
    while r_size > 1 && read(r, r_size - 1) == 0 {
        r_size -= 1;
    }
    if remainder_negative && (r_size > 1 || read(r, 0) != 0) {
        r_size = i_sub_ptr(y, yl, r, r_size, r);
        quotient_size = d_sub_ptr(q, quotient_size, 1, q);
    }
    *remainder_size = r_size;
    quotient_size
}

fn fixed_compare(x: *const u64, y: *const u64, len: usize) -> Ordering {
    compare_ptr(x, len, y, len)
}

fn fixed_add(x: *const u64, y: *const u64, result: *mut u64, len: usize) -> u64 {
    let mut carry = 0_u64;
    for i in 0..len {
        let (sum, c1) = read(x, i).overflowing_add(carry);
        let (sum, c2) = sum.overflowing_add(read(y, i));
        write(result, i, sum);
        carry = u64::from(c1) + u64::from(c2);
    }
    carry
}

fn fixed_subtract(x: *const u64, y: *const u64, result: *mut u64, len: usize) -> u64 {
    let mut borrow = 0_u64;
    for i in 0..len {
        let (difference, next) = dsub_b(read(x, i), read(y, i), borrow);
        write(result, i, difference);
        borrow = next;
    }
    borrow
}

fn bz_scratch_size_2n_1n(n: usize) -> usize {
    if n < BZ_DIV_THRESHOLD {
        n + 2 + 2 * n
    } else {
        6 * n + bz_scratch_size_2n_1n(n / 2)
    }
}

// Port of erts/emulator/beam/big.c (bz_div_2n_1n), OTP-29.1.1.
fn bz_div_2n_1n(
    value: *mut u64,
    divisor: *const u64,
    n: usize,
    quotient: *mut u64,
    remainder: *mut u64,
    scratch: *mut u64,
) {
    if n < BZ_DIV_THRESHOLD || n & 1 != 0 {
        let qbuf = scratch;
        // SAFETY: scratch has n+1 quotient words followed by 2n remainder words.
        let rbuf = unsafe { scratch.add(n + 1) };
        let mut rsize = 0;
        let qsize = i_div(value, 2 * n, divisor, n, qbuf, rbuf, &mut rsize).min(n);
        for i in 0..qsize {
            write(quotient, i, read(qbuf, i));
        }
        for i in qsize..n {
            write(quotient, i, 0);
        }
        for i in 0..rsize.min(n) {
            write(remainder, i, read(rbuf, i));
        }
        for i in rsize.min(n)..n {
            write(remainder, i, 0);
        }
        return;
    }
    let half = n / 2;
    let r1 = scratch;
    // SAFETY: the recursive scratch starts after its n-word R1 temporary.
    let sub = unsafe { scratch.add(n) };
    // SAFETY: all offsets are within the 2n value and n-word quotient reservations.
    unsafe {
        bz_div_3n_2n(value.add(half), divisor, half, quotient.add(half), r1, sub);
        for i in 0..n {
            value.add(half + i).write(r1.add(i).read());
        }
        bz_div_3n_2n(value, divisor, half, quotient, remainder, sub);
    }
}

// Port of erts/emulator/beam/big.c (bz_div_3n_2n), OTP-29.1.1.
fn bz_div_3n_2n(
    value: *mut u64,
    divisor: *const u64,
    n: usize,
    quotient: *mut u64,
    remainder: *mut u64,
    scratch: *mut u64,
) {
    // SAFETY: the recursion contracts give value=3n, divisor=2n, quotient=n, remainder=2n.
    let (a1, a2, a3, b1, b2, product, sub) = unsafe {
        (
            value.add(2 * n),
            value.add(n),
            value,
            divisor.add(n),
            divisor,
            scratch,
            scratch.add(2 * n),
        )
    };
    let mut quotient_overflow = false;
    if fixed_compare(a1, b1, n) == Ordering::Less {
        // SAFETY: [a1|a2], quotient and remainder slices have the recursive 2n/1n sizes.
        unsafe {
            bz_div_2n_1n(a2, b1, n, quotient, remainder.add(n), sub);
        }
    } else {
        for i in 0..n {
            write(quotient, i, u64::MAX);
        }
        // SAFETY: the remainder scratch is 2n words and this call writes n words at offset n.
        quotient_overflow = fixed_add(a2, b1, unsafe { remainder.add(n) }, n) != 0;
    }
    let mut qlen = n;
    while qlen > 1 && read(quotient, qlen - 1) == 0 {
        qlen -= 1;
    }
    let mut b2len = n;
    while b2len > 1 && read(b2, b2len - 1) == 0 {
        b2len -= 1;
    }
    let product_len = i_operation_mul(
        Digits {
            ptr: quotient,
            len: qlen,
        },
        Digits {
            ptr: b2,
            len: b2len,
        },
        product,
    );
    for i in product_len..2 * n {
        write(product, i, 0);
    }
    for i in 0..n {
        write(remainder, i, read(a3, i));
    }
    let borrow = fixed_subtract(remainder, product, remainder, 2 * n);
    let mut borrow = if quotient_overflow && borrow != 0 {
        0
    } else {
        borrow
    };
    while borrow != 0 {
        let mut i = 0;
        loop {
            let digit = read(quotient, i);
            if digit != 0 {
                write(quotient, i, digit - 1);
                break;
            }
            write(quotient, i, u64::MAX);
            i += 1;
        }
        let carry = fixed_add(remainder, divisor, remainder, 2 * n);
        if carry != 0 {
            borrow -= 1;
        }
    }
    debug_assert!(!quotient_overflow);
}

// Port of erts/emulator/beam/big.c (I_div_bz), OTP-29.1.1.
fn i_div_bz(
    x: *const u64,
    xl: usize,
    y: *const u64,
    yl: usize,
    quotient: *mut u64,
    remainder: *mut u64,
    remainder_size: &mut usize,
) -> usize {
    let mut n = 1;
    while n < yl {
        n *= 2;
    }
    let top = read(y, yl - 1);
    let shift = top.leading_zeros() as usize;
    let shift_total = (n - yl) * 64 + shift;
    let mut ynorm = TmpBuf::filled(n + 2, 0_u64);
    let ynorm_ptr = ynorm.as_mut_ptr();
    let ysize = i_lshift_ptr(y, yl, shift_total as i64, false, ynorm_ptr).min(n);
    for i in ysize..n {
        write(ynorm_ptr, i, 0);
    }
    let padded_x = xl + shift_total.div_ceil(64);
    let k = padded_x.div_ceil(n);
    let capacity = (k + 1) * n + 4;
    let mut xnorm = TmpBuf::filled(capacity, 0_u64);
    let xnorm_ptr = xnorm.as_mut_ptr();
    i_lshift_ptr(x, xl, shift_total as i64, false, xnorm_ptr);
    let mut qbuf = TmpBuf::filled(k * n + 1, 0_u64);
    let qbuf_ptr = qbuf.as_mut_ptr();
    let mut scratch = TmpBuf::filled(bz_scratch_size_2n_1n(n), 0_u64);
    let scratch_ptr = scratch.as_mut_ptr();
    let mut temp = TmpBuf::filled(2 * n, 0_u64);
    let temp_ptr = temp.as_mut_ptr();
    // SAFETY: xnorm reserves (k+1)*n+4 words; the running remainder is its top n-word slot.
    let rem_slot = unsafe { xnorm_ptr.add(k * n) };
    for chunk in (0..k).rev() {
        for i in 0..n {
            write(temp_ptr, i, read(xnorm_ptr, chunk * n + i));
            write(temp_ptr, n + i, read(rem_slot, i));
        }
        // SAFETY: each quotient chunk has n words in qbuf, and temp reserves 2n.
        unsafe {
            bz_div_2n_1n(
                temp_ptr,
                ynorm_ptr,
                n,
                qbuf_ptr.add(chunk * n),
                rem_slot,
                scratch_ptr,
            );
        }
    }
    let mut qsize = k * n;
    while qsize > 1 && read(qbuf_ptr, qsize - 1) == 0 {
        qsize -= 1;
    }
    qsize = qsize.min(xl - yl + 1);
    for i in 0..qsize {
        write(quotient, i, read(qbuf_ptr, i));
    }
    let mut rsize = i_lshift_ptr(rem_slot, n, -(shift_total as i64), false, remainder);
    while rsize > 1 && read(remainder, rsize - 1) == 0 {
        rsize -= 1;
    }
    *remainder_size = rsize.max(1);
    qsize
}

// Port of erts/emulator/beam/big.c (I_div_dispatch), OTP-29.1.1.
pub(super) fn i_div_dispatch(
    x: *const u64,
    xl: usize,
    y: *const u64,
    yl: usize,
    q: *mut u64,
    r: *mut u64,
    rsize: &mut usize,
) -> usize {
    if yl >= BZ_DIV_THRESHOLD && (xl >= 2 * yl || xl - yl > BZ_DIV_QUOTIENT_THRESHOLD) {
        i_div_bz(x, xl, y, yl, q, r, rsize)
    } else {
        i_div(x, xl, y, yl, q, r, rsize)
    }
}

// Port of erts/emulator/beam/erl_arith.c:1172 (erts_int_div_rem) and big.c (big_div_rem), OTP-29.1.1.
pub(in super::super) fn div_rem(
    x: Term,
    y: Term,
    heap: &mut ProcessHeap,
) -> Result<(Term, Term), ArithError> {
    let (Some(xlen), Some(ylen)) = (integer_size(x), integer_size(y)) else {
        return Err(ArithError::Badarith);
    };
    if y == Term::make_small(0) {
        return Err(ArithError::Badarith);
    }
    if let Some(value) = x.as_small()
        && value != arinsal_term::MIN_SMALL
        && y.is_big()
    {
        return Ok((Term::make_small(0), x));
    }
    let ordering = ucompare(x, y).ok_or(ArithError::Badarith)?;
    if ordering == Ordering::Less {
        return Ok((Term::small(0).unwrap(), x));
    }
    let (xnegative, ynegative) = (
        x.as_small()
            .map(|v| v < 0)
            .unwrap_or_else(|| x.is_negative_bignum()),
        y.as_small()
            .map(|v| v < 0)
            .unwrap_or_else(|| y.is_negative_bignum()),
    );
    if ordering == Ordering::Equal {
        return Ok((
            Term::small(if xnegative == ynegative { 1 } else { -1 }).unwrap(),
            Term::small(0).unwrap(),
        ));
    }
    let qcapacity = xlen - ylen + 1;
    let rcapacity = xlen;
    let qwords = qcapacity + 1;
    let rwords = rcapacity + 1;
    let total = qwords + rwords;
    let start = heap_frag_only_alloc(heap, total);
    crate::bump_reds_quadratic(heap, qcapacity, ylen);
    // Port of erts_int_div_rem's adjacent BIG_NEED_SIZE reservations and big_div_rem's
    // quotient/remainder output areas. `big_norm` later writes either header in place.
    let rheader = start.wrapping_add(qwords);
    let qdigits = start.wrapping_add(1);
    let rdigits = rheader.wrapping_add(1);
    let mut qsize = 0;
    let mut rsize = 0;
    let divided = with_pair(x, y, |xd, _, yd, _| {
        if yd.len() == 1 {
            qsize = d_div(xd.as_ptr(), xd.len(), yd[0], qdigits, rdigits);
            rsize = 1;
        } else {
            qsize = i_div_dispatch(
                xd.as_ptr(),
                xd.len(),
                yd.as_ptr(),
                yd.len(),
                qdigits,
                rdigits,
                &mut rsize,
            );
        }
    });
    if divided.is_none() {
        heap.hrelease(start.wrapping_add(total), start);
        return Err(ArithError::Badarith);
    }
    let (quotient, quotient_used) =
        match normalize_div_result(start, qdigits, qcapacity, qsize, xnegative != ynegative) {
            Ok(result) => result,
            Err(error) => {
                heap.hrelease(start.wrapping_add(total), start);
                return Err(error);
            }
        };
    let (remainder, remainder_used) =
        match normalize_div_result(rheader, rdigits, rcapacity, rsize, xnegative) {
            Ok((term, used)) => (term, used),
            Err(error) => {
                heap.hrelease(start.wrapping_add(total), start);
                return Err(error);
            }
        };
    if remainder_used == 0 {
        heap.hrelease(start.wrapping_add(total), start.wrapping_add(quotient_used));
    } else {
        heap.hrelease(
            start.wrapping_add(total),
            rheader.wrapping_add(remainder_used),
        );
        // Port of erts_int_div_rem's div_rem_shrink filler: a positive bignum object covers
        // the unused quotient reservation so the following remainder remains contiguous.
        if quotient_used < qwords {
            let filler_words = qwords - quotient_used - 1;
            write(start, quotient_used, ((filler_words as u64) << 6) | POS_BIG);
        }
    }
    Ok((quotient, remainder))
}

// Port of erts/emulator/beam/big.c (big_norm), OTP-29.1.1.
fn normalize_div_result(
    header: *mut u64,
    digits: *mut u64,
    capacity: usize,
    mut size: usize,
    negative: bool,
) -> Result<(Term, usize), ArithError> {
    if size == 0 {
        return Ok((Term::small(0).unwrap(), 0));
    }
    debug_assert!(size <= capacity);
    while size > 1 && read(digits, size - 1) == 0 {
        size -= 1;
    }
    let low = read(digits, 0);
    if size == 1
        && (if negative {
            low <= MAX_SMALL as u64 + 1
        } else {
            low <= MAX_SMALL as u64
        })
    {
        let value = if negative { -(low as i64) } else { low as i64 };
        return Ok((Term::small(value).unwrap(), 0));
    }
    if size > BIG_ARITY_MAX {
        return Err(ArithError::SystemLimit);
    }
    let word = ((size as u64) << 6) | if negative { NEG_BIG } else { POS_BIG };
    // SAFETY: `header` and its `size` digit words are within the combined HAlloc reservation.
    unsafe { header.write(word) };
    // SAFETY: the normalized header points at the live result area.
    let term = unsafe { Term::from_raw_bits(header as usize as u64 | TAG_BOXED) };
    Ok((term, size + 1))
}
