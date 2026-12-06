//! Iterative comparison and object sizing.
// Port of erts/emulator/beam/utils.c, OTP-29.1.1.
use crate::FunRef;
use crate::raw::estack::{ErtsEStack, read_size_word};
use crate::raw::{
    Cons, WStackDefault, WordStack, boxed_header, boxed_word, eq_array_words,
    eq_boxed_payload_words, eq_map_arrays, fun_view, hashmap_iterator_init, hashmap_iterator_next,
    record_view,
};
use crate::stack::{EStack, WStack};
use crate::{
    ARITY, EXTERNAL_PID, EXTERNAL_PORT, EXTERNAL_REF, FLOAT, FUN, HEAP_BITS, Identity, MAP,
    NEG_BIG, POS_BIG, RECORD, REF, SUB_BITS, Term, TermKind, global_atoms,
};
use smallvec::SmallVec;
use std::mem::MaybeUninit;

/// Add two small integers, preserving their tag and detecting 60-bit overflow.
#[inline]
pub fn small_add(a: Term, b: Term) -> Option<Term> {
    let (a, b) = (a.bits(), b.bits());
    if a & 15 != 15 || b & 15 != 15 {
        return None;
    }
    let sum = a.wrapping_add(b).wrapping_sub(15);
    if ((a ^ sum) & (b ^ sum) & (1 << 63)) != 0 {
        None
    } else {
        Some(Term(sum))
    }
}
/// Subtract two small integers with overflow detection.
#[inline]
pub fn small_sub(a: Term, b: Term) -> Option<Term> {
    let (a, b) = (a.bits(), b.bits());
    if a & 15 != 15 || b & 15 != 15 {
        return None;
    }
    let difference = a.wrapping_sub(b).wrapping_add(15);
    if ((a ^ b) & (a ^ difference) & (1 << 63)) != 0 {
        None
    } else {
        Some(Term(difference))
    }
}
/// Multiply two small integers with overflow detection.
#[inline]
pub fn small_mul(a: Term, b: Term) -> Option<Term> {
    a.as_small()?
        .checked_mul(b.as_small()?)
        .and_then(Term::small)
}

fn number(term: Term) -> Option<Number> {
    if let Some(n) = term.as_small() {
        return Some(Number::Integer(Integer::Small(n)));
    }
    let h = term.header()?;
    // SAFETY: A live boxed number is laid out according to its header.
    let p = unsafe { term.raw_ptr() };
    match h & 63 {
        FLOAT => {
            // SAFETY: A float reserves header plus one payload word.
            Some(Number::Float(f64::from_bits(unsafe { *p.add(1) })))
        }
        POS_BIG | NEG_BIG => {
            let mut digits = SmallVec::new();
            term.with_bignum_digits_mut(|words| digits.extend_from_slice(words))?;
            Some(Number::Integer(Integer::Big {
                negative: h & 63 == NEG_BIG,
                digits,
            }))
        }
        _ => None,
    }
}
enum Number {
    Integer(Integer),
    Float(f64),
}
enum Integer {
    Small(i64),
    Big {
        negative: bool,
        digits: SmallVec<[u64; 4]>,
    },
}
impl Integer {
    fn negative(&self) -> bool {
        match self {
            Self::Small(n) => *n < 0,
            Self::Big { negative, .. } => *negative,
        }
    }

    fn zero(&self) -> bool {
        match self {
            Self::Small(n) => *n == 0,
            Self::Big { digits, .. } => digits.is_empty() || digits.iter().all(|d| *d == 0),
        }
    }

    fn magnitude_len(&self) -> usize {
        match self {
            Self::Small(n) => usize::from(*n != 0),
            Self::Big { digits, .. } => digits.len(),
        }
    }

    fn magnitude_digit(&self, index: usize) -> u64 {
        match self {
            Self::Small(n) => {
                if index == 0 {
                    n.unsigned_abs()
                } else {
                    0
                }
            }
            Self::Big { digits, .. } => digits.get(index).copied().unwrap_or(0),
        }
    }
}

/// `x < y ? -1 : x > y ? 1 : 0`, the three-way result of erts' `I_comp`, `erts_float_comp` and
/// the `a < b ? -1 : 1` branches of `erts_cmp_compound`.
#[inline(always)]
fn sign3<T: PartialOrd>(x: T, y: T) -> isize {
    (x > y) as isize - (x < y) as isize
}

// Port of erts/emulator/beam/big.c (I_comp), OTP-29.1.1: size first, then digits from the top.
fn cmp_magnitude(a: &Integer, b: &Integer) -> isize {
    let alen = a.magnitude_len();
    let blen = b.magnitude_len();
    if alen != blen {
        return sign3(alen, blen);
    }
    for index in (0..alen).rev() {
        let (x, y) = (a.magnitude_digit(index), b.magnitude_digit(index));
        if x != y {
            return sign3(x, y);
        }
    }
    0
}

/// Compare integer magnitudes without considering signs.
///
/// Port of erts/emulator/beam/erl_arith.c:1208 (`big_ucomp`), OTP-29.1.1.
pub fn integer_magnitude_cmp(a: Term, b: Term) -> Option<isize> {
    match (number(a)?, number(b)?) {
        (Number::Integer(a), Number::Integer(b)) => Some(cmp_magnitude(&a, &b)),
        _ => None,
    }
}

fn integer_cmp(a: &Integer, b: &Integer) -> isize {
    if a.zero() && b.zero() {
        return 0;
    }
    match (a.negative(), b.negative()) {
        (true, false) => -1,
        (false, true) => 1,
        (negative, _) => {
            let order = cmp_magnitude(a, b);
            if negative { -order } else { order }
        }
    }
}

fn integer_float_cmp(n: &Integer, f: f64) -> isize {
    if f.is_nan() {
        return -1;
    }
    if f.is_infinite() {
        return if f.is_sign_positive() { -1 } else { 1 };
    }
    if f == 0.0 {
        return if n.zero() {
            0
        } else if n.negative() {
            -1
        } else {
            1
        };
    }
    let n_negative = n.negative();
    let f_negative = f.is_sign_negative();
    if n_negative != f_negative {
        return if n_negative { -1 } else { 1 };
    }

    // Compare unsigned limb magnitudes with the exact IEEE-754 significand.
    let bits = f.to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i32;
    let mantissa = bits & ((1_u64 << 52) - 1);
    let (significand, shift) = if exponent == 0 {
        (mantissa, -1074)
    } else {
        (mantissa | (1_u64 << 52), exponent - 1023 - 52)
    };
    let magnitude_order = if shift >= 0 {
        let shift = shift as usize;
        let base = shift / 64;
        let offset = shift % 64;
        let shifted = (significand as u128) << offset;
        let low = shifted as u64;
        let high = (shifted >> 64) as u64;
        let high_index = if high != 0 { base + 1 } else { base };
        let size_order = sign3(n.magnitude_len(), high_index + 1);
        if size_order != 0 {
            size_order
        } else {
            let mut order = 0;
            for index in (0..=high_index).rev() {
                let float_digit = if index == base {
                    low
                } else if index == base + 1 {
                    high
                } else {
                    0
                };
                let digit = n.magnitude_digit(index);
                if digit != float_digit {
                    order = sign3(digit, float_digit);
                    break;
                }
            }
            order
        }
    } else {
        let fractional_bits = (-shift) as usize;
        let float_exponent =
            (63 - significand.leading_zeros() as usize) as i32 - fractional_bits as i32;
        if n.zero() {
            -1
        } else if float_exponent < 0 {
            1
        } else {
            let integer_bits = (n.magnitude_len() - 1) * 64
                + (64 - n.magnitude_digit(n.magnitude_len() - 1).leading_zeros() as usize);
            let float_bits = float_exponent as usize + 1;
            let bits_order = sign3(integer_bits, float_bits);
            if bits_order != 0 {
                bits_order
            } else {
                let floor = significand >> fractional_bits;
                let floor_order = cmp_magnitude(n, &Integer::Small(floor as i64));
                if floor_order != 0 {
                    floor_order
                } else {
                    let fractional_mask = (1_u64 << fractional_bits) - 1;
                    if significand & fractional_mask == 0 {
                        0
                    } else {
                        -1
                    }
                }
            }
        }
    };
    if n_negative {
        -magnitude_order
    } else {
        magnitude_order
    }
}
// Port of erts/emulator/beam/erl_utils.h (erts_float_exact_sortable, erts_float_comp),
// OTP-29.1.1: exact order sorts the IEEE bits as unsigned (-0.0 < 0.0), loose order is `<`/`==`.
#[inline(always)]
fn float_cmp(a: f64, b: f64, exact: bool) -> isize {
    if exact {
        let sortable = |f: f64| {
            let bits = f.to_bits();
            if bits >> 63 != 0 {
                !bits
            } else {
                bits ^ (1 << 63)
            }
        };
        sign3(sortable(a), sortable(b))
    } else {
        sign3(a, b)
    }
}

fn number_cmp(a: Term, b: Term, exact: bool) -> isize {
    // erts dispatches by the boxed numeric header before decoding either payload.
    // Exact ordering can therefore resolve integer/float pairs without reading them.
    // Port of erts/emulator/beam/utils.c:2110-2144 (erts_cmp_compound), OTP-29.1.1.
    if let (Some(a_header), Some(b_header)) = (a.header(), b.header()) {
        let (a_tag, b_tag) = (a_header & 63, b_header & 63);
        if matches!(a_tag, POS_BIG | NEG_BIG) && matches!(b_tag, POS_BIG | NEG_BIG) {
            return bignum_cmp(a, b, a_tag == NEG_BIG, b_tag == NEG_BIG)
                .expect("both terms have bignum headers");
        }
    }
    if exact {
        let a_float = a.header().is_some_and(|header| header & 63 == FLOAT);
        let b_float = b.header().is_some_and(|header| header & 63 == FLOAT);
        if a_float != b_float {
            return if a_float { 1 } else { -1 };
        }
    }
    match (number(a).unwrap(), number(b).unwrap()) {
        (Number::Integer(a), Number::Integer(b)) => integer_cmp(&a, &b),
        (Number::Float(a), Number::Float(b)) => float_cmp(a, b, exact),
        (Number::Integer(_), Number::Float(_)) if exact => -1,
        (Number::Float(_), Number::Integer(_)) if exact => 1,
        (Number::Integer(a), Number::Float(b)) => integer_float_cmp(&a, b),
        (Number::Float(a), Number::Integer(b)) => -integer_float_cmp(&b, a),
    }
}

// Port of erts/emulator/beam/big.c:3375-3391 (big_comp), OTP-29.1.1.
// Compare the heap digits in place; materializing another digit vector adds two copies.
fn bignum_cmp(a: Term, b: Term, a_negative: bool, b_negative: bool) -> Option<isize> {
    if a_negative != b_negative {
        return Some(if a_negative { -1 } else { 1 });
    }
    let magnitude = a.with_bignum_digits_mut(|left| {
        b.with_bignum_digits_mut(|right| {
            if left.len() != right.len() {
                return sign3(left.len(), right.len());
            }
            for (x, y) in left.iter().rev().zip(right.iter().rev()) {
                if x != y {
                    return sign3(*x, *y);
                }
            }
            0
        })
    })??;
    Some(if a_negative { -magnitude } else { magnitude })
}

