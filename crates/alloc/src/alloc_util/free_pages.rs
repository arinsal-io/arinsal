//! Gives the pages of free blocks that lie unused back to the operating system.
//!
//! While blocks are freed, the owner of a scheduler instance looks at the large free blocks of
//! its carriers, a second after the look before. A block that is still the same free block as
//! at the look before loses its whole pages; one that is used again and again keeps them, so
//! it does not fault.
//!
//! A look goes over every carrier of the scheduler, thousands on a node with many processes, so
//! it is made in steps of bounded work with processes running in between, and the next look
//! starts a second after the last one ended (`free_pages_step`, erl_process/aux_work.rs).
// Beyond erts, which discards free pages only in carriers it abandons
// (docs/runtime/resident-memory.md).

use super::layout::{AOFF_BLK_ORDER_WORD, FOOTER, MBC_FBLK_SZ_MASK};
use super::{AllctrState, FF_BF, FreePages, WORD};
use crate::raw::{CarrierRef, page_size};
use arinsal_erts_process::aux_work_tmo::erts_set_aux_work_timeout;

/// `ERTS_SSI_AUX_WORK_FREE_PAGES`: the periodic request for a look at the free blocks of a
/// scheduler's instances. Beyond erts, after the last flag of erl_process.h.
pub const ERTS_SSI_AUX_WORK_FREE_PAGES: u32 = 1 << 18;

/// Smallest free block that asks for a look.
const FREE_PAGES_MIN: usize = 8192;
/// Free blocks looked at in one carrier, the largest first; the bound of
/// `carrier_mem_discard_free_blocks` for the same walk.
const BLOCKS_MAX: usize = 100;

/// The work of one step in units of a page given back, about 0.1 us. A step ends when it is used
/// up; only the system call under way is finished, so a step is at most twice this work.
pub const FREE_PAGES_STEP: isize = 1000;
/// Work of reading a carrier or a free block, likely a cache miss each.
const VISIT: isize = 2;
/// Work of a system call beside its pages.
const DISCARD: isize = 10;
/// Pages given back by one system call. A larger block takes several steps.
const PAGES_MAX: usize = FREE_PAGES_STEP as usize;

/// States of a free block, kept with its size in the word after the part the allocator manages:
/// seen by a look with an even or odd number, or without pages. The word after it holds the
/// first page that is not given back yet.
/// The words of a block never looked at hold what its last user left. Taken for a mark, that
/// only gives pages of a free block back early, or leaves them until the block changes.
const SEEN: [usize; 2] = [1, 2];
const GIVEN_BACK: usize = 4;

/// Where the look of an instance stands after a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FreePagesLook {
    /// The work of the step is used up.
    Unfinished,
    /// At its end; another one is to follow.
    Again,
    /// At its end, with nothing left to look at.
    Done,
}

impl AllctrState {
    /// A block of `size` bytes became free.
    #[inline(always)]
    pub(super) fn schedule_free_pages(&mut self, size: usize) {
        if size >= FREE_PAGES_MIN && self.free_pages == FreePages::Idle {
            self.free_pages = FreePages::Scheduled;
            erts_set_aux_work_timeout(self.instance_index(), ERTS_SSI_AUX_WORK_FREE_PAGES, true);
        }
    }

    /// Starts a look at the free blocks of the instance if one is due, on its owner.
    pub(crate) fn begin_free_pages_look(&mut self) {
        if self.free_pages == FreePages::Scheduled {
            debug_assert_eq!(self.look_at, 0);
            self.free_pages = FreePages::Idle;
            self.look_odd = !self.look_odd;
            self.look_at = first_real_carrier(self.mbc_list.first);
        }
    }

    /// Goes on with the look until its end or until `left`, the work of the step, is used up.
    pub(crate) fn give_back_free_pages(&mut self, left: &mut isize) -> FreePagesLook {
        while self.look_at != 0 {
            if *left <= 0 {
                return FreePagesLook::Unfinished;
            }
            let crr = self.crr(self.look_at);
            *left -= VISIT;
            if !self.look_at_carrier(crr, left) {
                return FreePagesLook::Unfinished;
            }
            self.look_at = first_real_carrier(crr.next());
        }
        if self.free_pages == FreePages::Scheduled {
            FreePagesLook::Again
        } else {
            FreePagesLook::Done
        }
    }

    /// `crr` leaves `mbc_list`: a look that stands at it goes on after it.
    #[inline(always)]
    pub(super) fn free_pages_unlink(&mut self, crr: CarrierRef) {
        if self.look_at == crr.start() {
            self.look_at = first_real_carrier(crr.next());
        }
    }

    /// Looks at the free blocks of `crr`; false if `left` was used up before the last one was
    /// done. The next step then starts with this carrier again and passes the blocks that are
    /// done.
    fn look_at_carrier(&mut self, crr: CarrierRef, left: &mut isize) -> bool {
        // Best fit order chains the blocks of one size to the one in the tree.
        let chained = crr.load(crr.start() + AOFF_BLK_ORDER_WORD * WORD) == FF_BF;
        let mut node = self.rightmost_free_block(crr.aoff_root().get());
        let mut blocks = BLOCKS_MAX;
        while node != 0 && blocks != 0 {
            let mut block = node;
            while block != 0 && blocks != 0 {
                if *left <= 0 {
                    return false;
                }
                *left -= VISIT;
                if !self.look_at_free_block(crr, block, left) {
                    return false;
                }
                block = if chained {
                    self.tn::<true>(block).next()
                } else {
                    0
                };
                blocks -= 1;
            }
            node = self.aoff_next_fblk_in_mbc(node);
        }
        true
    }

    /// Gives the whole pages of `block` back if the look before saw it as it is now, else marks
    /// it for the next look. False if pages of it are left for the next step.
    fn look_at_free_block(&mut self, crr: CarrierRef, block: usize, left: &mut isize) -> bool {
        let page = page_size();
        let size = crr.load(block) & MBC_FBLK_SZ_MASK;
        let mark = block + self.min_block_size;
        let first = (mark + 2 * WORD).next_multiple_of(page);
        let last = (block + size - FOOTER) & !(page - 1);
        if first >= last {
            return true;
        }
        let state = crr.load(mark);
        if state == size | GIVEN_BACK {
            return true;
        }
        if state == size | SEEN[usize::from(!self.look_odd)] {
            // Whatever the word holds, pages of this block only.
            let from = crr.load(mark + WORD);
            let from = if (first..last).contains(&from) && from.is_multiple_of(page) {
                from
            } else {
                first
            };
            let pages = ((last - from) / page).min(PAGES_MAX);
            let upto = from + pages * page;
            crate::raw::mmap::discard_pages(from, upto - from);
            *left -= DISCARD + pages as isize;
            if upto < last {
                crr.store(mark + WORD, upto);
                return false;
            }
            crr.store(mark, size | GIVEN_BACK);
            return true;
        }
        // Marked now, or by an earlier step of this look.
        crr.store(mark, size | SEEN[usize::from(self.look_odd)]);
        crr.store(mark + WORD, first);
        self.free_pages = FreePages::Scheduled;
        true
    }
}

/// The carrier at `at` or the first one after it that is not the place of a yielded block scan,
/// which leaves the list without notice.
fn first_real_carrier(mut at: usize) -> usize {
    while at != 0 {
        let crr = AllctrState::crr_unlinked(at);
        if crr.size() != 0 {
            break;
        }
        at = crr.next();
    }
    at
}
