//! The block allocation path.
//! Port of erts/emulator/beam/erl_alloc_util.c (mbc_alloc, sbc_alloc, alcu_alloc), OTP-29.1.1.

use super::layout::{FREE, LAST, MBC_FBLK_SZ_MASK, PREV_FREE, SBC_BLK_SZ_MASK, mbc_ablk_hdr};
use super::stats::inc_cc;
use super::{AllctrState, AllocError, Allocation, WORD, block_size};
use crate::raw::CarrierRef;
use crate::typed::allocator_abort;

impl AllctrState {
    /// Allocates a payload of `size` bytes.
    #[inline(always)]
    pub fn alloc(&mut self, size: usize) -> Result<Allocation, AllocError> {
        self.alloc_blk(size).map(|blk| Allocation {
            id: blk as u64,
            size,
        })
    }

    /// Allocates a payload of `size` bytes and returns the block address (`UMEM2BLK` of the
    /// payload), one word like the `void *` of erts.
    ///
    /// Port of `do_erts_alcu_alloc` / `mbc_alloc`, `erl_alloc_util.c:2377`, OTP-29.1.1.
    #[inline]
    pub(super) fn alloc_blk(&mut self, size: usize) -> Result<usize, AllocError> {
        if size > SBC_BLK_SZ_MASK {
            return Err(AllocError::Overflow);
        }
        self.inc_alloc_calls();
        self.alloc_block(size)
    }

    #[inline(always)]
    pub(crate) fn inc_alloc_calls(&mut self) {
        inc_cc(&mut self.calls.alloc);
    }

    /// Allocates a block from its carrier after the logical allocation has been counted.
    // Port of erts/emulator/beam/erl_alloc_util.c (do_erts_alcu_alloc), OTP-29.1.1.
    #[inline]
    pub(crate) fn alloc_block(&mut self, size: usize) -> Result<usize, AllocError> {
        let block_size = block_size(size, self.min_block_size, self.options.atags);
        if size >= self.sbct() {
            return self.alloc_sbc(block_size);
        }
        self.alloc_mbc_blk(block_size)
    }

    /// Allocates from the MBC free-block indexes even when the threshold would route a new
    /// allocation to an SBC. `mbc_realloc` calls `mbc_alloc` directly after its own threshold
    /// dispatch.
    #[inline(always)]
    pub(super) fn alloc_mbc_blk(&mut self, block_size: usize) -> Result<usize, AllocError> {
        if let Some(blk) = self.take_cached_block(block_size) {
            return Ok(blk);
        }
        self.alloc_from_carrier(block_size)
    }

    /// [`Self::alloc_mbc_blk`] without a cached block of the size.
    // Port of mbc_alloc_block and mbc_alloc, erl_alloc_util.c, OTP-29.1.1.
    #[inline(never)]
    fn alloc_from_carrier(&mut self, block_size: usize) -> Result<usize, AllocError> {
        let blk = (self.get_free_block)(self, block_size, 0, 0);
        let (blk, crr) = if blk == 0 {
            match self.new_mbc_block(block_size) {
                Ok(block) => block,
                // mbc_alloc_block can use a forced-size sys_alloc SBC under memory pressure.
                Err(_) => {
                    let blk = self.add_sbc_with_allocation(block_size, true, true, false)?;
                    self.block_added(true, block_size);
                    return Ok(blk);
                }
            }
        } else {
            (blk, self.fblk_to_mbc(blk))
        };
        let header = crr.load(blk);
        self.mbc_alloc_finalize(
            crr,
            blk,
            header & MBC_FBLK_SZ_MASK,
            header,
            block_size,
            true,
        );
        Ok(blk)
    }

    /// Port of mbc_alloc_finalize, erl_alloc_util.c, OTP-29.1.1: the free block `blk` of carrier
    /// `crr` is already off the free index and its header word is rewritten in place with masks.
    /// The block is split when the remainder can hold a free block, else it is used whole and
    /// the PREV_FREE flag of its successor is cleared. When the block spans a previous free
    /// block and the original allocation, `valid_blk_info` is false until its header is rebuilt.
    #[inline(always)]
    pub(super) fn mbc_alloc_finalize(
        &mut self,
        crr: CarrierRef,
        blk: usize,
        actual: usize,
        header: usize,
        block_size: usize,
        valid_blk_info: bool,
    ) {
        debug_assert!(header & FREE != 0 && actual >= block_size);
        let last = header & LAST;
        let prev_free = header & PREV_FREE;
        let remainder = actual - block_size;
        let used = if remainder >= self.min_block_size {
            let tail = blk + block_size;
            crr.store(blk, mbc_ablk_hdr(blk, crr.start(), block_size, prev_free));
            crr.store(tail, remainder | FREE | last);
            crr.store(tail + WORD, crr.start());
            if last == 0 {
                crr.store(tail + remainder - WORD, remainder);
                if !valid_blk_info {
                    crr.set_prev_free(tail + remainder);
                }
            }
            debug_assert!(last != 0 || crr.load(tail + remainder) & PREV_FREE != 0);
            self.link_free_in(crr, tail, remainder);
            block_size
        } else {
            crr.store(
                blk,
                mbc_ablk_hdr(blk, crr.start(), actual, prev_free | last),
            );
            if last == 0 {
                crr.clear_prev_free(blk + actual);
            }
            actual
        };
        self.free_pages_taken(crr, actual);
        self.cpool_alloc_op();
        self.stat_mbc_blk_alloc(crr, used);
    }

    /// A single-block carrier for one allocation of `block_size`.
    #[cold]
    #[inline(never)]
    pub(super) fn alloc_sbc(&mut self, block_size: usize) -> Result<usize, AllocError> {
        let start = self.add_sbc(block_size)?;
        self.block_added(true, block_size);
        Ok(start)
    }

    /// A carrier for a request no free block could serve: one fetched from the carrier pool,
    /// else a new multiblock carrier.
    ///
    /// Port of the `CFLG_MBC` branch of `create_carrier` (erl_alloc_util.c), OTP-29.1.1: with the
    /// carrier pool enabled, `cpool_fetch` runs first; a fetched carrier is linked in
    /// (`link_carrier`, `add_mbc`) and `get_free_block` searches again, which must succeed.
    #[cold]
    #[inline(never)]
    fn new_mbc_block(&mut self, block_size: usize) -> Result<(usize, CarrierRef), AllocError> {
        if self.flush_block_cache() {
            let blk = (self.get_free_block)(self, block_size, 0, 0);
            if blk != 0 {
                return Ok((blk, self.fblk_to_mbc(blk)));
            }
        }
        self.cpool_alloc_block();
        if self.abandon
            && arinsal_thr_progress::is_managed_thread()
            && let Some(crr) = self.cpool_fetch(block_size)
        {
            self.stat_mbc_cpool_fetch(crr);
            inc_cc(&mut self.cpool_stat.fetch);
            self.link_carrier(false, crr);
            self.aoff_add_mbc(crr);
            let blk = (self.get_free_block)(self, block_size, 0, 0);
            if blk == 0 {
                allocator_abort("Fetched MBC has no suitable free block");
            }
            return Ok((blk, self.fblk_to_mbc(blk)));
        }
        let crr = self.add_mbc(block_size, false)?;
        Ok((crr.first_blk(self.mbc_header_size()), crr))
    }
}