// Port of erts/emulator/beam/erl_bits.h:560 (erts_cmp_bits) and erl_bits.c:2293 (erts_cmp_bits__),
// OTP-29.1.1, as the length-then-bits order of erts_cmp_compound's bitstring case. The offsets
// belong to the compared bitstrings, including SUB_BITS views over a byte-aligned literal or
// reference binary.
fn bits_cmp(a: Term, b: Term, eq_only: bool) -> isize {
    // SAFETY: comparison requires both owning heaps to remain live.
    let a = unsafe { a.binary_ref().unwrap() };
    // SAFETY: comparison requires both owning heaps to remain live.
    let b = unsafe { b.binary_ref().unwrap() };
    let length_order = sign3(a.bit_len(), b.bit_len());
    if eq_only && length_order != 0 {
        return length_order;
    }
    let common_bits = a.bit_len().min(b.bit_len());
    let (a_start, b_start) = (a.start_bit(), b.start_bit());
    if (a_start | b_start | common_bits).is_multiple_of(8) {
        let a_bytes = &a.bytes()[a_start / 8..][..common_bits / 8];
        let b_bytes = &b.bytes()[b_start / 8..][..common_bits / 8];
        // The slice order is `sys_memcmp`: its Ordering is the memcmp sign (-1/0/1).
        let order = a_bytes.cmp(b_bytes);
        if order.is_ne() {
            return order as isize;
        }
    } else {
        for i in 0..common_bits {
            let a_bit = (a.bytes()[(a_start + i) / 8] >> (7 - (a_start + i) % 8)) & 1;
            let b_bit = (b.bytes()[(b_start + i) / 8] >> (7 - (b_start + i) % 8)) & 1;
            if a_bit != b_bit {
                return sign3(a_bit, b_bit);
            }
        }
    }
    length_order
}
/// Bitstring equality: the sizes first, then the bits.
// Port of erts/emulator/beam/utils.c (eq: HEAP_BITS_SUBTAG / SUB_BITS_SUBTAG, `a_size == b_size`
// before `erts_cmp_bits`) and erl_bits.h (erts_cmp_bits), OTP-29.1.1.
fn bits_eq(a: Term, b: Term) -> bool {
    // SAFETY: comparison requires both owning heaps to remain live.
    let (a_ref, b_ref) = unsafe { (a.binary_ref().unwrap(), b.binary_ref().unwrap()) };
    let size = a_ref.bit_len();
    if size != b_ref.bit_len() {
        return false;
    }
    let (a_start, b_start) = (a_ref.start_bit(), b_ref.start_bit());
    if (a_start | b_start | size).is_multiple_of(8) {
        return a_ref.bytes()[a_start / 8..][..size / 8]
            == b_ref.bytes()[b_start / 8..][..size / 8];
    }
    bits_cmp(a, b, true) == 0
}
pub(crate) struct Children {
    ptr: *const u64,
    next: usize,
    end: usize,
}
impl Iterator for Children {
    type Item = Term;
    #[inline]
    fn next(&mut self) -> Option<Term> {
        if self.next == self.end {
            return None;
        }
        // SAFETY: children() derives this range from a live, initialized term.
        let child = unsafe { Term(*self.ptr.add(self.next)) };
        self.next += 1;
        Some(child)
    }
}
pub(crate) fn children(term: Term) -> Children {
    if term.bits() & 3 == 1 {
        return Children {
            // SAFETY: the caller keeps the cons cell live.
            ptr: unsafe { term.raw_ptr() },
            next: 0,
            end: 2,
        };
    }
    if let Some(header) = term.header() {
        // SAFETY: the caller keeps the boxed object live and initialized.
        let ptr = unsafe { term.raw_ptr() };
        if header & 63 == crate::MAP {
            // Port of erts/emulator/beam/copy.c:88 (`size_object_x`), OTP-29.1.1.
            // Map children are laid out directly after the raw node header fields.
            let map_type = (header >> 6) & 3;
            // SAFETY: `ptr` points to a live, initialized map object.
            let end = unsafe { crate::hamt::boxed_object_words(header, ptr) };
            return Children {
                ptr,
                next: if map_type == 1 { 1 } else { 2 },
                end,
            };
        }
        // SAFETY: the header determines initialized term-bearing slots.
        let range = unsafe { crate::hamt::boxed_term_range(header, ptr) };
        return Children {
            ptr,
            next: range.start,
            end: range.end,
        };
    }
    Children {
        ptr: std::ptr::null(),
        next: 0,
        end: 0,
    }
}

/// Whether `needle` occurs anywhere in the heap terms reachable from `root`.
///
/// Port of `prio_queue_check_recv_marks` in erts/emulator/beam/erl_proc_sig_queue.c:9139-9297,
/// OTP-29.1.1. The explicit work stack follows list cells, tuple fields, function environments,
/// and map nodes without encoding or copying the message.
pub fn term_contains(root: Term, needle: Term) -> bool {
    let mut work = EStack::<16>::new();
    work.push(root);
    while let Some(term) = work.pop() {
        // `prio_queue_check_recv_marks` only compares reference terms against receive marks.
        if term.classify() == crate::TermKind::Ref && exact_eq(term, needle) {
            return true;
        }
        work.extend(children(term));
    }
    false
}
/// Number of words needed for a deep copy, counting shared objects each time.
/// Port of `erts/emulator/beam/copy.c:88` (`size_object_x`), OTP-29.1.1.
pub fn size_object(root: Term) -> usize {
    size_object_x(root, None)
}

/// Words a literal-aware copy needs: literals outside the purge area are not copied.
/// Port of erts/emulator/beam/copy.c:88 (size_object_x with a litopt), OTP-29.1.1.
pub fn size_object_litopt(root: Term, literals: &crate::LiteralAreas) -> usize {
    size_object_x(root, Some(literals))
}

/// Flat size of `obj`. Sharing is not collapsed. Literals outside the purge area
/// contribute nothing when `litopt` is set.
/// Port of erts/emulator/beam/copy.c:88 (`size_object_x`), OTP-29.1.1.
pub(crate) fn size_object_x(mut obj: Term, litopt: Option<&crate::LiteralAreas>) -> usize {
    let mut sum = 0usize;
    let (literal_start, literal_end) = litopt.map_or((0, 0), |_| crate::literal::literal_area());
    let literal_size = literal_end - literal_start;
    // DECLARE_ESTACK uses DEF_ESTACK_SIZE (global.h:322).
    let mut default = [MaybeUninit::uninit(); 16];
    let mut stack = ErtsEStack::new(&mut default);

    'walk: loop {
        'pop_next: {
            if obj.0 & 1 == 0 {
                if obj.0 & 2 == 0 {
                    size_object_bad_tag(obj);
                }
                let mut ptr = (obj.0 & !7) as *const u64;
                if litopt.is_some_and(|areas| {
                    let address = ptr as usize;
                    address.wrapping_sub(literal_start) < literal_size
                        && !areas.in_purge_area(address)
                }) {
                    break 'pop_next;
                }
                let hdr = read_size_word(ptr);
                debug_assert_eq!(hdr & 3, 0);
                match hdr & 63 {
                    crate::ARITY | crate::RECORD => {
                        let mut arity = (hdr >> 6) as usize;
                        debug_assert!(arity > 0 || hdr & 63 != crate::RECORD);
                        // Empty tuple is the global literal and adds no words (copy.c:130).
                        if arity == 0 {
                            debug_assert!(litopt.is_none() && obj == crate::global_empty_tuple());
                            break 'pop_next;
                        }
                        sum += arity + 1;
                        while arity > 1 {
                            arity -= 1;
                            ptr = ptr.wrapping_add(1);
                            obj = Term(read_size_word(ptr));
                            if !obj.is_immed() {
                                stack.push(obj);
                            }
                        }
                        obj = Term(read_size_word(ptr.wrapping_add(1)));
                    }
                    crate::FUN => {
                        // ERL_FUN_SIZE is 2 (thing word + entry); env is the flexible tail.
                        let nfree = ((hdr >> 16) & 255) as usize;
                        sum += 2 + nfree;
                        let env = ptr.wrapping_add(2);
                        for i in 1..nfree {
                            obj = Term(read_size_word(env.wrapping_add(i)));
                            if !obj.is_immed() {
                                stack.push(obj);
                            }
                        }
                        if nfree > 0 {
                            obj = Term(read_size_word(env));
                        } else {
                            break 'pop_next;
                        }
                    }
                    crate::MAP => match (hdr >> 6) & 3 {
                        0 => {
                            let n = read_size_word(ptr.wrapping_add(1)) as usize + 1;
                            sum += n + 2;
                            ptr = ptr.wrapping_add(2);
                            for _ in 0..n {
                                obj = Term(read_size_word(ptr));
                                ptr = ptr.wrapping_add(1);
                                if !obj.is_immed() {
                                    stack.push(obj);
                                }
                            }
                            break 'pop_next;
                        }
                        1..=3 => {
                            let mut sz = ((hdr >> 16) as u16).count_ones() as usize;
                            let hdr_arity = ((hdr >> 8) & 0xff) as usize;
                            sum += 1 + sz + hdr_arity;
                            let head = ptr.wrapping_add(1 + hdr_arity);
                            if sz == 0 {
                                break 'pop_next;
                            }
                            while sz > 1 {
                                sz -= 1;
                                obj = Term(read_size_word(head.wrapping_add(sz)));
                                if !obj.is_immed() {
                                    stack.push(obj);
                                }
                            }
                            obj = Term(read_size_word(head));
                        }
                        _ => unreachable!(),
                    },
                    crate::SUB_BITS => {
                        let orig = read_size_word(ptr.wrapping_add(4));
                        let underlying = (orig & !7) as *const u64;
                        if read_size_word(underlying) == (2 << 6) | crate::BIN_REF {
                            // Sub-bits and its BinRef are one unit (copy.c:224-230).
                            sum += 8;
                        } else {
                            // Match context over a heap bitstring: the copy is a
                            // heap bitstring of the window, not the context (copy.c:233-238).
                            debug_assert!(crate::is_match_context(obj));
                            let end = read_size_word(ptr.wrapping_add(3)) as usize;
                            let start = read_size_word(ptr.wrapping_add(2)) as usize;
                            sum += heap_bits_words(end - start);
                        }
                        break 'pop_next;
                    }
                    _ => {
                        sum += ((hdr >> 6) as usize) + 1;
                        break 'pop_next;
                    }
                }
            } else if obj.0 & 2 != 0 {
                break 'pop_next;
            } else {
                let ptr = (obj.0 & !7) as *const u64;
                if litopt.is_some_and(|areas| {
                    let address = ptr as usize;
                    address.wrapping_sub(literal_start) < literal_size
                        && !areas.in_purge_area(address)
                }) {
                    break 'pop_next;
                }
                sum += 2;
                obj = Term(read_size_word(ptr));
                if !obj.is_immed() {
                    stack.push(obj);
                }
                obj = Term(read_size_word(ptr.wrapping_add(1)));
            }
            continue 'walk;
        }
        if stack.is_empty() {
            return sum;
        }
        obj = stack.pop();
    }
}

