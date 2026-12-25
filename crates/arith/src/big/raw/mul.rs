//! Bignum multiplication: schoolbook, squaring, Karatsuba, and the mixed small/big entry points.
//!
//! Port of erts/emulator/beam/big.c (`I_mul`, `I_sqr`, `I_mul_karatsuba`, `big_times`, `big_mul_add`)
//! and erts/emulator/beam/erl_arith.c (`erts_mixed_times`), OTP-29.1.1.

use super::add_sub::b_plus_minus_raw;
use super::add_sub::dsum_c;
use super::add_sub::i_add_raw;
use super::add_sub::i_sub_raw;
use super::convert::to_double;
use super::{ArithError, ArithResult, NEG_BIG, POS_BIG};
use super::{
    Digits, FLOAT, Output, TAG_BOXED, TAG_IMMED1, big_norm, boxed_val, get_double,
    heap_frag_only_alloc, i_comp_digits, integer_size, make_boxed, put_double, read, small_to_big,
    with_integer, write,
};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_term::{HeapAlloc, MAX_SMALL, ProcessHeap, Term};
use std::cmp::Ordering;

const KARATSUBA_THRESHOLD: usize = 16;

// Port of erts/emulator/beam/big.c:1018 (D_mul), OTP-29.1.1.
// Keep one digit kernel shared by the boxed multiply and multiply-add paths.
#[inline(never)]
fn d_mul(x: Digits, digit: u64, output: *mut u64) -> usize {
    if digit == 0 {
        write(output, 0, 0);
        return 1;
    }
    if digit == 1 {
        if x.ptr != output.cast_const() {
            // SAFETY: the source has x.len initialized digits and the result has room for all of them.
            unsafe { std::ptr::copy(x.ptr, output, x.len) };
        }
        return x.len;
    }
    let mut carry = 0;
    if digit == 2 {
        for index in 0..x.len {
            let value = x.get(index);
            let (product, next) = dsum_c(value, value, carry);
            write(output, index, product);
            carry = next;
        }
    } else {
        for index in 0..x.len {
            let product = digit as u128 * x.get(index) as u128 + carry as u128;
            write(output, index, product as u64);
            carry = (product >> 64) as u64;
        }
    }
    if carry != 0 {
        write(output, x.len, carry);
        x.len + 1
    } else {
        x.len
    }
}

// Port of erts/emulator/beam/big.c (I_mul), OTP-29.1.1.
fn i_mul(x: Digits, y: Digits, output: *mut u64) -> usize {
    debug_assert!(x.len >= y.len);
    for index in 0..x.len {
        write(output, index, 0);
    }
    let mut last = 0;
    for xi in 0..x.len {
        let digit = x.get(xi);
        let mut carry_product = 0;
        let mut carry_sum = 0;
        let mut at = xi;
        match digit {
            0 => at += y.len,
            1 => {
                for yi in 0..y.len {
                    let (product, next) = dsum_c(y.get(yi), read(output, at), carry_sum);
                    write(output, at, product);
                    at += 1;
                    carry_sum = next;
                }
            }
            2 => {
                for yi in 0..y.len {
                    let digit = y.get(yi);
                    let (double, next_product) = dsum_c(digit, digit, carry_product);
                    let (product, next_sum) = dsum_c(double, read(output, at), carry_sum);
                    write(output, at, product);
                    at += 1;
                    carry_product = next_product;
                    carry_sum = next_sum;
                }
            }
            _ => {
                for yi in 0..y.len {
                    let partial = digit as u128 * y.get(yi) as u128 + carry_product as u128;
                    carry_product = (partial >> 64) as u64;
                    let (product, next_sum) = dsum_c(partial as u64, read(output, at), carry_sum);
                    write(output, at, product);
                    at += 1;
                    carry_sum = next_sum;
                }
            }
        }
        write(output, at, carry_sum + carry_product);
        last = at;
    }
    let size = x.len + y.len - 1;
    if read(output, last) == 0 {
        size
    } else {
        size + 1
    }
}

