//! Port of erts/emulator/beam/big.c (integer construction and arithmetic), OTP-29.1.1.
use super::{HeapBlockBuilder, TermBuilder};
use crate::bignum::{finish_result, normalized_integer_at, small_from_digits};
use crate::erl_vm_h::allocation_oom;
use crate::raw::{halloc_uninit, with_bignum_digits};
use crate::{HeapAlloc, MAX_SMALL, MIN_SMALL, NEG_BIG, POS_BIG, Term, TermError};

// Port of erts/emulator/beam/big.c (small_to_big), OTP-29.1.1.
fn small_to_big_words(value: i64) -> [u64; 2] {
    let negative = value < 0;
    [
        (1 << 6) | if negative { NEG_BIG } else { POS_BIG },
        value.unsigned_abs(),
    ]
}

fn with_integer_parts<R>(term: Term, body: impl FnOnce(&[u64], bool) -> R) -> Option<R> {
    if let Some(value) = term.as_small() {
        let digits = [value.unsigned_abs()];
        Some(body(&digits, value < 0))
    } else {
        with_bignum_digits(term, body)
    }
}

impl<'a, H: HeapAlloc + ?Sized> TermBuilder<'a, H> {
    /// Box a positive bignum from little-endian digits without normalising to a small.
    pub fn pos_bignum_from_digits(&mut self, digits: &[u64]) -> Term {
        self.pos_bignum_fill(digits.len(), |index| digits[index])
    }

    /// Allocate a positive bignum and store each digit once.
    ///
    /// Port of `HAlloc` plus the stores into `struct StackTrace` in
    /// erts/emulator/beam/beam_common.c:884-893, OTP-29.1.1. `digit_at` runs while the
    /// words are written; there is no separate zero-filled buffer.
    pub fn pos_bignum_fill(&mut self, digits: usize, digit_at: impl FnMut(usize) -> u64) -> Term {
        debug_assert!((1..=65_535).contains(&digits));
        let p = self.words(1 + digits);
        self.write_bignum(p, digits, false, digit_at);
        Term::from_ptr(p, 2)
    }

    /// Allocate a negative bignum with an exact digit count and store each digit once.
    ///
    /// Port of `make_neg_bignum_header` and the `StackTrace` allocation in
    /// erts/emulator/beam/bif.c:1675-1685, OTP-29.1.1.
    pub fn neg_bignum_fill(&mut self, digits: usize, digit_at: impl FnMut(usize) -> u64) -> Term {
        debug_assert!((1..=65_535).contains(&digits));
        let p = self.words(1 + digits);
        self.write_bignum(p, digits, true, digit_at);
        Term::from_ptr(p, 2)
    }

    /// Allocate a positive bignum header and leave the digits for the caller to fill.
    ///
    /// Port of `HAlloc` of `struct StackTrace` in beam_common.c:889-893, OTP-29.1.1.
    /// The digit words are stored directly in the reserved bignum.
    pub fn pos_bignum_reserve(&mut self, digits: usize) -> Term {
        debug_assert!((1..=65_535).contains(&digits));
        self.pos_bignum_fill(digits, |_| 0)
    }

    /// Reserve a positive bignum as an incremental heap block, without touching its digits.
    ///
    /// The caller must initialize every digit it will later read before exposing the term.
    /// Port of the `HAlloc` and header store for `struct StackTrace` in
    /// erts/emulator/beam/beam_common.c:889-893, OTP-29.1.1.
    pub fn pos_bignum_block(&mut self, digits: usize) -> HeapBlockBuilder {
        debug_assert!((1..=65_535).contains(&digits));
        let mut block = self.reserve_boxed_words(digits + 1, 0);
        block.write_header(((digits as u64) << 6) | POS_BIG);
        block
    }

