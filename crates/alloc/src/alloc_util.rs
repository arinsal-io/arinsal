//! Port of erts/emulator/beam/erl_alloc_util.c and erl_ao_firstfit_alloc.c, OTP-29.1.1.
//! `tn` turns an intrusive allocator tree link into its node pointer.

use crate::mmap::{
    ERTS_MMAPFLG_SUPERALIGNED, ERTS_MMAPFLG_SUPERCARRIER_ONLY, erts_mmap, erts_mremap, erts_munmap,
};
use crate::mseg::{
    ERTS_MSEG_DEFAULT_OPT, ERTS_MSEG_FLG_2POW, ERTS_MSEG_FLG_NONE, ErtsMsegOpt,
    erts_mseg_alloc_opt, erts_mseg_dealloc_opt, erts_mseg_realloc_opt,
};
use crate::raw::{
    CarrierRef, NODE_WORDS, NodeRef, WordView, erts_sys_aligned_alloc, erts_sys_aligned_free,
    erts_sys_aligned_realloc, erts_sys_alloc, erts_sys_free, erts_sys_realloc, page_size,
};
use crate::typed::allocator_abort;
use std::cell::Cell;
use std::collections::HashSet as StdHashSet;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::{AtomicUsize, Ordering};

mod alcu_test;
mod alloc;
mod atag;
mod block_access;
mod block_cache;
mod blockscan;
mod cpool;
mod free;
mod free_pages;
mod info;
mod layout;
mod options;
mod stats;
mod strategy;

