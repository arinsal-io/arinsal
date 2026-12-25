//! Key lookup that returns a pointer to the value slot.
//!
//! Port of erts/emulator/beam/erl_map.c (`erts_maps_get`, `erts_hashmap_get`), OTP-29.1.1.

use super::read_word;
use arinsal_term::raw::term_from_bits;
use arinsal_term::{Header, Term, exact_eq, internal_hash};
use std::hint::select_unpredictable;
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
pub(crate) fn hashmap_get_ptr(map: Term, key: Term, hash: u64) -> Option<NonNull<Term>> {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("popcnt") {
        // SAFETY: the processor has the instruction.
        return unsafe { walk_popcnt(map, key, hash) };
    }
    walk(map, key, hash)
}

/// [`walk`] with the children of a node counted by one instruction.
///
/// # Safety
/// The processor has `popcnt`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "popcnt")]
unsafe fn walk_popcnt(map: Term, key: Term, hash: u64) -> Option<NonNull<Term>> {
    walk(map, key, hash)
}

/// Expected keys below a node from which all of its 16 slots are in use, and from which a child
/// is a node rather than a leaf.
const FULL_NODE_KEYS: usize = 128;
const INNER_CHILD_KEYS: usize = 48;

/// The walk of generated code (`emit_hashmap_get_element`) for every kind of key: full nodes
/// without their bitmap, then two levels without a branch on the kind of the first child.
#[inline(always)]
fn walk(map: Term, key: Term, mut hash: u64) -> Option<NonNull<Term>> {
    /// The bits of the bitmap up to and including that of the hash digit, moved up to bit 31. The
    /// digit's own bit is the uppermost: if it is clear, the key is not in the map.
    #[inline(always)]
    fn up_to_digit(bitmap: u16, hash: u64) -> u32 {
        u32::from(bitmap) << (31 - (hash & 0xf))
    }
    let is_absent = |bits: u32| bits >> 31 == 0;
    /// The slot of the digit's child, or the one before it if there is none. Slot 1 in place of
    /// the header, so that there always is a child to be read.
    #[inline(always)]
    fn child_index(bits: u32) -> usize {
        bits.count_ones().max(1) as usize
    }
    /// The bitmap of a node, or some bits of the key of a leaf.
    #[inline(always)]
    fn node_bitmap(node: *const u64) -> u16 {
        Header::from_bits(read_word(node, 0)).hamt_bitmap()
    }
    let untag = |child: u64| (child & !3) as *const u64;
    let is_node = |child: u64| child & 2 != 0;
    let leaf = |child: u64| {
        let pair = untag(child);
        exact_eq(term_from_bits(read_word(pair, 0)), key)
            .then(|| leaf_value(pair))
            .flatten()
    };

    // SAFETY: callers checked that the term is a live HAMT head.
    let mut node = unsafe { map.raw_ptr() };
    let mut keys = usize::try_from(read_word(node, 1)).unwrap();
    let mut bitmap = node_bitmap(node);
    // The root has a size word before its children.
    node = node.wrapping_add(1);
    while keys >= FULL_NODE_KEYS && bitmap == u16::MAX {
        let child = read_word(node, 1 + (hash & 0xf) as usize);
        hash >>= 4;
        keys >>= 4;
        if !is_node(child) {
            return leaf(child);
        }
        node = untag(child);
        bitmap = node_bitmap(node);
    }
    if keys >= INNER_CHILD_KEYS {
        let bits = up_to_digit(bitmap, hash);
        if is_absent(bits) {
            return None;
        }
        let child = read_word(node, child_index(bits));
        hash >>= 4;
        if !is_node(child) {
            return leaf(child);
        }
        node = untag(child);
        bitmap = node_bitmap(node);
    }
    let first_bits = up_to_digit(bitmap, hash);
    let slot = node.wrapping_add(child_index(first_bits));
    let first = read_word(slot, 0);
    node = untag(first);
    let second_bits = up_to_digit(node_bitmap(node), hash >> 4);
    let below = node.wrapping_add(child_index(second_bits));
    let has_second = is_node(first);
    let mut child = read_word(select_unpredictable(has_second, below, slot), 0);
    // Unlike generated code, this does not leave it to the comparison of the leaf's key, which can
    // be a long one.
    if is_absent(first_bits & select_unpredictable(has_second, second_bits, u32::MAX)) {
        return None;
    }
    hash >>= 8;
    while is_node(child) {
        node = untag(child);
        let header = Header::from_bits(read_word(node, 0));
        if header.thing_subtag() == 0 {
            // A collision node, a tuple of leaves.
            return (1..=header.arityval()).find_map(|index| leaf(read_word(node, index)));
        }
        let bits = up_to_digit(header.hamt_bitmap(), hash);
        if is_absent(bits) {
            return None;
        }
        child = read_word(node, child_index(bits));
        hash >>= 4;
    }
    leaf(child)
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
