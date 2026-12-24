//! Snapshots of an instance reported by `allocator_info` and `system_info`.
//! Port of erts/emulator/beam/erl_alloc_util.c (info_options, erts_alcu_info), OTP-29.1.1.

use super::options::AlcuInfoOptions;
use super::stats::{AllocatorCallCounts, CallCounter};
use super::strategy::Strategy;
use super::{ALLOCATOR_COUNT, AllctrState, stat_ix};

/// `AllctrSize_t` (erl_alloc_util.h): carrier and block bytes of one instance.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AllctrSize {
    pub carriers: usize,
    pub blocks: usize,
}

/// `StatValues_t` (erl_alloc_util.h): a count and a byte size.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct StatValues {
    pub no: usize,
    pub size: usize,
}

/// `BlockStats_t` (erl_alloc_util.h): the blocks of one allocator type in one carrier class.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BlockStats {
    pub curr: StatValues,
    pub max: StatValues,
    pub max_ever: StatValues,
}

/// Current carrier and allocated-block totals for one carrier class.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AllocatorClassInfo {
    /// `CarriersStats_t.blocks[ERTS_ALC_A_COUNT]`, indexed `alloc_no - ERTS_ALC_A_MIN` (`sys_alloc`
    /// first, then [`crate::typed::ALLOCATOR_NAMES`]): blocks of every type in this class.
    pub blocks: [BlockStats; ALLOCATOR_COUNT],
    pub carriers: usize,
    pub carriers_size: usize,
    pub mseg_alloc_carriers: usize,
    pub sys_alloc_carriers: usize,
    pub mseg_alloc_carriers_size: usize,
    pub sys_alloc_carriers_size: usize,
    pub carriers_max: usize,
    pub carriers_size_max: usize,
    pub carriers_max_ever: usize,
    pub carriers_size_max_ever: usize,
}

/// Rust data form of the alloc_util `system_info({allocator, A})` sections.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AllocatorInfo {
    pub instance: usize,
    pub version: (&'static str, &'static str),
    pub allocation_type: &'static str,
    pub strategy: Strategy,
    pub options: AlcuInfoOptions,
    pub mbcs: AllocatorClassInfo,
    pub sbcs: AllocatorClassInfo,
    /// `allctr->calls`.
    pub calls: AllocatorCallCounts,
    /// Shared carrier pool counters, present when `cp`/`acul` enable pooling.
    pub mbcs_pool: Option<CarrierPoolStats>,
}

/// `{mbcs_pool, ...}` counters exposed by allocator information.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CarrierPoolStats {
    pub carriers: usize,
    pub carriers_size: usize,
    /// `cpool.stat.no_blocks[ERTS_ALC_A_COUNT]`, indexed `alloc_no - ERTS_ALC_A_MIN`.
    pub blocks: [usize; ALLOCATOR_COUNT],
    /// `cpool.stat.blocks_size[ERTS_ALC_A_COUNT]`, indexed `alloc_no - ERTS_ALC_A_MIN`.
    pub blocks_size: [usize; ALLOCATOR_COUNT],
    pub entrance_removed: CallCounter,
    pub skip_race: CallCounter,
    pub skip_homecoming: CallCounter,
    pub skip_not_pooled: CallCounter,
    pub skip_busy: CallCounter,
    pub skip_size: CallCounter,
    pub fetch: CallCounter,
    pub fail: CallCounter,
    pub fail_pend_dealloc: CallCounter,
    pub fail_shared: CallCounter,
    pub fail_pooled: CallCounter,
}

impl CarrierPoolStats {
    /// Pooled blocks of every allocator type.
    pub fn blocks_no(&self) -> usize {
        self.blocks.iter().sum()
    }

    /// Bytes of pooled blocks of every allocator type.
    pub fn blocks_size(&self) -> usize {
        self.blocks_size.iter().sum()
    }
}

impl AllocatorClassInfo {
    /// Current blocks of every allocator type in this class.
    pub fn blocks_no(&self) -> usize {
        self.blocks.iter().map(|b| b.curr.no).sum()
    }

    /// Current bytes of blocks of every allocator type in this class.
    pub fn blocks_size(&self) -> usize {
        self.blocks.iter().map(|b| b.curr.size).sum()
    }
}

