//! Iterative comparison and object sizing.
// Port of erts/emulator/beam/utils.c, OTP-29.1.1.
use crate::FunRef;
use crate::bignum::{BIG_ARITY_FLOAT_MAX, big_to_double, double_to_big};
use crate::raw::estack::{ErtsEStack, read_size_word};
use crate::raw::with_bignum_digits;
use crate::raw::{
    BinRef, Cons, Tuple, WStackDefault, WordStack, boxed_header, boxed_word, boxed_words_at,
    eq_array_words, eq_map_arrays, fun_view, hashmap_iterator_init, hashmap_iterator_next,
    heap_children, record_view,
};
use crate::stack::{EStack, WStack};
use crate::{
    ARITY, EXTERNAL_PID, EXTERNAL_PORT, EXTERNAL_REF, FLOAT, FUN, HEAP_BITS, Header, Identity, MAP,
    NEG_BIG, POS_BIG, RECORD, REF, SUB_BITS, Term, TermKind, global_atoms,
};
use std::mem::MaybeUninit;

/// Order of flatmap keys (`erts_cmp_flatmap_keys`), also the order of record fields.
// Port of erts/emulator/beam/erl_utils.h:267-271 (erts_cmp_flatmap_keys), OTP-29.1.1.
#[inline]
pub fn flat_key_cmp(a: Term, b: Term) -> isize {
    erts_cmp_flatmap_keys::<true>(a, b, a.as_atom().is_some() && b.as_atom().is_some())
}

/// Compare flatmap keys after checking whether both operands are atoms.
///
/// `MAY_BE_FLOAT` permits the inline float comparison when neither operand rules it out.
// Port of erts/emulator/beam/erl_utils.h:238-271 (erts_cmp_flatmap_keys), OTP-29.1.1.
#[inline(always)]
pub fn erts_cmp_flatmap_keys<const MAY_BE_FLOAT: bool>(
    a: Term,
    b: Term,
    both_atoms: bool,
) -> isize {
    if both_atoms {
        isize::try_from(a.bits().wrapping_sub(b.bits()).cast_signed()).unwrap()
    } else {
        cmp_nonatoms::<MAY_BE_FLOAT>(a, b, true)
    }
}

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

/// `x < y ? -1 : x > y ? 1 : 0`, the three-way result of erts' `I_comp`, `erts_float_comp` and
/// the `a < b ? -1 : 1` branches of `erts_cmp_compound`.
#[inline(always)]
fn sign3<T: PartialOrd>(x: T, y: T) -> isize {
    (x > y) as isize - (x < y) as isize
}

// Port of erts/emulator/beam/big.c (I_comp), OTP-29.1.1: size first, then digits from the top.
fn i_comp(x: &[u64], y: &[u64]) -> isize {
    if x.len() != y.len() {
        return sign3(x.len(), y.len());
    }
    for (x, y) in x.iter().rev().zip(y.iter().rev()) {
        if x != y {
            return sign3(*x, *y);
        }
    }
    0
}

// Port of erts/emulator/beam/big.c (big_comp), OTP-29.1.1.
fn big_comp(x: &[u64], x_negative: bool, y: &[u64], y_negative: bool) -> isize {
    if x_negative != y_negative {
        return if x_negative { -1 } else { 1 };
    }
    let magnitude = i_comp(x, y);
    if x_negative { -magnitude } else { magnitude }
}

