//! Heap-word arithmetic for OTP bignums.
//!
//! Port of `BIG_V`, `BIG_SIGN`, `BIG_SIZE`, `BIG_DIGIT`, and the digit routines in
//! `erts/emulator/beam/big.h`, `big.c`, and the integer conversions in `utils.c`, OTP-29.1.1.

use super::{ArithError, ArithResult, NEG_BIG, POS_BIG, decimal};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_term::raw::with_bignum_digits;
use arinsal_term::{HeapAlloc, MAX_SMALL, ProcessHeap, Term, TermBuilder, exc};
use std::cmp::Ordering;
use std::mem::MaybeUninit;

pub(crate) const BIG_ARITY_MAX: usize = 65_535;
const FLOAT: u64 = 0x18;
const TAG_BOXED: u64 = 2;
const TAG_IMMED1: u64 = 3;
const KARATSUBA_THRESHOLD: usize = 16;

#[derive(Clone, Copy)]
struct Digits {
    ptr: *const u64,
    len: usize,
}

impl Digits {
    fn from_slice(words: &[u64]) -> Self {
        Self {
            ptr: words.as_ptr(),
            len: words.len(),
        }
    }

    fn get(self, index: usize) -> u64 {
        debug_assert!(index < self.len);
        // SAFETY: every Digits value is built from a live digit slice or an in-bounds subslice.
        unsafe { self.ptr.add(index).read() }
    }

    fn subslice(self, start: usize, len: usize) -> Self {
        debug_assert!(start <= self.len && len <= self.len - start);
        // SAFETY: the requested range is within this Digits value.
        let ptr = unsafe { self.ptr.add(start) };
        Self { ptr, len }
    }
}

struct Output {
    header: *mut u64,
    digits: *mut u64,
    capacity: usize,
}

impl Output {
    // Port of erts/emulator/beam/erl_vm.h:219-224 (HeapFragOnlyAlloc), OTP-29.1.1.
    fn allocate_fragment(p: &mut ProcessHeap, capacity: usize) -> Self {
        let header = heap_frag_only_alloc(p, capacity + 1);
        Self {
            header,
            digits: header.wrapping_add(1),
            capacity,
        }
    }

    fn allocate<H: HeapAlloc + ?Sized>(heap: &mut H, capacity: usize) -> Result<Self, ArithError> {
        let capacity = capacity.max(1);
        let words = capacity.checked_add(1).ok_or(ArithError::SystemLimit)?;
        // Leave space for a carry digit before big_norm checks the normalized arity.
        if capacity > BIG_ARITY_MAX + 1 {
            return Err(ArithError::SystemLimit);
        }
        let header = heap.alloc_halloc(words);
        // SAFETY: HAlloc reserved a header followed by `capacity` digit words.
        let digits = unsafe { header.add(1) };
        Ok(Self {
            header,
            digits,
            capacity,
        })
    }

    fn write(&mut self, index: usize, digit: u64) {
        debug_assert!(index < self.capacity);
        // SAFETY: result kernels only write within the reserved digit capacity.
        unsafe { self.digits.add(index).write(digit) };
    }

    fn read(&self, index: usize) -> u64 {
        debug_assert!(index < self.capacity);
        // SAFETY: normalization reads only result digits written by the selected kernel.
        unsafe { self.digits.add(index).read() }
    }

    // Port of erts/emulator/beam/erl_arith.c (maybe_shrink) and big.c (big_norm), OTP-29.1.1.
    fn finish<H: HeapAlloc + ?Sized>(
        self,
        heap: &mut H,
        mut size: usize,
        negative: bool,
    ) -> ArithResult {
        let allocated_words = self.capacity + 1;
        if size == 0 {
            heap.hrelease(self.header.wrapping_add(allocated_words), self.header);
            return Ok(Term::small(0).unwrap());
        }
        debug_assert!(size <= self.capacity);
        while size > 1 && self.read(size - 1) == 0 {
            size -= 1;
        }
        let result = big_norm(self.header, size, negative);
        let used = match result {
            Ok(term) if !term.is_immed() => size + 1,
            _ => 0,
        };
        heap.hrelease(
            self.header.wrapping_add(allocated_words),
            self.header.wrapping_add(used),
        );
        result
    }

    fn discard<H: HeapAlloc + ?Sized>(self, heap: &mut H) {
        heap.hrelease(self.header.wrapping_add(self.capacity + 1), self.header);
    }
}

fn integer_size(term: Term) -> Option<usize> {
    term.as_small()
        .map(|_| 1)
        .or_else(|| term.bignum_digit_count())
}

/// Writes a small integer into the end of the buffer and returns the initialized digits.
// Port of erts/emulator/beam/utils.c:2995-3031 (Sint_to_buf), OTP-29.1.1.
#[inline(always)]
pub fn sint_to_buf(mut value: i64, base: u32, buf: &mut [MaybeUninit<u8>; 128]) -> &[u8] {
    debug_assert!((2..=36).contains(&base));
    debug_assert!((arinsal_term::MIN_SMALL..=MAX_SMALL).contains(&value));
    let end = buf.as_mut_ptr().cast::<u8>().wrapping_add(buf.len());
    let mut cursor = end;
    let mut negative = false;

    // SAFETY: a small needs at most 60 binary digits and a sign. Each store moves `cursor`
    // back one byte within the buffer, so `end - cursor` is Sint_to_buf's initialized size.
    unsafe {
        if value == 0 {
            cursor = cursor.sub(1);
            cursor.write(b'0');
        } else if value < 0 {
            negative = true;
            value = -value;
        }

        let mut write_digits = |base: i64| {
            while value != 0 {
                let digit = (value % base) as i32;
                let ch = if digit < 10 {
                    i32::from(b'0') + digit
                } else {
                    i32::from(b'A') + (digit - 10)
                };
                cursor = cursor.sub(1);
                cursor.write(ch as u8);
                value /= base;
            }
        };
        // As a constant the usual base needs no division instruction.
        match base {
            10 => write_digits(10),
            _ => write_digits(i64::from(base)),
        }

        if negative {
            cursor = cursor.sub(1);
            cursor.write(b'-');
        }
        std::slice::from_raw_parts(cursor, end.offset_from(cursor) as usize)
    }
}

/// `buf_to_intlist(hpp, buf, len, tail)`: conses the bytes of `buf` in front of `tail` at the
/// heap address `*hpp`, which must have `2 * buf.len()` writable words, and advances it.
// Port of erts/emulator/beam/utils.c:3036-3050 (buf_to_intlist), OTP-29.1.1.
#[inline(always)]
pub(crate) fn buf_to_intlist(hpp: &mut usize, buf: &[u8], mut tail: Term) -> Term {
    let mut hp = *hpp as *mut u64;
    let mut i = buf.len();
    // SAFETY: the caller HAlloc'ed `2 * buf.len()` words at `*hpp`, and `i` steps strictly
    // within `0..buf.len()`.
    unsafe {
        while i != 0 {
            i -= 1;
            let byte = *buf.get_unchecked(i);
            hp.write(Term::make_small(i64::from(byte)).tagged_word());
            hp.add(1).write(tail.tagged_word());
            tail = Term::from_raw_bits((hp as usize as u64).wrapping_add(1));
            hp = hp.add(2);
        }
    }
    *hpp = hp as usize;
    tail
}

