//! Port of `erts/emulator/beam/erl_map.c` and `jit/beam_jit_common.cpp`, OTP-29.1.1.

use crate::{CheckedFlatMap, header};
use arinsal_term::raw::{MapRef, halloc_uninit, term_from_bits};
use arinsal_term::{HeapAlloc, Term};
use std::mem::MaybeUninit;

#[cfg(target_arch = "aarch64")]
mod aarch64;
#[cfg(target_arch = "aarch64")]
pub(crate) use aarch64::{HashmapMergeFrame, Scan};
mod hashmap_insert;
pub(crate) use hashmap_insert::hashmap_insert;
mod jit_map_elements;
pub use jit_map_elements::beam_jit_get_map_elements;
mod hashmap_delete;
pub(crate) use hashmap_delete::hashmap_delete;
mod flatmap_put;
pub(crate) use flatmap_put::{flatmap_put, flatmap_put_absent};
pub use flatmap_put::{update, update_with_freshness};
mod map_get;
pub(crate) use map_get::{flatmap_get_ptr, get_ptr, hashmap_get_ptr, read_get_ptr};
mod hashmap_merge;
#[cfg(not(target_arch = "aarch64"))]
pub(crate) use hashmap_merge::HashmapMergeFrame;
pub(crate) use hashmap_merge::{HamtCursor, merge_collision_node, top_frame};
mod flatmap_from_list;
pub(crate) use flatmap_from_list::flatmap_from_validated_pairs;
pub use flatmap_from_list::{ConsCursor, flatmap_from_validated_list};
mod map_next;
pub use map_next::erts_internal_map_next_3;
pub(crate) use map_next::flatmap_next;

/// Reserve uninitialized words for a flatmap.
// Port of erts/emulator/beam/erl_map.c (hashmap_from_validated_list, hashmap_delete), OTP-29.1.1.
#[inline(always)]
pub(crate) fn produce<H: HeapAlloc + ?Sized>(
    heap: &mut H,
    words: usize,
) -> (&mut [MaybeUninit<u64>], *mut u64) {
    halloc_uninit(heap, words).into_words()
}

// Port of erts/emulator/beam/erl_term.h (make_boxed, make_list), OTP-29.1.1.
#[inline(always)]
pub(crate) fn boxed(ptr: *mut u64) -> Term {
    term_from_bits(ptr as u64 | 2)
}

#[inline(always)]
pub(crate) fn cons(ptr: *mut u64) -> Term {
    term_from_bits(ptr as u64 | 1)
}

// Port of erts/emulator/beam/erl_map.h (flatmap_get_size, hashmap_size), OTP-29.1.1.
#[inline(always)]
pub(crate) fn map_size(map: Term) -> usize {
    // SAFETY: the caller checked that the term is a live map head.
    let ptr = unsafe { map.raw_ptr() };
    usize::try_from(read_word(ptr, 1)).unwrap()
}

// Port of erts/emulator/beam/erl_map.h (flatmap_get_keys), OTP-29.1.1.
#[inline(always)]
pub(crate) fn flatmap_keys_tuple(map: Term) -> Term {
    // SAFETY: the caller checked that the term is a live flatmap head.
    let ptr = unsafe { map.raw_ptr() };
    term_from_bits(read_word(ptr, 2))
}

// Port of erts/emulator/beam/erl_map.h (flatmap_val), OTP-29.1.1.
#[inline(always)]
pub(crate) fn flatmap_ref(map: &CheckedFlatMap) -> MapRef<'_> {
    // SAFETY: the checked flatmap and its key tuple remain live during this operation.
    unsafe { MapRef::flatmap_val(map.term()) }
}

// Port of erts/emulator/beam/erl_map.c (map_merge_mixed), OTP-29.1.1.
#[inline(always)]
pub(crate) fn flatmap_on_heap<H: HeapAlloc + ?Sized>(map: Term, _heap: &H) -> MapRef<'_> {
    // SAFETY: the BIF input is a flatmap and its key tuple remains live under the heap borrow.
    unsafe { MapRef::flatmap_val(map) }
}