#[cold]
#[inline(never)]
fn size_object_bad_tag(obj: Term) -> ! {
    crate::erl_init::erts_exit(
        crate::erl_init::ExitMode::Abort,
        &format!("size_object: bad tag for {:#x}", obj.0),
    )
}

#[inline]
fn heap_bits_words(num_bits: usize) -> usize {
    // Port of erl_bits.h:156-161 (`heap_bits_size`).
    let nbytes = num_bits.div_ceil(8);
    2 + nbytes.div_ceil(8)
}

#[cfg(test)]
#[test]
fn size_object_estack_growth_matches_erts() {
    use crate::{TermBuilder, VecHeap};
    use std::io::ErrorKind;

    let output = match arinsal_test_child::timeout()
        .args([
            "30",
            "erl",
            "+S",
            "1:1",
            "-noshell",
            "-eval",
            r#"Leaf = [{7}|{8}], lists:foreach(fun(N) ->
                io:format("~B~n", [erts_debug:flat_size(erlang:make_tuple(N, Leaf))])
            end, [0, 1, 17, 18, 257, 258]), halt()."#,
        ])
        .output()
    {
        Ok(output) => output,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            eprintln!("skipping: timeout unavailable");
            return;
        }
        Err(error) => panic!("could not run reference erl: {error}"),
    };
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    arinsal_alloc::typed::configure(1, 0).unwrap();
    crate::init_global_literals();
    let mut source = VecHeap::new();
    let mut builder = TermBuilder::new(&mut source);
    let head = builder.tuple(&[Term::small(7).unwrap()]).unwrap();
    let tail = builder.tuple(&[Term::small(8).unwrap()]).unwrap();
    let leaf = builder.cons(head, tail);

    let mut sizes = std::str::from_utf8(&output.stdout).unwrap().lines();
    for width in [0, 1, 17, 18, 257, 258] {
        let term = builder.tuple(&vec![leaf; width]).unwrap();
        let expected = sizes.next().unwrap().parse::<usize>().unwrap();
        similar_asserts::assert_eq!(size_object(term), expected, "tuple width {width}");

        let mut destination = VecHeap::new();
        let copy = crate::copy_term(term, &mut destination);
        assert!(exact_eq(term, copy), "tuple width {width}");
        similar_asserts::assert_eq!(destination.used_words(), expected, "tuple width {width}");
    }
    assert!(sizes.next().is_none());
}

/// `erts_debug:size_shared/1`: words with sharing preserved, ignoring every literal.
/// Port of erts/emulator/beam/copy.c:319 (size_shared), OTP-29.1.1.
pub fn size_shared(root: Term) -> usize {
    size_object_inner(
        root,
        true,
        std::collections::HashSet::new(),
        LiteralSkip::All,
        None,
    )
}

/// Which literal objects a sizing or copying traversal leaves in place.
#[derive(Clone, Copy)]
pub(crate) enum LiteralSkip {
    /// Copy literals like ordinary heap objects (`size_object`, `copy_struct`).
    None,
    /// Keep literals outside the collector's purge area (`litopt`).
    Kept(crate::LiteralAreas),
    /// Keep every literal (`size_shared`).
    All,
}

impl LiteralSkip {
    // erts expands erts_is_literal inline (global.h:1572 macro), OTP-29.1.1.
    #[inline]
    pub(crate) fn skips(self, address: u64) -> bool {
        match self {
            Self::None => false,
            Self::Kept(literals) => literals.keeps(address),
            Self::All => crate::literal::is_literal_address(address as usize),
        }
    }
}

/// Number of words needed by a deep copy that preserves object aliases.
/// Port of erts/emulator/beam/copy.c:1111 (copy_shared_calculate), OTP-29.1.1.
pub fn size_object_preserving_sharing(root: Term) -> usize {
    size_object_preserving_sharing_after(root, [])
}

/// Count words not already visited by a shared-copy operation.
pub fn size_object_preserving_sharing_after(
    root: Term,
    seen: impl IntoIterator<Item = u64>,
) -> usize {
    size_object_inner(
        root,
        true,
        seen.into_iter().collect(),
        LiteralSkip::None,
        None,
    )
}

pub(crate) fn size_object_inner(
    root: Term,
    preserve_sharing: bool,
    mut visited: std::collections::HashSet<u64>,
    skip: LiteralSkip,
    unshared_literals: Option<&crate::LiteralAreas>,
) -> usize {
    // Sharing preservation is `copy_shared_calculate`. The default copier is
    // `size_object_x` and does not build a visited set (copy.c:88).
    if !preserve_sharing {
        return match skip {
            LiteralSkip::None => size_object_x(root, None),
            LiteralSkip::Kept(areas) => size_object_x(root, Some(&areas)),
            LiteralSkip::All => {
                size_object_with_prior(root, false, &mut visited, None, skip, unshared_literals)
            }
        };
    }
    size_object_with_prior(
        root,
        preserve_sharing,
        &mut visited,
        None,
        skip,
        unshared_literals,
    )
}

/// Like `size_object_inner`, but objects already copied by earlier roots of the
/// same shared-copy operation (`prior`) are looked up in place instead of being
/// re-collected into a fresh set per root (quadratic over a large message queue).
pub(crate) fn size_object_with_prior(
    root: Term,
    preserve_sharing: bool,
    visited: &mut std::collections::HashSet<u64>,
    prior: Option<&std::collections::HashMap<u64, Term>>,
    skip: LiteralSkip,
    unshared_literals: Option<&crate::LiteralAreas>,
) -> usize {
    let seen_before = |address: u64| prior.is_some_and(|p| p.contains_key(&address));
    let mut size = 0;
    // Most copied terms (table rows, small messages) fit inline: no allocation per call.
    let mut stack: EStack<32> = EStack::new();
    let mut current = Some(root);
    while let Some(mut term) = current.take().or_else(|| stack.pop()) {
        while term.bits() & 3 == 1 {
            // SAFETY: every traversed cons cell is live and initialized. An
            // adjacent predecessor is read only after its tagged tail proves
            // that it is the next cell in this list.
            unsafe {
                let mut ptr = term.raw_ptr();
                loop {
                    if skip.skips(ptr as usize as u64) {
                        term = Term::NIL;
                        break;
                    }
                    // Port of erts/emulator/beam/copy.c:1164-1170 (copy_shared_calculate
                    // adds size_object of a copied literal), OTP-29.1.1.
                    if preserve_sharing
                        && unshared_literals.is_some_and(|l| l.is_literal(ptr as usize as u64))
                    {
                        size += size_object(Term(ptr as u64 | 1));
                        term = Term::NIL;
                        break;
                    }
                    if preserve_sharing
                        && (seen_before(ptr as usize as u64)
                            || !visited.insert(ptr as usize as u64))
                    {
                        term = Term::NIL;
                        break;
                    }
                    size += 2;
                    let head = Term(*ptr);
                    if head.is_pointer() {
                        stack.push(head);
                    }
                    let tail = Term(*ptr.add(1));
                    if tail.bits() != (ptr as u64).wrapping_sub(16) | 1 {
                        term = tail;
                        break;
                    }
                    ptr = ptr.sub(2);
                }
            }
        }
        if term.bits() == crate::global_empty_tuple().bits() {
            continue;
        }
        if let Some(h) = term.header() {
            if skip.skips(term.bits() & !7) {
                continue;
            }
            if preserve_sharing && unshared_literals.is_some_and(|l| l.is_literal(term.bits() & !7))
            {
                size += size_object(term);
                continue;
            }
            if preserve_sharing
                && (seen_before(term.bits() & !7) || !visited.insert(term.bits() & !7))
            {
                continue;
            }
            // SAFETY: term is live and its boxed header describes the allocation.
            let words = unsafe { crate::boxed_object_words(h, term.raw_ptr()) };
            size += words;
            stack.extend(children(term).filter(|child| child.is_pointer()));
        }
    }
    size
}
/// An internal pid, port or reference belongs to `erts_this_node`; `Term::identity` leaves its
/// node unset, so comparisons against external identities substitute the local node first.
// Port of erts/emulator/beam/utils.c:1749-1830 (erts_cmp_compound: anode = erts_this_node), OTP-29.1.1.
fn localize_identity(identity: Identity) -> Identity {
    let (name, creation) = crate::node_table::this_node();
    match identity {
        Identity::Pid {
            node,
            creation: 0,
            index,
            serial,
        } if node == crate::atoms::NONAME => Identity::Pid {
            node: name,
            creation,
            index,
            serial,
        },
        Identity::Port {
            node,
            creation: 0,
            id,
        } if node == crate::atoms::NONAME => Identity::Port {
            node: name,
            creation,
            id,
        },
        Identity::Ref {
            node,
            creation: 0,
            ids,
        } if node == crate::atoms::NONAME => Identity::Ref {
            node: name,
            creation,
            ids,
        },
        other => other,
    }
}

// Port of erts/emulator/beam/utils.c (CMP_NODES and the pid/port/ref cases of erts_cmp_compound),
// OTP-29.1.1: `RETURN_NEQ(erts_cmp_atoms(sysname))`, then `creation < ? -1 : 1`.
#[inline]
fn cmp_nodes(an: crate::Atom, ac: u32, bn: crate::Atom, bc: u32) -> isize {
    if an != bn {
        return global_atoms().cmp_atoms(an, bn);
    }
    sign3(ac, bc)
}

