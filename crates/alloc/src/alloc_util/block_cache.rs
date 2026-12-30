//! Recently freed blocks of a scheduler's allocator instance, kept by exact size for the next
//! allocation.
//!
//! Deviation from OTP-29.1.1 (docs/runtime/block-cache.md): `mbc_free` of
//! erts/emulator/beam/erl_alloc_util.c merges every freed block with its free neighbours and
//! links it into the free block tree, and `mbc_alloc` takes it out and splits it again.
//!
//! A cached block is free in every statistic but still has the header of an allocated block, so
//! no neighbour merges with it. Its first payload word links it to the next block of its size.
//!
//! Every carrier with a cached block, other than the main carrier, has a live block as well: when
//! the last live block of a carrier is freed, or a carrier leaves the instance, all cached blocks
//! first go back to their carriers ([`AllctrState::flush_block_cache`]).

use super::{
    AllctrState, BLOCK_HEADER, CarrierRef, HIGH_BIT, HashSet, LAST, MBC_ABLK_SZ_MASK, UNIT_SZ,
    WORD, WordView, ablk_to_mbc, allocator_abort,
};

/// Words of the `nonempty` map, one bit per size class of [`UNIT_SZ`] bytes.
const MAP_WORDS: usize = 4;
const CLASSES: usize = MAP_WORDS * u64::BITS as usize;
/// Largest cached block, header included.
pub(super) const MAX_BLOCK: usize = (CLASSES - 1) * UNIT_SZ;
/// Bytes of cached blocks one instance holds at most.
pub(super) const MAX_BYTES: usize = 16 * 1024;

/// Freed blocks a full cache that gave none away refuses before it is emptied.
const MAX_REFUSED: u32 = 128;

/// The cached blocks of one instance.
pub(super) struct BlockCache {
    /// Bit `size / UNIT_SZ` is set when `heads` has a block of that size. The last word stays 0.
    nonempty: [u64; MAP_WORDS + 1],
    /// One bit per size, from the wanted one up, that the allocator would hand out whole because
    /// the rest is too small for a free block.
    fits: u64,
    /// Largest block this instance caches; 0 on an instance no scheduler owns.
    max_block: usize,
    /// Bytes that may still be cached.
    room: usize,
    /// Whether an allocation took a block since the cache was last emptied.
    used: bool,
    /// Blocks refused for lack of room since then.
    refused: u32,
    heads: [usize; CLASSES],
}

impl BlockCache {
    /// An instance without cached blocks that never takes any.
    pub(super) const OFF: Self = Self {
        nonempty: [0; MAP_WORDS + 1],
        fits: 0,
        max_block: 0,
        room: 0,
        used: false,
        refused: 0,
        heads: [0; CLASSES],
    };

    /// The smallest class from `class` up that `fits` allows and that has a block.
    #[inline(always)]
    fn find(&self, class: usize) -> Option<usize> {
        let (word, bit) = (class / 64, class % 64);
        let map = (self.nonempty[word] >> bit) | ((self.nonempty[word + 1] << 1) << (63 - bit));
        let found = map & self.fits;
        (found != 0).then(|| class + found.trailing_zeros() as usize)
    }

    #[inline(always)]
    fn set_head(&mut self, class: usize, blk: usize) {
        self.heads[class] = blk;
        let bit = 1 << (class % 64);
        if blk == 0 {
            self.nonempty[class / 64] &= !bit;
        } else {
            self.nonempty[class / 64] |= bit;
        }
    }
}

/// The word after the header of cached block `blk`: the next cached block of its size, or 0.
#[inline(always)]
fn link(blk: usize) -> usize {
    blk + BLOCK_HEADER
}

impl AllctrState {
    /// Turns the cache on for an instance that only its scheduler touches.
    pub(super) fn enable_block_cache(&mut self) {
        self.block_cache.fits = (1 << (self.min_block_size / UNIT_SZ)) - 1;
        self.block_cache.max_block = MAX_BLOCK;
        self.block_cache.room = MAX_BYTES;
    }

    /// The carrier of cached block `blk`, and the block's header.
    #[inline(always)]
    fn cached_block(&self, blk: usize) -> (CarrierRef, usize) {
        let header = WordView::new(blk as *mut u64, 1)
            .read_word(0)
            .expect("cached block header") as usize;
        (Self::crr_unlinked(ablk_to_mbc(blk, header)), header)
    }

    /// A cached block for a request of `block_size` bytes: of that size, or of one so little
    /// larger that `mbc_alloc_finalize` would not split it either.
    #[inline(always)]
    pub(super) fn take_cached_block(&mut self, block_size: usize) -> Option<usize> {
        let class = block_size / UNIT_SZ;
        if class >= CLASSES {
            return None;
        }
        let class = self.block_cache.find(class)?;
        let blk = self.block_cache.heads[class];
        let (crr, header) = self.cached_block(blk);
        let next = crr.load(link(blk));
        self.block_cache.set_head(class, next);
        let size = class * UNIT_SZ;
        debug_assert_eq!(header & MBC_ABLK_SZ_MASK, size);
        self.block_cache.room += size;
        self.block_cache.used = true;
        // The allocation tag flag belongs to the previous allocation.
        crr.store(blk, header & !HIGH_BIT);
        self.cpool_alloc_op();
        self.stat_mbc_blk_alloc(crr, size);
        Some(blk)
    }

