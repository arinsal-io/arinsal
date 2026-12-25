//! Heap-word arithmetic for OTP bignums.
//!
//! Port of `BIG_V`, `BIG_SIGN`, `BIG_SIZE`, `BIG_DIGIT`, and the digit routines in
//! `erts/emulator/beam/big.h`, `big.c`, and the integer conversions in `utils.c`, OTP-29.1.1.

use super::{
    ArithError, ArithResult, DIGITS_PER_SIGNED_INT, LARGEST_POWER_OF_BASE, LOG2_BASE, NEG_BIG,
    POS_BIG, decimal, with_text_buffer,
};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem};
use arinsal_term::raw::with_bignum_digits;
use arinsal_term::{HeapAlloc, ProcessHeap, Term};
use std::cmp::Ordering;

mod add_sub;
pub(crate) use add_sub::{mixed_plus, unary_minus};
pub(super) use add_sub::{plus_minus, plus_small};
mod mul;
pub(crate) use mul::mixed_times;
pub(super) use mul::mul_add;
use mul::{maybe_shrink, unsigned_small};
mod bitwise;
pub(crate) use bitwise::lshift;
pub(super) use bitwise::{BitOp, bitwise, bnot};
mod div;
pub(super) use div::div_rem;
mod convert;
pub(super) use convert::{
    byte_count, compare, copy_sign, from_bytes, from_digits, from_double, from_i64, from_u64,
    to_bytes, to_double, to_i64, to_i128, ucompare,
};
mod to_text;
pub use to_text::{TmpBuf, sint_to_buf};
pub(crate) use to_text::{
    big_integer_estimate, buf_to_intlist, erts_big_to_binary_bytes, erts_big_to_list,
    erts_big_to_string,
};

pub(crate) const BIG_ARITY_MAX: usize = 65_535;
const FLOAT: u64 = 0x18;
const TAG_BOXED: u64 = 2;
const TAG_IMMED1: u64 = 3;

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

// Port of erts/emulator/beam/erl_term.h (GET_DOUBLE), OTP-29.1.1.
fn get_double(ptr: *const u64) -> f64 {
    f64::from_bits(read(ptr, 1))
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
