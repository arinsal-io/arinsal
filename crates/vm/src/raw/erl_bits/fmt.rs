//! Integer formatting for binary construction.
// Port of erts/emulator/beam/erl_bits.c (fmt_small_be, fmt_small_le, fmt_big_be, fmt_big_le,
// restore_and_shift, erts_bs_put_integer_be, erts_bs_put_integer_le), OTP-29.1.1.

use arinsal_term::Term;

/// `NBYTES(x)`.
#[inline(always)]
fn nbytes(bits: usize) -> usize {
    bits.div_ceil(8)
}

/// `MAKE_MASK(n)`.
#[inline(always)]
fn make_mask(n: usize) -> u64 {
    (1u64 << n).wrapping_sub(1)
}

/// `MASK_BITS(src, dst, mask)`.
#[inline(always)]
fn mask_bits(src: u64, dst: u8, mask: u64) -> u8 {
    ((src & mask) | (u64::from(dst) & !mask)) as u8
}

/// `SUBc(a, c, b)`: one byte of the two's complement of a bignum magnitude.
#[inline(always)]
fn subc(a: u8, c: &mut bool) -> u8 {
    let y = a.wrapping_sub(u8::from(!*c));
    *c = y <= a;
    !y
}

/// `FMT_COPY_VAL(dst, ddir, val, sz)` with `ddir == -1`: bytes `buf[..=last]`, last first.
#[inline(always)]
fn copy_val_rev(buf: &mut [u8], mut val: i64) -> i64 {
    for byte in buf.iter_mut().rev() {
        *byte = val as u8;
        val >>= 8;
    }
    val
}

// Port of erts/emulator/beam/erl_bits.c (fmt_small_be), OTP-29.1.1.
fn fmt_small_be(buf: &mut [u8], arg: i64, num_bits: usize) {
    debug_assert!(num_bits != 0);
    let mut num_bytes = nbytes(num_bits);
    let bit_offset = num_bits & 7;
    let mut val = arg;
    if bit_offset != 0 {
        buf[num_bytes - 1] = (val << (8 - bit_offset)) as u8;
        num_bytes -= 1;
        val >>= bit_offset;
    }
    copy_val_rev(&mut buf[..num_bytes], val);
}

// Port of erts/emulator/beam/erl_bits.c (fmt_small_le), OTP-29.1.1.
fn fmt_small_le(buf: &mut [u8], arg: i64, num_bits: usize) {
    debug_assert!(num_bits != 0);
    let num_bytes = nbytes(num_bits) - 1;
    let bit_offset = num_bits & 7;
    let mut val = arg;
    for byte in &mut buf[..num_bytes] {
        *byte = val as u8;
        val >>= 8;
    }
    buf[num_bytes] = if bit_offset != 0 {
        (val << (8 - bit_offset)) as u8
    } else {
        val as u8
    };
}

// Port of erts/emulator/beam/erl_bits.c (fmt_big_be), OTP-29.1.1.
fn fmt_big_be(buf: &mut [u8], digits: &[u64], sign: bool, num_bits: usize) {
    debug_assert!(num_bits != 0);
    let mut num_bytes = nbytes(num_bits);
    let ds = digits.len() * 8;
    let mut n = num_bytes.min(ds);
    let offs = num_bits & 7;
    // `buf += num_bytes - 1`: `at` is one past the next byte to write.
    let mut at = num_bytes;
    num_bytes -= n;
    let offs = if offs != 0 { 8 - offs } else { 0 };
    let mut dp = digits.iter();
    let mut acc: u64 = 0;
    let mut c = false;
    let mut put = |at: &mut usize, byte: u8, c: &mut bool| {
        *at -= 1;
        buf[*at] = if sign { subc(byte, c) } else { byte };
    };
    while n >= 8 {
        let d = *dp.next().expect("bignum digit");
        acc |= d << offs;
        put(&mut at, acc as u8, &mut c);
        acc = d >> (8 - offs);
        for _ in 0..7 {
            put(&mut at, acc as u8, &mut c);
            acc >>= 8;
        }
        n -= 8;
    }
    if n != 0 {
        acc |= *dp.next().expect("bignum digit") << offs;
        while n > 0 {
            put(&mut at, acc as u8, &mut c);
            acc >>= 8;
            n -= 1;
        }
    }
    for _ in 0..num_bytes {
        put(&mut at, acc as u8, &mut c);
        acc >>= 8;
    }
}

// Port of erts/emulator/beam/erl_bits.c (fmt_big_le), OTP-29.1.1.
fn fmt_big_le(buf: &mut [u8], digits: &[u64], sign: bool, num_bits: usize) {
    debug_assert!(num_bits != 0);
    let mut num_bytes = nbytes(num_bits);
    let ds = digits.len() * 8;
    let mut n = num_bytes.min(ds);
    let offs = num_bits & 7;
    num_bytes -= n;
    let mut at = 0;
    let mut c = false;
    let mut put = |at: &mut usize, byte: u8, c: &mut bool| {
        buf[*at] = if sign { subc(byte, c) } else { byte };
        *at += 1;
    };
    let mut dp = digits.iter();
    while n >= 8 {
        let mut d = *dp.next().expect("bignum digit");
        for _ in 0..8 {
            put(&mut at, d as u8, &mut c);
            d >>= 8;
        }
        n -= 8;
    }
    if n != 0 {
        let mut d = *dp.next().expect("bignum digit");
        while n > 0 {
            put(&mut at, d as u8, &mut c);
            d >>= 8;
            n -= 1;
        }
    }
    for _ in 0..num_bytes {
        put(&mut at, 0, &mut c);
    }
    // Adjust MSB.
    if offs != 0 {
        buf[at - 1] <<= 8 - offs;
    }
}

