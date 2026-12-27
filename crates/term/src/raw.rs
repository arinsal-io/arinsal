//! Raw heap word access for the collector: the one place where `crates/term` code that
//! moves objects dereferences a heap address. Callers pass addresses, never references, and
//! uphold the contract of each primitive.
//!
//! This file holds the word load/store primitives and declares the submodules by subject; the
//! typed accessor set for validated terms ([`Cons`], [`Tuple`], [`boxed_header`]) lives in
//! `cons`, `tuple` and `boxed`, and is public so that BIF loops outside this crate can walk
//! lists and tuples with erts-shaped code while staying in safe Rust.
//! Ports of erts/emulator/beam/erl_term.h and binary.c, OTP-29.1.1.
//! The `eq` array reads port erts/emulator/beam/utils.c.

use crate::{Header, Term};
use std::sync::atomic::Ordering;

mod code_ptr;
pub use code_ptr::{ErtsCodePtr, cp_val, is_cp, make_cp};
mod uninit;
pub use uninit::{Uninit, halloc_uninit};
mod process_info_bin;
pub(crate) use process_info_bin::{
    for_each_process_info_binary, process_info_bin_list, process_info_binary_refcount,
};
mod heap_alloc;
pub use heap_alloc::{
    cleanup_process_off_heap, deallocate_process_heap, halloc, heap_only_alloc,
    is_gc_desired_internal,
};
pub(crate) use heap_alloc::{clear_for_exit, heap_limit_addr};
mod phash2_trap;
pub(crate) use phash2_trap::Phash2TrapBuf;
mod literal_area;
pub(crate) use literal_area::{copy_literal_area, owned_literal_area};
pub use literal_area::{
    copy_literal_area_ptr, current_copy_literal_area, publish_copy_literal_area, take_literal_area,
};
mod dist_link;
pub use dist_link::{
    ErtsDerefDistEntryFn, ErtsFindOrInsertDistEntryFn, ErtsRefDistEntryFn, ErtsStartTimerCallbackFn,
};
pub(crate) use dist_link::{
    deref_dist_entry, find_or_insert_dist_entry, ref_dist_entry, start_timer_callback,
};
mod fun_table;
pub use fun_table::{
    ErtsExportGetOrMakeStubFn, ErtsFunEntryGetOrMakeStubFn, ExportStatic, bind_lambda_literal,
    unbound_lambda_literal,
};
pub(crate) use fun_table::{export_get_or_make_stub, fun_entry_get_or_make_stub};
mod copy_shallow;
pub use copy_shallow::{copy_shallow_x, finish_shallow_copy};
mod refs;
pub(crate) use refs::write_ref_thing;
pub use refs::{
    ERTS_REF_THING_SIZE, erts_make_ref_in_buffer, local_ref_with_ids, local_ref_with_process_heap,
};
mod subtract_union;
pub use subtract_union::SubtractUnion;
mod msg_fragment;
pub(crate) use msg_fragment::{
    free_message_fragment, free_ref_node, message_fragment_alloc_size, message_fragment_mem,
    message_fragment_next, message_fragment_off_heap_first, message_fragment_set_next,
    message_fragment_set_used_size, message_fragment_used_size, message_fragment_words,
};
mod signal_node;
pub(crate) use signal_node::{
    NODE_HEADER_BYTES, node_drop_value, node_from, node_from_mut, node_header_write,
    node_message_words, node_message_words_mut, node_mlenoffs, node_set_from, node_set_mlenoffs,
    node_set_specific, node_set_tag, node_specific, node_tag, node_take_value, node_value,
    node_value_mut, node_write_message_words, node_write_prefix, node_write_value,
};
mod cons;
pub use cons::{Cons, ListIter, list_to_tuple, proper_list_len};
mod tuple;
pub use tuple::{Tuple, Tuple2, TuplePosition, term_at_pointer};
mod bin_ref;
use bin_ref::HEADER_BIN_REF;
pub use bin_ref::{BinRef, erts_bin_bytes_to_list};
mod flatmap;
pub(crate) use flatmap::flatmap_view;
pub use flatmap::{MapRef, usort_flatmap_in_place, validate_and_sort_flatmap};
mod boxed;
pub(crate) use boxed::{
    bignum_from_header, boxed_word, boxed_words_at, cons_word, cons_words, eq_recv_mark_id,
    hash_array_term, hash_boxed_array, heap_children, object_address, word_at,
};
pub use boxed::{
    bignum_to_i128, boxed_header, boxed_object_word_count, boxed_object_words_equal,
    copy_boxed_object_words, float_value, fun_view, make_pos_bignum_header, record_view,
    set_stacktrace_freason, with_bignum_digits,
};
mod bitstring;
use bitstring::erl_sub_bits_init;
pub use bitstring::{
    BitstringRef, PinnedBitstring, binary_payload, bitstring_br_val, bitstring_extent,
    copy_to_binary_payload, erts_bin_ref_orig_size, erts_build_sub_bitstring, erts_get_bitstring,
    erts_get_bitstring_ref, erts_get_bitstring_ref_from_header, erts_pin_bitstring, get_bitstring,
    is_byte, pinned_bitstring_binary, wrap_refc_bitstring, write_heap_bitstring,
};
pub(crate) use bitstring::{atom_literal_bytes, init_heap_bits};
mod iolist_binary;
use iolist_binary::iolist_iovec_sub_bits;
pub use iolist_binary::{
    IovecSegment, UninitBitstringWithAddress, erts_pin_writable_binary, erts_shrink_binary_term,
};
mod term_builder;
pub use term_builder::{decode_ets_binary, decode_ets_magic_ref};
mod external;
pub use external::{InlineExternalPid, external_dist_entry, pid_node_name};
pub(crate) use external::{
    compare_external_pid_keys, compare_monitor_ref_keys, external_pid_number,
    external_ref_from_header, external_ref_identity, external_ref_number, external_thing_data,
    external_thing_node, internal_ref_number, node_entry,
};
mod eq_hash;
pub(crate) use eq_hash::{
    PairEnds, WordPairs, eq_array_words, flatmap_pairs, hashmap_pairs, ihash_mix_end,
};
pub use eq_hash::{eq, erts_cmp_compound};
mod word_stack;
pub use word_stack::{DEF_WSTACK_SIZE, SavedWordStack, WStackDefault, WordStack};
pub(crate) mod bignum;
pub(crate) mod bignum_div;
pub(crate) mod erl_bits;
mod erl_map;
mod off_heap;
pub(crate) use erl_bits::{
    AlignedBinaryBytes, copy_bits_fwd, erts_cmp_bits, erts_get_aligned_binary_bytes,
    with_unaligned_binary_bytes,
};
pub use erl_bits::{
    UninitBitstring, copy_binary_to_buffer, copy_binary_to_buffer_raw, erts_bs_start_match_3,
    writable_bytes_mut,
};
pub use erl_map::boxed_object_words;
pub use erl_map::{
    HashMapIterator, HashMapNode, HxNodeArray, hashmap_from_array, hashmap_subtree_size,
};
pub(crate) use erl_map::{boxed_term_range, produce_heap};
pub(crate) use erl_map::{hashmap_iterator_init, hashmap_iterator_next};
pub(crate) use erl_map::{hxnode, node_cmp_hash, node_cmp_key, swap_nodes};
pub(crate) use off_heap::{OffHeapHeader, OffHeapSlot};

