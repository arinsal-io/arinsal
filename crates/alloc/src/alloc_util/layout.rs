//! Bit layout of block and carrier headers and the inline accessors of erl_alloc_util.h.
//! Port of erts/emulator/beam/erl_alloc_util.h and erl_alloc_util.c (Block_t, Carrier_t), OTP-29.1.1.

use super::{ALIGN, ALLOCATOR_COUNT, AllctrState, BLOCK_HEADER, WORD, stat_ix};
use crate::raw::{CarrierRef, WordView};
use crate::typed::allocator_abort;
use std::cell::Cell;
use std::sync::atomic::Ordering;

pub(super) const FOOTER: usize = WORD;

pub(super) const FREE: usize = 1;
pub(super) const PREV_FREE: usize = 2;
pub(super) const LAST: usize = 4;
pub(super) const SBC_BLK_HDR_FLG: usize = FREE | PREV_FREE | LAST;
pub(super) const SBC: usize = 2;
pub(super) const MSEG_CARRIER: usize = 1;
const CARRIER_FLAGS: usize = ALIGN - 1;
pub(crate) const HIGH_BIT: usize = 1usize << (usize::BITS - 1);
const BLOCK_FLAGS: usize = CARRIER_FLAGS | HIGH_BIT;

/// Superaligned multiblock carrier geometry and allocated-block offset bit-packing.
/// Port of erts/emulator/beam/erl_alloc_util.h:331-358 and erl_alloc_util.c:255, OTP-29.1.1.
const SACRR_UNIT_SHIFT: u32 = crate::raw::ERTS_MMAP_SUPERALIGNED_BITS;
pub(super) const SACRR_UNIT_SZ: usize = 1usize << SACRR_UNIT_SHIFT;

pub(super) const SACRR_UNIT_MASK: usize = !0usize << SACRR_UNIT_SHIFT;
const MBC_ABLK_OFFSET_BITS: u32 = 23;
const MBC_ABLK_OFFSET_SHIFT: u32 = usize::BITS - 1 - MBC_ABLK_OFFSET_BITS;
pub(super) const MBC_ABLK_OFFSET_MASK: usize =
    ((1usize << MBC_ABLK_OFFSET_BITS) - 1) << MBC_ABLK_OFFSET_SHIFT;
pub(crate) const MBC_ABLK_SZ_MASK: usize = !MBC_ABLK_OFFSET_MASK & !BLOCK_FLAGS;
pub(super) const MBC_FBLK_SZ_MASK: usize = !BLOCK_FLAGS;
pub(crate) const SBC_BLK_SZ_MASK: usize = !BLOCK_FLAGS;

pub(super) const MBC_SZ_MAX_LIMIT: usize =
    ((1usize << MBC_ABLK_OFFSET_BITS) - 1) << SACRR_UNIT_SHIFT;

// Port of ERTS_CT_ASSERTs in erts_alcu_start, erl_alloc_util.c:6713-6718, OTP-29.1.1.
const _: () = {
    assert!(MBC_ABLK_OFFSET_MASK & MBC_ABLK_SZ_MASK == 0);
    assert!(MBC_ABLK_OFFSET_MASK & BLOCK_FLAGS == 0);
    assert!(MBC_ABLK_SZ_MASK & BLOCK_FLAGS == 0);
    assert!(MBC_FBLK_SZ_MASK & BLOCK_FLAGS == 0);
    assert!(SBC_BLK_SZ_MASK & BLOCK_FLAGS == 0);
};

pub(super) const TREE_NODE: usize = 1;
pub(super) const RED: usize = 2;
pub(super) const TREE_FLAGS_WORD: usize = 2;
pub(super) const TREE_PARENT_WORD: usize = 3;
pub(super) const TREE_LEFT_WORD: usize = 4;
pub(super) const TREE_RIGHT_WORD: usize = 5;
pub(super) const BF_NEXT_WORD: usize = 6;
pub(super) const AOFF_PARENT_WORD: usize = 2;
pub(super) const AOFF_LEFT_WORD: usize = 3;
pub(super) const AOFF_RIGHT_WORD: usize = 4;
pub(super) const AOFF_FLAGS_WORD: usize = 5;
// GFFreeBlock_t / AFFreeBlock_t `prev` and `next` follow the free block header and carrier words.
// Port of erts/emulator/beam/erl_goodfit_alloc.c:139 (GFFreeBlock_t) and erl_afit_alloc.c:43, OTP-29.1.1.
pub(super) const LIST_PREV_WORD: usize = 2;
pub(super) const LIST_NEXT_WORD: usize = 3;

