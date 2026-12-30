//! Port of erts/emulator/beam/erl_alloc_util.c and erl_ao_firstfit_alloc.c, OTP-29.1.1.

use crate::mseg::{ERTS_MSEG_DEFAULT_OPT, ErtsMsegOpt};
use crate::raw::{CarrierRef, WordView};
use crate::typed::allocator_abort;
use std::cell::Cell;
use std::collections::HashSet as StdHashSet;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::{AtomicUsize, Ordering};

mod abandon;
mod alcu_test;
mod alloc;
mod aoff;
mod atag;
mod block_access;
mod block_cache;
mod blockscan;
mod carrier;
mod cpool;
mod discard;
mod free;
mod free_block;
mod free_pages;
mod goodfit;
mod info;
mod layout;
mod options;
mod realloc;
mod stats;
mod strategy;
mod tree;
mod validate;

use crate::ddq::{DdHead, DdTail};
pub use alcu_test::{erts_alcu_test, erts_aoffalc_test, erts_bfalc_test, erts_gfalc_test};
use aoff::aoff_creating_mbc;
pub use atag::{AM_SYSTEM_ATOM_INDEX, AlcuAtag, erts_alcu_enable_code_atags};
pub(crate) use atag::{set_alloc_tag, set_code_atags_enabled};
use block_cache::BlockCache;
pub(crate) use blockscan::BlockscanCursor;
pub use blockscan::{BLOCKSCAN_REDUCTIONS, BlockscanOp, CarrierInfoNode};
pub use cpool::CarrierPool;
pub(crate) use cpool::{CpoolStat, get_used_allctr_cpool, homecoming_carrier};
pub(crate) use cpool::{ERTS_ALC_COMMON_CPOOL_IX, ERTS_ALC_TEST_CPOOL_IX};
pub use free_pages::{ERTS_SSI_AUX_WORK_FREE_PAGES, FREE_PAGES_STEP, FreePagesLook};
use goodfit::{
    BucketMask, NO_OF_BKTS, bkt_min_sz, goodfit_bucket, goodfit_interval_d, update_last_aux_mbc,
};
pub(crate) use info::erts_alcu_foreign_size;
pub use info::{
    AllctrSize, AllocatorClassInfo, AllocatorInfo, BlockStats, CarrierPoolStats, StatValues,
};
use layout::{
    AOFF_FLAGS_WORD, AOFF_LEFT_WORD, AOFF_MBC_HEADER, AOFF_PARENT_WORD, AOFF_RIGHT_WORD,
    AOFF_ROOT_BYTE, BF_NEXT_WORD, CRR_NEXT_BYTE, CRR_PREV_BYTE, FREE, LAST, MBC_ABLK_OFFSET_MASK,
    MBC_FBLK_SZ_MASK, MBC_HEADER, MSEG_CARRIER, PREV_FREE, RED, SACRR_UNIT_MASK, SBC,
    SBC_BLK_HDR_FLG, SBC_HEADER, TREE_FLAGS_WORD, TREE_LEFT_WORD, TREE_NODE, TREE_PARENT_WORD,
    TREE_RIGHT_WORD, ablk_to_mbc, align_const, blk_to_sbc, set_carrier_hdr,
};
pub use layout::{
    CRR_ALCTR_FLG_HOMECOMING, CRR_ALCTR_FLG_IN_POOL, CRR_ALCTR_FLG_MASK, erts_ablk_to_mbc,
    erts_crr_allctr,
};
pub(crate) use layout::{
    CarrierLayout, DUMMY_CARRIER_SIZE, HIGH_BIT, MBC_ABLK_SZ_MASK, SBC_BLK_SZ_MASK, is_sbc_blk_hdr,
    used_block_from_payload,
};
pub(crate) use options::erts_alcu_init;
pub use options::{AlcUInit, AlcuInfoOptions, AllocUtilOptions, erts_alcu_au_info_options};
pub use stats::{AllocatorCallCounts, CallCounter, erts_alc_cc_giga_val, erts_alc_cc_val};
pub(crate) use stats::{CarriersStats, StatWord};
pub use strategy::Strategy;
use strategy::{aoff_blk_order, is_aoff, min_block_size};