// SAFETY: The pointers address the process's own blocks and immutable code. Scheduler ownership
// transfers the process as a whole, with concurrent field access governed by the process locks.
unsafe impl Send for crate::NativeAbi {}
// SAFETY: Shared references expose only copies of the pointer words.
unsafe impl Sync for crate::NativeAbi {}

// SAFETY: The heap is address-stable, and its shared readers only access immutable allocations.
// The heap's mutation methods require an exclusive borrow.
unsafe impl Sync for crate::VecHeap {}

/// `t->seg_table[ix>>INDEX_PAGE_SHIFT][ix&INDEX_PAGE_MASK]`: the entry of a published index.
///
/// The caller checks the table's published entry count first (or holds an atom of a live term).
/// `index_put_entry` stores the page and the slot before it increases that count with release
/// ordering, so both pointers are initialized for every accepted index.
// Port of erts/emulator/beam/index.h:79 (erts_index_lookup), OTP-29.1.1.
#[inline(always)]
pub(crate) fn index_lookup_published<'a, E>(
    seg_table: *mut *mut *mut crate::index_table::IndexSlot,
    ix: usize,
) -> &'a E {
    use crate::index_table::{INDEX_PAGE_MASK, INDEX_PAGE_SHIFT};
    use std::sync::atomic::AtomicPtr;
    // SAFETY: a published index is below `limit`, so its page pointer lies in the live
    // `seg_table` vector; the writer stores it atomically before publishing the index.
    let page = unsafe { AtomicPtr::from_ptr(seg_table.wrapping_add(ix >> INDEX_PAGE_SHIFT)) }
        .load(Ordering::Acquire);
    // SAFETY: a published index implies its page and slot were stored first; the slot is
    // written atomically by `index_put_entry` only.
    let slot = unsafe { AtomicPtr::from_ptr(page.wrapping_add(ix & INDEX_PAGE_MASK)) }
        .load(Ordering::Acquire);
    // SAFETY: the slot is the leading `IndexSlot` of an entry `E`; the append-only table keeps
    // a published entry live for the borrow.
    unsafe { &*slot.cast::<E>() }
}

