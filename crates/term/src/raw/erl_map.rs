//! Port of erts/emulator/beam/erl_map.c (hxnode_t bulk construction arrays), OTP-29.1.1.

use crate::HxNode;
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType};
use std::ops::{Deref, DerefMut};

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
