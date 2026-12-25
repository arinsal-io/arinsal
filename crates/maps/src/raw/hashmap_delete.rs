//! HAMT deletion.
//!
//! Port of erts/emulator/beam/erl_map.c (`hashmap_delete`), OTP-29.1.1.

use super::{
    DEF_ESTACK_SIZE, HAMT_HEAD_ARRAY_SZ, MAP_HEADER_HAMT_HEAD_ARRAY, boxed, hashmap_bitcount,
    hashmap_index, read_word,
};
use crate::{LIMIT, header, merge};
use arinsal_term::raw::estack::ErtsEStack;
use arinsal_term::raw::term_from_bits;
use arinsal_term::{Header, HeapAlloc, Term, exact_eq, internal_hash};
use std::mem::MaybeUninit;

// Port of erts/emulator/beam/erl_map.c:2881-3184 (hashmap_delete), OTP-29.1.1.
// Shape values model THE_NON_VALUE, a list leaf, and a boxed subtree.
pub(crate) fn hashmap_delete<H: HeapAlloc + ?Sized>(
    map: Term,
    key: Term,
    map_size: usize,
    heap: &mut H,
    mut value: Option<&mut Option<Term>>,
) -> Term {
    let mut default = [MaybeUninit::uninit(); DEF_ESTACK_SIZE];
    let mut stack = ErtsEStack::<u64, DEF_ESTACK_SIZE>::new(&mut default);
    let mut node = map;
    let mut reserve_words = 0;
    let mut hash = internal_hash(key);

    loop {
        if node.tagged_word() & 3 == 1 {
            // SAFETY: the list tag identifies a live leaf reached from the input map.
            let leaf = unsafe { node.raw_ptr() };
            if !exact_eq(term_from_bits(read_word(leaf, 0)), key) {
                return Term::NON_VALUE;
            }
            if let Some(output) = value.as_mut() {
                **output = Some(term_from_bits(read_word(leaf, 1)));
            }
            break;
        }

        // SAFETY: this live node is a boxed head, bitmap node, or collision tuple.
        let source = unsafe { node.raw_ptr() };
        let h = Header::from_bits(read_word(source, 0));
        if h.thing_subtag() == 0 {
            let arity = h.arityval();
            let mut index = 0;
            while index < arity {
                let leaf = term_from_bits(read_word(source, 1 + index));
                // SAFETY: slots within the collision tuple contain live list leaves.
                let pair = unsafe { leaf.raw_ptr() };
                if exact_eq(term_from_bits(read_word(pair, 0)), key) {
                    if let Some(output) = value.as_mut() {
                        **output = Some(term_from_bits(read_word(pair, 1)));
                    }
                    break;
                }
                index += 1;
            }
            if index == arity {
                return Term::NON_VALUE;
            }
            stack.push2(index as u64, node.tagged_word());
            reserve_words += arity + 1;
            break;
        }

        let kind = h.map_kind();
        let slot = hashmap_index(hash);
        if kind == 2 {
            hash >>= 4;
            reserve_words += HAMT_HEAD_ARRAY_SZ;
            stack.push2(u64::from(slot), node.tagged_word());
            node = term_from_bits(read_word(source, 2 + slot as usize));
            continue;
        }
        let bitmap = h.hamt_bitmap();
        let bit = 1_u16 << slot;
        let (index, count) = if kind == 1 && bitmap == u16::MAX {
            (slot, 16)
        } else {
            if kind == 1 && bitmap & bit == 0 {
                return Term::NON_VALUE;
            }
            (
                hashmap_bitcount(bitmap & (bit - 1)),
                hashmap_bitcount(bitmap),
            )
        };
        stack.push4(
            u64::from(count),
            u64::from(bit),
            u64::from(index),
            node.tagged_word(),
        );
        if kind == 3 && bitmap & bit == 0 {
            return Term::NON_VALUE;
        }
        hash >>= 4;
        let offset = if kind == 3 { 2 } else { 1 };
        reserve_words += count as usize + offset;
        node = term_from_bits(read_word(source, offset + index as usize));
    }

    // Port of erts/emulator/beam/erl_map.c (hashmap_delete), OTP-29.1.1.
    // erts flattens only after the deletion walk has already found the key.
    let new_size = map_size - 1;
    if new_size <= LIMIT {
        drop(stack);
        return merge::flatmap_from_hashmap_without(map, key, new_size, heap);
    }

    let need_words = reserve_words
        .checked_sub(1)
        .expect("a hashmap deletion path reserves at least one word");
    let mut cursor = heap.alloc_halloc(need_words);
    let start = cursor;
    let mut replacement = Term::NON_VALUE;

    while !stack.is_empty() {
        let frame = term_from_bits(stack.pop());
        // SAFETY: the down walk saved this boxed node and HAlloc preserves it.
        let source = unsafe { frame.raw_ptr() };
        let h = Header::from_bits(read_word(source, 0));
        if h.thing_subtag() == 0 {
            let arity = h.arityval();
            let index = usize::try_from(stack.pop()).unwrap();
            if arity == 2 {
                replacement = term_from_bits(read_word(source, 1 + (1 - index)));
                continue;
            }
            // SAFETY: the deletion walk reserved the resized collision tuple here.
            unsafe { cursor.write(((arity - 1) as u64) << 6) };
            let next = hashmap_delete_copy(cursor.wrapping_add(1), source.wrapping_add(1), index);
            let next = hashmap_delete_copy(next, source.wrapping_add(2 + index), arity - index - 1);
            replacement = boxed(cursor);
            cursor = next;
            continue;
        }

        let kind = h.map_kind();
        if kind == 2 {
            let removed_slot = usize::try_from(stack.pop()).unwrap();
            if replacement.is_non_value() {
                let bitmap = u16::MAX ^ (1 << removed_slot);
                // SAFETY: the reserved block includes a head with 15 children.
                unsafe { cursor.write(header(3, bitmap)) };
                // SAFETY: both the original and new head have a size word.
                unsafe { cursor.wrapping_add(1).write(read_word(source, 1) - 1) };
                let next = hashmap_delete_copy(
                    cursor.wrapping_add(2),
                    source.wrapping_add(2),
                    removed_slot,
                );
                let next = hashmap_delete_copy(
                    next,
                    source.wrapping_add(3 + removed_slot),
                    15 - removed_slot,
                );
                replacement = boxed(cursor);
                cursor = next;
            } else {
                // SAFETY: HAlloc reserved the array head and its size.
                unsafe { cursor.write(MAP_HEADER_HAMT_HEAD_ARRAY) };
                // SAFETY: both the original and new head have a size word.
                unsafe { cursor.wrapping_add(1).write(read_word(source, 1) - 1) };
                let next = hashmap_delete_copy(cursor.wrapping_add(2), source.wrapping_add(2), 16);
                // SAFETY: the saved hash nibble selects one of the 16 copied child slots.
                unsafe {
                    cursor
                        .wrapping_add(2 + removed_slot)
                        .write(replacement.tagged_word())
                };
                replacement = boxed(cursor);
                cursor = next;
            }
            continue;
        }

        let index = usize::try_from(stack.pop()).unwrap();
        let bit = u16::try_from(stack.pop()).unwrap();
        let count = usize::try_from(stack.pop()).unwrap();
        let bitmap = h.hamt_bitmap();
        if kind == 3 {
            let output = cursor;
            let removed = replacement.is_non_value();
            let out_bitmap = if removed { bitmap ^ bit } else { bitmap };
            // SAFETY: the deletion walk reserved this bitmap head.
            unsafe { output.write(header(3, out_bitmap)) };
            // SAFETY: both the original and the rebuilt head have a size word.
            unsafe { output.wrapping_add(1).write(read_word(source, 1) - 1) };
            let mut next =
                hashmap_delete_copy(output.wrapping_add(2), source.wrapping_add(2), index);
            if !removed {
                // SAFETY: the rebuilt head retains the slot for the replacement.
                unsafe { next.write(replacement.tagged_word()) };
                next = next.wrapping_add(1);
            }
            cursor = hashmap_delete_copy(next, source.wrapping_add(3 + index), count - index - 1);
            replacement = boxed(output);
            continue;
        }

        if replacement.is_non_value() {
            if count == 1 {
                continue;
            }
            if count == 2 {
                let other_index = 1 - index;
                let sibling = term_from_bits(read_word(source, 1 + other_index));
                if sibling.tagged_word() & 3 == 1 {
                    replacement = sibling;
                } else {
                    // SAFETY: the reserved block has room for a one-child bitmap node here.
                    unsafe { cursor.write(header(1, bitmap ^ bit)) };
                    // SAFETY: this is its one reserved child slot.
                    unsafe { cursor.wrapping_add(1).write(sibling.tagged_word()) };
                    replacement = boxed(cursor);
                    cursor = cursor.wrapping_add(2);
                }
                continue;
            }
            let out_bitmap = bitmap ^ bit;
            // SAFETY: the deletion walk reserved a bitmap word here.
            unsafe { cursor.write(header(1, out_bitmap)) };
            let next = hashmap_delete_copy(cursor.wrapping_add(1), source.wrapping_add(1), index);
            let next = hashmap_delete_copy(next, source.wrapping_add(2 + index), count - index - 1);
            replacement = boxed(cursor);
            cursor = next;
        } else {
            if replacement.tagged_word() & 3 == 1 && count == 1 {
                continue;
            }
            // SAFETY: the deletion walk reserved a node with the original child count.
            unsafe { cursor.write(h.bits()) };
            let next = hashmap_delete_copy(cursor.wrapping_add(1), source.wrapping_add(1), index);
            // SAFETY: the rebuilt node retains the reserved slot for the replacement.
            unsafe { next.write(replacement.tagged_word()) };
            let next = hashmap_delete_copy(
                next.wrapping_add(1),
                source.wrapping_add(2 + index),
                count - index - 1,
            );
            replacement = boxed(cursor);
            cursor = next;
        }
    }
    let end = start.wrapping_add(need_words);
    debug_assert!(cursor <= end);
    heap.hrelease(end, cursor);
    replacement
}

// Port of erts/emulator/beam/erl_map.c:3037-3178 (hashmap_delete child array copies), OTP-29.1.1.
#[inline(always)]
fn hashmap_delete_copy(dest: *mut u64, source: *const u64, count: usize) -> *mut u64 {
    for i in 0..count {
        // SAFETY: the deletion walk reserved these output slots, and each input word is a child.
        unsafe { dest.wrapping_add(i).write(read_word(source, i)) };
    }
    dest.wrapping_add(count)
}