// Port of erts/emulator/beam/erl_bits.c (restore_and_shift), OTP-29.1.1.
fn restore_and_shift(buf: &mut [u8], orig_byte: u8, bit_offset: usize, num_bits: usize) {
    let rshift = bit_offset;
    let lshift = 8 - bit_offset;
    let deoffs = (bit_offset + num_bits) & 7;
    let lmask = make_mask(8 - bit_offset);
    let count = (num_bits - lshift) / 8;
    let mut at = 0;
    let mut bits = u64::from(buf[at]);
    let bits1 = bits >> rshift;
    buf[at] = mask_bits(bits1, orig_byte, lmask);
    at += 1;
    for _ in 0..count {
        let bits1 = bits << lshift;
        bits = u64::from(buf[at]);
        buf[at] = (bits1 | (bits >> rshift)) as u8;
        at += 1;
    }
    if deoffs != 0 {
        let rmask = make_mask(deoffs) << (8 - deoffs);
        let mut bits1 = bits << lshift;
        if (rmask << rshift) & 0xff != 0 {
            bits = u64::from(buf[at]);
            bits1 |= bits >> rshift;
        }
        buf[at] = mask_bits(bits1, buf[at], rmask);
    }
}

/// `erts_bs_put_integer_be` / `erts_bs_put_integer_le` after `num_bits == 0`: format `arg`
/// at `bit_offset` of `iptr` (`dst_bin + BYTE_OFFSET(bin_offset)`); false when `arg` is not
/// an integer.
// Port of erts/emulator/beam/erl_bits.c (erts_bs_put_integer_be, erts_bs_put_integer_le),
// OTP-29.1.1.
pub(super) fn put_integer(
    iptr: &mut [u8],
    bit_offset: usize,
    arg: Term,
    num_bits: usize,
    little: bool,
) -> bool {
    if let Some(val) = arg.as_small() {
        let rbits = 8 - bit_offset;
        if bit_offset == 0 {
            if num_bits <= 8 {
                // All bits are in the same byte.
                iptr[0] = (((val as u64) & make_mask(num_bits)) << (rbits - num_bits)) as u8;
            } else if little {
                fmt_small_le(iptr, val, num_bits);
            } else {
                fmt_small_be(iptr, val, num_bits);
            }
        } else if bit_offset + num_bits <= 8 {
            // All bits are in the same byte.
            let b = u64::from(iptr[0]) & (0xff << rbits);
            iptr[0] = (b | (((val as u64) & make_mask(num_bits)) << (rbits - num_bits))) as u8;
        } else if !little {
            // Big-endian, more than one byte, not aligned: the bits up to the next byte
            // boundary first, then `fmt_small_be` for the rest.
            let shift_count = num_bits - rbits;
            let mut b = u64::from(iptr[0]) & (0xff << rbits);
            if shift_count < 64 {
                b |= ((val >> shift_count) as u64) & make_mask(rbits);
            } else if val < 0 {
                // Simulate sign extension.
                b |= make_mask(rbits);
            }
            iptr[0] = b as u8;
            fmt_small_be(&mut iptr[1..], val, shift_count);
        } else if num_bits & 7 == 0 {
            // Little-endian, not aligned, whole bytes: a partial byte, complete bytes, and a
            // final partial byte.
            let mut val = val;
            let rshift = bit_offset;
            let lshift = rbits;
            let lmask = make_mask(rbits);
            let count = (num_bits - rbits) / 8;
            let mut bits = val as u64;
            let bits1 = bits >> rshift;
            iptr[0] = mask_bits(bits1, iptr[0], lmask);
            let mut at = 1;
            val >>= 8;
            for _ in 0..count {
                let bits1 = bits << lshift;
                bits = (val as u64) & 0xff;
                iptr[at] = (bits1 | (bits >> rshift)) as u8;
                at += 1;
                val >>= 8;
            }
            iptr[at] = (bits << lshift) as u8;
        } else {
            // Format byte-aligned in the binary itself, then restore the first byte's
            // leading bits and shift everything right.
            let b = iptr[0];
            fmt_small_le(iptr, val, num_bits);
            restore_and_shift(iptr, b, bit_offset, num_bits);
        }
        return true;
    }
    arinsal_term::raw::with_bignum_digits(arg, |digits, sign| {
        if bit_offset == 0 {
            if little {
                fmt_big_le(iptr, digits, sign, num_bits);
            } else {
                fmt_big_be(iptr, digits, sign, num_bits);
            }
        } else if bit_offset + num_bits <= 8 {
            // All bits are in the same byte.
            let rbits = 8 - bit_offset;
            let val = if sign {
                digits[0].wrapping_neg()
            } else {
                digits[0]
            };
            let b = u64::from(iptr[0]) & (0xff << rbits);
            iptr[0] = (b | ((val & make_mask(num_bits)) << (rbits - num_bits))) as u8;
        } else {
            let b = iptr[0];
            if little {
                fmt_big_le(iptr, digits, sign, num_bits);
            } else {
                fmt_big_be(iptr, digits, sign, num_bits);
            }
            restore_and_shift(iptr, b, bit_offset, num_bits);
        }
    })
    .is_some()
}
