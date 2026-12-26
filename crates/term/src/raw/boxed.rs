//! Access to boxed objects by header: words, children, floats, bignum digits, funs and records.
//!
//! Port of erts/emulator/beam/erl_term.h (`boxed_val`, `_unchecked_thing_arityval`, `is_float`, `is_big`) and
//! big.h (`BIG_V`), OTP-29.1.1.

use super::cons::Cons;
use super::erl_map::HashMapNode;
use super::erl_map::boxed_term_range;
use super::{read_tagged, write_tagged};
use crate::{ARITY, Header, Term};

/// The header word of a boxed term (`*boxed_val(term)`), `None` for other primary tags.
///
/// Port of erts/emulator/beam/erl_term.h (`is_boxed`, `boxed_val`), OTP-29.1.1.
#[inline(always)]
pub fn boxed_header(term: Term) -> Option<u64> {
    (term.0 & 3 == 2).then(|| read_tagged(term.0, -2))
}

/// Word at `word_index` of a live boxed object (`0` is the header word).
///
/// Contract: `term` is a live boxed term (`term.0 & 3 == 2`) with at least
/// `word_index + 1` initialized words.
// Port of erts/emulator/beam/erl_term.h (`boxed_val(term)[word_index]`), OTP-29.1.1.
#[inline(always)]
pub(crate) fn boxed_word(term: Term, word_index: usize) -> u64 {
    read_tagged(term.0, (word_index * size_of::<u64>()) as i64 - 2)
}

/// The address of the list cell or boxed object of a live term, if this is its primary tag.
#[inline(always)]
pub(crate) fn object_address(term: Term, tag: u64) -> Option<u64> {
    let address = term.0.wrapping_sub(tag);
    (address & 3 == 0).then_some(address)
}

/// Word at `word_index` of the live object at [`object_address`].
#[inline(always)]
pub(crate) fn word_at(object: u64, word_index: usize) -> u64 {
    read_tagged(object, (word_index * size_of::<u64>()) as i64)
}

/// Words in a live boxed object. The layout determines the initialized range.
#[inline(always)]
pub(crate) fn boxed_words_at<'h>(term: Term, first: usize, len: usize) -> &'h [u64] {
    let address = term.0.wrapping_add((first * size_of::<u64>()) as u64) - 2;
    // SAFETY: callers derive the range from the live object's layout and keep its heap stable.
    unsafe { std::slice::from_raw_parts(address as *const u64, len) }
}

/// The head (0) or the tail (1) of a live list cell.
#[inline(always)]
pub(crate) fn cons_word(list: Term, index: usize) -> u64 {
    debug_assert!(list.0 & 3 == 1 && index < 2);
    read_tagged(list.0, (index * size_of::<u64>()) as i64 - 1)
}

