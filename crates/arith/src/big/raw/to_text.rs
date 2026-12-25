//! Bignum and small integer to text in bases 2..36, with divide-and-conquer conversion for large values.
//!
//! Port of erts/emulator/beam/big.c (`erts_big_to_string`, `write_big`, `build_dc_powers`,
//! `barrett_divmod`) and the integer printing in erts/emulator/beam/utils.c, OTP-29.1.1.

use super::add_sub::i_sub_raw;
use super::decimal;
use super::div::d_div;
use super::div::i_div_dispatch;
use super::div::i_sub_ptr;
use super::mul::i_operation_mul;
use super::{Digits, i_comp};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_term::raw::with_bignum_digits;
use arinsal_term::{MAX_SMALL, Term};
use std::cmp::Ordering;
use std::mem::MaybeUninit;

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
