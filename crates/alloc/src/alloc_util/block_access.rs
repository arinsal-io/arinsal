//! Views of the block and carrier at an address, and checked payload access.
//! Port of erts/emulator/beam/erl_alloc_util.c (block and carrier accessors), OTP-29.1.1.

use super::layout::{
    Block, CRR_NEXT_BYTE, FREE, LAST, MBC_ABLK_SZ_MASK, MBC_FBLK_SZ_MASK, PREV_FREE,
    SBC_BLK_SZ_MASK, ablk_to_mbc, blk_to_sbc, is_sbc_blk_hdr,
};
use super::{AllctrState, AllocError, Allocation, BLOCK_HEADER, WORD};
use crate::raw::{CarrierRef, WordView};
use crate::typed::allocator_abort;

impl AllctrState {
    // Port of BLK_SZ(blk) - ABLK_HDR_SZ in erts_alcu_realloc_mv, erl_alloc_util.c, OTP-29.1.1.
    pub(crate) fn allocation_payload_size(&self, allocation: Allocation) -> usize {
        let (_, block) = self.live_block(allocation.id as usize);
        block.size - BLOCK_HEADER
    }

    /// Returns the stable payload address while `allocation` remains allocated.
    pub fn allocation_ptr(&self, allocation: Allocation) -> *mut u64 {
        self.live_block(allocation.id as usize);
        self.payload_address(allocation)
    }

    /// Returns an exclusive byte view of the requested payload while this allocator is borrowed.
    pub fn allocation_bytes_mut(&mut self, allocation: Allocation) -> &mut [u8] {
        let (crr, block) = self.live_block(allocation.id as usize);
        if allocation.size > block.size - BLOCK_HEADER {
            allocator_abort("Invalid allocation payload size");
        }
        crr.bytes_mut(block.offset + BLOCK_HEADER, allocation.size)
    }

    /// Payload address of an allocation this instance returned and has not freed.
    ///
    /// Port of `BLK2UMEM`, erl_alloc_util.h, OTP-29.1.1: the payload follows the block header.
    #[inline(always)]
    pub(super) fn payload_address(&self, allocation: Allocation) -> *mut u64 {
        (allocation.id as usize + BLOCK_HEADER) as *mut u64
    }

    /// Every real carrier of the instance, multiblock carriers first (skips zero-sized dummy
    /// blockscan cursors).
    pub(super) fn all_carriers(&self) -> Vec<CarrierRef> {
        let mut carriers: Vec<CarrierRef> = self
            .carriers_of(self.mbc_list)
            .into_iter()
            .filter(|c| c.size() > 0)
            .collect();
        carriers.extend(
            self.carriers_of(self.sbc_list)
                .into_iter()
                .filter(|c| c.size() > 0),
        );
        carriers
    }

    /// Whether `start` is a carrier of this instance, by a walk of both carrier lists; only
    /// for debug checks and the validator.
    fn is_own_carrier(&self, start: usize) -> bool {
        self.is_own_busy_carrier(start)
            || [self.mbc_list, self.sbc_list].iter().any(|list| {
                let mut next = list.first;
                while next != 0 {
                    if next == start {
                        return true;
                    }
                    next = WordView::new((next + CRR_NEXT_BYTE) as *mut u64, 1)
                        .read_word(0)
                        .expect("carrier next word") as usize;
                }
                false
            })
    }

    /// The carrier of this instance holding the word at `key`, by a walk of both carrier
    /// lists; only for the validator.
    pub(super) fn carrier_of(&self, key: usize) -> Option<CarrierRef> {
        self.all_carriers()
            .into_iter()
            .find(|crr| key >= crr.start() && key < crr.start() + crr.size())
    }

    /// The carrier at address `start`, which the caller derived from a block header
    /// (`ABLK_TO_MBC`, `BLK_TO_SBC`), a free block's carrier word (`FBLK_TO_MBC`), a carrier tree
    /// node or a carrier list link.
    #[inline(always)]
    pub(super) fn crr(&self, start: usize) -> CarrierRef {
        debug_assert!(self.is_own_carrier(start), "carrier {start:#x}");
        Self::crr_unlinked(start)
    }

    /// `crr` without the debug check of list membership, for a carrier being linked, unlinked
    /// or moved, whose header word 0 is already written.
    #[inline(always)]
    #[allow(unsafe_code)]
    pub(super) fn crr_unlinked(start: usize) -> CarrierRef {
        // SAFETY: every caller passes the address of a live carrier of this allocator: block
        // headers, carrier words, carrier tree nodes and carrier list links are written by the
        // allocator for its own carriers, and a carrier is unlinked from the free index, the
        // carrier tree and its carrier list before it is released. Addresses later loaded
        // through the result are derived the same way.
        unsafe { CarrierRef::at(start) }
    }

    /// `FBLK_TO_MBC`, erl_alloc_util.c, OTP-29.1.1: a free multiblock carrier block holds its
    /// carrier's address in the word after its header (`Block_t.u.carrier`).
    #[inline(always)]
    pub(super) fn fblk_to_mbc(&self, blk: usize) -> CarrierRef {
        let carrier = WordView::new(blk as *mut u64, 2)
            .read_word(1)
            .expect("free block carrier word");
        self.crr(carrier as usize)
    }