/// Multiplicative hasher for the integer keys of the allocator model; SipHash dominated the hot path.
#[derive(Default)]
pub(crate) struct FastHasher(u64);

impl Hasher for FastHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.write_u64(u64::from(*byte));
        }
    }

    fn write_u64(&mut self, value: u64) {
        self.0 = (self.0.rotate_left(5) ^ value).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }

    fn write_usize(&mut self, value: usize) {
        self.write_u64(value as u64);
    }
}

pub(crate) type HashSet<K> = StdHashSet<K, BuildHasherDefault<FastHasher>>;

const WORD: usize = std::mem::size_of::<usize>();
const ALIGN: usize = UNIT_SZ;
/// `UNIT_SZ` (erl_alloc_util.h): `sizeof(Unit_t)`, the block size granule.
pub(crate) const UNIT_SZ: usize = 8;
/// Allocated block header size (`ABLK_HDR_SZ = offsetof(Block_t, u)` = 8 B on 64-bit).
/// Port of erts/emulator/beam/erl_alloc_util.c:202 (`ABLK_HDR_SZ`), OTP-29.1.1.
pub(crate) const BLOCK_HEADER: usize = WORD;
/// Allocation origin tag size (`sizeof(alcu_atag_t) == sizeof(UWord[2])` = 16 B on 64-bit).
/// Port of erts/emulator/beam/erl_alloc_util.c:169,213,816 (`BLK_ATAG_SZ`), OTP-29.1.1.
pub(crate) const ATAG_SIZE: usize = 2 * WORD;

/// `alloc_no - ERTS_ALC_A_MIN`: the slot of an allocator number in every statistics array.
#[inline(always)]
pub(crate) const fn stat_ix(alloc_no: usize) -> usize {
    debug_assert!(alloc_no >= crate::raw::ERTS_ALC_A_MIN && alloc_no <= crate::raw::ERTS_ALC_A_MAX);
    alloc_no - crate::raw::ERTS_ALC_A_MIN
}
/// `ERTS_ALC_A_COUNT`: the length of every per-allocator statistics array, `sys_alloc` through
/// `test_alloc`, indexed `alloc_no - ERTS_ALC_A_MIN`.
pub const ALLOCATOR_COUNT: usize = crate::raw::ERTS_ALC_A_COUNT;

/// `allctr->min_mbc_size`: `MIN_MBC_SZ` of every strategy (afit, gofit, bf, aoff).
// Port of erts/emulator/beam/erl_bestfit_alloc.c (MIN_MBC_SZ, erts_bfalc_start), OTP-29.1.1.
const MIN_MBC_SZ: usize = 16 * 1024;
const CPOOL_MAX_DISABLE_ABANDON: i32 = 1000;

/// Stable identifier for an allocated user block.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Allocation {
    id: u64,
    size: usize,
}

impl Allocation {
    pub(crate) fn from_parts(id: u64, size: usize) -> Self {
        Self { id, size }
    }

    pub(crate) fn from_payload(payload: *mut u64, size: usize) -> Self {
        // Port of erts/emulator/beam/erl_alloc_util.h:432 (ABLK_TO_MBC), OTP-29.1.1.
        Self {
            id: (payload as usize).wrapping_sub(BLOCK_HEADER) as u64,
            size,
        }
    }

    /// The block address (`Block_t *`): `UMEM2BLK` of the payload, which erl_alloc_util.c
    /// exports as `erts_alcu_test` op 0x005.
    pub fn id(self) -> u64 {
        self.id
    }

    /// Address of the payload: the block header address plus the header size (`BLK2UMEM`,
    /// `erts_alcu_test` op 0x006).
    pub fn payload_address(self) -> usize {
        self.id as usize + BLOCK_HEADER
    }

    /// Payload size in bytes as requested.
    pub(crate) fn size(self) -> usize {
        self.size
    }
}

/// Allocator-specific selection and free-index callbacks installed at startup.
type GetFreeBlock = fn(&mut AllctrState, usize, usize, usize) -> usize;
type UpdateFreeBlock = fn(&mut AllctrState, CarrierRef, usize, usize);

// Port of erts/emulator/beam/erl_ao_firstfit_alloc.h (AOFFSortOrder), OTP-29.1.1.
const FF_AGEFF: usize = 0;
const FF_AOFF: usize = 1;
const FF_AOBF: usize = 2;
const FF_BF: usize = 3;

