//! Gives the pages of free blocks that lie unused back to the operating system.
//!
//! While blocks are freed, the owner of a scheduler instance looks at the large free blocks of
//! its carriers, a second after the look before. A block that is still the same free block as
//! at the look before loses its whole pages; one that is used again and again keeps them, so
//! it does not fault.
//!
//! A look visits the carriers in which a block became free since the look before, and those with
//! a block that the look before saw for the first time: they are in a list of their own, so
//! the other carriers cost nothing. After a peak that can be thousands, so a look is made in steps
//! of bounded work with processes running in between, and the next look starts a second after the
//! last one ended (`free_pages_step`, erl_process/aux_work.rs).
// Beyond erts, which discards free pages only in carriers it abandons
// (docs/runtime/resident-memory.md).

use super::layout::{
    AOFF_BLK_ORDER_WORD, FOOTER, LOOK_BYTE, LOOK_NEXT_BYTE, LOOK_PREV_BYTE, MBC_FBLK_SZ_MASK,
};
use super::{AllctrState, FF_BF, FreePages, HashSet, WORD};
use crate::raw::{CarrierRef, page_size};
use crate::typed::allocator_abort;
use arinsal_erts_process::aux_work_tmo::erts_set_aux_work_timeout;

/// `ERTS_SSI_AUX_WORK_FREE_PAGES`: the periodic request for a look at the free blocks of a
/// scheduler's instances. Beyond erts, after the last flag of erl_process.h.
pub const ERTS_SSI_AUX_WORK_FREE_PAGES: u32 = 1 << 18;