fn with_integer<R>(term: Term, body: impl FnOnce(&[u64], bool) -> R) -> Option<R> {
    if let Some(value) = term.as_small() {
        let digits = [value.unsigned_abs()];
        Some(body(&digits, value < 0))
    } else {
        with_bignum_digits(term, body)
    }
}

fn with_pair<R>(x: Term, y: Term, body: impl FnOnce(&[u64], bool, &[u64], bool) -> R) -> Option<R> {
    with_integer(x, |xd, xs| with_integer(y, |yd, ys| body(xd, xs, yd, ys)))?
}

// Port of erts/emulator/beam/big.c (I_comp), OTP-29.1.1.
fn i_comp(x: &[u64], y: &[u64]) -> Ordering {
    match x.len().cmp(&y.len()) {
        Ordering::Equal => x.iter().rev().cmp(y.iter().rev()),
        order => order,
    }
}

// Port of erts/emulator/beam/big.c (I_comp), OTP-29.1.1.
fn i_comp_digits(x: Digits, y: Digits) -> Ordering {
    match x.len.cmp(&y.len) {
        Ordering::Equal => (0..x.len)
            .rev()
            .map(|index| x.get(index).cmp(&y.get(index)))
            .find(|order| *order != Ordering::Equal)
            .unwrap_or(Ordering::Equal),
        order => order,
    }
}

// Port of erts/emulator/beam/big.c (DSUMc), OTP-29.1.1.
#[inline(always)]
fn dsum_c(x: u64, y: u64, carry: u64) -> (u64, u64) {
    let sum = x as u128 + y as u128 + carry as u128;
    (sum as u64, (sum >> 64) as u64)
}