const _: () = assert!(cfg!(target_endian = "little"));

/// Port of cpoll_init_carrier_limit and allctr_abandon_limit, erl_alloc_util.c, OTP-29.1.1.
fn percent_limit(size: usize, percent: usize) -> usize {
    let limit = size.wrapping_mul(percent);
    if limit > size {
        limit / 100
    } else {
        (size / 100) * percent
    }
}

/// `CarrierList_t`, erl_alloc_util.h, OTP-29.1.1: a doubly linked list of carriers through
/// their `crr->next` / `crr->prev` header words; 0 is NULL.
#[derive(Clone, Copy, Default)]
pub(crate) struct CarrierList {
    pub(crate) first: usize,
    last: usize,
}

/// One exclusive owner of a stable alloc_util instance: the `Allctr_t *` over its storage.
pub struct AllocUtil {
    allctr: &'static crate::raw::Allctr,
    access: AllctrAccess,
}

pub(crate) struct AllctrAccess(());

impl std::ops::Deref for AllocUtil {
    type Target = AllctrState;

    fn deref(&self) -> &AllctrState {
        self.allctr.state()
    }
}

/// Owner-only fields of an alloc_util instance. Its delayed-enqueue fields are shared.
///
/// Port of `erts/emulator/beam/erl_alloc_util.c` allocator state, OTP-29.1.1.
#[repr(C)]
pub struct AllctrState {
    /// `allctr->dd.q.head`: the dequeue side of the delayed-dealloc queue, only touched by the
    /// owner. It follows the padded `dd.q.tail` in the `Allctr_t`.
    pub(crate) ddq_head: DdHead,
    get_free_block: GetFreeBlock,
    link_free_block: UpdateFreeBlock,
    unlink_free_block: fn(&mut AllctrState, usize),
    block_cache: BlockCache,
    strategy: Strategy,
    /// `Allctr_t.min_block_size`, initialized by `erts_alcu_start`.
    min_block_size: usize,
    /// `allctr->cpool.pooled_tree`.
    pooled_tree: Cell<usize>,
    /// `allctr->cpool.dc_list`: empty carriers waiting for thread progress before release.
    dc_list: CarrierList,
    /// The call counters of `allctr->cpool.stat`.
    cpool_stat: CarrierPoolStats,
    /// `allctr->cpool.disable_abandon`, kept across allocator operations as in erts.
    disable_abandon: i32,
    /// Whether `check_abandon_carrier` can ever act: abandoning is enabled by the options, the
    /// instance is pool managed and the strategy is an aoff one. Fixed at creation, so a free
    /// on an instance without a carrier pool tests one byte next to the strategy.
    abandon: bool,
    /// `cpool.abandon_limit` of erl_alloc_util.c: `acul` percent of the multiblock carrier bytes.
    abandon_limit: usize,
    /// `allctr->main_carrier`: the address of the main multiblock carrier, 0 before it exists.
    main_carrier: usize,
    /// `allctr->mbc_header_size`: the strategy's carrier header (`sizeof(Carrier_t)` or
    /// `sizeof(AOFF_Carrier_t)`) unit-ceiled past the first block header; `erts_alc_test` op
    /// `0xf17` grows it by a user header.
    pub(crate) mbc_header_size: usize,
    /// `allctr->creating_mbc`: called with the `Allctr_t *` and the `Carrier_t *` once a new
    /// multiblock carrier is linked.
    pub(crate) creating_mbc: Option<MbcHook>,
    /// `allctr->destroying_mbc`: called before a multiblock carrier is released.
    pub(crate) destroying_mbc: Option<MbcHook>,
    /// `GFAllctr_t.last_aux_mbc_start` / `last_aux_mbc_end`: the last carrier that is not the
    /// main one, whose blocks `search_bucket` takes last.
    last_aux_mbc_start: usize,
    last_aux_mbc_end: usize,
    /// `mbc_root` of `AOFFAllctr_t` (erl_ao_firstfit_alloc.h) and `BFAllctr_t`
    /// (erl_bestfit_alloc.h): the free-block tree root; 0 is empty.
    pub free_root: Cell<usize>,
    aoff_carrier_root: Cell<usize>,
    /// `allctr->mbc_list` and `allctr->sbc_list`: every carrier of the instance, linked through
    /// its header.
    pub(crate) mbc_list: CarrierList,
    sbc_list: CarrierList,
    options: AllocUtilOptions,
    /// `allctr->calls`.
    calls: AllocatorCallCounts,
    allocation_type: &'static str,
    /// Zero-based index into `ALLOCATOR_NAMES` (`allctr->alloc_no - ERTS_ALC_A_TEMPORARY`);
    /// [`Self::stat_ix`] is its slot in the statistics arrays.
    alloc_ix: usize,
    /// Bucket list heads (`buckets` in erl_goodfit_alloc.c); 0 is an empty bucket.
    goodfit_heads: Vec<usize>,
    /// `GFAllctr_t.bucket_mask`: a bit per non-empty bucket.
    pub(crate) bucket_mask: BucketMask,
    /// `bkt_intrvl_d` of erl_goodfit_alloc.c, derived from `sbct`.
    goodfit_interval_d: usize,
    /// `AFAllctr_t.free_list` (erl_afit_alloc.h); 0 is empty.
    pub afit_head: usize,
    mseg_opt: ErtsMsegOpt,
    mseg_mmapper: Option<&'static crate::mmap::ErtsMemMapper>,
    /// `allctr->t`: `init->tspec` (`thr_spec + 1`, the instance count) on every instance of a
    /// thread-specific allocator, else 0.
    t: usize,
    /// `allctr->fix_shrink_scheduled`: the aux work timeout runs the fix shrink of this
    /// instance.
    pub(crate) fix_shrink_scheduled: bool,
    /// Whether the owner is due to look for free pages (`free_pages.rs`).
    free_pages: FreePages,
    /// Whether the look under way, or the last one, has an odd number.
    look_odd: bool,
    /// The carriers of `mbc_list` with a free block that a look has to see yet, linked through
    /// words of their own.
    look_list: CarrierList,
}

