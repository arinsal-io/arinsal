//! Port of erts/emulator/beam/erl_map.c (hxnode_t bulk construction arrays), OTP-29.1.1.

use crate::stack::WStack;
use crate::{
    Header, HeapAlloc, HxNode, MAP, MAP_HEADER_TAG_FLATMAP_HEAD, Term,
    hashmap_from_unsorted_array_with_random, hashmap_key_hash,
};
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType};
use std::mem::MaybeUninit;
use std::ops::{Deref, DerefMut};

/// Total words of a live boxed object, including its header.
///
/// # Safety
/// `ptr` must address the complete initialized object described by `header`.
// Port of erts/emulator/beam/erl_gc.h (move_boxed), OTP-29.1.1.
#[inline(always)]
pub unsafe fn boxed_object_words(header: Header, ptr: *const u64) -> usize {
    let mut payload = header.header_arity();
    match header.thing_subtag() {
        MAP => {
            if header.map_kind() == MAP_HEADER_TAG_FLATMAP_HEAD {
                // SAFETY: a live flatmap has its size in word 1.
                payload += unsafe { *ptr.add(1) } as usize + 1;
            } else {
                payload += header.hamt_bitmap().count_ones() as usize;
            }
        }
        crate::FUN => payload += header.fun_num_free(),
        _ => {}
    }
    1 + payload
}

/// Range of tagged term words in a boxed object.
///
/// # Safety
/// `ptr` must address the complete initialized object described by `header`.
// Port of the field layout used in erts/emulator/beam/erl_gc.c (do_minor), OTP-29.1.1.
pub(crate) unsafe fn boxed_term_range(header: Header, ptr: *const u64) -> std::ops::Range<usize> {
    // SAFETY: The caller provides a live, initialized boxed object.
    let words = unsafe { boxed_object_words(header, ptr) };
    match header.thing_subtag() {
        crate::ARITY | crate::RECORD => 1..words,
        MAP => crate::hamt::child_range(header, words),
        crate::FUN => 2..words,
        crate::SUB_BITS => 4..5,
        crate::POS_BIG
        | crate::NEG_BIG
        | crate::REF
        | crate::FLOAT
        | crate::HEAP_BITS
        | crate::BIN_REF
        | crate::EXTERNAL_PID
        | crate::EXTERNAL_PORT
        | crate::EXTERNAL_REF => 0..0,
        other => panic!("invalid boxed subtag {other:#x}"),
    }
}

/// Reserve map heap words before they are initialized.
// Port of erts/emulator/beam/erl_map.c (erts_hashmap_from_ks_and_vs_extra), OTP-29.1.1.
pub(crate) fn produce_heap<H: HeapAlloc + ?Sized>(
    heap: &mut H,
    words: usize,
    extra: usize,
) -> (&mut [MaybeUninit<u64>], *mut u64) {
    let ptr = heap.alloc_halloc_with_extra(words, extra);
    // SAFETY: HAlloc reserves exclusive, word-aligned storage. The heap stays borrowed while
    // the slice is used and its slots may be uninitialized.
    let slots = unsafe { std::slice::from_raw_parts_mut(ptr.cast::<MaybeUninit<u64>>(), words) };
    (slots, ptr)
}

// Port of erts/emulator/beam/erl_map.c:2337-2344 (hashmap_iterator_init), OTP-29.1.1.
#[inline]
pub(crate) fn hashmap_iterator_init(stack: &mut WStack<u64, 16>, node: Term) {
    stack.push_words([Term::NON_VALUE.bits(), 0, node.bits()]);
}