/// Free-block / homecoming `Block_t` prefix (`bhdr` + `u.carrier` when free; allocated blocks
/// overlap `u.udata__` with `carrier` so `ABLK_HDR_SZ == WORD`).
/// Port of `Block_t`, erts/emulator/beam/erl_alloc_util.h:373-383, OTP-29.1.1.
#[repr(C)]
pub(super) struct BlockLayout {
    header: usize,
    carrier: usize,
}

#[repr(C)]
pub(super) struct AoffNodeLayout {
    block: BlockLayout,
    parent: usize,
    left: usize,
    right: usize,
    flags: u32,
    max_size: u32,
    next_or_birth: usize,
}

#[repr(C)]
pub(super) struct CarrierPoolLayout {
    pub(super) homecoming: BlockLayout,
    pub(super) next: usize,
    pub(super) prev: usize,
    pub(super) original_allocator: usize,
    pub(super) thread_progress: u64,
    pub(super) max_size: usize,
    pub(super) abandon_limit: usize,
    pub(super) discard_limit: usize,
    pub(super) blocks: [usize; ALLOCATOR_COUNT],
    pub(super) blocks_size: [usize; ALLOCATOR_COUNT],
    pub(super) total_blocks_size: usize,
    pub(super) state: u32,
    pub(super) pooled_tree_node: AoffNodeLayout,
}

#[repr(C)]
pub(crate) struct CarrierLayout {
    header: usize,
    next: usize,
    prev: usize,
    allocator: usize,
    pub(super) cpool: CarrierPoolLayout,
    aoff_tree_node: AoffNodeLayout,
    root: usize,
    blk_order: u32,
    // Beyond erts: the place in the list of carriers that a look for free pages is to visit
    // (free_pages.rs).
    look: usize,
    look_next: usize,
    look_prev: usize,
}

impl CarrierLayout {
    pub(crate) const fn zeroed() -> Self {
        const ZERO_BLK: BlockLayout = BlockLayout {
            header: 0,
            carrier: 0,
        };
        const ZERO_NODE: AoffNodeLayout = AoffNodeLayout {
            block: ZERO_BLK,
            parent: 0,
            left: 0,
            right: 0,
            flags: 0,
            max_size: 0,
            next_or_birth: 0,
        };
        Self {
            header: 0,
            next: 0,
            prev: 0,
            allocator: 0,
            cpool: CarrierPoolLayout {
                homecoming: ZERO_BLK,
                next: 0,
                prev: 0,
                original_allocator: 0,
                thread_progress: 0,
                max_size: 0,
                abandon_limit: 0,
                discard_limit: 0,
                blocks: [0; ALLOCATOR_COUNT],
                blocks_size: [0; ALLOCATOR_COUNT],
                total_blocks_size: 0,
                state: 0,
                pooled_tree_node: ZERO_NODE,
            },
            aoff_tree_node: ZERO_NODE,
            root: 0,
            blk_order: 0,
            look: 0,
            look_next: 0,
            look_prev: 0,
        }
    }
}

/// Byte size of a dummy `Carrier_t` used as a yielding blockscan cursor.
pub(crate) const DUMMY_CARRIER_SIZE: usize = std::mem::size_of::<CarrierLayout>();

pub(super) const CARRIER_ALLCTR_WORD: usize = std::mem::offset_of!(CarrierLayout, allocator) / WORD;
pub(super) const CRR_NEXT_BYTE: usize = std::mem::offset_of!(CarrierLayout, next);
pub(super) const CRR_PREV_BYTE: usize = std::mem::offset_of!(CarrierLayout, prev);
const CPOOL_ORIG_ALLCTR_BYTE: usize = std::mem::offset_of!(CarrierLayout, cpool.original_allocator);
pub(super) const CPOOL_BLOCKS_BYTE: usize = std::mem::offset_of!(CarrierLayout, cpool.blocks);
pub(super) const CPOOL_BLOCKS_SIZE_BYTE: usize =
    std::mem::offset_of!(CarrierLayout, cpool.blocks_size);
const AOFF_ROOT_WORD: usize = (std::mem::offset_of!(CarrierLayout, root)) / WORD;
pub(super) const AOFF_BLK_ORDER_WORD: usize =
    (std::mem::offset_of!(CarrierLayout, blk_order)) / WORD;
