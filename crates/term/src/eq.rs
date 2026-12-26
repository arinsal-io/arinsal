//! `eq`: exact equality of two terms.
//!
//! [`eq`](crate::raw::eq) scans both terms for the first two elements that are not the same word
//! and continues in them. The elements that follow stay in registers, so there is no work stack,
//! and no frame, until elements follow at two levels at once. Then [`eq_walk`] goes on.
// Port of erts/emulator/beam/utils.c (eq), OTP-29.1.1.

use crate::raw::{
    BinRef, PairEnds, WStackDefault, WordPairs, WordStack, boxed_word, cons_word,
    external_ref_identity, flatmap_pairs, hashmap_pairs, object_address, word_at,
};
use crate::{
    ARITY, EXTERNAL_PID, EXTERNAL_PORT, EXTERNAL_REF, FLOAT, FUN, HEAP_BITS, Header, MAP,
    MAP_HEADER_FLATMAP, NEG_BIG, PID_REF_THING_HEADER, POS_BIG, RECORD, REF, SUB_BITS, Term,
    is_magic_ref_thing_with_hdr,
};

/// Two different words of one primary tag.
enum Pair<'h> {
    /// Equal if these words are equal terms.
    Words(WordPairs<'h>),
    /// The same, and the walk is at the first two that are not the same word.
    Cells(WordPairs<'h>),
    /// Equal if these two terms are, which are not the same word.
    Last(Term, Term),
    /// Settled without looking at another term: what `eq` returns.
    Settled(i32),
    /// For [`open_other`].
    Other,
}

/// `tailrecur_ne:` for two different words of one primary tag. The kinds that most data consists of
/// are looked at here, with few enough values for the registers that a leaf function has.
#[inline(always)]
fn open_pair<'h>(mut a: Term, mut b: Term) -> Pair<'h> {
    if a.0 & 3 == 1 {
        loop {
            if cons_word(a, 0) != cons_word(b, 0) {
                return Pair::Cells(WordPairs::of_cells(a, b));
            }
            (a, b) = (Term(cons_word(a, 1)), Term(cons_word(b, 1)));
            if a == b {
                return Pair::Settled(1);
            }
            // On to the next cells, as long as there are two.
            if (a.0 | b.0) & 2 != 0 {
                return Pair::Last(a, b);
            }
        }
    }
    // An immediate is equal to its own word only.
    if a.is_immed() {
        return Pair::Settled(0);
    }
    let (header, other) = (boxed_word(a, 0), boxed_word(b, 0));
    let same = header == other;
    if same && header & 63 == ARITY {
        Pair::Words(WordPairs::of_boxed(a, b, 1, (header >> 6) as usize))
    } else if header & 63 < FLOAT {
        // utils.c (eq, FUN_SUBTAG): the header has the kind, the arity and the size of the
        // environment, and the staged tables have one entry for each fun and each export.
        if header & 63 == FUN && same && boxed_word(a, 1) == boxed_word(b, 1) {
            return Pair::Words(WordPairs::of_boxed(a, b, 2, (header >> 16 & 255) as usize));
        }
        // References and integers.
        Pair::Other
    } else if header & 63 == HEAP_BITS && other & 63 == HEAP_BITS {
        Pair::Settled(heap_bits_eq(a, b).into())
    } else if same && header == MAP_HEADER_FLATMAP {
        flatmap_pairs(a, b).map_or(Pair::Settled(0), Pair::Words)
    } else if same && header & 63 == FLOAT {
        Pair::Settled((boxed_word(a, 1) == boxed_word(b, 1)).into())
    } else {
        Pair::Other
    }
}

/// [`open_pair`] for the boxed terms of other kinds.
#[inline(always)]
fn open_other<'h>(a: Term, b: Term) -> Pair<'h> {
    let (header, other) = (boxed_word(a, 0), boxed_word(b, 0));
    let same = header == other;
    let words = |first, len| Pair::Words(WordPairs::of_boxed(a, b, first, len));
    let settled = |equal: bool| Pair::Settled(equal.into());
    match header & 63 {
        HEAP_BITS | SUB_BITS if matches!(other & 63, HEAP_BITS | SUB_BITS) => {
            Pair::Settled(bits_eq(a, b))
        }
        MAP if same => {
            hashmap_pairs(a, b, Header::from_bits(header)).map_or(Pair::Settled(0), Pair::Words)
        }
        // The header has the sign and the number of digits.
        POS_BIG | NEG_BIG if same => {
            let mut digits = WordPairs::of_boxed(a, b, 1, (header >> 6) as usize);
            settled(digits.unlike().is_none())
        }
        REF if same => {
            let (a1, b1) = (boxed_word(a, 1), boxed_word(b, 1));
            let magic = |word| is_magic_ref_thing_with_hdr(header, word);
            if a1 == b1 {
                // A magic reference has the address of its binary here.
                settled(
                    magic(a1)
                        || boxed_word(a, 2) == boxed_word(b, 2)
                            && (header != PID_REF_THING_HEADER
                                || boxed_word(a, 3) == boxed_word(b, 3)),
                )
            } else if magic(a1) || magic(b1) {
                Pair::Settled(eq_ref_numbers(a, b))
            } else {
                Pair::Settled(0)
            }
        }
        REF if other & 63 == REF => Pair::Settled(eq_ref_numbers(a, b)),
        // utils.c (eq, RECORD_SUBTAG): the definition term, then the fields in the order in
        // which the instance stores them.
        RECORD if same => words(1, Header::from_bits(header).arityval()),
        // utils.c:1279-1324: the node, and the number and the serial. The word between them is a
        // link of the heap.
        EXTERNAL_PID | EXTERNAL_PORT if same => {
            settled(boxed_word(a, 1) == boxed_word(b, 1) && boxed_word(a, 3) == boxed_word(b, 3))
        }
        EXTERNAL_REF if other & 63 == EXTERNAL_REF => {
            // How many numbers, in the lower half, and the first one.
            let numbers = |word: u64| word & 0xffff_ffff;
            let (a3, b3) = (boxed_word(a, 3), boxed_word(b, 3));
            if boxed_word(a, 1) != boxed_word(b, 1) {
                Pair::Settled(0)
            } else if numbers(a3) == 3 && numbers(b3) == 3 {
                settled(a3 == b3 && boxed_word(a, 4) == boxed_word(b, 4))
            } else {
                Pair::Settled(eq_external_ref(a, b))
            }
        }
        _ => Pair::Settled(0),
    }
}

/// Whether two bitstrings that are objects of their own are equal. The last words first: strings of
/// one size often begin alike.
///
/// Only the size tells where the bits end. The header is that of the object, which is longer than
/// the bits need after `erts_shrink_binary_term` (erl_bits.c) has cut a binary on the heap.
// Port of erts/emulator/beam/utils.c (eq, HEAP_BITS_SUBTAG: `ERTS_GET_BITSTRING`, `a_size == b_size`,
// `erts_cmp_bits`), OTP-29.1.1.
#[inline(always)]
fn heap_bits_eq(a: Term, b: Term) -> bool {
    let size = boxed_word(a, 1);
    if size != boxed_word(b, 1) {
        return false;
    }
    // The index of the last word with bits, or of the size if there are none.
    let last = 1 + (size.wrapping_add(63) >> 6) as usize;
    let unlike = boxed_word(a, last) ^ boxed_word(b, last);
    // The first bit is the uppermost one of the first byte.
    if u64::from_be(unlike) >> (size.wrapping_neg() & 63) != 0 {
        return false;
    }
    last <= 2 || WordPairs::of_boxed(a, b, 2, last - 2).unlike().is_none()
}

/// The bits in use in the last word of a bitstring of `size` bits, more than zero, on the heap.
#[inline(always)]
fn last_bits(size: u64) -> u64 {
    // The first bit is the uppermost one of the first byte.
    (u64::MAX << (size.wrapping_neg() & 63)).to_be()
}

/// The numbers of two references of any kind. Those that one of them has not are zero.
#[inline(never)]
fn eq_ref_numbers(a: Term, b: Term) -> i32 {
    (a.internal_ref_numbers_n().0 == b.internal_ref_numbers_n().0).into()
}

// Port of erts/emulator/beam/utils.c:1325-1405 (eq, EXTERNAL_REF_SUBTAG), OTP-29.1.1.
#[inline(never)]
fn eq_external_ref(a: Term, b: Term) -> i32 {
    let (an, ai, mut al) = external_ref_identity(a).unwrap();
    let (bn, bi, mut bl) = external_ref_identity(b).unwrap();
    // `common_len` compare, then the longer ref's tail must be zero.
    while al > 1 && ai[al - 1] == 0 {
        al -= 1;
    }
    while bl > 1 && bi[bl - 1] == 0 {
        bl -= 1;
    }
    (an == bn && ai[..al] == bi[..bl]).into()
}

/// `eq` of two terms, as long as elements follow at one level only. Returns an `int`, as
/// [`eq_walk`] does, so that going on there is a jump.
#[inline(always)]
pub(crate) fn eq_terms(mut a: Term, mut b: Term) -> i32 {
    if a == b {
        return 1;
    }
    // The elements after the two terms.
    let mut rest = WordPairs::NONE;
    loop {
        if (a.0 ^ b.0) & 3 != 0 {
            return 0;
        }
        // The first two unlike elements.
        let inner = match open_pair(a, b) {
            Pair::Words(mut words) => words.unlike().map(|pair| (pair, words)),
            Pair::Cells(cells) => Some((cells.here(), cells)),
            Pair::Last(x, y) => Some(((x, y), WordPairs::NONE)),
            Pair::Settled(0) => return 0,
            Pair::Settled(_) => None,
            Pair::Other if rest.is_last() => return eq_other(a, b),
            Pair::Other => return eq_other_and(a, b, rest.ends, rest.at),
        };
        (a, b) = if let Some(((x, y), words)) = inner {
            if !words.is_last() {
                if !rest.is_last() {
                    // Elements follow at two levels. They matter if these two can be equal.
                    if x.is_immed() || y.is_immed() {
                        return 0;
                    }
                    return eq_walk(words.ends, words.at, rest.ends, rest.at);
                }
                rest = words;
            }
            (x, y)
        } else {
            match rest.next_unlike() {
                Some(pair) => pair,
                None => return 1,
            }
        };
    }
}

/// `eq` of two boxed terms of the kinds that [`open_pair`] leaves.
#[inline(never)]
fn eq_other(a: Term, b: Term) -> i32 {
    let mut words = match open_other(a, b) {
        Pair::Words(words) => words,
        Pair::Settled(equal) => return equal,
        Pair::Cells(_) | Pair::Last(..) | Pair::Other => unreachable!(),
    };
    match words.unlike() {
        None => 1,
        Some(_) => eq_walk(
            words.ends,
            words.at,
            WordPairs::NONE.ends,
            WordPairs::NONE.at,
        ),
    }
}

/// [`eq_other`], and of the elements after the two terms.
#[inline(never)]
fn eq_other_and(a: Term, b: Term, ends: PairEnds<'_>, at: isize) -> i32 {
    if eq_other(a, b) == 0 {
        return 0;
    }
    let mut rest = WordPairs { ends, at };
    match rest.next_unlike() {
        None => 1,
        Some(_) => eq_walk(rest.ends, rest.at, WordPairs::NONE.ends, WordPairs::NONE.at),
    }
}

/// Goes on with a stack where the walk through two arrays is, and then after `rest`.
///
/// The elements that follow stay in registers while two terms are looked at, and go on the stack
/// only if these have elements of their own that are not the same words.
#[inline(never)]
fn eq_walk<'h>(ends: PairEnds<'h>, at: isize, after: PairEnds<'h>, after_at: isize) -> i32 {
    let mut default = WStackDefault::<16>::new();
    let mut stack = WordStack::declare(&mut default);
    let after = WordPairs {
        ends: after,
        at: after_at,
    };
    if !after.is_last() {
        after.push(&mut stack);
    }
    let mut rest = WordPairs { ends, at };
    let (mut a, mut b) = rest.here();
    loop {
        if (a.0 ^ b.0) & 3 != 0 {
            return 0;
        }
        let opened = match open_pair(a, b) {
            Pair::Other => open_other(a, b),
            opened => opened,
        };
        let inner = match opened {
            Pair::Words(mut words) => words.unlike().map(|pair| (pair, words)),
            Pair::Cells(cells) => Some((cells.here(), cells)),
            Pair::Last(x, y) => Some(((x, y), WordPairs::NONE)),
            Pair::Settled(0) => return 0,
            Pair::Settled(_) => None,
            Pair::Other => unreachable!(),
        };
        (a, b) = if let Some((pair, words)) = inner {
            if !words.is_last() {
                if !rest.is_last() {
                    rest.push(&mut stack);
                }
                rest = words;
            }
            pair
        } else {
            loop {
                if let Some(pair) = rest.next_unlike() {
                    break pair;
                }
                let Some(words) = WordPairs::pop(&mut stack) else {
                    return 1;
                };
                rest = words;
            }
        };
    }
}