    /// Reads word `word` of the block or carrier node at address `key`, checked against the
    /// carrier holding it, for the validator.
    pub(super) fn word_at(&self, key: usize, word: usize) -> usize {
        let crr = self
            .carrier_of(key)
            .unwrap_or_else(|| allocator_abort("Free index node outside carrier"));
        let addr = key + word * WORD;
        if !crr.holds(addr) {
            allocator_abort("Free index word outside carrier");
        }
        crr.load(addr)
    }

    /// Decodes the block header at `key` of carrier `crr`; SBC blocks carry all three flags like
    /// erts' SBC_BLK_HDR.
    pub(super) fn blk_in(&self, crr: CarrierRef, key: usize) -> Block {
        if !crr.holds(key) {
            allocator_abort("Block header outside carrier");
        }
        let header = crr.load(key);
        if crr.is_sbc() {
            return Block {
                offset: key,
                size: header & SBC_BLK_SZ_MASK,
                allocated: true,
                prev_free: true,
                last: true,
            };
        }
        let allocated = header & FREE == 0;
        let size = if allocated {
            header & MBC_ABLK_SZ_MASK
        } else {
            header & MBC_FBLK_SZ_MASK
        };
        Block {
            offset: key,
            size,
            allocated,
            prev_free: header & PREV_FREE != 0,
            last: header & LAST != 0,
        }
    }

    /// The carrier and block of a live allocation, from its block header (`UMEM2BLK`,
    /// `IS_SBC_BLK`, `BLK_TO_SBC`, `ABLK_TO_MBC`), as erts trusts the pointer it is given.
    #[inline(always)]
    pub(super) fn live_block(&self, key: usize) -> (CarrierRef, Block) {
        let header = WordView::new(key as *mut u64, 1)
            .read_word(0)
            .unwrap_or_else(|| allocator_abort("Missing allocated block header"))
            as usize;
        let crr = if is_sbc_blk_hdr(header) {
            self.crr(blk_to_sbc(key))
        } else {
            if header & FREE != 0 {
                allocator_abort("Invalid allocated MBC block header");
            }
            self.crr(ablk_to_mbc(key, header))
        };
        let block = self.blk_in(crr, key);
        if !block.allocated || block.size == 0 {
            allocator_abort("Invalid allocated block size");
        }
        (crr, block)
    }

    /// Copies `len` payload bytes from the block `from` of carrier `from_crr` to the block `to`
    /// of carrier `to_crr`. These are distinct allocations (`sys_memcpy`).
    pub(super) fn copy_payload(
        &mut self,
        from_crr: CarrierRef,
        from: usize,
        to_crr: CarrierRef,
        to: usize,
        len: usize,
    ) {
        from_crr.copy_bytes(to_crr, from + BLOCK_HEADER, to + BLOCK_HEADER, len);
    }

    /// Writes bytes into an allocation with checked bounds.
    pub fn write(
        &mut self,
        allocation: Allocation,
        offset: usize,
        bytes: &[u8],
    ) -> Result<(), AllocError> {
        let (crr, block) = self.live_block(allocation.id as usize);
        offset
            .checked_add(bytes.len())
            .filter(|end| *end <= allocation.size && *end <= block.size - BLOCK_HEADER)
            .ok_or(AllocError::OutOfBounds)?;
        crr.bytes_mut(block.offset + BLOCK_HEADER + offset, bytes.len())
            .copy_from_slice(bytes);
        Ok(())
    }

    /// Reads bytes from an allocation with checked bounds.
    pub fn read(
        &self,
        allocation: Allocation,
        offset: usize,
        out: &mut [u8],
    ) -> Result<(), AllocError> {
        let (crr, block) = self.live_block(allocation.id as usize);
        offset
            .checked_add(out.len())
            .filter(|end| *end <= allocation.size && *end <= block.size - BLOCK_HEADER)
            .ok_or(AllocError::OutOfBounds)?;
        out.copy_from_slice(crr.bytes(block.offset + BLOCK_HEADER + offset, out.len()));
        Ok(())
    }

    /// The free block before the block at `offset` of carrier `crr`, found through its size
    /// footer (`PREV_BLK_SZ`).
    #[inline(always)]
    pub(super) fn previous_block(&self, crr: CarrierRef, offset: usize) -> usize {
        let size = crr.load(offset - WORD);
        let previous = offset
            .checked_sub(size)
            .unwrap_or_else(|| allocator_abort("Invalid previous block footer"));
        if size == 0 || previous < crr.first_blk(self.mbc_header_size()) {
            allocator_abort("Invalid previous block footer");
        }
        previous
    }

    /// Decodes the block header at `key` in whichever carrier holds it, for the validator.
    pub(super) fn blk(&self, key: usize) -> Block {
        let crr = self
            .carrier_of(key)
            .unwrap_or_else(|| allocator_abort("Free index block outside carrier"));
        self.blk_in(crr, key)
    }
}