/// The state of `AllctrState::free_pages`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FreePages {
    /// An instance that is not a scheduler's, or whose strategy cannot walk one carrier.
    Never,
    /// Nothing asks for a look; one may be under way.
    Idle,
    /// A look is to start, also after the one under way.
    Scheduled,
}

impl AllocUtil {
    /// Creates an allocator instance with the requested OTP bestfit policy.
    /// Call after emulator allocator startup.
    /// Port of `erts_bfalc_start`, `erl_bestfit_alloc.c:184`, OTP-29.1.1.
    pub fn new(strategy: Strategy, options: AllocUtilOptions) -> Self {
        Self::new_for_type(strategy, options, "eheap_alloc")
    }

    /// Creates an instance whose stats are tagged with its OTP allocation type.
    /// Call after emulator allocator startup.
    pub fn new_for_type(
        strategy: Strategy,
        options: AllocUtilOptions,
        allocation_type: &'static str,
    ) -> Self {
        let storage = crate::raw::allctr_states_alloc(1, allocation_type);
        Self::new_for_instance(
            &mut { strategy },
            options,
            allocation_type,
            0,
            false,
            None,
            storage,
        )
    }

    /// `erts_alcu_start(allctr, init)` on the `Allctr_t` storage at `storage`.
    // Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_start), OTP-29.1.1.
    pub(crate) fn new_for_instance(
        strategy: &mut Strategy,
        options: AllocUtilOptions,
        allocation_type: &'static str,
        instance_index: usize,
        thread_safe: bool,
        cpool: Option<&'static CarrierPool>,
        storage: usize,
    ) -> Self {
        // erts_aoffalc_start writes the orders FF_CHAOS resolved to back into `aoffinit`, so
        // the instances started after this one run the same flavor.
        *strategy = strategy.aoffalc_start(instance_index);
        let strategy = *strategy;
        let state = AllctrState::new(strategy, options, allocation_type, cpool);
        // The invasive tests use the test pool even when test_alloc cannot abandon carriers.
        let cpool = if allocation_type == "test_alloc" {
            Some(CarrierPool::of(cpool::ERTS_ALC_TEST_CPOOL_IX))
        } else {
            cpool.filter(|_| state.cpool_enabled())
        };
        let allctr = crate::raw::allctr_init_at(
            storage,
            crate::raw::Allctr::new(
                instance_index,
                thread_safe,
                if strategy == Strategy::GoodFit {
                    gfalc_try_set_dyn_sbct
                } else {
                    try_set_dyn_sbct
                },
                &options,
                cpool,
                state,
            ),
        );
        let mut allocator = Self {
            allctr,
            access: AllctrAccess(()),
        };
        crate::ddq::init_dd_queue(&allctr.tail, &mut allocator.state_mut().ddq_head);
        allocator
    }

