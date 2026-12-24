//! Call counters and the carrier and block statistics words.
//! Port of erts/emulator/beam/erl_alloc_util.c (CarriersStats_t, stat_*), OTP-29.1.1.

use super::strategy::is_aoff;
use super::{ALLOCATOR_COUNT, AllctrState, AllocatorClassInfo, BlockStats, StatValues, stat_ix};
use crate::raw::CarrierRef;
use std::sync::atomic::{AtomicUsize, Ordering};

/// `CallCounter_t`: a call count, split into giga and units only when reported.
// Port of erts/emulator/beam/erl_alloc_util.h (CallCounter_t), OTP-29.1.1.
pub type CallCounter = u64;

/// `ONE_GIGA` (erl_alloc_util.c).
const ONE_GIGA: CallCounter = 1_000_000_000;

/// `ERTS_ALC_CC_GIGA_VAL`: the giga part of a call count.
// Port of erts/emulator/beam/erl_alloc_util.c (ERTS_ALC_CC_GIGA_VAL), OTP-29.1.1.
#[inline]
pub const fn erts_alc_cc_giga_val(cc: CallCounter) -> u64 {
    cc / ONE_GIGA
}

/// `ERTS_ALC_CC_VAL`: the part of a call count below one giga.
// Port of erts/emulator/beam/erl_alloc_util.c (ERTS_ALC_CC_VAL), OTP-29.1.1.
#[inline]
pub const fn erts_alc_cc_val(cc: CallCounter) -> u64 {
    cc % ONE_GIGA
}

/// `INC_CC`: `(CC)++` on the unsigned counter.
// Port of erts/emulator/beam/erl_alloc_util.c (INC_CC), OTP-29.1.1.
#[inline(always)]
pub(super) fn inc_cc(cc: &mut CallCounter) {
    *cc = cc.wrapping_add(1);
}

/// `DEC_CC`: `(CC)--` on the unsigned counter.
// Port of erts/emulator/beam/erl_alloc_util.c (DEC_CC), OTP-29.1.1.
#[inline(always)]
pub(super) fn dec_cc(cc: &mut CallCounter) {
    *cc = cc.wrapping_sub(1);
}

/// A word of `Allctr_t` that a foreign thread may read racily while the owner updates it,
/// as `erts_alcu_foreign_size` and `erts_memory` read scheduler instances without a lock.
/// The owner reads and writes it with relaxed loads and stores, the plain word accesses of erts.
#[derive(Debug, Default)]
pub(crate) struct StatWord(AtomicUsize);

impl StatWord {
    #[inline(always)]
    pub(crate) fn get(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }

    #[inline(always)]
    pub(crate) fn set(&self, value: usize) {
        self.0.store(value, Ordering::Relaxed);
    }

    /// `word += n` on the owner: a load and a store, no atomic read-modify-write.
    #[inline(always)]
    pub(crate) fn add(&self, n: usize) {
        self.set(self.get().wrapping_add(n));
    }

    /// `word -= n` on the owner.
    #[inline(always)]
    pub(crate) fn sub(&self, n: usize) {
        self.set(self.get().wrapping_sub(n));
    }
}

/// `StatValues_t` of [`CarriersStats`].
#[derive(Debug, Default)]
pub(super) struct StatWords {
    pub(super) no: StatWord,
    size: StatWord,
}

impl StatWords {
    fn load(&self) -> StatValues {
        StatValues {
            no: self.no.get(),
            size: self.size.get(),
        }
    }
}

/// `BlockStats_t` of [`CarriersStats`].
#[derive(Debug, Default)]
struct BlockStatWords {
    curr: StatWords,
    max: StatWords,
    max_ever: StatWords,
}

/// `ERTS_CRR_ALLOC_MSEG` and `ERTS_CRR_ALLOC_SYS`: the index of `CarriersStats_t.carriers`.
pub(super) const ERTS_CRR_ALLOC_MSEG: usize = 0;
const ERTS_CRR_ALLOC_SYS: usize = 1;

/// `CarriersStats_t` (erl_alloc_util.h): `allctr->mbcs` or `allctr->sbcs`. It is held by the
/// `Allctr_t` outside the owner's state, so `erts_alcu_foreign_size` reads it while the owner
/// runs.
// Port of erts/emulator/beam/erl_alloc_util.h (CarriersStats_t), OTP-29.1.1.
#[derive(Debug, Default)]
pub(crate) struct CarriersStats {
    pub(super) carriers: [StatWords; 2],
    max: StatWords,
    max_ever: StatWords,
    blocks: [BlockStatWords; ALLOCATOR_COUNT],
}

