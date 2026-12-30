//! The block free path.
//! Port of erts/emulator/beam/erl_alloc_util.c (mbc_free, sbc_free, alcu_free), OTP-29.1.1.

use super::discard::MemDiscardRegion;
use super::layout::{
    CRR_ALCTR_FLG_IN_POOL, FREE, LAST, MBC_ABLK_SZ_MASK, MBC_FBLK_SZ_MASK, PREV_FREE,
    SBC_BLK_SZ_MASK, SBC_HEADER, ablk_to_mbc, blk_to_sbc, is_sbc_blk_hdr,
};
use super::stats::{dec_cc, inc_cc};
use super::{AllctrState, Allocation, WORD, cpool};
use crate::raw::{CarrierRef, WordView};
use crate::typed::allocator_abort;
use std::sync::atomic::Ordering;

impl AllctrState {
    /// Frees a live allocation and merges adjacent free MBC blocks.
    ///
    /// Port of `erts_alcu_free` and `dealloc_block`, `erl_alloc_util.c`, OTP-29.1.1: the carrier
    /// comes from the block header (`IS_SBC_BLK`, `BLK_TO_SBC`, `ABLK_TO_MBC`).
    #[inline]
    pub fn free(&mut self, allocation: Allocation) {
        self.inc_free_calls();
        self.free_block(allocation, &mut None);
    }