    /// Hands the instance over as its `Allctr_t *` (`erts_alc_test` op `0xf03`).
    pub(crate) fn into_raw(self) -> usize {
        std::ptr::from_ref(self.allctr).expose_provenance()
    }

    /// The owner handle of the `Allctr_t *` at `owner`: an instance [`AllocUtil::into_raw`]
    /// handed over (`erts_alc_test` op `0xf04`), or a `tspec->allctr[ix]` its user takes.
    pub(crate) fn from_raw(owner: usize) -> Self {
        Self {
            allctr: crate::raw::allctr(owner),
            access: AllctrAccess(()),
        }
    }

    pub(crate) fn state_mut(&mut self) -> &mut AllctrState {
        self.allctr.state_mut(&mut self.access)
    }

    /// Updates the single-block carrier threshold.
    pub fn try_set_dyn_sbct(&mut self, value: usize) -> bool {
        self.allctr.try_set_dyn_sbct(value)
    }

    /// Allocates a payload of `size` bytes.
    #[inline]
    pub fn alloc(&mut self, size: usize) -> Result<Allocation, AllocError> {
        self.state_mut().alloc(size)
    }

    /// Frees a live allocation and coalesces neighboring free blocks.
    #[inline]
    pub fn free(&mut self, allocation: Allocation) {
        self.state_mut().free(allocation);
    }

    /// Resizes a live allocation.
    pub fn realloc(
        &mut self,
        allocation: Allocation,
        size: usize,
    ) -> Result<Allocation, AllocError> {
        self.realloc_busy(allocation, size, &mut None)
    }

    /// Resizes a block whose pooled carrier may be claimed by the caller.
    pub(crate) fn realloc_busy(
        &mut self,
        allocation: Allocation,
        size: usize,
        busy: &mut Option<CarrierRef>,
    ) -> Result<Allocation, AllocError> {
        self.state_mut().realloc(allocation, size, busy)
    }

    /// Borrows an allocation's bytes for writing.
    pub fn allocation_bytes_mut(&mut self, allocation: Allocation) -> &mut [u8] {
        self.state_mut().allocation_bytes_mut(allocation)
    }

    /// Writes bytes into an allocation.
    pub fn write(
        &mut self,
        allocation: Allocation,
        offset: usize,
        bytes: &[u8],
    ) -> Result<(), AllocError> {
        self.state_mut().write(allocation, offset, bytes)
    }

    /// The main carrier step of `erts_alcu_start` (erl_alloc_util.h): creates
    /// `allctr->main_carrier`.
    // Port of `erts_alcu_start`, erl_alloc_util.c, OTP-29.1.1.
    pub fn initialize_main_carrier(&mut self) {
        let allctr = self.allctr;
        let state = self.state_mut();
        if state.options.mmbcs != 0 {
            state.cpool_alloc_block();
            let crr = state
                .add_mbc(0, true)
                .unwrap_or_else(|_| allctr.abort_main_carrier_start(state.allocation_type));
            let first = crr.first_blk(state.mbc_header_size());
            state.link_free_in(crr, first, crr.load(first) & MBC_FBLK_SZ_MASK);
        }
    }

    /// `allctr->t = init->tspec` and, for a thread-specific instance, `mseg_opt.sched_spec`.
    // Port of erl_alloc_util.c (erts_alcu_start: t, mseg_opt.sched_spec), OTP-29.1.1.
    pub(crate) fn set_tspec(&mut self, tspec: usize) {
        let state = self.state_mut();
        state.t = tspec;
        state.mseg_opt.sched_spec = tspec != 0;
    }