pub(crate) mod copy;
pub(crate) mod dist_ext;
pub mod node_table;
pub use copy::{
    BlockHeap, cleanup_off_heap, cleanup_off_heap_comp, copy_ets_element_into,
    copy_ets_element_shared, copy_struct_at, copy_struct_litopt_at, copy_struct_one_pass,
    for_each_off_heap_binary, for_each_off_heap_binary_comp, header_is_thing,
};
mod byte_cells;
pub mod byte_stage;
pub mod cons_run;
pub mod cons_walk;
pub mod estack;
pub mod heap_frag;
/// `ERTS_INVALID_HFRAG_PTR` (erl_gc.h), the `live_hf_end` of a collection no BIF epilogue started.
pub use heap_frag::INVALID_HFRAG_PTR;
pub(crate) mod atom_table;
pub mod heap_words;
pub mod magic_bin;
pub mod process_create;
pub mod pstack;
pub(crate) mod rwmtx_data;
pub mod shared_words;

/// Reads a term from its stored tagged word, such as a process's `common.id`.
///
/// # Safety contract
/// If `bits` encodes a pointer, its storage must stay live and unmoved while the term is used.
#[inline(always)]
pub fn term_from_bits(bits: u64) -> Term {
    // SAFETY: callers keep the storage of pointer-bearing terms live and unmoved.
    unsafe { Term::from_raw_bits(bits) }
}

/// Reads the word at `address`.
///
/// Contract: `address` is word-aligned and names an initialized word in a live allocation,
/// heap fragment or reserved destination that the caller owns or may read immutably.
#[inline(always)]
fn load(address: usize) -> u64 {
    load_at(address as *const u64)
}

#[inline(always)]
fn load_at(address: *const u64) -> u64 {
    // SAFETY: the contract above; the collector has exclusive access to the process heap.
    unsafe { *address }
}

/// Writes `value` to the word at `address`.
///
/// Contract: `address` is word-aligned and inside a live heap block, heap fragment or
/// destination range the calling collection owns exclusively, with no live Rust reference
/// to the word.
#[inline(always)]
fn store(address: usize, value: u64) {
    store_at(address as *mut u64, value);
}

#[inline(always)]
fn store_at(address: *mut u64, value: u64) {
    // SAFETY: the contract above.
    unsafe { *address = value }
}

/// Tag the address of a cons cell. A provisional link may only be traversed after its
/// two words have been initialized. The null address is reserved for the BeamAsm exit sentinel.
// Port of erts/emulator/beam/erl_term.h (make_list), OTP-29.1.1.
#[inline(always)]
pub fn make_list(hp: *mut u64) -> Term {
    Term::from_ptr(hp, 1)
}

/// The header word of a tuple of `arity` elements.
// Port of erts/emulator/beam/erl_term.h (make_arityval), OTP-29.1.1.
#[inline(always)]
pub const fn make_arityval(arity: usize) -> u64 {
    ((arity as u64) << 6) | crate::ARITY
}

