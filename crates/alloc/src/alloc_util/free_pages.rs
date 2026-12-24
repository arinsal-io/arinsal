//! Gives the pages of free blocks that lie unused back to the operating system.
//!
//! Once a second, while blocks are freed, the owner of a scheduler instance looks at the large
//! free blocks of its carriers. A block that is still the same free block as at the look before
//! loses its whole pages; one that is used again and again keeps them, so it does not fault.
// Beyond erts, which discards free pages only in carriers it abandons
// (docs/runtime/resident-memory.md).

use super::layout::{AOFF_BLK_ORDER_WORD, FOOTER, MBC_FBLK_SZ_MASK};
use super::{AllctrState, FF_BF, FreePages, WORD};
use crate::raw::{CarrierRef, page_size};
use arinsal_erts_process::aux_work_tmo::erts_set_aux_work_timeout;

/// `ERTS_SSI_AUX_WORK_FREE_PAGES`: the periodic look at the free blocks of a scheduler's
/// instances. Beyond erts, after the last flag of erl_process.h.
pub const ERTS_SSI_AUX_WORK_FREE_PAGES: u32 = 1 << 18;

/// Smallest free block that asks for a look.
const FREE_PAGES_MIN: usize = 8192;
/// Free blocks looked at in one carrier, the largest first; the bound of
/// `carrier_mem_discard_free_blocks` for the same walk.
const BLOCKS_MAX: usize = 100;

/// States of a free block, kept with its size in the word after the part the allocator manages.
/// The word of a block never looked at holds what its last user left. Taken for a mark, that
/// only gives pages of a free block back early, or leaves them until the block changes.
const SEEN: usize = 1;
const GIVEN_BACK: usize = 2;

impl AllctrState {
    /// A block of `size` bytes became free.
    #[inline(always)]
    pub(super) fn schedule_free_pages(&mut self, size: usize) {
        if size >= FREE_PAGES_MIN && self.free_pages == FreePages::Idle {
            self.free_pages = FreePages::Scheduled;
            erts_set_aux_work_timeout(self.instance_index(), ERTS_SSI_AUX_WORK_FREE_PAGES, true);
        }
    }

    /// One look at the free blocks of the instance, on its owner. Returns whether another one is
    /// to follow.
    pub(crate) fn give_back_free_pages(&mut self) -> bool {
        if self.free_pages != FreePages::Scheduled {
            return false;
        }
        let page = page_size();
        let mut more = false;
        let mut next = self.mbc_list.first;
        while next != 0 {
            let crr = self.crr(next);
            // Best fit order chains the blocks of one size to the one in the tree.
            let chained = crr.load(crr.start() + AOFF_BLK_ORDER_WORD * WORD) == FF_BF;
            let mut node = self.rightmost_free_block(crr.aoff_root().get());
            let mut left = BLOCKS_MAX;
            while node != 0 && left != 0 {
                let mut block = node;
                while block != 0 && left != 0 {
                    more |= self.look_at_free_block(crr, block, page);
                    block = if chained {
                        self.tn::<true>(block).next()
                    } else {
                        0
                    };
                    left -= 1;
                }
                node = self.aoff_next_fblk_in_mbc(node);
            }
            next = crr.next();
        }
        if !more {
            self.free_pages = FreePages::Idle;
        }
        more
    }

    /// Gives the whole pages of `block` back if the look before saw it as it is now; returns
    /// whether the next look may do so.
    fn look_at_free_block(&self, crr: CarrierRef, block: usize, page: usize) -> bool {
        let size = crr.load(block) & MBC_FBLK_SZ_MASK;
        let mark = block + self.min_block_size;
        let first = (mark + WORD).next_multiple_of(page);
        let last = (block + size - FOOTER) & !(page - 1);
        if first >= last {
            return false;
        }
        let state = crr.load(mark);
        if state == size | GIVEN_BACK {
            return false;
        }
        if state == size | SEEN {
            crate::raw::mmap::discard_pages(first, last - first);
            crr.store(mark, size | GIVEN_BACK);
            return false;
        }
        crr.store(mark, size | SEEN);
        true
    }
}