    /// Lets the scheduler that owns this instance keep recently freed blocks at hand.
    pub(crate) fn enable_block_cache(&mut self) {
        self.state_mut().enable_block_cache();
    }

    /// Stop a standalone allocator on its owning thread.
    // Port of erl_alloc_util.c (erts_alcu_stop), OTP-29.1.1.
    pub fn stop(&mut self) {
        self.state_mut().stop();
    }

    /// `allctr->ramv`.
    #[inline(always)]
    pub(crate) fn ramv(&self) -> bool {
        self.allctr.state().options.ramv
    }

    /// `allctr->atags`: `0` = off, `1` = `true`, `2` = `code`.
    #[inline(always)]
    pub(crate) fn atags(&self) -> u8 {
        self.allctr.state().options.atags
    }
}

// Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_try_set_dyn_param, adjust_sbct), OTP-29.1.1.
fn try_set_dyn_sbct(threshold: &AtomicUsize, value: usize) -> bool {
    const MIN_DYN_SBCT: usize = 4000;
    if value < MIN_DYN_SBCT {
        return false;
    }
    threshold.store(value, Ordering::Relaxed);
    true
}

// Port of erts/emulator/beam/erl_goodfit_alloc.c (gfalc_try_set_dyn_param), OTP-29.1.1.
fn gfalc_try_set_dyn_sbct(_: &AtomicUsize, _: usize) -> bool {
    // Changing the threshold would require rearranging the existing buckets.
    false
}

impl AllctrState {
    /// The `Allctr_t *` of the instance, as `erts_alcu_test` and `erts_aoffalc_test` take it.
    #[inline(always)]
    pub fn owner_address(&self) -> usize {
        crate::raw::Allctr::from_state(self)
    }

    /// `allctr->ix`.
    #[inline(always)]
    pub(crate) fn instance_index(&self) -> usize {
        crate::raw::allctr_delayed(self.owner_address()).0
    }