/// The place of a key that is not immediate among the keys of a small map.
///
/// These tend to be of one shape: `{b_var, 17}`, `{x, 3}`, short strings. They differ in one of a
/// few words, and most of them have no more. So one key among several is searched by its words.
// Beyond erts, whose loops over the keys of a flatmap (erl_map.c) call `eq` for every key.
#[inline(always)]
pub fn key_position(keys: &[Term], key: Term) -> Option<usize> {
    debug_assert!(!key.is_immed());
    if let &[only] = keys {
        return (only == key || crate::raw::eq(only, key) != 0).then_some(0);
    }
    key_position_by_words(keys, key)
}

/// Searches by the first words of the key, up to three after the header, as far as an equal key
/// has them too. Only for a key that has more words, or can have another form, `eq` is asked.
///
/// Every shape has its own loop, in its own function: this one is a jump without a frame.
#[inline(never)]
fn key_position_by_words(keys: &[Term], key: Term) -> Option<usize> {
    let object = key.0 & !3;
    // An immediate is equal to its own word only.
    let immediate = |index| Term(word_at(object, index)).is_immed();
    if key.is_list() {
        return match (immediate(0), immediate(1)) {
            (false, _) => key_position_from(keys, key, 0),
            (true, false) => search_words::<1, false>(keys, key),
            (true, true) => search_words::<2, true>(keys, key),
        };
    }
    let header = word_at(object, 0);
    let count = header >> 6;
    match header & 63 {
        ARITY if count > 0 && immediate(1) => match count {
            1 => search_words::<2, true>(keys, key),
            _ if !immediate(2) => search_words::<2, false>(keys, key),
            2 => search_words::<3, true>(keys, key),
            _ if !immediate(3) => search_words::<3, false>(keys, key),
            3 => search_words::<4, true>(keys, key),
            _ => search_words::<4, false>(keys, key),
        },
        // The number, or the digits. The header has the sign and the number of these.
        FLOAT => search_words::<2, true>(keys, key),
        POS_BIG | NEG_BIG => match count {
            1 => search_words::<2, true>(keys, key),
            2 => search_words::<3, true>(keys, key),
            _ => search_words::<4, false>(keys, key),
        },
        // The entry; the header has the size of the environment.
        FUN if header >> 16 & 255 == 0 => search_words::<2, true>(keys, key),
        FUN => search_words::<2, false>(keys, key),
        EXTERNAL_PID | EXTERNAL_PORT => search_external(keys, key),
        HEAP_BITS if word_at(object, 1) > 0 => search_bits(keys, key),
        REF if !is_magic_ref_thing_with_hdr(header, word_at(object, 1)) => search_ref(keys, key),
        _ => key_position_from(keys, key, 0),
    }
}