// Port of erts/emulator/beam/big.c (I_sqr), OTP-29.1.1.
fn i_sqr(x: Digits, output: *mut u64) -> usize {
    let mut remaining = x.len;
    let mut input = 0;
    let mut offset = 0;
    let mut last = 0;
    for index in 0..=x.len {
        write(output, index, 0);
    }
    while remaining != 0 {
        remaining -= 1;
        let mut cross = remaining;
        let digit = x.get(input);
        input += 1;
        last = offset;
        if digit == 0 {
            last += cross + 1;
            if remaining != 0 {
                last += 1;
                write(output, last, 0);
                offset += 2;
            }
        } else {
            let square = digit as u128 * digit as u128;
            let low = square as u64;
            let mut carry0 = 0;
            let mut carry1 = 0;
            let mut carry2 = 0;
            let mut high_sum = (square >> 64) as u64;
            let (value, mut carry3) = dsum_c(read(output, last), low, 0);
            write(output, last, value);
            last += 1;
            let mut y = input;
            while cross != 0 {
                let product = digit as u128 * x.get(y) as u128;
                y += 1;
                let product_low = product as u64;
                let product_high = (product >> 64) as u64;
                let (doubled, next0) = dsum_c(product_low, product_low, carry0);
                let (middle, next2) = dsum_c(doubled, high_sum, carry2);
                let (value, next3) = dsum_c(read(output, last), middle, carry3);
                write(output, last, value);
                last += 1;
                let (next_high, next1) = dsum_c(product_high, product_high, carry1);
                carry0 = next0;
                carry1 = next1;
                carry2 = next2;
                carry3 = next3;
                high_sum = next_high;
                cross -= 1;
            }
            let (middle, next2) = dsum_c(carry0, high_sum, carry2);
            let (value, next3) = dsum_c(read(output, last), middle, carry3);
            write(output, last, value);
            carry2 = next2;
            carry3 = next3;
            if remaining != 0 {
                last += 1;
                write(output, last, carry1 + carry2 + carry3);
                offset += 2;
            } else {
                debug_assert_eq!(carry1 + carry2 + carry3, 0);
            }
        }
    }
    if read(output, last) == 0 {
        last
    } else {
        last + 1
    }
}