fn identity_cmp(a: Identity, b: Identity) -> isize {
    match (localize_identity(a), localize_identity(b)) {
        (
            Identity::Pid {
                node: an,
                creation: ac,
                index: ai,
                serial: aser,
            },
            Identity::Pid {
                node: bn,
                creation: bc,
                index: bi,
                serial: bser,
            },
        ) => {
            if aser != bser {
                return sign3(aser, bser);
            }
            if ai != bi {
                return sign3(ai, bi);
            }
            cmp_nodes(an, ac, bn, bc)
        }
        (
            Identity::Port {
                node: an,
                creation: ac,
                id: ai,
            },
            Identity::Port {
                node: bn,
                creation: bc,
                id: bi,
            },
        ) => {
            let nodes = cmp_nodes(an, ac, bn, bc);
            if nodes != 0 { nodes } else { sign3(ai, bi) }
        }
        (
            Identity::Ref {
                node: an,
                creation: ac,
                mut ids,
            },
            Identity::Ref {
                node: bn,
                creation: bc,
                ids: mut other,
            },
        ) => {
            while ids.last() == Some(&0) && ids.len() > 1 {
                ids.pop();
            }
            while other.last() == Some(&0) && other.len() > 1 {
                other.pop();
            }
            let nodes = cmp_nodes(an, ac, bn, bc);
            if nodes != 0 {
                return nodes;
            }
            if ids.len() != other.len() {
                return sign3(ids.len(), other.len());
            }
            for (x, y) in ids.iter().rev().zip(other.iter().rev()) {
                if x != y {
                    return sign3(*x, *y);
                }
            }
            0
        }
        _ => 0,
    }
}
/// Alias for the number of words in a flattened copy.
pub fn flat_size(term: Term) -> usize {
    size_object(term)
}
/// Compare Erlang terms in term order. Port of `utils.c:1654` (`erts_cmp`),
/// OTP-29.1.1, for the implemented term classes.
#[inline]
pub fn cmp(a: Term, b: Term) -> isize {
    // Port of erts/emulator/beam/erl_utils.h (erts_cmp), OTP-29.1.1: atoms and small integers
    // are compared inline; everything else goes to the out-of-line erts_cmp_compound.
    if let (Some(x), Some(y)) = (a.as_atom(), b.as_atom()) {
        return if a == b {
            0
        } else {
            global_atoms().cmp_atoms(x, y)
        };
    }
    if let (Some(x), Some(y)) = (a.as_small(), b.as_small()) {
        return (x - y) as isize;
    }
    if let (Some(x), Some(y)) = (a.float_value(), b.float_value()) {
        return float_cmp(x, y, false);
    }
    cmp_compound(a, b, false, false)
}
/// Compare Erlang terms using exact numeric ordering, including nested terms.
///
/// This is the ordering used by `erts_internal:cmp_term/2` and map keys.
pub fn cmp_exact(a: Term, b: Term) -> isize {
    // Keep the same immediate path as cmp before constructing the compound work stack.
    if let (Some(left), Some(right)) = (a.as_atom(), b.as_atom()) {
        return global_atoms().cmp_atoms(left, right);
    }
    if let (Some(left), Some(right)) = (a.as_small(), b.as_small()) {
        return (left - right) as isize;
    }
    if let (Some(left), Some(right)) = (a.float_value(), b.float_value()) {
        return float_cmp(left, right, true);
    }
    if let Some(order) = cmp_tuple_immediates(a, b) {
        return order;
    }
    cmp_compound(a, b, true, false)
}

// Port of utils.c:2466-2491 (erts_cmp_compound, term_array), OTP-29.1.1.
// erts scans equal tuple fields and resolves atom/small pairs before scheduling a continuation.
#[inline]
fn cmp_tuple_immediates(a: Term, b: Term) -> Option<isize> {
    if a.classify() != TermKind::Tuple || b.classify() != TermKind::Tuple {
        return None;
    }
    // SAFETY: callers retain both tuple terms and their owning heaps for this comparison.
    let (left, right) = unsafe { (a.tuple_ref().unwrap(), b.tuple_ref().unwrap()) };
    let size = sign3(left.len(), right.len());
    if size != 0 {
        return Some(size);
    }
    for index in 0..left.len() {
        let (Some(a), Some(b)) = (left.get(index), right.get(index)) else {
            unreachable!("tuple arity bounds its elements");
        };
        if a == b {
            continue;
        }
        if let (Some(a), Some(b)) = (a.as_atom(), b.as_atom()) {
            let order = global_atoms().cmp_atoms(a, b);
            if order != 0 {
                return Some(order);
            }
            continue;
        }
        if let (Some(a), Some(b)) = (a.as_small(), b.as_small()) {
            let order = sign3(a, b);
            if order != 0 {
                return Some(order);
            }
            continue;
        }
        return None;
    }
    Some(0)
}

/// Compares compound terms. In equality mode, only the distinction from `Equal` matters.
pub fn cmp_compound(a: Term, b: Term, exact: bool, eq_only: bool) -> isize {
    // Port of erts/emulator/beam/utils.c:1658-2735 (erts_cmp_compound), OTP-29.1.1.
    let mut pending = CmpStack::new();
    let (mut a, mut b, mut exact) = (a, b, exact);
    'term: loop {
        macro_rules! resolve_order {
            ($order:expr) => {{
                match pending.resume_result($order, exact, eq_only) {
                    CmpAction::Compare(left, right, next_exact) => {
                        a = left;
                        b = right;
                        exact = next_exact;
                        continue 'term;
                    }
                    CmpAction::Return(order) => return order,
                }
            }};
        }
        if a == b {
            match pending.resume_result(0, exact, eq_only) {
                CmpAction::Compare(left, right, next_exact) => {
                    a = left;
                    b = right;
                    exact = next_exact;
                    continue 'term;
                }
                CmpAction::Return(order) => return order,
            }
        }

        // Port of the immediate fast paths in erts/emulator/beam/utils.c:1723-1739,
        // OTP-29.1.1. They also apply after a list or nested compound advances its pair.
        if let (Some(left), Some(right)) = (a.as_atom(), b.as_atom()) {
            resolve_order!(global_atoms().cmp_atoms(left, right));
        }
        if let (Some(left), Some(right)) = (a.as_small(), b.as_small()) {
            resolve_order!(sign3(left, right));
        }
        // Port of the primary-list dispatch in erts/emulator/beam/utils.c:1827-1850,
        // OTP-29.1.1. Common list pairs stay in the tail-recursive path without classifying
        // both terms on every cons cell.
        if a.bits() & 3 == 1 {
            if b.bits() & 3 != 1 {
                resolve_order!(TermKind::List as isize - b.classify() as isize);
            }
            // SAFETY: both list cells remain live on their owning heaps for this comparison.
            let (left_head, left_tail) = unsafe { a.cons_ref().unwrap() };
            // SAFETY: both list cells remain live on their owning heaps for this comparison.
            let (right_head, right_tail) = unsafe { b.cons_ref().unwrap() };
            if left_head != right_head {
                pending
                    .work
                    .push_words([right_tail.bits(), left_tail.bits()]);
                a = left_head;
                b = right_head;
            } else {
                a = left_tail;
                b = right_tail;
            }
            continue 'term;
        }
        if b.bits() & 3 == 1 && !a.header().is_some_and(|header| header & 63 == ARITY) {
            resolve_order!(a.classify() as isize - TermKind::List as isize);
        }
        // Port of the TAG_PRIMARY_BOXED/ARITYVAL path in erts_cmp_compound,
        // erts/emulator/beam/utils.c:1856-1877, OTP-29.1.1.
        if let Some(header) = a.header()
            && header & 63 == ARITY
        {
            if b.header().is_none_or(|other| other & 63 != ARITY) {
                resolve_order!(TermKind::Tuple as isize - b.classify() as isize);
            }
            // SAFETY: both tuple payloads remain live on their owning heaps.
            let (av, bv) = unsafe { (a.tuple_ref().unwrap(), b.tuple_ref().unwrap()) };
            // The arity word is the tuple length; erts compares it before walking elements.
            let arity_order = sign3(av.len(), bv.len());
            if arity_order != 0 {
                resolve_order!(arity_order);
            }
            match first_cmp_words(av.words(), bv.words(), 0) {
                Err(order) => resolve_order!(order),
                Ok(None) => resolve_order!(0),
                Ok(Some((index, left_term, right_term))) => {
                    let next = index + 1;
                    if next < av.len() {
                        pending.push_array(&av.words()[next..], &bv.words()[next..]);
                    }
                    a = left_term;
                    b = right_term;
                    continue 'term;
                }
            }
        }
        let ak = a.classify();
        let bk = b.classify();
        let c = ak as isize - bk as isize;
        if c != 0 {
            resolve_order!(c);
        }
        if ak == TermKind::Map {
            let a_hashmap = a.is_hashmap();
            let b_hashmap = b.is_hashmap();
            let layout_order = a_hashmap as isize - b_hashmap as isize;
            if layout_order != 0 {
                resolve_order!(layout_order);
            }
            let size_order = sign3(crate::hamt::len(a), crate::hamt::len(b));
            if size_order != 0 {
                resolve_order!(size_order);
            }
            if a_hashmap {
                match pending.start_hashmap(a, b, exact) {
                    CmpAction::Compare(left, right, next_exact) => {
                        a = left;
                        b = right;
                        exact = next_exact;
                        continue 'term;
                    }
                    CmpAction::Return(order) => resolve_order!(order),
                }
            } else {
                pending.start_flatmap(a, b, &mut exact);
                resolve_order!(0);
            }
        }
        let c = match ak {
            TermKind::Number => number_cmp(a, b, exact),
            TermKind::Atom => global_atoms().cmp_atoms(a.as_atom().unwrap(), b.as_atom().unwrap()),
            TermKind::Nil => 0,
            TermKind::Pid | TermKind::Port | TermKind::Ref => {
                identity_cmp(a.identity().unwrap(), b.identity().unwrap())
            }
            TermKind::List => unreachable!("list terms use the primary-tag fast path"),
            TermKind::Tuple => unreachable!("tuples use the primary-tag path"),
            TermKind::Bitstring => bits_cmp(a, b, eq_only),
            TermKind::Record => {
                // SAFETY: both record definitions and instances remain live.
                let av = unsafe { a.record_ref().unwrap() };
                // SAFETY: both record definitions and instances remain live.
                let bv = unsafe { b.record_ref().unwrap() };
                let atoms = global_atoms();
                let mut c = atoms.cmp_atoms(av.module(), bv.module());
                if c == 0 {
                    c = atoms.cmp_atoms(av.name(), bv.name());
                }
                if c == 0 {
                    c = av.is_exported() as isize - bv.is_exported() as isize;
                }
                if c == 0 {
                    c = sign3(av.len(), bv.len());
                }
                if c != 0 {
                    resolve_order!(c);
                }
                // Port of erts/emulator/beam/erl_record.c:696-769, OTP-29.1.1.
                for i in 0..av.len() {
                    let ai = av.sorted_index(i).unwrap();
                    let bi = bv.sorted_index(i).unwrap();
                    let c = global_atoms().cmp_atoms(av.key(ai).unwrap(), bv.key(bi).unwrap());
                    if c != 0 {
                        resolve_order!(c);
                    }
                }
                for i in (0..av.len()).rev() {
                    let ai = av.sorted_index(i).unwrap();
                    let bi = bv.sorted_index(i).unwrap();
                    let left = av.value(ai).unwrap();
                    let right = bv.value(bi).unwrap();
                    if left != right {
                        pending.work.push_words([
                            right.bits(),
                            left.bits(),
                            op_word(RECORD_VALUE_PAIR),
                        ]);
                    }
                }
                0
            }
            TermKind::Fun => {
                // SAFETY: both owning heaps retain their fun entries.
                let av = unsafe { a.fun_ref().unwrap() };
                // SAFETY: both owning heaps retain their fun entries.
                let bv = unsafe { b.fun_ref().unwrap() };
                match (av, bv) {
                    (
                        FunRef::Local {
                            entry: ae,
                            free_vars: af,
                        },
                        FunRef::Local {
                            entry: be,
                            free_vars: bf,
                        },
                    ) => {
                        let mut c = global_atoms().cmp_atoms(ae.module, be.module);
                        if c == 0 {
                            c = sign3(ae.index, be.index);
                        }
                        if c == 0 {
                            c = sign3(ae.old_uniq, be.old_uniq);
                        }
                        if c == 0 {
                            c = sign3(af.len(), bf.len());
                        }
                        if c != 0 {
                            resolve_order!(c);
                        }
                        match first_cmp_words(af, bf, 0) {
                            Err(order) => resolve_order!(order),
                            Ok(None) => 0,
                            Ok(Some((index, left_term, right_term))) => {
                                let next = index + 1;
                                if next < af.len() {
                                    pending.push_array(&af[next..], &bf[next..]);
                                }
                                a = left_term;
                                b = right_term;
                                continue 'term;
                            }
                        }
                    }
                    (FunRef::Export { entry: ae }, FunRef::Export { entry: be }) => {
                        let atoms = global_atoms();
                        let mut c = atoms.cmp_atoms(ae.module(), be.module());
                        if c == 0 {
                            c = atoms.cmp_atoms(ae.function(), be.function());
                        }
                        if c == 0 {
                            c = sign3(ae.arity(), be.arity());
                        }
                        c
                    }
                    (FunRef::Local { .. }, FunRef::Export { .. }) => -1,
                    (FunRef::Export { .. }, FunRef::Local { .. }) => 1,
                }
            }
            TermKind::Map => unreachable!("maps are handled by the map work-stack paths"),
            _ => sign3(a.bits(), b.bits()),
        };
        if c != 0 {
            resolve_order!(c);
        }
        a = b;
    }
}

