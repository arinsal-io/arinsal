//! The `+Mu` init values, the per-instance options and `erts_alcu_init`.
//! Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_init, erts_alcu_au_info_options), OTP-29.1.1.

use super::layout::SACRR_UNIT_SZ;
use super::{AllocError, Strategy, align_to_unit, cpool};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};

/// `AlcUInit_t` (erl_alloc_util.h): the `+Mu` switches that `erts_alcu_init` reads.
// Port of erts/emulator/beam/erl_alloc_util.h (AlcUInit_t, ERTS_DEFAULT_ALCU_INIT),
// OTP-29.1.1.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AlcUInit {
    /// `ycs`: sys_alloc carrier size (`+Muycs`).
    pub ycs: usize,
    /// `mmc`: max mseg carriers (`+Mummc`).
    pub mmc: usize,
    /// `sac`: sys_alloc carriers allowed (`+Musac`).
    pub sac: bool,
    /// `madtn`: discard free pages with `MADV_DONTNEED` instead of `MADV_FREE` (`+Mumadtn`).
    pub madtn: bool,
}

impl Default for AlcUInit {
    fn default() -> Self {
        Self {
            ycs: 1024 * 1024,
            mmc: usize::MAX,
            sac: true,
            madtn: false,
        }
    }
}

/// erl_alloc_util.c `sys_alloc_carrier_size`, `max_mseg_carriers` and
/// `allow_sys_alloc_carriers`: file statics written once by `erts_alcu_init`.
static SYS_ALLOC_CARRIER_SIZE: AtomicUsize = AtomicUsize::new(1024 * 1024);

pub(super) static MAX_MSEG_CARRIERS: AtomicUsize = AtomicUsize::new(usize::MAX);

pub(super) static ALLOW_SYS_ALLOC_CARRIERS: AtomicBool = AtomicBool::new(true);

/// `erts_madvise_discard_advice` (erl_alloc_util.c).
pub(super) static ERTS_MADVISE_DISCARD_ADVICE: AtomicI32 = AtomicI32::new(libc::MADV_FREE);

/// Links the carrier pool sentinels and stores the `+Mu` settings.
// Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_init), OTP-29.1.1.
pub(crate) fn erts_alcu_init(init: &AlcUInit) {
    cpool::erts_alcu_init_cpools();
    MAX_MSEG_CARRIERS.store(init.mmc, Ordering::Relaxed);
    SYS_ALLOC_CARRIER_SIZE.store(sacrr_unit_ceiling(init.ycs), Ordering::Relaxed);
    ALLOW_SYS_ALLOC_CARRIERS.store(init.sac, Ordering::Relaxed);
    ERTS_MADVISE_DISCARD_ADVICE.store(
        if init.madtn {
            libc::MADV_DONTNEED
        } else {
            libc::MADV_FREE
        },
        Ordering::Relaxed,
    );
}

/// `sys_alloc_carrier_size`, `max_mseg_carriers` and `allow_sys_alloc_carriers`, as
/// `erts_alcu_au_info_options` reports them.
// Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_au_info_options), OTP-29.1.1.
pub fn erts_alcu_au_info_options() -> AlcUInit {
    AlcUInit {
        ycs: SYS_ALLOC_CARRIER_SIZE.load(Ordering::Relaxed),
        mmc: MAX_MSEG_CARRIERS.load(Ordering::Relaxed),
        sac: ALLOW_SYS_ALLOC_CARRIERS.load(Ordering::Relaxed),
        madtn: ERTS_MADVISE_DISCARD_ADVICE.load(Ordering::Relaxed) == libc::MADV_DONTNEED,
    }
}

/// `ERTS_SACRR_UNIT_CEILING`.
fn sacrr_unit_ceiling(x: usize) -> usize {
    x.saturating_add(SACRR_UNIT_SZ - 1) & !(SACRR_UNIT_SZ - 1)
}

/// `SYS_ALLOC_CARRIER_CEILING`: `x` rounded up to `sys_alloc_carrier_size`.
// Port of erts/emulator/beam/erl_alloc_util.c (SYS_ALLOC_CARRIER_CEILING), OTP-29.1.1.
pub(super) fn sys_alloc_carrier_ceiling(x: usize) -> Result<usize, AllocError> {
    align_to_unit(x, SYS_ALLOC_CARRIER_SIZE.load(Ordering::Relaxed))
}

