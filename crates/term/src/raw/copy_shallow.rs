//! Shallow copy of one self-contained table block into a destination heap.
//!
//! Port of erts/emulator/beam/copy.c (`copy_shallow_x`), OTP-29.1.1.

use super::copy;
use super::external::external_thing_node;
use super::off_heap::OffHeapHeader;
use super::{load_at, store_at};
use crate::{ARITY, BIN_REF, SUB_BITS, Term};

/// Copy one self-contained table block word by word, offsetting its pointers and linking its
/// off-heap things into `dst`. The caller reserves one destination word per source word.
// Port of erts/emulator/beam/copy.c:1936 (`copy_shallow_x`), OTP-29.1.1.
pub fn copy_shallow_x(
    block: &[u64],
    hpp: &mut *mut u64,
    off_heap: &mut crate::ErlOffHeap,
) -> *mut u64 {
    let offset = (*hpp as u64).wrapping_sub(block.as_ptr() as u64);
    copy_shallow_from::<false>(block.as_ptr(), block.len(), offset, hpp, off_heap)
}

/// Finish a word-for-word copy of `words` words of a table block, made at `copy`: move its pointers
/// by `offset` and link its off-heap things, which the table block keeps alive, into `off_heap`.
// Port of erts/emulator/beam/copy.c:1936 (`copy_shallow_x`), OTP-29.1.1.
pub fn finish_shallow_copy(
    copy: *mut u64,
    words: usize,
    offset: u64,
    off_heap: &mut crate::ErlOffHeap,
) {
    copy_shallow_from::<true>(copy, words, offset, &mut { copy }, off_heap);
}

/// `copy_shallow_x` of `words` words at `tp`, whose pointers move by `offset`. `IN_PLACE` when the
/// words are already at `*hpp`, so that only what changes is stored.
#[inline(always)]
fn copy_shallow_from<const IN_PLACE: bool>(
    mut tp: *const u64,
    words: usize,
    offset: u64,
    hpp: &mut *mut u64,
    off_heap: &mut crate::ErlOffHeap,
) -> *mut u64 {
    let mut remaining = words;
    let start = *hpp;
    let mut hp = start;
    let empty = crate::global_empty_tuple().0;
    while remaining != 0 {
        remaining -= 1;
        let value = load_at(tp);
        tp = tp.wrapping_add(1);
        let target = hp;
        hp = hp.wrapping_add(1);
        let tag = value & 3;
        if tag == 3 {
            if !IN_PLACE {
                store_at(target, value);
            }
        } else if tag != 0 {
            let relocated = if value == empty {
                empty
            } else {
                value.wrapping_add(offset)
            };
            store_at(target, relocated);
        } else {
            let source = tp.wrapping_sub(1);
            if !IN_PLACE {
                store_at(target, value);
            }
            let copy_tail = |tp: &mut *const u64, hp: &mut *mut u64, words| {
                if IN_PLACE {
                    *tp = tp.wrapping_add(words);
                    *hp = hp.wrapping_add(words);
                    return;
                }
                for _ in 0..words {
                    store_at(*hp, load_at(*tp));
                    *tp = tp.wrapping_add(1);
                    *hp = hp.wrapping_add(1);
                }
            };
            let off_heap_entry = match value & 63 {
                ARITY | crate::RECORD => continue,
                SUB_BITS => {
                    copy_tail(&mut tp, &mut hp, 3);
                    store_at(hp, load_at(tp).wrapping_add(offset));
                    tp = tp.wrapping_add(1);
                    hp = hp.wrapping_add(1);
                    remaining -= 4;
                    continue;
                }
                BIN_REF => {
                    // SAFETY: source is a BinRef of the live block, whose Binary it retains.
                    let (_, _, overhead, owner) =
                        unsafe { copy::clone_binary_owner(Term::from_ptr(source.cast_mut(), 2)) };
                    off_heap.overhead += overhead;
                    std::mem::forget(owner);
                    true
                }
                crate::EXTERNAL_PID | crate::EXTERNAL_PORT | crate::EXTERNAL_REF => {
                    let node = crate::Node::ref_raw(external_thing_node(Term::from_ptr(
                        source.cast_mut(),
                        2,
                    )));
                    std::mem::forget(node);
                    true
                }
                crate::REF => {
                    let data = load_at(tp);
                    if crate::is_magic_ref_thing_with_hdr(value, data) {
                        std::mem::forget(crate::MagicBin::thing_owner(data, true));
                        true
                    } else {
                        false
                    }
                }
                _ => false,
            };
            let arity = crate::Header::from_bits(value).header_arity();
            remaining -= arity;
            copy_tail(&mut tp, &mut hp, arity);
            if off_heap_entry {
                OffHeapHeader::from_ptr(target).set_next(off_heap.first);
                off_heap.first = target as usize;
            }
        }
    }
    *hpp = hp;
    start
}