/// The carriers of the `Allctr_t *` at `owner` and the blocks of allocator number `alloc_no` in
/// them, the pooled carriers it created included. A thread-safe instance is read under its
/// mutex; a scheduler instance is read racily while its owner runs, as erts reads it.
// Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_foreign_size), OTP-29.1.1.
pub(crate) fn erts_alcu_foreign_size(owner: usize, alloc_no: usize) -> AllctrSize {
    let _lock =
        crate::raw::allctr_thread_safe(owner).then(|| crate::raw::allctr_mutex(owner).lock());
    let mut size = AllctrSize::default();
    for sbc in [false, true] {
        let cs = crate::raw::allctr_cstats(owner, sbc);
        size.carriers += cs.carriers_size();
        size.blocks += cs.blocks_curr_size(alloc_no);
    }
    if crate::raw::allctr_cpool_enabled(owner) {
        let (_, csz, _, bsz) = crate::raw::allctr_cpool_stat(owner).read_stat(stat_ix(alloc_no));
        size.carriers += csz;
        size.blocks += bsz;
    }
    size
}

impl AllctrState {
    /// The options of this instance as `system_info(allocator)` reports them.
    // Port of erts/emulator/beam/erl_alloc_util.c (info_options), OTP-29.1.1.
    pub fn info_options(&self) -> AlcuInfoOptions {
        let opts = &self.options;
        let allctr = crate::raw::allctr(self.owner_address());
        AlcuInfoOptions {
            t: self.t,
            ramv: opts.ramv,
            atags: opts.atags != 0,
            sbct: self.sbct(),
            asbcst: self.mseg_opt.abs_shrink_th,
            rsbcst: self.mseg_opt.rel_shrink_th,
            rsbcmt: opts.rsbcmt,
            rmbcmt: opts.rmbcmt,
            mmbcs: opts.mmbcs,
            mmsbc: opts.mmsbc,
            mmmbc: opts.mmmbc,
            lmbcs: allctr.largest_mbc_size,
            smbcs: allctr.smallest_mbc_size,
            mbcgs: allctr.mbc_growth_stages,
            acul: opts.acul,
            acful: opts.acful,
            acnl: opts.acnl,
            acfml: opts.acfml,
            cp: opts.cpool,
            strategy: self.strategy,
            mbsd: (self.strategy == Strategy::GoodFit).then_some(opts.max_bucket_search),
        }
    }

    /// Returns current MBC/SBC state and per-instance call counters. `begin_max_period`
    /// starts a new `max` period once they are read, as a `system_info({allocator, A})` reply
    /// does.
    pub fn info(&self, begin_max_period: bool) -> AllocatorInfo {
        // Port of erts_alcu_info (erl_alloc_util.c), OTP-29.1.1: update_max_ever_values, then
        // info_carriers on each class, then reset_max_values when a max period begins.
        let (mbc_stats, sbc_stats) = (self.cstats(false), self.cstats(true));
        mbc_stats.update_max_ever_values();
        sbc_stats.update_max_ever_values();
        let (mbcs, sbcs) = (mbc_stats.info(), sbc_stats.info());
        if begin_max_period {
            mbc_stats.reset_max_values();
            sbc_stats.reset_max_values();
        }
        AllocatorInfo {
            instance: self.instance_index(),
            // Port of erl_alloc_util.c (erts_alcu_info) and erl_goodfit_alloc.c
            // (erts_gfalc_start), OTP-29.1.1.
            version: (
                if self.strategy == Strategy::GoodFit {
                    "2.1"
                } else {
                    "0.9"
                },
                "3.0",
            ),
            allocation_type: self.allocation_type,
            strategy: self.strategy,
            options: self.info_options(),
            mbcs,
            sbcs,
            calls: self.calls,
            // Port of info_cpool, erl_alloc_util.c, OTP-29.1.1: only an instance with the pool
            // enabled reports it, with its own statistics and call counters.
            mbcs_pool: self.cpool_enabled().then(|| {
                let stat = crate::raw::allctr_cpool_stat(self.owner_address());
                let (carriers, carriers_size, _, _) = stat.read_stat(stat_ix(self.alloc_no()));
                let mut blocks = [0; ALLOCATOR_COUNT];
                let mut blocks_size = [0; ALLOCATOR_COUNT];
                for ix in 0..ALLOCATOR_COUNT {
                    let (_, _, nob, bsz) = stat.read_stat(ix);
                    blocks[ix] = nob;
                    blocks_size[ix] = bsz;
                }
                CarrierPoolStats {
                    carriers,
                    carriers_size,
                    blocks,
                    blocks_size,
                    ..self.cpool_stat
                }
            }),
        }
    }
}