    // Port of erl_alloc_util.c (do_erts_alcu_free, handle_delayed_dealloc,
    // handle_delayed_fix_dealloc, dealloc_block), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn inc_free_calls(&mut self) {
        inc_cc(&mut self.calls.free);
    }

    #[inline(always)]
    pub(crate) fn dec_free_calls(&mut self) {
        dec_cc(&mut self.calls.free);
    }

    /// [`AllocUtil::free`] for a block whose carrier the caller may have claimed with BUSY
    /// (`busy`, from [`get_used_allctr_cpool`]): a block of this instance's own pooled carrier
    /// is freed in place. `busy` is cleared when the free destroyed the carrier.
    ///
    /// Port of the physical release in `do_erts_alcu_free` / `mbc_free` with
    /// `busy_pcrr_pp`, erl_alloc_util.c, OTP-29.1.1. Logical free callers account
    /// for the call before choosing whether to recycle, release, or redirect it.
    #[inline]
    pub(crate) fn free_block(&mut self, allocation: Allocation, busy: &mut Option<CarrierRef>) {
        self.free_block_for_ix(allocation, self.alloc_no(), busy);
    }

    /// Physical release with explicit `allocation_type` so `STAT_MBC_BLK_FREE` decrements
    /// `crr->cpool.blocks[ERTS_ALC_T2A(type) - ERTS_ALC_A_MIN]` even when carriers migrate across
    /// allocator types in a shared carrier pool.
    #[inline]
    pub(crate) fn free_block_for_type(
        &mut self,
        allocation: Allocation,
        allocation_type: crate::typed::ErtsAlcType,
        busy: &mut Option<CarrierRef>,
    ) {
        // `ERTS_ALC_T2A(type)`; the typeless free API passes `ErtsAlcType::UNDEF`, a `sys_alloc`
        // type, and frees a block of the instance's own allocator.
        let free_alloc_no = match allocation_type.allocator() {
            crate::raw::ERTS_ALC_A_SYSTEM => self.alloc_no(),
            alloc_no => alloc_no,
        };
        self.free_block_for_ix(allocation, free_alloc_no, busy);
    }

    #[inline]
    fn free_block_for_ix(
        &mut self,
        allocation: Allocation,
        free_alloc_no: usize,
        busy: &mut Option<CarrierRef>,
    ) {
        let blk = allocation.id as usize;
        let header = WordView::new(blk as *mut u64, 1)
            .read_word(0)
            .expect("one block header word") as usize;
        if is_sbc_blk_hdr(header) {
            self.free_sbc(self.crr(blk_to_sbc(blk)), blk);
            return;
        }
        let size = header & MBC_ABLK_SZ_MASK;
        if header & FREE != 0 || size == 0 {
            allocator_abort("Invalid allocated MBC block header");
        }
        let crr = self.crr(ablk_to_mbc(blk, header));
        debug_assert!(blk >= crr.start() + self.mbc_header_size() && crr.holds(blk));
        let busy_carrier = busy.is_some();
        self.mbc_free(crr, blk, free_alloc_no, busy_carrier.then_some(busy));
    }

    /// Port of mbc_free, erl_alloc_util.c, OTP-29.1.1: the block `blk` with header word `header`
    /// merges with a free predecessor (found through its size footer) and a free successor, all
    /// on header words, and the result is linked into the free index, or its carrier is
    /// destroyed when it became the one empty block of a carrier other than the main carrier.
    #[inline(always)]
    pub(super) fn mbc_free(
        &mut self,
        crr: CarrierRef,
        blk: usize,
        free_alloc_no: usize,
        busy: Option<&mut Option<CarrierRef>>,
    ) {
        let size = crr.load(blk) & MBC_ABLK_SZ_MASK;
        let pooled = busy.as_ref().is_some_and(|busy| busy.is_some());
        self.cpool_free_op();
        self.stat_mbc_blk_free(crr, free_alloc_no, pooled, size);
        if !pooled && self.cache_block(crr, blk, size) {
            return;
        }
        self.free_to_carrier(crr, blk, size, busy);
    }

    /// The rest of [`Self::mbc_free`] for a block that is not cached.
    #[inline(never)]
    fn free_to_carrier(
        &mut self,
        crr: CarrierRef,
        blk: usize,
        size: usize,
        busy: Option<&mut Option<CarrierRef>>,
    ) {
        let pooled = busy.as_ref().is_some_and(|busy| busy.is_some());
        let discard = cfg!(debug_assertions) || pooled;
        let mut discard_region = discard.then(|| self.mem_discard_start(blk, size));
        let mut discard_region = discard_region
            .as_mut()
            .filter(|_| crr.blocks_size() <= crr.discard_limit());
        let (start, size, last) = self.merge_free_block(crr, blk, discard_region.as_deref_mut());
        if last != 0
            && start == crr.start() + self.mbc_header_size()
            && crr.start() != self.main_carrier
        {
            self.destroy_mbc(crr, busy);
            return;
        }
        self.link_free_in(crr, start, size);
        if !pooled {
            self.schedule_free_pages(crr, size);
        }
        if let Some(region) = discard_region {
            region.finish();
        }
        if busy.as_ref().is_some_and(|busy| busy.is_some()) {
            self.update_pooled_tree(crr, size);
        } else {
            self.check_abandon_carrier(crr);
        }
    }

    /// Merges the freed block `blk` with a free predecessor and a free successor, which leave the
    /// free index. Returns the address, the size and the `LAST` flag of the free block, which is
    /// not linked yet.
    // Port of the coalescing part of mbc_free, erl_alloc_util.c, OTP-29.1.1.
    #[inline(always)]
    pub(super) fn merge_free_block(
        &mut self,
        crr: CarrierRef,
        blk: usize,
        mut discard_region: Option<&mut MemDiscardRegion>,
    ) -> (usize, usize, usize) {
        let header = crr.load(blk);
        let mut start = blk;
        let mut size = header & MBC_ABLK_SZ_MASK;
        let mut last = header & LAST;
        if header & PREV_FREE != 0 {
            let footer = crr.load(blk - WORD);
            debug_assert!(footer != 0 && footer <= blk - crr.start() - self.mbc_header_size());
            let prev = blk - footer;
            (self.unlink_free_block)(self, prev);
            let prev_header = crr.load(prev);
            debug_assert_ne!(prev_header & FREE, 0);
            if let Some(region) = discard_region.as_deref_mut() {
                self.mem_discard_coalesce(prev, footer, region);
            }
            start = prev;
            size += footer;
            crr.store(start, (prev_header & !MBC_FBLK_SZ_MASK) | size);
        } else {
            // Port of SET_BLK_FREE, erl_alloc_util.c:280 (`MBC_ABLK_OFFSET_BITS` path), OTP-29.1.1.
            crr.store(start, (header & (MBC_ABLK_SZ_MASK | LAST)) | FREE);
            crr.store(start + WORD, crr.start());
        }
        if last == 0 {
            let next = start + size;
            let next_header = crr.load(next);
            if next_header & FREE != 0 {
                (self.unlink_free_block)(self, next);
                let next_header = crr.load(next);
                let next_size = next_header & MBC_FBLK_SZ_MASK;
                if let Some(region) = discard_region {
                    self.mem_discard_coalesce(next, next_size, region);
                }
                size += next_size;
                crr.store(start, (crr.load(start) & !MBC_FBLK_SZ_MASK) | size);
                last = next_header & LAST;
                if last != 0 {
                    crr.store(start, crr.load(start) | LAST);
                } else {
                    crr.store(start, crr.load(start) & !LAST);
                    crr.store(start + size - WORD, size);
                }
            } else {
                crr.set_prev_free(next);
                crr.store(start, crr.load(start) & !LAST);
                crr.store(start + size - WORD, size);
            }
        } else {
            crr.store(start, crr.load(start) | LAST);
        }
        (start, size, last)
    }

    /// Port of the multiblock branch of destroy_carrier, erl_alloc_util.c, OTP-29.1.1: a BUSY
    /// pooled carrier leaves the pool (its statistics left the instance when it was abandoned),
    /// any other leaves the instance; then the carrier is scheduled for release.
    pub(super) fn destroy_mbc(&mut self, crr: CarrierRef, busy: Option<&mut Option<CarrierRef>>) {
        if let Some(busy) = busy
            && busy.take().is_some()
        {
            let iallctr = crr.allctr().load(Ordering::Relaxed);
            crr.allctr().store(
                iallctr & !(CRR_ALCTR_FLG_IN_POOL | cpool::CRR_ALCTR_FLG_BUSY),
                Ordering::Relaxed,
            );
            self.cpool_delete_own(crr);
        } else {
            self.stat_mbc_free(crr);
        }
        self.schedule_dealloc_carrier(crr);
    }

    /// Frees the block of a single-block carrier, which destroys the carrier.
    #[cold]
    #[inline(never)]
    pub(super) fn free_sbc(&mut self, crr: CarrierRef, blk: usize) {
        if blk != crr.start() + SBC_HEADER {
            allocator_abort("Invalid allocated SBC block address");
        }
        let size = crr.load(blk) & SBC_BLK_SZ_MASK;
        if size == 0 {
            allocator_abort("Invalid allocated SBC block size");
        }
        self.block_removed(true, size);
        self.remove_carrier(crr);
    }
}