// Port of erts/emulator/beam/big.c (I_mul_karatsuba), OTP-29.1.1.
fn i_mul_karatsuba(x: Digits, y: Digits, output: *mut u64) -> usize {
    debug_assert!(x.len >= y.len);
    if y.len < KARATSUBA_THRESHOLD {
        if x.ptr == y.ptr && x.len > 1 {
            return i_sqr(x, output);
        }
        return i_mul(x, y, output);
    }
    let m = x.len.div_ceil(2);
    let mut low_x_len = m;
    while low_x_len > 1 && x.get(low_x_len - 1) == 0 {
        low_x_len -= 1;
    }
    let low_x = x.subslice(0, low_x_len);
    let high_x = x.subslice(m, x.len - m);
    let zero = [0_u64];
    let (mut low_y, high_y, high_y_zero) = if y.len <= m {
        (y, Digits::from_slice(&zero), true)
    } else {
        (y.subslice(0, m), y.subslice(m, y.len - m), false)
    };
    let mut low_y_len = low_y.len;
    while low_y_len > 1 && low_y.get(low_y_len - 1) == 0 {
        low_y_len -= 1;
    }
    low_y = low_y.subslice(0, low_y_len);

    let bytes = (4 * m + 1) * size_of::<u64>();
    let scratch = erts_alloc_fnf(ErtsAlcType::TMP, bytes)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::TMP, bytes));
    let z1 = scratch.as_ptr().cast::<u64>();
    let diff0 = z1.wrapping_add(1);
    let diff1 = diff0.wrapping_add(m);
    let temp = diff1.wrapping_add(m);
    let z0 = output;
    let z2 = output.wrapping_add(2 * m);
    let mut z0_len = i_operation_mul(low_x, low_y, z0);
    while z0_len < 2 * m {
        // SAFETY: the low product region is within result capacity.
        unsafe { z0.add(z0_len).write(0) };
        z0_len += 1;
    }
    while z0_len > 1 && read(z0, z0_len - 1) == 0 {
        z0_len -= 1;
    }
    let z2_len = if high_y_zero {
        write(z2, 0, 0);
        1
    } else {
        let mut len = i_operation_mul(high_x, high_y, z2);
        while len > 1 && read(z2, len - 1) == 0 {
            len -= 1;
        }
        len
    };
    let mut product_negative = false;
    let diff0_len = if i_comp_digits(low_x, high_x) != Ordering::Less {
        i_sub_raw(low_x, high_x, diff0)
    } else {
        product_negative = true;
        i_sub_raw(high_x, low_x, diff0)
    };
    let (diff1_ptr, diff1_len) = if x.ptr == y.ptr {
        product_negative = true;
        (diff0.cast_const(), diff0_len)
    } else if i_comp_digits(high_y, low_y) != Ordering::Less {
        (diff1.cast_const(), i_sub_raw(high_y, low_y, diff1))
    } else {
        product_negative = !product_negative;
        if high_y_zero {
            (low_y.ptr, low_y.len)
        } else {
            (diff1.cast_const(), i_sub_raw(low_y, high_y, diff1))
        }
    };
    let diff0_digits = Digits {
        ptr: diff0,
        len: diff0_len,
    };
    let diff1_digits = Digits {
        ptr: diff1_ptr,
        len: diff1_len,
    };
    let mut temp_len = i_operation_mul(diff0_digits, diff1_digits, temp);
    while temp_len > 1 && read(temp, temp_len - 1) == 0 {
        temp_len -= 1;
    }
    let z0_digits = Digits {
        ptr: z0,
        len: z0_len,
    };
    let z2_digits = Digits {
        ptr: z2,
        len: z2_len,
    };
    let mut z1_len = i_add_raw(z0_digits, z2_digits, z1);
    let z1_digits = Digits {
        ptr: z1,
        len: z1_len,
    };
    let temp_digits = Digits {
        ptr: temp,
        len: temp_len,
    };
    z1_len = if product_negative {
        i_sub_raw(z1_digits, temp_digits, z1)
    } else {
        i_add_raw(z1_digits, temp_digits, z1)
    };
    let z0_upper = Digits {
        // SAFETY: the upper z0 region begins at m and has z2_len+m words within output capacity.
        ptr: unsafe { z0.add(m) },
        len: z2_len + m,
    };
    let z1_digits = Digits {
        ptr: z1,
        len: z1_len,
    };
    // SAFETY: the result occupies the in-bounds upper half of the result buffer.
    let mut result_len = i_add_raw(z0_upper, z1_digits, unsafe { z0.add(m) });
    result_len += m;
    while result_len > 1 && read(output, result_len - 1) == 0 {
        result_len -= 1;
    }
    erts_free(ErtsAlcType::TMP, scratch);
    result_len
}

// Port of erts/emulator/beam/big.c:851-859 (I_OPERATION for I_mul_karatsuba), OTP-29.1.1.
#[inline(always)]
pub(super) fn i_operation_mul(x: Digits, y: Digits, output: *mut u64) -> usize {
    if x.len >= y.len {
        i_mul_karatsuba(x, y, output)
    } else {
        i_mul_karatsuba(y, x, output)
    }
}