use crate::ddq::{DdHead, DdTail};
pub use alcu_test::{erts_alcu_test, erts_aoffalc_test, erts_bfalc_test, erts_gfalc_test};
use block_cache::BlockCache;
pub use cpool::CarrierPool;
pub(crate) use cpool::{CpoolStat, get_used_allctr_cpool, homecoming_carrier};
pub(crate) use cpool::{ERTS_ALC_COMMON_CPOOL_IX, ERTS_ALC_TEST_CPOOL_IX};
use cpool::{carrier_list_link, carrier_list_unlink};
//@PUSES
pub use atag::{AM_SYSTEM_ATOM_INDEX, AlcuAtag, erts_alcu_enable_code_atags};
pub(crate) use atag::{set_alloc_tag, set_code_atags_enabled};
pub(crate) use blockscan::BlockscanCursor;
pub use blockscan::{BLOCKSCAN_REDUCTIONS, BlockscanOp, CarrierInfoNode};
pub(crate) use info::erts_alcu_foreign_size;
pub use info::{
    AllctrSize, AllocatorClassInfo, AllocatorInfo, BlockStats, CarrierPoolStats, StatValues,
};
use layout::{
    AOFF_BLK_ORDER_WORD, AOFF_FLAGS_WORD, AOFF_LEFT_WORD, AOFF_MBC_HEADER, AOFF_PARENT_WORD,
    AOFF_RIGHT_WORD, AOFF_ROOT_BYTE, BF_NEXT_WORD, CARRIER_ALLCTR_WORD, CRR_NEXT_BYTE,
    CRR_PREV_BYTE, CarrierPoolLayout, FOOTER, FREE, LAST, LIST_NEXT_WORD, LIST_NODE_SIZE,
    LIST_PREV_WORD, MBC_ABLK_OFFSET_MASK, MBC_FBLK_SZ_MASK, MBC_HEADER, MBC_SZ_MAX_LIMIT,
    MSEG_CARRIER, PREV_FREE, RED, SACRR_UNIT_MASK, SACRR_UNIT_SZ, SBC, SBC_BLK_HDR_FLG, SBC_HEADER,
    TREE_FLAGS_WORD, TREE_LEFT_WORD, TREE_NODE, TREE_PARENT_WORD, TREE_RIGHT_WORD, ablk_to_mbc,
    align_const, blk_to_sbc, crr_allctr_word, get_used_allctr, mbc_ablk_hdr, set_carrier_hdr,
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
use options::{
    ALLOW_SYS_ALLOC_CARRIERS, ERTS_MADVISE_DISCARD_ADVICE, MAX_MSEG_CARRIERS,
    sys_alloc_carrier_ceiling,
};
pub use options::{AlcUInit, AlcuInfoOptions, AllocUtilOptions, erts_alcu_au_info_options};
pub use stats::{AllocatorCallCounts, CallCounter, erts_alc_cc_giga_val, erts_alc_cc_val};
pub(crate) use stats::{CarriersStats, StatWord};
use stats::{ERTS_CRR_ALLOC_MSEG, inc_cc};
pub use strategy::Strategy;
use strategy::{aoff_blk_order, aoff_crr_order, is_aoff, min_block_size};
//@PUSES_END
pub use free_pages::ERTS_SSI_AUX_WORK_FREE_PAGES;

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

#[cfg(debug_assertions)]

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

/// A free-block tree node (aoff red-black tree or bestfit tree) with the strategy's field layout:
/// `A` selects the aoff layout, where `flags` and `max_sz` share a word as two 32-bit halves.
/// Port of `AOFF_RBTree_t`/`RBTree_t`, erl_ao_firstfit_alloc.c and erl_bestfit_alloc.c.
#[derive(Clone, Copy)]
struct TNode<const A: bool> {
    raw: NodeRef,
}

impl<const A: bool> TNode<A> {
    const PARENT: usize = if A {
        AOFF_PARENT_WORD
    } else {
        TREE_PARENT_WORD
    };
    const LEFT: usize = if A { AOFF_LEFT_WORD } else { TREE_LEFT_WORD };
    const RIGHT: usize = if A { AOFF_RIGHT_WORD } else { TREE_RIGHT_WORD };
    const FLAGS: usize = if A { AOFF_FLAGS_WORD } else { TREE_FLAGS_WORD };

    #[inline(always)]
    fn key(self) -> usize {
        self.raw.key()
    }
    #[inline(always)]
    fn parent(self) -> usize {
        self.raw.word(Self::PARENT)
    }
    #[inline(always)]
    fn left(self) -> usize {
        self.raw.word(Self::LEFT)
    }
    #[inline(always)]
    fn right(self) -> usize {
        self.raw.word(Self::RIGHT)
    }
    #[inline(always)]
    fn set_parent(self, value: usize) {
        self.raw.set_word(Self::PARENT, value)
    }
    #[inline(always)]
    fn set_left(self, value: usize) {
        self.raw.set_word(Self::LEFT, value)
    }
    #[inline(always)]
    fn set_right(self, value: usize) {
        self.raw.set_word(Self::RIGHT, value)
    }
    #[inline(always)]
    fn flags(self) -> usize {
        if A {
            self.raw.load::<u32>(Self::FLAGS * WORD) as usize
        } else {
            self.raw.word(Self::FLAGS)
        }
    }
    /// Sets the color/node bits; the aoff `max_sz` in the upper half is kept.
    #[inline(always)]
    fn set_flags(self, value: usize) {
        if A {
            self.raw.store::<u32>(Self::FLAGS * WORD, value as u32);
        } else {
            self.raw.set_word(Self::FLAGS, value);
        }
    }
    #[inline(always)]
    fn is_red(self) -> bool {
        self.flags() & RED != 0
    }
    /// SET_RED of erl_ao_firstfit_alloc.c.
    #[inline(always)]
    fn set_red(self) {
        self.set_flags(self.flags() | RED);
    }
    /// SET_BLACK of erl_ao_firstfit_alloc.c.
    #[inline(always)]
    fn set_black(self) {
        self.set_flags(self.flags() & !RED);
    }
    #[inline(always)]
    fn size(self) -> usize {
        self.raw.word(0) & MBC_FBLK_SZ_MASK
    }
    #[inline(always)]
    fn max(self) -> usize {
        self.raw.load::<u32>(AOFF_FLAGS_WORD * WORD + 4) as usize
    }
    #[inline(always)]
    fn set_max(self, max_size: usize) {
        self.raw
            .store::<u32>(AOFF_FLAGS_WORD * WORD + 4, max_size as u32);
    }
    #[inline(always)]
    fn next(self) -> usize {
        self.raw.word(BF_NEXT_WORD)
    }
    #[inline(always)]
    fn set_next(self, value: usize) {
        self.raw.set_word(BF_NEXT_WORD, value)
    }
}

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

/// Intrusive GoodFit bucket or AFit free list whose links live in the free blocks.
#[derive(Clone, Copy)]
enum FreeListId {
    Bucket(usize),
    Afit,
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
}

/// The state of `AllctrState::free_pages`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FreePages {
    /// An instance that is not a scheduler's, or whose strategy cannot walk one carrier.
    Never,
    Idle,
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

    /// Port of aoff_largest_fblk_in_mbc, erl_ao_firstfit_alloc.c, OTP-29.1.1: the carrier tree
    /// node holds the largest free block size of its carrier.
    #[inline(always)]
    fn aoff_largest_fblk_in_mbc(&self, crr: CarrierRef) -> usize {
        self.tn::<true>(crr.aoff_tree_node()).size()
    }

    /// Port of check_abandon_carrier, erl_alloc_util.c, OTP-29.1.1: decided from counters only.
    #[inline(always)]
    fn check_abandon_carrier(&mut self, crr: CarrierRef) {
        if self.disable_abandon != 0 {
            return;
        }
        let abandon = self.abandon_decision(crr);
        if abandon {
            self.flush_block_cache();
            self.abandon_carrier(crr);
        }
    }

    /// Port of `alloc_block`, erl_alloc_util.c, OTP-29.1.1: carrier allocation starts with
    /// abandonment disabled until later block operations drain the counter.
    #[inline(always)]
    fn cpool_alloc_block(&mut self) {
        self.disable_abandon = CPOOL_MAX_DISABLE_ABANDON;
    }

    /// Port of ERTS_ALC_CPOOL_ALLOC_OP, erl_alloc_util.c, OTP-29.1.1.
    #[inline(always)]
    fn cpool_alloc_op(&mut self) {
        if self.disable_abandon < CPOOL_MAX_DISABLE_ABANDON {
            self.disable_abandon = (self.disable_abandon + 8).min(CPOOL_MAX_DISABLE_ABANDON);
        }
    }

    /// Port of ERTS_ALC_CPOOL_FREE_OP, erl_alloc_util.c, OTP-29.1.1.
    #[inline(always)]
    fn cpool_free_op(&mut self) {
        if self.disable_abandon != 0 {
            self.disable_abandon = (self.disable_abandon - 10).max(0);
        }
    }

    /// Port of ERTS_ALC_CPOOL_REALLOC_OP, erl_alloc_util.c, OTP-29.1.1.
    #[inline(always)]
    fn cpool_realloc_op(&mut self) {
        if self.disable_abandon != 0 {
            self.disable_abandon = (self.disable_abandon - 2).max(0);
        }
    }

    // Port of erl_alloc_util.c (carrier_mem_discard_free_blocks), OTP-29.1.1.
    fn discard_free_blocks(&self, crr: CarrierRef) {
        if crr.blocks_size() > crr.discard_limit() {
            return;
        }
        let mut block = self.rightmost_free_block(crr.aoff_root().get());
        for _ in 0..100 {
            if block == 0 {
                break;
            }
            let header = crr.load(block);
            debug_assert_ne!(header & FREE, 0);
            self.mem_discard_start(block, header & MBC_FBLK_SZ_MASK)
                .finish();
            block = self.aoff_next_fblk_in_mbc(block);
        }
    }

    // Port of erl_ao_firstfit_alloc.c (aoff_first_fblk_in_mbc, aoff_next_fblk_in_mbc), OTP-29.1.1.
    fn rightmost_free_block(&self, mut block: usize) -> usize {
        while block != 0 {
            let right = self.tn::<true>(block).right();
            if right == 0 {
                break;
            }
            block = right;
        }
        block
    }

    // Port of erl_ao_firstfit_alloc.c (aoff_next_fblk_in_mbc), OTP-29.1.1.
    fn aoff_next_fblk_in_mbc(&self, mut block: usize) -> usize {
        let node = self.tn::<true>(block);
        if node.left() != 0 {
            return self.rightmost_free_block(node.left());
        }
        let mut parent = node.parent();
        while parent != 0 {
            let node = self.tn::<true>(parent);
            if node.right() == block {
                return parent;
            }
            debug_assert_eq!(node.left(), block);
            block = parent;
            parent = node.parent();
        }
        0
    }

    // Port of erl_alloc_util.c (mem_discard_start), OTP-29.1.1.
    fn mem_discard_start(&self, block: usize, size: usize) -> MemDiscardRegion {
        let minimum = self.min_block_size;
        debug_assert!(size >= minimum);
        MemDiscardRegion {
            start: block + minimum,
            size: size.saturating_sub(minimum + FOOTER),
        }
    }

    // Port of erl_alloc_util.c (mem_discard_coalesce), OTP-29.1.1.
    fn mem_discard_coalesce(&self, neighbor: usize, size: usize, region: &mut MemDiscardRegion) {
        let page = page_size();
        if region.start >= neighbor {
            let start_page = (region.start - page) & !(page - 1);
            if start_page >= neighbor + self.min_block_size {
                region.size += region.start - start_page - FOOTER;
                region.start = start_page;
            }
        } else {
            let end = region.start + region.size;
            let end_page = (end + page) & !(page - 1);
            if end_page < neighbor + size - FOOTER {
                region.size += end_page - end;
            }
        }
    }

    /// Resizes a block in the branch order of `do_erts_alcu_realloc`, then returns the resized
    /// payload address encoded by its block header.
    // Port of erts/emulator/beam/erl_alloc_util.c (`do_erts_alcu_realloc`), OTP-29.1.1.
    pub(crate) fn realloc(
        &mut self,
        allocation: Allocation,
        size: usize,
        busy: &mut Option<CarrierRef>,
    ) -> Result<Allocation, AllocError> {
        if size > SBC_BLK_SZ_MASK {
            return Err(AllocError::Overflow);
        }
        inc_cc(&mut self.calls.realloc);
        let blk = allocation.id as usize;
        let header = WordView::new(blk as *mut u64, 1)
            .read_word(0)
            .unwrap_or_else(|| allocator_abort("Missing allocated block header"))
            as usize;
        let sbc = is_sbc_blk_hdr(header);

        if size < self.sbct() {
            if !sbc {
                return self
                    .mbc_realloc(blk, header, size, busy)
                    .map(|resized| Allocation {
                        id: resized as u64,
                        size,
                    });
            }

            let old_block_size = header & SBC_BLK_SZ_MASK;
            if old_block_size == 0 {
                allocator_abort("Invalid allocated SBC block size");
            }
            let crr = self.crr(blk_to_sbc(blk));
            let new_block_size = block_size(size, self.min_block_size, self.options.atags);
            let used_size = SBC_HEADER
                .checked_add(BLOCK_HEADER)
                .and_then(|used| used.checked_add(size))
                .ok_or(AllocError::Overflow)?;
            let carrier_unit = if crr.is_mseg() {
                SACRR_UNIT_SZ.max(page_size())
            } else {
                page_size()
            };
            let new_carrier_size = align_to_unit(used_size, carrier_unit)?;
            let free_space = new_carrier_size - used_size;
            let (free_space, carrier_size) = if free_space < usize::MAX / 100 {
                (free_space, new_carrier_size)
            } else {
                let carrier_size = new_carrier_size >> 7;
                if carrier_size == 0 {
                    (free_space, new_carrier_size)
                } else {
                    (free_space >> 7, carrier_size)
                }
            };

            if (free_space as u128) * 100 >= (self.options.rsbcmt as u128) * carrier_size as u128 {
                let new_blk = self.alloc_mbc_blk(new_block_size)?;
                let (new_crr, _) = self.live_block(new_blk);
                self.copy_payload(
                    crr,
                    blk,
                    new_crr,
                    new_blk,
                    size.min(old_block_size - BLOCK_HEADER),
                );
                self.block_removed(true, old_block_size);
                self.remove_carrier(crr);
                return Ok(Allocation {
                    id: new_blk as u64,
                    size,
                });
            }

            return self
                .resize_sbc(crr, old_block_size, new_block_size)
                .map(|resized| Allocation {
                    id: resized as u64,
                    size,
                });
        }

        let new_block_size = block_size(size, self.min_block_size, self.options.atags);
        if sbc {
            let old_block_size = header & SBC_BLK_SZ_MASK;
            if old_block_size == 0 {
                allocator_abort("Invalid allocated SBC block size");
            }
            let crr = self.crr(blk_to_sbc(blk));
            return self
                .resize_sbc(crr, old_block_size, new_block_size)
                .map(|resized| Allocation {
                    id: resized as u64,
                    size,
                });
        }

        let old_block_size = header & MBC_ABLK_SZ_MASK;
        if header & FREE != 0 || old_block_size == 0 {
            allocator_abort("Invalid allocated MBC block header");
        }
        let crr = self.crr(ablk_to_mbc(blk, header));
        let new_blk = self.alloc_sbc(new_block_size)?;
        let new_crr = self.crr(blk_to_sbc(new_blk));
        self.copy_payload(
            crr,
            blk,
            new_crr,
            new_blk,
            size.min(old_block_size - BLOCK_HEADER),
        );
        let busy_carrier = busy.is_some();
        self.mbc_free(crr, blk, self.alloc_no(), busy_carrier.then_some(busy));
        Ok(Allocation {
            id: new_blk as u64,
            size,
        })
    }

    /// Reallocates an MBC block in OTP's shrink, adjacent-grow, then move order.
    // Port of erts/emulator/beam/erl_alloc_util.c (`mbc_realloc`), OTP-29.1.1.
    fn mbc_realloc(
        &mut self,
        blk: usize,
        header: usize,
        size: usize,
        busy: &mut Option<CarrierRef>,
    ) -> Result<usize, AllocError> {
        let old_block_size = header & MBC_ABLK_SZ_MASK;
        if header & FREE != 0 || old_block_size == 0 {
            allocator_abort("Invalid allocated MBC block header");
        }
        let crr = self.crr(ablk_to_mbc(blk, header));
        let block_size = block_size(size, self.min_block_size, self.options.atags);
        if busy.is_some() {
            // A pooled carrier cannot be used for the new block while it is BUSY.
            let new_blk = self.alloc_mbc_blk(block_size)?;
            let (new_crr, _) = self.live_block(new_blk);
            self.copy_payload(
                crr,
                blk,
                new_crr,
                new_blk,
                size.min(old_block_size - BLOCK_HEADER),
            );
            self.mbc_free(crr, blk, self.alloc_no(), Some(busy));
            return Ok(new_blk);
        }
        let is_last = header & LAST != 0;
        let prev_free = header & PREV_FREE;
        if old_block_size == block_size {
            return Ok(blk);
        }
        let old_next = blk + old_block_size;
        let min_size = self.min_block_size;

        let (new_blk, candidate) = 'select_block: {
            if block_size < old_block_size {
                let diff = old_block_size - block_size;
                let (diff_value, old_size_value) = if diff >= usize::MAX / 100 {
                    (diff >> 7, old_block_size >> 7)
                } else {
                    (diff, old_block_size)
                };
                if 100 * diff_value > self.options.rmbcmt * old_size_value {
                    let candidate = if prev_free == 0 {
                        blk
                    } else {
                        self.previous_block(crr, blk)
                    };
                    let mut candidate_size = old_next - candidate;
                    if !is_last {
                        let next_header = crr.load(old_next);
                        if next_header & FREE != 0 {
                            candidate_size += next_header & MBC_FBLK_SZ_MASK;
                        }
                    }
                    let new_blk =
                        (self.get_free_block)(self, block_size, candidate, candidate_size);
                    if new_blk != 0 || candidate != blk {
                        break 'select_block (new_blk, candidate);
                    }
                }

                if diff < min_size && (is_last || crr.load(old_next) & FREE == 0) {
                    return Ok(blk);
                }

                crr.store(blk, mbc_ablk_hdr(blk, crr.start(), block_size, prev_free));
                let tail = blk + block_size;
                self.cpool_realloc_op();
                self.stat_mbc_blk_free(crr, self.alloc_no(), false, old_block_size);
                self.stat_mbc_blk_alloc(crr, block_size);

                let mut tail_size = diff;
                let mut last = header & LAST;
                if !is_last {
                    let next_header = crr.load(old_next);
                    if next_header & FREE != 0 {
                        tail_size += next_header & MBC_FBLK_SZ_MASK;
                        (self.unlink_free_block)(self, old_next);
                        last = next_header & LAST;
                    } else {
                        crr.set_prev_free(old_next);
                    }
                    crr.store(tail + tail_size - WORD, tail_size);
                }
                crr.store(tail, tail_size | FREE | last);
                crr.store(tail + WORD, crr.start());
                self.link_free_in(crr, tail, tail_size);
                self.check_abandon_carrier(crr);
                return Ok(blk);
            }

            if !is_last {
                let mut next_header = crr.load(old_next);
                if next_header & FREE == 0 && self.uncache_block(crr, old_next, next_header) {
                    next_header = crr.load(old_next);
                }
                let next_size = next_header & MBC_FBLK_SZ_MASK;
                if next_header & FREE != 0 && block_size <= old_block_size + next_size {
                    (self.unlink_free_block)(self, old_next);
                    let last = next_header & LAST;
                    let remainder = old_block_size + next_size - block_size;
                    let used_size;
                    if remainder < min_size {
                        used_size = block_size + remainder;
                        crr.store(
                            blk,
                            mbc_ablk_hdr(blk, crr.start(), used_size, prev_free | last),
                        );
                        if last == 0 {
                            crr.clear_prev_free(blk + used_size);
                        }
                    } else {
                        used_size = block_size;
                        crr.store(blk, mbc_ablk_hdr(blk, crr.start(), used_size, prev_free));
                        let tail = blk + used_size;
                        crr.store(tail, remainder | FREE | last);
                        crr.store(tail + WORD, crr.start());
                        if last == 0 {
                            crr.store(tail + remainder - WORD, remainder);
                        }
                        self.link_free_in(crr, tail, remainder);
                    }
                    self.cpool_realloc_op();
                    self.stat_mbc_blk_free(crr, self.alloc_no(), false, old_block_size);
                    self.stat_mbc_blk_alloc(crr, used_size);
                    return Ok(blk);
                }
            }

            let (candidate, candidate_size) = if prev_free != 0 {
                let candidate = self.previous_block(crr, blk);
                let mut candidate_size = old_next - candidate;
                if !is_last {
                    let next_header = crr.load(old_next);
                    if next_header & FREE != 0 {
                        candidate_size += next_header & MBC_FBLK_SZ_MASK;
                    }
                }
                (candidate, candidate_size)
            } else {
                (0, 0)
            };
            if candidate_size < block_size {
                let new_blk = self.alloc_mbc_blk(block_size)?;
                let (new_crr, _) = self.live_block(new_blk);
                self.copy_payload(
                    crr,
                    blk,
                    new_crr,
                    new_blk,
                    size.min(old_block_size - BLOCK_HEADER),
                );
                self.mbc_free(crr, blk, self.alloc_no(), None);
                return Ok(new_blk);
            }
            (
                (self.get_free_block)(self, block_size, candidate, candidate_size),
                candidate,
            )
        };

        // move_into_new_blk: shrink and grow share candidate finalization.
        if new_blk != 0 {
            let new_crr = self.fblk_to_mbc(new_blk);
            let new_header = new_crr.load(new_blk);
            self.mbc_alloc_finalize(
                new_crr,
                new_blk,
                new_header & MBC_FBLK_SZ_MASK,
                new_header,
                block_size,
                true,
            );
            self.copy_payload(
                crr,
                blk,
                new_crr,
                new_blk,
                size.min(old_block_size - BLOCK_HEADER),
            );
            self.mbc_free(crr, blk, self.alloc_no(), None);
            return Ok(new_blk);
        }

        debug_assert_ne!(prev_free, 0);
        debug_assert_eq!(candidate, self.previous_block(crr, blk));
        let previous_size = blk - candidate;
        let mut new_size = previous_size + old_block_size;
        let mut new_header = crr.load(candidate);
        (self.unlink_free_block)(self, candidate);
        if is_last {
            new_header |= LAST;
        } else {
            let next_header = crr.load(old_next);
            if next_header & FREE != 0 {
                new_header |= next_header & LAST;
                new_size += next_header & MBC_FBLK_SZ_MASK;
                (self.unlink_free_block)(self, old_next);
            }
        }

        // Finalization can write the new tail header into the old payload.
        let copy_block_size = block_size.min(old_block_size);
        let copy_size = copy_block_size - BLOCK_HEADER;
        if previous_size >= copy_block_size {
            self.copy_payload(crr, blk, crr, candidate, copy_size);
        } else {
            crr.move_bytes(blk + BLOCK_HEADER, candidate + BLOCK_HEADER, copy_size);
        }
        self.mbc_alloc_finalize(crr, candidate, new_size, new_header, block_size, false);
        self.cpool_free_op();
        self.stat_mbc_blk_free(crr, self.alloc_no(), false, old_block_size);
        Ok(candidate)
    }

    /// Checks block chains, footer/header agreement, allocation ownership, and free index.
    // Port of `check_blk_carrier`, erl_alloc_util.c, OTP-29.1.1.
    pub fn validate(&self) {
        let mut free = HashSet::default();
        let mut cached = self.cached_blocks();
        let mut count = [0usize; 2];
        let mut bytes = [0usize; 2];
        for (list, sbc) in [(self.mbc_list, false), (self.sbc_list, true)] {
            let mut prev = 0;
            for c in self.carriers_of(list) {
                if c.prev() != prev || c.is_sbc() != sbc {
                    allocator_abort("Invalid carrier list link or type");
                }
                prev = c.start();
            }
            if list.last != prev {
                allocator_abort("Invalid carrier list tail");
            }
        }
        for c in self.all_carriers() {
            let sbc = c.is_sbc();
            let base = c.start();
            let end = base + c.size();
            let mut pos = c.first_blk(self.mbc_header_size());
            // A carrier fetched back from the pool keeps HOMECOMING until its marker is dequeued.
            let owner = WordView::new(base as *mut u64, CARRIER_ALLCTR_WORD + 1)
                .read_word(CARRIER_ALLCTR_WORD)
                .map(|word| word & !(CRR_ALCTR_FLG_HOMECOMING as u64));
            if (!sbc && (base & !SACRR_UNIT_MASK) != 0)
                || owner != Some(crr_allctr_word(self.owner_address(), 0))
            {
                allocator_abort("Invalid carrier alignment or owner");
            }
            let mut previous_free = false;
            let mut carrier_bytes = 0;
            let mut carrier_blocks = 0;
            let mut carrier_cached = false;
            while pos < end {
                let b = self.blk_in(c, pos);
                if b.size < self.min_block_size || pos + b.size > end {
                    allocator_abort("Invalid block size in carrier");
                }
                let h = c.load(pos);
                if (sbc && h & SBC_BLK_HDR_FLG != SBC_BLK_HDR_FLG)
                    || (!sbc && b.prev_free != previous_free)
                    || (!sbc && previous_free && !b.allocated)
                {
                    allocator_abort("Invalid block flags in carrier");
                }
                previous_free = !b.allocated;
                if !b.allocated && !sbc {
                    free.insert(pos);
                    if c.load(pos + WORD) != base {
                        allocator_abort("Invalid free block carrier pointer");
                    }
                    if !b.last && c.load(pos + b.size - WORD) != b.size {
                        allocator_abort("Invalid free block size footer");
                    }
                } else {
                    if !sbc && ablk_to_mbc(pos, h) != base {
                        allocator_abort("Invalid allocated block carrier offset");
                    }
                    if cached.remove(&pos) {
                        carrier_cached = true;
                        pos += b.size;
                        if b.last {
                            break;
                        }
                        continue;
                    }
                    count[usize::from(sbc)] += 1;
                    bytes[usize::from(sbc)] += b.size;
                    carrier_bytes += b.size;
                    carrier_blocks += 1;
                }
                pos += b.size;
                if b.last {
                    if !sbc && pos != end {
                        allocator_abort("Last block does not end at carrier boundary");
                    }
                    break;
                }
            }
            if !sbc && pos != end {
                allocator_abort("Block chain does not reach carrier boundary");
            }
            if !sbc
                && (carrier_bytes != c.blocks_size()
                    || (0..ALLOCATOR_COUNT)
                        .map(|ix| c.blocks_stat_ix(ix))
                        .fold((0, 0), |(n, b), (cn, cb)| (n + cn, b + cb))
                        != (carrier_blocks, carrier_bytes))
            {
                allocator_abort("Invalid carrier block statistics");
            }
            if carrier_cached && carrier_blocks == 0 && base != self.main_carrier {
                allocator_abort("Carrier held by cached blocks");
            }
        }
        if !cached.is_empty() {
            allocator_abort("Cached block outside the carriers of the instance");
        }
        if self.abandon_limit != percent_limit(self.cstats(false).curr().size, self.options.acul) {
            allocator_abort("Invalid carrier abandonment limit");
        }
        if free != self.tree_free_blocks()
            || (0..2).any(|class| {
                let cs = self.cstats(class == 1);
                let curr = (0..ALLOCATOR_COUNT).map(|ix| cs.blocks_curr(ix));
                count[class] != curr.clone().map(|b| b.no).sum::<usize>()
                    || bytes[class] != curr.map(|b| b.size).sum::<usize>()
            })
        {
            allocator_abort("Invalid free index or allocator block statistics");
        }
        if is_aoff(self.strategy) {
            // A multiblock carrier is in the carrier tree exactly while it is in `mbc_list`.
            let mut in_tree = HashSet::default();
            self.carrier_tree_nodes(self.aoff_carrier_root.get(), &mut in_tree);
            let mbcs: Vec<CarrierRef> = self
                .carriers_of(self.mbc_list)
                .into_iter()
                .filter(|c| c.size() > 0)
                .collect();
            if in_tree.len() != mbcs.len() {
                allocator_abort("Carrier tree does not match the MBC list");
            }
            for crr in mbcs {
                let root = crr.aoff_root().get();
                self.validate_aoff_tree(root, 0, None, None, false);
                let largest = if root == 0 {
                    0
                } else {
                    self.node_word(root, TREE_FLAGS_WORD) >> 32
                };
                if !in_tree.contains(&crr.aoff_tree_node())
                    || self.tn::<true>(crr.aoff_tree_node()).size() != largest
                {
                    allocator_abort("Invalid carrier tree node or maximum free block size");
                }
            }
            self.validate_aoff_tree(self.aoff_carrier_root.get(), 0, None, None, true);
        }
    }

    /// The nodes of the aoff carrier tree under `node`, for the validator.
    fn carrier_tree_nodes(&self, node: usize, out: &mut HashSet<usize>) {
        if node == 0 {
            return;
        }
        if !out.insert(node) {
            allocator_abort("Repeated node in carrier tree");
        }
        self.carrier_tree_nodes(self.node_word(node, TREE_LEFT_WORD), out);
        self.carrier_tree_nodes(self.node_word(node, TREE_RIGHT_WORD), out);
    }

    // Port of `check_tree`, erl_ao_firstfit_alloc.c, OTP-29.1.1.
    fn validate_aoff_tree(
        &self,
        node: usize,
        parent: usize,
        lower: Option<(usize, usize)>,
        upper: Option<(usize, usize)>,
        carrier_tree: bool,
    ) -> (usize, usize) {
        if node == 0 {
            return (1, 0);
        }
        let node_carrier = self.is_aoff_carrier_node(node);
        let has_tree_flag = self.node_word(node, TREE_FLAGS_WORD) as u32 & TREE_NODE as u32 != 0;
        let blk_flavor = self.strategy.blk_flavor();
        let expected_tree_flag = blk_flavor == Strategy::AoffCbf && !carrier_tree;
        if node_carrier != carrier_tree
            || self.node_word(node, TREE_PARENT_WORD) != parent
            || has_tree_flag != expected_tree_flag
        {
            allocator_abort("Invalid address-order tree node or parent");
        }
        let size = self.tn::<true>(node).size();
        // cmp_blocks: an FF_AGEFF carrier tree is ordered by birth time, then address.
        let key = if carrier_tree && self.strategy.is_ageff() {
            (self.node_word(node, BF_NEXT_WORD), node)
        } else if carrier_tree || blk_flavor == Strategy::Aoff {
            (0, node)
        } else if blk_flavor == Strategy::AoffCbf {
            (size, 0)
        } else {
            (size, node)
        };
        if lower.is_some_and(|bound| key <= bound) || upper.is_some_and(|bound| key >= bound) {
            allocator_abort("Invalid address-order tree ordering");
        }
        let left = self.node_word(node, TREE_LEFT_WORD);
        let right = self.node_word(node, TREE_RIGHT_WORD);
        let red = self.is_red(node);
        if red && (self.is_red(left) || self.is_red(right)) {
            allocator_abort("Consecutive red nodes in address-order tree");
        }
        let (left_height, left_max) =
            self.validate_aoff_tree(left, node, lower, Some(key), carrier_tree);
        let (right_height, right_max) =
            self.validate_aoff_tree(right, node, Some(key), upper, carrier_tree);
        let max_size = size.max(left_max).max(right_max);
        if left_height != right_height || self.node_word(node, TREE_FLAGS_WORD) >> 32 != max_size {
            allocator_abort("Invalid address-order tree height or maximum free block size");
        }
        (left_height + usize::from(!red), max_size)
    }

    /// Port of the SBC branch of resize_carrier, erl_alloc_util.c, OTP-29.1.1: resize the listed
    /// mapping while preserving its carrier links, then repair neighboring links if its address
    /// changed.
    fn resize_sbc(
        &mut self,
        crr: CarrierRef,
        old_block_size: usize,
        new_block_size: usize,
    ) -> Result<usize, AllocError> {
        let old_base = crr.start();
        let old_carrier_size = crr.size();
        let old_prev = crr.prev();
        let old_next = crr.next();
        let is_mseg = crr.is_mseg();
        let requested_size = SBC_HEADER
            .checked_add(new_block_size)
            .ok_or(AllocError::Overflow)?;
        let (new_base, new_carrier_size) = if is_mseg {
            let mut new_crr_sz = align_to_unit(requested_size, SACRR_UNIT_SZ)?;
            let new_crr = self.mseg_realloc(old_base, old_carrier_size, &mut new_crr_sz);
            if new_crr == 0 {
                // since mseg_realloc() failed
                return self.replace_sbc_carrier(crr, old_block_size, new_block_size, true);
            }
            (new_crr, new_crr_sz)
        } else {
            let unit = align_up(requested_size)?;
            let mut new_crr_sz = sys_alloc_carrier_ceiling(requested_size)?;
            let mut new_crr = self.sys_realloc(old_base, &mut new_crr_sz, old_carrier_size, false);
            if new_crr == 0 && new_crr_sz > unit {
                new_crr_sz = unit;
                new_crr = self.sys_realloc(old_base, &mut new_crr_sz, old_carrier_size, false);
            }
            if new_crr == 0 {
                // Since sys_realloc() failed
                return self.replace_sbc_carrier(crr, old_block_size, new_block_size, false);
            }
            (new_crr, new_crr_sz)
        };
        let flags = SBC | if is_mseg { MSEG_CARRIER } else { 0 };
        let new_crr = Self::crr_unlinked(new_base);
        new_crr.store(new_base, new_carrier_size | flags);
        self.relink_resized_carrier(true, old_base, old_prev, old_next, new_crr);
        let new_offset = new_base + SBC_HEADER;
        self.block_resized(true, old_block_size, new_block_size);
        self.carrier_resized(true, is_mseg, old_carrier_size, new_carrier_size);
        new_crr.store(new_offset, new_block_size | SBC_BLK_HDR_FLG);
        Ok(new_offset)
    }

    /// Recreates an SBC after its current carrier allocator cannot resize it.
    // Port of the fallback branches of `resize_carrier`, erl_alloc_util.c, OTP-29.1.1.
    fn replace_sbc_carrier(
        &mut self,
        old_crr: CarrierRef,
        old_block_size: usize,
        new_block_size: usize,
        force_sys_alloc: bool,
    ) -> Result<usize, AllocError> {
        let (old_mseg, old_carrier_size) = (old_crr.is_mseg(), old_crr.size());
        self.carrier_removed(true, old_mseg, old_carrier_size);

        let replacement =
            self.add_sbc_with_allocation(new_block_size, false, force_sys_alloc, !force_sys_alloc);
        let new_blk = match replacement {
            Ok(new_blk) => new_blk,
            Err(error) => {
                self.carrier_added(true, old_mseg, old_carrier_size);
                return Err(error);
            }
        };
        let new_crr = Self::crr_unlinked(blk_to_sbc(new_blk));
        self.copy_payload(
            old_crr,
            old_crr.start() + SBC_HEADER,
            new_crr,
            new_blk,
            new_block_size.min(old_block_size) - BLOCK_HEADER,
        );
        self.block_resized(true, old_block_size, new_block_size);
        self.unlink_and_release_carrier(old_crr);
        Ok(new_blk)
    }

    /// Port of create_carrier's SBC branch, erl_alloc_util.c, OTP-29.1.1.
    fn add_sbc(&mut self, size: usize) -> Result<usize, AllocError> {
        self.add_sbc_with_allocation(size, false, false, false)
    }

    /// Creates an SBC carrier with create_carrier's force-source flags.
    // Port of `create_carrier`'s SBC source selection, erl_alloc_util.c, OTP-29.1.1.
    fn add_sbc_with_allocation(
        &mut self,
        size: usize,
        force_size: bool,
        force_sys_alloc: bool,
        force_mseg_alloc: bool,
    ) -> Result<usize, AllocError> {
        let total = align_up(SBC_HEADER + size)?;
        self.cpool_alloc_block();
        let ((base, total), mseg) = self.allocate_carrier(
            true,
            total,
            total,
            force_size,
            force_sys_alloc,
            force_mseg_alloc,
        )?;
        let flags = SBC | if mseg { MSEG_CARRIER } else { 0 };
        let crr = set_carrier_hdr(base, total, flags, self.owner_address());
        let start = base + SBC_HEADER;
        // Port of SET_SBC_BLK_HDR, erl_alloc_util.c, OTP-29.1.1.
        crr.store(start, size | SBC_BLK_HDR_FLG);
        self.link_carrier(true, crr);
        self.carrier_added(true, mseg, total);
        Ok(start)
    }

    /// The size of the next multiblock carrier: it grows from `smallest_mbc_size` to
    /// `largest_mbc_size` over `mbc_growth_stages` carriers, the main carrier not counted.
    // Port of erts/emulator/beam/erl_alloc_util.c (get_next_mbc_size), OTP-29.1.1.
    fn get_next_mbc_size(&self) -> usize {
        let allctr = crate::raw::allctr(self.owner_address());
        let cs = self.cstats(false).curr().no - usize::from(self.main_carrier != 0);
        let size = if cs >= allctr.mbc_growth_stages {
            allctr.largest_mbc_size
        } else {
            cs * (allctr.largest_mbc_size - allctr.smallest_mbc_size) / allctr.mbc_growth_stages
                + allctr.smallest_mbc_size
        };
        size.max(MIN_MBC_SZ)
    }

    /// Port of create_carrier's MBC branch, erl_alloc_util.c, OTP-29.1.1: the carrier header,
    /// `link_carrier(&allctr->mbc_list)`, `creating_mbc` and the one free block. `is_main` is
    /// `CFLG_MAIN_CARRIER`, which only `erts_alcu_start` passes: the carrier is
    /// `main_carrier_size` raised to `min_mbc_size`.
    fn add_mbc(&mut self, needed: usize, is_main: bool) -> Result<CarrierRef, AllocError> {
        // Port of create_carrier, erl_alloc_util.c, OTP-29.1.1: the main carrier is
        // `main_carrier_size` raised to `min_mbc_size` on either source
        // (`CFLG_FORCE_SYS_ALLOC|CFLG_FORCE_SIZE`); another carrier is `get_next_mbc_size` from
        // mseg and `MAX(MBC_HEADER_SIZE + blk_sz, smallest_mbc_size)` from sys_alloc.
        let blk = align_up(self.mbc_header_size() + needed)?;
        let (mseg_size, bcrr_sz) = if is_main {
            debug_assert_eq!(self.main_carrier, 0);
            let size = align_up(self.options.mmbcs.max(MIN_MBC_SZ))?;
            (size, size)
        } else {
            let smallest = crate::raw::allctr(self.owner_address()).smallest_mbc_size;
            (self.get_next_mbc_size().max(blk), blk.max(smallest))
        };
        if mseg_size > MBC_SZ_MAX_LIMIT {
            return Err(AllocError::Overflow);
        }
        let ((base, size), mseg) =
            self.allocate_carrier(false, mseg_size, bcrr_sz, is_main, is_main, false)?;
        let crr = set_carrier_hdr(
            base,
            size,
            if mseg { MSEG_CARRIER } else { 0 },
            self.owner_address(),
        );
        let start = crr.first_blk(self.mbc_header_size());
        let free_size = size - (start - base);
        // Port of SET_MBC_FBLK_HDR, erl_alloc_util.c, OTP-29.1.1.
        crr.store(start, free_size | FREE | LAST);
        crr.store(start + WORD, base);
        if is_main {
            self.main_carrier = base;
        }
        self.cpool_init_carrier_data(crr);
        self.link_carrier(false, crr);
        if let Some(creating_mbc) = self.creating_mbc {
            creating_mbc(self.owner_address(), crr.start());
        }
        self.carrier_added(false, mseg, size);
        Ok(crr)
    }

    /// Port of link_carrier, erl_alloc_util.c, OTP-29.1.1: appends `crr` to `mbc_list` or
    /// `sbc_list` (`sbc`).
    fn link_carrier(&mut self, sbc: bool, crr: CarrierRef) {
        let list = if sbc {
            &mut self.sbc_list
        } else {
            &mut self.mbc_list
        };
        carrier_list_link(list, crr);
    }

    /// Port of unlink_carrier, erl_alloc_util.c, OTP-29.1.1.
    fn unlink_carrier(&mut self, sbc: bool, crr: CarrierRef) {
        let list = if sbc {
            &mut self.sbc_list
        } else {
            &mut self.mbc_list
        };
        carrier_list_unlink(list, crr);
    }

    /// Port of dealloc_mbc / dealloc_carrier, erl_alloc_util.c, OTP-29.1.1.
    fn dealloc_mbc(&mut self, crr: CarrierRef) {
        if let Some(destroying_mbc) = self.destroying_mbc {
            destroying_mbc(self.owner_address(), crr.start());
        }
        self.release_carrier(crr);
    }

    /// Repairs the list neighbors after `mseg_realloc` or `sys_realloc` moved a carrier.
    // Port of relink_carrier, erts/emulator/beam/erl_alloc_util.c, OTP-29.1.1.
    fn relink_resized_carrier(
        &mut self,
        sbc: bool,
        old_base: usize,
        prev: usize,
        next: usize,
        resized: CarrierRef,
    ) {
        let list = if sbc {
            &mut self.sbc_list
        } else {
            &mut self.mbc_list
        };
        if prev != 0 {
            Self::crr_unlinked(prev).set_next(resized.start());
        } else {
            debug_assert_eq!(list.first, old_base);
            list.first = resized.start();
        }
        if next != 0 {
            Self::crr_unlinked(next).set_prev(resized.start());
        } else {
            debug_assert_eq!(list.last, old_base);
            list.last = resized.start();
        }
        resized.set_prev(prev);
        resized.set_next(next);
    }

    /// `allctr->mseg_alloc`: `erts_alcu_mmapper_mseg_alloc` for an allocator with its own
    /// mapper (literal_alloc), `erts_alcu_mseg_alloc` otherwise.
    // Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_mseg_alloc,
    // erts_alcu_mmapper_mseg_alloc), OTP-29.1.1.
    fn mseg_alloc(&mut self, size_p: &mut usize, flags: u32) -> usize {
        let res = if let Some(mm) = self.mseg_mmapper {
            let mut mmap_flags = ERTS_MMAPFLG_SUPERCARRIER_ONLY;
            if flags & ERTS_MSEG_FLG_2POW != 0 {
                mmap_flags |= ERTS_MMAPFLG_SUPERALIGNED;
            }
            erts_mmap(mm, mmap_flags, size_p)
        } else {
            erts_mseg_alloc_opt(size_p, flags, &self.mseg_opt)
        };
        inc_cc(&mut self.calls.mseg_alloc);
        res
    }

    /// `allctr->mseg_realloc`.
    // Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_mseg_realloc,
    // erts_alcu_mmapper_mseg_realloc), OTP-29.1.1.
    fn mseg_realloc(&mut self, seg: usize, old_size: usize, new_size_p: &mut usize) -> usize {
        let res = if let Some(mm) = self.mseg_mmapper {
            erts_mremap(mm, ERTS_MSEG_FLG_NONE, seg, old_size, new_size_p)
        } else {
            erts_mseg_realloc_opt(
                seg,
                old_size,
                new_size_p,
                ERTS_MSEG_FLG_NONE,
                &self.mseg_opt,
            )
        };
        inc_cc(&mut self.calls.mseg_realloc);
        res
    }

    /// `allctr->mseg_dealloc`.
    // Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_mseg_dealloc,
    // erts_alcu_mmapper_mseg_dealloc), OTP-29.1.1.
    fn mseg_dealloc(&mut self, seg: usize, size: usize, flags: u32) {
        if let Some(mm) = self.mseg_mmapper {
            let mut mmap_flags = ERTS_MMAPFLG_SUPERCARRIER_ONLY;
            if flags & ERTS_MSEG_FLG_2POW != 0 {
                mmap_flags |= ERTS_MMAPFLG_SUPERALIGNED;
            }
            erts_munmap(mm, mmap_flags, seg, size);
        } else {
            erts_mseg_dealloc_opt(seg, size, flags, &self.mseg_opt);
        }
        inc_cc(&mut self.calls.mseg_dealloc);
    }

    /// `allctr->sys_alloc`: superaligned (`ERTS_SACRR_UNIT_SZ`) for multiblock carriers.
    // Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_sys_alloc), OTP-29.1.1.
    fn sys_alloc(&mut self, size_p: &mut usize, superalign: bool) -> usize {
        let size = *size_p;
        let res = if superalign {
            erts_sys_aligned_alloc(SACRR_UNIT_SZ, size)
        } else {
            erts_sys_alloc(size)
        };
        inc_cc(&mut self.calls.sys_alloc);
        res.expose_provenance()
    }

    /// `allctr->sys_realloc`.
    // Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_sys_realloc), OTP-29.1.1.
    fn sys_realloc(
        &mut self,
        ptr: usize,
        size_p: &mut usize,
        old_size: usize,
        superalign: bool,
    ) -> usize {
        let size = *size_p;
        let ptr = std::ptr::with_exposed_provenance_mut::<u8>(ptr);
        let res = if superalign {
            erts_sys_aligned_realloc(SACRR_UNIT_SZ, ptr, size, old_size)
        } else {
            erts_sys_realloc(ptr, size)
        };
        inc_cc(&mut self.calls.sys_realloc);
        res.expose_provenance()
    }

    /// `allctr->sys_dealloc`.
    // Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_sys_dealloc), OTP-29.1.1.
    fn sys_dealloc(&mut self, ptr: usize, _size: usize, superalign: bool) {
        let ptr = std::ptr::with_exposed_provenance_mut::<u8>(ptr);
        if superalign {
            erts_sys_aligned_free(SACRR_UNIT_SZ, ptr);
        } else {
            erts_sys_free(ptr);
        }
        inc_cc(&mut self.calls.sys_free);
    }

    /// Releases the unlinked carrier `crr`: `allctr->mseg_dealloc(allctr, crr, CARRIER_SZ(crr),
    /// flags)` or `allctr->sys_dealloc(allctr, crr, CARRIER_SZ(crr), superalign)`.
    // Port of erts/emulator/beam/erl_alloc_util.c (dealloc_carrier), OTP-29.1.1.
    fn release_carrier(&mut self, crr: CarrierRef) {
        let (sbc, mseg) = (crr.is_sbc(), crr.is_mseg());
        let (seg, size) = (crr.start(), crr.size());
        if mseg {
            let flags = if sbc {
                ERTS_MSEG_FLG_NONE
            } else {
                ERTS_MSEG_FLG_2POW
            };
            self.mseg_dealloc(seg, size, flags);
        } else {
            self.sys_dealloc(seg, size, !sbc);
        }
    }

    /// The memory of a new carrier and whether it came from mseg: `mseg_size` bytes from mseg,
    /// or `bcrr_sz` rounded up to `sys_alloc_carrier_size` (to the unit when `force_size`) from
    /// sys_alloc, in create_carrier's order with its fallback between the two.
    // Port of erts/emulator/beam/erl_alloc_util.c (create_carrier: try_mseg, try_sys_alloc),
    // OTP-29.1.1.
    fn allocate_carrier(
        &mut self,
        sbc: bool,
        mseg_size: usize,
        bcrr_sz: usize,
        force_size: bool,
        mut force_sys_alloc: bool,
        mut force_mseg_alloc: bool,
    ) -> Result<((usize, usize), bool), AllocError> {
        let mseg_flags = if sbc {
            ERTS_MSEG_FLG_NONE
        } else {
            ERTS_MSEG_FLG_2POW
        };
        if !ALLOW_SYS_ALLOC_CARRIERS.load(Ordering::Relaxed) {
            force_mseg_alloc = true;
            force_sys_alloc = false;
        }
        // `flags |= allctr->crr_set_flgs; flags &= ~allctr->crr_clr_flgs;`: an allocator with
        // its own `mseg_alloc` and no `sys_alloc` (literal_alloc's mmapper) gets
        // `CFLG_FORCE_MSEG` set and `CFLG_FORCE_SYS_ALLOC` cleared (erts_alcu_start).
        if self.mseg_mmapper.is_some() {
            force_mseg_alloc = true;
            force_sys_alloc = false;
        }
        debug_assert!(!(force_sys_alloc && force_mseg_alloc));
        let cs = self.cstats(sbc);
        let mut try_mseg = !force_sys_alloc
            && (force_mseg_alloc
                || (cs.carriers[ERTS_CRR_ALLOC_MSEG].no.get()
                    < if sbc {
                        self.options.mmsbc
                    } else {
                        self.options.mmmbc
                    }
                    && crate::mseg::erts_mseg_no(&self.mseg_opt)
                        < MAX_MSEG_CARRIERS.load(Ordering::Relaxed)));
        let (mut tried_mseg, mut tried_sys) = (false, false);
        loop {
            if try_mseg {
                let mut crr_sz = mseg_size;
                let crr = self.mseg_alloc(&mut crr_sz, mseg_flags);
                if crr != 0 {
                    return Ok(((crr, crr_sz), true));
                }
                tried_mseg = true;
                if tried_sys || force_mseg_alloc {
                    return Err(AllocError::NoSpace);
                }
            }
            let unit = align_up(bcrr_sz)?;
            let mut crr_sz = if force_size {
                unit
            } else {
                sys_alloc_carrier_ceiling(bcrr_sz)?
            };
            let mut crr = self.sys_alloc(&mut crr_sz, !sbc);
            if crr == 0 && crr_sz > unit {
                crr_sz = unit;
                crr = self.sys_alloc(&mut crr_sz, !sbc);
            }
            if crr != 0 {
                return Ok(((crr, crr_sz), false));
            }
            tried_sys = true;
            if tried_mseg || force_sys_alloc {
                return Err(AllocError::NoSpace);
            }
            try_mseg = true;
        }
    }
    #[inline]
    fn tree_word(&self, word: usize) -> usize {
        if is_aoff(self.strategy) {
            match word {
                TREE_PARENT_WORD => AOFF_PARENT_WORD,
                TREE_LEFT_WORD => AOFF_LEFT_WORD,
                TREE_RIGHT_WORD => AOFF_RIGHT_WORD,
                TREE_FLAGS_WORD => AOFF_FLAGS_WORD,
                other => other,
            }
        } else {
            word
        }
    }

    /// The tree node at `key`, then its fields are plain loads, like the pointer dereference of
    /// the C code. The tree owns the links until the block or carrier is unlinked.
    // Port of erts/emulator/beam/erl_ao_firstfit_alloc.c (aoff_unlink_free_block,
    // lower_max_size), OTP-29.1.1.
    #[inline(always)]
    #[allow(unsafe_code)]
    fn tn<const A: bool>(&self, key: usize) -> TNode<A> {
        debug_assert!(key.is_multiple_of(WORD), "unaligned tree link {key:#x}");
        // SAFETY: `key` is a link of a tree this allocator maintains, or the address of the
        // carrier tree node in the header of an indexed carrier. Both are word aligned and lie
        // inside a carrier that stays indexed, and so mapped, while the tree refers to them: a
        // carrier is unlinked from the carrier tree and its blocks are unlinked from its block
        // tree before it is unindexed and released.
        let raw = unsafe { NodeRef::at(key) };
        TNode { raw }
    }

    /// Resolves the pooled node of a carrier already reached through its owner's tree operation.
    #[inline(always)]
    #[allow(unsafe_code)]
    fn tn_in_carrier<const A: bool>(&self, key: usize, carrier: CarrierRef) -> TNode<A> {
        debug_assert!(
            NodeRef::lies_within(carrier, key),
            "pooled tree link {key:#x}"
        );
        // SAFETY: `key` is the pooled tree node in the header of `carrier`, which the caller
        // reached through its owner's live tree operation; the carrier stays mapped while pooled.
        let raw = unsafe { NodeRef::at(key) };
        TNode { raw }
    }

    /// Whether the `NODE_WORDS` words at `key` lie inside one carrier of the instance, word
    /// aligned. The validator uses this before dereferencing potentially corrupt links.
    fn is_tree_node_address(&self, key: usize) -> bool {
        self.carrier_of(key).is_some_and(|crr| {
            key.is_multiple_of(WORD) && key + NODE_WORDS * WORD <= crr.start() + crr.size()
        }) || (key.is_multiple_of(WORD) && self.pool_side_carrier(key).is_some())
    }

    /// `IS_RED` of erl_ao_firstfit_alloc.c: a null link is black.
    #[inline(always)]
    fn red<const A: bool>(&self, link: usize) -> bool {
        link != 0 && self.tn::<A>(link).is_red()
    }

    #[inline(always)]
    fn node_word(&self, node: usize, word: usize) -> usize {
        self.word_at(node, self.tree_word(word))
    }

    /// Whether `node` is the carrier tree node of a multiblock carrier (`AOFF_Carrier_t.rbt_node`).
    fn is_aoff_carrier_node(&self, node: usize) -> bool {
        is_aoff(self.strategy)
            && self
                .carrier_of(node)
                .is_some_and(|crr| !crr.is_sbc() && node == crr.aoff_tree_node())
    }

    #[inline(always)]
    /// Port of rbt_search, erl_ao_firstfit_alloc.c, OTP-29.1.1.
    fn aoff_search(&self, root: usize, need: usize) -> Option<usize> {
        if root == 0 {
            return None;
        }
        let mut node = self.tn::<true>(root);
        loop {
            let left = node.left();
            if left != 0 {
                let left_node = self.tn::<true>(left);
                if left_node.max() >= need {
                    node = left_node;
                    continue;
                }
            }
            if node.size() >= need {
                return Some(node.raw.key());
            }
            let right = node.right();
            if right == 0 {
                return None;
            }
            node = self.tn::<true>(right);
        }
    }

    #[inline]
    fn aoff_raise_carrier_max(&mut self, carrier: CarrierRef, size: usize) {
        let mut crr = self.tn::<true>(carrier.aoff_tree_node());
        if size > crr.size() {
            crr.raw.set_word(0, size);
            while size > crr.max() {
                crr.set_max(size);
                let parent = crr.parent();
                if parent == 0 {
                    break;
                }
                crr = self.tn::<true>(parent);
            }
        }
    }

    #[inline(always)]
    fn aoff_lower_carrier_max(&mut self, carrier: CarrierRef) {
        let crr = self.tn::<true>(carrier.aoff_tree_node());
        let root = carrier.aoff_root().get();
        if root != 0 {
            let root_max = self.tn::<true>(root).max();
            if crr.size() == root_max {
                return;
            }
            crr.raw.set_word(0, root_max);
        } else {
            crr.raw.set_word(0, 0);
        }
        self.lower_max_size(crr, 0)
    }

    /// Port of aoff_creating_mbc, erl_ao_firstfit_alloc.c, OTP-29.1.1: the carrier node starts
    /// with no free block, and the block order is stored in the header.
    fn aoff_creating_mbc(&mut self, crr: CarrierRef) {
        let node = crr.aoff_tree_node();
        self.tn::<true>(node).raw.set_word(0, 0);
        let blk_order = aoff_blk_order(self.strategy);
        crr.store(crr.start() + AOFF_BLK_ORDER_WORD * WORD, blk_order);
        crr.aoff_root().set(0);
        // The birth time is set whatever the carrier order: the carrier may migrate to an
        // instance that orders by it.
        let bt = get_birth_time();
        self.tn::<true>(node).set_next(bt);
        self.tn::<true>(crr.pooled_node()).set_next(bt);
        self.insert_tree_node::<true>(
            &self.aoff_carrier_root,
            node,
            0,
            aoff_crr_order(self.strategy),
        );
    }

    /// `allctr->add_mbc(allctr, crr)`: set only by the aoff strategies (the others leave it
    /// NULL).
    // Port of erts/emulator/beam/erl_ao_firstfit_alloc.c (erts_aoffalc_start: add_mbc),
    // OTP-29.1.1.
    pub(super) fn add_mbc_fn(&mut self, crr: CarrierRef) {
        assert!(is_aoff(self.strategy), "allctr->add_mbc is NULL");
        self.aoff_add_mbc(crr);
    }

    /// `allctr->remove_mbc(allctr, crr)`, set only by the aoff strategies.
    // Port of erts/emulator/beam/erl_ao_firstfit_alloc.c (erts_aoffalc_start: remove_mbc),
    // OTP-29.1.1.
    pub(super) fn remove_mbc_fn(&mut self, crr: CarrierRef) {
        assert!(is_aoff(self.strategy), "allctr->remove_mbc is NULL");
        self.aoff_remove_mbc(crr);
    }

    /// Port of aoff_add_mbc, erl_ao_firstfit_alloc.c, OTP-29.1.1: a fetched carrier's node goes
    /// back into the carrier tree with the largest free block size it already holds.
    fn aoff_add_mbc(&mut self, crr: CarrierRef) {
        let node = crr.aoff_tree_node();
        let size = self.tn::<true>(node).size();
        debug_assert_eq!(
            size,
            match crr.aoff_root().get() {
                0 => 0,
                root => self.tn::<true>(root).max(),
            }
        );
        self.insert_tree_node::<true>(
            &self.aoff_carrier_root,
            node,
            size,
            aoff_crr_order(self.strategy),
        );
    }

    /// Port of aoff_remove_mbc, erl_ao_firstfit_alloc.c, OTP-29.1.1: only the carrier node
    /// leaves the carrier tree; the carrier's free blocks stay in its own tree.
    fn aoff_remove_mbc(&mut self, crr: CarrierRef) {
        let node = self.tn::<true>(crr.aoff_tree_node());
        // IS_CRR_IN_TREE
        if node.parent() == 0 && self.aoff_carrier_root.get() != node.key() {
            return;
        }
        self.delete_tree_node(&self.aoff_carrier_root, node);
        node.set_parent(0);
        node.set_left(0);
        node.set_right(0);
        node.set_max(node.size());
    }

    #[inline(always)]
    fn list_head(&self, list: FreeListId) -> usize {
        match list {
            FreeListId::Bucket(index) => self.goodfit_heads[index],
            FreeListId::Afit => self.afit_head,
        }
    }

    #[inline(always)]
    fn set_list_head(&mut self, list: FreeListId, node: usize) {
        match list {
            FreeListId::Bucket(index) => self.goodfit_heads[index] = node,
            FreeListId::Afit => self.afit_head = node,
        }
    }

    /// Port of link_free_block, erl_goodfit_alloc.c:440 and erl_afit_alloc.c:150, OTP-29.1.1.
    #[inline(always)]
    fn list_push_front(&mut self, list: FreeListId, node: usize) {
        let head = self.list_head(list);
        self.set_list_word(node, LIST_PREV_WORD, 0);
        self.set_list_word(node, LIST_NEXT_WORD, head);
        if head != 0 {
            self.set_list_word(head, LIST_PREV_WORD, node);
        }
        self.set_list_head(list, node);
    }

    /// Port of unlink_free_block, erl_goodfit_alloc.c:461 and erl_afit_alloc.c:166, OTP-29.1.1.
    #[inline(always)]
    fn list_remove(&mut self, list: FreeListId, node: usize) {
        let prev = self.list_word(node, LIST_PREV_WORD);
        let next = self.list_word(node, LIST_NEXT_WORD);
        if prev == 0 {
            assert_eq!(self.list_head(list), node);
            self.set_list_head(list, next);
        } else {
            self.set_list_word(prev, LIST_NEXT_WORD, next);
        }
        if next != 0 {
            self.set_list_word(next, LIST_PREV_WORD, prev);
        }
    }

    fn list_nodes(&self, list: FreeListId) -> Vec<usize> {
        let mut nodes = Vec::new();
        let mut node = self.list_head(list);
        while node != 0 {
            nodes.push(node);
            node = self.word_at(node, LIST_NEXT_WORD);
        }
        nodes
    }

    #[inline(always)]
    fn link_free_in(&mut self, crr: CarrierRef, node: usize, size: usize) {
        (self.link_free_block)(self, crr, node, size)
    }

    /// Port of aoff_link_free_block, erl_ao_firstfit_alloc.c, OTP-29.1.1.
    fn aoff_link_free_block(&mut self, crr: CarrierRef, node: usize, size: usize) {
        let order = crr.load(crr.start() + AOFF_BLK_ORDER_WORD * WORD);
        self.insert_tree_node::<true>(crr.aoff_root(), node, size, order);
        self.aoff_raise_carrier_max(crr, size);
    }

    // Port of erts/emulator/beam/erl_afit_alloc.c (get_free_block), OTP-29.1.1.
    fn afit_get_free_block(
        &mut self,
        size: usize,
        candidate: usize,
        candidate_size: usize,
    ) -> usize {
        debug_assert!(candidate == 0 || candidate_size >= size);
        let head = self.afit_head;
        if head == 0 || self.fblk_size(head) < size {
            return 0;
        }
        let next = self.list_word(head, LIST_NEXT_WORD);
        self.afit_head = next;
        if next != 0 {
            self.set_list_word(next, LIST_PREV_WORD, 0);
        }
        head
    }

    // Port of erts/emulator/beam/erl_afit_alloc.c (link_free_block), OTP-29.1.1.
    fn afit_link_free_block(&mut self, _crr: CarrierRef, node: usize, size: usize) {
        let head = self.afit_head;
        let next = if head != 0 && self.fblk_size(head) > size {
            let next = self.list_word(head, LIST_NEXT_WORD);
            self.set_list_word(node, LIST_NEXT_WORD, next);
            self.set_list_word(node, LIST_PREV_WORD, head);
            self.set_list_word(head, LIST_NEXT_WORD, node);
            next
        } else {
            self.set_list_word(node, LIST_NEXT_WORD, head);
            self.set_list_word(node, LIST_PREV_WORD, 0);
            self.afit_head = node;
            head
        };
        if next != 0 {
            self.set_list_word(next, LIST_PREV_WORD, node);
        }
    }

    // Port of erts/emulator/beam/erl_afit_alloc.c (unlink_free_block), OTP-29.1.1.
    fn afit_unlink_free_block(&mut self, node: usize) {
        self.list_remove(FreeListId::Afit, node);
    }

    fn link_non_aoff_free_block(&mut self, _crr: CarrierRef, node: usize, size: usize) {
        if self.strategy == Strategy::GoodFit {
            let bucket = goodfit_bucket(size, self.goodfit_interval_d);
            self.bucket_mask.set(bucket);
            self.list_push_front(FreeListId::Bucket(bucket), node);
            return;
        }
        self.insert_tree_node::<false>(
            &self.free_root,
            node,
            size,
            if self.strategy == Strategy::BestFit {
                FF_BF
            } else {
                FF_AOBF
            },
        );
    }

    // Port of erts/emulator/beam/erl_ao_firstfit_alloc.c (cmp_blocks), OTP-29.1.1.
    #[inline(always)]
    fn cmp_blocks<const A: bool>(
        order: usize,
        blk: TNode<A>,
        size: usize,
        other: TNode<A>,
    ) -> isize {
        if A && order == FF_AGEFF {
            let diff = blk.next().wrapping_sub(other.next()) as isize;
            if diff != 0 {
                return diff;
            }
        } else if !A || order != FF_AOFF {
            let diff = size.wrapping_sub(other.size()) as isize;
            if diff != 0 || order == FF_BF {
                return diff;
            }
        }
        blk.key().wrapping_sub(other.key()) as isize
    }

    /// Port of rbt_insert, erl_ao_firstfit_alloc.c, OTP-29.1.1, and tree_insert_fixup, which only
    /// runs when the new red node's parent is red. The aoff `max_sz` is raised on the way down,
    /// so no walk to the root follows.
    #[inline(never)]
    fn insert_tree_node<const A: bool>(
        &self,
        root: &Cell<usize>,
        node: usize,
        size: usize,
        order: usize,
    ) {
        let blk = self.tn::<A>(node);
        blk.set_flags(0);
        blk.set_left(0);
        blk.set_right(0);
        if A {
            blk.set_max(size);
        }
        let root_node = root.get();
        if root_node == 0 {
            blk.set_parent(0);
            blk.set_black();
            root.set(node);
        } else {
            let mut x = self.tn::<A>(root_node);
            let go_left = loop {
                if A && x.max() < size {
                    x.set_max(size);
                }
                let diff = Self::cmp_blocks(order, blk, size, x);
                if diff == 0 {
                    debug_assert_eq!(order, FF_BF);
                    let head_next = x.next();
                    blk.set_parent(x.key());
                    blk.set_next(head_next);
                    if head_next != 0 {
                        self.tn::<A>(head_next).set_parent(node);
                    }
                    x.set_next(node);
                    return;
                }
                let go_left = diff < 0;
                let child = if go_left { x.left() } else { x.right() };
                if child == 0 {
                    break go_left;
                }
                x = self.tn::<A>(child);
            };
            blk.set_parent(x.key());
            if go_left {
                x.set_left(node);
            } else {
                x.set_right(node);
            }
            blk.set_red();
            if x.is_red() {
                self.insert_fixup(root, blk);
            }
        }
        if order == FF_BF {
            blk.set_flags(blk.flags() | TREE_NODE);
            blk.set_next(0);
        }
    }

    /// `search_bucket`: the best block of bucket `ix` for `size` among the first
    /// `max_blk_search`, the ones in the last auxiliary carrier taken last; 0 if none fits.
    // Port of erts/emulator/beam/erl_goodfit_alloc.c (search_bucket), OTP-29.1.1.
    fn gf_search_bucket(&self, ix: usize, size: usize) -> usize {
        let mut blk = self.goodfit_heads[ix];
        if blk == 0 {
            return 0;
        }
        let min_sz = bkt_min_sz(self.goodfit_interval_d, ix).max(size);
        let max_blk_search = self.options.max_bucket_search.max(1);
        let (mut cand, mut cand_sz, mut cand_on_lambc) = (0, 0, false);
        let mut i = 0;
        while blk != 0 && i < max_blk_search {
            let blk_sz = self.fblk_size(blk);
            let blk_on_lambc = blk < self.last_aux_mbc_end && self.last_aux_mbc_start <= blk;
            if blk_sz == min_sz && !blk_on_lambc {
                return blk;
            }
            if blk_sz >= min_sz
                && (cand == 0
                    || (!blk_on_lambc && (cand_on_lambc || blk_sz < cand_sz))
                    || (blk_on_lambc && cand_on_lambc && blk_sz < cand_sz))
            {
                cand_sz = blk_sz;
                cand = blk;
                cand_on_lambc = blk_on_lambc;
            }
            blk = self.list_word(blk, LIST_NEXT_WORD);
            i += 1;
        }
        cand
    }

    /// The bucket search of goodfit's `get_free_block`: 0 if no block fits.
    // Port of erts/emulator/beam/erl_goodfit_alloc.c (get_free_block), OTP-29.1.1.
    fn gf_find_free_block(&self, size: usize) -> usize {
        let unsafe_bi = goodfit_bucket(size, self.goodfit_interval_d);
        let Some(mut min_bi) = self.bucket_mask.find_bucket(unsafe_bi) else {
            return 0;
        };
        if min_bi == unsafe_bi {
            let blk = self.gf_search_bucket(min_bi, size);
            if blk != 0 {
                return blk;
            }
            if min_bi >= NO_OF_BKTS - 1 {
                return 0;
            }
            let Some(next) = self.bucket_mask.find_bucket(min_bi + 1) else {
                return 0;
            };
            min_bi = next;
        }
        // Every block of a bucket above `unsafe_bi` fits.
        self.gf_search_bucket(min_bi, size)
    }

    /// The free block a request of `need` bytes takes in a non-AOFF strategy.
    /// Port of goodfit_get_free_block,
    /// erl_goodfit_alloc.c:393; afit_get_free_block, erl_afit_alloc.c:123; and
    /// bf_get_free_block / aobf_get_free_block, erl_bestfit_alloc.c:657-865, OTP-29.1.1.
    /// Reached as `allctr->get_free_block`, a field of `Allctr_t` in erl_alloc_util.h.
    #[inline]
    pub fn choose_free(&self, need: usize) -> Option<usize> {
        if self.strategy == Strategy::Afit {
            let head = self.afit_head;
            if head == 0 || self.fblk_size(head) < need {
                return None;
            }
            return Some(head);
        }
        if self.strategy == Strategy::GoodFit {
            let blk = self.gf_find_free_block(need);
            return (blk != 0).then_some(blk);
        }
        let mut current = self.free_root.get();
        let mut best = 0;
        while current != 0 {
            let node = self.tn::<false>(current);
            if node.size() < need {
                current = node.right();
            } else {
                best = current;
                current = node.left();
            }
        }
        if best == 0 {
            return None;
        }
        if self.strategy == Strategy::BestFit {
            let next = self.tn::<false>(best).next();
            if next != 0 {
                best = next;
            }
        }
        Some(best)
    }

    /// Mirrors each allocator's `get_free_block(size, cand_blk, cand_size)` callback when
    /// `mbc_realloc` compares an external free block with its contiguous candidate.
    // Port of erl_alloc_util.c (`mbc_realloc`) and the strategy callbacks in erl_afit_alloc.c,
    // erl_goodfit_alloc.c, erl_bestfit_alloc.c, and erl_ao_firstfit_alloc.c, OTP-29.1.1.
    fn get_non_aoff_free_block(
        &mut self,
        need: usize,
        candidate: usize,
        candidate_size: usize,
    ) -> usize {
        let Some(free) = self.choose_free(need) else {
            return 0;
        };
        let free_size = self.fblk_size(free);
        if candidate != 0 {
            let candidate_wins = match self.strategy {
                Strategy::GoodFit | Strategy::BestFit => candidate_size <= free_size,
                Strategy::AddressOrderBestFit => (candidate_size, candidate) < (free_size, free),
                _ => unreachable!(),
            };
            if candidate_wins {
                return 0;
            }
        }
        self.unlink_non_aoff_free_block(free);
        free
    }

    /// `aoff_get_free_block`, erl_ao_firstfit_alloc.c:895, OTP-29.1.1: the carrier tree picks the
    /// carrier, whose header embeds the tree node (`AOFF_Carrier_t.rbt_node`), and the carrier's
    /// own block tree (`AOFF_Carrier_t.root`) the block.
    #[inline(always)]
    fn aoff_get_free_block(
        &mut self,
        need: usize,
        candidate: usize,
        candidate_size: usize,
    ) -> usize {
        let Some(carrier_node) = self.aoff_search(self.aoff_carrier_root.get(), need) else {
            return 0;
        };
        let crr = self.crr(carrier_node - MBC_HEADER);
        let Some(blk) = self.aoff_search(crr.aoff_root().get(), need) else {
            return 0;
        };
        if candidate != 0 {
            debug_assert!(candidate_size >= need);
            let order = crr.load(crr.start() + AOFF_BLK_ORDER_WORD * WORD);
            // Port of cmp_cand_blk, erl_ao_firstfit_alloc.c, OTP-29.1.1.
            let mut candidate_wins = candidate < blk;
            if order != 1 {
                let candidate_header = self.list_word(candidate, 0);
                let (base, candidate_block_size) = if candidate_header & FREE == 0 {
                    (
                        ablk_to_mbc(candidate, candidate_header),
                        candidate_header & MBC_ABLK_SZ_MASK,
                    )
                } else {
                    (
                        self.fblk_to_mbc(candidate).start(),
                        candidate_header & MBC_FBLK_SZ_MASK,
                    )
                };
                if base == self.fblk_to_mbc(blk).start() {
                    let size = self.fblk_size(blk);
                    if candidate_block_size != size || order == 3 {
                        candidate_wins = candidate_block_size < size;
                    }
                }
            }
            if candidate_wins {
                return 0;
            }
        }
        self.aoff_unlink_free_block(blk);
        blk
    }

    /// `MBC_FBLK_SZ` of the free block `blk`.
    #[inline(always)]
    fn fblk_size(&self, blk: usize) -> usize {
        self.list_word(blk, 0) & MBC_FBLK_SZ_MASK
    }

    /// Word `word` of the free list block `node` (`GFFreeBlock_t` / `AFFreeBlock_t`).
    #[inline(always)]
    fn list_word(&self, node: usize, word: usize) -> usize {
        WordView::new(node as *mut u64, LIST_NODE_SIZE / WORD)
            .read_word(word)
            .expect("free list block word") as usize
    }

    #[inline(always)]
    fn set_list_word(&mut self, node: usize, word: usize, value: usize) {
        let written =
            WordView::new(node as *mut u64, LIST_NODE_SIZE / WORD).write_word(word, value as u64);
        debug_assert!(written);
    }

    /// Port of `bf_unlink_free_block` and `tree_delete`, `erl_bestfit_alloc.c:399-433,780-806`, OTP-29.1.1.
    fn unlink_non_aoff_free_block(&mut self, node: usize) {
        if self.strategy == Strategy::GoodFit {
            let size = self.fblk_size(node);
            let index = goodfit_bucket(size, self.goodfit_interval_d);
            self.list_remove(FreeListId::Bucket(index), node);
            if self.goodfit_heads[index] == 0 {
                self.bucket_mask.unset(index);
            }
            return;
        }
        self.unlink_tree_node::<false>(&self.free_root, node, self.strategy == Strategy::BestFit);
    }

    /// Port of aoff_unlink_free_block, erl_ao_firstfit_alloc.c:533, OTP-29.1.1.
    #[inline(never)]
    fn aoff_unlink_free_block(&mut self, node: usize) {
        let crr = self.fblk_to_mbc(node);
        let order = crr.load(crr.start() + AOFF_BLK_ORDER_WORD * WORD);
        let deleted = self.unlink_tree_node::<true>(crr.aoff_root(), node, order == 3);
        if deleted {
            self.aoff_lower_carrier_max(crr);
        }
    }

    /// Port of aoff_unlink_free_block, erl_ao_firstfit_alloc.c, OTP-29.1.1, and of the tree part of
    /// bf_unlink_free_block, erl_bestfit_alloc.c, OTP-29.1.1.
    #[inline(always)]
    fn unlink_tree_node<const A: bool>(
        &self,
        root: &Cell<usize>,
        node: usize,
        bestfit: bool,
    ) -> bool {
        let del = self.tn::<A>(node);
        if bestfit {
            if del.flags() & TREE_NODE == 0 {
                let prev = del.parent();
                let next = del.next();
                debug_assert_ne!(prev, 0, "list member {node:#x} without a head");
                self.tn::<A>(prev).set_next(next);
                if next != 0 {
                    self.tn::<A>(next).set_parent(prev);
                }
                return false;
            }
            let next = del.next();
            if next != 0 {
                let new = self.tn::<A>(next);
                self.replace_tree_node(root, del, new);
                return false;
            }
        }
        self.delete_tree_node(root, del);
        true
    }

    /// `red` for the validator, which follows links that may be corrupt: the node address is
    /// checked first.
    fn is_red(&self, node: usize) -> bool {
        if node != 0 && !self.is_tree_node_address(node) {
            allocator_abort("Invalid free index tree node address");
        }
        if is_aoff(self.strategy) {
            self.red::<true>(node)
        } else {
            self.red::<false>(node)
        }
    }

    /// Port of left_rotate, erl_ao_firstfit_alloc.c, OTP-29.1.1.
    #[inline(always)]
    fn rotate_left<const A: bool>(&self, root: &Cell<usize>, x: TNode<A>) {
        let y_key = x.right();
        let y = self.tn::<A>(y_key);
        let beta = y.left();
        x.set_right(beta);
        if beta != 0 {
            self.tn::<A>(beta).set_parent(x.key());
        }
        let parent = x.parent();
        y.set_parent(parent);
        if parent == 0 {
            root.set(y_key);
        } else {
            let p = self.tn::<A>(parent);
            if x.key() == p.left() {
                p.set_left(y_key);
            } else {
                p.set_right(y_key);
            }
        }
        y.set_left(x.key());
        x.set_parent(y_key);
        if A {
            y.set_max(x.max());
            let max = self.node_max_size(x);
            x.set_max(max);
        }
    }

    /// Port of right_rotate, erl_ao_firstfit_alloc.c, OTP-29.1.1.
    #[inline(always)]
    fn rotate_right<const A: bool>(&self, root: &Cell<usize>, x: TNode<A>) {
        let y_key = x.left();
        let y = self.tn::<A>(y_key);
        let beta = y.right();
        x.set_left(beta);
        if beta != 0 {
            self.tn::<A>(beta).set_parent(x.key());
        }
        let parent = x.parent();
        y.set_parent(parent);
        if parent == 0 {
            root.set(y_key);
        } else {
            let p = self.tn::<A>(parent);
            if x.key() == p.right() {
                p.set_right(y_key);
            } else {
                p.set_left(y_key);
            }
        }
        y.set_right(x.key());
        x.set_parent(y_key);
        if A {
            y.set_max(x.max());
            let max = self.node_max_size(x);
            x.set_max(max);
        }
    }

    #[inline(always)]
    fn node_max_size<const A: bool>(&self, x: TNode<A>) -> usize {
        let mut sz = x.size();
        let left = x.left();
        if left != 0 {
            sz = sz.max(self.tn::<A>(left).max());
        }
        let right = x.right();
        if right != 0 {
            sz = sz.max(self.tn::<A>(right).max());
        }
        sz
    }

    #[inline(always)]
    fn lower_max_size<const A: bool>(&self, node: TNode<A>, stop_at: usize) {
        let old_max = node.max();
        let new_max = self.node_max_size(node);
        if new_max < old_max {
            node.set_max(new_max);
            let mut x = node;
            loop {
                let parent = x.parent();
                if parent == stop_at {
                    break;
                }
                x = self.tn::<A>(parent);
                if x.max() != old_max {
                    break;
                }
                let max = self.node_max_size(x);
                x.set_max(max);
            }
        }
    }

    /// Port of tree_insert_fixup, erl_ao_firstfit_alloc.c, OTP-29.1.1.
    fn insert_fixup<const A: bool>(&self, root: &Cell<usize>, blk: TNode<A>) {
        let mut x = blk;
        loop {
            let parent = self.tn::<A>(x.parent());
            let grand = self.tn::<A>(parent.parent());
            if parent.key() == grand.left() {
                let y_key = grand.right();
                if self.red::<A>(y_key) {
                    self.tn::<A>(y_key).set_black();
                    parent.set_black();
                    grand.set_red();
                    x = grand;
                } else {
                    if x.key() == parent.right() {
                        x = parent;
                        self.rotate_left(root, x);
                    }
                    let parent = self.tn::<A>(x.parent());
                    let grand = self.tn::<A>(parent.parent());
                    parent.set_black();
                    grand.set_red();
                    self.rotate_right(root, grand);
                    break;
                }
            } else {
                let y_key = grand.left();
                if self.red::<A>(y_key) {
                    self.tn::<A>(y_key).set_black();
                    parent.set_black();
                    grand.set_red();
                    x = grand;
                } else {
                    if x.key() == parent.left() {
                        x = parent;
                        self.rotate_right(root, x);
                    }
                    let parent = self.tn::<A>(x.parent());
                    let grand = self.tn::<A>(parent.parent());
                    parent.set_black();
                    grand.set_red();
                    self.rotate_left(root, grand);
                    break;
                }
            }
            if !self.red::<A>(x.parent()) {
                break;
            }
        }
        self.tn::<A>(root.get()).set_black();
    }

    /// Port of replace, erl_ao_firstfit_alloc.c, OTP-29.1.1: `new` takes over every link, the color
    /// and the max of `old`. The block header of `new` is not changed.
    #[inline(always)]
    fn replace_tree_node<const A: bool>(&self, root: &Cell<usize>, old: TNode<A>, new: TNode<A>) {
        let parent = old.parent();
        if parent == 0 {
            root.set(new.key());
        } else {
            let p = self.tn::<A>(parent);
            if old.key() == p.left() {
                p.set_left(new.key());
            } else {
                p.set_right(new.key());
            }
        }
        let left = old.left();
        if left != 0 {
            self.tn::<A>(left).set_parent(new.key());
        }
        let right = old.right();
        if right != 0 {
            self.tn::<A>(right).set_parent(new.key());
        }
        new.set_flags(old.flags());
        new.set_parent(parent);
        new.set_right(right);
        new.set_left(left);
        if A {
            new.set_max(old.max());
        }
    }

    /// Port of rbt_delete, erl_ao_firstfit_alloc.c, OTP-29.1.1. The sentinel `null_x` of the C code
    /// is the pair (`x`, `x_parent`) here. The aoff `max_sz` is lowered right after the splice,
    /// where each walk stops as soon as an ancestor keeps its value.
    #[inline(never)]
    fn delete_tree_node<const A: bool>(&self, root: &Cell<usize>, z: TNode<A>) {
        let node = z.key();
        let z_right = z.right();
        let y = if z.left() == 0 || z_right == 0 {
            z
        } else {
            let mut y = self.tn::<A>(z_right);
            loop {
                let left = y.left();
                if left == 0 {
                    break y;
                }
                y = self.tn::<A>(left);
            }
        };
        let y_left = y.left();
        let x = if y_left != 0 { y_left } else { y.right() };
        let spliced_is_black = !y.is_red();
        let y_parent = y.parent();
        let mut x_parent = y_parent;
        if x != 0 {
            self.tn::<A>(x).set_parent(y_parent);
        }
        if y_parent == 0 {
            root.set(x);
        } else {
            let p = if y_parent == node {
                z
            } else {
                self.tn::<A>(y_parent)
            };
            if y.key() == p.left() {
                p.set_left(x);
            } else {
                p.set_right(x);
            }
            if A && y_parent != node {
                self.lower_max_size(p, if y.key() == node { 0 } else { node });
            }
        }
        if y.key() != node {
            self.replace_tree_node(root, z, y);
            if A {
                self.lower_max_size(y, 0);
            }
            if x_parent == node {
                x_parent = y.key();
            }
        }
        if spliced_is_black {
            self.delete_fixup::<A>(root, x, x_parent);
        }
    }

    /// The fixup loop of rbt_delete, erl_ao_firstfit_alloc.c, OTP-29.1.1.
    fn delete_fixup<const A: bool>(&self, root: &Cell<usize>, mut x: usize, mut x_parent: usize) {
        while x_parent != 0 && !self.red::<A>(x) {
            let parent = self.tn::<A>(x_parent);
            if x == parent.left() {
                let mut y = self.tn::<A>(parent.right());
                if y.is_red() {
                    y.set_black();
                    parent.set_red();
                    self.rotate_left(root, parent);
                    y = self.tn::<A>(parent.right());
                }
                let y_left = y.left();
                let y_right = y.right();
                if !self.red::<A>(y_left) && !self.red::<A>(y_right) {
                    y.set_red();
                    x = x_parent;
                    x_parent = parent.parent();
                } else {
                    if !self.red::<A>(y_right) {
                        self.tn::<A>(y_left).set_black();
                        y.set_red();
                        self.rotate_right(root, y);
                        y = self.tn::<A>(parent.right());
                    }
                    if parent.is_red() {
                        parent.set_black();
                        y.set_red();
                    }
                    self.tn::<A>(y.right()).set_black();
                    self.rotate_left(root, parent);
                    x = root.get();
                    break;
                }
            } else {
                let mut y = self.tn::<A>(parent.left());
                if y.is_red() {
                    y.set_black();
                    parent.set_red();
                    self.rotate_right(root, parent);
                    y = self.tn::<A>(parent.left());
                }
                let y_right = y.right();
                let y_left = y.left();
                if !self.red::<A>(y_right) && !self.red::<A>(y_left) {
                    y.set_red();
                    x = x_parent;
                    x_parent = parent.parent();
                } else {
                    if !self.red::<A>(y_left) {
                        self.tn::<A>(y_right).set_black();
                        y.set_red();
                        self.rotate_left(root, y);
                        y = self.tn::<A>(parent.left());
                    }
                    if parent.is_red() {
                        parent.set_black();
                        y.set_red();
                    }
                    self.tn::<A>(y.left()).set_black();
                    self.rotate_right(root, parent);
                    x = root.get();
                    break;
                }
            }
        }
        if x != 0 {
            self.tn::<A>(x).set_black();
        }
    }

    // Checks the free indexes as `check_tree` / `check_block` do in erl_bestfit_alloc.c,
    // erl_ao_firstfit_alloc.c and erl_goodfit_alloc.c, OTP-29.1.1.
    fn tree_free_blocks(&self) -> HashSet<usize> {
        fn walk(
            allocator: &AllctrState,
            node: usize,
            parent: usize,
            lower: Option<(usize, usize)>,
            upper: Option<(usize, usize)>,
            seen: &mut HashSet<usize>,
        ) -> usize {
            if node == 0 {
                return 1;
            }
            if !seen.insert(node) {
                allocator_abort("Repeated node in free block tree");
            }
            let block = allocator.blk(node);
            if block.allocated
                || allocator.node_word(node, TREE_PARENT_WORD) != parent
                || (allocator.node_word(node, TREE_FLAGS_WORD) & TREE_NODE != 0)
                    != matches!(
                        allocator.strategy.blk_flavor(),
                        Strategy::BestFit | Strategy::AoffCbf
                    )
            {
                allocator_abort("Invalid free block tree node or parent");
            }
            let key = match allocator.strategy.blk_flavor() {
                Strategy::Aoff => (0, node),
                Strategy::AoffCbf => (block.size, 0),
                _ => (block.size, node),
            };
            if lower.is_some_and(|bound| key <= bound) || upper.is_some_and(|bound| key >= bound) {
                allocator_abort("Invalid free block tree ordering");
            }
            let left = allocator.node_word(node, TREE_LEFT_WORD);
            let right = allocator.node_word(node, TREE_RIGHT_WORD);
            let red = allocator.is_red(node);
            if red && (allocator.is_red(left) || allocator.is_red(right)) {
                allocator_abort("Consecutive red nodes in free block tree");
            }
            if matches!(
                allocator.strategy.blk_flavor(),
                Strategy::BestFit | Strategy::AoffCbf
            ) {
                let mut list = allocator.node_word(node, BF_NEXT_WORD);
                let mut previous = node;
                while list != 0 {
                    if !seen.insert(list) {
                        allocator_abort("Repeated node in same-size free block list");
                    }
                    let entry = allocator.blk(list);
                    if entry.allocated
                        || entry.size != block.size
                        || allocator.node_word(list, TREE_FLAGS_WORD) & TREE_NODE != 0
                        || allocator.node_word(list, TREE_PARENT_WORD) != previous
                    {
                        allocator_abort("Invalid same-size free block list node");
                    }
                    previous = list;
                    list = allocator.node_word(list, BF_NEXT_WORD);
                }
            }
            let left_height = walk(allocator, left, node, lower, Some(key), seen);
            let right_height = walk(allocator, right, node, Some(key), upper, seen);
            if left_height != right_height {
                allocator_abort("Invalid free block tree height");
            }
            left_height + usize::from(!red)
        }
        let mut seen = HashSet::default();
        match self.strategy {
            Strategy::GoodFit => {
                let mut nodes = HashSet::default();
                for bucket in 0..self.goodfit_heads.len() {
                    for node in self.list_nodes(FreeListId::Bucket(bucket)) {
                        if !nodes.insert(node) {
                            allocator_abort("Repeated node in goodfit free block lists");
                        }
                    }
                }
                return nodes;
            }
            Strategy::Afit => {
                let nodes = self.list_nodes(FreeListId::Afit);
                let set = nodes.iter().copied().collect::<HashSet<_>>();
                if set.len() != nodes.len() {
                    allocator_abort("Repeated node in afit free block list");
                }
                return set;
            }
            _ => {}
        }
        let roots: Vec<usize> = if is_aoff(self.strategy) {
            self.carriers_of(self.mbc_list)
                .into_iter()
                .filter(|c| c.size() > 0)
                .map(|carrier| carrier.aoff_root().get())
                .collect()
        } else {
            vec![self.free_root.get()]
        };
        for root in roots {
            if root != 0 && self.is_red(root) {
                allocator_abort("Red root in free block tree");
            }
            walk(self, root, 0, None, None, &mut seen);
        }
        seen
    }

    /// Destroys a carrier whose only block was just freed and never linked into a free index.
    ///
    /// Port of destroy_carrier, erl_alloc_util.c, OTP-29.1.1: `unlink_carrier`, `remove_mbc`,
    /// the carrier statistics, then the mapping goes back.
    fn remove_carrier(&mut self, crr: CarrierRef) {
        let (sbc, mseg, size) = (crr.is_sbc(), crr.is_mseg(), crr.size());
        self.carrier_removed(sbc, mseg, size);
        self.unlink_and_release_carrier(crr);
    }

    /// Unlinks and releases a carrier whose counters have already been updated.
    // Port of `unlink_carrier` and `dealloc_carrier`, erl_alloc_util.c, OTP-29.1.1.
    fn unlink_and_release_carrier(&mut self, crr: CarrierRef) {
        let sbc = crr.is_sbc();
        if !sbc && is_aoff(self.strategy) {
            self.aoff_remove_mbc(crr);
        }
        self.unlink_carrier(sbc, crr);
        self.release_carrier(crr);
    }

    /// Port of set_new_allctr_abandon_limit, erl_alloc_util.c, OTP-29.1.1.
    #[inline(always)]
    fn set_new_allctr_abandon_limit(&mut self) {
        self.abandon_limit = percent_limit(self.cstats(false).curr().size, self.options.acul);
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

// Port of erts/emulator/beam/erl_alloc_util.c (ErtsMemDiscardRegion), OTP-29.1.1.
struct MemDiscardRegion {
    start: usize,
    size: usize,
}

impl MemDiscardRegion {
    // Port of erts/emulator/beam/erl_alloc_util.c (mem_discard_finish), OTP-29.1.1.
    fn finish(&self) {
        let page = page_size();
        if self.size > page {
            let align_offset = page - (self.start & (page - 1));
            let size = (self.size - align_offset) & !(page - 1);
            if size != 0 {
                crate::raw::mmap::erts_mem_discard(
                    self.start + align_offset,
                    size,
                    ERTS_MADVISE_DISCARD_ADVICE.load(Ordering::Relaxed),
                );
            }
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

/// Returns OTP goodfit's four linear bucket regions' bucket index.
/// Port of BKT_IX_, erl_goodfit_alloc.c:101-115, OTP-29.1.1.
const GF_MIN_BLOCK: usize = 40;
const GF_QUARTER: usize = 64;
const GF_A: usize = 8;
const GF_B: usize = 128;
const GF_C: usize = 768;
const GF_MAX_A: usize = GF_MIN_BLOCK + GF_QUARTER * GF_A - 1;
const GF_MIN_B: usize = GF_MAX_A + 1;
const GF_MAX_B: usize = GF_MIN_B + GF_QUARTER * GF_B - 1;
const GF_MIN_C: usize = GF_MAX_B + 1;
const GF_MAX_C: usize = GF_MIN_C + GF_QUARTER * GF_C - 1;
const GF_MIN_D: usize = GF_MAX_C + 1;

/// Region D bucket interval for `sbct`, computed once per allocator like `bkt_intrvl_d`.
/// Port of erts_gfalc_start, erl_goodfit_alloc.c:236-247, OTP-29.1.1.
fn goodfit_interval_d(sbct: usize) -> usize {
    const QUARTER: usize = GF_QUARTER;
    const C: usize = GF_C;
    let min_d = GF_MIN_D;
    if sbct > min_d - 1 {
        let raw = 3usize
            .saturating_mul(sbct.saturating_sub(min_d + 1))
            .checked_div(QUARTER - 1)
            .unwrap_or(usize::MAX)
            .div_ceil(2);
        align_const(raw.max(C))
    } else {
        C
    }
}

/// `NO_OF_BKTS` (erl_goodfit_alloc.c): `1 << NO_OF_BKT_IX_BITS`.
pub(crate) const NO_OF_BKTS: usize = 256;
/// `SUB_MASK_IX_SHIFT` (erl_goodfit_alloc.c, 64-bit `UWord`).
const SUB_MASK_IX_SHIFT: usize = 6;
/// `MAX_SUB_MASK_IX` (erl_goodfit_alloc.c).
const MAX_SUB_MASK_IX: usize = (NO_OF_BKTS >> SUB_MASK_IX_SHIFT) - 1;

/// `BucketMask_t`: `main` has bit `i` set when `sub[i]` has any bucket bit set.
// Port of erts/emulator/beam/erl_goodfit_alloc.h (BucketMask_t), OTP-29.1.1.
#[derive(Clone, Copy, Default)]
pub(crate) struct BucketMask {
    main: usize,
    sub: [usize; MAX_SUB_MASK_IX + 1],
}

impl BucketMask {
    /// `SET_BKT_MASK_IX`.
    #[inline(always)]
    fn set(&mut self, ix: usize) {
        let smix = ix >> SUB_MASK_IX_SHIFT;
        self.main |= 1 << smix;
        self.sub[smix] |= 1 << (ix & ((1 << SUB_MASK_IX_SHIFT) - 1));
    }

    /// `UNSET_BKT_MASK_IX`.
    #[inline(always)]
    fn unset(&mut self, ix: usize) {
        let smix = ix >> SUB_MASK_IX_SHIFT;
        self.sub[smix] &= !(1 << (ix & ((1 << SUB_MASK_IX_SHIFT) - 1)));
        if self.sub[smix] == 0 {
            self.main &= !(1 << smix);
        }
    }

    /// `find_bucket`: the first non-empty bucket at or above `min_index`. `GET_MIN_BIT`'s
    /// binary search for the lowest set bit is the bit's trailing-zero count.
    // Port of erts/emulator/beam/erl_goodfit_alloc.c (find_bucket), OTP-29.1.1.
    pub(crate) fn find_bucket(&self, min_index: usize) -> Option<usize> {
        let mut sub_mask_ix = min_index >> SUB_MASK_IX_SHIFT;
        if sub_mask_ix > MAX_SUB_MASK_IX || self.main & (!0usize << sub_mask_ix) == 0 {
            return None;
        }
        let mut sub_bkt_ix = min_index & ((1 << SUB_MASK_IX_SHIFT) - 1);
        if self.main & (1 << sub_mask_ix) == 0
            || self.sub[sub_mask_ix] & (!0usize << sub_bkt_ix) == 0
        {
            sub_mask_ix += 1;
            sub_bkt_ix = 0;
            if sub_mask_ix > MAX_SUB_MASK_IX || self.main & (!0usize << sub_mask_ix) == 0 {
                return None;
            }
            sub_mask_ix = (self.main & (!0usize << sub_mask_ix)).trailing_zeros() as usize;
        }
        let bits = self.sub[sub_mask_ix] & (!0usize << sub_bkt_ix);
        Some((sub_mask_ix << SUB_MASK_IX_SHIFT) | bits.trailing_zeros() as usize)
    }
}

/// `BKT_MIN_SZ_`: the smallest block size of bucket `ix`.
// Port of erts/emulator/beam/erl_goodfit_alloc.c (BKT_MIN_SZ_), OTP-29.1.1.
pub(crate) fn bkt_min_sz(interval_d: usize, ix: usize) -> usize {
    if ix < GF_QUARTER {
        ix * GF_A + GF_MIN_BLOCK
    } else if ix < 2 * GF_QUARTER {
        (ix - GF_QUARTER) * GF_B + GF_MIN_B
    } else if ix < 3 * GF_QUARTER {
        (ix - 2 * GF_QUARTER) * GF_C + GF_MIN_C
    } else {
        (ix - 3 * GF_QUARTER) * interval_d + GF_MIN_D
    }
}

/// `allctr->creating_mbc` / `allctr->destroying_mbc`: `void (*)(Allctr_t *, Carrier_t *)`.
pub(crate) type MbcHook = extern "C" fn(usize, usize);

/// `update_last_aux_mbc`, goodfit's `creating_mbc` and `destroying_mbc`.
// Port of erts/emulator/beam/erl_goodfit_alloc.c (update_last_aux_mbc), OTP-29.1.1.
extern "C" fn update_last_aux_mbc(allctr: usize, _mbc: usize) {
    crate::raw::with_allctr_state(allctr, |state| {
        let last = state.mbc_list.last;
        if state.last_aux_mbc_start != last {
            if last != 0 && state.main_carrier != last {
                state.last_aux_mbc_start = last;
                state.last_aux_mbc_end = last + AllctrState::crr_unlinked(last).size();
            } else {
                state.last_aux_mbc_start = 0;
                state.last_aux_mbc_end = 0;
            }
        }
    });
}

/// `aoff_creating_mbc`, the aoff strategies' `creating_mbc`.
// Port of erts/emulator/beam/erl_ao_firstfit_alloc.c (aoff_creating_mbc), OTP-29.1.1.
extern "C" fn aoff_creating_mbc(allctr: usize, crr: usize) {
    crate::raw::with_allctr_carrier(allctr, crr, |state, crr| state.aoff_creating_mbc(crr));
}

#[inline(always)]
pub(crate) fn goodfit_bucket(size: usize, interval_d: usize) -> usize {
    let max_d = GF_MIN_D.saturating_add(GF_QUARTER.saturating_mul(interval_d) - 1);
    if size <= GF_MAX_A {
        (size.saturating_sub(GF_MIN_BLOCK)) / GF_A
    } else if size <= GF_MAX_B {
        GF_QUARTER + (size - GF_MIN_B) / GF_B
    } else if size <= GF_MAX_C {
        2 * GF_QUARTER + (size - GF_MIN_C) / GF_C
    } else if size <= max_d {
        3 * GF_QUARTER + (size - GF_MIN_D) / interval_d
    } else {
        255
    }
}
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