// Port of erts/emulator/beam/utils.c:1661-1671 (cmp_map_state), OTP-29.1.1.
struct CmpMapState {
    rollback: usize,
    was_exact: bool,
    atom_keys: u64,
    ap: u64,
    bp: u64,
    min_key: Term,
    cmp_res: isize,
}

enum CmpAction {
    Compare(Term, Term, bool),
    Return(isize),
}

// Port of WSTACK_DECLARE(stack) and PSTACK_DECLARE(map_stack, 1) in
// erts/emulator/beam/utils.c:1688-1701, OTP-29.1.1. Tagged continuation entries and terms share
// one WSTACK; map iterator frames stay in the separate PSTACK.
// Port of WSTACK_DECLARE/PSTACK_DECLARE in global.h:493-517, OTP-29.1.1.
struct CmpStack {
    work: WStack<u64, 16>,
    b_stack: WStack<u64, 16>,
    map_frames: WStack<CmpMapState, 1>,
}

const TERM_ARRAY_OP: u64 = 0;
const SWITCH_EXACT_OFF: u64 = 1;
const CMP_HASHMAP_PHASE1_KEYS_OP: u64 = 2;
const CMP_HASHMAP_PHASE1_MIN_KEY_OP: u64 = 3;
const CMP_HASHMAP_PHASE1_VALUES_OP: u64 = 4;
const CMP_HASHMAP_PHASE2_KEYS_OP: u64 = 5;
const CMP_HASHMAP_PHASE2_MIN_LEFT_OP: u64 = 6;
const CMP_HASHMAP_PHASE2_MIN_RIGHT_OP: u64 = 7;
const CMP_FLATMAP_ATOM_KEYS_OP: u64 = 8;
const CMP_FLATMAP_ATOM_VALUES_START_OP: u64 = 9;
const CMP_FLATMAP_ATOM_VALUES_RESULT_OP: u64 = 10;
const RECORD_VALUE_PAIR: u64 = 11;

// Port of OP_WORD and OP_ARG_WORD in erts/emulator/beam/utils.c:1688-1706, OTP-29.1.1.
#[inline(always)]
fn op_word(operation: u64) -> u64 {
    operation << 2
}

#[inline(always)]
fn op_arg_word(operation: u64, count: usize) -> u64 {
    op_word((count as u64) << 4 | operation)
}

impl CmpStack {
    fn new() -> Self {
        Self {
            work: WStack::new(),
            b_stack: WStack::new(),
            map_frames: WStack::new(),
        }
    }

    #[inline]
    fn map_state(&self) -> &CmpMapState {
        self.map_frames.last().expect("map state is present")
    }

    #[inline]
    fn map_state_mut(&mut self) -> &mut CmpMapState {
        self.map_frames.last_mut().expect("map state is present")
    }

    #[inline(always)]
    fn push_array(&mut self, left: &[u64], right: &[u64]) {
        self.work.push_words([
            right.as_ptr() as u64,
            left.as_ptr() as u64,
            op_arg_word(TERM_ARRAY_OP, left.len()),
        ]);
    }

    #[inline(always)]
    fn push_map_operation(&mut self, word: u64) {
        self.work.push(word);
        let rollback = self.work.len();
        self.map_state_mut().rollback = rollback;
    }

    // Port of erts/emulator/beam/utils.c:2080-2122 (hashmap compare setup), OTP-29.1.1.
    fn start_hashmap(&mut self, left_map: Term, right_map: Term, exact: bool) -> CmpAction {
        hashmap_iterator_init(&mut self.work, left_map);
        hashmap_iterator_init(&mut self.b_stack, right_map);
        let ap = hashmap_iterator_next(&mut self.work);
        let bp = hashmap_iterator_next(&mut self.b_stack);
        self.map_frames.push(CmpMapState {
            ap: ap.bits(),
            bp: bp.bits(),
            cmp_res: 0,
            min_key: Term::NON_VALUE,
            atom_keys: 0,
            was_exact: exact,
            rollback: 0,
        });
        self.push_map_operation(op_word(CMP_HASHMAP_PHASE1_KEYS_OP));
        CmpAction::Compare(crate::hamt::leaf_key(ap), crate::hamt::leaf_key(bp), true)
    }

    // Port of erts/emulator/beam/utils.c:1989-2104 (flatmap compare phases), OTP-29.1.1.
    fn start_flatmap(&mut self, left_map: Term, right_map: Term, exact: &mut bool) {
        let len = crate::hamt::len(left_map);
        if len == 0 {
            return;
        }
        if *exact {
            let (left, right) = eq_map_arrays(left_map, right_map).expect("equal-sized flatmaps");
            self.push_array(left, right);
            return;
        }
        crate::hamt::with_flatmap_arrays(left_map, |left_keys, left_vals| {
            crate::hamt::with_flatmap_arrays(right_map, |right_keys, right_vals| {
                let mut split = 0;
                while split < len
                    && !(Term(left_keys[split]).as_atom().is_some()
                        && Term(right_keys[split]).as_atom().is_some())
                {
                    split += 1;
                }
                let number_end = split;
                while split < len
                    && (Term(left_keys[split]).as_atom().is_some()
                        || Term(right_keys[split]).as_atom().is_some())
                {
                    split += 1;
                }
                let atom_end = split;
                let atom_count = atom_end - number_end;

                if atom_end < len {
                    self.push_array(&left_vals[atom_end..], &right_vals[atom_end..]);
                }
                if atom_count != 0 {
                    self.work.push_words([
                        right_vals[number_end..].as_ptr() as u64,
                        left_vals[number_end..].as_ptr() as u64,
                        left_keys[number_end..].as_ptr() as u64,
                        op_arg_word(CMP_FLATMAP_ATOM_VALUES_START_OP, atom_count),
                    ]);
                }
                if number_end != 0 {
                    self.push_array(&left_vals[..number_end], &right_vals[..number_end]);
                }

                self.work.push(op_word(SWITCH_EXACT_OFF));
                *exact = true;
                if atom_end < len {
                    self.push_array(&left_keys[atom_end..], &right_keys[atom_end..]);
                }
                if atom_count != 0 {
                    self.work.push_words([
                        right_keys[number_end..].as_ptr() as u64,
                        left_keys[number_end..].as_ptr() as u64,
                        op_arg_word(CMP_FLATMAP_ATOM_KEYS_OP, atom_count),
                    ]);
                }
                if number_end != 0 {
                    self.push_array(&left_keys[..number_end], &right_keys[..number_end]);
                }
            })
            .expect("right map is a live flatmap")
        })
        .expect("left map is a live flatmap")
    }

    // Port of pop_next and not_equal rollback in utils.c:2493-2745, OTP-29.1.1.
    #[inline(always)]
    fn resume_result(&mut self, mut result: isize, mut exact: bool, eq_only: bool) -> CmpAction {
        loop {
            if result != 0 {
                if eq_only {
                    return CmpAction::Return(result);
                }
                let Some(state) = self.map_frames.last() else {
                    return CmpAction::Return(result);
                };
                self.work.truncate(state.rollback);
            }

            let Some(word) = self.work.pop() else {
                return CmpAction::Return(result);
            };
            if word & 3 != 0 {
                return CmpAction::Compare(Term(word), Term(self.pop_word()), exact);
            }
            let operation = (word >> 2) & 0xF;
            let count = (word >> 6) as usize;
            let action = match operation {
                TERM_ARRAY_OP => self.resume_array(count, exact),
                SWITCH_EXACT_OFF => {
                    debug_assert!(exact);
                    exact = false;
                    continue;
                }
                RECORD_VALUE_PAIR => {
                    let left = Term(self.pop_word());
                    let right = Term(self.pop_word());
                    return CmpAction::Compare(left, right, exact);
                }
                CMP_FLATMAP_ATOM_KEYS_OP => {
                    let left = self.pop_word();
                    let right = self.pop_word();
                    let (left, right) = eq_array_words(left, right, count);
                    CmpAction::Return(flatmap_atom_key_cmp(left, right, 0, count))
                }
                CMP_FLATMAP_ATOM_VALUES_START_OP => self.start_flatmap_atom_values(count, exact),
                CMP_FLATMAP_ATOM_VALUES_RESULT_OP => {
                    self.resume_flatmap_atom_values(count, result, exact)
                }
                CMP_HASHMAP_PHASE1_KEYS_OP
                | CMP_HASHMAP_PHASE1_MIN_KEY_OP
                | CMP_HASHMAP_PHASE1_VALUES_OP
                | CMP_HASHMAP_PHASE2_KEYS_OP
                | CMP_HASHMAP_PHASE2_MIN_LEFT_OP
                | CMP_HASHMAP_PHASE2_MIN_RIGHT_OP => {
                    self.resume_hashmap(operation, result, &mut exact)
                }
                _ => unreachable!("invalid comparison work word"),
            };
            match action {
                CmpAction::Compare(left, right, next_exact) => {
                    return CmpAction::Compare(left, right, next_exact);
                }
                CmpAction::Return(next_result) => result = next_result,
            }
        }
    }

    fn pop_word(&mut self) -> u64 {
        self.work.pop().expect("comparison work word is present")
    }

    fn resume_array(&mut self, count: usize, exact: bool) -> CmpAction {
        let left = self.pop_word();
        let right = self.pop_word();
        let (left, right) = eq_array_words(left, right, count);
        let result = first_cmp_words(left, right, 0);
        match result {
            Err(order) => CmpAction::Return(order),
            Ok(None) => CmpAction::Return(0),
            Ok(Some((index, left_term, right_term))) => {
                let next = index + 1;
                if next < count {
                    self.push_array(&left[next..], &right[next..]);
                }
                CmpAction::Compare(left_term, right_term, exact)
            }
        }
    }

    // Port of FLATMAP_ATOM_VALUES in utils.c:2672-2717, OTP-29.1.1.
    fn start_flatmap_atom_values(&mut self, count: usize, exact: bool) -> CmpAction {
        let atom_keys = self.pop_word();
        let ap = self.pop_word();
        let bp = self.pop_word();
        self.map_frames.push(CmpMapState {
            atom_keys,
            ap,
            bp,
            min_key: Term::NON_VALUE,
            cmp_res: 0,
            was_exact: exact,
            rollback: 0,
        });
        self.start_next_flatmap_atom_value(count, exact)
    }