/// Compare integer magnitudes without considering signs.
///
/// Port of erts/emulator/beam/erl_arith.c:1208 (`big_ucomp`), OTP-29.1.1.
pub fn integer_magnitude_cmp(a: Term, b: Term) -> Option<isize> {
    fn with_magnitude<R>(term: Term, f: impl FnOnce(&[u64]) -> R) -> Option<R> {
        if let Some(small) = term.as_small() {
            let digit = [small.unsigned_abs()];
            return Some(f(&digit[..usize::from(small != 0)]));
        }
        with_bignum_digits(term, |digits, _| f(digits))
    }
    with_magnitude(a, |x| with_magnitude(b, |y| i_comp(x, y)))?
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

/// Two numbers: the `_NUMBER_CODE` switch, and the same-type bignum and float cases.
/// Exact order puts every integer before every float without reading the values.
// Port of erts/emulator/beam/utils.c (erts_cmp_compound: mixed_types, `_NUMBER_CODE`),
// OTP-29.1.1.
fn number_cmp(a: Term, b: Term, exact: bool) -> isize {
    match (a.as_small(), b.as_small()) {
        (Some(x), Some(y)) => sign3(x, y),
        (Some(x), None) => match b.float_value() {
            // SMALL_FLOAT
            Some(_) if exact => -1,
            Some(f) => small_float_cmp(x, f),
            // SMALL_BIG: a bignum is outside the small range, so its sign decides.
            None => {
                if b.is_negative_bignum() {
                    1
                } else {
                    -1
                }
            }
        },
        (None, Some(y)) => match a.float_value() {
            // FLOAT_SMALL
            Some(_) if exact => 1,
            Some(f) => -small_float_cmp(y, f),
            // BIG_SMALL
            None => {
                if a.is_negative_bignum() {
                    -1
                } else {
                    1
                }
            }
        },
        (None, None) => match (a.float_value(), b.float_value()) {
            (Some(x), Some(y)) => float_cmp(x, y, exact),
            (Some(_), None) if exact => 1,
            (None, Some(_)) if exact => -1,
            // FLOAT_BIG
            (Some(f), None) => -big_float_cmp(b, f),
            // BIG_FLOAT
            (None, Some(f)) => big_float_cmp(a, f),
            (None, None) => with_bignum_digits(a, |x, x_negative| {
                with_bignum_digits(b, |y, y_negative| big_comp(x, x_negative, y, y_negative))
            })
            .flatten()
            .expect("both numbers are bignums"),
        },
    }
}

const MAX_LOSSLESS_FLOAT: f64 = ((1_i64 << 53) - 2) as f64;
const MIN_LOSSLESS_FLOAT: f64 = -MAX_LOSSLESS_FLOAT;

// Port of erts/emulator/beam/utils.c (erts_cmp_compound: SMALL_FLOAT, 64-bit words),
// OTP-29.1.1. FLOAT_SMALL is its mirror image.
fn small_float_cmp(small: i64, f: f64) -> isize {
    if f < MAX_LOSSLESS_FLOAT && f > MIN_LOSSLESS_FLOAT {
        // The float is within the no loss limit.
        float_cmp(small as f64, f, false)
    } else if f > (crate::MAX_SMALL + 1) as f64 {
        -1
    } else if f < (crate::MIN_SMALL - 1) as f64 {
        1
    } else {
        // The float is an integer of a word, but less precise.
        #[expect(
            clippy::cast_possible_truncation,
            reason = "utils.c erts_cmp_compound SMALL_FLOAT converts the float to Sint"
        )]
        let integer = f as i64;
        isize::try_from(small - integer).unwrap()
    }
}

// Port of erts/emulator/beam/utils.c (erts_cmp_compound: BIG_FLOAT), OTP-29.1.1.
fn big_float_cmp(big: Term, f: f64) -> isize {
    with_bignum_digits(big, |x, negative| {
        let sign = if negative { -1 } else { 1 };
        let arity = x.len();
        let pow2 = |digits: usize| 2f64.powf((digits * 64) as f64);
        if f < (crate::MAX_SMALL + 1) as f64 && f > (crate::MIN_SMALL - 1) as f64 {
            // The float is within the small range.
            sign
        } else if arity > BIG_ARITY_FLOAT_MAX || pow2(arity - 1) > f.abs() {
            // The size of the bignum shows that it is bigger than the absolute float.
            sign
        } else if arity < BIG_ARITY_FLOAT_MAX && pow2(arity) - 1.0 < f.abs() {
            // The size of the bignum shows that it is smaller than the absolute float.
            if f < 0.0 { 1 } else { -1 }
        } else if f < MAX_LOSSLESS_FLOAT && f > MIN_LOSSLESS_FLOAT {
            match big_to_double(x, negative) {
                Some(d) => float_cmp(d, f, false),
                None => sign,
            }
        } else {
            let mut big_buf = [0; BIG_ARITY_FLOAT_MAX];
            let ds = double_to_big(f, &mut big_buf);
            big_comp(x, negative, &big_buf[..ds], f < 0.0)
        }
    })
    .expect("BIG_FLOAT has a bignum")
}

