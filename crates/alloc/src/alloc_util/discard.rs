//! Discarding the pages of free blocks.
//! Port of erts/emulator/beam/erl_alloc_util.c (discard_free_blocks, mem_discard_*), OTP-29.1.1.

use super::AllctrState;
use super::layout::{FOOTER, FREE, MBC_FBLK_SZ_MASK};
use super::options::ERTS_MADVISE_DISCARD_ADVICE;
use crate::raw::{CarrierRef, page_size};
use std::sync::atomic::Ordering;

impl AllctrState {
    // Port of erl_alloc_util.c (carrier_mem_discard_free_blocks), OTP-29.1.1.
    pub(super) fn discard_free_blocks(&self, crr: CarrierRef) {
        if crr.blocks_size() > crr.discard_limit() {
            return;
        }
        let mut block = self.rightmost_free_block(crr.aoff_root().get());
        for _ in 0..100 {
            if block == 0 {
                break;
            }
            let header = crr.load(block);
            debug_assert_ne!(header & FREE, 0);
            self.mem_discard_start(block, header & MBC_FBLK_SZ_MASK)
                .finish();
            block = self.aoff_next_fblk_in_mbc(block);
        }
    }

    // Port of erl_ao_firstfit_alloc.c (aoff_first_fblk_in_mbc, aoff_next_fblk_in_mbc), OTP-29.1.1.
    pub(super) fn rightmost_free_block(&self, mut block: usize) -> usize {
        while block != 0 {
            let right = self.tn::<true>(block).right();
            if right == 0 {
                break;
            }
            block = right;
        }
        block
    }

    // Port of erl_ao_firstfit_alloc.c (aoff_next_fblk_in_mbc), OTP-29.1.1.
    pub(super) fn aoff_next_fblk_in_mbc(&self, mut block: usize) -> usize {
        let node = self.tn::<true>(block);
        if node.left() != 0 {
            return self.rightmost_free_block(node.left());
        }
        let mut parent = node.parent();
        while parent != 0 {
            let node = self.tn::<true>(parent);
            if node.right() == block {
                return parent;
            }
            debug_assert_eq!(node.left(), block);
            block = parent;
            parent = node.parent();
        }
        0
    }

    // Port of erl_alloc_util.c (mem_discard_start), OTP-29.1.1.
    pub(super) fn mem_discard_start(&self, block: usize, size: usize) -> MemDiscardRegion {
        let minimum = self.min_block_size;
        debug_assert!(size >= minimum);
        MemDiscardRegion {
            start: block + minimum,
            size: size.saturating_sub(minimum + FOOTER),
        }
    }

    // Port of erl_alloc_util.c (mem_discard_coalesce), OTP-29.1.1.
    pub(super) fn mem_discard_coalesce(
        &self,
        neighbor: usize,
        size: usize,
        region: &mut MemDiscardRegion,
    ) {
        let page = page_size();
        if region.start >= neighbor {
            let start_page = (region.start - page) & !(page - 1);
            if start_page >= neighbor + self.min_block_size {
                region.size += region.start - start_page - FOOTER;
                region.start = start_page;
            }
        } else {
            let end = region.start + region.size;
            let end_page = (end + page) & !(page - 1);
            if end_page < neighbor + size - FOOTER {
                region.size += end_page - end;
            }
        }
    }
}

// Port of erts/emulator/beam/erl_alloc_util.c (ErtsMemDiscardRegion), OTP-29.1.1.
pub(super) struct MemDiscardRegion {
    start: usize,
    size: usize,
}

impl MemDiscardRegion {
    // Port of erts/emulator/beam/erl_alloc_util.c (mem_discard_finish), OTP-29.1.1.
    pub(super) fn finish(&self) {
        let page = page_size();
        if self.size > page {
            let align_offset = page - (self.start & (page - 1));
            let size = (self.size - align_offset) & !(page - 1);
            if size != 0 {
                crate::raw::mmap::erts_mem_discard(
                    self.start + align_offset,
                    size,
                    ERTS_MADVISE_DISCARD_ADVICE.load(Ordering::Relaxed),
                );
            }
        }
    }
}