    /// Caches the freed block `blk` of `size` bytes, which has left the statistics. When this
    /// returns false the caller gives the block back to its carrier.
    #[inline(always)]
    pub(super) fn cache_block(&mut self, crr: CarrierRef, blk: usize, size: usize) -> bool {
        if crr.blocks_size() == 0 && crr.start() != self.main_carrier {
            // The carrier goes, whatever the size of its last block.
            self.flush_block_cache();
            return false;
        }
        if size > self.block_cache.max_block
            || (self.disable_abandon == 0 && self.abandon_decision(crr))
        {
            return false;
        }
        if size > self.block_cache.room && !self.make_room() {
            return false;
        }
        let class = size / UNIT_SZ;
        crr.store(link(blk), self.block_cache.heads[class]);
        self.block_cache.set_head(class, blk);
        self.block_cache.room -= size;
        true
    }

    /// Whether a full cache was emptied for the block at hand, so sizes no longer asked for do
    /// not stay. A cache that gave no block away since it was last emptied is in a long run of
    /// frees: only one block in [`MAX_REFUSED`] empties it, and the others go past it.
    #[cold]
    #[inline(never)]
    fn make_room(&mut self) -> bool {
        if !self.block_cache.used {
            self.block_cache.refused += 1;
            if self.block_cache.refused < MAX_REFUSED {
                return false;
            }
        }
        self.flush_block_cache()
    }

    /// Gives every cached block back to its carrier; whether there was one.
    #[cold]
    #[inline(never)]
    pub(super) fn flush_block_cache(&mut self) -> bool {
        self.block_cache.used = false;
        self.block_cache.refused = 0;
        let mut flushed = false;
        for word in 0..MAP_WORDS {
            while self.block_cache.nonempty[word] != 0 {
                flushed = true;
                let class = word * 64 + self.block_cache.nonempty[word].trailing_zeros() as usize;
                let mut blk = self.block_cache.heads[class];
                self.block_cache.set_head(class, 0);
                while blk != 0 {
                    let (crr, _) = self.cached_block(blk);
                    let next = crr.load(link(blk));
                    self.release_cached_block(crr, blk);
                    self.block_cache.room += class * UNIT_SZ;
                    blk = next;
                }
            }
        }
        flushed
    }

    /// Gives the block at `blk` back to `crr` if it is cached, so a block that grows in place
    /// can take it; whether it was cached. `header` is its header.
    #[inline]
    pub(super) fn uncache_block(&mut self, crr: CarrierRef, blk: usize, header: usize) -> bool {
        let size = header & MBC_ABLK_SZ_MASK;
        let class = size / UNIT_SZ;
        if class >= CLASSES {
            return false;
        }
        let mut before = 0;
        let mut cached = self.block_cache.heads[class];
        while cached != blk {
            if cached == 0 {
                return false;
            }
            before = cached;
            cached = Self::next_cached(cached);
        }
        let next = Self::next_cached(blk);
        if before == 0 {
            self.block_cache.set_head(class, next);
        } else {
            let (before_crr, _) = self.cached_block(before);
            before_crr.store(link(before), next);
        }
        self.block_cache.room += size;
        self.release_cached_block(crr, blk);
        true
    }

    /// The addresses of all cached blocks, for [`Self::validate`].
    pub(super) fn cached_blocks(&self) -> HashSet<usize> {
        let mut blocks = HashSet::default();
        let mut bytes = 0;
        for (class, &head) in self.block_cache.heads.iter().enumerate() {
            let mut blk = head;
            while blk != 0 {
                if self.cached_block(blk).1 & MBC_ABLK_SZ_MASK != class * UNIT_SZ
                    || !blocks.insert(blk)
                {
                    allocator_abort("Invalid cached block");
                }
                bytes += class * UNIT_SZ;
                blk = Self::next_cached(blk);
            }
            if self.block_cache.nonempty[class / 64] >> (class % 64) & 1 != u64::from(head != 0) {
                allocator_abort("Invalid map of cached blocks");
            }
        }
        if self.block_cache.max_block != 0 && self.block_cache.room + bytes != MAX_BYTES {
            allocator_abort("Invalid number of cached bytes");
        }
        blocks
    }

    fn next_cached(blk: usize) -> usize {
        WordView::new(blk as *mut u64, link(0) / WORD + 1)
            .read_word(link(0) / WORD)
            .expect("cached block link") as usize
    }

    /// Merges `blk` with its free neighbours and links the result. Its carrier stays: it has a
    /// live block or is the main carrier.
    fn release_cached_block(&mut self, crr: CarrierRef, blk: usize) {
        let (start, size, last) = self.merge_free_block(crr, blk, None);
        debug_assert!(
            last & LAST == 0
                || start != crr.start() + self.mbc_header_size()
                || crr.start() == self.main_carrier
        );
        self.link_free_in(crr, start, size);
        self.schedule_free_pages(crr, size);
    }
}