/// Tag an initialized boxed object's address.
// Port of erts/emulator/beam/erl_term.h (make_boxed), OTP-29.1.1.
#[inline(always)]
pub fn make_boxed(hp: *mut u64) -> Term {
    Term::from_ptr(hp, 2)
}

// Port of erts/emulator/beam/erl_term.h (erts_write_heap_filler), OTP-29.1.1.
#[inline(always)]
pub(crate) fn write_heap_filler(start: *mut u64, words: usize) {
    store_at(start, ((words as u64 - 1) << 6) | crate::POS_BIG);
}

/// Write `CONS(hp, car, cdr)` to two words reserved by the caller.
// Port of erts/emulator/beam/erl_term.h:240-241 (CONS), OTP-29.1.1.
#[inline(always)]
pub(crate) fn cons_at(hp: *mut u64, car: Term, cdr: Term) -> Term {
    store(hp as usize, car.bits());
    store(hp.wrapping_add(1) as usize, cdr.bits());
    make_list(hp)
}

/// Copies `words` words from `src` to `dst`.
///
/// Contract: both ranges are word-aligned, inside owned live blocks, readable respectively
/// writable for `words` words, and do not overlap.
#[inline(always)]
pub(crate) fn copy_words(src: usize, dst: usize, words: usize) {
    // SAFETY: the contract above.
    unsafe { std::ptr::copy_nonoverlapping(src as *const u64, dst as *mut u64, words) }
}

/// Words of the boxed object with header `header` at `address` (header word included).
///
/// Contract: `address` names a live boxed object of an owned heap block or fragment with
/// its complete payload initialized (see [`boxed_object_words`]).
#[inline(always)]
pub(crate) fn boxed_words(header: Header, address: usize) -> usize {
    // SAFETY: the contract above.
    unsafe { boxed_object_words(header, address as *const u64) }
}

// ---------------------------------------------------------------------------------------
// View types for validated terms (plan step 7.A U4, "term kernel"). A view is constructed
// only by a checked test (`Cons::try_from(term)`, `Tuple::try_from(term)`, ...) and is then
// the proof that the term has that shape; its accessors read the heap with no further test,
// like the erts macros list_val/CAR/CDR/tuple_val/arityval. The tag is folded into the load
// offset (`ldur x, [term, #-1]`), so a list walk has no pointer-masking step in its
// dependent chain.
//
// Lifetime `'h` is the lifetime of the heap area the term lives in. A `TryFrom<Term>` cannot
// borrow, so `'h` is chosen by the caller (inferred); the callers' contract is the one every
// checked `Term` accessor already relies on: the term was produced by the runtime
// (`TermBuilder`, a heap reservation, the loader) and its heap area is live and neither moved
// nor freed (no GC, no heap fragment release) while a view is used.
// ---------------------------------------------------------------------------------------

/// Reads the word at byte distance `offset` from the tagged term word `word`.
///
/// Contract: `word + offset` is the address of an initialized word of a live heap object
/// (see the section comment).
#[inline(always)]
fn read_tagged(word: u64, offset: i64) -> u64 {
    // SAFETY: the contract above; the offset folds the primary tag, so the address is the
    // 8-aligned object address plus a whole number of words.
    unsafe { *(word.wrapping_add_signed(offset) as *const u64) }
}

fn write_tagged(word: u64, offset: i64, value: u64) {
    // SAFETY: the offset names an allocated word of an object the current process may mutate.
    unsafe { *(word.wrapping_add_signed(offset) as *mut u64) = value }
}

/// The checked test failed: the term does not have the requested shape.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WrongShape;

/// The tagged term for word `index` of `words` (a pointer into a reserved block).
///
/// `tag` is the primary tag: 1 list, 2 boxed. Panics when `index` is outside `words`, so the
/// returned pointer always names a word of the slice.
#[inline(always)]
pub fn term_at(words: &[u64], index: usize, tag: u64) -> Term {
    assert!(index < words.len() && tag < 4);
    Term((words.as_ptr() as u64).wrapping_add(8 * index as u64) | tag)
}