    fn resume_flatmap_atom_values(
        &mut self,
        count: usize,
        result: isize,
        exact: bool,
    ) -> CmpAction {
        let state = self.map_state_mut();
        if result != 0 {
            state.min_key = Term(read_size_word(state.atom_keys as *const u64));
            state.cmp_res = result;
        }
        state.atom_keys += 8;
        self.start_next_flatmap_atom_value(count, exact)
    }

    // Port of FLATMAP_ATOM_VALUES in utils.c:2672-2717, OTP-29.1.1.
    fn start_next_flatmap_atom_value(&mut self, count: usize, exact: bool) -> CmpAction {
        let state = self.map_state_mut();
        for remaining in (0..count).rev() {
            let key = Term(read_size_word(state.atom_keys as *const u64));
            let left = state.ap;
            let right = state.bp;
            state.ap += 8;
            state.bp += 8;
            if state.min_key.is_non_value()
                || global_atoms()
                    .cmp_atoms(key.as_atom().unwrap(), state.min_key.as_atom().unwrap())
                    < 0
            {
                let left = Term(read_size_word(left as *const u64));
                let right = Term(read_size_word(right as *const u64));
                self.push_map_operation(op_arg_word(CMP_FLATMAP_ATOM_VALUES_RESULT_OP, remaining));
                return CmpAction::Compare(left, right, exact);
            }
            state.atom_keys += 8;
        }
        let state = self
            .map_frames
            .pop()
            .expect("flatmap comparison state is present");
        CmpAction::Return(state.cmp_res)
    }

    // Port of the HASHMAP_PHASE1/2 operations in utils.c:2511-2665, OTP-29.1.1.
    fn resume_hashmap(&mut self, operation: u64, result: isize, exact: &mut bool) -> CmpAction {
        match operation {
            CMP_HASHMAP_PHASE1_KEYS_OP => {
                if result != 0 {
                    let state = self.map_state();
                    let hash_order = hashmap_key_hash_order(
                        Some(crate::hamt::leaf_key(Term(state.ap))),
                        Some(crate::hamt::leaf_key(Term(state.bp))),
                    );
                    let side = if hash_order == 0 { result } else { hash_order };
                    if side < 0 {
                        let ap = hashmap_iterator_next(&mut self.work);
                        let state = self.map_state_mut();
                        state.min_key = crate::hamt::leaf_key(Term(state.ap));
                        state.cmp_res = -1;
                        state.ap = ap.bits();
                    } else {
                        let bp = hashmap_iterator_next(&mut self.b_stack);
                        let state = self.map_state_mut();
                        state.min_key = crate::hamt::leaf_key(Term(state.bp));
                        state.cmp_res = 1;
                        state.bp = bp.bits();
                    }
                    self.start_hashmap_phase2(exact)
                } else {
                    let state = self.map_state();
                    let min_key = state.min_key;
                    let was_exact = state.was_exact;
                    if state.cmp_res != 0 {
                        let ap_key = self.hashmap_current_left_key();
                        self.push_map_operation(op_word(CMP_HASHMAP_PHASE1_MIN_KEY_OP));
                        CmpAction::Compare(ap_key, min_key, true)
                    } else {
                        let (left_value, right_value) = self.hashmap_current_values();
                        self.push_map_operation(op_word(CMP_HASHMAP_PHASE1_VALUES_OP));
                        CmpAction::Compare(left_value, right_value, was_exact)
                    }
                }
            }
            CMP_HASHMAP_PHASE1_MIN_KEY_OP => {
                if result < 0 {
                    let (left_value, right_value) = self.hashmap_current_values();
                    let was_exact = self.map_state().was_exact;
                    self.push_map_operation(op_word(CMP_HASHMAP_PHASE1_VALUES_OP));
                    CmpAction::Compare(left_value, right_value, was_exact)
                } else {
                    self.advance_hashmap_phase1(exact)
                }
            }
            CMP_HASHMAP_PHASE1_VALUES_OP => {
                if result != 0 {
                    let left_key = self.hashmap_current_left_key();
                    let state = self.map_state_mut();
                    state.cmp_res = result;
                    state.min_key = left_key;
                }
                self.advance_hashmap_phase1(exact)
            }
            CMP_HASHMAP_PHASE2_KEYS_OP => {
                if result == 0 {
                    let ap = hashmap_iterator_next(&mut self.work);
                    let bp = hashmap_iterator_next(&mut self.b_stack);
                    let state = self.map_state_mut();
                    state.ap = ap.bits();
                    state.bp = bp.bits();
                    self.start_hashmap_phase2(exact)
                } else {
                    self.hashmap_phase2_next(result, exact)
                }
            }
            CMP_HASHMAP_PHASE2_MIN_LEFT_OP => {
                if result < 0 {
                    let left_key = self.hashmap_current_left_key();
                    let state = self.map_state_mut();
                    state.cmp_res = -1;
                    state.min_key = left_key;
                }
                let ap = hashmap_iterator_next(&mut self.work);
                self.map_state_mut().ap = ap.bits();
                self.start_hashmap_phase2(exact)
            }
            CMP_HASHMAP_PHASE2_MIN_RIGHT_OP => {
                if result < 0 {
                    let right_key = self.hashmap_current_right_key();
                    let state = self.map_state_mut();
                    state.cmp_res = 1;
                    state.min_key = right_key;
                }
                let bp = hashmap_iterator_next(&mut self.b_stack);
                self.map_state_mut().bp = bp.bits();
                self.start_hashmap_phase2(exact)
            }
            _ => unreachable!("invalid hashmap comparison operation"),
        }
    }

    fn hashmap_current_left_key(&self) -> Term {
        crate::hamt::leaf_key(Term(self.map_state().ap))
    }

    fn hashmap_current_right_key(&self) -> Term {
        crate::hamt::leaf_key(Term(self.map_state().bp))
    }

    fn hashmap_current_values(&self) -> (Term, Term) {
        let state = self.map_state();
        let left = crate::hashmap_leaf_pair(Term(state.ap)).expect("live left HAMT leaf");
        let right = crate::hashmap_leaf_pair(Term(state.bp)).expect("live right HAMT leaf");
        (left.1, right.1)
    }

    #[inline(always)]
    fn advance_hashmap_phase1(&mut self, exact: &mut bool) -> CmpAction {
        let ap = hashmap_iterator_next(&mut self.work);
        let bp = hashmap_iterator_next(&mut self.b_stack);
        if ap.is_non_value() {
            debug_assert!(bp.is_non_value());
            let state = self
                .map_frames
                .pop()
                .expect("hashmap comparison state is present");
            *exact = state.was_exact;
            return CmpAction::Return(state.cmp_res);
        }
        let state = self.map_state_mut();
        state.ap = ap.bits();
        state.bp = bp.bits();
        self.push_map_operation(op_word(CMP_HASHMAP_PHASE1_KEYS_OP));
        CmpAction::Compare(crate::hamt::leaf_key(ap), crate::hamt::leaf_key(bp), true)
    }

    fn start_hashmap_phase2(&mut self, exact: &mut bool) -> CmpAction {
        let state = self.map_state();
        let (ap, bp) = (Term(state.ap), Term(state.bp));
        if !ap.is_non_value() && !bp.is_non_value() {
            self.push_map_operation(op_word(CMP_HASHMAP_PHASE2_KEYS_OP));
            CmpAction::Compare(crate::hamt::leaf_key(ap), crate::hamt::leaf_key(bp), true)
        } else {
            self.hashmap_phase2_next(0, exact)
        }
    }

    fn hashmap_phase2_next(&mut self, key_order: isize, exact: &mut bool) -> CmpAction {
        let state = self.map_state();
        let (ap, bp, min_key) = (Term(state.ap), Term(state.bp), state.min_key);
        if ap.is_non_value() && bp.is_non_value() {
            let state = self
                .map_frames
                .pop()
                .expect("hashmap comparison state is present");
            *exact = state.was_exact;
            return CmpAction::Return(state.cmp_res);
        }
        let hash_order = hashmap_key_hash_order(
            (!ap.is_non_value()).then(|| crate::hamt::leaf_key(ap)),
            (!bp.is_non_value()).then(|| crate::hamt::leaf_key(bp)),
        );
        let side = if hash_order == 0 {
            key_order
        } else {
            hash_order
        };
        if side < 0 {
            self.push_map_operation(op_word(CMP_HASHMAP_PHASE2_MIN_LEFT_OP));
            CmpAction::Compare(crate::hamt::leaf_key(ap), min_key, true)
        } else {
            self.push_map_operation(op_word(CMP_HASHMAP_PHASE2_MIN_RIGHT_OP));
            CmpAction::Compare(crate::hamt::leaf_key(bp), min_key, true)
        }
    }
}

// Port of the direct pointer walk in utils.c:2468-2486 (TERM_ARRAY_OP), OTP-29.1.1.
#[inline]
fn first_cmp_words(
    left: &[u64],
    right: &[u64],
    start: usize,
) -> Result<Option<(usize, Term, Term)>, isize> {
    for (offset, (&left_word, &right_word)) in
        left[start..].iter().zip(right[start..].iter()).enumerate()
    {
        let index = start + offset;
        let a = Term(left_word);
        let b = Term(right_word);
        if a == b {
            continue;
        }
        if let (Some(a), Some(b)) = (a.as_atom(), b.as_atom()) {
            let order = global_atoms().cmp_atoms(a, b);
            if order != 0 {
                return Err(order);
            }
            continue;
        }
        if let (Some(a), Some(b)) = (a.as_small(), b.as_small()) {
            let order = (a - b) as isize;
            if order != 0 {
                return Err(order);
            }
            continue;
        }
        return Ok(Some((index, a, b)));
    }
    Ok(None)
}