/// Searches by the first `N` words, which are the `WHOLE` key or its beginning.
#[inline(never)]
fn search_words<const N: usize, const WHOLE: bool>(keys: &[Term], key: Term) -> Option<usize> {
    let object = key.0 & !3;
    let words: [u64; N] = std::array::from_fn(|index| word_at(object, index));
    // The first word is the header, without which the object may have no others. Then from the
    // last, because keys of one shape begin alike.
    let like = |other| {
        word_at(other, 0) == words[0]
            && (1..N)
                .rev()
                .all(|index| word_at(other, index) == words[index])
    };
    search(keys, key, like, |_| WHOLE)
}

/// Searches a process or port of another node by the node, the number and the serial.
#[inline(never)]
fn search_external(keys: &[Term], key: Term) -> Option<usize> {
    let object = key.0 & !3;
    let (header, node, data) = (word_at(object, 0), word_at(object, 1), word_at(object, 3));
    let like = |other| {
        word_at(other, 0) == header && word_at(other, 3) == data && word_at(other, 1) == node
    };
    search(keys, key, like, |_| true)
}

/// Searches a bitstring that is an object of its own by its size and its last two words, of which
/// the first can be the size again. The header of an equal one can be another: see
/// [`heap_bits_eq`].
#[inline(never)]
fn search_bits(keys: &[Term], key: Term) -> Option<usize> {
    let object = key.0 & !3;
    let size = word_at(object, 1);
    let (last, mask) = match size {
        ..=64 => (2, last_bits(size)),
        65..=128 => (3, last_bits(size)),
        _ => (3, u64::MAX),
    };
    let words = (word_at(object, last - 1), word_at(object, last));
    let like = |other| {
        let kind = word_at(other, 0) & 63;
        if kind != HEAP_BITS {
            // A part of another bitstring can have the same bits.
            return kind == SUB_BITS;
        }
        // An object of that size has these words.
        word_at(other, 1) == size
            && (word_at(other, last) ^ words.1) & mask == 0
            && word_at(other, last - 1) == words.0
    };
    search(keys, key, like, |other| {
        size <= 128 && word_at(other, 0) & 63 == HEAP_BITS
    })
}