pub(super) const AOFF_ROOT_BYTE: usize = AOFF_ROOT_WORD * WORD;
pub(super) const LOOK_BYTE: usize = std::mem::offset_of!(CarrierLayout, look);
pub(super) const LOOK_NEXT_BYTE: usize = std::mem::offset_of!(CarrierLayout, look_next);
pub(super) const LOOK_PREV_BYTE: usize = std::mem::offset_of!(CarrierLayout, look_prev);
const CPOOL_TOTAL_BLOCKS_SIZE_BYTE: usize =
    std::mem::offset_of!(CarrierLayout, cpool.total_blocks_size);
const CPOOL_ABANDON_LIMIT_BYTE: usize = std::mem::offset_of!(CarrierLayout, cpool.abandon_limit);
const CPOOL_DISCARD_LIMIT_BYTE: usize = std::mem::offset_of!(CarrierLayout, cpool.discard_limit);
pub(super) const MBC_HEADER: usize = std::mem::offset_of!(CarrierLayout, aoff_tree_node);
pub(super) const AOFF_MBC_HEADER: usize = std::mem::size_of::<CarrierLayout>();
pub(super) const SBC_HEADER: usize =
    align_const(std::mem::offset_of!(CarrierLayout, cpool) + BLOCK_HEADER) - BLOCK_HEADER;
pub(super) const LIST_NODE_SIZE: usize = std::mem::size_of::<BlockLayout>() + 2 * WORD;
pub(super) const RB_NODE_SIZE: usize = std::mem::size_of::<BlockLayout>() + 4 * WORD;
pub(super) const BF_NODE_SIZE: usize = RB_NODE_SIZE + WORD;

/// Port of `IS_SBC_BLK`, erts/emulator/beam/erl_alloc_util.h:424, OTP-29.1.1.
#[inline(always)]
pub(crate) const fn is_sbc_blk_hdr(bhdr: usize) -> bool {
    (bhdr & SBC_BLK_HDR_FLG) == SBC_BLK_HDR_FLG
}

/// Port of `BLK_CARRIER_OFFSET` and `SET_MBC_ABLK_HDR`,
/// erts/emulator/beam/erl_alloc_util.c:257-262, OTP-29.1.1.
#[inline(always)]
pub(super) fn mbc_ablk_hdr(blk: usize, crr: usize, sz: usize, flags: usize) -> usize {
    debug_assert_eq!(sz & !MBC_ABLK_SZ_MASK, 0);
    debug_assert_eq!(flags & (!BLOCK_FLAGS | FREE), 0);
    debug_assert_eq!(crr & !SACRR_UNIT_MASK, 0);
    let carrier_offset = (blk - crr) >> SACRR_UNIT_SHIFT;
    debug_assert!(carrier_offset < (1usize << MBC_ABLK_OFFSET_BITS));
    sz | flags | (carrier_offset << MBC_ABLK_OFFSET_SHIFT)
}

/// Port of `ABLK_TO_MBC`, erts/emulator/beam/erl_alloc_util.h:432-436, OTP-29.1.1.
#[inline(always)]
pub(super) const fn ablk_to_mbc(blk: usize, bhdr: usize) -> usize {
    let unit_floor = blk & SACRR_UNIT_MASK;
    let byte_offset = ((bhdr & !BLOCK_FLAGS) >> MBC_ABLK_OFFSET_SHIFT) << SACRR_UNIT_SHIFT;
    unit_floor.wrapping_sub(byte_offset)
}

/// `ABLK_TO_MBC(B)`: the multiblock carrier of the allocated block at `blk`, from the carrier
/// offset in the block header word.
// Port of erts/emulator/beam/erl_alloc_util.h:432-436 (ABLK_TO_MBC), OTP-29.1.1.
#[inline]
pub fn erts_ablk_to_mbc(blk: usize) -> usize {
    let bhdr = WordView::new(blk as *mut u64, 1)
        .atomic_load(0, Ordering::Relaxed)
        .expect("live block header word") as usize;
    debug_assert!(!is_sbc_blk_hdr(bhdr) && bhdr & FREE == 0);
    ablk_to_mbc(blk, bhdr)
}

/// `erts_atomic_read_nob(&crr->allctr)`: the owner word of carrier `crr`, the owning
/// `Allctr_t` address with the `ERTS_CRR_ALCTR_FLG_*` bits in its low bits.
// Port of erts/emulator/beam/erl_alloc_util.h:505-514 (Carrier_t.allctr), OTP-29.1.1.
#[inline]
pub fn erts_crr_allctr(crr: usize) -> usize {
    WordView::new(crr as *mut u64, CARRIER_ALLCTR_WORD + 1)
        .atomic_load(CARRIER_ALLCTR_WORD, Ordering::Relaxed)
        .expect("carrier header allctr word") as usize
}