// Port of erts/emulator/beam/utils.c:1536-1625 (compare_flatmap_atom_keys), OTP-29.1.1.
fn flatmap_atom_key_cmp(
    left_keys: &[u64],
    right_keys: &[u64],
    start: usize,
    count: usize,
) -> isize {
    fn atom_at(keys: &[u64], index: usize, remaining: usize) -> Option<Term> {
        if remaining == 0 {
            return None;
        }
        let key = Term(keys[index]);
        key.as_atom().map(|_| key)
    }

    let mut left_index = start;
    let mut right_index = start;
    let mut left_remaining = count;
    let mut right_remaining = count;
    let mut minimum: Option<(crate::Atom, isize)> = None;
    let mut left_key = atom_at(left_keys, left_index, left_remaining);
    let mut right_key = atom_at(right_keys, right_index, right_remaining);
    while left_key.is_some() && left_key == right_key {
        left_remaining -= 1;
        right_remaining -= 1;
        if left_remaining == 0 {
            return 0;
        }
        left_index += 1;
        right_index += 1;
        left_key = atom_at(left_keys, left_index, left_remaining);
        right_key = atom_at(right_keys, right_index, right_remaining);
    }
    loop {
        let left_atom = left_key.and_then(Term::as_atom);
        let right_atom = right_key.and_then(Term::as_atom);
        let (candidate, side) = match (left_atom, right_atom) {
            (None, None) => break,
            (Some(left_atom), Some(right_atom)) if left_atom == right_atom => {
                left_remaining -= 1;
                right_remaining -= 1;
                left_index += 1;
                right_index += 1;
                left_key = atom_at(left_keys, left_index, left_remaining);
                right_key = atom_at(right_keys, right_index, right_remaining);
                continue;
            }
            (Some(left_atom), Some(_)) if left_key.unwrap().bits() < right_key.unwrap().bits() => {
                left_remaining -= 1;
                left_index += 1;
                left_key = atom_at(left_keys, left_index, left_remaining);
                (left_atom, -1)
            }
            (Some(_), Some(right_atom)) => {
                right_remaining -= 1;
                right_index += 1;
                right_key = atom_at(right_keys, right_index, right_remaining);
                (right_atom, 1)
            }
            (Some(atom), None) => {
                left_remaining -= 1;
                left_index += 1;
                left_key = atom_at(left_keys, left_index, left_remaining);
                (atom, -1)
            }
            (None, Some(atom)) => {
                right_remaining -= 1;
                right_index += 1;
                right_key = atom_at(right_keys, right_index, right_remaining);
                (atom, 1)
            }
        };
        if minimum.is_none_or(|(current, _)| global_atoms().cmp_atoms(candidate, current) < 0) {
            minimum = Some((candidate, side));
        }
    }
    minimum.map_or(0, |(_, side)| side)
}

// Port of erts/emulator/beam/erl_map.c:1881-1898 (hashmap_key_hash_cmp/hash_cmp), OTP-29.1.1.
fn hashmap_key_hash_order(left: Option<Term>, right: Option<Term>) -> isize {
    match (left, right) {
        (Some(left), Some(right)) => {
            let (mut left_hash, mut right_hash) =
                (crate::internal_hash(left), crate::internal_hash(right));
            for _ in 0..16 {
                let order = sign3(left_hash & 0xF, right_hash & 0xF);
                if order != 0 {
                    return order;
                }
                left_hash >>= 4;
                right_hash >>= 4;
            }
            0
        }
        (Some(_), None) => -1,
        (None, Some(_)) => 1,
        (None, None) => 0,
    }
}

// Port of erts/emulator/beam/utils.c:1325-1405 (eq, EXTERNAL_REF_SUBTAG), OTP-29.1.1.
fn exact_external_ref_eq(a: Term, b: Term) -> bool {
    let (an, ai, mut al) = crate::raw::external_ref_identity(a).unwrap();
    let (bn, bi, mut bl) = crate::raw::external_ref_identity(b).unwrap();
    // `common_len` compare, then the longer ref's tail must be zero.
    while al > 1 && ai[al - 1] == 0 {
        al -= 1;
    }
    while bl > 1 && bi[bl - 1] == 0 {
        bl -= 1;
    }
    an == bn && ai[..al] == bi[..bl]
}

/// `eq` compares external pid and port `ExternalThing.node` pointers (`utils.c:1279-1324`).
fn exact_external_pid_port_eq(a: Term, b: Term) -> bool {
    match (
        crate::raw::external_thing_identity(a),
        crate::raw::external_thing_identity(b),
    ) {
        (Some((ah, an, adata)), Some((bh, bn, bdata))) => ah == bh && an == bn && adata == bdata,
        _ => false,
    }
}
/// Erlang `=:=` for implemented types. Signed zero compares by bit pattern.
#[inline]
pub fn exact_eq(a: Term, b: Term) -> bool {
    // Port of erts/emulator/beam/erl_utils.h:113 (EQ), OTP-29.1.1.
    a == b || (!both_immed(a, b) && eq(a, b))
}

/// Run `eq` after a caller's raw-word check, as `lists_member_2` does.
// Port of `erl_bif_lists.c:1132`, OTP-29.1.1.
#[inline(always)]
pub fn exact_eq_after_word_mismatch(a: Term, b: Term) -> bool {
    eq(a, b)
}

// Port of `is_both_immed` in erts/emulator/beam/erl_term.h:184, OTP-29.1.1.
#[inline(always)]
fn both_immed(a: Term, b: Term) -> bool {
    Term(a.0 & b.0).is_immed()
}

fn exact_eq_mixed_map_layouts(left: Term, right: Term) -> Option<Vec<(Term, Term)>> {
    let mut values = Vec::with_capacity(crate::hamt::len(left));
    for (key, value) in crate::hamt::PairIter::new(left) {
        let (_, right_value) = crate::hamt::PairIter::new(right)
            .find(|(right_key, _)| cmp_compound(key, *right_key, true, true) == 0)?;
        values.push((value, right_value));
    }
    Some(values)
}

/// What `term_array:` of `eq` decided about a pair of equally long arrays.
enum EqScan {
    /// Every element is the same word: `goto pop_next`.
    Equal,
    /// The first differing elements are both immediate: `goto not_equal`.
    NotEqual,
    /// Continue with this pair; the rest of the arrays is on the stack.
    Next(Term, Term),
}

#[inline(always)]
fn eq_wstack<'s, 'd>(
    pending: &'s mut Option<WordStack<'d>>,
    default_slot: &mut Option<&'d mut WStackDefault>,
) -> &'s mut WordStack<'d> {
    pending.get_or_insert_with(|| {
        WordStack::declare(default_slot.take().expect("wstack initialized once"))
    })
}

// Port of erts/emulator/beam/utils.c:1488-1509 (eq, label term_array), OTP-29.1.1.
#[inline(always)]
fn eq_term_array<'d>(
    left: &[u64],
    right: &[u64],
    pending: &mut Option<WordStack<'d>>,
    default_slot: &mut Option<&'d mut WStackDefault>,
) -> EqScan {
    debug_assert_eq!(left.len(), right.len());
    let Some((offset, (&x, &y))) = left
        .iter()
        .zip(right)
        .enumerate()
        .find(|(_, (x, y))| x != y)
    else {
        return EqScan::Equal;
    };
    let (x, y) = (Term(x), Term(y));
    if both_immed(x, y) {
        return EqScan::NotEqual;
    }
    let next = offset + 1;
    if next < left.len() {
        // A word-aligned address has TAG_PRIMARY_HEADER, so pop_next recognizes the array.
        eq_wstack(pending, default_slot).push3(
            (left.len() - next) as u64,
            right.as_ptr().wrapping_add(next) as u64,
            left.as_ptr().wrapping_add(next) as u64,
        );
    }
    EqScan::Next(x, y)
}