// Port of erts/emulator/beam/erl_map.c:2346-2376 (hashmap_iterator_next), OTP-29.1.1.
pub(crate) fn hashmap_iterator_next(stack: &mut WStack<u64, 16>) -> Term {
    loop {
        let mut node = Term(stack.pop().expect("hashmap iterator node"));
        if node.is_non_value() {
            return node;
        }
        let mut index = stack.pop().expect("hashmap iterator index") as usize;
        loop {
            // SAFETY: the stack and child descent hold live HAMT nodes. Each header
            // determines its child range, and index is tested before a child is loaded.
            unsafe {
                let base = node.raw_ptr();
                let header = crate::Header::from_bits(base.read());
                let start = if header.thing_subtag() == crate::MAP {
                    crate::hamt::child_range(header, 0).start
                } else {
                    1
                };
                let end = boxed_object_words(header, base);
                if index + start == end {
                    break;
                }
                let child = Term(base.add(index + start).read());
                index += 1;
                stack.push_words([index as u64, node.bits()]);
                if child.bits() & 3 == 1 {
                    return child;
                }
                node = child;
                index = 0;
            }
        }
    }
}

/// Build a hashmap from leaf conses already committed to the caller's heap.
///
/// # Safety
/// The nonempty leaf array must stay live and stable for the lifetime of the resulting map.
// Port of erts/emulator/beam/erl_map.c:644-668 (erts_hashmap_from_array), OTP-29.1.1.
pub unsafe fn hashmap_from_array<H: HeapAlloc + ?Sized>(
    leaves: &[[Term; 2]],
    heap: &mut H,
    random: &mut impl FnMut() -> u32,
) -> Term {
    let mut hxns = HxNodeArray::new(leaves.len(), ErtsAlcType::TMP);
    for (i, leaf) in leaves.iter().enumerate() {
        hxns.push(HxNode {
            hx: hashmap_key_hash(leaf[0]),
            val: Term::from_ptr(leaf.as_ptr().cast::<u64>().cast_mut(), 1),
            skip: 1,
            i,
        });
    }
    hashmap_from_unsorted_array_with_random(&mut hxns, false, heap, random)
        .expect("duplicates accepted")
}

/// Owns the `hxnode_t` array until map construction or its continuation finishes.
pub struct HxNodeArray {
    block: AllocBlock,
    len: usize,
}

impl HxNodeArray {
    const WORDS_PER_NODE: usize = {
        assert!(align_of::<HxNode>() == align_of::<u64>());
        assert!(size_of::<HxNode>() == 4 * size_of::<u64>());
        4
    };

    /// `erts_alloc(type, n * sizeof(hxnode_t))`. Yielding callers pass `MAP_TRAP`,
    /// while synchronous callers can use the allocating scheduler's `TMP` allocator.
    // Port of erts/emulator/beam/erl_map.c:511,739 (hxnode_t allocation), OTP-29.1.1.
    pub fn new(size: usize, allocation_type: ErtsAlcType) -> Self {
        let words = size
            .checked_mul(Self::WORDS_PER_NODE)
            .expect("hxnode array size fits");
        let block = AllocBlock::new(allocation_type, words).expect("erts_alloc hxnode array");
        Self { block, len: 0 }
    }

    /// Initialize the next record in the leaf loop.
    #[inline(always)]
    pub fn push(&mut self, node: HxNode) {
        assert!(self.len < self.block.len() / Self::WORDS_PER_NODE);
        // SAFETY: the next record fits in the exclusively owned, word-aligned block.
        unsafe {
            self.block
                .as_mut_ptr()
                .cast::<HxNode>()
                .add(self.len)
                .write(node)
        };
        self.len += 1;
    }

    /// Restrict the active range to the compacted prefix, keeping the original allocation.
    pub(crate) fn truncate(&mut self, size: usize) {
        debug_assert!(size <= self.len);
        self.len = size;
    }
}

impl Deref for HxNodeArray {
    type Target = [HxNode];

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        // SAFETY: `len` covers only initialized records in the live block.
        unsafe { std::slice::from_raw_parts(self.block.as_ptr().cast::<HxNode>(), self.len) }
    }
}

impl DerefMut for HxNodeArray {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: `len` covers initialized records and the borrow is exclusive.
        unsafe {
            std::slice::from_raw_parts_mut(self.block.as_mut_ptr().cast::<HxNode>(), self.len)
        }
    }
}