impl CarriersStats {
    /// The carrier count and bytes of both carrier kinds.
    pub(super) fn curr(&self) -> StatValues {
        let mut sum = StatValues::default();
        for crr in &self.carriers {
            sum.no += crr.no.get();
            sum.size += crr.size.get();
        }
        sum
    }

    /// Port of STAT_CRR_UPDATED_1 (erl_alloc_util.c), OTP-29.1.1.
    #[inline(always)]
    /// `reset_max_values`: the `max` of the blocks and of the carriers become their current
    /// values.
    // Port of erts/emulator/beam/erl_alloc_util.c (reset_max_values), OTP-29.1.1.
    pub(super) fn reset_max_values(&self) {
        for bstats in &self.blocks {
            bstats.max.no.set(bstats.curr.no.get());
            bstats.max.size.set(bstats.curr.size.get());
        }
        let curr = self.curr();
        self.max.no.set(curr.no);
        self.max.size.set(curr.size);
    }

    fn stat_crr_updated_1(&self) {
        let curr = self.curr();
        if self.max.no.get() < curr.no {
            self.max.no.set(curr.no);
        }
        if self.max.size.get() < curr.size {
            self.max.size.set(curr.size);
        }
    }

    /// Port of STAT_CRR_ALLOC_1 (erl_alloc_util.c), OTP-29.1.1.
    #[inline(always)]
    fn stat_crr_alloc_1(&self, kind: usize, size: usize) {
        let crr = &self.carriers[kind];
        crr.no.set(crr.no.get() + 1);
        crr.size.set(crr.size.get() + size);
        self.stat_crr_updated_1();
    }

    /// Port of STAT_CRR_FREE_1 (erl_alloc_util.c), OTP-29.1.1.
    #[inline(always)]
    fn stat_crr_free_1(&self, kind: usize, size: usize) {
        let crr = &self.carriers[kind];
        debug_assert!(crr.no.get() >= 1 && crr.size.get() >= size);
        crr.no.set(crr.no.get() - 1);
        crr.size.set(crr.size.get() - size);
        self.stat_crr_updated_1();
    }

    /// Port of STAT_BLK_ALLOC_1 and STAT_BLK_UPDATED_1 (erl_alloc_util.c), OTP-29.1.1.
    #[inline(always)]
    fn stat_blk_alloc_1(&self, alloc_no: usize, count: usize, size: usize) {
        let bstats = &self.blocks[stat_ix(alloc_no)];
        let (no, sz) = (bstats.curr.no.get() + count, bstats.curr.size.get() + size);
        bstats.curr.no.set(no);
        bstats.curr.size.set(sz);
        Self::stat_blk_updated_1(bstats, no, sz);
    }

    /// Port of STAT_BLK_FREE_1 and STAT_BLK_UPDATED_1 (erl_alloc_util.c), OTP-29.1.1.
    #[inline(always)]
    fn stat_blk_free_1(&self, alloc_no: usize, count: usize, size: usize) {
        let bstats = &self.blocks[stat_ix(alloc_no)];
        let (no, sz) = (bstats.curr.no.get(), bstats.curr.size.get());
        debug_assert!(no >= count && sz >= size);
        let (no, sz) = (no - count, sz - size);
        bstats.curr.no.set(no);
        bstats.curr.size.set(sz);
        Self::stat_blk_updated_1(bstats, no, sz);
    }

    #[inline(always)]
    fn stat_blk_updated_1(bstats: &BlockStatWords, no: usize, size: usize) {
        if bstats.max.no.get() < no {
            bstats.max.no.set(no);
        }
        if bstats.max.size.get() < size {
            bstats.max.size.set(size);
        }
    }

    /// `blocks[ix].curr` of the statistics slot `ix` (`alloc_no - ERTS_ALC_A_MIN`).
    #[inline(always)]
    pub(super) fn blocks_curr(&self, ix: usize) -> StatValues {
        self.blocks[ix].curr.load()
    }

    /// The carrier bytes of both kinds, as `erts_alcu_foreign_size` sums them.
    #[inline(always)]
    pub(super) fn carriers_size(&self) -> usize {
        self.carriers[ERTS_CRR_ALLOC_MSEG].size.get() + self.carriers[ERTS_CRR_ALLOC_SYS].size.get()
    }