// Port of erts/emulator/beam/erl_bits.h:560 (erts_cmp_bits) and erl_bits.c:2293 (erts_cmp_bits__),
// OTP-29.1.1, as the bits-then-length order of erts_cmp_compound's bitstring case. The offsets
// belong to the compared bitstrings, including SUB_BITS views over a byte-aligned literal or
// reference binary.
fn bits_cmp(a: BinRef<'_>, b: BinRef<'_>, eq_only: bool) -> isize {
    let a_size = a.bit_len();
    let b_size = b.bit_len();
    if !eq_only || a_size == b_size {
        let order = crate::raw::erts_cmp_bits(a, b, a_size.min(b_size));
        if order != 0 {
            return order;
        }
    }
    sign3(a_size, b_size)
}
/// Bitstring equality: the sizes first, then the bits. Heap bitstrings are compared by the words
/// of their blocks, and short byte strings by loads that overlap at the end, both without a call.
// Port of erts/emulator/beam/utils.c (eq: HEAP_BITS_SUBTAG / SUB_BITS_SUBTAG, `a_size == b_size`
// before `erts_cmp_bits`) and erl_bits.h (erts_cmp_bits), OTP-29.1.1.
#[inline(always)]
fn bits_eq(a: Term, a_header: u64, b: Term, b_header: u64) -> bool {
    if a_header & 63 == HEAP_BITS && b_header & 63 == HEAP_BITS {
        let size = boxed_word(a, 1);
        if size != boxed_word(b, 1) {
            return false;
        }
        if size.is_multiple_of(8) {
            // Bytes after the end of the last word are not part of the value.
            let words = usize::try_from(size.div_ceil(64)).unwrap();
            let mut unlike = 0;
            for i in 2..words + 2 {
                if unlike != 0 {
                    return false;
                }
                unlike = boxed_word(a, i) ^ boxed_word(b, i);
            }
            return unlike << (size.wrapping_neg() & 63) == 0;
        }
    }
    bits_eq_window(a, a_header, b, b_header)
}

/// [`bits_eq`] for bitstrings at any place in any storage.
#[inline(never)]
fn bits_eq_window(a: Term, a_header: u64, b: Term, b_header: u64) -> bool {
    let (a, b) = (
        BinRef::from_header(a, a_header),
        BinRef::from_header(b, b_header),
    );
    if a.bit_len() != b.bit_len() {
        return false;
    }
    match (a.bytes(), b.bytes()) {
        (Some(a), Some(b)) => bytes_eq(a, b),
        _ => shifted_bits_eq(a, b),
    }
}

/// The bits of two bitstrings of one size that are not both whole bytes at a byte boundary.
fn shifted_bits_eq(a: BinRef<'_>, b: BinRef<'_>) -> bool {
    let size = a.bit_len();
    let ((a, a_offset), (b, b_offset)) = (a.byte_window(), b.byte_window());
    // Up to 56 bits from bit `at` of the window, left justified.
    let load = |bytes: &[u8], at: usize, bits: usize| {
        let bytes = &bytes[at / 8..];
        let word = bytes.first_chunk().map_or_else(
            || {
                let mut word = [0; 8];
                word[..bytes.len()].copy_from_slice(bytes);
                u64::from_be_bytes(word)
            },
            |word| u64::from_be_bytes(*word),
        );
        word << (at % 8) >> (64 - bits)
    };
    (0..size).step_by(56).all(|at| {
        let bits = (size - at).min(56);
        load(a, a_offset + at, bits) == load(b, b_offset + at, bits)
    })
}