/// Searches a reference of this node that is not magic by its words.
#[inline(never)]
fn search_ref(keys: &[Term], key: Term) -> Option<usize> {
    let object = key.0 & !3;
    let header = word_at(object, 0);
    let end = (header >> 6) as usize;
    let words = (word_at(object, 1), word_at(object, 2), word_at(object, end));
    let like = |other| {
        let other_header = word_at(other, 0);
        if other_header != header {
            return other_header & 63 == REF;
        }
        let one = word_at(other, 1);
        if one != words.0 {
            // A magic reference has its numbers elsewhere.
            return is_magic_ref_thing_with_hdr(header, one);
        }
        word_at(other, 2) == words.1 && word_at(other, end) == words.2
    };
    search(keys, key, like, |other| {
        word_at(other, 0) == header && word_at(other, 1) == words.0
    })
}

/// The first key that is `like` the one looked for, if that is `enough`; otherwise `eq` is asked
/// from there on. Both get the object of a key with the same primary tag.
#[inline(always)]
fn search(
    keys: &[Term],
    key: Term,
    like: impl Fn(u64) -> bool,
    enough: impl Fn(u64) -> bool,
) -> Option<usize> {
    let tag = key.0 & 3;
    for (index, &other) in keys.iter().enumerate() {
        if let Some(object) = object_address(other, tag)
            && like(object)
        {
            if enough(object) {
                return Some(index);
            }
            return key_position_from(keys, key, index);
        }
    }
    None
}