// Port of erts/emulator/beam/erl_map.c (flatmap_merge, erts_maps_take), OTP-29.1.1.
#[inline(always)]
pub(crate) fn produce_with_flatmaps<H: HeapAlloc + ?Sized, const N: usize>(
    heap: &mut H,
    words: usize,
    maps: [Term; N],
) -> (&mut [MaybeUninit<u64>], *mut u64, [MapRef<'_>; N]) {
    let (output, hp) = produce(heap, words);
    // SAFETY: HAlloc preserves the live input maps and reserves disjoint output storage.
    let views = maps.map(|map| unsafe { MapRef::flatmap_val(map) });
    (output, hp, views)
}

// Port of erts/emulator/beam/erl_map.c (erts_maps_take), OTP-29.1.1.
#[inline(always)]
pub(crate) fn copy_terms(dst: &mut [MaybeUninit<u64>], src: &[Term]) {
    // SAFETY: Term is transparent over u64. The initialized source supplies every tagged word.
    let words = unsafe { std::slice::from_raw_parts(src.as_ptr().cast(), src.len()) };
    dst.write_copy_of_slice(words);
}

/// The `n` keys or values of a live flatmap, from the address of the first.
#[inline(always)]
pub(crate) fn terms_at<'h>(first: *const u64, n: usize) -> &'h [Term] {
    // SAFETY: Term is transparent over u64, and the callers take the address and the number from
    // the header of a flatmap that stays live and unmoved during the search.
    unsafe { std::slice::from_raw_parts(first.cast(), n) }
}

/// Insert in a HAMT already selected by the caller's map-header check.
///
/// # Safety
/// `map` must be a live HAMT head.
// Port of erts/emulator/beam/erl_map.c:2477-2794 (erts_hashmap_insert), OTP-29.1.1.
#[inline]
pub unsafe fn erts_hashmap_insert<H: HeapAlloc + ?Sized>(
    map: Term,
    key: Term,
    value: Term,
    is_update: bool,
    heap: &mut H,
) -> Term {
    hashmap_insert(map, key, value, is_update, heap)
}

/// `DEF_ESTACK_SIZE` words: the default array of `DECLARE_ESTACK`.
const DEF_ESTACK_SIZE: usize = 16;
/// `HAMT_MAX_LEVEL`: `sizeof(erts_ihash_t) * CHAR_BIT / 4`.
const HAMT_MAX_LEVEL: usize = 16;
const HAMT_HEAD_ARRAY_SZ: usize = 18;
/// `MAP_HEADER_HAMT_HEAD_ARRAY`.
const MAP_HEADER_HAMT_HEAD_ARRAY: u64 = header(2, 0xffff);

/// `hashmap_bitcount`.
const fn hashmap_bitcount(word: u16) -> u32 {
    word.count_ones()
}
/// `hashmap_index`.
#[inline(always)]
fn hashmap_index(hx: u64) -> u32 {
    u32::try_from(hx & 0xf).unwrap()
}

#[inline(always)]
fn read_word(words: *const u64, index: usize) -> u64 {
    // SAFETY: callers select an initialized word of a live node, list, or loader triplet.
    unsafe { words.wrapping_add(index).read() }
}

#[inline(always)]
fn write_words<const N: usize>(hp: *mut u64, words: [u64; N]) {
    // SAFETY: callers name words of a block that they have reserved and not yet handed out.
    unsafe { hp.cast::<[u64; N]>().write(words) };
}

/// Port of erts/emulator/beam/erl_map.h:213-216 (HAMT_SUBTAG_*), OTP-29.1.1.
const HAMT_SUBTAG_NODE_BITMAP: u64 = 0x6c;
const HAMT_SUBTAG_HEAD_ARRAY: u64 = 0xac;
const HAMT_SUBTAG_HEAD_BITMAP: u64 = 0xec;