/// Port of `BLK_TO_SBC`, erts/emulator/beam/erl_alloc_util.c:449-450, OTP-29.1.1.
#[inline(always)]
pub(super) const fn blk_to_sbc(blk: usize) -> usize {
    blk - SBC_HEADER
}

/// `ERTS_CRR_ALCTR_FLG_IN_POOL`: the carrier is in the carrier pool (or on its way home) and
/// its owner word names the instance that abandoned it.
///
/// Port of erts/emulator/beam/erl_alloc_util.c:423-428 (ERTS_CRR_ALCTR_FLG_*), OTP-29.1.1. erts
/// keeps the flags in the low bits of the aligned `Allctr_t *` stored in `crr->allctr`; the owner
/// address is naturally aligned for all three flag bits.
pub const CRR_ALCTR_FLG_IN_POOL: usize = 1 << 0;
/// `ERTS_CRR_ALCTR_FLG_HOMECOMING`: the carrier was abandoned by another instance and is being
/// sent back to the instance named in the owner word.
pub const CRR_ALCTR_FLG_HOMECOMING: usize = 1 << 2;
/// `ERTS_CRR_ALCTR_FLG_MASK` (IN_POOL, BUSY and HOMECOMING).
pub const CRR_ALCTR_FLG_MASK: usize = 0b111;

/// The `crr->allctr` word of a carrier owned by `instance` with `flags` set.
#[inline(always)]
pub(super) const fn crr_allctr_word(owner: usize, flags: usize) -> u64 {
    debug_assert!(owner & CRR_ALCTR_FLG_MASK == 0);
    (owner | flags) as u64
}

/// A live block as `get_used_allctr` sees it from its payload address.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct UsedBlock {
    pub(super) allctr: usize,
    /// Carrier address (`ABLK_TO_MBC` / `BLK_TO_SBC`).
    pub(super) carrier: usize,
    /// Block address (`UMEM2BLK`).
    pub(super) blk: u64,
    /// Payload capacity of the block (`MBC_ABLK_SZ(blk) - ABLK_HDR_SZ`).
    pub(super) size: usize,
}

impl UsedBlock {
    /// Address of the instance named by the carrier's owner word.
    #[inline(always)]
    pub(super) fn owner(self) -> usize {
        self.allctr & !CRR_ALCTR_FLG_MASK
    }
}

/// Reads the owner of a live block from its carrier header.
///
/// Port of `UMEM2BLK` and `get_used_allctr`, erts/emulator/beam/erl_alloc_util.c:220,1736-1816,
/// OTP-29.1.1: the block header gives the carrier, the carrier's `allctr` word its owner and
/// state flags. `get_used_allctr_cpool` claims a locally owned pooled carrier with BUSY before
/// freeing into it in place.
#[inline(always)]
pub(super) fn get_used_allctr(user: usize) -> UsedBlock {
    let blk = user - BLOCK_HEADER;
    let bhdr = WordView::new(blk as *mut u64, 1)
        .atomic_load(0, Ordering::Relaxed)
        .expect("live block header word") as usize;
    let (crr, blk_sz) = if is_sbc_blk_hdr(bhdr) {
        (blk_to_sbc(blk), bhdr & SBC_BLK_SZ_MASK)
    } else {
        if bhdr & FREE != 0 {
            allocator_abort("Invalid allocated MBC block header");
        }
        (ablk_to_mbc(blk, bhdr), bhdr & MBC_ABLK_SZ_MASK)
    };
    if blk_sz < BLOCK_HEADER {
        allocator_abort("Invalid allocated block size");
    }
    // `erts_atomic_read_ddrb`: a matching pool claim acquires the carrier before changing it.
    let iallctr = WordView::new(crr as *mut u64, CARRIER_ALLCTR_WORD + 1)
        .atomic_load(CARRIER_ALLCTR_WORD, Ordering::Relaxed)
        .expect("carrier header allctr word") as usize;
    UsedBlock {
        allctr: iallctr,
        carrier: crr,
        blk: blk as u64,
        size: blk_sz - BLOCK_HEADER,
    }
}