/// Port of erts/emulator/beam/utils.c:1125-1530 (eq), OTP-29.1.1.
#[inline(never)]
fn eq(a: Term, b: Term) -> bool {
    if a == b {
        return true;
    }
    let mut default = WStackDefault::new();
    let mut default_slot = Some(&mut default);
    let mut pending: Option<WordStack<'_>> = None;
    let (mut a, mut b) = (a, b);
    loop {
        // `tailrecur_ne:`
        'ne: loop {
            // Port of erts/emulator/beam/utils.c:1136-1484 (eq), OTP-29.1.1.
            match a.0 & 3 {
                1 => {
                    let Some(mut ac) = Cons::list_val(a) else {
                        unreachable!();
                    };
                    let Some(mut bc) = Cons::list_val(b) else {
                        return false;
                    };
                    // Port of erts/emulator/beam/utils.c:1137-1161, OTP-29.1.1.
                    // Equal list cells stay in this walk.
                    loop {
                        let (ah, at) = ac.pair();
                        let (bh, bt) = bc.pair();
                        if ah != bh {
                            eq_wstack(&mut pending, &mut default_slot).push2(bt.bits(), at.bits());
                            a = ah;
                            b = bh;
                            continue 'ne;
                        }
                        if at == bt {
                            break 'ne;
                        }
                        a = at;
                        b = bt;
                        let (Some(next_a), Some(next_b)) = (Cons::list_val(at), Cons::list_val(bt))
                        else {
                            continue 'ne;
                        };
                        ac = next_a;
                        bc = next_b;
                    }
                }
                2 => {
                    // Boxed `a`: read the header once and dispatch on its subtag.
                    let Some(hdr) = boxed_header(a) else {
                        unreachable!();
                    };
                    match hdr & 63 {
                        ARITY => {
                            if boxed_header(b) != Some(hdr) {
                                return false;
                            }
                            let len = (hdr >> 6) as usize;
                            if len == 0 {
                                break 'ne;
                            }
                            let (left, right) = eq_boxed_payload_words(a, b, len);
                            match eq_term_array(left, right, &mut pending, &mut default_slot) {
                                EqScan::Equal => break 'ne,
                                EqScan::NotEqual => return false,
                                EqScan::Next(x, y) => {
                                    a = x;
                                    b = y;
                                    continue 'ne;
                                }
                            }
                        }
                        REF => {
                            // Port of erts/emulator/beam/utils.c:1356-1403 (REF_SUBTAG), OTP-29.1.1.
                            let Some(bh) = boxed_header(b) else {
                                return false;
                            };
                            if bh & 63 != REF {
                                return false;
                            }
                            let a1 = boxed_word(a, 1);
                            let b1 = boxed_word(b, 1);
                            let a_magic = crate::is_magic_ref_thing_with_hdr(hdr, a1);
                            let b_magic = crate::is_magic_ref_thing_with_hdr(bh, b1);
                            if !a_magic && !b_magic {
                                if a1 != b1 || boxed_word(a, 2) != boxed_word(b, 2) {
                                    return false;
                                }
                                if hdr == bh {
                                    if hdr == crate::PID_REF_THING_HEADER
                                        && boxed_word(a, 3) != boxed_word(b, 3)
                                    {
                                        return false;
                                    }
                                } else {
                                    let extra = if hdr == crate::PID_REF_THING_HEADER {
                                        boxed_word(a, 3)
                                    } else {
                                        boxed_word(b, 3)
                                    };
                                    if extra != 0 {
                                        return false;
                                    }
                                }
                            } else {
                                if a.internal_ref_numbers() != b.internal_ref_numbers() {
                                    return false;
                                }
                                if hdr == crate::PID_REF_THING_HEADER && boxed_word(a, 3) != 0 {
                                    return false;
                                }
                                if bh == crate::PID_REF_THING_HEADER && boxed_word(b, 3) != 0 {
                                    return false;
                                }
                            }
                        }
                        EXTERNAL_REF => {
                            let Some(bh) = boxed_header(b) else {
                                return false;
                            };
                            if bh & 63 != EXTERNAL_REF || !exact_external_ref_eq(a, b) {
                                return false;
                            }
                        }
                        POS_BIG | NEG_BIG => {
                            // Port of erts/emulator/beam/utils.c:1404-1421, OTP-29.1.1.
                            if boxed_header(b) != Some(hdr) {
                                return false;
                            }
                            let words = (hdr >> 6) as usize;
                            let (left, right) = eq_boxed_payload_words(a, b, words);
                            if left != right {
                                return false;
                            }
                        }
                        FLOAT => {
                            // Port of erts/emulator/beam/utils.c:1422-1435, OTP-29.1.1.
                            if boxed_header(b) != Some(hdr) || boxed_word(a, 1) != boxed_word(b, 1)
                            {
                                return false;
                            }
                        }
                        HEAP_BITS | SUB_BITS => {
                            let Some(bh) = boxed_header(b) else {
                                return false;
                            };
                            if !matches!(bh & 63, HEAP_BITS | SUB_BITS) || !bits_eq(a, b) {
                                return false;
                            }
                        }
                        MAP => {
                            let Some(bh) = boxed_header(b) else {
                                return false;
                            };
                            if bh & 63 != MAP {
                                return false;
                            }
                            if (a.is_flatmap() && b.is_hashmap_head())
                                || (a.is_hashmap_head() && b.is_flatmap())
                            {
                                if crate::hamt::len(a) != crate::hamt::len(b) {
                                    return false;
                                }
                                let Some(values) = exact_eq_mixed_map_layouts(a, b) else {
                                    return false;
                                };
                                if !values.is_empty() {
                                    let stack = eq_wstack(&mut pending, &mut default_slot);
                                    for (left_value, right_value) in values {
                                        stack.push2(right_value.bits(), left_value.bits());
                                    }
                                }
                                break 'ne;
                            }
                            let Some((left, right)) = eq_map_arrays(a, b) else {
                                return false;
                            };
                            match eq_term_array(left, right, &mut pending, &mut default_slot) {
                                EqScan::Equal => break 'ne,
                                EqScan::NotEqual => return false,
                                EqScan::Next(x, y) => {
                                    a = x;
                                    b = y;
                                    continue 'ne;
                                }
                            }
                        }
                        RECORD => {
                            if boxed_header(b) != Some(hdr) {
                                return false;
                            }
                            let (Some(av), Some(bv)) = (record_view(a), record_view(b)) else {
                                return false;
                            };
                            if av.module() != bv.module()
                                || av.name() != bv.name()
                                || av.is_exported() != bv.is_exported()
                                || av.len() != bv.len()
                            {
                                return false;
                            }
                            if !av.is_empty() {
                                let stack = eq_wstack(&mut pending, &mut default_slot);
                                for i in 0..av.len() {
                                    let (ai, bi) =
                                        (av.sorted_index(i).unwrap(), bv.sorted_index(i).unwrap());
                                    if av.key(ai).unwrap() != bv.key(bi).unwrap() {
                                        return false;
                                    }
                                    stack.push2(
                                        bv.value(bi).unwrap().bits(),
                                        av.value(ai).unwrap().bits(),
                                    );
                                }
                            }
                        }
                        FUN => {
                            let Some(bh) = boxed_header(b) else {
                                return false;
                            };
                            if bh & 63 != FUN {
                                return false;
                            }
                            let (Some(av), Some(bv)) = (fun_view(a), fun_view(b)) else {
                                return false;
                            };
                            match (av, bv) {
                                (
                                    FunRef::Local {
                                        entry: ae,
                                        free_vars: af,
                                    },
                                    FunRef::Local {
                                        entry: be,
                                        free_vars: bf,
                                    },
                                ) => {
                                    if ae.module != be.module
                                        || ae.index != be.index
                                        || ae.old_uniq != be.old_uniq
                                        || af.len() != bf.len()
                                    {
                                        return false;
                                    }
                                    match eq_term_array(af, bf, &mut pending, &mut default_slot) {
                                        EqScan::Equal => {}
                                        EqScan::NotEqual => return false,
                                        EqScan::Next(x, y) => {
                                            a = x;
                                            b = y;
                                            continue 'ne;
                                        }
                                    }
                                }
                                (FunRef::Export { entry: ae }, FunRef::Export { entry: be }) => {
                                    if ae.module() != be.module()
                                        || ae.function() != be.function()
                                        || ae.arity() != be.arity()
                                    {
                                        return false;
                                    }
                                }
                                _ => return false,
                            }
                        }
                        EXTERNAL_PID | EXTERNAL_PORT => {
                            if boxed_header(b) != Some(hdr) || !exact_external_pid_port_eq(a, b) {
                                return false;
                            }
                        }
                        _ => return false,
                    }
                }
                // Two different words, one of them immediate: atoms, smalls, nil and
                // pids and ports of this node are canonical words.
                _ => return false,
            }
            break 'ne;
        }
        // `pop_next:`
        loop {
            let Some(stack) = pending.as_mut() else {
                return true;
            };
            let Some(word) = stack.pop() else {
                return true;
            };
            if word & 3 == 0 {
                let right = stack.pop_word();
                let count = stack.pop_word() as usize;
                let (left, right) = eq_array_words(word, right, count);
                match eq_term_array(left, right, &mut pending, &mut default_slot) {
                    EqScan::Equal => continue,
                    EqScan::NotEqual => return false,
                    EqScan::Next(x, y) => {
                        a = x;
                        b = y;
                        break;
                    }
                }
            } else {
                a = Term(word);
                b = Term(stack.pop_word());
                if a == b {
                    continue;
                }
                break;
            }
        }
    }
}
/// Erlang `==` for implemented types.
pub fn loose_eq(a: Term, b: Term) -> bool {
    a == b || cmp_compound(a, b, false, true) == 0
}

#[cfg(test)]
mod hashmap_oracle_tests {
    use super::{cmp_compound, hashmap_key_hash_order};
    use crate::{Term, TermBuilder, VecHeap};
    use std::cmp::Ordering;
    use std::process::Command;

    fn old_cmp_map_key(left: Term, right: Term) -> Ordering {
        cmp_compound(left, right, true, false).cmp(&0)
    }

    // Test-only copy of the main-branch hashmap loop, retained as a small regression oracle.
    fn old_main_hashmap_cmp(a: Term, b: Term, exact: bool) -> Ordering {
        let mut left = crate::hamt::PairIter::new(a);
        let mut right = crate::hamt::PairIter::new(b);
        let mut ap = left.next();
        let mut bp = right.next();
        let mut min_key = None;
        let mut cmp_res = Ordering::Equal;

        while let (Some((left_key, left_value)), Some((right_key, right_value))) = (ap, bp) {
            let j = old_cmp_map_key(left_key, right_key);
            if j != Ordering::Equal {
                break;
            }
            let is_new_minimum =
                min_key.is_none_or(|current| old_cmp_map_key(left_key, current) == Ordering::Less);
            if is_new_minimum {
                let j = cmp_compound(left_value, right_value, exact, false).cmp(&0);
                if j != Ordering::Equal {
                    min_key = Some(left_key);
                    cmp_res = j;
                }
            }
            ap = left.next();
            bp = right.next();
        }
        if ap.is_none() && bp.is_none() {
            return cmp_res;
        }
        let j = match (ap, bp) {
            (Some((left_key, _)), Some((right_key, _))) => old_cmp_map_key(left_key, right_key),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => unreachable!(),
        };
        let hash_order =
            hashmap_key_hash_order(ap.map(|pair| pair.0), bp.map(|pair| pair.0)).cmp(&0);
        let side = if hash_order == Ordering::Equal {
            j
        } else {
            hash_order
        };
        if side == Ordering::Less {
            min_key = Some(ap.unwrap().0);
            cmp_res = Ordering::Less;
            ap = left.next();
        } else {
            min_key = Some(bp.unwrap().0);
            cmp_res = Ordering::Greater;
            bp = right.next();
        }

        loop {
            let j = match (ap, bp) {
                (Some((left_key, _)), Some((right_key, _))) => old_cmp_map_key(left_key, right_key),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => break,
            };
            if j == Ordering::Equal {
                ap = left.next();
                bp = right.next();
                continue;
            }
            let hash_order =
                hashmap_key_hash_order(ap.map(|pair| pair.0), bp.map(|pair| pair.0)).cmp(&0);
            let side = if hash_order == Ordering::Equal {
                j
            } else {
                hash_order
            };
            if side == Ordering::Less {
                let key = ap.unwrap().0;
                let j = old_cmp_map_key(key, min_key.unwrap());
                if j == Ordering::Less {
                    min_key = Some(key);
                    cmp_res = Ordering::Less;
                }
                ap = left.next();
            } else {
                let key = bp.unwrap().0;
                let j = old_cmp_map_key(key, min_key.unwrap());
                if j == Ordering::Less {
                    min_key = Some(key);
                    cmp_res = Ordering::Greater;
                }
                bp = right.next();
            }
        }
        cmp_res
    }

    #[test]
    fn minimum_size_mixed_hamt_matches_main_and_erl() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let expression = r#"F=fun(I)->case I rem 6 of 0->I+100000; 1->I+0.5; 2->{I}; 3->[I]; 4->binary:copy(<<I:32>>); 5->-I-1 end end, P=[{F((I*37+4*977) rem 5000),I*3-4}||I<-lists:seq(0,30)], M=maps:from_list([{1,17},{1.0,19}]++P), M2=maps:put(1.0,4,M), M3=maps:remove(1.0,maps:put(2.0,4,M)), C=fun(A,B)->if A<B->0; A>B->2; true->1 end end, io:format("~B ~B~n",[C(M,M2),C(M,M3)]),halt()."#;
        let output = Command::new("erl")
            .args(["-noshell", "-eval", expression])
            .output()
            .expect("erl is installed for the differential trace");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        similar_asserts::assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), "2 0");

        let mut heap = VecHeap::new();
        let mut builder = TermBuilder::new(&mut heap);
        let float_one = builder.float(1.0);
        let mut pairs = vec![
            (Term::small(1).unwrap(), Term::small(17).unwrap()),
            (float_one, Term::small(19).unwrap()),
        ];
        for index in 0..31 {
            let key_index = (index * 37 + 4 * 977) % 5000;
            let n = key_index as i64;
            let key = match key_index % 6 {
                0 => Term::small(n + 100_000).unwrap(),
                1 => builder.float(n as f64 + 0.5),
                2 => builder.tuple(&[Term::small(n).unwrap()]).unwrap(),
                3 => builder.list_from_iter([Term::small(n).unwrap()]),
                4 => builder.binary(&(key_index as u32).to_be_bytes()),
                _ => Term::small(-n - 1).unwrap(),
            };
            pairs.push((key, Term::small(index as i64 * 3 - 4).unwrap()));
        }
        let map = builder.flatmap_from_pairs(&pairs).unwrap();
        let mut value_pairs = pairs.clone();
        value_pairs.push((float_one, Term::small(4).unwrap()));
        let changed_value = builder.flatmap_from_pairs(&value_pairs).unwrap();
        let mut key_pairs = pairs
            .into_iter()
            .filter(|(key, _)| !crate::exact_eq(*key, float_one))
            .collect::<Vec<_>>();
        key_pairs.push((builder.float(2.0), Term::small(4).unwrap()));
        let changed_key = builder.flatmap_from_pairs(&key_pairs).unwrap();
        assert!(map.is_hashmap() && changed_value.is_hashmap() && changed_key.is_hashmap());

        for (right, expected) in [
            (changed_value, Ordering::Greater),
            (changed_key, Ordering::Less),
        ] {
            let old = old_main_hashmap_cmp(map, right, false);
            let new = cmp_compound(map, right, false, false).cmp(&0);
            similar_asserts::assert_eq!(old, expected);
            similar_asserts::assert_eq!(new, expected);
        }
    }
}