/// The head and the tail of a live list cell.
#[inline(always)]
pub(crate) fn cons_words<'h>(list: Term) -> &'h [u64] {
    debug_assert!(list.0 & 3 == 1);
    // The same address with the tag of a boxed object.
    boxed_words_at(Term(list.0 + 1), 0, 2)
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (prio_queue_check_recv_marks), OTP-29.1.1.
pub(crate) fn heap_children(term: &Term) -> &[u64] {
    if Cons::try_from(*term).is_ok() {
        return cons_words(*term);
    }
    let Some(header) = boxed_header(*term).map(Header::from_bits) else {
        return &[];
    };
    if header.thing_subtag() == ARITY {
        return boxed_words_at(*term, 1, header.arityval());
    }
    let range = if header.thing_subtag() == crate::MAP
        && header.map_kind() != crate::MAP_HEADER_TAG_FLATMAP_HEAD
    {
        HashMapNode::from_header(*term, header).child_range()
    } else {
        // SAFETY: the header belongs to the live boxed object.
        let ptr = unsafe { term.raw_ptr() };
        // SAFETY: the decoded header gives the term range of that object.
        unsafe { boxed_term_range(header, ptr) }
    };
    boxed_words_at(*term, range.start, range.len())
}

impl Term {
    /// Expose the raw tagged word, which may contain a heap address.
    ///
    /// # Safety
    /// Pointer-bearing terms must not outlive their heap or be reused as an
    /// address without ensuring the heap stays alive and unmoved.
    // Port of erts/emulator/beam/erl_term.h (Eterm), OTP-29.1.1.
    #[inline]
    pub const unsafe fn raw_bits(self) -> u64 {
        self.0
    }

    /// Reconstruct a term from its raw 64-bit representation.
    ///
    /// # Safety
    /// Pointer-bearing terms must refer to live storage owned by the caller.
    // Port of erts/emulator/beam/erl_term.h (Eterm), OTP-29.1.1.
    #[inline]
    pub const unsafe fn from_raw_bits(bits: u64) -> Self {
        Self(bits)
    }

    /// Access the untagged heap pointer.
    ///
    /// # Safety
    /// Keep the heap live and prevent mutation or movement for the duration of access.
    // Port of erts/emulator/beam/erl_term.h (ptr_val), OTP-29.1.1.
    #[inline]
    pub unsafe fn raw_ptr(self) -> *const u64 {
        (self.0 & !7) as *const u64
    }
}

/// `erts_msgq_eq_recv_mark_id__`: the same word, or two boxed things (internal refs or
/// bignums) with the same header and data words.
// Port of erts/emulator/beam/erl_proc_sig_queue.h:2092-2120 (erts_msgq_eq_recv_mark_id__),
// OTP-29.1.1.
#[inline]
pub(crate) fn eq_recv_mark_id(term1: Term, term2: Term) -> bool {
    if term1 == term2 {
        return true;
    }
    let (Some(header1), Some(header2)) = (boxed_header(term1), boxed_header(term2)) else {
        return false;
    };
    if header1 != header2 {
        return false;
    }
    // Both are refs or bignums, whose `thing_arityval` is the header arity.
    let arity = (header1 >> 6) as i64;
    (1..=arity).all(|ix| read_tagged(term1.0, 8 * ix - 2) == read_tagged(term2.0, 8 * ix - 2))
}

/// Address of the first data word of a live tuple or record.
// Port of erts/emulator/beam/erl_term_hashing.c (make_hash, tuple and record), OTP-29.1.1.
#[inline(always)]
pub(crate) fn hash_boxed_array(term: Term) -> u64 {
    (term.0 & !7) + size_of::<u64>() as u64
}

/// Term at the array cursor saved by `make_hash`.
// Port of erts/emulator/beam/erl_term_hashing.c (MAKE_HASH_TERM_ARRAY_OP), OTP-29.1.1.
#[inline(always)]
pub(crate) fn hash_array_term(cursor: u64) -> Term {
    Term(read_tagged(cursor, 0))
}

/// Copy the raw words of a live boxed object into an erts match-program stream.
// Port of erts/emulator/beam/erl_db_util.c (dmc_one_term), OTP-29.1.1.
pub fn copy_boxed_object_words(term: Term, destination: &mut impl Extend<u64>) {
    // SAFETY: callers pass a live boxed term and keep its owning heap alive while DMC copies it.
    let pointer = unsafe { term.raw_ptr() };
    let words = crate::size_object(term);
    // SAFETY: callers pass a live boxed term and keep its owning heap alive while DMC copies it.
    destination.extend(
        unsafe { std::slice::from_raw_parts(pointer, words) }
            .iter()
            .copied(),
    );
}

/// Number of words in an inline reference or bignum object beginning with `header`.
#[inline(always)]
pub fn boxed_object_word_count(header: u64) -> Option<usize> {
    match header & 63 {
        crate::POS_BIG | crate::NEG_BIG | crate::REF | crate::EXTERNAL_REF => {
            Some(((header >> 6) as usize).wrapping_add(1))
        }
        _ => None,
    }
}

/// Compare a live boxed object with the inline words in a match-program instruction.
#[inline(always)]
pub fn boxed_object_words_equal(term: Term, words: &[u64]) -> bool {
    let Some(header) = boxed_header(term) else {
        return false;
    };
    let Some(count) = boxed_object_word_count(header) else {
        return false;
    };
    if words.len() < count {
        return false;
    }
    // SAFETY: `term` is the live boxed object validated above.
    let ptr = unsafe { term.raw_ptr() };
    // SAFETY: `count` is the validated boxed object's word count.
    let term_words = unsafe { std::slice::from_raw_parts(ptr, count) };
    term_words == &words[..count]
}

/// Header for a positive bignum with `arity` digits.
// Port of erts/emulator/beam/erl_term.h (make_pos_bignum_header), OTP-29.1.1.
#[inline(always)]
pub fn make_pos_bignum_header(arity: usize) -> u64 {
    ((arity as u64) << 6) | crate::POS_BIG
}

/// Value of a boxed float term (`GET_DOUBLE`).
///
/// Port of erts/emulator/beam/erl_term.h (`GET_DOUBLE`), OTP-29.1.1. Same view contract as
/// the other accessors of this section: the term's heap stays live.
#[inline(always)]
pub fn float_value(term: Term) -> Option<f64> {
    (term.is_boxed() && boxed_word(term, 0) == (1 << 6) | crate::FLOAT)
        .then(|| f64::from_bits(boxed_word(term, 1)))
}

/// `BIG_SIGN` and `BIG_DIGIT` of an already-dispatched bignum.
// Port of erts/emulator/beam/erl_term.h (big_val, BIG_ARITY, BIG_SIGN), OTP-29.1.1.
#[inline(always)]
pub(crate) fn bignum_from_header<'h>(term: Term, header: Header) -> crate::BigRef<'h> {
    debug_assert!(matches!(
        header.thing_subtag(),
        crate::POS_BIG | crate::NEG_BIG
    ));
    crate::BigRef {
        digits: boxed_words_at(term, 1, header.arityval()),
        negative: header.thing_subtag() == crate::NEG_BIG,
    }
}

/// Run `f` on a live bignum's little-endian digits and sign.
// Port of erts/emulator/beam/erl_term.h (big_val / big_v), OTP-29.1.1.
#[inline(always)]
pub fn with_bignum_digits<R>(term: Term, f: impl FnOnce(&[u64], bool) -> R) -> Option<R> {
    let header = Header::from_bits(boxed_header(term)?);
    if !matches!(header.thing_subtag(), crate::POS_BIG | crate::NEG_BIG) {
        return None;
    }
    let big = bignum_from_header(term, header);
    Some(f(big.digits(), big.is_negative()))
}

/// Update the freason word of the running process's saved stack trace.
// Port of erts/emulator/beam/beam_common.c (get_freason_ptr_from_exc, raw_raise), OTP-29.1.1.
pub fn set_stacktrace_freason(stack: Term, freason: u64) {
    if boxed_header(stack)
        .map(Header::from_bits)
        .is_some_and(|header| {
            matches!(header.thing_subtag(), crate::POS_BIG | crate::NEG_BIG)
                && header.arityval() > 0
        })
    {
        write_tagged(stack.0, 8 - 2, freason);
    }
}

/// Convert a boxed bignum to signed 128-bit form when it fits.
// Port of erts/emulator/beam/big.c (term_to_Sint128), OTP-29.1.1.
#[inline(always)]
pub fn bignum_to_i128(term: Term) -> Option<i128> {
    with_bignum_digits(term, |digits, negative| {
        if digits.len() > 2 {
            return None;
        }
        let magnitude = u128::from(digits[0]) | (u128::from(*digits.get(1).unwrap_or(&0)) << 64);
        if negative {
            if magnitude > (i128::MAX as u128) + 1 {
                None
            } else if magnitude == (i128::MAX as u128) + 1 {
                Some(i128::MIN)
            } else {
                Some(-(magnitude as i128))
            }
        } else {
            i128::try_from(magnitude).ok()
        }
    })?
}

/// Borrowed fun entry of a fun term (`fun_val`, `is_local_fun`).
///
/// The caller keeps the fun's heap and code-table entry live for the borrow.
// Port of erts/emulator/beam/erl_fun.h (ErlFunThing, is_local_fun), OTP-29.1.1.
#[inline(always)]
pub fn fun_view(term: &Term) -> Option<crate::FunRef<'_>> {
    let header = boxed_header(*term)?;
    (header & 63 == crate::FUN).then(|| crate::fun::fun_from_header(*term, header))
}

/// Borrowed native record instance with its definition (`RECORD_INST_P`, `RECORD_DEF_P`).
///
/// The caller keeps the instance and its definition live for the borrow.
// Port of erts/emulator/beam/erl_record.h (RECORD_INST_P, RECORD_DEF_P), OTP-29.1.1.
#[inline(always)]
pub fn record_view(term: &Term) -> Option<crate::RecordRef<'_>> {
    let header = boxed_header(*term)?;
    (header & 63 == crate::RECORD).then(|| crate::record::record_from_header(*term, header))
}