    /// `&allctr->dd.q.tail`, the enqueue side other threads share.
    #[inline(always)]
    pub(crate) fn dd_tail(&self) -> &'static DdTail {
        crate::raw::allctr_delayed(self.owner_address()).1
    }

    #[inline(always)]
    pub(crate) fn mbc_header_size(&self) -> usize {
        self.mbc_header_size
    }

    fn new(
        strategy: Strategy,
        mut options: AllocUtilOptions,
        allocation_type: &'static str,
        cpool: Option<&'static CarrierPool>,
    ) -> Self {
        // Port of the `!init->ts && init->acul && init->acnl && init->cp >= 0` test of
        // erts_alcu_start, erl_alloc_util.c, OTP-29.1.1: the caller passes a pool only to the
        // instances created with `ts = 0`; the pool needs the aoff carrier tree.
        let enabled = options.acul != 0
            && options.acnl != 0
            && options.cpool.is_some()
            && cpool.is_some()
            && is_aoff(strategy);
        if !enabled {
            options.acul = 0;
            options.acful = 0;
            options.acnl = 0;
            options.acfml = 0;
            options.cpool = None;
        }
        // Port of erts_aoffalc_start and erts_afalc_start, OTP-29.1.1.
        let (get_free_block, link_free_block, unlink_free_block): (
            GetFreeBlock,
            UpdateFreeBlock,
            fn(&mut AllctrState, usize),
        ) = if strategy == Strategy::Afit {
            (
                Self::afit_get_free_block,
                Self::afit_link_free_block,
                Self::afit_unlink_free_block,
            )
        } else if is_aoff(strategy) {
            (
                Self::aoff_get_free_block,
                Self::aoff_link_free_block,
                Self::aoff_unlink_free_block,
            )
        } else {
            (
                Self::get_non_aoff_free_block,
                Self::link_non_aoff_free_block,
                Self::unlink_non_aoff_free_block,
            )
        };
        Self {
            ddq_head: DdHead::default(),
            get_free_block,
            link_free_block,
            unlink_free_block,
            block_cache: BlockCache::OFF,
            strategy,
            min_block_size: min_block_size(strategy),
            options,
            allocation_type,
            alloc_ix: crate::typed::ALLOCATOR_NAMES
                .iter()
                .position(|&name| name == allocation_type)
                .unwrap_or(crate::typed::ALLOCATOR_NAMES.len() - 1),
            // Port of erts_alcu_start, erl_alloc_util.c, OTP-29.1.1 (64-bit: no
            // MBC_SZ_MAX_LIMIT cap).
            abandon: enabled,
            pooled_tree: Cell::new(0),
            dc_list: CarrierList::default(),
            cpool_stat: CarrierPoolStats::default(),
            disable_abandon: 0,
            abandon_limit: 0,
            mbc_list: CarrierList::default(),
            sbc_list: CarrierList::default(),
            main_carrier: 0,
            // Port of erts_gfalc_start, erts_bfalc_start, erts_afalc_start, erts_aoffalc_start
            // (`mbc_header_size`, `creating_mbc`, `destroying_mbc`) and erts_alcu_start
            // (`UNIT_CEILING(mbc_header_size + ABLK_HDR_SZ) - ABLK_HDR_SZ`), OTP-29.1.1.
            mbc_header_size: align_const(
                if is_aoff(strategy) {
                    AOFF_MBC_HEADER
                } else {
                    MBC_HEADER
                } + BLOCK_HEADER,
            ) - BLOCK_HEADER,
            creating_mbc: match strategy {
                Strategy::GoodFit => Some(update_last_aux_mbc),
                Strategy::Aoff
                | Strategy::AoffCbf
                | Strategy::AoffCaobf
                | Strategy::AgeffCaoff
                | Strategy::AgeffCbf
                | Strategy::AgeffCaobf => Some(aoff_creating_mbc),
                Strategy::BestFit | Strategy::AddressOrderBestFit | Strategy::Afit => None,
                Strategy::ChaosFf => unreachable!("erts_aoffalc_start resolves FF_CHAOS"),
            },
            // `aoff_destroying_mbc` is a DEBUG-build check only.
            destroying_mbc: (strategy == Strategy::GoodFit)
                .then_some(update_last_aux_mbc as MbcHook),
            last_aux_mbc_start: 0,
            last_aux_mbc_end: 0,
            free_root: Cell::new(0),
            aoff_carrier_root: Cell::new(0),
            goodfit_heads: vec![0; NO_OF_BKTS],
            bucket_mask: BucketMask::default(),
            goodfit_interval_d: goodfit_interval_d(options.sbct),
            afit_head: 0,
            calls: AllocatorCallCounts::default(),
            // `allctr->mseg_opt`: `erts_mseg_default_opt` with `init->asbcst`/`rsbcst`;
            // `abs_shrink_th` capped at `~0/100` (erts_alcu_start).
            mseg_opt: ErtsMsegOpt {
                abs_shrink_th: options.asbcst.min(usize::MAX / 100),
                rel_shrink_th: options.rsbcst,
                ..ERTS_MSEG_DEFAULT_OPT
            },
            // Port of set_default_literal_alloc_opts and erts_alcu_start,
            // erl_alloc.c and erl_alloc_util.c, OTP-29.1.1.
            mseg_mmapper: (allocation_type == "literal_alloc")
                .then_some(&crate::mmap::ERTS_LITERAL_MMAPPER),
            t: 0,
            fix_shrink_scheduled: false,
            free_pages: if enabled {
                FreePages::Idle
            } else {
                FreePages::Never
            },
            look_odd: false,
            look_list: CarrierList::default(),
        }
    }

    /// `blocks[allctr->alloc_no].curr.size` of the SBC (`sbc`) or MBC class.
    #[inline(always)]
    fn blocks_size_current(&self, sbc: bool) -> usize {
        self.cstats(sbc).blocks_curr_size(self.alloc_no())
    }

    /// `allctr->mbcs` (`sbc == false`) or `allctr->sbcs`.
    #[inline(always)]
    fn cstats(&self, sbc: bool) -> &'static CarriersStats {
        crate::raw::allctr_cstats(self.owner_address(), sbc)
    }

    #[inline(always)]
    fn sbct(&self) -> usize {
        crate::raw::allctr_sbct(self.owner_address())
    }

    /// [`Self::foreign_size`] of the instance's own allocator number.
    // Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_current_size), OTP-29.1.1.
    #[inline]
    pub fn current_size(&self) -> AllctrSize {
        erts_alcu_foreign_size(self.owner_address(), self.alloc_no())
    }

    /// The allocator name the instance was started as.
    #[inline]
    pub(crate) fn allocation_type(&self) -> &'static str {
        self.allocation_type
    }

    /// `allctr->alloc_no` as an index of [`crate::typed::ALLOCATOR_NAMES`].
    #[inline(always)]
    pub fn alloc_ix(&self) -> usize {
        self.alloc_ix
    }

    /// `allctr->alloc_no - ERTS_ALC_A_MIN`: the allocator's slot in the statistics arrays
    /// (`AllocatorClassInfo::blocks`, `CarrierInfoNode::alloc_count`).
    #[inline(always)]
    pub fn stat_ix(&self) -> usize {
        stat_ix(self.alloc_no())
    }

    /// `allctr->alloc_no`: the `ERTS_ALC_A_*` number of the allocator.
    #[inline(always)]
    pub(crate) fn alloc_no(&self) -> usize {
        self.alloc_ix + crate::allocator::ERTS_ALC_A_TEMPORARY
    }

    /// Number of allocated blocks of every type, multiblock and single-block carriers together.
    pub fn block_count(&self) -> usize {
        [false, true]
            .into_iter()
            .flat_map(|sbc| {
                let cs = self.cstats(sbc);
                (0..ALLOCATOR_COUNT).map(move |ix| cs.blocks_curr(ix).no)
            })
            .sum()
    }
}