// Port of erts/emulator/beam/erl_arith.c:716-918 (erts_mixed_times), OTP-29.1.1.
#[inline(always)]
pub(crate) fn mixed_times(x: Term, y: Term, heap: &mut ProcessHeap) -> ArithResult {
    const BADARITH: ArithResult = Err(ArithError::Badarith);
    match x.tagged_word() & 3 {
        TAG_IMMED1 => {
            let Some(a) = x.as_small() else {
                return BADARITH;
            };
            match y.tagged_word() & 3 {
                TAG_IMMED1 => {
                    let Some(b) = y.as_small() else {
                        return BADARITH;
                    };
                    let result = match (a, b) {
                        (0, _) => x,
                        (_, 0) => y,
                        (1, _) => y,
                        (_, 1) => x,
                        _ => small_times(a, b, heap),
                    };
                    Ok(result)
                }
                TAG_BOXED => {
                    let y_ptr = boxed_val(y);
                    let header = read(y_ptr, 0);
                    match header & 63 {
                        POS_BIG | NEG_BIG => {
                            if a == 0 {
                                return Ok(x);
                            }
                            if a == 1 {
                                return Ok(y);
                            }
                            let small = small_to_big(a);
                            let y_size = (header >> 6) as usize;
                            mixed_big_times(small.as_ptr(), y_ptr, 2 + y_size, 1, y_size, heap)
                        }
                        FLOAT => times_float(a as f64, get_double(y_ptr), heap),
                        _ => BADARITH,
                    }
                }
                _ => BADARITH,
            }
        }
        TAG_BOXED => {
            let x_ptr = boxed_val(x);
            let x_header = read(x_ptr, 0);
            match x_header & 63 {
                POS_BIG | NEG_BIG => match y.tagged_word() & 3 {
                    TAG_IMMED1 => {
                        let Some(b) = y.as_small() else {
                            return BADARITH;
                        };
                        if b == 0 {
                            return Ok(y);
                        }
                        if b == 1 {
                            return Ok(x);
                        }
                        let small = small_to_big(b);
                        let x_size = (x_header >> 6) as usize;
                        mixed_big_times(x_ptr, small.as_ptr(), 2 + x_size, x_size, 1, heap)
                    }
                    TAG_BOXED => {
                        let y_ptr = boxed_val(y);
                        let y_header = read(y_ptr, 0);
                        match y_header & 63 {
                            POS_BIG | NEG_BIG => {
                                let x_size = (x_header >> 6) as usize;
                                let y_size = (y_header >> 6) as usize;
                                mixed_big_times(x_ptr, y_ptr, x_size + y_size, x_size, y_size, heap)
                            }
                            FLOAT => {
                                let Some(a) = to_double(x) else {
                                    return BADARITH;
                                };
                                times_float(a, get_double(y_ptr), heap)
                            }
                            _ => BADARITH,
                        }
                    }
                    _ => BADARITH,
                },
                FLOAT => match y.tagged_word() & 3 {
                    TAG_IMMED1 => {
                        let Some(b) = y.as_small() else {
                            return BADARITH;
                        };
                        times_float(get_double(x_ptr), b as f64, heap)
                    }
                    TAG_BOXED => {
                        let y_ptr = boxed_val(y);
                        let header = read(y_ptr, 0);
                        match header & 63 {
                            POS_BIG | NEG_BIG => {
                                let a = get_double(x_ptr);
                                let Some(b) = to_double(y) else {
                                    return BADARITH;
                                };
                                times_float(a, b, heap)
                            }
                            FLOAT => times_float(get_double(x_ptr), get_double(y_ptr), heap),
                            _ => BADARITH,
                        }
                    }
                    _ => BADARITH,
                },
                _ => BADARITH,
            }
        }
        _ => BADARITH,
    }
}

// Port of erts/emulator/beam/erl_arith.c:835-860 (do_big and maybe_shrink), OTP-29.1.1.
#[inline(always)]
fn mixed_big_times(
    x: *const u64,
    y: *const u64,
    digits: usize,
    x_size: usize,
    y_size: usize,
    heap: &mut ProcessHeap,
) -> ArithResult {
    let words = digits + 1;
    let result_start = heap_frag_only_alloc(heap, words);
    let result = big_times(x, y, result_start);
    maybe_shrink(heap, result_start, result, words);
    crate::bump_reds_quadratic(heap, x_size, y_size);
    result
}

// Port of erts/emulator/beam/erl_arith.c:44-54 (maybe_shrink), OTP-29.1.1.
#[inline(always)]
pub(super) fn maybe_shrink(
    heap: &mut ProcessHeap,
    result_start: *mut u64,
    result: ArithResult,
    words: usize,
) {
    let used = match result {
        Ok(term) if !term.is_immed() => (read(result_start, 0) >> 6) as usize + 1,
        _ => 0,
    };
    if used < words {
        heap.shrink_fragment_tail(result_start, words, used);
    }
}

// Port of erts/emulator/beam/big.c:3794-3820 (small_times), and
// erts/emulator/beam/erl_arith.c:747-772 (copy a boxed product), OTP-29.1.1.
fn small_times(x: i64, y: i64, heap: &mut ProcessHeap) -> Term {
    let negative = (x < 0) != (y < 0);
    let product = x.unsigned_abs() as u128 * y.unsigned_abs() as u128;
    let low = product as u64;
    let high = (product >> 64) as u64;
    if high == 0
        && let Some(small) = unsigned_small(low, negative)
    {
        return small;
    }
    let size = if high == 0 { 1 } else { 2 };
    let tag = if negative { NEG_BIG } else { POS_BIG };
    let stack_result = [(size as u64) << 6 | tag, low, high];
    let result = heap_frag_only_alloc(heap, size + 1);
    for (index, &word) in stack_result[..size + 1].iter().enumerate() {
        write(result, index, word);
    }
    make_boxed(result)
}