/// The place of the key at `start` or behind it.
// Port of the key loops in erts/emulator/beam/erl_map.c (erts_maps_get), OTP-29.1.1.
#[inline(never)]
fn key_position_from(keys: &[Term], key: Term, start: usize) -> Option<usize> {
    (start..keys.len()).find(|&index| keys[index] == key || crate::raw::eq(keys[index], key) != 0)
}

/// Whether two bitstrings at any place in any storage are equal: the sizes first, then the bits.
/// The result is an `int`, as that of `eq`.
// Port of erts/emulator/beam/utils.c (eq: HEAP_BITS_SUBTAG / SUB_BITS_SUBTAG, `a_size == b_size`
// before `erts_cmp_bits`) and erl_bits.h (erts_cmp_bits), OTP-29.1.1.
#[inline(never)]
fn bits_eq(a: Term, b: Term) -> i32 {
    let bits = |term| BinRef::from_header(term, boxed_word(term, 0));
    let (a, b) = (bits(a), bits(b));
    if a.bit_len() != b.bit_len() {
        return 0;
    }
    i32::from(match (a.bytes(), b.bytes()) {
        (Some(a), Some(b)) => bytes_eq(a, b),
        _ => shifted_bits_eq(a, b),
    })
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

/// Erlang `=:=` for implemented types. Signed zero compares by bit pattern.
#[inline]
pub fn exact_eq(a: Term, b: Term) -> bool {
    // Port of erts/emulator/beam/erl_utils.h:113 (EQ), OTP-29.1.1.
    a == b || (!both_immed(a, b) && crate::raw::eq(a, b) != 0)
}

/// Run `eq` after a caller's raw-word check, as `lists_member_2` does.
// Port of `erl_bif_lists.c:1132`, OTP-29.1.1.
#[inline]
pub fn exact_eq_after_word_mismatch(a: Term, b: Term) -> bool {
    crate::raw::eq(a, b) != 0
}

// Port of `is_both_immed` in erts/emulator/beam/erl_term.h:184, OTP-29.1.1.
#[inline(always)]
fn both_immed(a: Term, b: Term) -> bool {
    Term(a.0 & b.0).is_immed()
}

/// Erlang `==`.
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
    crate::cmp_compound(a, b, false, true) == 0
}
