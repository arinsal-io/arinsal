//! Key lookup that returns a pointer to the value slot.
//!
//! Port of erts/emulator/beam/erl_map.c (`erts_maps_get`, `erts_hashmap_get`), OTP-29.1.1.

use super::read_word;
use arinsal_term::raw::term_from_bits;
use arinsal_term::{Header, Term, exact_eq, internal_hash};
use std::ptr::NonNull;

/// Returns the address of a value in a live flatmap or HAMT.
// Port of erts/emulator/beam/erl_map.c:186-217 (erts_maps_get), OTP-29.1.1: only the HAMT arm
// hashes the key (`hashmap_make_hash`); the flatmap arm compares keys without hashing.
#[inline]
pub(crate) fn get_ptr(map: Term, key: Term, header: Header) -> Option<NonNull<Term>> {
    if header.map_kind() == 0 {
        flatmap_get_ptr(map, key)
    } else {
        hashmap_get_key_ptr(map, key)
    }
}

/// Hashes the key and searches the HAMT. Out of line: a boxed key needs a call to be hashed, and
/// the registers saved around it are not needed for a flatmap.
#[inline(never)]
fn hashmap_get_key_ptr(map: Term, key: Term) -> Option<NonNull<Term>> {
    hashmap_get_ptr(map, key, internal_hash(key))
}

/// The flatmap arm of `erts_maps_get`: a word compare for an immediate key, `EQ` otherwise.
// Port of erts/emulator/beam/erl_map.c:189-217 (erts_maps_get), OTP-29.1.1.
#[inline(never)]
pub(crate) fn flatmap_get_ptr(map: Term, key: Term) -> Option<NonNull<Term>> {
    // SAFETY: the caller checked that the term is a live flatmap.
    let ptr = unsafe { map.raw_ptr() };
    let n = usize::try_from(read_word(ptr, 1)).unwrap();
    if n == 0 {
        return None;
    }
    let keys_tuple = term_from_bits(read_word(ptr, 2));
    // SAFETY: the checked flatmap's key tuple is live for this lookup.
    let keys = unsafe { keys_tuple.raw_ptr() }.wrapping_add(1);
    let values = ptr.wrapping_add(3).cast::<Term>();
    if key.is_immed() {
        // Four keys a turn: with a branch of its own for each, the position of a key that is
        // looked up again and again is predicted, and a turn costs one bound check.
        let key = key.tagged_word();
        let found = |index: usize| NonNull::new(values.wrapping_add(index).cast_mut());
        let mut index = 0;
        while index + 4 <= n {
            if read_word(keys, index) == key {
                return found(index);
            }
            if read_word(keys, index + 1) == key {
                return found(index + 1);
            }
            if read_word(keys, index + 2) == key {
                return found(index + 2);
            }
            if read_word(keys, index + 3) == key {
                return found(index + 3);
            }
            index += 4;
        }
        while index < n {
            if read_word(keys, index) == key {
                return found(index);
            }
            index += 1;
        }
        None
    } else {
        flatmap_get_boxed_ptr(keys, values, n, key)
    }
}

/// The search for a key that is compared with `EQ`. Out of line, so that the search for an
/// immediate key, which calls nothing, saves no registers.
#[inline(never)]
fn flatmap_get_boxed_ptr(
    keys: *const u64,
    values: *const Term,
    n: usize,
    key: Term,
) -> Option<NonNull<Term>> {
    (0..n)
        .find(|&index| exact_eq(term_from_bits(read_word(keys, index)), key))
        .and_then(|index| NonNull::new(values.wrapping_add(index).cast_mut()))
}

/// The HAMT arm of `erts_maps_get` with the key's hash already computed.
// Port of erts/emulator/beam/erl_map.c:2424-2474 (erts_hashmap_get), OTP-29.1.1.
pub(crate) fn hashmap_get_ptr(map: Term, key: Term, mut hash: u64) -> Option<NonNull<Term>> {
    // SAFETY: callers checked that the term is a live HAMT head.
    let ptr = unsafe { map.raw_ptr() };
    let mut node_ptr = ptr.wrapping_add(1);
    let mut node_header = Header::from_bits(read_word(ptr, 0));
    loop {
        let bitmap = node_header.hamt_bitmap();
        let mut index = usize::try_from(hash & 0xf).unwrap();
        if bitmap != u16::MAX {
            let bit = 1_u16 << index;
            if bitmap & bit == 0 {
                return None;
            }
            index = (bitmap & (bit - 1)).count_ones() as usize;
        }
        let child = term_from_bits(read_word(node_ptr, index + 1));
        if child.tagged_word() & 3 == 1 {
            // SAFETY: the list child is a live two-word leaf.
            let pair = unsafe { child.raw_ptr() };
            return if exact_eq(term_from_bits(read_word(pair, 0)), key) {
                leaf_value(pair)
            } else {
                None
            };
        }

        hash >>= 4;
        // SAFETY: a non-leaf child is a live boxed node.
        node_ptr = unsafe { child.raw_ptr() };
        node_header = Header::from_bits(read_word(node_ptr, 0));
        if node_header.thing_subtag() == 0 {
            let arity = node_header.arityval();
            for index in 0..arity {
                let leaf = term_from_bits(read_word(node_ptr, index + 1));
                // SAFETY: every collision tuple slot holds a live two-word leaf.
                let pair = unsafe { leaf.raw_ptr() };
                if exact_eq(term_from_bits(read_word(pair, 0)), key) {
                    return leaf_value(pair);
                }
            }
            return None;
        }
    }
}

/// The value slot of the `[Key | Value]` leaf at `pair`.
#[inline(always)]
fn leaf_value(pair: *const u64) -> Option<NonNull<Term>> {
    NonNull::new(pair.wrapping_add(1).cast_mut().cast())
}

/// Copies the term at a pointer returned by [`get_ptr`].
pub(crate) fn read_get_ptr(value: NonNull<Term>) -> Term {
    // SAFETY: `get_ptr` returns a value slot inside the still-live input map.
    unsafe { value.read() }
}
