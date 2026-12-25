//! Bignum bit operations: and, or, xor, not and shifts, with two's-complement semantics on sign-magnitude digits.
//!
//! Port of erts/emulator/beam/big.c (`I_band`, `I_bor`, `I_bxor`, `big_bnot`, `big_lshift`), OTP-29.1.1.

use super::add_sub::d_add;
use super::add_sub::d_sub;
use super::{ArithError, ArithResult, NEG_BIG};
use super::{
    Output, big_norm, boxed_val, heap_frag_only_alloc, integer_size, read, small_to_big,
    with_integer, with_pair, write,
};
use arinsal_term::{HeapAlloc, ProcessHeap, Term};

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
pub(in super::super) enum BitOp {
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
pub(in super::super) fn bitwise(
    x: Term,
    y: Term,
    op: BitOp,
    heap: &mut ProcessHeap,
) -> ArithResult {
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

// Port of erts/emulator/beam/big.c (I_lshift), OTP-29.1.1.
pub(super) fn i_lshift_ptr(
    x: *const u64,
    xl: usize,
    shift: i64,
    negative: bool,
    result: *mut u64,
) -> usize {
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

// Port of erts/emulator/beam/big.c (I_bnot), OTP-29.1.1.
pub(in super::super) fn bnot(x: Term, heap: &mut ProcessHeap) -> ArithResult {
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