impl AllctrState {
    // Port of erl_alloc_util.c (erts_alcu_stop, destroy_carrier), OTP-29.1.1.
    fn stop(&mut self) {
        assert_eq!(
            self.dc_list.first, 0,
            "drain retired carriers on their owner before stopping"
        );
        self.flush_block_cache();
        while self.sbc_list.first != 0 {
            let crr = Self::crr_unlinked(self.sbc_list.first);
            self.free_sbc(crr, crr.start() + SBC_HEADER);
        }
        while self.mbc_list.first != 0 {
            let crr = Self::crr_unlinked(self.mbc_list.first);
            self.destroy_mbc(crr, None);
        }
    }
}

/// Failure reported by fallible allocation or a checked payload range.
#[derive(Debug)]
pub enum AllocError {
    NoSpace,
    OutOfBounds,
    Overflow,
}
impl std::fmt::Display for AllocError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for AllocError {}
/// `blk_order` (`enum AOFFSortOrder`: FF_AOFF 1, FF_AOBF 2, FF_BF 3) an aoff strategy starts
/// with. Port of erts_aoffalc_start, erl_ao_firstfit_alloc.c, OTP-29.1.1.
/// `get_birth_time`: the OS monotonic time a new aoff carrier is stamped with.
// Port of erts/emulator/beam/erl_ao_firstfit_alloc.c (get_birth_time), OTP-29.1.1.
#[inline]
fn get_birth_time() -> usize {
    arinsal_erts_process::raw::sys_time::erts_os_monotonic_time() as usize
}

/// `allctr->creating_mbc` / `allctr->destroying_mbc`: `void (*)(Allctr_t *, Carrier_t *)`.
pub(crate) type MbcHook = extern "C" fn(usize, usize);
fn align_up(n: usize) -> Result<usize, AllocError> {
    n.checked_add(ALIGN - 1)
        .map(|v| v & !(ALIGN - 1))
        .ok_or(AllocError::Overflow)
}
fn align_to_unit(n: usize, unit: usize) -> Result<usize, AllocError> {
    n.checked_add(unit - 1)
        .map(|v| v & !(unit - 1))
        .ok_or(AllocError::Overflow)
}
// Port of erts/emulator/beam/erl_alloc_util.c:213-218 (`BLK_ATAG_SZ`, `UMEMSZ2BLKSZ`), OTP-29.1.1.
fn block_size(n: usize, min_block_size: usize, atags: u8) -> usize {
    // The block header size limit leaves room for both the overhead and rounding.
    debug_assert!(n <= SBC_BLK_SZ_MASK);
    let overhead = BLOCK_HEADER + if atags != 0 { ATAG_SIZE } else { 0 };
    ((overhead + n + (UNIT_SZ - 1)) & !(UNIT_SZ - 1)).max(min_block_size)
}