/// `sys_memcmp(a, b, len) == 0` for two strings of one length.
#[inline(always)]
fn bytes_eq(a: &[u8], b: &[u8]) -> bool {
    let load = |bytes: &[u8]| bytes.last_chunk().map(|word| u64::from_le_bytes(*word));
    if a.len() > 64 {
        a == b
    } else if let (Some(last_a), Some(last_b)) = (load(a), load(b)) {
        let (a, b) = (a.as_chunks::<8>().0, b.as_chunks::<8>().0);
        a.iter().zip(b).all(|(a, b)| a == b) && last_a == last_b
    } else if let (Some(first_a), Some(first_b)) = (a.first_chunk::<4>(), b.first_chunk::<4>()) {
        first_a == first_b && a.last_chunk::<4>() == b.last_chunk::<4>()
    } else {
        a.iter().zip(b).all(|(a, b)| a == b)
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
        work.extend(heap_children(&term).iter().copied().map(Term));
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
                            let n =
                                usize::try_from(read_size_word(ptr.wrapping_add(1))).unwrap() + 1;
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
                            let mut sz = Header::from_bits(hdr).hamt_bitmap().count_ones() as usize;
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
                            let end = usize::try_from(read_size_word(ptr.wrapping_add(3))).unwrap();
                            let start =
                                usize::try_from(read_size_word(ptr.wrapping_add(2))).unwrap();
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
    if let Some(x) = a.as_atom()
        && let Some(y) = b.as_atom()
    {
        return if a == b {
            0
        } else {
            global_atoms().cmp_atoms(x, y)
        };
    }
    cmp_nonatoms::<true>(a, b, false)
}
/// Compare Erlang terms using exact numeric ordering, including nested terms.
///
/// This is the ordering used by `erts_internal:cmp_term/2` and map keys.
// Port of erts/emulator/beam/erl_utils.h:238-262 (erts_cmp), OTP-29.1.1.
#[inline]
pub fn cmp_exact(a: Term, b: Term) -> isize {
    // Keep the same immediate path as cmp before constructing the compound work stack.
    if let Some(left) = a.as_atom()
        && let Some(right) = b.as_atom()
    {
        return global_atoms().cmp_atoms(left, right);
    }
    cmp_nonatoms::<true>(a, b, true)
}

// Port of erts/emulator/beam/erl_utils.h:242-262 (erts_cmp), OTP-29.1.1.
// The flatmap and term-order callers already tested the pair for atoms.
#[inline]
fn cmp_nonatoms<const MAY_BE_FLOAT: bool>(a: Term, b: Term, exact: bool) -> isize {
    if (a.bits() & b.bits() & 15) == 15 {
        return isize::try_from((a.bits() as i64 >> 4) - (b.bits() as i64 >> 4)).unwrap();
    }
    if MAY_BE_FLOAT
        && let Some(left) = a.float_value()
        && let Some(right) = b.float_value()
    {
        return float_cmp(left, right, exact);
    }
    cmp_compound(a, b, exact, false)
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
            let (left_head, left_tail) = Cons::from_list(a).pair();
            let (right_head, right_tail) = Cons::from_list(b).pair();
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
        let a_header = a.header();
        if b.bits() & 3 == 1 && !a_header.is_some_and(|header| header & 63 == ARITY) {
            resolve_order!(a.classify() as isize - TermKind::List as isize);
        }
        // Port of the TAG_PRIMARY_BOXED/ARITYVAL path in erts_cmp_compound,
        // erts/emulator/beam/utils.c:1856-1877, OTP-29.1.1.
        if let Some(header) = a_header
            && header & 63 == ARITY
        {
            let Some(b_header) = b.header().filter(|other| other & 63 == ARITY) else {
                resolve_order!(TermKind::Tuple as isize - b.classify() as isize);
            };
            let av = Tuple::from_header(a, Header::from_bits(header));
            let bv = Tuple::from_header(b, Header::from_bits(b_header));
            // The arity word is the tuple length; erts compares it before walking elements.
            let arity_order = sign3(av.arity(), bv.arity());
            if arity_order != 0 {
                resolve_order!(arity_order);
            }
            match first_cmp_words(av.words(), bv.words(), 0) {
                Err(order) => resolve_order!(order),
                Ok(None) => resolve_order!(0),
                Ok(Some((index, left_term, right_term))) => {
                    let next = index + 1;
                    if next < av.arity() {
                        pending.push_array(&av.words()[next..], &bv.words()[next..]);
                    }
                    a = left_term;
                    b = right_term;
                    continue 'term;
                }
            }
        }
        // Port of erts/emulator/beam/utils.c:2309-2336 (erts_cmp_compound, boxed bitstrings),
        // OTP-29.1.1. Keep the headers from dispatch for ERTS_GET_BITSTRING.
        if let Some(a_header) =
            a_header.filter(|header| matches!(header & 63, HEAP_BITS | SUB_BITS))
        {
            let Some(b_header) = b
                .header()
                .filter(|header| matches!(header & 63, HEAP_BITS | SUB_BITS))
            else {
                resolve_order!(TermKind::Bitstring as isize - b.classify() as isize);
            };
            resolve_order!(bits_cmp(
                BinRef::from_header(a, a_header),
                BinRef::from_header(b, b_header),
                eq_only,
            ));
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
            TermKind::Bitstring => unreachable!("bitstrings use the boxed-header path"),
            TermKind::Record => {
                let av = record_view(&a).unwrap();
                let bv = record_view(&b).unwrap();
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
                let av = fun_view(&a).unwrap();
                let bv = fun_view(&b).unwrap();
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
            let header = Header::from_bits(crate::MAP_HEADER_FLATMAP);
            let (left, right) =
                eq_map_arrays(left_map, right_map, header).expect("equal-sized flatmaps");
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
            let order = isize::try_from(a - b).unwrap();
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
        (Some((ah, an, adata)), Some((bh, bn, bdata))) => {
            ah == bh && std::ptr::eq(an, bn) && adata == bdata
        }
        _ => false,
    }
}
/// Erlang `=:=` for implemented types. Signed zero compares by bit pattern.
#[inline]
pub fn exact_eq(a: Term, b: Term) -> bool {
    // Port of erts/emulator/beam/erl_utils.h:113 (EQ), OTP-29.1.1.
    a == b || (!both_immed(a, b) && crate::raw::eq(a, b) != 0)
}

/// Run `eq` after a caller's raw-word check, as `lists_member_2` does. Two bitstrings, the most
/// usual terms on the heap to be searched for, are compared here without the frame of `eq`.
// Port of `erl_bif_lists.c:1132`, OTP-29.1.1.
#[inline]
pub fn exact_eq_after_word_mismatch(a: Term, b: Term) -> bool {
    both_bitstrings_eq(a, b).unwrap_or_else(|| crate::raw::eq(a, b) != 0)
}

/// Whether two bitstrings are equal; `None` if one of the terms is something else.
// Port of erts/emulator/beam/utils.c (eq: HEAP_BITS_SUBTAG / SUB_BITS_SUBTAG), OTP-29.1.1.
#[inline(always)]
fn both_bitstrings_eq(a: Term, b: Term) -> Option<bool> {
    let bits_header = |term: Term| {
        term.header()
            .filter(|header| matches!(header & 63, HEAP_BITS | SUB_BITS))
    };
    Some(bits_eq(a, bits_header(a)?, b, bits_header(b)?))
}

// Port of `is_both_immed` in erts/emulator/beam/erl_term.h:184, OTP-29.1.1.
#[inline(always)]
fn both_immed(a: Term, b: Term) -> bool {
    Term(a.0 & b.0).is_immed()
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
    let mut pairs = left.iter().zip(right);
    let (x, y) = loop {
        let Some((&x, &y)) = pairs.next() else {
            return EqScan::Equal;
        };
        if x == y {
            continue;
        }
        let (x, y) = (Term(x), Term(y));
        if both_immed(x, y) {
            return EqScan::NotEqual;
        }
        // A bitstring, or a tuple with the same words, is settled here without a push.
        let (Some(xh), Some(yh)) = (boxed_header(x), boxed_header(y)) else {
            break (x, y);
        };
        if matches!(xh & 63, HEAP_BITS | SUB_BITS) {
            if !matches!(yh & 63, HEAP_BITS | SUB_BITS) || !bits_eq(x, xh, y, yh) {
                return EqScan::NotEqual;
            }
        } else if xh != yh
            || xh & 63 != ARITY
            || !(1..(xh >> 6) as usize + 1).all(|i| boxed_word(x, i) == boxed_word(y, i))
        {
            break (x, y);
        }
    };
    let next = left.len() - pairs.len();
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

/// The body of `eq`, exported to BeamAsm as `crate::raw::eq`.
// Port of erts/emulator/beam/utils.c:1125-1530 (eq), OTP-29.1.1.
#[inline(always)]
pub(crate) fn eq_walk(a: Term, b: Term) -> bool {
    if a == b {
        return true;
    }
    let mut default = WStackDefault::new();
    let mut default_slot = Some(&mut default);
    let mut pending: Option<WordStack<'_>> = None;
    let (mut a, mut b) = (a, b);
    loop {
        // `tailrecur_ne:` decides a pair of terms without parts, or gives their term arrays.
        let mut arrays: (&[u64], &[u64]) = 'ne: loop {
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
                            break 'ne (&[], &[]);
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
                                break 'ne (&[], &[]);
                            }
                            break 'ne (boxed_words_at(a, 1, len), boxed_words_at(b, 1, len));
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
                            let header = Header::from_bits(hdr);
                            let left = crate::raw::bignum_from_header(a, header);
                            let right = crate::raw::bignum_from_header(b, header);
                            if left.digits() != right.digits() {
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
                            if !matches!(bh & 63, HEAP_BITS | SUB_BITS) || !bits_eq(a, hdr, b, bh) {
                                return false;
                            }
                        }
                        MAP => {
                            // Port of erts/emulator/beam/utils.c (eq, MAP_SUBTAG), OTP-29.1.1.
                            if boxed_header(b) != Some(hdr) {
                                return false;
                            }
                            let Some((left, right)) = eq_map_arrays(a, b, Header::from_bits(hdr))
                            else {
                                return false;
                            };
                            break 'ne (left, right);
                        }
                        RECORD => {
                            if boxed_header(b) != Some(hdr) {
                                return false;
                            }
                            // Port of utils.c (eq, RECORD_SUBTAG): scan the definition
                            // term followed by the fields in instance storage order.
                            let arity = Header::from_bits(hdr).arityval();
                            let left = crate::raw::boxed_words_at(a, 1, arity);
                            let right = crate::raw::boxed_words_at(b, 1, arity);
                            break 'ne (left, right);
                        }
                        FUN => {
                            let Some(bh) = boxed_header(b) else {
                                return false;
                            };
                            if bh & 63 != FUN {
                                return false;
                            }
                            let av = crate::fun::fun_from_header(a, hdr);
                            let bv = crate::fun::fun_from_header(b, bh);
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
            break 'ne (&[], &[]);
        };
        // `term_array:` and `pop_next:`
        loop {
            match eq_term_array(arrays.0, arrays.1, &mut pending, &mut default_slot) {
                EqScan::Equal => {}
                EqScan::NotEqual => return false,
                EqScan::Next(x, y) => {
                    a = x;
                    b = y;
                    break;
                }
            }
            let Some(word) = pending.as_mut().and_then(WordStack::pop) else {
                return true;
            };
            let right = eq_wstack(&mut pending, &mut default_slot).pop_word();
            if word & 3 == 0 {
                let count = eq_wstack(&mut pending, &mut default_slot).pop_word();
                arrays = eq_array_words(word, right, usize::try_from(count).unwrap());
            } else {
                a = Term(word);
                b = Term(right);
                if a != b {
                    break;
                }
                arrays = (&[], &[]);
            }
        }
    }
}
/// Erlang `==`.
///
/// Two bitstrings are equal under `==` when they are under `=:=`; `eq`'s comparison of them needs no
/// order.
// Port of erts/emulator/beam/erl_utils.h (CMP_EQ, erts_cmp with eq_only), OTP-29.1.1.
#[inline(always)]
pub fn loose_eq(a: Term, b: Term) -> bool {
    a == b || (!both_immed(a, b) && loose_eq_unlike(a, b))
}

/// [`loose_eq`] of two terms that are not the same word and not both immediate.
#[inline]
fn loose_eq_unlike(a: Term, b: Term) -> bool {
    if let (Some(a), Some(b)) = (a.float_value(), b.float_value()) {
        return a == b;
    }
    both_bitstrings_eq(a, b).unwrap_or_else(|| cmp_compound(a, b, false, true) == 0)
}