    /// `blocks[alloc_no - ERTS_ALC_A_MIN].curr.size`, read racily by `erts_alcu_foreign_size`.
    #[inline(always)]
    pub(super) fn blocks_curr_size(&self, alloc_no: usize) -> usize {
        self.blocks[stat_ix(alloc_no)].curr.size.get()
    }

    /// Port of update_max_ever_values (erl_alloc_util.c), OTP-29.1.1.
    pub(super) fn update_max_ever_values(&self) {
        for bstats in &self.blocks {
            if bstats.max_ever.no.get() < bstats.max.no.get() {
                bstats.max_ever.no.set(bstats.max.no.get());
            }
            if bstats.max_ever.size.get() < bstats.max.size.get() {
                bstats.max_ever.size.set(bstats.max.size.get());
            }
        }
        if self.max_ever.no.get() < self.max.no.get() {
            self.max_ever.no.set(self.max.no.get());
        }
        if self.max_ever.size.get() < self.max.size.get() {
            self.max_ever.size.set(self.max.size.get());
        }
    }

    /// The `info_carriers` view of these statistics.
    // Port of erts/emulator/beam/erl_alloc_util.c (info_carriers), OTP-29.1.1.
    pub(super) fn info(&self) -> AllocatorClassInfo {
        let curr = self.curr();
        AllocatorClassInfo {
            blocks: std::array::from_fn(|ix| BlockStats {
                curr: self.blocks[ix].curr.load(),
                max: self.blocks[ix].max.load(),
                max_ever: self.blocks[ix].max_ever.load(),
            }),
            carriers: curr.no,
            carriers_size: curr.size,
            mseg_alloc_carriers: self.carriers[ERTS_CRR_ALLOC_MSEG].no.get(),
            sys_alloc_carriers: self.carriers[ERTS_CRR_ALLOC_SYS].no.get(),
            mseg_alloc_carriers_size: self.carriers[ERTS_CRR_ALLOC_MSEG].size.get(),
            sys_alloc_carriers_size: self.carriers[ERTS_CRR_ALLOC_SYS].size.get(),
            carriers_max: self.max.no.get(),
            carriers_size_max: self.max.size.get(),
            carriers_max_ever: self.max_ever.no.get(),
            carriers_size_max_ever: self.max_ever.size.get(),
        }
    }
}

/// `Allctr_t.calls` (erl_alloc_util.h): the `CallCounter_t` of each operation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AllocatorCallCounts {
    pub alloc: CallCounter,
    pub free: CallCounter,
    pub realloc: CallCounter,
    pub mseg_alloc: CallCounter,
    pub mseg_dealloc: CallCounter,
    pub mseg_realloc: CallCounter,
    pub sys_alloc: CallCounter,
    pub sys_free: CallCounter,
    pub sys_realloc: CallCounter,
}

impl AllctrState {
    // Port of STAT_MBC_BLK_ALLOC, erl_alloc_util.c, OTP-29.1.1.
    #[inline(always)]
    pub(super) fn stat_mbc_blk_alloc(&self, crr: CarrierRef, size: usize) {
        crr.stat_blk_alloc(self.alloc_no(), size);
        self.block_added(false, size);
    }

    // Port of STAT_MBC_BLK_FREE, erl_alloc_util.c, OTP-29.1.1.
    #[inline(always)]
    pub(super) fn stat_mbc_blk_free(
        &mut self,
        crr: CarrierRef,
        alloc_no: usize,
        busy: bool,
        size: usize,
    ) {
        crr.stat_blk_free(alloc_no, size);
        self.stat_cpool_mbc_blk_free(crr, alloc_no, busy, size);
    }

    /// Port of stat_cpool_mbc_blk_free, erl_alloc_util.c, OTP-29.1.1: a block of a BUSY pooled
    /// carrier leaves the pool statistics of its origin, any other the instance's.
    #[inline(always)]
    fn stat_cpool_mbc_blk_free(
        &mut self,
        crr: CarrierRef,
        alloc_no: usize,
        busy: bool,
        size: usize,
    ) {
        if !busy {
            self.stat_blk_free_1(false, alloc_no, 1, size);
        } else {
            self.cpool_blk_free(crr, alloc_no, size);
        }
    }

    /// Port of STAT_MBC_CPOOL_FETCH, erl_alloc_util.c, OTP-29.1.1: a fetched carrier and its
    /// blocks join the instance's statistics.
    pub(super) fn stat_mbc_cpool_fetch(&mut self, crr: CarrierRef) {
        let size = crr.size();
        let mseg = crr.is_mseg();
        self.carrier_added(false, mseg, size);
        for ix in 0..ALLOCATOR_COUNT {
            let (blocks, blocks_size) = crr.blocks_stat_ix(ix);
            self.stat_blk_alloc_1(false, ix + crate::raw::ERTS_ALC_A_MIN, blocks, blocks_size);
        }
    }

