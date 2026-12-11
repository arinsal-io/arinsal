//! Port of erts/emulator/beam/erl_map.c (hxnode_t bulk construction arrays), OTP-29.1.1.

use crate::stack::WStack;
use crate::{HeapAlloc, HxNode, Term, hashmap_from_unsorted_array_with_random, hashmap_key_hash};
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType};
use std::ops::{Deref, DerefMut};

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
                let end = crate::hamt::boxed_object_words(header, base);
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