// Port of erts/emulator/beam/erl_term.h (IS_USMALL), OTP-29.1.1.
#[inline(always)]
pub(super) fn unsigned_small(digit: u64, negative: bool) -> Option<Term> {
    let limit = MAX_SMALL as u64 + u64::from(negative);
    (digit <= limit).then(|| {
        Term::make_small(if negative {
            -(digit as i64)
        } else {
            digit as i64
        })
    })
}

// Port of erts/emulator/beam/big.c:3827-3847 (big_times), OTP-29.1.1.
fn big_times(x: *const u64, y: *const u64, result: *mut u64) -> ArithResult {
    let x_header = read(x, 0);
    let y_header = read(y, 0);
    let negative = (x_header & 63 == NEG_BIG) != (y_header & 63 == NEG_BIG);
    let x = Digits {
        ptr: x.wrapping_add(1),
        len: (x_header >> 6) as usize,
    };
    let y = Digits {
        ptr: y.wrapping_add(1),
        len: (y_header >> 6) as usize,
    };
    let size = multiply_digits(x, y, result.wrapping_add(1));
    big_norm(result, size, negative)
}

// Port of erts/emulator/beam/big.c (big_times and big_mul_add digit dispatch), OTP-29.1.1.
#[inline(always)]
fn multiply_digits(x: Digits, y: Digits, result: *mut u64) -> usize {
    if y.len == 1 {
        d_mul(x, y.get(0), result)
    } else if x.len == 1 {
        d_mul(y, x.get(0), result)
    } else if x.len >= y.len {
        i_mul_karatsuba(x, y, result)
    } else {
        i_mul_karatsuba(y, x, result)
    }
}

// Port of erts/emulator/beam/erl_arith.c:896-903 (do_float), OTP-29.1.1.
fn times_float(a: f64, b: f64, heap: &mut ProcessHeap) -> ArithResult {
    let product = a * b;
    if !product.is_finite() {
        return Err(ArithError::Badarith);
    }
    Ok(put_double(heap, product))
}

// Port of erts/emulator/beam/big.c (big_mul_add), OTP-29.1.1.
pub(in super::super) fn mul_add(x: Term, y: Term, z: Term, heap: &mut ProcessHeap) -> ArithResult {
    let (Some(xlen), Some(ylen), Some(zlen)) = (integer_size(x), integer_size(y), integer_size(z))
    else {
        return Err(ArithError::Badarith);
    };
    let product_len = xlen + ylen;
    let mut output = Output::allocate_fragment(heap, product_len.max(zlen) + 1);
    // The fused kernel stores the product into the result digits, then applies B_plus_minus.
    let result = with_triple(x, y, z, |xd, xs, yd, ys, zd, zs| {
        let product = multiply_digits(
            Digits::from_slice(xd),
            Digits::from_slice(yd),
            output.digits,
        );
        let product_sign = xs != ys;
        let product_digits = Digits {
            ptr: output.digits,
            len: product,
        };
        b_plus_minus_raw(
            product_digits,
            product_sign,
            Digits::from_slice(zd),
            zs,
            &mut output,
        )
    });
    let Some((size, negative)) = result else {
        output.discard(heap);
        return Err(ArithError::Badarith);
    };
    let result = output.finish(heap, size, negative);
    crate::bump_reds_quadratic(heap, xlen, ylen);
    result
}

fn with_triple<R>(
    x: Term,
    y: Term,
    z: Term,
    body: impl FnOnce(&[u64], bool, &[u64], bool, &[u64], bool) -> R,
) -> Option<R> {
    with_integer(x, |xd, xs| {
        with_integer(y, |yd, ys| {
            with_integer(z, |zd, zs| body(xd, xs, yd, ys, zd, zs))
        })
    })??
}