    /// Port of STAT_MBC_FREE with unlink_carrier and remove_mbc, the non-pooled half of
    /// destroy_carrier, erl_alloc_util.c, OTP-29.1.1.
    pub(super) fn stat_mbc_free(&mut self, crr: CarrierRef) {
        let (mseg, size) = (crr.is_mseg(), crr.size());
        if is_aoff(self.strategy) {
            self.aoff_remove_mbc(crr);
        }
        self.unlink_carrier(false, crr);
        self.carrier_removed(false, mseg, size);
    }

    /// Port of STAT_BLK_ALLOC_1 (erl_alloc_util.c, OTP-29.1.1).
    #[inline(always)]
    fn stat_blk_alloc_1(&self, sbc: bool, alloc_no: usize, count: usize, size: usize) {
        self.cstats(sbc).stat_blk_alloc_1(alloc_no, count, size);
    }

    /// Port of STAT_BLK_FREE_1 (erl_alloc_util.c, OTP-29.1.1).
    #[inline(always)]
    pub(super) fn stat_blk_free_1(&self, sbc: bool, alloc_no: usize, count: usize, size: usize) {
        self.cstats(sbc).stat_blk_free_1(alloc_no, count, size);
    }

    /// A block of this instance's allocator number: `STAT_BLK_ALLOC_1(cstats, allctr->alloc_no,
    /// 1, size)`.
    #[inline(always)]
    pub(super) fn block_added(&self, sbc: bool, size: usize) {
        self.stat_blk_alloc_1(sbc, self.alloc_no(), 1, size);
    }

    #[inline(always)]
    pub(super) fn block_removed(&self, sbc: bool, size: usize) {
        self.stat_blk_free_1(sbc, self.alloc_no(), 1, size);
    }

    /// A block resized in place: the STAT_*_BLK_FREE then STAT_*_BLK_ALLOC of erts' realloc.
    pub(super) fn block_resized(&self, sbc: bool, old_size: usize, new_size: usize) {
        self.stat_blk_free_1(sbc, self.alloc_no(), 1, old_size);
        self.stat_blk_alloc_1(sbc, self.alloc_no(), 1, new_size);
    }

    /// `ERTS_CRR_ALLOC_MSEG` or `ERTS_CRR_ALLOC_SYS`.
    #[inline(always)]
    fn crr_kind(mseg: bool) -> usize {
        if mseg {
            ERTS_CRR_ALLOC_MSEG
        } else {
            ERTS_CRR_ALLOC_SYS
        }
    }

    /// Port of STAT_MSEG_MBC_ALLOC / STAT_SYS_ALLOC_MBC_ALLOC and the carrier half of
    /// STAT_MSEG_SBC_ALLOC / STAT_SYS_ALLOC_SBC_ALLOC (erl_alloc_util.c), OTP-29.1.1.
    pub(super) fn carrier_added(&mut self, sbc: bool, mseg: bool, size: usize) {
        self.cstats(sbc)
            .stat_crr_alloc_1(Self::crr_kind(mseg), size);
        if !sbc {
            self.set_new_allctr_abandon_limit();
        }
    }

    /// Port of STAT_MBC_FREE and the carrier half of STAT_MSEG_SBC_FREE /
    /// STAT_SYS_ALLOC_SBC_FREE (erl_alloc_util.c), OTP-29.1.1.
    pub(super) fn carrier_removed(&mut self, sbc: bool, mseg: bool, size: usize) {
        self.cstats(sbc).stat_crr_free_1(Self::crr_kind(mseg), size);
        if !sbc {
            self.set_new_allctr_abandon_limit();
        }
    }

    /// The carrier half of the STAT_*_SBC_FREE then STAT_*_SBC_ALLOC pair of an SBC resized in
    /// place (erl_alloc_util.c, resize_carrier), OTP-29.1.1.
    pub(super) fn carrier_resized(&self, sbc: bool, mseg: bool, old_size: usize, new_size: usize) {
        let cs = self.cstats(sbc);
        cs.stat_crr_free_1(Self::crr_kind(mseg), old_size);
        cs.stat_crr_alloc_1(Self::crr_kind(mseg), new_size);
    }
}