/// Recovers `(instance, block_addr, user_size)` from a live payload address `user`.
///
/// Port of `UMEM2BLK` and `get_used_allctr`,
/// erts/emulator/beam/erl_alloc_util.c:220,1736-1758, OTP-29.1.1.
#[inline]
pub(crate) fn used_block_from_payload(user: usize) -> (usize, u64, usize) {
    let used = get_used_allctr(user);
    (
        crate::raw::allctr_delayed(used.owner()).0,
        used.blk,
        used.size,
    )
}

pub(super) const fn align_const(value: usize) -> usize {
    (value + ALIGN - 1) & !(ALIGN - 1)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Block {
    pub(super) offset: usize,
    pub(super) size: usize,
    pub(super) allocated: bool,
    pub(super) prev_free: bool,
    pub(super) last: bool,
}

/// Carrier header fields of erts' `Carrier_t` / `AOFF_Carrier_t`, read through the carrier
/// address like the C code dereferences `crr`.
impl CarrierRef {
    /// `CARRIER_SZ`, erl_alloc_util.c, OTP-29.1.1.
    #[inline(always)]
    pub(super) fn size(self) -> usize {
        self.load(self.start()) & !CARRIER_FLAGS
    }

    /// `IS_SB_CARRIER`, erl_alloc_util.c, OTP-29.1.1.
    #[inline(always)]
    pub(super) fn is_sbc(self) -> bool {
        self.load(self.start()) & SBC != 0
    }

    /// Whether the word at address `addr` lies inside the carrier and is word aligned.
    #[inline(always)]
    pub(super) fn holds(self, addr: usize) -> bool {
        addr.is_multiple_of(WORD)
            && addr >= self.start()
            && addr + WORD <= self.start() + self.size()
    }

    /// `IS_MSEG_CARRIER`, erl_alloc_util.c, OTP-29.1.1.
    #[inline(always)]
    pub(super) fn is_mseg(self) -> bool {
        self.load(self.start()) & MSEG_CARRIER != 0
    }

    /// `crr->next` of the carrier list (`mbc_list` / `sbc_list`); 0 is NULL.
    #[inline(always)]
    pub(super) fn next(self) -> usize {
        self.load(self.start() + CRR_NEXT_BYTE)
    }

    #[inline(always)]
    pub(super) fn set_next(self, next: usize) {
        self.store(self.start() + CRR_NEXT_BYTE, next);
    }

    /// `crr->prev` of the carrier list; 0 is NULL.
    #[inline(always)]
    pub(super) fn prev(self) -> usize {
        self.load(self.start() + CRR_PREV_BYTE)
    }

    #[inline(always)]
    pub(super) fn set_prev(self, prev: usize) {
        self.store(self.start() + CRR_PREV_BYTE, prev);
    }

    /// `crr->cpool.orig_allctr`: the instance that created the multiblock carrier.
    #[inline(always)]
    pub(super) fn orig_allctr(self) -> usize {
        self.load(self.start() + CPOOL_ORIG_ALLCTR_BYTE)
    }

    /// `crr->cpool.total_blocks_size`: the sum of the carrier's allocated block sizes.
    #[inline(always)]
    pub(super) fn blocks_size(self) -> usize {
        self.load(self.start() + CPOOL_TOTAL_BLOCKS_SIZE_BYTE)
    }

    /// `crr->cpool.blocks[ix]` and `crr->cpool.blocks_size[ix]`, `ix` being
    /// `alloc_no - ERTS_ALC_A_MIN`.
    #[inline(always)]
    pub(super) fn blocks_stat_ix(self, ix: usize) -> (usize, usize) {
        let start = self.start();
        let off = ix * WORD;
        (
            self.load(start + CPOOL_BLOCKS_BYTE + off),
            self.load(start + CPOOL_BLOCKS_SIZE_BYTE + off),
        )
    }

    /// Port of STAT_MBC_BLK_ALLOC's carrier half, erl_alloc_util.c:726-737, OTP-29.1.1.
    #[inline(always)]
    pub(super) fn stat_blk_alloc(self, alloc_no: usize, size: usize) {
        let start = self.start();
        let off = stat_ix(alloc_no) * WORD;
        self.store(
            start + CPOOL_BLOCKS_BYTE + off,
            self.load(start + CPOOL_BLOCKS_BYTE + off) + 1,
        );
        self.store(
            start + CPOOL_BLOCKS_SIZE_BYTE + off,
            self.load(start + CPOOL_BLOCKS_SIZE_BYTE + off) + size,
        );
        self.store(
            start + CPOOL_TOTAL_BLOCKS_SIZE_BYTE,
            self.load(start + CPOOL_TOTAL_BLOCKS_SIZE_BYTE) + size,
        );
    }

    /// Port of STAT_MBC_BLK_FREE's carrier half, erl_alloc_util.c:739-750, OTP-29.1.1.
    #[inline(always)]
    pub(super) fn stat_blk_free(self, alloc_no: usize, size: usize) {
        let start = self.start();
        let off = stat_ix(alloc_no) * WORD;
        debug_assert!(self.load(start + CPOOL_BLOCKS_BYTE + off) >= 1);
        debug_assert!(self.load(start + CPOOL_BLOCKS_SIZE_BYTE + off) >= size);
        self.store(
            start + CPOOL_BLOCKS_BYTE + off,
            self.load(start + CPOOL_BLOCKS_BYTE + off) - 1,
        );
        self.store(
            start + CPOOL_BLOCKS_SIZE_BYTE + off,
            self.load(start + CPOOL_BLOCKS_SIZE_BYTE + off) - size,
        );
        self.store(
            start + CPOOL_TOTAL_BLOCKS_SIZE_BYTE,
            self.load(start + CPOOL_TOTAL_BLOCKS_SIZE_BYTE) - size,
        );
    }

    /// The first block of the carrier (`MBC_TO_FIRST_BLK` / `SBC2BLK`).
    #[inline(always)]
    pub(super) fn first_blk(self, mbc_header: usize) -> usize {
        self.start()
            + if self.is_sbc() {
                SBC_HEADER
            } else {
                mbc_header
            }
    }

    /// `crr->cpool.abandon_limit`, fixed when the carrier is created.
    #[inline(always)]
    pub(super) fn abandon_limit(self) -> usize {
        self.load(self.start() + CPOOL_ABANDON_LIMIT_BYTE)
    }

    /// `crr->cpool.discard_limit`, fixed when the carrier is created.
    #[inline(always)]
    pub(super) fn discard_limit(self) -> usize {
        self.load(self.start() + CPOOL_DISCARD_LIMIT_BYTE)
    }

    /// `AOFF_Carrier_t.root`: the root of the carrier's own free-block tree.
    #[inline(always)]
    pub(super) fn aoff_root(&self) -> &Cell<usize> {
        self.tree_root(self.start() + AOFF_ROOT_BYTE)
    }

    /// The carrier tree node embedded in an aoff carrier header (`AOFF_Carrier_t.rbt_node`).
    #[inline(always)]
    pub(super) fn aoff_tree_node(self) -> usize {
        self.start() + MBC_HEADER
    }

    /// `SET_PREV_BLK_FREE` on the block header at `addr`.
    #[inline(always)]
    pub(super) fn set_prev_free(self, addr: usize) {
        self.store_used_hdr(addr, self.load(addr) | PREV_FREE);
    }

    /// `SET_PREV_BLK_ALLOCED` on the block header at `addr`.
    #[inline(always)]
    pub(super) fn clear_prev_free(self, addr: usize) {
        self.store_used_hdr(addr, self.load(addr) & !PREV_FREE);
    }

    /// Stores the header of an allocated block, which [`get_used_allctr`] of a thread that frees
    /// the block may load meanwhile. None of the bits it looks at changes.
    #[inline(always)]
    fn store_used_hdr(self, addr: usize, bhdr: usize) {
        let stored =
            WordView::new(addr as *mut u64, 1).atomic_store(0, bhdr as u64, Ordering::Relaxed);
        debug_assert!(stored);
    }
}

/// `SET_CARRIER_HDR(crr, size, flags, allctr)`: word 0 is the size with the carrier flags,
/// `crr->allctr` the owning instance, both written through the header view of the carrier mapped
/// at `base`.
// Port of erts/emulator/beam/erl_alloc_util.c (SET_CARRIER_HDR), OTP-29.1.1.
pub(super) fn set_carrier_hdr(base: usize, size: usize, flags: usize, allctr: usize) -> CarrierRef {
    debug_assert_eq!(size & CARRIER_FLAGS, 0);
    let mut header = WordView::new(base as *mut u64, CARRIER_ALLCTR_WORD + 1);
    header.write_word(0, (size | flags) as u64);
    header.atomic_store(
        CARRIER_ALLCTR_WORD,
        crr_allctr_word(allctr, 0),
        Ordering::Relaxed,
    );
    AllctrState::crr_unlinked(base)
}