// Port of erts/emulator/beam/big.c (DSUBb), OTP-29.1.1.
#[inline(always)]
fn dsub_b(x: u64, y: u64, borrow: u64) -> (u64, u64) {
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
fn d_add(x: &[u64], mut carry: u64, output: &mut Output) -> usize {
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
fn d_sub(x: &[u64], mut borrow: u64, output: &mut Output) -> usize {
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
fn i_operation_mul(x: Digits, y: Digits, output: *mut u64) -> usize {
    if x.len >= y.len {
        i_mul_karatsuba(x, y, output)
    } else {
        i_mul_karatsuba(y, x, output)
    }
}

// Port of erts/emulator/beam/big.c (I_sub), OTP-29.1.1.
fn i_sub_raw(x: Digits, y: Digits, r: *mut u64) -> usize {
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
fn i_add_raw(x: Digits, y: Digits, r: *mut u64) -> usize {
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

// Port of erts/emulator/beam/big.c heap digit loads, OTP-29.1.1.
#[inline(always)]
fn read(ptr: *const u64, index: usize) -> u64 {
    // SAFETY: callers use a pointer into an allocated digit region and an in-range index.
    unsafe { ptr.add(index).read() }
}

// Port of erts/emulator/beam/big.c heap digit stores, OTP-29.1.1.
#[inline(always)]
fn write(ptr: *mut u64, index: usize, digit: u64) {
    // SAFETY: callers use a pointer into an allocated digit region and an in-range index.
    unsafe { ptr.add(index).write(digit) }
}

// Port of erts/emulator/beam/big.c (B_plus_minus), OTP-29.1.1.
pub(super) fn plus_minus<H: HeapAlloc + ?Sized>(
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

// Port of erts/emulator/beam/erl_term.h (boxed_val), OTP-29.1.1.
#[inline(always)]
fn boxed_val(term: Term) -> *const u64 {
    // SAFETY: the primary tag is boxed and the caller keeps its owning heap live.
    unsafe { term.raw_ptr() }
}

// Port of erts/emulator/beam/erl_term.h (make_boxed), OTP-29.1.1.
#[inline(always)]
fn make_boxed(header: *mut u64) -> Term {
    // SAFETY: callers provide the address of an initialized boxed object.
    unsafe { Term::from_raw_bits(header as usize as u64 | TAG_BOXED) }
}

// Port of erts/emulator/beam/erl_vm.h (HeapFragOnlyAlloc), OTP-29.1.1.
#[inline(always)]
fn heap_frag_only_alloc(heap: &mut ProcessHeap, words: usize) -> *mut u64 {
    heap.alloc_fragment_only(words)
        .unwrap_or_else(|| erts_alloc_enomem(ErtsAlcType::HEAP_FRAG, words * size_of::<u64>()))
}

// Port of erts/emulator/beam/big.c (small_to_big), OTP-29.1.1.
fn small_to_big(value: i64) -> [u64; 2] {
    let tag = if value < 0 { NEG_BIG } else { POS_BIG };
    [(1 << 6) | tag, value.unsigned_abs()]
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
fn maybe_shrink(heap: &mut ProcessHeap, result_start: *mut u64, result: ArithResult, words: usize) {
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
fn unsigned_small(digit: u64, negative: bool) -> Option<Term> {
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

// Port of erts/emulator/beam/big.c:3344-3369 (big_norm), OTP-29.1.1.
#[inline(always)]
fn big_norm(result: *mut u64, size: usize, negative: bool) -> ArithResult {
    if size == 1
        && let Some(small) = unsigned_small(read(result, 1), negative)
    {
        return Ok(small);
    }
    if size > BIG_ARITY_MAX {
        return Err(ArithError::SystemLimit);
    }
    let tag = if negative { NEG_BIG } else { POS_BIG };
    write(result, 0, (size as u64) << 6 | tag);
    Ok(make_boxed(result))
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

// Port of erts/emulator/beam/erl_term.h (GET_DOUBLE), OTP-29.1.1.
fn get_double(ptr: *const u64) -> f64 {
    f64::from_bits(read(ptr, 1))
}

// Port of erts/emulator/beam/erl_arith.c:896-903 (do_float), OTP-29.1.1.
fn times_float(a: f64, b: f64, heap: &mut ProcessHeap) -> ArithResult {
    let product = a * b;
    if !product.is_finite() {
        return Err(ArithError::Badarith);
    }
    Ok(put_double(heap, product))
}

// Port of erts/emulator/beam/erl_arith.c (HeapFragOnlyAlloc) and
// erl_term.h:506 (PUT_DOUBLE), OTP-29.1.1.
#[inline(always)]
fn put_double(heap: &mut ProcessHeap, value: f64) -> Term {
    let result = heap_frag_only_alloc(heap, 2);
    write(result, 0, (1 << 6) | FLOAT);
    write(result, 1, value.to_bits());
    make_boxed(result)
}

// Port of erts/emulator/beam/big.c (big_mul_add), OTP-29.1.1.
pub(super) fn mul_add(x: Term, y: Term, z: Term, heap: &mut ProcessHeap) -> ArithResult {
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

// Port of erts/emulator/beam/big.c (B_plus_minus), OTP-29.1.1.
fn b_plus_minus_raw(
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
pub(super) fn plus_small<H: HeapAlloc + ?Sized>(x: Term, small: u64, heap: &mut H) -> ArithResult {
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

// Port of erts/emulator/beam/big.c:3998 (big_lshift) and erl_arith.c:267-269, OTP-29.1.1.
pub(crate) fn lshift(x: Term, shift: i64, need: usize, p: &mut ProcessHeap) -> ArithResult {
    let tmp_big;
    let x = if let Some(small) = x.as_small() {
        tmp_big = small_to_big(small);
        tmp_big.as_ptr()
    } else {
        boxed_val(x)
    };
    let result_start = heap_frag_only_alloc(p, need);
    let header = read(x, 0);
    let negative = header & 63 == NEG_BIG;
    let size = i_lshift_ptr(
        x.wrapping_add(1),
        (header >> 6) as usize,
        shift,
        negative,
        result_start.wrapping_add(1),
    );
    let result = big_norm(result_start, size, negative);
    let used = match result {
        Ok(term) if !term.is_immed() => (read(result_start, 0) >> 6) as usize + 1,
        _ => 0,
    };
    if used < need {
        p.shrink_fragment_tail(result_start, need, used);
    }
    result
}

// Port of erts/emulator/beam/big.c (D_add), OTP-29.1.1.
fn add_one_in_place(output: *mut u64, mut size: usize) -> usize {
    let mut carry = 1_u64;
    for index in 0..size {
        let (sum, next) = read(output, index).overflowing_add(carry);
        write(output, index, sum);
        carry = u64::from(next);
        if carry == 0 {
            return size;
        }
    }
    if carry != 0 {
        write(output, size, carry);
        size += 1;
    }
    size
}

#[derive(Clone, Copy)]
pub(super) enum BitOp {
    And,
    Or,
    Xor,
}

// Port of erts/emulator/beam/big.c (I_btrail), OTP-29.1.1.
fn i_btrail(output: &mut Output, mut size: usize, negative: bool) -> usize {
    if negative {
        while size > 1 && output.read(size - 1) == u64::MAX {
            size -= 1;
        }
        let digit = output.read(size - 1);
        if digit == u64::MAX {
            output.write(size - 1, 0);
        } else {
            let mut previous_mask = 0_u64;
            let mut mask = 1_u64 << 63;
            while digit & mask == mask {
                previous_mask = mask;
                mask = (previous_mask >> 1) | (1_u64 << 63);
            }
            output.write(size - 1, !digit & !previous_mask);
        }
        for index in 0..size - 1 {
            output.write(index, !output.read(index));
        }
        add_one_in_place(output.digits, size)
    } else {
        while size > 1 && output.read(size - 1) == 0 {
            size -= 1;
        }
        size
    }
}

// Port of erts/emulator/beam/big.c (I_band), OTP-29.1.1.
fn i_band(x: &[u64], x_negative: bool, y: &[u64], y_negative: bool, out: &mut Output) -> usize {
    debug_assert!(x.len() >= y.len());
    let negative = x_negative && y_negative;
    let mut borrow_x = 0;
    let mut borrow_y = 0;
    for i in 0..y.len() {
        let value = match (x_negative, y_negative) {
            (false, false) => x[i] & y[i],
            (false, true) => {
                let y_digit = if i == 0 {
                    y[i].wrapping_sub(1)
                } else {
                    y[i].wrapping_sub(borrow_y)
                };
                borrow_y = u64::from(y_digit > y[i]);
                x[i] & !y_digit
            }
            (true, false) => {
                let x_digit = x[i].wrapping_sub(if i == 0 { 1 } else { borrow_x });
                borrow_x = u64::from(x_digit > x[i]);
                !x_digit & y[i]
            }
            (true, true) => {
                let x_digit = x[i].wrapping_sub(if i == 0 { 1 } else { borrow_x });
                let y_digit = y[i].wrapping_sub(if i == 0 { 1 } else { borrow_y });
                borrow_x = u64::from(x_digit > x[i]);
                borrow_y = u64::from(y_digit > y[i]);
                !x_digit & !y_digit
            }
        };
        out.write(i, value);
    }
    if !x_negative && !y_negative {
        for i in y.len()..x.len() {
            out.write(i, 0);
        }
    } else if !x_negative && y_negative {
        for (i, &digit) in x.iter().enumerate().skip(y.len()) {
            out.write(i, digit);
        }
    } else if x_negative && !y_negative {
        for (i, _) in x.iter().enumerate().skip(y.len()) {
            out.write(i, 0);
        }
    } else {
        for (i, &x_digit) in x.iter().enumerate().skip(y.len()) {
            let digit = x_digit.wrapping_sub(borrow_x);
            borrow_x = u64::from(digit > x_digit);
            out.write(i, !digit);
        }
    }
    i_btrail(out, x.len(), negative)
}

// Port of erts/emulator/beam/big.c (I_bor), OTP-29.1.1.
fn i_bor(x: &[u64], x_negative: bool, y: &[u64], y_negative: bool, out: &mut Output) -> usize {
    debug_assert!(x.len() >= y.len());
    let negative = x_negative || y_negative;
    let mut borrow_x = 0;
    let mut borrow_y = 0;
    for i in 0..y.len() {
        let value = match (x_negative, y_negative) {
            (false, false) => x[i] | y[i],
            (false, true) => {
                let yd = y[i].wrapping_sub(if i == 0 { 1 } else { borrow_y });
                borrow_y = u64::from(yd > y[i]);
                x[i] | !yd
            }
            (true, false) => {
                let xd = x[i].wrapping_sub(if i == 0 { 1 } else { borrow_x });
                borrow_x = u64::from(xd > x[i]);
                !xd | y[i]
            }
            (true, true) => {
                let xd = x[i].wrapping_sub(if i == 0 { 1 } else { borrow_x });
                let yd = y[i].wrapping_sub(if i == 0 { 1 } else { borrow_y });
                borrow_x = u64::from(xd > x[i]);
                borrow_y = u64::from(yd > y[i]);
                !xd | !yd
            }
        };
        out.write(i, value);
    }
    if !x_negative && !y_negative {
        for (i, &digit) in x.iter().enumerate().skip(y.len()) {
            out.write(i, digit);
        }
    } else if !x_negative && y_negative {
        for i in y.len()..x.len() {
            out.write(i, u64::MAX);
        }
    } else if x_negative && !y_negative {
        for (i, &digit) in x.iter().enumerate().skip(y.len()) {
            let xd = digit.wrapping_sub(borrow_x);
            borrow_x = u64::from(xd > digit);
            out.write(i, !xd);
        }
    } else {
        for i in y.len()..x.len() {
            out.write(i, u64::MAX);
        }
    }
    i_btrail(out, x.len(), negative)
}

// Port of erts/emulator/beam/big.c (I_bxor), OTP-29.1.1.
fn i_bxor(x: &[u64], x_negative: bool, y: &[u64], y_negative: bool, out: &mut Output) -> usize {
    debug_assert!(x.len() >= y.len());
    let negative = x_negative != y_negative;
    let mut borrow_x = 0;
    let mut borrow_y = 0;
    for i in 0..y.len() {
        let value = match (x_negative, y_negative) {
            (false, false) => x[i] ^ y[i],
            (false, true) => {
                let yd = y[i].wrapping_sub(if i == 0 { 1 } else { borrow_y });
                borrow_y = u64::from(yd > y[i]);
                x[i] ^ !yd
            }
            (true, false) => {
                let xd = x[i].wrapping_sub(if i == 0 { 1 } else { borrow_x });
                borrow_x = u64::from(xd > x[i]);
                !xd ^ y[i]
            }
            (true, true) => {
                let xd = x[i].wrapping_sub(if i == 0 { 1 } else { borrow_x });
                let yd = y[i].wrapping_sub(if i == 0 { 1 } else { borrow_y });
                borrow_x = u64::from(xd > x[i]);
                borrow_y = u64::from(yd > y[i]);
                !xd ^ !yd
            }
        };
        out.write(i, value);
    }
    if !x_negative && !y_negative {
        for (i, &digit) in x.iter().enumerate().skip(y.len()) {
            out.write(i, digit);
        }
    } else if !x_negative && y_negative {
        for (i, &digit) in x.iter().enumerate().skip(y.len()) {
            out.write(i, !digit);
        }
    } else if x_negative && !y_negative {
        for (i, &digit) in x.iter().enumerate().skip(y.len()) {
            let xd = digit.wrapping_sub(borrow_x);
            borrow_x = u64::from(xd > digit);
            out.write(i, !xd);
        }
    } else {
        for (i, &digit) in x.iter().enumerate().skip(y.len()) {
            let xd = digit.wrapping_sub(borrow_x);
            borrow_x = u64::from(xd > digit);
            out.write(i, xd);
        }
    }
    i_btrail(out, x.len(), negative)
}

// Port of erts/emulator/beam/big.c (big_band / big_bor / big_bxor), OTP-29.1.1.
pub(super) fn bitwise(x: Term, y: Term, op: BitOp, heap: &mut ProcessHeap) -> ArithResult {
    let (Some(xlen), Some(ylen)) = (integer_size(x), integer_size(y)) else {
        return Err(ArithError::Badarith);
    };
    let (long, short) = if xlen >= ylen { (x, y) } else { (y, x) };
    let capacity = xlen.max(ylen) + 1;
    let mut out = Output::allocate_fragment(heap, capacity);
    let result = with_pair(long, short, |xd, xs, yd, ys| {
        let size = match op {
            BitOp::And => i_band(xd, xs, yd, ys, &mut out),
            BitOp::Or => i_bor(xd, xs, yd, ys, &mut out),
            BitOp::Xor => i_bxor(xd, xs, yd, ys, &mut out),
        };
        (
            size,
            match op {
                BitOp::And => xs && ys,
                BitOp::Or => xs || ys,
                BitOp::Xor => xs != ys,
            },
        )
    });
    let Some((size, negative)) = result else {
        out.discard(heap);
        return Err(ArithError::Badarith);
    };
    let result = out.finish(heap, size, negative);
    crate::bump_reds_linear(heap, capacity + 1);
    result
}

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
fn d_div(x: *const u64, xl: usize, divisor: u64, quotient: *mut u64, remainder: *mut u64) -> usize {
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
fn i_sub_ptr(x: *const u64, xl: usize, y: *const u64, yl: usize, result: *mut u64) -> usize {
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

// Port of erts/emulator/beam/big.c (I_lshift), OTP-29.1.1.
fn i_lshift_ptr(x: *const u64, xl: usize, shift: i64, negative: bool, result: *mut u64) -> usize {
    if shift == 0 {
        for i in 0..xl {
            write(result, i, read(x, i));
        }
        return xl;
    }
    if xl == 1 && read(x, 0) == 0 {
        write(result, 0, 0);
        return 1;
    }
    let amount = shift.unsigned_abs() as usize;
    let whole = amount / 64;
    let part = amount % 64;
    if shift > 0 {
        for i in 0..whole {
            write(result, i, 0);
        }
        let mut carry = 0;
        for i in 0..xl {
            let digit = read(x, i);
            write(
                result,
                whole + i,
                if part == 0 {
                    digit
                } else {
                    (digit << part) | carry
                },
            );
            carry = if part == 0 { 0 } else { digit >> (64 - part) };
        }
        if carry == 0 {
            xl + whole
        } else {
            write(result, xl + whole, carry);
            xl + whole + 1
        }
    } else if xl <= whole {
        write(result, 0, u64::from(negative));
        1
    } else {
        let mut add_one = negative && (0..whole).any(|i| read(x, i) != 0);
        let len = xl - whole;
        let mut carry = 0;
        for i in (0..len).rev() {
            let digit = read(x, whole + i);
            write(
                result,
                i,
                if part == 0 {
                    digit
                } else {
                    (digit >> part) | carry
                },
            );
            carry = if part == 0 { 0 } else { digit << (64 - part) };
        }
        add_one |= negative && carry != 0;
        let mut size = len;
        if read(result, size - 1) == 0 {
            if size == 1 {
                write(result, 0, u64::from(negative));
                return 1;
            }
            size -= 1;
        }
        if add_one {
            size = add_one_in_place(result, size);
        }
        size
    }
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
fn i_div_dispatch(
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
pub(super) fn div_rem(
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

// Port of erts/emulator/beam/big.c (I_bnot), OTP-29.1.1.
pub(super) fn bnot(x: Term, heap: &mut ProcessHeap) -> ArithResult {
    let Some(len) = integer_size(x) else {
        return Err(ArithError::Badarith);
    };
    let mut output = Output::allocate_fragment(heap, len + 1);
    let result = with_integer(x, |digits, negative| {
        // `big_bnot` passes the complemented sign to I_bnot: negative inputs
        // use D_sub, while nonnegative inputs use D_add.
        let sign = !negative;
        if sign {
            (d_add(digits, 1, &mut output), sign)
        } else {
            (d_sub(digits, 1, &mut output), sign)
        }
    });
    let Some((size, sign)) = result else {
        output.discard(heap);
        return Err(ArithError::Badarith);
    };
    let result = output.finish(heap, size, sign);
    crate::bump_reds_linear(heap, len + 2);
    result
}

// Port of erts/emulator/beam/big.c (big_comp), OTP-29.1.1.
pub(super) fn compare(x: Term, y: Term) -> Option<Ordering> {
    with_pair(x, y, |xd, xs, yd, ys| match (xs, ys) {
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => i_comp(xd, yd),
        (true, true) => i_comp(yd, xd),
    })
}

// Port of erts/emulator/beam/big.c (big_ucomp), OTP-29.1.1.
pub(super) fn ucompare(x: Term, y: Term) -> Option<Ordering> {
    with_pair(x, y, |xd, _, yd, _| i_comp(xd, yd))
}

// Port of erts/emulator/beam/big.c (term_to_Sint), OTP-29.1.1.
pub(super) fn to_i64(term: Term) -> Option<i64> {
    with_integer(term, |digits, negative| {
        if digits.len() > 1 && digits[1..].iter().any(|digit| *digit != 0) {
            return None;
        }
        let magnitude = digits[0];
        if negative {
            if magnitude > (i64::MAX as u64) + 1 {
                None
            } else if magnitude == (i64::MAX as u64) + 1 {
                Some(i64::MIN)
            } else {
                Some(-(magnitude as i64))
            }
        } else {
            i64::try_from(magnitude).ok()
        }
    })?
}

// Port of erts/emulator/beam/big.c (term_to_Sint128), OTP-29.1.1.
pub(super) fn to_i128(term: Term) -> Option<i128> {
    if let Some(small) = term.as_small() {
        return Some(i128::from(small));
    }
    arinsal_term::raw::bignum_to_i128(term)
}

// Port of erts/emulator/beam/big.c (uint_to_big), OTP-29.1.1.
pub(super) fn from_u64<H: HeapAlloc + ?Sized>(value: u64, heap: &mut H) -> ArithResult {
    if value <= MAX_SMALL as u64 {
        return Ok(Term::small(value as i64).unwrap());
    }
    let mut output = Output::allocate(heap, 1)?;
    output.write(0, value);
    output.finish(heap, 1, false)
}

// Port of erts/emulator/beam/big.c (erts_sint64_to_big), OTP-29.1.1.
pub(super) fn from_i64<H: HeapAlloc + ?Sized>(value: i64, heap: &mut H) -> ArithResult {
    if let Some(term) = Term::small(value) {
        return Ok(term);
    }
    let negative = value < 0;
    let mut output = Output::allocate(heap, 1)?;
    output.write(0, value.unsigned_abs());
    output.finish(heap, 1, negative)
}

// Port of erts/emulator/beam/big.c (big_norm and sign header construction), OTP-29.1.1.
pub(super) fn copy_sign<H: HeapAlloc + ?Sized>(
    term: Term,
    negative: bool,
    heap: &mut H,
) -> ArithResult {
    let Some(size) = integer_size(term) else {
        return Err(ArithError::Badarith);
    };
    let mut output = Output::allocate(heap, size)?;
    let copied = with_integer(term, |digits, _| {
        for (index, digit) in digits.iter().copied().enumerate() {
            output.write(index, digit);
        }
    });
    if copied.is_none() {
        output.discard(heap);
        return Err(ArithError::Badarith);
    }
    output.finish(heap, size, negative)
}

// Port of erts/emulator/beam/big.c (big_to_double) and its callers' `signed_val` case for a
// small integer, OTP-29.1.1.
pub(super) fn to_double(term: Term) -> Option<f64> {
    if let Some(small) = term.as_small() {
        return Some(small as f64);
    }
    with_bignum_digits(term, arinsal_term::big_to_double)?
}

// Port of erts/emulator/beam/big.c (double_to_big), OTP-29.1.1.
pub(super) fn from_double<H: HeapAlloc + ?Sized>(value: f64, heap: &mut H) -> ArithResult {
    if !value.is_finite() {
        return Err(ArithError::Badarg);
    }
    let mut digits = [0; arinsal_term::BIG_ARITY_FLOAT_MAX];
    let size = arinsal_term::double_to_big(value, &mut digits);
    if size == 0 {
        return Ok(Term::small(0).unwrap());
    }
    let mut output = Output::allocate(heap, size)?;
    for (index, digit) in digits[..size].iter().enumerate() {
        output.write(index, *digit);
    }
    output.finish(heap, size, value.is_sign_negative())
}

// Port of erts/emulator/beam/big.c (big_bytes), OTP-29.1.1.
pub(super) fn byte_count(term: Term) -> Option<usize> {
    with_integer(term, |digits, _| {
        let mut size = (digits.len() - 1) * 8;
        let mut digit = *digits.last().unwrap();
        while digit != 0 {
            size += 1;
            digit >>= 8;
        }
        size
    })
}

// Port of erts/emulator/beam/big.c (bytes_to_big), OTP-29.1.1.
pub(super) fn from_bytes<H: HeapAlloc + ?Sized>(
    bytes: &[u8],
    negative: bool,
    heap: &mut H,
) -> ArithResult {
    TermBuilder::new(heap)
        .int_from_bytes(bytes, negative)
        .map_err(crate::construction_error)
}

// Port of erts/emulator/beam/big.c (big_norm / bytes_to_big), OTP-29.1.1.
pub(super) fn from_digits<H: HeapAlloc + ?Sized>(
    digits: &[u64],
    negative: bool,
    heap: &mut H,
) -> ArithResult {
    TermBuilder::new(heap)
        .int_from_digits(digits, negative)
        .map_err(crate::construction_error)
}

// Port of erts/emulator/beam/big.c (big_to_bytes), OTP-29.1.1.
pub(super) fn to_bytes(term: Term) -> Option<Vec<u8>> {
    with_integer(term, |digits, _| {
        let mut bytes = Vec::with_capacity((digits.len() - 1) * 8 + 8);
        for &digit in &digits[..digits.len() - 1] {
            bytes.extend_from_slice(&digit.to_le_bytes());
        }
        let mut last = *digits.last().unwrap();
        while last != 0 {
            bytes.push(last as u8);
            last >>= 8;
        }
        bytes
    })
}

/// `erts_alloc(ERTS_ALC_T_TMP, sizeof(T) * len)`, released with `erts_free(ERTS_ALC_T_TMP, ..)`
/// on drop: the scratch big.c's `write_big` and `binary.c`'s `integer_to_binary` take.
// Port of erts/emulator/beam/big.c (write_big, write_big_dc_*, build_dc_powers,
// barrett_divmod: `erts_alloc(ERTS_ALC_T_TMP, ..)` / `erts_free(ERTS_ALC_T_TMP, ..)`),
// OTP-29.1.1.
pub struct TmpBuf<T: Copy + 'static> {
    values: &'static mut [T],
}

impl<T: Copy + 'static> TmpBuf<T> {
    /// `len` copies of `value` in a fresh `ERTS_ALC_T_TMP` block.
    pub fn filled(len: usize, value: T) -> Self {
        let slots = Self::alloc(len);
        slots.fill(MaybeUninit::new(value));
        // SAFETY: every slot was just initialized by fill.
        let values = unsafe { slots.assume_init_mut() };
        Self { values }
    }

    fn alloc(len: usize) -> &'static mut [MaybeUninit<T>] {
        // erts_alloc never returns NULL; a zero-sized request still gets a block.
        let bytes = (len * size_of::<T>()).max(1);
        let block = erts_alloc_fnf(ErtsAlcType::TMP, bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::TMP, bytes));
        assert!(block.as_ptr().cast::<T>().is_aligned());
        // SAFETY: the block is fresh, owned by the returned value until `drop` frees it, holds
        // `len` values of `T` and is aligned for it (checked above); `MaybeUninit` needs no
        // initialized contents.
        unsafe { std::slice::from_raw_parts_mut(block.as_ptr().cast::<MaybeUninit<T>>(), len) }
    }

    /// A copy of `values` in a fresh `ERTS_ALC_T_TMP` block (`MOVE_DIGITS(tmp, dx, xl)`).
    // Port of erts/emulator/beam/big.c:3244 (write_big), OTP-29.1.1.
    fn from_slice(values: &[T]) -> Self {
        let slots = Self::alloc(values.len());
        Self {
            values: slots.write_copy_of_slice(values),
        }
    }
}

impl<T: Copy + 'static> TmpBuf<MaybeUninit<T>> {
    /// Reserve uninitialized scratch space through `ERTS_ALC_T_TMP`.
    // Port of erts/emulator/beam/binary.c:110 (integer_to_binary), OTP-29.1.1.
    pub fn uninit(len: usize) -> Self {
        Self {
            values: TmpBuf::<T>::alloc(len),
        }
    }
}

impl<T: Copy + 'static> std::ops::Deref for TmpBuf<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        self.values
    }
}

impl<T: Copy + 'static> std::ops::DerefMut for TmpBuf<T> {
    fn deref_mut(&mut self) -> &mut [T] {
        self.values
    }
}

impl<T: Copy + 'static> Drop for TmpBuf<T> {
    fn drop(&mut self) {
        let block = std::ptr::NonNull::new(self.values.as_mut_ptr().cast::<u8>())
            .expect("an erts_alloc block is never NULL");
        erts_free(ErtsAlcType::TMP, block);
    }
}

const WRITE_BIG_DC_THRESHOLD: usize = 250;
const BARRETT_LEVEL_THRESHOLD: usize = 100;
const BARRETT_MAX_CORRECTIONS: usize = 4;

struct DcPowCache {
    widths: TmpBuf<usize>,
    sizes: TmpBuf<usize>,
    value_offsets: TmpBuf<usize>,
    mu_sizes: TmpBuf<usize>,
    mu_offsets: TmpBuf<Option<usize>>,
    backing: TmpBuf<u64>,
    mu_backing: Option<TmpBuf<u64>>,
}

/// `big_integer_estimate(x, base)`: an upper bound of the characters of bignum `x` in `base`,
/// with room for the sign and a terminating null.
// Port of erts/emulator/beam/big.c:2589-2597 (big_integer_estimate, I_lg), OTP-29.1.1.
pub(crate) fn big_integer_estimate(term: Term, base: usize) -> usize {
    with_bignum_digits(term, |digits, negative| {
        let top = *digits.last().expect("a bignum has digits");
        let top_bits = (u64::BITS - top.leading_zeros()) as usize;
        let lg = (digits.len() - 1) * 64 + top_bits - 1;
        let mut estimate = (((lg + 1) as f64) / super::LOG2_BASE[base - 2]) as usize + 1;
        if negative {
            estimate += 1;
        }
        estimate + 1
    })
    .expect("big_integer_estimate of a bignum")
}

/// `erts_big_to_binary_bytes(x, base, buf, buf_sz)`: writes the characters of bignum `x` at the
/// end of `buf` and returns them. `buf` holds `big_integer_estimate(x, base)` bytes.
// Port of erts/emulator/beam/big.c:3326-3337 (erts_big_to_binary_bytes), OTP-29.1.1. The digits
// are written into `buf` directly, where erts copies them through `write_string`.
pub(crate) fn erts_big_to_binary_bytes(
    term: Term,
    base: usize,
    buf: &mut [MaybeUninit<u8>],
) -> &[u8] {
    assert!(
        buf.len() >= big_integer_estimate(term, base),
        "big integer output capacity"
    );
    let mut cursor = buf.as_mut_ptr_range().end.cast::<u8>();
    let n = write_big(term, base, &mut cursor);
    // SAFETY: write_big initializes n bytes backwards from the end of the buffer.
    unsafe { buf[buf.len() - n..].assume_init_ref() }
}

// Port of erts/emulator/beam/big.c:3317 (erts_big_to_string), OTP-29.1.1.
pub(crate) fn erts_big_to_string(term: Term, base: usize, buf: &mut [u8]) -> &[u8] {
    let (text, nul) = buf.split_at_mut(buf.len() - 1);
    nul[0] = 0;
    // SAFETY: the reborrow covers text with the same layout. The writer only initializes
    // some of the bytes, and never deinitializes any of the original contents.
    let output = unsafe { std::slice::from_raw_parts_mut(text.as_mut_ptr().cast(), text.len()) };
    erts_big_to_binary_bytes(term, base, output)
}

/// `erts_big_to_list(x, base, hpp)`: conses the characters of bignum `x` at the heap address
/// `*hpp`, which must have `2 * big_integer_estimate(x, base)` writable words, and advances it.
// Port of erts/emulator/beam/big.c:3291-3309 (write_list, erts_big_to_list), OTP-29.1.1.
pub(crate) fn erts_big_to_list(term: Term, base: usize, hpp: &mut usize) -> Term {
    super::with_text_buffer(big_integer_estimate(term, base), |chars| {
        let text = erts_big_to_binary_bytes(term, base, chars);
        buf_to_intlist(hpp, text, Term::NIL)
    })
}

/// Room for the words of any bignum with fewer than `2 * WRITE_BIG_DC_THRESHOLD` characters: a
/// character of base 36 is worth 5.17 bits.
const SIMPLE_WORDS: usize = (2 * WRITE_BIG_DC_THRESHOLD * 6).div_ceil(64);

/// The characters of bignum `term` in `base`, stored backwards from `*cursor`, and their count.
/// The caller has room for `big_integer_estimate(term, base)` of them.
// Port of erts/emulator/beam/big.c:3198 (write_big), OTP-29.1.1. A number short enough for
// write_big_simple is divided down in a copy on the stack, where erts allocates one.
fn write_big(term: Term, base: usize, cursor: &mut *mut u8) -> usize {
    assert!((2..=36).contains(&base));
    with_bignum_digits(term, |digits, negative| {
        let width_estimate =
            ((digits.len() as f64 * 64.0) / super::LOG2_BASE[base - 2]) as usize + 2;
        let mut written = if width_estimate >= 2 * WRITE_BIG_DC_THRESHOLD {
            let mut digits = TmpBuf::from_slice(digits);
            let cache = build_dc_powers(base, width_estimate).expect("cache build failed");
            write_big_dc_top(&mut digits, base, cursor, &cache)
        } else {
            let mut copy = [MaybeUninit::uninit(); SIMPLE_WORDS];
            let digits = copy[..digits.len()].write_copy_of_slice(digits);
            write_big_simple(digits, base, cursor, 0)
        };
        if negative {
            write_backward(cursor, b'-');
            written += 1;
        }
        written
    })
    .expect("write_big of a bignum")
}

// Port of erts/emulator/beam/big.c (write_big_simple), OTP-29.1.1.
fn write_big_simple(value: &mut [u64], base: usize, cursor: &mut *mut u8, width: usize) -> usize {
    if base == 10 {
        return write_big_decimal(value, cursor, width);
    }
    let digits_per_word = usize::from(super::DIGITS_PER_SIGNED_INT[base - 2]);
    let largest_power = super::LARGEST_POWER_OF_BASE[base - 2];
    let mut written = 0_usize;

    if value.len() == 1 && value[0] < largest_power {
        let mut remainder = value[0];
        if remainder == 0 && width == 0 {
            write_backward(cursor, b'0');
            written += 1;
        } else {
            while remainder != 0 {
                write_backward(cursor, base_digit((remainder % base as u64) as u8));
                remainder /= base as u64;
                written += 1;
            }
        }
    } else {
        let mut active_size = value.len();
        loop {
            let mut remainder = 0_u64;
            let quotient_size = d_div(
                value.as_ptr(),
                active_size,
                largest_power,
                value.as_mut_ptr(),
                &mut remainder as *mut u64,
            );
            active_size = quotient_size;
            let quotient_is_zero = quotient_size == 1 && value[0] == 0;
            if quotient_is_zero {
                while remainder != 0 {
                    write_backward(cursor, base_digit((remainder % base as u64) as u8));
                    remainder /= base as u64;
                    written += 1;
                }
                break;
            }
            let mut count = digits_per_word;
            while count != 0 {
                write_backward(cursor, base_digit((remainder % base as u64) as u8));
                remainder /= base as u64;
                written += 1;
                count -= 1;
            }
        }
    }

    while written < width {
        write_backward(cursor, b'0');
        written += 1;
    }
    written
}

/// [`write_big_simple`] in base ten.
// Port of erts/emulator/beam/big.c:2613 (write_big_simple), OTP-29.1.1, with the arithmetic of
// `decimal`. `value` has no leading zero word: big.c normalizes a bignum, a quotient and a
// remainder, and a chunk of 19 digits leaves at most one zero word at the top.
fn write_big_decimal(value: &mut [u64], cursor: &mut *mut u8, width: usize) -> usize {
    debug_assert!(value.len() == 1 || value.last() != Some(&0));
    let mut active_size = value.len();
    let mut written = 0;
    loop {
        let mut chunk = decimal::div_chunk(&mut value[..active_size]);
        if value[active_size - 1] == 0 {
            active_size -= 1;
        }
        if active_size == 0 {
            // The leading chunk, without its zeros.
            while let Some((rest, text)) = decimal::split_eight(chunk) {
                write_text_backward(cursor, text);
                written += text.len();
                chunk = rest;
            }
            let (text, len) = decimal::leading_text(chunk);
            for &byte in text[text.len() - len..].iter().rev() {
                write_backward(cursor, byte);
            }
            written += len;
            break;
        }
        let (top, middle, low) = decimal::chunk_text(chunk);
        write_text_backward(cursor, low);
        write_text_backward(cursor, middle);
        write_text_backward(cursor, top);
        written += decimal::CHUNK_DIGITS;
    }
    while written < width.max(1) {
        write_backward(cursor, b'0');
        written += 1;
    }
    written
}

/// [`write_backward`] of a whole piece of text.
#[inline(always)]
fn write_text_backward<const N: usize>(cursor: &mut *mut u8, text: [u8; N]) {
    // SAFETY: as for `write_backward`.
    unsafe {
        *cursor = cursor.sub(N);
        cursor.cast::<[u8; N]>().write_unaligned(text);
    }
}

// Port of erts/emulator/beam/big.c (write_big_simple output cursor), OTP-29.1.1.
#[inline(always)]
fn write_backward(cursor: &mut *mut u8, byte: u8) {
    // SAFETY: the caller of write_big has room for all emitted digits and the sign.
    // The D&C low slots pad to their assigned width inside the same buffer.
    unsafe {
        *cursor = cursor.sub(1);
        cursor.write(byte);
    }
}

// Port of erts/emulator/beam/big.c (write_big_simple digit conversion), OTP-29.1.1.
fn base_digit(digit: u8) -> u8 {
    if digit < 10 {
        b'0' + digit
    } else {
        b'A' + digit - 10
    }
}

// Port of erts/emulator/beam/big.c (compute_base_to_n), OTP-29.1.1.
fn compute_base_to_n(base: usize, exponent: usize, output: &mut [u64]) -> usize {
    output[0] = 1;
    let mut size = 1;
    for _ in 0..exponent {
        let mut carry = 0_u64;
        for digit in &mut output[..size] {
            let product = *digit as u128 * base as u128 + carry as u128;
            *digit = product as u64;
            carry = (product >> 64) as u64;
        }
        if carry != 0 {
            output[size] = carry;
            size += 1;
        }
    }
    size
}

// Port of erts/emulator/beam/big.c (I_mul_karatsuba), OTP-29.1.1.
fn multiply_into(x: &[u64], y: &[u64], output: &mut [u64]) -> usize {
    i_operation_mul(
        Digits::from_slice(x),
        Digits::from_slice(y),
        output.as_mut_ptr(),
    )
}

// Port of erts/emulator/beam/big.c (build_dc_powers), OTP-29.1.1.
fn build_dc_powers(base: usize, target_width: usize) -> Option<DcPowCache> {
    let threshold = WRITE_BIG_DC_THRESHOLD;
    if target_width <= threshold {
        return Some(DcPowCache {
            widths: TmpBuf::filled(0, 0),
            sizes: TmpBuf::filled(0, 0),
            value_offsets: TmpBuf::filled(0, 0),
            mu_sizes: TmpBuf::filled(0, 0),
            mu_offsets: TmpBuf::filled(0, None),
            backing: TmpBuf::filled(0, 0),
            mu_backing: None,
        });
    }

    let mut top_width = threshold;
    let mut levels = 1_usize;
    while top_width.checked_mul(2)? < target_width {
        top_width = top_width.checked_mul(2)?;
        levels += 1;
    }
    let top_size_est = ((top_width as f64 * super::LOG2_BASE[base - 2]) / 64.0) as usize + 2;
    let total_size = 2 * top_size_est + levels * 2;
    let mu_total_size = 2 * (top_size_est + 2) + levels * 4;
    let mut cache = DcPowCache {
        widths: TmpBuf::filled(levels, 0),
        sizes: TmpBuf::filled(levels, 0),
        value_offsets: TmpBuf::filled(levels, 0),
        mu_sizes: TmpBuf::filled(levels, 0),
        mu_offsets: TmpBuf::filled(levels, None),
        backing: TmpBuf::filled(total_size, 0),
        mu_backing: None,
    };

    let mut cursor = 0_usize;
    cache.value_offsets[0] = cursor;
    cache.widths[0] = threshold;
    cache.sizes[0] = compute_base_to_n(base, threshold, &mut cache.backing[cursor..]);
    cursor += cache.sizes[0] + 1;

    for level in 1..levels {
        let previous_offset = cache.value_offsets[level - 1];
        let previous_size = cache.sizes[level - 1];
        let next_offset = cursor;
        cache.value_offsets[level] = next_offset;
        cache.widths[level] = cache.widths[level - 1] * 2;
        let (previous, output) = cache.backing.split_at_mut(next_offset);
        let previous = &previous[previous_offset..previous_offset + previous_size];
        let size = multiply_into(previous, previous, output);
        let mut size = size;
        while size > 1 && cache.backing[next_offset + size - 1] == 0 {
            size -= 1;
        }
        cache.sizes[level] = size;
        cursor += size + 1;
    }

    if !cache
        .sizes
        .iter()
        .any(|size| *size >= BARRETT_LEVEL_THRESHOLD)
    {
        return Some(cache);
    }
    let mut mu_backing = TmpBuf::filled(mu_total_size, 0);
    let mut mu_cursor = 0_usize;
    for level in 0..levels {
        let divisor_size = cache.sizes[level];
        if divisor_size < BARRETT_LEVEL_THRESHOLD {
            continue;
        }
        let numerator_size = 2 * divisor_size + 2;
        let mut numerator = TmpBuf::filled(numerator_size, 0);
        numerator[2 * divisor_size + 1] = 1;
        let mut quotient = TmpBuf::filled(numerator_size - divisor_size + 2, 0);
        let mut remainder = TmpBuf::filled(numerator_size, 0);
        let divisor_offset = cache.value_offsets[level];
        let mut remainder_size = 0;
        let quotient_size = i_div_dispatch(
            numerator.as_ptr(),
            numerator_size,
            cache.backing[divisor_offset..].as_ptr(),
            divisor_size,
            quotient.as_mut_ptr(),
            remainder.as_mut_ptr(),
            &mut remainder_size,
        );
        let mut quotient_size = quotient_size;
        while quotient_size > 1 && quotient[quotient_size - 1] == 0 {
            quotient_size -= 1;
        }
        cache.mu_offsets[level] = Some(mu_cursor);
        cache.mu_sizes[level] = quotient_size;
        mu_backing[mu_cursor..mu_cursor + quotient_size]
            .copy_from_slice(&quotient[..quotient_size]);
        mu_cursor += quotient_size + 1;
    }
    cache.mu_backing = Some(mu_backing);
    Some(cache)
}

// Port of erts/emulator/beam/big.c (barrett_divmod), OTP-29.1.1.
fn barrett_divmod(
    value: &mut [u64],
    level: usize,
    cache: &DcPowCache,
    quotient: &mut [u64],
    remainder: &mut [u64],
) -> (usize, usize) {
    let divisor_offset = cache.value_offsets[level];
    let divisor_size = cache.sizes[level];
    let divisor = &cache.backing[divisor_offset..divisor_offset + divisor_size];
    let Some(mu_offset) = cache.mu_offsets[level] else {
        let mut remainder_size = 0;
        let quotient_size = i_div_dispatch(
            value.as_ptr(),
            value.len(),
            divisor.as_ptr(),
            divisor_size,
            quotient.as_mut_ptr(),
            remainder.as_mut_ptr(),
            &mut remainder_size,
        );
        return (quotient_size, remainder_size);
    };
    let mu_size = cache.mu_sizes[level];
    let mu_backing = cache.mu_backing.as_ref().unwrap();
    let mu = &mu_backing[mu_offset..mu_offset + mu_size];

    let mut value_size = value.len();
    while value_size > 1 && value[value_size - 1] == 0 {
        value_size -= 1;
    }
    let mut mu_size = mu.len();
    while mu_size > 1 && mu[mu_size - 1] == 0 {
        mu_size -= 1;
    }
    let value = &mut value[..value_size];
    let mu = &mu[..mu_size];
    if i_comp(value, divisor) == Ordering::Less {
        quotient[0] = 0;
        remainder[..value_size].copy_from_slice(value);
        return (1, value_size.max(1));
    }

    let quotient_offset = 2 * divisor_size + 1;
    let product_capacity = value_size + mu_size + 1 + BARRETT_MAX_CORRECTIONS;
    let mut product = TmpBuf::filled(product_capacity, 0);
    let product_size = multiply_into(value, mu, &mut product);
    let mut product_size = product_size;
    while product_size > 1 && product[product_size - 1] == 0 {
        product_size -= 1;
    }
    let quotient_in_product = product_size > quotient_offset;
    let mut quotient_size = if quotient_in_product {
        product_size - quotient_offset
    } else {
        quotient[0] = 0;
        1
    };
    let mut product_divisor = TmpBuf::filled(quotient_size + divisor_size + 1, 0);
    let product_divisor_size = if quotient_in_product {
        let quotient_hat = &product[quotient_offset..quotient_offset + quotient_size];
        if quotient_size == 1 && quotient_hat[0] == 0 {
            product_divisor[0] = 0;
            1
        } else {
            multiply_into(quotient_hat, divisor, &mut product_divisor)
        }
    } else {
        if quotient_size == 1 && quotient[0] == 0 {
            product_divisor[0] = 0;
            1
        } else {
            multiply_into(&quotient[..quotient_size], divisor, &mut product_divisor)
        }
    };
    let mut product_divisor_size = product_divisor_size;
    while product_divisor_size > 1 && product_divisor[product_divisor_size - 1] == 0 {
        product_divisor_size -= 1;
    }
    assert_ne!(
        i_comp(value, &product_divisor[..product_divisor_size]),
        Ordering::Less,
        "Barrett quotient estimate must not exceed the dividend"
    );
    let mut remainder_size = i_sub_raw(
        Digits::from_slice(value),
        Digits::from_slice(&product_divisor[..product_divisor_size]),
        remainder.as_mut_ptr(),
    );

    let mut corrections = 0_usize;
    while i_comp(&remainder[..remainder_size], divisor) != Ordering::Less {
        remainder_size = i_sub_ptr(
            remainder.as_ptr(),
            remainder_size,
            divisor.as_ptr(),
            divisor_size,
            remainder.as_mut_ptr(),
        );
        if quotient_in_product {
            quotient_size = d_add_in_place(&mut product[quotient_offset..], quotient_size);
        } else {
            quotient_size = d_add_in_place(quotient, quotient_size);
        }
        corrections += 1;
        assert!(
            corrections <= BARRETT_MAX_CORRECTIONS,
            "Barrett correction count exceeded erts bound"
        );
    }

    if quotient_in_product {
        quotient[..quotient_size]
            .copy_from_slice(&product[quotient_offset..quotient_offset + quotient_size]);
    }
    if remainder_size == 0 {
        remainder_size = 1;
    }
    (quotient_size, remainder_size)
}

// Port of erts/emulator/beam/big.c (D_add), OTP-29.1.1.
fn d_add_in_place(words: &mut [u64], size: usize) -> usize {
    let mut carry = 1_u64;
    let mut index = 0_usize;
    while carry != 0 {
        let (sum, overflow) = words[index].overflowing_add(carry);
        words[index] = sum;
        carry = u64::from(overflow);
        index += 1;
    }
    size.max(index)
}

// Port of erts/emulator/beam/big.c (write_big_dc_padded), OTP-29.1.1.
fn write_big_dc_padded(
    value: &mut [u64],
    base: usize,
    width: usize,
    cursor: &mut *mut u8,
    cache: &DcPowCache,
) -> usize {
    if width <= WRITE_BIG_DC_THRESHOLD {
        return write_big_simple(value, base, cursor, width);
    }
    let mut level = cache.widths.len();
    while level > 0 && cache.widths[level - 1] > width / 2 {
        level -= 1;
    }
    assert!(
        level != 0,
        "write_big_dc_padded requires a cached split power"
    );
    level -= 1;
    let power_offset = cache.value_offsets[level];
    let power_size = cache.sizes[level];
    let power = &cache.backing[power_offset..power_offset + power_size];
    let power_width = cache.widths[level];
    let high_width = width - power_width;
    if i_comp(value, power) == Ordering::Less {
        write_big_dc_padded(value, base, power_width, cursor, cache);
        for _ in 0..high_width {
            write_backward(cursor, b'0');
        }
        return width;
    }

    let quotient_capacity = value.len() - power_size + 1;
    let mut scratch = TmpBuf::filled(quotient_capacity + value.len(), 0);
    let (quotient, remainder) = scratch.split_at_mut(quotient_capacity);
    let (quotient_size, remainder_size) = barrett_divmod(value, level, cache, quotient, remainder);
    write_big_dc_padded(
        &mut remainder[..remainder_size],
        base,
        power_width,
        cursor,
        cache,
    );
    write_big_dc_padded(
        &mut quotient[..quotient_size],
        base,
        high_width,
        cursor,
        cache,
    );
    width
}

// Port of erts/emulator/beam/big.c (write_big_dc_top), OTP-29.1.1.
fn write_big_dc_top(
    value: &mut [u64],
    base: usize,
    cursor: &mut *mut u8,
    cache: &DcPowCache,
) -> usize {
    let mut level = cache.widths.len();
    while level > 0 {
        let candidate = level - 1;
        let offset = cache.value_offsets[candidate];
        let power = &cache.backing[offset..offset + cache.sizes[candidate]];
        if i_comp(value, power) != Ordering::Less {
            break;
        }
        level -= 1;
    }
    if level == 0 {
        return write_big_simple(value, base, cursor, 0);
    }
    let level = level - 1;
    let power_size = cache.sizes[level];
    let power_width = cache.widths[level];
    let quotient_capacity = value.len() - power_size + 1;
    let mut scratch = TmpBuf::filled(quotient_capacity + value.len(), 0);
    let (quotient, remainder) = scratch.split_at_mut(quotient_capacity);
    let (quotient_size, remainder_size) = barrett_divmod(value, level, cache, quotient, remainder);
    write_big_dc_padded(
        &mut remainder[..remainder_size],
        base,
        power_width,
        cursor,
        cache,
    );
    let high_size = write_big_dc_top(&mut quotient[..quotient_size], base, cursor, cache);
    high_size + power_width
}