    /// Allocate a positive bignum of `digits` words and store its first digits, leaving the rest
    /// for the caller. Same layout and contract as [`Self::pos_bignum_block`], in one `HAlloc`
    /// with plain stores.
    ///
    /// Port of `HAlloc` and the header and field stores of `struct StackTrace` in
    /// erts/emulator/beam/beam_common.c:889-897, OTP-29.1.1.
    #[inline(always)]
    pub fn pos_bignum_prefix<const N: usize>(&mut self, digits: usize, prefix: [u64; N]) -> Term {
        debug_assert!((N.max(1)..=65_535).contains(&digits));
        halloc_uninit(self.heap, digits + 1).pos_bignum_prefix_at(digits, prefix)
    }

    /// Select immediate or bignum storage for an `i64`.
    pub fn int_from_i64(&mut self, value: i64) -> Term {
        self.int_from_i128(i128::from(value))
    }
    /// Select immediate or bignum storage for an `i128`: a small when it fits, otherwise the
    /// one or two magnitude digits written straight into a bignum.
    // Port of erts/emulator/beam/erl_bif_unique.c (bld_unique_integer_term) and big.c
    // (erts_sint64_to_big), OTP-29.1.1.
    pub fn int_from_i128(&mut self, value: i128) -> Term {
        if let Some(small) = i64::try_from(value).ok().and_then(Term::small) {
            return small;
        }
        let negative = value < 0;
        let magnitude = value.unsigned_abs();
        let digits = magnitude.to_le_bytes();
        let (low, high) = digits.split_at(8);
        let low = u64::from_le_bytes(low.try_into().unwrap());
        let high = u64::from_le_bytes(high.try_into().unwrap());
        let digits = if high == 0 { 1 } else { 2 };
        let p = self.words(1 + digits);
        self.write_bignum(
            p,
            digits,
            negative,
            |index| if index == 0 { low } else { high },
        );
        Term::from_ptr(p, 2)
    }
    /// Select immediate or positive bignum storage for an unsigned integer.
    pub fn int_from_u64(&mut self, value: u64) -> Term {
        if value <= MAX_SMALL as u64 {
            return Term::small(value as i64).unwrap();
        }
        let p = self.words(2);
        self.write_bignum(p, 1, false, |index| if index == 0 { value } else { 0 });
        Term::from_ptr(p, 2)
    }
    /// Multiply two small integers using the temporary bignum used by `small_times`.
    ///
    /// Port of `small_times` in erts/emulator/beam/big.c and its stack-result copy in
    /// `erts_mixed_times`, erts/emulator/beam/erl_arith.c, OTP-29.1.1.
    pub fn small_times(&mut self, x: i64, y: i64) -> Result<Term, TermError> {
        if x == 0 || y == 0 {
            return Ok(Term::small(0).unwrap());
        }
        if x == 1 {
            return Term::small(y).ok_or(TermError::BadArg);
        }
        if y == 1 {
            return Term::small(x).ok_or(TermError::BadArg);
        }

        let negative = (x < 0) != (y < 0);
        let product = (x.unsigned_abs() as u128) * (y.unsigned_abs() as u128);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "big.c DMULc uses DLOW for the low ErtsDigit"
        )]
        let low = product as u64;
        let high = (product >> 64) as u64;
        let small_magnitude = if negative {
            MAX_SMALL as u64 + 1
        } else {
            MAX_SMALL as u64
        };
        if high == 0 && low <= small_magnitude {
            let value = if negative { -(low as i64) } else { low as i64 };
            return Ok(Term::small(value).unwrap());
        }

        let arity = if high == 0 { 1 } else { 2 };
        let mut temporary = [0_u64; 3];
        temporary[0] = ((arity as u64) << 6) | if negative { NEG_BIG } else { POS_BIG };
        temporary[1] = low;
        temporary[2] = high;

        let words = arity + 1;
        let p = self
            .heap
            .alloc_fragment_only(words)
            .unwrap_or_else(|| allocation_oom(words, 512));
        let mut block = HeapBlockBuilder::from_words(p, words);
        block.write_words(&temporary[..words]);
        Ok(block.finish())
    }

    /// Multiply boxed bignums and small integers directly into their result allocation.
    ///
    /// Port of `erts_mixed_times` in erts/emulator/beam/erl_arith.c and `big_times` in
    /// erts/emulator/beam/big.c, OTP-29.1.1.
    #[inline(always)]
    pub fn bignum_times(&mut self, a: Term, b: Term) -> Result<Term, TermError> {
        let mut operand_sizes = [0; 2];
        self.bignum_times_with_sizes(a, b, a.as_small(), b.as_small(), &mut operand_sizes)
    }

    /// Multiply two integers and add the third directly into one heap-fragment allocation.
    // Port of erts/emulator/beam/erl_arith.c:919-1013 (`erts_mul_add`) and
    // erts/emulator/beam/big.c:3854-3879 (`big_mul_add`), OTP-29.1.1.
    pub fn integer_mul_add(&mut self, a: Term, b: Term, c: Term) -> Result<Term, TermError> {
        let mut output = Err(TermError::BadArg);
        with_integer_parts(a, |x, x_negative| {
            with_integer_parts(b, |y, y_negative| {
                with_integer_parts(c, |z, z_negative| {
                    let allocated_words = x
                        .len()
                        .saturating_add(y.len())
                        .max(z.len())
                        .saturating_add(2);
                    let Some(block) = self.heap.alloc_fragment_only(allocated_words) else {
                        output = Err(TermError::SystemLimit);
                        return;
                    };
                    let digits = block.wrapping_add(1);
                    let (result_digits, negative) = crate::bignum::mul_add_into(
                        x, x_negative, y, y_negative, z, z_negative, digits,
                    );
                    if let Some(small) = small_from_digits(digits, result_digits, negative) {
                        self.heap.shrink_fragment_tail(block, allocated_words, 0);
                        output = Ok(small);
                        return;
                    }
                    if result_digits > 65_535 {
                        self.heap.shrink_fragment_tail(block, allocated_words, 0);
                        output = Err(TermError::SystemLimit);
                        return;
                    }
                    let term = finish_result(block, result_digits, negative);
                    let used_words = result_digits + 1;
                    if used_words < allocated_words {
                        self.heap
                            .shrink_fragment_tail(block, allocated_words, used_words);
                    }
                    output = Ok(term);
                })
                .unwrap_or_else(|| output = Err(TermError::BadArg));
            })
            .unwrap_or_else(|| output = Err(TermError::BadArg));
        })
        .ok_or(TermError::BadArg)?;
        output
    }

    /// Divide two integers into quotient and remainder using one fragment reservation.
    // Port of `erts_int_div_rem` in erts/emulator/beam/erl_arith.c and `big_div_rem` in
    // erts/emulator/beam/big.c, OTP-29.1.1.
    pub fn integer_div_rem(&mut self, a: Term, b: Term) -> Result<(Term, Term), TermError> {
        let mut output = Err(TermError::BadArg);
        with_integer_parts(a, |x, x_negative| {
            with_integer_parts(b, |y, y_negative| {
                if y.len() == 1 && y[0] == 0 {
                    output = Err(TermError::BadArg);
                    return;
                }
                let ordering = match x.len().cmp(&y.len()) {
                    std::cmp::Ordering::Equal => x.iter().rev().cmp(y.iter().rev()),
                    ordering => ordering,
                };
                match ordering {
                    std::cmp::Ordering::Less => {
                        output = Ok((Term::small(0).unwrap(), a));
                        return;
                    }
                    std::cmp::Ordering::Equal => {
                        let quotient =
                            Term::small(if x_negative == y_negative { 1 } else { -1 }).unwrap();
                        output = Ok((quotient, Term::small(0).unwrap()));
                        return;
                    }
                    std::cmp::Ordering::Greater => {}
                }

                let quotient_digits = x.len() - y.len() + 1;
                let quotient_words = quotient_digits + 1;
                let remainder_words = x.len() + 1;
                let Some(allocated_words) = quotient_words.checked_add(remainder_words) else {
                    output = Err(TermError::SystemLimit);
                    return;
                };
                let Some(fragment) = self.heap.alloc_fragment_only(allocated_words) else {
                    output = Err(TermError::SystemLimit);
                    return;
                };
                let quotient_buffer = fragment.wrapping_add(1);
                let remainder_header = fragment.wrapping_add(quotient_words);
                let remainder_buffer = remainder_header.wrapping_add(1);
                let (quotient_size, remainder_size) =
                    crate::bignum_div::div_rem_into(x, y, quotient_buffer, remainder_buffer);
                let (quotient, quotient_used) = normalized_integer_at(
                    fragment,
                    quotient_buffer,
                    quotient_size,
                    x_negative != y_negative,
                );
                let (remainder, remainder_used) = normalized_integer_at(
                    remainder_header,
                    remainder_buffer,
                    remainder_size,
                    x_negative,
                );

                if remainder_used == 0 {
                    self.heap
                        .shrink_fragment_tail(fragment, allocated_words, quotient_used);
                } else {
                    if quotient_used < quotient_words {
                        let hole_words = quotient_words - quotient_used;
                        crate::raw::write_heap_filler(
                            fragment.wrapping_add(quotient_used),
                            hole_words,
                        );
                    }
                    self.heap.shrink_fragment_tail(
                        fragment,
                        allocated_words,
                        quotient_words + remainder_used,
                    );
                }
                output = Ok((quotient, remainder));
            })
            .unwrap_or_else(|| output = Err(TermError::BadArg));
        })
        .ok_or(TermError::BadArg)?;
        output
    }

    /// Multiply and return the operand sizes already read by the tag dispatch.
    ///
    /// Port of `erts_mixed_times` and `big_times` in `erl_arith.c` and `big.c`, OTP-29.1.1.
    #[inline(always)]
    pub fn bignum_times_with_sizes(
        &mut self,
        a: Term,
        b: Term,
        a_small: Option<i64>,
        b_small: Option<i64>,
        operand_sizes: &mut [usize; 2],
    ) -> Result<Term, TermError> {
        *operand_sizes = [0; 2];
        match (a_small, b_small) {
            (Some(small), None) => with_bignum_digits(b, |digits, negative| {
                if small == 0 {
                    return Ok(Term::small(0).unwrap());
                }
                if small == 1 {
                    return Ok(b);
                }
                let digit_count = digits.len();
                operand_sizes[0] = 1;
                operand_sizes[1] = digit_count;
                let temporary = small_to_big_words(small);
                self.bignum_product(
                    &temporary[1..],
                    digits,
                    (small < 0) != negative,
                    digit_count + 3,
                )
            })
            .ok_or(TermError::BadArg)?,
            (None, Some(small)) => with_bignum_digits(a, |digits, negative| {
                if small == 0 {
                    return Ok(Term::small(0).unwrap());
                }
                if small == 1 {
                    return Ok(a);
                }
                let digit_count = digits.len();
                operand_sizes[0] = digit_count;
                operand_sizes[1] = 1;
                let temporary = small_to_big_words(small);
                self.bignum_product(
                    digits,
                    &temporary[1..],
                    negative != (small < 0),
                    digit_count + 3,
                )
            })
            .ok_or(TermError::BadArg)?,
            (None, None) => with_bignum_digits(a, |x, x_negative| {
                with_bignum_digits(b, |y, y_negative| {
                    operand_sizes[0] = x.len();
                    operand_sizes[1] = y.len();
                    self.bignum_product(x, y, x_negative != y_negative, x.len() + y.len() + 1)
                })
                .ok_or(TermError::BadArg)?
            })
            .ok_or(TermError::BadArg)?,
            (Some(_), Some(_)) => Err(TermError::BadArg),
        }
    }

    fn bignum_product(
        &mut self,
        x: &[u64],
        y: &[u64],
        negative: bool,
        allocated_words: usize,
    ) -> Result<Term, TermError> {
        // Port of erl_arith.c:43-49 (`maybe_shrink`) and big.c:3827 (`big_times`), OTP-29.1.1.
        // The caller has already computed BIG_NEED_SIZE from the operand sizes.
        // Keep that exact reservation and trim only after big_norm reports the result arity.
        let p = self
            .heap
            .alloc_fragment_only(allocated_words)
            .unwrap_or_else(|| allocation_oom(allocated_words, 512));
        let r = p.wrapping_add(1);
        let result_digits = crate::bignum::times_into(x, y, r);

        if let Some(small) = small_from_digits(r, result_digits, negative) {
            self.heap.shrink_fragment_tail(p, allocated_words, 0);
            return Ok(small);
        }

        if result_digits > 65_535 {
            self.heap.shrink_fragment_tail(p, allocated_words, 0);
            return Err(TermError::SystemLimit);
        }

        let term = finish_result(p, result_digits, negative);
        let used_words = result_digits + 1;
        if used_words < allocated_words {
            self.heap
                .shrink_fragment_tail(p, allocated_words, used_words);
        }
        Ok(term)
    }

    /// Select immediate or bignum storage from little-endian `ErtsDigit` words.
    // Port of erts/emulator/beam/big.c (big_norm), OTP-29.1.1.
    pub fn int_from_digits(&mut self, digits: &[u64], negative: bool) -> Result<Term, TermError> {
        self.int_from_digit_count(digits.len(), negative, |index| digits[index])
    }

    /// Select immediate or bignum storage from little-endian magnitude bytes.
    // Port of erts/emulator/beam/big.c (bytes_to_big / big_norm), OTP-29.1.1.
    pub fn int_from_bytes(&mut self, bytes: &[u8], negative: bool) -> Result<Term, TermError> {
        let digits = bytes.len().div_ceil(8);
        self.int_from_digit_count(digits, negative, |index| {
            let start = index * 8;
            let end = (start + 8).min(bytes.len());
            let mut digit = 0_u64;
            for byte in bytes[start..end].iter().rev() {
                digit = (digit << 8) | u64::from(*byte);
            }
            digit
        })
    }

    /// Select immediate or bignum storage from big-endian magnitude bytes.
    // Port of erts/emulator/beam/erl_bif_binary.c (do_decode_unsigned), OTP-29.1.1.
    pub fn int_from_bytes_be(&mut self, bytes: &[u8], negative: bool) -> Result<Term, TermError> {
        let digits = bytes.len().div_ceil(8);
        self.int_from_digit_count(digits, negative, |index| {
            let end = bytes.len() - index * 8;
            let start = end.saturating_sub(8);
            bytes[start..end]
                .iter()
                .fold(0_u64, |digit, byte| (digit << 8) | u64::from(*byte))
        })
    }

    fn int_from_digit_count(
        &mut self,
        digits: usize,
        negative: bool,
        mut digit_at: impl FnMut(usize) -> u64,
    ) -> Result<Term, TermError> {
        let mut significant = digits;
        while significant != 0 && digit_at(significant - 1) == 0 {
            significant -= 1;
        }
        if significant == 0 {
            return Ok(Term::small(0).unwrap());
        }
        if significant == 1 {
            let magnitude = digit_at(0);
            let small_limit = if negative {
                MIN_SMALL.unsigned_abs()
            } else {
                MAX_SMALL as u64
            };
            if magnitude <= small_limit {
                let integer = magnitude as i64;
                return Ok(Term::small(if negative { -integer } else { integer }).unwrap());
            }
        }
        if significant > 65_535 {
            return Err(TermError::SystemLimit);
        }
        let p = self.words(1 + significant);
        self.write_bignum(p, significant, negative, digit_at);
        Ok(Term::from_ptr(p, 2))
    }

    fn write_bignum(
        &mut self,
        p: *mut u64,
        digits: usize,
        negative: bool,
        mut digit_at: impl FnMut(usize) -> u64,
    ) {
        let mut block = HeapBlockBuilder::from_words(p, digits + 1);
        block.write_header(((digits as u64) << 6) | if negative { NEG_BIG } else { POS_BIG });
        for index in 0..digits {
            block.write_word(digit_at(index));
        }
    }
}