/// Carrier thresholds and growth options (byte quantities unless noted).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(C)]
pub struct AllocUtilOptions {
    /// Abandon carriers below this utilization, as a percent (`acul`).
    pub acul: usize,
    /// Maximum carriers kept in the shared pool (`acnl`).
    pub acnl: usize,
    /// Shared carrier pool group (`cp`).
    pub cpool: Option<char>,
    pub sbct: usize,
    pub asbcst: usize,
    pub rsbcst: usize,
    pub rsbcmt: usize,
    pub rmbcmt: usize,
    pub mmbcs: usize,
    pub mmsbc: usize,
    pub mmmbc: usize,
    pub lmbcs: usize,
    pub smbcs: usize,
    pub mbcgs: usize,
    /// Maximum free blocks inspected in a GoodFit bucket (`mbsd`).
    pub max_bucket_search: usize,
    /// Discard free blocks below this utilization, as a percent (`acful`).
    pub acful: usize,
    /// Minimum free block size retained in the pool (`acfml`).
    pub acfml: usize,
    /// Allocation origin tag mode (`0` = off, `1` = `true`, `2` = `code`; `Allctr_t.atags`).
    pub atags: u8,
    /// `ramv`: realloc always moves the block (`erts_alcu_realloc_mv_*`).
    pub ramv: bool,
}

impl Default for AllocUtilOptions {
    fn default() -> Self {
        Self {
            sbct: 512 * 1024,
            asbcst: 4_145_152,
            rsbcst: 50,
            rsbcmt: 80,
            rmbcmt: 50,
            mmbcs: 131_072,
            mmsbc: 256,
            mmmbc: usize::MAX,
            lmbcs: 5 * 1024 * 1024,
            smbcs: 256 * 1024,
            mbcgs: 10,
            max_bucket_search: 3,
            acul: 0,
            acful: 0,
            acnl: 0,
            acfml: 0,
            cpool: None,
            atags: 0,
            ramv: false,
        }
    }
}

/// The options `info_options` (erl_alloc_util.c) reports of one instance: the `Allctr_t`
/// fields `erts_alcu_start` set, and what the strategy's `allctr->info_options` adds.
// Port of erts/emulator/beam/erl_alloc_util.c (info_options), erl_goodfit_alloc.c,
// erl_bestfit_alloc.c, erl_afit_alloc.c and erl_ao_firstfit_alloc.c (info_options), OTP-29.1.1.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AlcuInfoOptions {
    /// `allctr->t`: `init->tspec`, the instance count of a thread-specific allocator, else 0.
    pub t: usize,
    pub ramv: bool,
    /// `allctr->atags != 0`.
    pub atags: bool,
    /// `allctr->sbc_threshold`.
    pub sbct: usize,
    /// `allctr->mseg_opt.abs_shrink_th`.
    pub asbcst: usize,
    /// `allctr->mseg_opt.rel_shrink_th`.
    pub rsbcst: usize,
    /// `allctr->sbc_move_threshold`.
    pub rsbcmt: usize,
    /// `allctr->mbc_move_threshold`.
    pub rmbcmt: usize,
    /// `allctr->main_carrier_size`.
    pub mmbcs: usize,
    /// `allctr->max_mseg_sbcs`.
    pub mmsbc: usize,
    /// `allctr->max_mseg_mbcs`.
    pub mmmbc: usize,
    /// `allctr->largest_mbc_size`.
    pub lmbcs: usize,
    /// `allctr->smallest_mbc_size`.
    pub smbcs: usize,
    /// `allctr->mbc_growth_stages`.
    pub mbcgs: usize,
    /// `allctr->cpool.util_limit`.
    pub acul: usize,
    /// `allctr->cpool.free_util_limit`.
    pub acful: usize,
    /// `allctr->cpool.in_pool_limit`.
    pub acnl: usize,
    /// `allctr->cpool.fblk_min_limit`.
    pub acfml: usize,
    /// `allctr->cpool.carrier_pool` as its `+M<S>cp` character; `None` is `undefined`.
    pub cp: Option<char>,
    /// `as` of the strategy's `info_options`.
    pub strategy: Strategy,
    /// `GFAllctr_t.max_blk_search`, which only goodfit reports (`mbsd`).
    pub mbsd: Option<usize>,
}