/// Smallest free block that asks for a look.
const FREE_PAGES_MIN: usize = 8192;
/// Smallest free block that can hold a whole page: a look that another block asks for has to
/// come to its carrier too.
const WHOLE_PAGE_MIN: usize = 4096;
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
/// The word of a carrier that no look is to visit. One that is listed has the number of the look
/// after which it was: the look under way has another one, so it ends at the first carrier with
/// its own.
const NOT_LISTED: usize = 0;
/// The word of a carrier that is not listed and has more free blocks than the last look at it went
/// over: when an allocation takes a large one, others come among the first [`BLOCKS_MAX`].
const MORE_BLOCKS: usize = 4;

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
    /// A block of `crr`, a carrier of `mbc_list`, became free, or grew to `size` bytes by it.
    #[inline(always)]
    pub(super) fn schedule_free_pages(&mut self, crr: CarrierRef, size: usize) {
        if size >= WHOLE_PAGE_MIN && self.free_pages != FreePages::Never {
            if !crr.is_listed() {
                self.look_list_append(crr);
            }
            if size >= FREE_PAGES_MIN && self.free_pages == FreePages::Idle {
                self.free_pages = FreePages::Scheduled;
                erts_set_aux_work_timeout(
                    self.instance_index(),
                    ERTS_SSI_AUX_WORK_FREE_PAGES,
                    true,
                );
            }
        }
    }

    /// An allocation took the free block of `size` bytes, or a part of it, from `crr`, a carrier of
    /// `mbc_list`.
    #[inline(always)]
    pub(super) fn free_pages_taken(&mut self, crr: CarrierRef, size: usize) {
        if size >= WHOLE_PAGE_MIN
            && self.free_pages != FreePages::Never
            && crr.look() == MORE_BLOCKS
        {
            self.look_list_append(crr);
        }
    }

    /// Starts a look at the free blocks of the instance if one is due, on its owner.
    pub(crate) fn begin_free_pages_look(&mut self) {
        if self.free_pages == FreePages::Scheduled {
            self.free_pages = FreePages::Idle;
            // Every carrier in the list was listed since the look before began.
            self.look_odd = !self.look_odd;
        }
    }

    /// Goes on with the look until its end or until `left`, the work of the step, is used up.
    pub(crate) fn give_back_free_pages(&mut self, left: &mut isize) -> FreePagesLook {
        // The carriers listed since the look began are behind those that it is to visit.
        while self.look_list.first != 0 {
            let crr = self.crr(self.look_list.first);
            if crr.look() == SEEN[usize::from(self.look_odd)] {
                break;
            }
            if *left <= 0 {
                return FreePagesLook::Unfinished;
            }
            *left -= VISIT;
            let mut marked = false;
            let Some(more) = self.look_at_carrier(crr, left, &mut marked) else {
                return FreePagesLook::Unfinished;
            };
            self.look_list_remove(crr);
            if marked {
                self.look_list_append(crr);
                self.free_pages = FreePages::Scheduled;
            } else if more {
                crr.store(crr.start() + LOOK_BYTE, MORE_BLOCKS);
            }
        }
        if self.free_pages == FreePages::Scheduled {
            FreePagesLook::Again
        } else {
            FreePagesLook::Done
        }
    }

    /// `crr` came into `mbc_list`, new or from the pool: a look that is made visits it once,
    /// whatever its free blocks went through.
    #[inline(always)]
    pub(super) fn free_pages_link(&mut self, crr: CarrierRef) {
        if self.free_pages != FreePages::Never {
            self.look_list_append(crr);
        }
    }

    /// `crr` leaves `mbc_list`.
    #[inline(always)]
    pub(super) fn free_pages_unlink(&mut self, crr: CarrierRef) {
        if self.free_pages != FreePages::Never && crr.is_listed() {
            self.look_list_remove(crr);
        }
    }

    /// Lists `crr` for the look after the one under way, or after the last one. Out of line: once for
    /// a carrier and a look, while the callers run for every large block.
    #[cold]
    #[inline(never)]
    fn look_list_append(&mut self, crr: CarrierRef) {
        let last = self.look_list.last;
        crr.store(crr.start() + LOOK_BYTE, SEEN[usize::from(self.look_odd)]);
        crr.store(crr.start() + LOOK_NEXT_BYTE, 0);
        crr.store(crr.start() + LOOK_PREV_BYTE, last);
        self.set_look_next(last, crr.start());
        self.look_list.last = crr.start();
    }

    fn look_list_remove(&mut self, crr: CarrierRef) {
        let next = crr.load(crr.start() + LOOK_NEXT_BYTE);
        let prev = crr.load(crr.start() + LOOK_PREV_BYTE);
        crr.store(crr.start() + LOOK_BYTE, NOT_LISTED);
        self.set_look_next(prev, next);
        if next == 0 {
            self.look_list.last = prev;
        } else {
            Self::crr_unlinked(next).store(next + LOOK_PREV_BYTE, prev);
        }
    }

    /// The carrier listed after the one at `at`, or the first one if `at` is 0.
    fn set_look_next(&mut self, at: usize, next: usize) {
        if at == 0 {
            self.look_list.first = next;
        } else {
            Self::crr_unlinked(at).store(at + LOOK_NEXT_BYTE, next);
        }
    }

    /// The list holds carriers of `mbc_list`, each once, those for the next look last.
    pub(super) fn validate_look_list(&self) {
        let mut listed: HashSet<_> = self
            .carriers_of(self.mbc_list)
            .into_iter()
            .filter(|crr| self.free_pages != FreePages::Never && crr.size() != 0 && crr.is_listed())
            .map(CarrierRef::start)
            .collect();
        let (mut prev, mut at) = (0, self.look_list.first);
        let mut next_look = false;
        while at != 0 {
            let crr = Self::crr_unlinked(at);
            let for_next = crr.look() == SEEN[usize::from(self.look_odd)];
            if !listed.remove(&at)
                || crr.load(at + LOOK_PREV_BYTE) != prev
                || (next_look && !for_next)
            {
                allocator_abort("Invalid list of carriers to look at");
            }
            next_look = for_next;
            (prev, at) = (at, crr.load(at + LOOK_NEXT_BYTE));
        }
        if !listed.is_empty() || self.look_list.last != prev {
            allocator_abort("Invalid list of carriers to look at");
        }
    }

    /// Looks at the free blocks of `crr`; whether it has more than a look goes over, or `None` if
    /// `left` was used up before the last one was done. The next step then starts with this carrier
    /// again and passes the blocks that are done. Sets `marked` if a block is to be seen by the next
    /// look.
    fn look_at_carrier(
        &self,
        crr: CarrierRef,
        left: &mut isize,
        marked: &mut bool,
    ) -> Option<bool> {
        // Best fit order chains the blocks of one size to the one in the tree.
        let chained = crr.load(crr.start() + AOFF_BLK_ORDER_WORD * WORD) == FF_BF;
        let mut node = self.rightmost_free_block(crr.aoff_root().get());
        let mut blocks = BLOCKS_MAX;
        while node != 0 && blocks != 0 {
            let mut block = node;
            while block != 0 && blocks != 0 {
                if *left <= 0 {
                    return None;
                }
                *left -= VISIT;
                if !self.look_at_free_block(crr, block, left, marked) {
                    return None;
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
        Some(blocks == 0)
    }

    /// Gives the whole pages of `block` back if the look before saw it as it is now, else marks
    /// it for the next look. False if pages of it are left for the next step.
    fn look_at_free_block(
        &self,
        crr: CarrierRef,
        block: usize,
        left: &mut isize,
        marked: &mut bool,
    ) -> bool {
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
        *marked = true;
        true
    }
}

impl CarrierRef {
    /// The number of the look after which an aoff carrier was listed, one of [`SEEN`], or
    /// [`NOT_LISTED`] or [`MORE_BLOCKS`].
    #[inline(always)]
    fn look(self) -> usize {
        self.load(self.start() + LOOK_BYTE)
    }

    #[inline(always)]
    fn is_listed(self) -> bool {
        self.look() & (SEEN[0] | SEEN[1]) != 0
    }
}
