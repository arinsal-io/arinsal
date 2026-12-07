//! Port of erts/emulator/beam/erl_alloc_util.c and erl_ao_firstfit_alloc.c, OTP-29.1.1.
//! `tn` turns an intrusive allocator tree link into its node pointer.

use crate::mseg::{CallCount, MsegOptions, Segment, SegmentFlags, with_mseg_opt};
use crate::raw::{CarrierRef, MapError, NODE_WORDS, NodeRef, RawRegion, WordView, page_size};
use std::cell::Cell;
use std::collections::HashSet as StdHashSet;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

mod cpool;

use crate::ddq::{DdStatus, DdTail};
pub(crate) use cpool::{CarrierPool, CpoolStat, get_used_allctr_cpool, homecoming_carrier};
use cpool::{carrier_list_link, carrier_list_relink, carrier_list_unlink};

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
const ALIGN: usize = 8;
/// Allocated block header size (`ABLK_HDR_SZ = offsetof(Block_t, u)` = 8 B on 64-bit).
/// Port of erts/emulator/beam/erl_alloc_util.c:202 (`ABLK_HDR_SZ`), OTP-29.1.1.
pub(crate) const BLOCK_HEADER: usize = WORD;
/// Allocation origin tag size (`sizeof(alcu_atag_t) == sizeof(UWord[2])` = 16 B on 64-bit).
/// Port of erts/emulator/beam/erl_alloc_util.c:169,213,816 (`BLK_ATAG_SZ`), OTP-29.1.1.
pub(crate) const ATAG_SIZE: usize = 2 * WORD;
/// Atom index of `am_system`, verified against `arinsal_term::atoms::SYSTEM` at compile time.
pub const AM_SYSTEM_ATOM_INDEX: u32 = 688;
/// Number of low bits reserved in `alcu_atag_t.packed` for `ERTS_ALC_T2N(type)` (`ERTS_ALC_N_BITS`).
// Port of erts/emulator/beam/erl_alloc_util.c:171-193, OTP-29.1.1.
const ERTS_ALC_N_BITS: u32 = 8;
const ERTS_ALC_N_MASK: usize = (1usize << ERTS_ALC_N_BITS) - 1;
const MAX_ATAG_ATOM_ID: usize = usize::MAX >> ERTS_ALC_N_BITS;
/// Yield between carriers once this many blocks have been processed (`BLOCKSCAN_REDUCTIONS`).
// Port of erts/emulator/beam/erl_alloc_util.c:7083-7087 (`BLOCKSCAN_REDUCTIONS`), OTP-29.1.1.
#[cfg(debug_assertions)]
pub const BLOCKSCAN_REDUCTIONS: isize = 400;
/// Yield between carriers once this many blocks have been processed (`BLOCKSCAN_REDUCTIONS`).
// Port of erts/emulator/beam/erl_alloc_util.c:7083-7087 (`BLOCKSCAN_REDUCTIONS`), OTP-29.1.1.
#[cfg(not(debug_assertions))]
pub const BLOCKSCAN_REDUCTIONS: isize = 8000;
/// Maximum blocks scanned in one carrier before bailing out (`BLOCKSCAN_BAILOUT_THRESHOLD`).
// Port of erts/emulator/beam/erl_alloc_util.c:7091, OTP-29.1.1.
const BLOCKSCAN_BAILOUT_THRESHOLD: usize = 16000;

/// Current / next phase of an `alcu_blockscan` state machine.
// Port of erts/emulator/beam/erl_alloc_util.c:7102-7103 (`blockscan_t.{current_op,next_op}`),
// OTP-29.1.1.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlockscanOp {
    /// `blockscan_sweep_cpool`
    SweepCpool,
    /// `blockscan_sweep_mbcs`
    SweepMbcs,
    /// `blockscan_sweep_sbcs`
    SweepSbcs,
    /// `blockscan_finish`
    Finish,
}

/// Yielding carrier-scan cursor and alternating dummy carriers (`blockscan_t` cursor fields).
// Port of erts/emulator/beam/erl_alloc_util.c:7093-7126 (`blockscan_t`), OTP-29.1.1.
pub(crate) struct BlockscanCursor {
    pub(crate) current_op: Option<BlockscanOp>,
    pub(crate) next_op: Option<BlockscanOp>,
    pub(super) cpool_cursor: usize,
    clist_cursor: usize,
    dummy_carriers: Box<[crate::raw::DummyCarrier; 2]>,
    dummy_index: usize,
    #[cfg(debug_assertions)]
    linked_in_cpool: bool,
    #[cfg(debug_assertions)]
    linked_in_clist: bool,
}

impl BlockscanCursor {
    /// Initialize dummy cursor carriers for `owner` and pick the initial sweep op
    /// (`blockscan_dispatch`, erl_alloc_util.c:7453-7465).
    pub(crate) fn new(owner: usize, cpool_enabled: bool) -> Self {
        let dummy_carriers = Box::new([
            crate::raw::DummyCarrier::new(),
            crate::raw::DummyCarrier::new(),
        ]);
        for dummy in dummy_carriers.iter() {
            cpool::init_dummy_carrier(owner, dummy.carrier_ref());
        }
        Self {
            current_op: None,
            next_op: Some(if cpool_enabled {
                BlockscanOp::SweepCpool
            } else {
                BlockscanOp::SweepMbcs
            }),
            cpool_cursor: 0,
            clist_cursor: 0,
            dummy_carriers,
            dummy_index: 0,
            #[cfg(debug_assertions)]
            linked_in_cpool: false,
            #[cfg(debug_assertions)]
            linked_in_clist: false,
        }
    }

    #[inline(always)]
    fn dummy_carrier(&self) -> CarrierRef {
        self.dummy_carriers[self.dummy_index].carrier_ref()
    }

    #[inline(always)]
    pub(super) fn dummy_cpool(&self) -> crate::raw::CpoolRef {
        self.dummy_carriers[self.dummy_index].cpool_ref(cpool::CPOOL_BYTE)
    }

    #[inline(always)]
    pub(super) fn flip_dummy(&mut self) {
        self.dummy_index ^= 1;
    }

    #[inline(always)]
    pub(super) fn mark_cpool_linked(&mut self) {
        #[cfg(debug_assertions)]
        {
            debug_assert!(!self.linked_in_cpool);
            self.linked_in_cpool = true;
        }
    }

    #[inline(always)]
    pub(super) fn mark_cpool_unlinked(&mut self) {
        #[cfg(debug_assertions)]
        {
            debug_assert!(self.linked_in_cpool);
            self.linked_in_cpool = false;
        }
    }
}

#[cfg(debug_assertions)]
impl Drop for BlockscanCursor {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            debug_assert!(
                !self.linked_in_cpool,
                "BlockscanCursor dropped while dummy carrier still linked in cpool"
            );
            debug_assert!(
                !self.linked_in_clist,
                "BlockscanCursor dropped while dummy carrier still linked in carrier list"
            );
        }
    }
}

/// Global flag enabled when any allocator is configured with `+M<S>atags code`.
// Port of erts/emulator/beam/erl_alloc_util.c:800 (`erts_alcu_enable_code_atags`), OTP-29.1.1.
static ERTS_ALCU_ENABLE_CODE_ATAGS: AtomicBool = AtomicBool::new(false);

/// Whether code allocation tags (`+M<S>atags code`) are enabled for the emulator.
// Port of erts/emulator/beam/erl_alloc_util.h:187 (`erts_alcu_enable_code_atags`), OTP-29.1.1.
#[inline(always)]
pub fn erts_alcu_enable_code_atags() -> bool {
    ERTS_ALCU_ENABLE_CODE_ATAGS.load(Ordering::Relaxed)
}

/// Enable code allocation tags (`erts_alcu_enable_code_atags = 1`).
// Port of erts/emulator/beam/erl_alloc.c:1411 (`+M<S>atags code`), OTP-29.1.1.
pub(crate) fn set_code_atags_enabled() {
    ERTS_ALCU_ENABLE_CODE_ATAGS.store(true, Ordering::Relaxed);
}

/// Per-block allocation origin tag stored at the end of a tagged block (`alcu_atag_t`).
// Port of erts/emulator/beam/erl_alloc_util.c:166-193 (`alcu_atag_t`), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AlcuAtag {
    /// Packed identifying atom index (`>> ERTS_ALC_N_BITS`) and `ERTS_ALC_T2N(type)`.
    pub packed: usize,
    /// `THE_NON_VALUE` (0), internal pid, internal port, or continuation pointer (`make_cp(p->i)`).
    pub term: u64,
}

const _: () = {
    assert!(std::mem::size_of::<AlcuAtag>() == ATAG_SIZE);
    assert!(std::mem::offset_of!(AlcuAtag, packed) == 0);
    assert!(std::mem::offset_of!(AlcuAtag, term) == WORD);
};

impl AlcuAtag {
    /// Atom index of the identifying NIF/driver or `system` (`ATAG_PACKED_ID`).
    #[inline(always)]
    pub const fn id_atom_index(self) -> u32 {
        (self.packed >> ERTS_ALC_N_BITS) as u32
    }

    /// Allocation type number `ERTS_ALC_T2N(type)` (`ATAG_PACKED_TYPE`).
    #[inline(always)]
    pub const fn type_number(self) -> usize {
        self.packed & ERTS_ALC_N_MASK
    }
}

/// Write the allocation origin tag at the end of the allocated block whose payload starts at
/// `payload`, and set `ATAG_BLK_HDR_FLG` in its header word.
///
/// Attribution priority matches `erl_alloc_util.c:802-854` (`set_alloc_tag`):
/// 1. Default `id = am_system`, `term = THE_NON_VALUE`.
/// 2. If `esdp->current_nif` is set and its module is still loaded, `id = mod->module`.
/// 3. If `esdp->current_port` is set (takes precedence over `current_process` during immediate
///    driver calls), `id = p->drv_ptr->name_atom` and `term = p->common.id`.
/// 4. Else if `esdp->current_process` is set, `term = make_cp(p->i)` when `atags > 1`, else
///    `term = p->common.id`.
// Port of erts/emulator/beam/erl_alloc_util.c:802-854 (`set_alloc_tag`), OTP-29.1.1.
#[inline(never)]
pub(crate) fn set_alloc_tag(
    atags: u8,
    payload: *mut u64,
    allocation_type: crate::typed::ErtsAlcType,
) {
    debug_assert!(!payload.is_null());
    debug_assert!(atags != 0);
    let code_atags = atags > 1;
    debug_assert!(!code_atags || erts_alcu_enable_code_atags());
    let (id, term) = arinsal_erts_process::current_alloc_origin(code_atags, AM_SYSTEM_ATOM_INDEX);

    let atom_id = if (id as usize) <= MAX_ATAG_ATOM_ID {
        id as usize
    } else {
        AM_SYSTEM_ATOM_INDEX as usize
    };
    let type_num = allocation_type.type_index();
    debug_assert!(type_num <= ERTS_ALC_N_MASK);
    let packed = (atom_id << ERTS_ALC_N_BITS) | (type_num & ERTS_ALC_N_MASK);
    crate::raw::write_block_alloc_tag(payload, AlcuAtag { packed, term });
}
const FOOTER: usize = WORD;
/// Number of `alloc_util` allocators (`temp_alloc` through `test_alloc`).
pub const ALLOCATOR_COUNT: usize = 11;

/// Snapshot of one scanned carrier (`chist_node_t`), collected by `gather_cinfo_scan`.
// Port of erts/emulator/beam/erl_alloc_util.c:8002-8016 (`chist_node_t`), OTP-29.1.1.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CarrierInfoNode {
    /// Total carrier size in bytes (`CARRIER_SZ(carrier)`).
    pub carrier_size: usize,
    /// Unscanned bytes if scanning hit `BLOCKSCAN_BAILOUT_THRESHOLD`.
    pub unscanned_size: usize,
    /// Whether `ERTS_CRR_ALCTR_FLG_IN_POOL` was set on `carrier->allctr` (excluding `BUSY`).
    pub in_pool: bool,
    /// Per-allocator live block counts (`carrier->cpool.blocks`, or `1` at `alloc_ix` for SBC).
    pub alloc_count: [usize; ALLOCATOR_COUNT],
    /// Per-allocator live block sizes (`carrier->cpool.blocks_size`, or `carrier_size` for SBC).
    pub alloc_size: [usize; ALLOCATOR_COUNT],
    /// Free-block size histogram (`hist_slot_count` entries).
    pub free_histogram: Vec<usize>,
}
const FREE: usize = 1;
const PREV_FREE: usize = 2;
const LAST: usize = 4;
const SBC_BLK_HDR_FLG: usize = FREE | PREV_FREE | LAST;
const SBC: usize = 2;
const MSEG_CARRIER: usize = 1;
const CARRIER_FLAGS: usize = ALIGN - 1;
pub(crate) const HIGH_BIT: usize = 1usize << (usize::BITS - 1);
const BLOCK_FLAGS: usize = CARRIER_FLAGS | HIGH_BIT;

/// Superaligned multiblock carrier geometry and allocated-block offset bit-packing.
/// Port of erts/emulator/beam/erl_alloc_util.h:331-358 and erl_alloc_util.c:255, OTP-29.1.1.
const SACRR_UNIT_SHIFT: u32 = crate::raw::ERTS_MMAP_SUPERALIGNED_BITS;
const SACRR_UNIT_SZ: usize = 1usize << SACRR_UNIT_SHIFT;
const SACRR_UNIT_MASK: usize = !0usize << SACRR_UNIT_SHIFT;
const MBC_ABLK_OFFSET_BITS: u32 = 23;
const MBC_ABLK_OFFSET_SHIFT: u32 = usize::BITS - 1 - MBC_ABLK_OFFSET_BITS;
const MBC_ABLK_OFFSET_MASK: usize = ((1usize << MBC_ABLK_OFFSET_BITS) - 1) << MBC_ABLK_OFFSET_SHIFT;
pub(crate) const MBC_ABLK_SZ_MASK: usize = !MBC_ABLK_OFFSET_MASK & !BLOCK_FLAGS;
const MBC_FBLK_SZ_MASK: usize = !BLOCK_FLAGS;
pub(crate) const SBC_BLK_SZ_MASK: usize = !BLOCK_FLAGS;
const MBC_SZ_MAX_LIMIT: usize = ((1usize << MBC_ABLK_OFFSET_BITS) - 1) << SACRR_UNIT_SHIFT;
const CPOOL_MAX_DISABLE_ABANDON: i32 = 1000;

// Port of ERTS_CT_ASSERTs in erts_alcu_start, erl_alloc_util.c:6713-6718, OTP-29.1.1.
const _: () = {
    assert!(MBC_ABLK_OFFSET_MASK & MBC_ABLK_SZ_MASK == 0);
    assert!(MBC_ABLK_OFFSET_MASK & BLOCK_FLAGS == 0);
    assert!(MBC_ABLK_SZ_MASK & BLOCK_FLAGS == 0);
    assert!(MBC_FBLK_SZ_MASK & BLOCK_FLAGS == 0);
    assert!(SBC_BLK_SZ_MASK & BLOCK_FLAGS == 0);
};

const TREE_NODE: usize = 1;
const RED: usize = 2;
const TREE_FLAGS_WORD: usize = 2;
const TREE_PARENT_WORD: usize = 3;
const TREE_LEFT_WORD: usize = 4;
const TREE_RIGHT_WORD: usize = 5;
const BF_NEXT_WORD: usize = 6;
const AOFF_PARENT_WORD: usize = 2;
const AOFF_LEFT_WORD: usize = 3;
const AOFF_RIGHT_WORD: usize = 4;
const AOFF_FLAGS_WORD: usize = 5;
// GFFreeBlock_t / AFFreeBlock_t `prev` and `next` follow the free block header and carrier words.
// Port of erts/emulator/beam/erl_goodfit_alloc.c:139 (GFFreeBlock_t) and erl_afit_alloc.c:43, OTP-29.1.1.
const LIST_PREV_WORD: usize = 2;
const LIST_NEXT_WORD: usize = 3;

/// Free-block / homecoming `Block_t` prefix (`bhdr` + `u.carrier` when free; allocated blocks
/// overlap `u.udata__` with `carrier` so `ABLK_HDR_SZ == WORD`).
/// Port of `Block_t`, erts/emulator/beam/erl_alloc_util.h:373-383, OTP-29.1.1.
#[allow(dead_code)]
#[repr(C)]
struct BlockLayout {
    header: usize,
    carrier: usize,
}

#[allow(dead_code)]
#[repr(C)]
struct AoffNodeLayout {
    block: BlockLayout,
    parent: usize,
    left: usize,
    right: usize,
    flags: u32,
    max_size: u32,
    next_or_birth: usize,
}

#[allow(dead_code)]
#[repr(C)]
struct CarrierPoolLayout {
    homecoming: BlockLayout,
    next: usize,
    prev: usize,
    original_allocator: usize,
    thread_progress: u64,
    max_size: usize,
    abandon_limit: usize,
    discard_limit: usize,
    blocks: [usize; ALLOCATOR_COUNT],
    blocks_size: [usize; ALLOCATOR_COUNT],
    total_blocks_size: usize,
    state: u32,
    pooled_tree_node: AoffNodeLayout,
}

#[allow(dead_code)]
#[repr(C)]
pub(crate) struct CarrierLayout {
    header: usize,
    next: usize,
    prev: usize,
    allocator: usize,
    cpool: CarrierPoolLayout,
    aoff_tree_node: AoffNodeLayout,
    root: usize,
    blk_order: u32,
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
        }
    }
}

/// Byte size of a dummy `Carrier_t` used as a yielding blockscan cursor.
pub(crate) const DUMMY_CARRIER_SIZE: usize = std::mem::size_of::<CarrierLayout>();

const CARRIER_ALLCTR_WORD: usize = std::mem::offset_of!(CarrierLayout, allocator) / WORD;
const CRR_NEXT_BYTE: usize = std::mem::offset_of!(CarrierLayout, next);
const CRR_PREV_BYTE: usize = std::mem::offset_of!(CarrierLayout, prev);
const CPOOL_ORIG_ALLCTR_BYTE: usize = std::mem::offset_of!(CarrierLayout, cpool.original_allocator);
const CPOOL_BLOCKS_BYTE: usize = std::mem::offset_of!(CarrierLayout, cpool.blocks);
const CPOOL_BLOCKS_SIZE_BYTE: usize = std::mem::offset_of!(CarrierLayout, cpool.blocks_size);
const AOFF_ROOT_WORD: usize = (std::mem::offset_of!(CarrierLayout, root)) / WORD;
const AOFF_BLK_ORDER_WORD: usize = (std::mem::offset_of!(CarrierLayout, blk_order)) / WORD;
const AOFF_ROOT_BYTE: usize = AOFF_ROOT_WORD * WORD;
const CPOOL_TOTAL_BLOCKS_SIZE_BYTE: usize =
    std::mem::offset_of!(CarrierLayout, cpool.total_blocks_size);
const CPOOL_ABANDON_LIMIT_BYTE: usize = std::mem::offset_of!(CarrierLayout, cpool.abandon_limit);
const CPOOL_DISCARD_LIMIT_BYTE: usize = std::mem::offset_of!(CarrierLayout, cpool.discard_limit);
const MBC_HEADER: usize = std::mem::offset_of!(CarrierLayout, aoff_tree_node);
const AOFF_MBC_HEADER: usize = std::mem::size_of::<CarrierLayout>();
const SBC_HEADER: usize =
    align_const(std::mem::offset_of!(CarrierLayout, cpool) + BLOCK_HEADER) - BLOCK_HEADER;
const LIST_NODE_SIZE: usize = std::mem::size_of::<BlockLayout>() + 2 * WORD;
const RB_NODE_SIZE: usize = std::mem::size_of::<BlockLayout>() + 4 * WORD;
const BF_NODE_SIZE: usize = RB_NODE_SIZE + WORD;

/// Port of `IS_SBC_BLK`, erts/emulator/beam/erl_alloc_util.h:424, OTP-29.1.1.
#[inline(always)]
pub(crate) const fn is_sbc_blk_hdr(bhdr: usize) -> bool {
    (bhdr & SBC_BLK_HDR_FLG) == SBC_BLK_HDR_FLG
}

/// Port of `BLK_CARRIER_OFFSET` and `SET_MBC_ABLK_HDR`,
/// erts/emulator/beam/erl_alloc_util.c:257-262, OTP-29.1.1.
#[inline(always)]
fn mbc_ablk_hdr(blk: usize, crr: usize, sz: usize, flags: usize) -> usize {
    debug_assert_eq!(sz & !MBC_ABLK_SZ_MASK, 0);
    debug_assert_eq!(flags & (!BLOCK_FLAGS | FREE), 0);
    debug_assert_eq!(crr & !SACRR_UNIT_MASK, 0);
    let carrier_offset = (blk - crr) >> SACRR_UNIT_SHIFT;
    debug_assert!(carrier_offset < (1usize << MBC_ABLK_OFFSET_BITS));
    sz | flags | (carrier_offset << MBC_ABLK_OFFSET_SHIFT)
}

/// Port of `ABLK_TO_MBC`, erts/emulator/beam/erl_alloc_util.h:432-436, OTP-29.1.1.
#[inline(always)]
pub(crate) const fn ablk_to_mbc(blk: usize, bhdr: usize) -> usize {
    let unit_floor = blk & SACRR_UNIT_MASK;
    let byte_offset = ((bhdr & !BLOCK_FLAGS) >> MBC_ABLK_OFFSET_SHIFT) << SACRR_UNIT_SHIFT;
    unit_floor.wrapping_sub(byte_offset)
}

/// Port of `BLK_TO_SBC`, erts/emulator/beam/erl_alloc_util.c:449-450, OTP-29.1.1.
#[inline(always)]
pub(crate) const fn blk_to_sbc(blk: usize) -> usize {
    blk - SBC_HEADER
}

/// `ERTS_CRR_ALCTR_FLG_IN_POOL`: the carrier is in the carrier pool (or on its way home) and
/// its owner word names the instance that abandoned it.
///
/// Port of erts/emulator/beam/erl_alloc_util.c:423-428 (ERTS_CRR_ALCTR_FLG_*), OTP-29.1.1. erts
/// keeps the flags in the low bits of the aligned `Allctr_t *` stored in `crr->allctr`; the owner
/// address is naturally aligned for all three flag bits.
pub(crate) const CRR_ALCTR_FLG_IN_POOL: usize = 1 << 0;
/// `ERTS_CRR_ALCTR_FLG_HOMECOMING`: the carrier was abandoned by another instance and is being
/// sent back to the instance named in the owner word.
pub(crate) const CRR_ALCTR_FLG_HOMECOMING: usize = 1 << 2;
/// `ERTS_CRR_ALCTR_FLG_MASK` (IN_POOL, BUSY and HOMECOMING).
const CRR_ALCTR_FLG_MASK: usize = 0b111;

/// The `crr->allctr` word of a carrier owned by `instance` with `flags` set.
#[inline(always)]
pub(crate) const fn crr_allctr_word(owner: usize, flags: usize) -> u64 {
    debug_assert!(owner & CRR_ALCTR_FLG_MASK == 0);
    (owner | flags) as u64
}

/// A live block as `get_used_allctr` sees it from its payload address.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct UsedBlock {
    allctr: usize,
    /// Carrier address (`ABLK_TO_MBC` / `BLK_TO_SBC`).
    pub(crate) carrier: usize,
    /// Block address (`UMEM2BLK`).
    pub(crate) blk: u64,
    /// Payload capacity of the block (`MBC_ABLK_SZ(blk) - ABLK_HDR_SZ`).
    pub(crate) size: usize,
}

impl UsedBlock {
    /// Address of the instance named by the carrier's owner word.
    #[inline(always)]
    pub(crate) fn owner(self) -> usize {
        self.allctr & !CRR_ALCTR_FLG_MASK
    }

    /// `ERTS_CRR_ALCTR_FLG_*` bits of the owner word.
    #[cfg(test)]
    #[inline(always)]
    pub(crate) fn flags(self) -> usize {
        self.allctr & CRR_ALCTR_FLG_MASK
    }
}

/// Reads the owner of a live block from its carrier header.
///
/// Port of `UMEM2BLK` and `get_used_allctr`, erts/emulator/beam/erl_alloc_util.c:220,1736-1816,
/// OTP-29.1.1: the block header gives the carrier, the carrier's `allctr` word its owner and
/// state flags. `get_used_allctr_cpool` claims a locally owned pooled carrier with BUSY before
/// freeing into it in place.
#[inline(always)]
pub(crate) fn get_used_allctr(user: usize) -> UsedBlock {
    let blk = user - BLOCK_HEADER;
    let bhdr = WordView::new(blk as *mut u64, 1)
        .atomic_load(0, Ordering::Relaxed)
        .expect("live block header word") as usize;
    let (crr, blk_sz) = if is_sbc_blk_hdr(bhdr) {
        (blk_to_sbc(blk), bhdr & SBC_BLK_SZ_MASK)
    } else {
        debug_assert_eq!(bhdr & FREE, 0, "live MBC block must not have FREE set");
        (ablk_to_mbc(blk, bhdr), bhdr & MBC_ABLK_SZ_MASK)
    };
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

const fn align_const(value: usize) -> usize {
    (value + ALIGN - 1) & !(ALIGN - 1)
}

/// Placement policy used by the bestfit allocator family.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Strategy {
    /// Best fit, with address as a deterministic tie breaker.
    BestFit,
    /// Address-order best fit, choosing the lowest address among equal fits.
    AddressOrderBestFit,
    /// Address ordered first fit.
    Aoff,
    /// Address ordered first fit within best fit carrier ordering.
    AoffCbf,
    /// Address ordered first fit within address ordered best fit carrier ordering.
    AoffCaobf,
    /// Segregated bucket search with bounded search depth.
    GoodFit,
    /// Largest-fit-first free-list policy used for short-lived allocations.
    Afit,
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
        }
    }
}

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

    pub(crate) fn id(self) -> u64 {
        self.id
    }

    /// Address of the payload: the block header address plus the header size.
    pub(crate) fn payload_address(self) -> usize {
        self.id as usize + BLOCK_HEADER
    }

    /// Payload size in bytes as requested.
    pub(crate) fn size(self) -> usize {
        self.size
    }
}

/// Current and peak allocated block and carrier counters.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct AllocStats {
    pub alloc_calls: u64,
    pub free_calls: u64,
    pub realloc_calls: u64,
    pub carriers: usize,
    pub carriers_size: usize,
    pub max_carriers: usize,
    pub max_carriers_size: usize,
    pub mseg_carriers: usize,
    pub sys_alloc_carriers: usize,
    pub mseg_carriers_size: usize,
    pub sys_alloc_carriers_size: usize,
    pub max_mseg_carriers: usize,
    pub max_sys_alloc_carriers: usize,
    pub max_mseg_carriers_size: usize,
    pub max_sys_alloc_carriers_size: usize,
    pub mseg_alloc_calls: u64,
    pub mseg_dealloc_calls: u64,
    pub sys_alloc_calls: u64,
    pub sys_free_calls: u64,
    pub mseg_realloc_calls: u64,
    pub sys_realloc_calls: u64,
    pub max_ever_carriers: usize,
    pub max_ever_carriers_size: usize,
    pub max_ever_mseg_carriers: usize,
    pub max_ever_sys_alloc_carriers: usize,
    pub max_ever_mseg_carriers_size: usize,
    pub max_ever_sys_alloc_carriers_size: usize,
}

/// Current carrier and allocated-block totals for one carrier class.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AllocatorClassInfo {
    pub blocks: usize,
    pub blocks_size: usize,
    pub carriers: usize,
    pub carriers_size: usize,
    pub mseg_alloc_carriers: usize,
    pub sys_alloc_carriers: usize,
    pub mseg_alloc_carriers_size: usize,
    pub sys_alloc_carriers_size: usize,
    pub blocks_max: usize,
    pub blocks_size_max: usize,
    pub blocks_max_ever: usize,
    pub blocks_size_max_ever: usize,
    pub carriers_max: usize,
    pub carriers_size_max: usize,
    pub carriers_max_ever: usize,
    pub carriers_size_max_ever: usize,
    pub mseg_alloc_carriers_max: usize,
    pub mseg_alloc_carriers_size_max: usize,
    pub mseg_alloc_carriers_max_ever: usize,
    pub mseg_alloc_carriers_size_max_ever: usize,
    pub sys_alloc_carriers_max: usize,
    pub sys_alloc_carriers_size_max: usize,
    pub sys_alloc_carriers_max_ever: usize,
    pub sys_alloc_carriers_size_max_ever: usize,
}

/// Rust data form of the alloc_util `system_info({allocator, A})` sections.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AllocatorInfo {
    pub instance: usize,
    pub version: (&'static str, &'static str),
    pub allocation_type: &'static str,
    pub strategy: Strategy,
    pub options: AllocUtilOptions,
    pub mbcs: AllocatorClassInfo,
    pub sbcs: AllocatorClassInfo,
    pub calls: AllocStats,
    pub call_counts: AllocatorCallCounts,
    /// Shared carrier pool counters, present when `cp`/`acul` enable pooling.
    pub mbcs_pool: Option<CarrierPoolStats>,
}

/// `{mbcs_pool, ...}` counters exposed by allocator information.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CarrierPoolStats {
    pub carriers: usize,
    pub carriers_size: usize,
    pub blocks: usize,
    pub blocks_size: usize,
    pub entrance_removed: CallCount,
    pub skip_race: CallCount,
    pub skip_homecoming: CallCount,
    pub skip_not_pooled: CallCount,
    pub skip_busy: CallCount,
    pub skip_size: CallCount,
    pub fetch: CallCount,
    pub fail: CallCount,
    pub fail_pend_dealloc: CallCount,
    pub fail_shared: CallCount,
    pub fail_pooled: CallCount,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Block {
    offset: usize,
    size: usize,
    allocated: bool,
    prev_free: bool,
    last: bool,
}

/// Allocator-specific selection and free-index callbacks installed at startup.
type GetFreeBlock = fn(&mut AllctrState, usize, usize, usize) -> usize;
type UpdateFreeBlock = fn(&mut AllctrState, CarrierRef, usize, usize);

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

/// Carrier header fields of erts' `Carrier_t` / `AOFF_Carrier_t`, read through the carrier
/// address like the C code dereferences `crr`.
impl CarrierRef {
    /// `CARRIER_SZ`, erl_alloc_util.c, OTP-29.1.1.
    #[inline(always)]
    fn size(self) -> usize {
        self.load(self.start()) & !CARRIER_FLAGS
    }

    /// `IS_SB_CARRIER`, erl_alloc_util.c, OTP-29.1.1.
    #[inline(always)]
    fn is_sbc(self) -> bool {
        self.load(self.start()) & SBC != 0
    }

    /// Whether the word at address `addr` lies inside the carrier and is word aligned.
    #[inline(always)]
    fn holds(self, addr: usize) -> bool {
        addr.is_multiple_of(WORD)
            && addr >= self.start()
            && addr + WORD <= self.start() + self.size()
    }

    /// `IS_MSEG_CARRIER`, erl_alloc_util.c, OTP-29.1.1.
    #[inline(always)]
    fn is_mseg(self) -> bool {
        self.load(self.start()) & MSEG_CARRIER != 0
    }

    /// `crr->next` of the carrier list (`mbc_list` / `sbc_list`); 0 is NULL.
    #[inline(always)]
    fn next(self) -> usize {
        self.load(self.start() + CRR_NEXT_BYTE)
    }

    #[inline(always)]
    fn set_next(self, next: usize) {
        self.store(self.start() + CRR_NEXT_BYTE, next);
    }

    /// `crr->prev` of the carrier list; 0 is NULL.
    #[inline(always)]
    fn prev(self) -> usize {
        self.load(self.start() + CRR_PREV_BYTE)
    }

    #[inline(always)]
    fn set_prev(self, prev: usize) {
        self.store(self.start() + CRR_PREV_BYTE, prev);
    }

    /// `crr->cpool.orig_allctr`: the instance that created the multiblock carrier.
    #[inline(always)]
    fn orig_allctr(self) -> usize {
        self.load(self.start() + CPOOL_ORIG_ALLCTR_BYTE)
    }

    /// `crr->cpool.total_blocks_size`: the sum of the carrier's allocated block sizes.
    #[inline(always)]
    fn blocks_size(self) -> usize {
        self.load(self.start() + CPOOL_TOTAL_BLOCKS_SIZE_BYTE)
    }

    /// Total allocated block count and size across all allocator slots in `crr->cpool.blocks`
    /// and `crr->cpool.blocks_size`.
    // Port of erts/emulator/beam/erl_alloc_util.c:668-690,3343-3348,3532-3551, OTP-29.1.1.
    #[inline(always)]
    fn blocks_stat(self) -> (usize, usize) {
        let start = self.start();
        let mut count = 0usize;
        let mut size = 0usize;
        for ix in 0..ALLOCATOR_COUNT {
            let off = ix * WORD;
            count += self.load(start + CPOOL_BLOCKS_BYTE + off);
            size += self.load(start + CPOOL_BLOCKS_SIZE_BYTE + off);
        }
        debug_assert_eq!(size, self.blocks_size());
        (count, size)
    }

    /// Port of STAT_MBC_BLK_ALLOC's carrier half, erl_alloc_util.c:726-737, OTP-29.1.1.
    #[inline(always)]
    fn stat_blk_alloc(self, alloc_ix: usize, size: usize) {
        debug_assert!(alloc_ix < ALLOCATOR_COUNT);
        let start = self.start();
        let off = alloc_ix * WORD;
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
    fn stat_blk_free(self, alloc_ix: usize, size: usize) {
        debug_assert!(alloc_ix < ALLOCATOR_COUNT);
        let start = self.start();
        let off = alloc_ix * WORD;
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

    /// An in-place block resize: STAT_MBC_BLK_FREE of `old` then STAT_MBC_BLK_ALLOC of `new`.
    #[inline(always)]
    fn stat_blk_resize(self, alloc_ix: usize, old: usize, new: usize) {
        debug_assert!(alloc_ix < ALLOCATOR_COUNT);
        let start = self.start();
        let off = alloc_ix * WORD;
        self.store(
            start + CPOOL_BLOCKS_SIZE_BYTE + off,
            self.load(start + CPOOL_BLOCKS_SIZE_BYTE + off) - old + new,
        );
        self.store(
            start + CPOOL_TOTAL_BLOCKS_SIZE_BYTE,
            self.load(start + CPOOL_TOTAL_BLOCKS_SIZE_BYTE) - old + new,
        );
    }

    /// The first block of the carrier (`MBC_TO_FIRST_BLK` / `SBC2BLK`).
    #[inline(always)]
    fn first_blk(self, mbc_header: usize) -> usize {
        self.start()
            + if self.is_sbc() {
                SBC_HEADER
            } else {
                mbc_header
            }
    }

    /// `crr->cpool.abandon_limit`, fixed when the carrier is created.
    #[inline(always)]
    fn abandon_limit(self) -> usize {
        self.load(self.start() + CPOOL_ABANDON_LIMIT_BYTE)
    }

    /// `crr->cpool.discard_limit`, fixed when the carrier is created.
    #[inline(always)]
    fn discard_limit(self) -> usize {
        self.load(self.start() + CPOOL_DISCARD_LIMIT_BYTE)
    }

    /// `AOFF_Carrier_t.root`: the root of the carrier's own free-block tree.
    #[inline(always)]
    fn aoff_root(&self) -> &Cell<usize> {
        self.tree_root(self.start() + AOFF_ROOT_BYTE)
    }

    /// The carrier tree node embedded in an aoff carrier header (`AOFF_Carrier_t.rbt_node`).
    #[inline(always)]
    fn aoff_tree_node(self) -> usize {
        self.start() + MBC_HEADER
    }

    /// `SET_PREV_BLK_FREE` on the block header at `addr`.
    #[inline(always)]
    fn set_prev_free(self, addr: usize) {
        self.store(addr, self.load(addr) | PREV_FREE);
    }

    /// `SET_PREV_BLK_ALLOCED` on the block header at `addr`.
    #[inline(always)]
    fn clear_prev_free(self, addr: usize) {
        self.store(addr, self.load(addr) & !PREV_FREE);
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
struct CarrierList {
    first: usize,
    last: usize,
}

/// The mapping of carrier `crr`, rebuilt from its header (`CARRIER_SZ`) to be released, as erts
/// frees a carrier from its address and size (`erts_mseg_dealloc(crr, CARRIER_SZ(crr))`,
/// `sys_dealloc`).
#[allow(unsafe_code)]
fn carrier_region(crr: CarrierRef) -> RawRegion {
    // SAFETY: the caller releases carrier `crr`: it was mapped as one region of `crr.size()`
    // bytes at `crr.start()` (the header records the length the mapping was created with), it
    // is unlinked from every list, tree and transfer, and no other owner of the mapping exists.
    unsafe { RawRegion::from_raw_parts(crr.start(), crr.size()) }
}

#[derive(Clone, Copy, Debug, Default)]
struct ValueSeries {
    current: usize,
    max: usize,
    max_ever: usize,
}

#[derive(Clone, Copy, Debug, Default)]
struct ClassStats {
    blocks: ValueSeries,
    /// Current and peak `blocks[ix].curr.size` values of `Allctr_t::mbcs` / `sbcs`.
    blocks_size: ValueSeries,
    carriers: ValueSeries,
    carriers_size: ValueSeries,
    mseg_carriers: ValueSeries,
    mseg_carriers_size: ValueSeries,
    sys_carriers: ValueSeries,
    sys_carriers_size: ValueSeries,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AllocatorCallCounts {
    pub alloc: CallCount,
    pub free: CallCount,
    pub realloc: CallCount,
    pub mseg_alloc: CallCount,
    pub mseg_dealloc: CallCount,
    pub mseg_realloc: CallCount,
    pub sys_alloc: CallCount,
    pub sys_free: CallCount,
    pub sys_realloc: CallCount,
}

enum CarrierMemory {
    Mapped(RawRegion),
    Segmented(Segment),
}

impl CarrierMemory {
    fn len(&self) -> usize {
        match self {
            Self::Mapped(region) => region.len(),
            Self::Segmented(segment) => segment.len(),
        }
    }

    /// Hands the mapping over to the carrier header: `(address, length)`.
    fn into_raw_parts(self) -> (usize, usize) {
        match self {
            Self::Mapped(region) => region.into_raw_parts(),
            Self::Segmented(segment) => segment.into_region().into_raw_parts(),
        }
    }
}

/// Intrusive GoodFit bucket or AFit free list whose links live in the free blocks.
#[derive(Clone, Copy)]
enum FreeListId {
    Bucket(usize),
    Afit,
}

/// One exclusive owner of a stable alloc_util instance.
pub struct AllocUtil {
    allctr: Arc<crate::raw::Allctr>,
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
    get_free_block: GetFreeBlock,
    link_free_block: UpdateFreeBlock,
    unlink_free_block: fn(&mut AllctrState, usize),
    strategy: Strategy,
    /// `allctr->cpool.sentinel`: the carrier pool, present when the pool is enabled for this
    /// instance (`ERTS_ALC_IS_CPOOL_ENABLED`).
    cpool: Option<Arc<CarrierPool>>,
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
    #[cfg(test)]
    carrier_walks: std::cell::Cell<usize>,
    #[cfg(test)]
    verify_abandon_by_walk: bool,
    /// `allctr->main_carrier`: the address of the main multiblock carrier, 0 before it exists.
    main_carrier: usize,
    free_root: Cell<usize>,
    aoff_carrier_root: Cell<usize>,
    /// `allctr->mbc_list` and `allctr->sbc_list`: every carrier of the instance, linked through
    /// its header.
    mbc_list: CarrierList,
    sbc_list: CarrierList,
    options: AllocUtilOptions,
    stats: AllocStats,
    class_stats: [ClassStats; 2],
    allocation_type: &'static str,
    /// Zero-based index into `ALLOCATOR_NAMES` (`allctr->alloc_no - ERTS_ALC_A_TEMPORARY`).
    alloc_ix: usize,
    /// Bucket list heads (`buckets` in erl_goodfit_alloc.c); 0 is an empty bucket.
    goodfit_heads: Vec<usize>,
    /// Bit per non-empty goodfit bucket, like `bucket_mask` in erl_goodfit_alloc.c.
    goodfit_mask: [u64; 4],
    /// `bkt_intrvl_d` of erl_goodfit_alloc.c, derived from `sbct`.
    goodfit_interval_d: usize,
    /// `free_list` head of erl_afit_alloc.c; 0 is empty.
    afit_head: usize,
    mseg_opt: MsegOptions,
    mseg_mmapper: Option<&'static crate::mmap::MemMapper>,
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
        Self::new_for_instance(strategy, options, allocation_type, 0, None)
    }

    pub(crate) fn new_for_instance(
        strategy: Strategy,
        options: AllocUtilOptions,
        allocation_type: &'static str,
        instance_index: usize,
        cpool: Option<Arc<CarrierPool>>,
    ) -> Self {
        let allctr = Arc::new(crate::raw::Allctr::new(
            instance_index,
            options.sbct,
            if strategy == Strategy::GoodFit {
                gfalc_try_set_dyn_sbct
            } else {
                try_set_dyn_sbct
            },
            AllctrState::new(strategy, options, allocation_type, cpool),
        ));
        allctr.tail.init();
        Arc::as_ptr(&allctr).expose_provenance();
        Self {
            allctr,
            access: AllctrAccess(()),
        }
    }

    pub(crate) fn dd_tail(&self) -> &DdTail {
        &self.allctr.tail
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
    pub fn free(&mut self, allocation: Allocation) -> Result<(), AllocError> {
        self.state_mut().free(allocation)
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
    pub fn allocation_bytes_mut(
        &mut self,
        allocation: Allocation,
    ) -> Result<&mut [u8], AllocError> {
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

    pub(crate) fn initialize_main_carrier(&mut self) -> Result<(), AllocError> {
        self.state_mut().initialize_main_carrier()
    }

    // Port of erl_alloc_util.c (erts_alcu_start: mseg_opt.sched_spec), OTP-29.1.1.
    pub(crate) fn set_mseg_scheduler_specific(&mut self, scheduler_specific: bool) {
        self.state_mut().mseg_opt.scheduler_specific = scheduler_specific;
    }

    /// Stop a standalone allocator on its owning thread.
    // Port of erl_alloc_util.c (erts_alcu_stop), OTP-29.1.1.
    pub fn stop(&mut self) {
        self.state_mut().stop();
    }

    /// `allctr->atags`: `0` = off, `1` = `true`, `2` = `code`.
    #[inline(always)]
    pub(crate) fn atags(&self) -> u8 {
        self.allctr.state().options.atags
    }

    /// Execute one yielding blockscan sweep tick (`blockscan_sweep_cpool`, `blockscan_sweep_mbcs`,
    /// or `blockscan_sweep_sbcs`) for `gather_ahist_scan`, updating `cursor` and `unscanned`.
    /// Returns `true` if a sweep step ran (caller yields/continues); `false` if `cursor.next_op`
    /// is `Finish` (or `None`).
    // Port of erts/emulator/beam/erl_alloc_util.c:7315-7378
    // (`blockscan_sweep_cpool`, `blockscan_sweep_mbcs`, `blockscan_sweep_sbcs`), OTP-29.1.1.
    pub(crate) fn blockscan_step_sweep(
        &mut self,
        cursor: &mut BlockscanCursor,
        thread_safe: bool,
        exiting: bool,
        visit: &mut impl FnMut(AlcuAtag, usize),
        unscanned: &mut usize,
    ) -> bool {
        self.state_mut()
            .blockscan_step_sweep(cursor, thread_safe, exiting, visit, unscanned)
    }

    /// Execute one yielding blockscan sweep tick (`blockscan_sweep_cpool`, `blockscan_sweep_mbcs`,
    /// or `blockscan_sweep_sbcs`) for `gather_cinfo_scan`.
    // Port of erts/emulator/beam/erl_alloc_util.c:8037-8109 (`gather_cinfo_scan`), OTP-29.1.1.
    pub(crate) fn blockscan_step_sweep_carriers(
        &mut self,
        cursor: &mut BlockscanCursor,
        thread_safe: bool,
        exiting: bool,
        hist_slot_start: u64,
        hist_slot_count: usize,
        visit: &mut impl FnMut(CarrierInfoNode),
    ) -> bool {
        self.state_mut().blockscan_step_sweep_carriers(
            cursor,
            thread_safe,
            exiting,
            hist_slot_start,
            hist_slot_count,
            visit,
        )
    }

    #[inline]
    pub(crate) fn alloc_blk(&mut self, size: usize) -> Result<usize, AllocError> {
        self.state_mut().alloc_blk(size)
    }

    #[inline]
    pub(crate) fn free_block(
        &mut self,
        allocation: Allocation,
        busy: &mut Option<CarrierRef>,
    ) -> Result<(), AllocError> {
        self.state_mut().free_block(allocation, busy)
    }

    #[inline]
    pub(crate) fn free_block_for_type(
        &mut self,
        allocation: Allocation,
        allocation_type: crate::typed::ErtsAlcType,
        busy: &mut Option<CarrierRef>,
    ) -> Result<(), AllocError> {
        self.state_mut()
            .free_block_for_type(allocation, allocation_type, busy)
    }

    #[inline]
    pub(crate) fn inc_free_calls(&mut self) {
        self.state_mut().inc_free_calls();
    }

    #[inline]
    pub(crate) fn dec_free_calls(&mut self) {
        self.state_mut().dec_free_calls();
    }

    pub(crate) fn clear_busy_pool_carrier(&mut self, busy: Option<CarrierRef>) {
        self.state_mut().clear_busy_pool_carrier(busy);
    }

    pub(crate) fn handle_homecoming(&mut self, carrier: usize) {
        self.state_mut().handle_homecoming(carrier);
    }

    pub(crate) fn check_pending_dealloc_carrier(&mut self, status: Option<&mut DdStatus>) {
        self.state_mut().check_pending_dealloc_carrier(status);
    }

    pub(crate) fn dealloc_block(
        &mut self,
        allocation: Allocation,
        allocation_type: crate::typed::ErtsAlcType,
        flags: u32,
        fix: Option<&mut crate::instances::FixList>,
    ) -> Result<bool, AllocError> {
        self.state_mut()
            .dealloc_block(allocation, allocation_type, flags, fix)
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
    #[inline(always)]
    pub(crate) fn owner_address(&self) -> usize {
        crate::raw::Allctr::from_state(self)
    }

    #[inline(always)]
    fn instance_index(&self) -> usize {
        crate::raw::allctr_delayed(self.owner_address()).0
    }

    fn mbc_header_size(&self) -> usize {
        if is_aoff(self.strategy) {
            AOFF_MBC_HEADER
        } else {
            MBC_HEADER
        }
    }

    fn new(
        strategy: Strategy,
        mut options: AllocUtilOptions,
        allocation_type: &'static str,
        cpool: Option<Arc<CarrierPool>>,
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
        Self {
            // Port of erts_aoffalc_start, erl_ao_firstfit_alloc.c, OTP-29.1.1.
            get_free_block: if is_aoff(strategy) {
                Self::aoff_get_free_block
            } else {
                Self::get_non_aoff_free_block
            },
            link_free_block: if is_aoff(strategy) {
                Self::aoff_link_free_block
            } else {
                Self::link_non_aoff_free_block
            },
            unlink_free_block: if is_aoff(strategy) {
                Self::aoff_unlink_free_block
            } else {
                Self::unlink_non_aoff_free_block
            },
            strategy,
            options,
            allocation_type,
            alloc_ix: crate::typed::ALLOCATOR_NAMES
                .iter()
                .position(|&name| name == allocation_type)
                .unwrap_or(ALLOCATOR_COUNT - 1),
            abandon: enabled,
            cpool: cpool.filter(|_| enabled),
            pooled_tree: Cell::new(0),
            dc_list: CarrierList::default(),
            cpool_stat: CarrierPoolStats::default(),
            disable_abandon: 0,
            abandon_limit: 0,
            #[cfg(test)]
            carrier_walks: std::cell::Cell::new(0),
            #[cfg(test)]
            verify_abandon_by_walk: true,
            mbc_list: CarrierList::default(),
            sbc_list: CarrierList::default(),
            main_carrier: 0,
            free_root: Cell::new(0),
            aoff_carrier_root: Cell::new(0),
            goodfit_heads: vec![0; 256],
            goodfit_mask: [0; 4],
            goodfit_interval_d: goodfit_interval_d(options.sbct),
            afit_head: 0,
            stats: AllocStats::default(),
            class_stats: [ClassStats::default(); 2],
            mseg_opt: MsegOptions::default(),
            // Port of set_default_literal_alloc_opts and erts_alcu_start,
            // erl_alloc.c and erl_alloc_util.c, OTP-29.1.1.
            mseg_mmapper: (allocation_type == "literal_alloc").then(crate::mmap::literal_mapper),
        }
    }

    /// Creates and links the configured main multiblock carrier during allocator startup.
    ///
    /// Port of `erts_alcu_start`, `erl_alloc_util.c:6927-6944`, OTP-29.1.1: instances with a
    /// startup policy creates `main_carrier_size` during startup, then links its initial free block.
    pub(crate) fn initialize_main_carrier(&mut self) -> Result<(), AllocError> {
        if self.options.mmbcs != 0 {
            self.cpool_alloc_block();
            let crr = self.add_mbc(0)?;
            let first = crr.first_blk(self.mbc_header_size());
            self.link_free_in(crr, first, crr.load(first) & MBC_FBLK_SZ_MASK);
        }
        Ok(())
    }

    /// `blocks[ix].curr.size` of the SBC (`sbc`) or MBC class.
    #[inline(always)]
    fn blocks_size_current(&self, sbc: bool) -> usize {
        self.class_stats[usize::from(sbc)].blocks_size.current
    }

    #[inline(always)]
    fn sbct(&self) -> usize {
        crate::raw::allctr_sbct(self.owner_address())
    }

    /// Bytes in allocated blocks.
    #[inline(always)]
    pub(crate) fn blocks_size(&self) -> usize {
        self.blocks_size_current(false) + self.blocks_size_current(true)
    }

    /// Number of allocated blocks, multiblock and single-block carriers together.
    pub fn block_count(&self) -> usize {
        self.class_stats[0].blocks.current + self.class_stats[1].blocks.current
    }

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
    pub(crate) fn alloc_blk(&mut self, size: usize) -> Result<usize, AllocError> {
        self.inc_alloc_calls();
        self.alloc_block(size)
    }

    #[inline(always)]
    pub(crate) fn inc_alloc_calls(&mut self) {
        self.stats.alloc_calls += 1;
    }

    /// Allocates a block from its carrier after the logical allocation has been counted.
    // Port of erts/emulator/beam/erl_alloc_util.c (do_erts_alcu_alloc), OTP-29.1.1.
    #[inline]
    pub(crate) fn alloc_block(&mut self, size: usize) -> Result<usize, AllocError> {
        let block_size = block_size(size, self.strategy, self.options.atags)?;
        if block_size >= self.sbct() {
            return self.alloc_sbc(block_size);
        }
        self.alloc_mbc_blk(block_size)
    }

    /// Allocates from the MBC free-block indexes even when the threshold would route a new
    /// allocation to an SBC. `mbc_realloc` calls `mbc_alloc` directly after its own threshold
    /// dispatch.
    #[inline(always)]
    fn alloc_mbc_blk(&mut self, block_size: usize) -> Result<usize, AllocError> {
        let blk = (self.get_free_block)(self, block_size, 0, 0);
        let (blk, crr) = if blk == 0 {
            self.new_mbc_block(block_size)?
        } else {
            (blk, self.fblk_to_mbc(blk))
        };
        let used = self.mbc_alloc(crr, blk, block_size);
        self.block_added(false, used);
        self.cpool_alloc_op();
        // Port of STAT_MBC_BLK_ALLOC, erl_alloc_util.c, OTP-29.1.1.
        crr.stat_blk_alloc(self.alloc_ix, used);
        Ok(blk)
    }

    /// Port of mbc_alloc_finalize, erl_alloc_util.c, OTP-29.1.1: the free block `blk` of carrier
    /// `crr` is already off the free index and its header word is rewritten in place with masks.
    /// The block is split when the remainder can hold a free block, else it is used whole and
    /// the PREV_FREE flag of its successor is cleared. Returns the block size.
    #[inline(always)]
    fn mbc_alloc(&mut self, crr: CarrierRef, blk: usize, block_size: usize) -> usize {
        let header = crr.load(blk);
        let actual = header & MBC_FBLK_SZ_MASK;
        debug_assert!(header & FREE != 0 && actual >= block_size);
        let last = header & LAST;
        let prev_free = header & PREV_FREE;
        let remainder = actual - block_size;
        if remainder >= min_block_size(self.strategy) {
            let tail = blk + block_size;
            crr.store(blk, mbc_ablk_hdr(blk, crr.start(), block_size, prev_free));
            crr.store(tail, remainder | FREE | last);
            crr.store(tail + WORD, crr.start());
            if last == 0 {
                crr.store(tail + remainder - WORD, remainder);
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
        }
    }

    /// A single-block carrier for one allocation of `block_size`.
    #[cold]
    #[inline(never)]
    fn alloc_sbc(&mut self, block_size: usize) -> Result<usize, AllocError> {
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
        self.cpool_alloc_block();
        if self.abandon
            && arinsal_thr_progress::is_managed_thread()
            && let Some(crr) = self.cpool_fetch(block_size)
        {
            self.stat_mbc_cpool_fetch(crr);
            self.cpool_stat.fetch.inc();
            self.link_carrier(false, crr);
            self.aoff_add_mbc(crr);
            let blk = (self.get_free_block)(self, block_size, 0, 0);
            return if blk == 0 {
                Err(AllocError::Corrupt)
            } else {
                Ok((blk, self.fblk_to_mbc(blk)))
            };
        }
        let crr = self.add_mbc(block_size)?;
        Ok((crr.first_blk(self.mbc_header_size()), crr))
    }

    /// Frees a live allocation and merges adjacent free MBC blocks.
    ///
    /// Port of `erts_alcu_free` and `dealloc_block`, `erl_alloc_util.c`, OTP-29.1.1: the carrier
    /// comes from the block header (`IS_SBC_BLK`, `BLK_TO_SBC`, `ABLK_TO_MBC`).
    #[inline]
    pub fn free(&mut self, allocation: Allocation) -> Result<(), AllocError> {
        self.inc_free_calls();
        self.free_block(allocation, &mut None)
    }

    // Port of erl_alloc_util.c (do_erts_alcu_free, handle_delayed_dealloc,
    // handle_delayed_fix_dealloc, dealloc_block), OTP-29.1.1.
    #[inline(always)]
    fn inc_free_calls(&mut self) {
        self.stats.free_calls += 1;
    }

    #[inline(always)]
    fn dec_free_calls(&mut self) {
        self.stats.free_calls -= 1;
    }

    /// [`AllocUtil::free`] for a block whose carrier the caller may have claimed with BUSY
    /// (`busy`, from [`get_used_allctr_cpool`]): a block of this instance's own pooled carrier
    /// is freed in place. `busy` is cleared when the free destroyed the carrier.
    ///
    /// Port of the physical release in `do_erts_alcu_free` / `mbc_free` with
    /// `busy_pcrr_pp`, erl_alloc_util.c, OTP-29.1.1. Logical free callers account
    /// for the call before choosing whether to recycle, release, or redirect it.
    #[inline]
    pub(crate) fn free_block(
        &mut self,
        allocation: Allocation,
        busy: &mut Option<CarrierRef>,
    ) -> Result<(), AllocError> {
        self.free_block_for_ix(allocation, self.alloc_ix, busy)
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
    ) -> Result<(), AllocError> {
        let free_alloc_ix = allocation_type.allocator_index().unwrap_or(self.alloc_ix);
        self.free_block_for_ix(allocation, free_alloc_ix, busy)
    }

    #[inline]
    fn free_block_for_ix(
        &mut self,
        allocation: Allocation,
        free_alloc_ix: usize,
        busy: &mut Option<CarrierRef>,
    ) -> Result<(), AllocError> {
        let blk = allocation.id as usize;
        let header = WordView::new(blk as *mut u64, 1)
            .read_word(0)
            .ok_or(AllocError::InvalidAllocation)? as usize;
        if is_sbc_blk_hdr(header) {
            return self.free_sbc(self.crr(blk_to_sbc(blk)), blk);
        }
        let size = header & MBC_ABLK_SZ_MASK;
        if header & FREE != 0 || size == 0 {
            return Err(AllocError::InvalidAllocation);
        }
        let crr = self.crr(ablk_to_mbc(blk, header));
        debug_assert!(blk >= crr.start() + self.mbc_header_size() && crr.holds(blk));
        let busy_carrier = busy.is_some();
        self.stat_cpool_mbc_blk_free(crr, busy_carrier, size);
        self.mbc_free(crr, blk, free_alloc_ix, busy_carrier.then_some(busy))
    }

    /// Port of stat_cpool_mbc_blk_free, erl_alloc_util.c, OTP-29.1.1: a block of a BUSY pooled
    /// carrier leaves the pool statistics of its origin, any other the instance's.
    #[inline(always)]
    fn stat_cpool_mbc_blk_free(&mut self, crr: CarrierRef, busy: bool, size: usize) {
        if !busy {
            self.block_removed(false, size);
        } else {
            self.cpool_blk_free(crr, size);
        }
    }

    /// Port of mbc_free, erl_alloc_util.c, OTP-29.1.1: the block `blk` with header word `header`
    /// merges with a free predecessor (found through its size footer) and a free successor, all
    /// on header words, and the result is linked into the free index, or its carrier is
    /// destroyed when it became the one empty block of a carrier other than the main carrier.
    #[inline(always)]
    fn mbc_free(
        &mut self,
        crr: CarrierRef,
        blk: usize,
        free_alloc_ix: usize,
        busy: Option<&mut Option<CarrierRef>>,
    ) -> Result<(), AllocError> {
        let header = crr.load(blk);
        let mut start = blk;
        let mut size = header & MBC_ABLK_SZ_MASK;
        self.cpool_free_op();
        // Port of STAT_MBC_BLK_FREE, erl_alloc_util.c:739-750, OTP-29.1.1.
        crr.stat_blk_free(free_alloc_ix, size);
        let mut last = header & LAST;
        if header & PREV_FREE != 0 {
            let footer = crr.load(blk - WORD);
            debug_assert!(footer != 0 && footer <= blk - crr.start() - self.mbc_header_size());
            let prev = blk - footer;
            (self.unlink_free_block)(self, prev);
            let prev_header = crr.load(prev);
            debug_assert_ne!(prev_header & FREE, 0);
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
        if last != 0
            && start == crr.start() + self.mbc_header_size()
            && crr.start() != self.main_carrier
        {
            self.destroy_mbc(crr, busy);
            return Ok(());
        }
        self.link_free_in(crr, start, size);
        if busy.as_ref().is_some_and(|busy| busy.is_some()) {
            self.update_pooled_tree(crr, size);
            Ok(())
        } else {
            self.check_abandon_carrier(crr)
        }
    }

    /// Port of the multiblock branch of destroy_carrier, erl_alloc_util.c, OTP-29.1.1: a BUSY
    /// pooled carrier leaves the pool (its statistics left the instance when it was abandoned),
    /// any other leaves the instance; then the carrier is scheduled for release.
    fn destroy_mbc(&mut self, crr: CarrierRef, busy: Option<&mut Option<CarrierRef>>) {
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
    fn free_sbc(&mut self, crr: CarrierRef, blk: usize) -> Result<(), AllocError> {
        if blk != crr.start() + SBC_HEADER {
            return Err(AllocError::InvalidAllocation);
        }
        let size = crr.load(blk) & SBC_BLK_SZ_MASK;
        if size == 0 {
            return Err(AllocError::InvalidAllocation);
        }
        self.block_removed(true, size);
        self.remove_carrier(crr)
    }

    /// Returns the stable payload address while `allocation` remains allocated.
    pub fn allocation_ptr(&self, allocation: Allocation) -> Result<*mut u64, AllocError> {
        self.live_block(allocation.id as usize)?;
        Ok(self.payload_address(allocation))
    }

    /// Returns an exclusive byte view of the requested payload while this allocator is borrowed.
    pub fn allocation_bytes_mut(
        &mut self,
        allocation: Allocation,
    ) -> Result<&mut [u8], AllocError> {
        let (crr, block) = self.live_block(allocation.id as usize)?;
        if allocation.size > block.size - BLOCK_HEADER {
            return Err(AllocError::Corrupt);
        }
        Ok(crr.bytes_mut(block.offset + BLOCK_HEADER, allocation.size))
    }

    /// Payload address of an allocation this instance returned and has not freed.
    ///
    /// Port of `BLK2UMEM`, erl_alloc_util.h, OTP-29.1.1: the payload follows the block header.
    #[inline(always)]
    pub(crate) fn payload_address(&self, allocation: Allocation) -> *mut u64 {
        (allocation.id as usize + BLOCK_HEADER) as *mut u64
    }

    /// The carriers of `list` in list order, for the cold paths that walk every carrier (info,
    /// the validator, teardown), as erts walks `mbc_list` / `sbc_list`.
    fn carriers_of(&self, list: CarrierList) -> Vec<CarrierRef> {
        let mut carriers = Vec::new();
        let mut next = list.first;
        while next != 0 {
            let crr = self.crr(next);
            carriers.push(crr);
            next = crr.next();
        }
        carriers
    }

    /// Execute one yielding blockscan sweep tick (`blockscan_sweep_cpool`, `blockscan_sweep_mbcs`,
    /// or `blockscan_sweep_sbcs`) for `gather_ahist_scan`.
    // Port of erts/emulator/beam/erl_alloc_util.c:7128-7378 (`blockscan_clist_yielding`,
    // `blockscan_cpool_yielding`, `blockscan_sweep_{cpool,mbcs,sbcs}`), OTP-29.1.1.
    fn blockscan_step_sweep(
        &mut self,
        cursor: &mut BlockscanCursor,
        thread_safe: bool,
        exiting: bool,
        visit: &mut impl FnMut(AlcuAtag, usize),
        unscanned: &mut usize,
    ) -> bool {
        self.blockscan_step_sweep_with(
            cursor,
            thread_safe,
            exiting,
            &mut |_alloc_ix, mbc_header_size, crr| {
                let (blocks, crr_unscanned) = Self::scan_carrier_atags(mbc_header_size, crr, visit);
                *unscanned += crr_unscanned;
                blocks
            },
        )
    }

    /// Execute one yielding blockscan sweep tick (`blockscan_sweep_cpool`, `blockscan_sweep_mbcs`,
    /// or `blockscan_sweep_sbcs`) for `gather_cinfo_scan`.
    // Port of erts/emulator/beam/erl_alloc_util.c:8037-8109 (`gather_cinfo_scan`), OTP-29.1.1.
    fn blockscan_step_sweep_carriers(
        &mut self,
        cursor: &mut BlockscanCursor,
        thread_safe: bool,
        exiting: bool,
        hist_slot_start: u64,
        hist_slot_count: usize,
        visit: &mut impl FnMut(CarrierInfoNode),
    ) -> bool {
        self.blockscan_step_sweep_with(
            cursor,
            thread_safe,
            exiting,
            &mut |alloc_ix, mbc_header_size, crr| {
                Self::scan_carrier_info(
                    alloc_ix,
                    mbc_header_size,
                    hist_slot_start,
                    hist_slot_count,
                    crr,
                    visit,
                )
            },
        )
    }

    /// Execute one yielding blockscan sweep tick (`blockscan_sweep_cpool`, `blockscan_sweep_mbcs`,
    /// or `blockscan_sweep_sbcs`) using `reductions = 1` when `thread_safe` else
    /// `BLOCKSCAN_REDUCTIONS`, invoking `scan_carrier(alloc_ix, mbc_header_size, crr)` on each
    /// live carrier.
    // Port of erts/emulator/beam/erl_alloc_util.c:7128-7378 (`blockscan_clist_yielding`,
    // `blockscan_cpool_yielding`, `blockscan_sweep_{cpool,mbcs,sbcs}`), OTP-29.1.1.
    fn blockscan_step_sweep_with(
        &mut self,
        cursor: &mut BlockscanCursor,
        thread_safe: bool,
        exiting: bool,
        scan_carrier: &mut impl FnMut(usize, usize, CarrierRef) -> usize,
    ) -> bool {
        // Port of blockscan_lock_helper (erl_alloc_util.c:7298-7307): locked scans have to be as
        // short as possible.
        let mut reductions = if thread_safe { 1 } else { BLOCKSCAN_REDUCTIONS };
        match cursor.next_op {
            Some(BlockscanOp::SweepCpool) => {
                self.blockscan_sweep_cpool(cursor, &mut reductions, exiting, scan_carrier);
                true
            }
            Some(BlockscanOp::SweepMbcs) => {
                self.blockscan_sweep_clist(false, cursor, &mut reductions, exiting, scan_carrier);
                true
            }
            Some(BlockscanOp::SweepSbcs) => {
                self.blockscan_sweep_clist(true, cursor, &mut reductions, exiting, scan_carrier);
                true
            }
            Some(BlockscanOp::Finish) | None => false,
        }
    }

    // Port of erts/emulator/beam/erl_alloc_util.c:7359-7378 (`blockscan_sweep_cpool`), OTP-29.1.1.
    fn blockscan_sweep_cpool(
        &mut self,
        cursor: &mut BlockscanCursor,
        reductions: &mut isize,
        exiting: bool,
        scan_carrier: &mut impl FnMut(usize, usize, CarrierRef) -> usize,
    ) {
        let Some(pool) = self.cpool.as_ref() else {
            cursor.current_op = Some(BlockscanOp::SweepCpool);
            cursor.next_op = Some(BlockscanOp::SweepMbcs);
            return;
        };
        let owner = self.owner_address();
        if cursor.current_op != Some(BlockscanOp::SweepCpool) {
            let dummy = cursor.dummy_carrier();
            dummy.store(dummy.start(), 0);
            dummy
                .allctr()
                .store(crr_allctr_word(owner, 0) as usize, Ordering::Relaxed);
            cursor.cpool_cursor = pool.sentinel_addr();
        }
        cursor.current_op = Some(BlockscanOp::SweepCpool);
        cursor.next_op = Some(BlockscanOp::SweepMbcs);

        let alloc_ix = self.alloc_ix;
        let mbc_header_size = self.mbc_header_size();
        if pool.blockscan_cpool_yielding(owner, cursor, reductions, exiting, |crr| {
            scan_carrier(alloc_ix, mbc_header_size, crr)
        }) {
            cursor.next_op = cursor.current_op;
        }
    }

    // Port of erts/emulator/beam/erl_alloc_util.c:7128-7186,7315-7357
    // (`blockscan_clist_yielding`, `blockscan_sweep_mbcs`, `blockscan_sweep_sbcs`), OTP-29.1.1.
    fn blockscan_sweep_clist(
        &mut self,
        sbc: bool,
        cursor: &mut BlockscanCursor,
        reductions: &mut isize,
        exiting: bool,
        scan_carrier: &mut impl FnMut(usize, usize, CarrierRef) -> usize,
    ) {
        let op = if sbc {
            BlockscanOp::SweepSbcs
        } else {
            BlockscanOp::SweepMbcs
        };
        let next_after = if sbc {
            BlockscanOp::Finish
        } else {
            BlockscanOp::SweepSbcs
        };
        let owner = self.owner_address();
        let alloc_ix = self.alloc_ix;
        let mbc_header_size = self.mbc_header_size();
        let list = if sbc {
            &mut self.sbc_list
        } else {
            &mut self.mbc_list
        };
        if cursor.current_op != Some(op) {
            let dummy = cursor.dummy_carrier();
            dummy.store(dummy.start(), if sbc { SBC } else { 0 });
            dummy
                .allctr()
                .store(crr_allctr_word(owner, 0) as usize, Ordering::Relaxed);
            cursor.clist_cursor = list.first;
        }
        cursor.current_op = Some(op);
        cursor.next_op = Some(next_after);

        // blockscan_restore_clist_cursor (erl_alloc_util.c:7128-7142): always unlink any
        // previously saved dummy cursor carrier before checking `exiting`.
        let dummy = cursor.dummy_carrier();
        let mut crr_addr = cursor.clist_cursor;
        debug_assert!(crr_addr == list.first || crr_addr == dummy.start());
        if crr_addr == dummy.start() {
            crr_addr = dummy.next();
            carrier_list_unlink(list, dummy);
            #[cfg(debug_assertions)]
            {
                debug_assert!(cursor.linked_in_clist);
                cursor.linked_in_clist = false;
            }
        }
        if exiting {
            return;
        }
        while crr_addr != 0 {
            let crr = Self::crr_unlinked(crr_addr);
            // Skip dummy carriers inserted by another concurrent block scan.
            if crr.size() > 0 {
                let blocks_scanned = scan_carrier(alloc_ix, mbc_header_size, crr);
                *reductions -= blocks_scanned as isize;
                if *reductions <= 0 {
                    // blockscan_save_clist_cursor (erl_alloc_util.c:7144-7155).
                    dummy.set_next(crr.next());
                    dummy.set_prev(crr.start());
                    carrier_list_relink(list, dummy);
                    cursor.clist_cursor = dummy.start();
                    #[cfg(debug_assertions)]
                    {
                        debug_assert!(!cursor.linked_in_clist);
                        cursor.linked_in_clist = true;
                    }
                    cursor.next_op = cursor.current_op;
                    return;
                }
            }
            crr_addr = crr.next();
        }
    }

    /// Scan one carrier and produce a [`CarrierInfoNode`] snapshot for `gather_cinfo_scan`.
    /// Returns `blocks_scanned`.
    // Port of erts/emulator/beam/erl_alloc_util.c:8037-8109 (`gather_cinfo_scan`), OTP-29.1.1.
    fn scan_carrier_info(
        alloc_ix: usize,
        mbc_header_size: usize,
        hist_slot_start: u64,
        hist_slot_count: usize,
        crr: CarrierRef,
        visit: &mut impl FnMut(CarrierInfoNode),
    ) -> usize {
        // ERTS_CRR_ALCTR_FLG_BUSY is ignored since we've set it ourselves during cpool scan.
        let flags = crr.allctr().load(Ordering::Acquire)
            & (CRR_ALCTR_FLG_MASK & !cpool::CRR_ALCTR_FLG_BUSY);
        let in_pool = (flags & CRR_ALCTR_FLG_IN_POOL) != 0;
        let carrier_size = crr.size();
        let mut unscanned_size = 0usize;
        let mut alloc_count = [0usize; ALLOCATOR_COUNT];
        let mut alloc_size = [0usize; ALLOCATOR_COUNT];
        let mut free_histogram = vec![0usize; hist_slot_count];
        let mut blocks_scanned = 1usize;

        if crr.is_sbc() {
            alloc_count[alloc_ix] = 1;
            alloc_size[alloc_ix] = carrier_size;
        } else {
            let start = crr.start();
            for ix in 0..ALLOCATOR_COUNT {
                let off = ix * WORD;
                alloc_count[ix] = crr.load(start + CPOOL_BLOCKS_BYTE + off);
                alloc_size[ix] = crr.load(start + CPOOL_BLOCKS_SIZE_BYTE + off);
            }
            let mut scanned_bytes = mbc_header_size;
            let mut blk = crr.first_blk(mbc_header_size);
            loop {
                let bhdr = crr.load(blk);
                let free = bhdr & FREE != 0;
                let block_size = if free {
                    bhdr & MBC_FBLK_SZ_MASK
                } else {
                    bhdr & MBC_ABLK_SZ_MASK
                };
                scanned_bytes += block_size;
                if free && hist_slot_count > 0 {
                    let v = (block_size as u64) / hist_slot_start;
                    let slot = if v == 0 {
                        0
                    } else {
                        64 - v.leading_zeros() as usize
                    };
                    let slot = (slot + 1).min(hist_slot_count - 1);
                    free_histogram[slot] += 1;
                }
                if blocks_scanned >= BLOCKSCAN_BAILOUT_THRESHOLD {
                    unscanned_size += carrier_size.saturating_sub(scanned_bytes);
                    break;
                } else if bhdr & LAST != 0 {
                    break;
                }
                blk += block_size;
                blocks_scanned += 1;
            }
        }

        visit(CarrierInfoNode {
            carrier_size,
            unscanned_size,
            in_pool,
            alloc_count,
            alloc_size,
            free_histogram,
        });
        blocks_scanned
    }

    fn read_atag(crr: CarrierRef, blk: usize, block_size: usize) -> AlcuAtag {
        debug_assert!(block_size >= BLOCK_HEADER + ATAG_SIZE);
        let tag_addr = blk + block_size - ATAG_SIZE;
        AlcuAtag {
            packed: crr.load(tag_addr),
            term: crr.load(tag_addr + WORD) as u64,
        }
    }

    /// Scan one carrier for allocated blocks with `ATAG_BLK_HDR_FLG`.
    /// Returns `(blocks_scanned, unscanned_size)` matching `gather_ahist_scan`
    /// (`erl_alloc_util.c:7747-7802`).
    fn scan_carrier_atags(
        mbc_header_size: usize,
        crr: CarrierRef,
        visit: &mut impl FnMut(AlcuAtag, usize),
    ) -> (usize, usize) {
        if crr.is_sbc() {
            let blk = crr.first_blk(0);
            let bhdr = crr.load(blk);
            if bhdr & HIGH_BIT != 0 {
                let block_size = bhdr & SBC_BLK_SZ_MASK;
                visit(Self::read_atag(crr, blk, block_size), block_size);
            }
            return (1, 0);
        }
        let mut scanned_bytes = mbc_header_size;
        let mut blk = crr.first_blk(scanned_bytes);
        let mut blocks_scanned = 1usize;
        loop {
            let bhdr = crr.load(blk);
            let free = bhdr & FREE != 0;
            let block_size = if free {
                bhdr & MBC_FBLK_SZ_MASK
            } else {
                bhdr & MBC_ABLK_SZ_MASK
            };
            if !free && bhdr & HIGH_BIT != 0 {
                visit(Self::read_atag(crr, blk, block_size), block_size);
            }
            scanned_bytes += block_size;
            if blocks_scanned >= BLOCKSCAN_BAILOUT_THRESHOLD {
                return (blocks_scanned, crr.size().saturating_sub(scanned_bytes));
            }
            if bhdr & LAST != 0 {
                return (blocks_scanned, 0);
            }
            blk += block_size;
            blocks_scanned += 1;
        }
    }

    /// Every real carrier of the instance, multiblock carriers first (skips zero-sized dummy
    /// blockscan cursors).
    fn all_carriers(&self) -> Vec<CarrierRef> {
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
    fn carrier_of(&self, key: usize) -> Option<CarrierRef> {
        self.all_carriers()
            .into_iter()
            .find(|crr| key >= crr.start() && key < crr.start() + crr.size())
    }

    /// The carrier at address `start`, which the caller derived from a block header
    /// (`ABLK_TO_MBC`, `BLK_TO_SBC`), a free block's carrier word (`FBLK_TO_MBC`), a carrier tree
    /// node or a carrier list link.
    #[inline(always)]
    fn crr(&self, start: usize) -> CarrierRef {
        debug_assert!(self.is_own_carrier(start), "carrier {start:#x}");
        Self::crr_unlinked(start)
    }

    /// `crr` without the debug check of list membership, for a carrier being linked, unlinked
    /// or moved, whose header word 0 is already written.
    #[inline(always)]
    #[allow(unsafe_code)]
    fn crr_unlinked(start: usize) -> CarrierRef {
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
    fn fblk_to_mbc(&self, blk: usize) -> CarrierRef {
        let carrier = WordView::new(blk as *mut u64, 2)
            .read_word(1)
            .expect("free block carrier word");
        self.crr(carrier as usize)
    }

    /// Reads word `word` of the block or carrier node at address `key`, checked against the
    /// carrier holding it, for the validator.
    fn word_at(&self, key: usize, word: usize) -> Result<usize, AllocError> {
        let crr = self.carrier_of(key).ok_or(AllocError::Corrupt)?;
        let addr = key + word * WORD;
        if !crr.holds(addr) {
            return Err(AllocError::Corrupt);
        }
        Ok(crr.load(addr))
    }

    /// Decodes the block header at `key` of carrier `crr`; SBC blocks carry all three flags like
    /// erts' SBC_BLK_HDR.
    fn blk_in(&self, crr: CarrierRef, key: usize) -> Result<Block, AllocError> {
        if !crr.holds(key) {
            return Err(AllocError::Corrupt);
        }
        let header = crr.load(key);
        if crr.is_sbc() {
            return Ok(Block {
                offset: key,
                size: header & SBC_BLK_SZ_MASK,
                allocated: true,
                prev_free: true,
                last: true,
            });
        }
        let allocated = header & FREE == 0;
        let size = if allocated {
            header & MBC_ABLK_SZ_MASK
        } else {
            header & MBC_FBLK_SZ_MASK
        };
        Ok(Block {
            offset: key,
            size,
            allocated,
            prev_free: header & PREV_FREE != 0,
            last: header & LAST != 0,
        })
    }

    /// The carrier and block of a live allocation, from its block header (`UMEM2BLK`,
    /// `IS_SBC_BLK`, `BLK_TO_SBC`, `ABLK_TO_MBC`), as erts trusts the pointer it is given.
    #[inline(always)]
    fn live_block(&self, key: usize) -> Result<(CarrierRef, Block), AllocError> {
        let header = WordView::new(key as *mut u64, 1)
            .read_word(0)
            .ok_or(AllocError::InvalidAllocation)? as usize;
        let crr = if is_sbc_blk_hdr(header) {
            self.crr(blk_to_sbc(key))
        } else {
            if header & FREE != 0 {
                return Err(AllocError::InvalidAllocation);
            }
            self.crr(ablk_to_mbc(key, header))
        };
        let block = self.blk_in(crr, key)?;
        if !block.allocated || block.size == 0 {
            return Err(AllocError::InvalidAllocation);
        }
        Ok((crr, block))
    }

    /// Blocks of one carrier in address order, walked through their headers.
    fn carrier_blocks(&self, crr: CarrierRef) -> Result<Vec<Block>, AllocError> {
        #[cfg(test)]
        self.carrier_walks.set(self.carrier_walks.get() + 1);
        let end = crr.start() + crr.size();
        let mut blocks = Vec::new();
        let mut pos = crr.first_blk(self.mbc_header_size());
        loop {
            let block = self.blk_in(crr, pos)?;
            if block.size == 0 || pos + block.size > end {
                return Err(AllocError::Corrupt);
            }
            let last = block.last;
            pos += block.size;
            blocks.push(block);
            if last {
                return Ok(blocks);
            }
        }
    }

    /// Copies `len` payload bytes from the block `from` of carrier `from_crr` to the block `to`
    /// of carrier `to_crr`; the ranges may overlap inside one carrier (`sys_memmove`).
    fn copy_payload(
        &mut self,
        from_crr: CarrierRef,
        from: usize,
        to_crr: CarrierRef,
        to: usize,
        len: usize,
    ) {
        let (source, target) = (from + BLOCK_HEADER, to + BLOCK_HEADER);
        if from_crr.start() == to_crr.start() {
            let low = source.min(target);
            let span = source.max(target) + len - low;
            from_crr
                .bytes_mut(low, span)
                .copy_within(source - low..source - low + len, target - low);
        } else {
            to_crr
                .bytes_mut(target, len)
                .copy_from_slice(from_crr.bytes(source, len));
        }
    }

    /// Port of aoff_largest_fblk_in_mbc, erl_ao_firstfit_alloc.c, OTP-29.1.1: the carrier tree
    /// node holds the largest free block size of its carrier.
    #[inline(always)]
    fn aoff_largest_fblk_in_mbc(&self, crr: CarrierRef) -> usize {
        self.tn::<true>(crr.aoff_tree_node()).size()
    }

    /// Port of check_abandon_carrier, erl_alloc_util.c, OTP-29.1.1: decided from counters only.
    #[inline(always)]
    fn check_abandon_carrier(&mut self, crr: CarrierRef) -> Result<(), AllocError> {
        if self.disable_abandon != 0 {
            return Ok(());
        }
        let abandon = self.abandon_decision(crr);
        #[cfg(test)]
        if self.verify_abandon_by_walk {
            assert_eq!(
                abandon,
                self.abandon_decision_by_walk(crr),
                "carrier {:#x}",
                crr.start()
            );
        }
        if abandon {
            self.abandon_carrier(crr)?;
        }
        Ok(())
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

    /// The same decision recomputed by walking every carrier, for the tests.
    #[cfg(test)]
    fn abandon_decision_by_walk(&self, crr: CarrierRef) -> bool {
        let walks = self.carrier_walks.get();
        let decision = self.abandon_decision_walk_inner(crr);
        self.carrier_walks.set(walks);
        decision
    }

    #[cfg(test)]
    fn abandon_decision_walk_inner(&self, crr: CarrierRef) -> bool {
        if !self.abandon || self.cpool_no_carriers() >= self.options.acnl {
            return false;
        }
        if crr.is_sbc() || crr.start() == self.main_carrier {
            return false;
        }
        let (mut mbc_allocated, mut mbc_size) = (0, 0);
        for entry in self
            .carriers_of(self.mbc_list)
            .into_iter()
            .filter(|c| c.size() > 0)
        {
            mbc_size += entry.size();
            mbc_allocated += self
                .carrier_blocks(entry)
                .unwrap()
                .iter()
                .filter(|block| block.allocated)
                .map(|block| block.size)
                .sum::<usize>();
        }
        let blocks = self.carrier_blocks(crr).unwrap();
        let allocated = blocks
            .iter()
            .filter(|block| block.allocated)
            .map(|block| block.size)
            .sum::<usize>();
        let largest_free = blocks
            .iter()
            .filter(|block| !block.allocated)
            .map(|block| block.size)
            .max()
            .unwrap_or(0);
        mbc_allocated <= percent_limit(mbc_size, self.options.acul)
            && allocated <= percent_limit(crr.size(), self.options.acul)
            && (crr.thr_prgr() == cpool::THR_PRGR_INVALID
                || arinsal_thr_progress::has_reached_value(crr.thr_prgr() as u64))
            && largest_free >= self.options.acfml
    }

    /// Port of carrier_mem_discard_free_blocks, erl_alloc_util.c, OTP-29.1.1: whole pages of the
    /// free blocks after their tree node go back to the OS.
    fn discard_free_blocks(&mut self, crr: CarrierRef) -> Result<(), AllocError> {
        if self.options.acful == 0 || crr.blocks_size() > crr.discard_limit() {
            return Ok(());
        }
        let blocks = self.carrier_blocks(crr)?;
        let base = crr.start();
        let page = page_size();
        // The mapping stays owned by the carrier header; the view only advises on it.
        let mut region = std::mem::ManuallyDrop::new(carrier_region(crr));
        for block in blocks.iter().filter(|block| !block.allocated) {
            // Free-list links (header, carrier and tree words) stay intact: only whole pages after them go.
            let payload = block.offset + BF_NODE_SIZE;
            let end = block.offset + block.size - FOOTER;
            let discard_start = payload.div_ceil(page) * page;
            let discard_end = end / page * page;
            if discard_end > discard_start {
                region
                    .advise_range(
                        discard_start - base,
                        discard_end - discard_start,
                        libc::MADV_FREE,
                    )
                    .map_err(AllocError::mapped)?;
            }
        }
        Ok(())
    }

    /// Port of STAT_MBC_CPOOL_FETCH, erl_alloc_util.c, OTP-29.1.1: a fetched carrier and its
    /// blocks join the instance's statistics.
    fn stat_mbc_cpool_fetch(&mut self, crr: CarrierRef) {
        let size = crr.size();
        let mseg = crr.is_mseg();
        self.stats.carriers += 1;
        self.stats.carriers_size += size;
        self.carrier_added(false, mseg, size);
        if mseg {
            self.stats.mseg_carriers += 1;
            self.stats.mseg_carriers_size += size;
        } else {
            self.stats.sys_alloc_carriers += 1;
            self.stats.sys_alloc_carriers_size += size;
        }
        let (blocks, blocks_size) = crr.blocks_stat();
        let class = &mut self.class_stats[0];
        class.blocks.current += blocks;
        Self::update_series(&mut class.blocks);
        self.set_blocks_size(false, self.blocks_size_current(false) + blocks_size);
        self.update_carrier_peak();
    }

    /// Port of STAT_MBC_FREE with unlink_carrier and remove_mbc, the non-pooled half of
    /// destroy_carrier, erl_alloc_util.c, OTP-29.1.1.
    fn stat_mbc_free(&mut self, crr: CarrierRef) {
        let (mseg, size) = (crr.is_mseg(), crr.size());
        if is_aoff(self.strategy) {
            self.aoff_remove_mbc(crr);
        }
        self.unlink_carrier(false, crr);
        self.carrier_removed(false, mseg, size);
        self.stats.carriers -= 1;
        self.stats.carriers_size -= size;
        if mseg {
            self.stats.mseg_carriers -= 1;
            self.stats.mseg_carriers_size -= size;
        } else {
            self.stats.sys_alloc_carriers -= 1;
            self.stats.sys_alloc_carriers_size -= size;
        }
    }

    /// Resizes a block in the branch order of `do_erts_alcu_realloc`, then returns the resized
    /// payload address encoded by its block header.
    // Port of erts/emulator/beam/erl_alloc_util.c (`do_erts_alcu_realloc`), OTP-29.1.1.
    fn realloc(
        &mut self,
        allocation: Allocation,
        size: usize,
        busy: &mut Option<CarrierRef>,
    ) -> Result<Allocation, AllocError> {
        self.stats.realloc_calls += 1;
        let blk = allocation.id as usize;
        let header = WordView::new(blk as *mut u64, 1)
            .read_word(0)
            .ok_or(AllocError::InvalidAllocation)? as usize;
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
                return Err(AllocError::InvalidAllocation);
            }
            let crr = self.crr(blk_to_sbc(blk));
            let new_block_size = block_size(size, self.strategy, self.options.atags)?;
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
                let new_header = WordView::new(new_blk as *mut u64, 1)
                    .read_word(0)
                    .expect("allocated MBC block header") as usize;
                let new_crr = self.crr(ablk_to_mbc(new_blk, new_header));
                self.copy_payload(
                    crr,
                    blk,
                    new_crr,
                    new_blk,
                    size.min(old_block_size - BLOCK_HEADER),
                );
                self.block_removed(true, old_block_size);
                self.remove_carrier(crr)?;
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

        let new_block_size = block_size(size, self.strategy, self.options.atags)?;
        if sbc {
            let old_block_size = header & SBC_BLK_SZ_MASK;
            if old_block_size == 0 {
                return Err(AllocError::InvalidAllocation);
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
            return Err(AllocError::InvalidAllocation);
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
        self.stat_cpool_mbc_blk_free(crr, busy_carrier, old_block_size);
        self.mbc_free(crr, blk, self.alloc_ix, busy_carrier.then_some(busy))?;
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
            return Err(AllocError::InvalidAllocation);
        }
        let crr = self.crr(ablk_to_mbc(blk, header));
        let block_size = block_size(size, self.strategy, self.options.atags)?;
        if busy.is_some() {
            // A pooled carrier cannot be used for the new block while it is BUSY.
            let new_blk = self.alloc_mbc_blk(block_size)?;
            let new_header = WordView::new(new_blk as *mut u64, 1)
                .read_word(0)
                .expect("allocated MBC block header") as usize;
            let new_crr = self.crr(ablk_to_mbc(new_blk, new_header));
            self.copy_payload(
                crr,
                blk,
                new_crr,
                new_blk,
                size.min(old_block_size - BLOCK_HEADER),
            );
            self.stat_cpool_mbc_blk_free(crr, true, old_block_size);
            self.mbc_free(crr, blk, self.alloc_ix, Some(busy))?;
            return Ok(new_blk);
        }
        let get_block_size = block_size;
        let is_last = header & LAST != 0;
        let prev_free = header & PREV_FREE != 0;
        if old_block_size == block_size {
            return Ok(blk);
        }

        if block_size < old_block_size {
            let diff = old_block_size - block_size;
            let large_shrink =
                (diff as u128) * 100 > (self.options.rmbcmt as u128) * old_block_size as u128;
            if large_shrink {
                let (candidate, mut candidate_size) = if prev_free {
                    let previous = self.previous_block(crr, blk)?;
                    let previous_size = crr.load(previous) & MBC_FBLK_SZ_MASK;
                    (previous, old_block_size + previous_size)
                } else {
                    (blk, old_block_size)
                };
                if !is_last {
                    let next = blk + old_block_size;
                    let next_header = crr.load(next);
                    if next_header & FREE != 0 {
                        candidate_size += next_header & MBC_FBLK_SZ_MASK;
                    }
                }
                let new_blk =
                    (self.get_free_block)(self, get_block_size, candidate, candidate_size);
                if new_blk != 0 || candidate != blk {
                    if new_blk != 0 {
                        let new_crr = self.fblk_to_mbc(new_blk);
                        let used_size = self.mbc_alloc(new_crr, new_blk, block_size);
                        self.block_added(false, used_size);
                        self.cpool_alloc_op();
                        new_crr.stat_blk_alloc(self.alloc_ix, used_size);
                        self.copy_payload(
                            crr,
                            blk,
                            new_crr,
                            new_blk,
                            size.min(old_block_size - BLOCK_HEADER),
                        );
                        self.block_removed(false, old_block_size);
                        self.mbc_free(crr, blk, self.alloc_ix, None)?;
                        return Ok(new_blk);
                    }
                    return self.mbc_realloc_into_previous(
                        crr,
                        blk,
                        header,
                        old_block_size,
                        block_size,
                    );
                }
            }

            let next_header = if is_last {
                None
            } else {
                Some(crr.load(blk + old_block_size))
            };
            if (is_last || next_header.is_some_and(|next| next & FREE == 0))
                && diff < min_block_size(self.strategy)
            {
                return Ok(blk);
            }

            let old_next = blk + old_block_size;
            let mut tail = Block {
                offset: blk + block_size,
                size: diff,
                allocated: false,
                prev_free: false,
                last: is_last,
            };
            if let Some(next_header) = next_header.filter(|next| next & FREE != 0) {
                let next_size = next_header & MBC_FBLK_SZ_MASK;
                let next = self.blk_in(crr, old_next)?;
                self.unlink_free(crr, next.offset)?;
                tail.size += next_size;
                tail.last = next.last;
            } else if !is_last {
                crr.set_prev_free(old_next);
            }
            self.write_block(
                crr,
                &Block {
                    size: block_size,
                    allocated: true,
                    last: false,
                    offset: blk,
                    prev_free,
                },
            )?;
            self.write_block(crr, &tail)?;
            self.link_free(crr, tail.offset)?;
            self.block_resized(false, old_block_size, block_size);
            self.cpool_realloc_op();
            crr.stat_blk_resize(self.alloc_ix, old_block_size, block_size);
            self.check_abandon_carrier(crr)?;
            return Ok(blk);
        }

        let next = if is_last {
            None
        } else {
            let offset = blk + old_block_size;
            Some((offset, self.blk_in(crr, offset)?))
        };
        if let Some((next_offset, next_block)) = next
            && !next_block.allocated
            && get_block_size <= old_block_size + next_block.size
        {
            self.unlink_free(crr, next_offset)?;
            let remainder = next_block.size - (block_size - old_block_size);
            let (used_size, last) = if remainder < min_block_size(self.strategy) {
                (block_size + remainder, next_block.last)
            } else {
                (block_size, false)
            };
            let grown = Block {
                size: used_size,
                allocated: true,
                last,
                offset: blk,
                prev_free,
            };
            self.write_block(crr, &grown)?;
            if remainder >= min_block_size(self.strategy) {
                let tail = Block {
                    offset: blk + block_size,
                    size: remainder,
                    allocated: false,
                    prev_free: false,
                    last: next_block.last,
                };
                self.write_block(crr, &tail)?;
                if !tail.last {
                    self.set_next_prev_free(crr, &tail, true)?;
                }
                self.link_free(crr, tail.offset)?;
            } else if !grown.last {
                self.set_next_prev_free(crr, &grown, false)?;
            }
            self.block_resized(false, old_block_size, used_size);
            crr.stat_blk_resize(self.alloc_ix, old_block_size, used_size);
            return Ok(blk);
        }

        let mut candidate = 0;
        let mut candidate_size = 0;
        if prev_free {
            candidate = self.previous_block(crr, blk)?;
            candidate_size = old_block_size + (crr.load(candidate) & MBC_FBLK_SZ_MASK);
            if let Some((next_offset, next_block)) = next
                && !next_block.allocated
            {
                candidate_size += next_block.size;
                debug_assert_eq!(next_offset, blk + old_block_size);
            }
        }

        if candidate_size < get_block_size {
            let new_blk = self.alloc_mbc_blk(block_size)?;
            let new_header = WordView::new(new_blk as *mut u64, 1)
                .read_word(0)
                .expect("allocated MBC block header") as usize;
            let new_crr = self.crr(ablk_to_mbc(new_blk, new_header));
            self.copy_payload(
                crr,
                blk,
                new_crr,
                new_blk,
                size.min(old_block_size - BLOCK_HEADER),
            );
            self.block_removed(false, old_block_size);
            self.mbc_free(crr, blk, self.alloc_ix, None)?;
            return Ok(new_blk);
        }

        let new_blk = (self.get_free_block)(self, get_block_size, candidate, candidate_size);
        if new_blk != 0 {
            let new_crr = self.fblk_to_mbc(new_blk);
            let used_size = self.mbc_alloc(new_crr, new_blk, block_size);
            self.block_added(false, used_size);
            self.cpool_alloc_op();
            new_crr.stat_blk_alloc(self.alloc_ix, used_size);
            self.copy_payload(
                crr,
                blk,
                new_crr,
                new_blk,
                size.min(old_block_size - BLOCK_HEADER),
            );
            self.block_removed(false, old_block_size);
            self.mbc_free(crr, blk, self.alloc_ix, None)?;
            return Ok(new_blk);
        }

        self.mbc_realloc_into_previous(crr, blk, header, old_block_size, block_size)
    }

    /// Completes `mbc_realloc`'s overlap move into the contiguous previous block.
    // Port of the `move_into_new_blk` branch of `mbc_realloc`, erl_alloc_util.c, OTP-29.1.1.
    fn mbc_realloc_into_previous(
        &mut self,
        crr: CarrierRef,
        blk: usize,
        header: usize,
        old_block_size: usize,
        block_size: usize,
    ) -> Result<usize, AllocError> {
        if header & PREV_FREE == 0 {
            return Err(AllocError::Corrupt);
        }
        let previous = self.previous_block(crr, blk)?;
        let previous_block = self.blk_in(crr, previous)?;
        let previous_size = previous_block.size;
        let old_next_offset = blk + old_block_size;
        let old_last = header & LAST != 0;
        let next = if old_last {
            None
        } else {
            Some(self.blk_in(crr, old_next_offset)?)
        };
        let mut total_size = previous_size + old_block_size;
        let mut last = old_last;
        self.unlink_free(crr, previous)?;
        if let Some(next_block) = next.filter(|next| !next.allocated) {
            total_size += next_block.size;
            last = next_block.last;
            self.unlink_free(crr, next_block.offset)?;
        }

        let copy_size = block_size.min(old_block_size) - BLOCK_HEADER;
        self.copy_payload(crr, blk, crr, previous, copy_size);

        let remainder = total_size - block_size;
        let split = remainder >= min_block_size(self.strategy);
        let used_size = if split { block_size } else { total_size };
        let moved = Block {
            offset: previous,
            size: used_size,
            allocated: true,
            prev_free: previous_block.prev_free,
            last: last && !split,
        };
        self.write_block(crr, &moved)?;
        if split {
            let tail = Block {
                offset: previous + block_size,
                size: remainder,
                allocated: false,
                prev_free: false,
                last,
            };
            self.write_block(crr, &tail)?;
            if !tail.last {
                self.set_next_prev_free(crr, &tail, true)?;
            }
            self.link_free(crr, tail.offset)?;
        } else if !last {
            self.set_next_prev_free(crr, &moved, false)?;
        }

        self.block_added(false, used_size);
        self.cpool_alloc_op();
        crr.stat_blk_alloc(self.alloc_ix, used_size);
        self.block_removed(false, old_block_size);
        self.cpool_free_op();
        crr.stat_blk_free(self.alloc_ix, old_block_size);
        Ok(previous)
    }

    /// Reads current and peak allocator counters.
    pub fn stats(&self) -> AllocStats {
        self.stats
    }

    /// Returns current MBC/SBC state and per-instance call counters.
    pub fn info(&self) -> AllocatorInfo {
        let mut mbcs = AllocatorClassInfo::default();
        let mut sbcs = AllocatorClassInfo::default();
        for crr in self.all_carriers() {
            let class = if crr.is_sbc() { &mut sbcs } else { &mut mbcs };
            class.carriers += 1;
            class.carriers_size += crr.size();
            if crr.is_mseg() {
                class.mseg_alloc_carriers += 1;
                class.mseg_alloc_carriers_size += crr.size();
            } else {
                class.sys_alloc_carriers += 1;
                class.sys_alloc_carriers_size += crr.size();
            }
        }
        for (info, stats, sbc) in [
            (&mut mbcs, self.class_stats[0], false),
            (&mut sbcs, self.class_stats[1], true),
        ] {
            info.blocks = stats.blocks.current;
            info.blocks_size = self.blocks_size_current(sbc);
            info.blocks_max = stats.blocks.max;
            info.blocks_size_max = stats.blocks_size.max;
            info.blocks_max_ever = stats.blocks.max_ever;
            info.blocks_size_max_ever = stats.blocks_size.max_ever;
            info.carriers_max = stats.carriers.max;
            info.carriers_size_max = stats.carriers_size.max;
            info.carriers_max_ever = stats.carriers.max_ever;
            info.carriers_size_max_ever = stats.carriers_size.max_ever;
            info.mseg_alloc_carriers_max = stats.mseg_carriers.max;
            info.mseg_alloc_carriers_size_max = stats.mseg_carriers_size.max;
            info.mseg_alloc_carriers_max_ever = stats.mseg_carriers.max_ever;
            info.mseg_alloc_carriers_size_max_ever = stats.mseg_carriers_size.max_ever;
            info.sys_alloc_carriers_max = stats.sys_carriers.max;
            info.sys_alloc_carriers_size_max = stats.sys_carriers_size.max;
            info.sys_alloc_carriers_max_ever = stats.sys_carriers.max_ever;
            info.sys_alloc_carriers_size_max_ever = stats.sys_carriers_size.max_ever;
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
            options: AllocUtilOptions {
                sbct: self.sbct(),
                ..self.options
            },
            mbcs,
            sbcs,
            calls: self.stats,
            call_counts: AllocatorCallCounts {
                alloc: call_count(self.stats.alloc_calls),
                free: call_count(self.stats.free_calls),
                realloc: call_count(self.stats.realloc_calls),
                mseg_alloc: call_count(self.stats.mseg_alloc_calls),
                mseg_dealloc: call_count(self.stats.mseg_dealloc_calls),
                mseg_realloc: call_count(self.stats.mseg_realloc_calls),
                sys_alloc: call_count(self.stats.sys_alloc_calls),
                sys_free: call_count(self.stats.sys_free_calls),
                sys_realloc: call_count(self.stats.sys_realloc_calls),
            },
            // Port of info_cpool, erl_alloc_util.c, OTP-29.1.1: only an instance with the pool
            // enabled reports it, with its own statistics and call counters.
            mbcs_pool: self.cpool.as_ref().map(|_| {
                let (carriers, carriers_size, blocks, blocks_size) =
                    crate::raw::allctr_cpool_stat(self.owner_address()).read_stat();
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

    /// Writes bytes into an allocation with checked bounds.
    pub fn write(
        &mut self,
        allocation: Allocation,
        offset: usize,
        bytes: &[u8],
    ) -> Result<(), AllocError> {
        let (crr, block) = self.live_block(allocation.id as usize)?;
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
        let (crr, block) = self.live_block(allocation.id as usize)?;
        offset
            .checked_add(out.len())
            .filter(|end| *end <= allocation.size && *end <= block.size - BLOCK_HEADER)
            .ok_or(AllocError::OutOfBounds)?;
        out.copy_from_slice(crr.bytes(block.offset + BLOCK_HEADER + offset, out.len()));
        Ok(())
    }

    /// Checks block chains, footer/header agreement, allocation ownership, and free index.
    pub fn validate(&self) -> Result<(), AllocError> {
        let mut free = HashSet::default();
        let mut count = [0usize; 2];
        let mut bytes = [0usize; 2];
        for (list, sbc) in [(self.mbc_list, false), (self.sbc_list, true)] {
            let mut prev = 0;
            for c in self.carriers_of(list) {
                if c.prev() != prev || c.is_sbc() != sbc {
                    return Err(AllocError::Corrupt);
                }
                prev = c.start();
            }
            if list.last != prev {
                return Err(AllocError::Corrupt);
            }
        }
        for c in self.all_carriers() {
            let sbc = c.is_sbc();
            let base = c.start();
            let end = base + c.size();
            let mut pos = c.first_blk(self.mbc_header_size());
            if (!sbc && (base & !SACRR_UNIT_MASK) != 0)
                || WordView::new(base as *mut u64, CARRIER_ALLCTR_WORD + 1)
                    .read_word(CARRIER_ALLCTR_WORD)
                    != Some(crr_allctr_word(self.owner_address(), 0))
            {
                return Err(AllocError::Corrupt);
            }
            let mut previous_free = false;
            let mut carrier_bytes = 0;
            let mut carrier_blocks = 0;
            while pos < end {
                let b = self.blk_in(c, pos)?;
                if b.size < min_block_size(self.strategy) || pos + b.size > end {
                    return Err(AllocError::Corrupt);
                }
                let h = c.load(pos);
                if (sbc && h & SBC_BLK_HDR_FLG != SBC_BLK_HDR_FLG)
                    || (!sbc && b.prev_free != previous_free)
                    || (!sbc && previous_free && !b.allocated)
                {
                    return Err(AllocError::Corrupt);
                }
                previous_free = !b.allocated;
                if !b.allocated && !sbc {
                    free.insert(pos);
                    if c.load(pos + WORD) != base {
                        return Err(AllocError::Corrupt);
                    }
                    if !b.last && c.load(pos + b.size - WORD) != b.size {
                        return Err(AllocError::Corrupt);
                    }
                } else {
                    if !sbc && ablk_to_mbc(pos, h) != base {
                        return Err(AllocError::Corrupt);
                    }
                    count[usize::from(sbc)] += 1;
                    bytes[usize::from(sbc)] += b.size;
                    carrier_bytes += b.size;
                    carrier_blocks += 1;
                }
                pos += b.size;
                if b.last {
                    if !sbc && pos != end {
                        return Err(AllocError::Corrupt);
                    }
                    break;
                }
            }
            if !sbc && pos != end {
                return Err(AllocError::Corrupt);
            }
            if !sbc
                && (carrier_bytes != c.blocks_size()
                    || (carrier_blocks, carrier_bytes) != c.blocks_stat())
            {
                return Err(AllocError::Corrupt);
            }
        }
        if self.abandon_limit
            != percent_limit(self.class_stats[0].carriers_size.current, self.options.acul)
        {
            return Err(AllocError::Corrupt);
        }
        if free != self.tree_free_blocks()?
            || (0..2).any(|class| {
                count[class] != self.class_stats[class].blocks.current
                    || bytes[class] != self.blocks_size_current(class == 1)
            })
        {
            return Err(AllocError::Corrupt);
        }
        if is_aoff(self.strategy) {
            // A multiblock carrier is in the carrier tree exactly while it is in `mbc_list`.
            let mut in_tree = HashSet::default();
            self.carrier_tree_nodes(self.aoff_carrier_root.get(), &mut in_tree)?;
            let mbcs: Vec<CarrierRef> = self
                .carriers_of(self.mbc_list)
                .into_iter()
                .filter(|c| c.size() > 0)
                .collect();
            if in_tree.len() != mbcs.len() {
                return Err(AllocError::Corrupt);
            }
            for crr in mbcs {
                let root = crr.aoff_root().get();
                self.validate_aoff_tree(root, 0, None, None, false)?;
                let largest = if root == 0 {
                    0
                } else {
                    self.node_word(root, TREE_FLAGS_WORD)? >> 32
                };
                if !in_tree.contains(&crr.aoff_tree_node())
                    || self.tree_node_size(crr.aoff_tree_node())? != largest
                {
                    return Err(AllocError::Corrupt);
                }
            }
            self.validate_aoff_tree(self.aoff_carrier_root.get(), 0, None, None, true)?;
        }
        Ok(())
    }

    /// The nodes of the aoff carrier tree under `node`, for the validator.
    fn carrier_tree_nodes(&self, node: usize, out: &mut HashSet<usize>) -> Result<(), AllocError> {
        if node == 0 {
            return Ok(());
        }
        if !out.insert(node) {
            return Err(AllocError::Corrupt);
        }
        self.carrier_tree_nodes(self.node_word(node, TREE_LEFT_WORD)?, out)?;
        self.carrier_tree_nodes(self.node_word(node, TREE_RIGHT_WORD)?, out)
    }

    fn validate_aoff_tree(
        &self,
        node: usize,
        parent: usize,
        lower: Option<(usize, usize)>,
        upper: Option<(usize, usize)>,
        carrier_tree: bool,
    ) -> Result<(usize, usize), AllocError> {
        if node == 0 {
            return Ok((1, 0));
        }
        let node_carrier = self.is_aoff_carrier_node(node);
        let has_tree_flag = self.node_word(node, TREE_FLAGS_WORD)? as u32 & TREE_NODE as u32 != 0;
        let expected_tree_flag = self.strategy == Strategy::AoffCbf && !carrier_tree;
        if node_carrier != carrier_tree
            || self.node_word(node, TREE_PARENT_WORD)? != parent
            || has_tree_flag != expected_tree_flag
        {
            return Err(AllocError::Corrupt);
        }
        let size = self.tree_node_size(node)?;
        let key = if carrier_tree || self.strategy == Strategy::Aoff {
            (0, node)
        } else if self.strategy == Strategy::AoffCbf {
            (size, 0)
        } else {
            (size, node)
        };
        if lower.is_some_and(|bound| key <= bound) || upper.is_some_and(|bound| key >= bound) {
            return Err(AllocError::Corrupt);
        }
        let left = self.node_word(node, TREE_LEFT_WORD)?;
        let right = self.node_word(node, TREE_RIGHT_WORD)?;
        let red = self.is_red(node)?;
        if red && (self.is_red(left)? || self.is_red(right)?) {
            return Err(AllocError::Corrupt);
        }
        let (left_height, left_max) =
            self.validate_aoff_tree(left, node, lower, Some(key), carrier_tree)?;
        let (right_height, right_max) =
            self.validate_aoff_tree(right, node, Some(key), upper, carrier_tree)?;
        let max_size = size.max(left_max).max(right_max);
        if left_height != right_height || self.node_word(node, TREE_FLAGS_WORD)? >> 32 != max_size {
            return Err(AllocError::Corrupt);
        }
        Ok((left_height + usize::from(!red), max_size))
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
        let region = carrier_region(crr);
        let (resized, (new_base, new_carrier_size)) = if let Some(mapper) = self.mseg_mmapper {
            // Port of erts_alcu_mmapper_mseg_realloc, erl_alloc_util.c, OTP-29.1.1.
            self.stats.mseg_realloc_calls += 1;
            let mut region = region;
            let resized = mapper
                .resize(&mut region, requested_size, false)
                .map_err(AllocError::mapped);
            let parts = region.into_raw_parts();
            if resized.is_err() {
                return self.replace_sbc_carrier(crr, old_block_size, new_block_size, true);
            }
            (resized, parts)
        } else if is_mseg {
            self.stats.mseg_realloc_calls += 1;
            let mut segment = Segment::from_region(region, SegmentFlags::PageAligned);
            let mseg_size = align_to_unit(requested_size, SACRR_UNIT_SZ.max(page_size()))?;
            let resized = with_mseg_opt(self.mseg_opt, |ma| {
                ma.resize_carrier(
                    &mut segment,
                    mseg_size,
                    SegmentFlags::PageAligned,
                    MsegOptions {
                        absolute_shrink_threshold: self.options.asbcst,
                        relative_shrink_threshold: self.options.rsbcst,
                        ..MsegOptions::default()
                    },
                )
            })
            .map_err(AllocError::mapped);
            let parts = segment.into_region().into_raw_parts();
            if resized.is_err() {
                return self.replace_sbc_carrier(crr, old_block_size, new_block_size, true);
            }
            (resized, parts)
        } else {
            self.stats.sys_realloc_calls += 1;
            let mut region = region;
            let resized = region
                .resize_preserving(requested_size, page_size())
                .map_err(AllocError::mapped);
            let parts = region.into_raw_parts();
            if resized.is_err() {
                return self.replace_sbc_carrier(crr, old_block_size, new_block_size, false);
            }
            (resized, parts)
        };
        resized?;
        let flags = SBC | if is_mseg { MSEG_CARRIER } else { 0 };
        let new_crr = Self::crr_unlinked(new_base);
        new_crr.store(new_base, new_carrier_size | flags);
        self.relink_resized_carrier(true, old_base, old_prev, old_next, new_crr);
        let new_offset = new_base + SBC_HEADER;
        self.block_resized(true, old_block_size, new_block_size);
        self.stats.carriers_size = self.stats.carriers_size - old_carrier_size + new_carrier_size;
        self.carrier_resized(true, is_mseg, old_carrier_size, new_carrier_size);
        if is_mseg {
            self.stats.mseg_carriers_size =
                self.stats.mseg_carriers_size - old_carrier_size + new_carrier_size;
        } else {
            self.stats.sys_alloc_carriers_size =
                self.stats.sys_alloc_carriers_size - old_carrier_size + new_carrier_size;
        }
        new_crr.store(new_offset, new_block_size | SBC_BLK_HDR_FLG);
        self.update_carrier_peak();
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
        self.stats.carriers -= 1;
        self.stats.carriers_size -= old_carrier_size;
        if old_mseg {
            self.stats.mseg_carriers -= 1;
            self.stats.mseg_carriers_size -= old_carrier_size;
        } else {
            self.stats.sys_alloc_carriers -= 1;
            self.stats.sys_alloc_carriers_size -= old_carrier_size;
        }

        let replacement = self.add_sbc_with_allocation(
            new_block_size,
            !force_sys_alloc,
            force_sys_alloc,
            !force_sys_alloc,
        );
        let new_blk = match replacement {
            Ok(new_blk) => new_blk,
            Err(error) => {
                self.carrier_added(true, old_mseg, old_carrier_size);
                self.stats.carriers += 1;
                self.stats.carriers_size += old_carrier_size;
                if old_mseg {
                    self.stats.mseg_carriers += 1;
                    self.stats.mseg_carriers_size += old_carrier_size;
                } else {
                    self.stats.sys_alloc_carriers += 1;
                    self.stats.sys_alloc_carriers_size += old_carrier_size;
                }
                self.update_carrier_peak();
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
        self.update_carrier_peak();
        Ok(new_blk)
    }

    /// Port of create_carrier's SBC branch, erl_alloc_util.c, OTP-29.1.1.
    fn add_sbc(&mut self, size: usize) -> Result<usize, AllocError> {
        let may_use_mseg = self.stats.mseg_carriers < self.options.mmsbc;
        self.add_sbc_with_allocation(size, may_use_mseg, false, false)
    }

    /// Creates an SBC carrier with create_carrier's force-source flags.
    // Port of `create_carrier`'s SBC source selection, erl_alloc_util.c, OTP-29.1.1.
    fn add_sbc_with_allocation(
        &mut self,
        size: usize,
        may_use_mseg: bool,
        force_sys_alloc: bool,
        force_mseg_alloc: bool,
    ) -> Result<usize, AllocError> {
        let total = align_up(SBC_HEADER + size)?;
        self.cpool_alloc_block();
        let (memory, mseg) = self.allocate_carrier(
            total,
            may_use_mseg,
            SegmentFlags::PageAligned,
            force_sys_alloc,
            force_mseg_alloc,
        )?;
        let (base, total) = memory.into_raw_parts();
        let flags = SBC | if mseg { MSEG_CARRIER } else { 0 };
        let crr = self.new_carrier(base, total, flags, (0, 0, 0));
        let start = base + SBC_HEADER;
        // Port of SET_SBC_BLK_HDR, erl_alloc_util.c, OTP-29.1.1.
        crr.store(start, size | SBC_BLK_HDR_FLG);
        self.stats.carriers += 1;
        self.stats.carriers_size += total;
        self.carrier_added(true, mseg, total);
        if mseg {
            self.stats.mseg_carriers += 1;
            self.stats.mseg_carriers_size += total;
        } else {
            self.stats.sys_alloc_carriers += 1;
            self.stats.sys_alloc_carriers_size += total;
        }
        self.update_carrier_peak();
        Ok(start)
    }

    /// Port of create_carrier's MBC branch, erl_alloc_util.c, OTP-29.1.1: the carrier header,
    /// `link_carrier(&allctr->mbc_list)`, `creating_mbc` and the one free block.
    fn add_mbc(&mut self, needed: usize) -> Result<CarrierRef, AllocError> {
        let mbc_count = self.class_stats[0].carriers.current;
        let is_main = mbc_count == 0;
        let mut size = if is_main {
            self.options.mmbcs.max(self.mbc_header_size() + needed)
        } else {
            let completed_stages = mbc_count - 1;
            if completed_stages >= self.options.mbcgs {
                self.options.lmbcs
            } else {
                self.options.smbcs.saturating_add(
                    self.options
                        .lmbcs
                        .saturating_sub(self.options.smbcs)
                        .saturating_mul(completed_stages)
                        / self.options.mbcgs.max(1),
                )
            }
            .max(self.mbc_header_size() + needed)
        };
        size = size.max(self.mbc_header_size() + needed);
        size = align_up(size)?;
        if size > MBC_SZ_MAX_LIMIT {
            return Err(AllocError::Overflow);
        }
        let (memory, mseg) = self.allocate_carrier(
            size,
            !is_main && self.stats.mseg_carriers < self.options.mmmbc,
            SegmentFlags::PowerOfTwo,
            false,
            false,
        )?;
        if memory.len() > MBC_SZ_MAX_LIMIT {
            return Err(AllocError::Overflow);
        }
        let (base, size) = memory.into_raw_parts();
        // Port of cpool_init_carrier_data, erl_alloc_util.c, OTP-29.1.1: the limits are zero
        // without the pool.
        let cpool = if self.abandon {
            (
                0,
                percent_limit(size, self.options.acul),
                percent_limit(size, self.options.acful),
            )
        } else {
            (0, 0, 0)
        };
        let crr = self.new_carrier(base, size, if mseg { MSEG_CARRIER } else { 0 }, cpool);
        if is_main {
            self.main_carrier = base;
        }
        if is_aoff(self.strategy) {
            self.aoff_creating_mbc(crr);
        }
        let start = crr.first_blk(self.mbc_header_size());
        let free_size = size - (start - base);
        // Port of SET_MBC_FBLK_HDR, erl_alloc_util.c, OTP-29.1.1.
        crr.store(start, free_size | FREE | LAST);
        crr.store(start + WORD, base);
        self.stats.carriers += 1;
        self.stats.carriers_size += size;
        self.carrier_added(false, mseg, size);
        if mseg {
            self.stats.mseg_carriers += 1;
            self.stats.mseg_carriers_size += size;
        } else {
            self.stats.sys_alloc_carriers += 1;
            self.stats.sys_alloc_carriers_size += size;
        }
        self.update_carrier_peak();
        Ok(crr)
    }

    /// Writes the header of the carrier mapped at `base` (`size` bytes, `SBC` / `MSEG_CARRIER`
    /// in `flags`) and links it into its carrier list; a multiblock carrier gets the `cpool`
    /// fields `(total_blocks_size, abandon_limit, discard_limit)` and this instance as origin.
    ///
    /// Port of SET_CARRIER_HDR and link_carrier, erl_alloc_util.c, OTP-29.1.1.
    fn new_carrier(
        &mut self,
        base: usize,
        size: usize,
        flags: usize,
        cpool: (usize, usize, usize),
    ) -> CarrierRef {
        let sbc = flags & SBC != 0;
        let header_size = if sbc {
            SBC_HEADER
        } else {
            self.mbc_header_size()
        };
        let mut header = WordView::new(base as *mut u64, header_size / WORD);
        for word in 0..header_size / WORD {
            header.write_word(word, 0);
        }
        header.write_word(0, (size | flags) as u64);
        // Publish the owning instance in `crr->allctr` so `get_used_allctr` can read it.
        header.atomic_store(
            CARRIER_ALLCTR_WORD,
            crr_allctr_word(self.owner_address(), 0),
            Ordering::Release,
        );
        let crr = Self::crr_unlinked(base);
        if !sbc {
            crr.store(base + CPOOL_ORIG_ALLCTR_BYTE, self.owner_address());
            crr.store(base + CPOOL_TOTAL_BLOCKS_SIZE_BYTE, cpool.0);
            crr.store(base + CPOOL_ABANDON_LIMIT_BYTE, cpool.1);
            crr.store(base + CPOOL_DISCARD_LIMIT_BYTE, cpool.2);
            self.cpool_init_carrier_data(crr);
        }
        self.link_carrier(sbc, crr);
        crr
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
        if crr.is_mseg() {
            self.stats.mseg_dealloc_calls += 1;
        } else {
            self.stats.sys_free_calls += 1;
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

    /// Releases the mapping of the unlinked carrier `crr` to the literal super-carrier, the
    /// mseg cache or the OS.
    ///
    /// Port of the dealloc half of destroy_carrier, erl_alloc_util.c, OTP-29.1.1
    /// (`erts_mseg_dealloc` with the carrier size, `sys_dealloc`, the mmapper of literal_alloc).
    fn release_carrier(&mut self, crr: CarrierRef) {
        let (sbc, mseg) = (crr.is_sbc(), crr.is_mseg());
        let region = carrier_region(crr);
        if let Some(mapper) = self.mseg_mmapper {
            // Port of erts_alcu_mmapper_mseg_dealloc, erl_alloc_util.c, OTP-29.1.1.
            mapper.unmap(region);
        } else if mseg {
            let flags = if sbc {
                SegmentFlags::PageAligned
            } else {
                SegmentFlags::PowerOfTwo
            };
            with_mseg_opt(self.mseg_opt, |ma| {
                ma.dealloc(Segment::from_region(region, flags), self.mseg_opt);
            });
        } else {
            drop(region);
        }
    }

    fn allocate_carrier(
        &mut self,
        size: usize,
        may_use_mseg: bool,
        mseg_flags: SegmentFlags,
        force_sys_alloc: bool,
        force_mseg_alloc: bool,
    ) -> Result<(CarrierMemory, bool), AllocError> {
        if let Some(mapper) = self.mseg_mmapper {
            // Port of erts_alcu_mmapper_mseg_alloc, erl_alloc_util.c, OTP-29.1.1.
            self.stats.mseg_alloc_calls += 1;
            return mapper
                .map(size, mseg_flags == SegmentFlags::PowerOfTwo, true)
                .map(|region| (CarrierMemory::Mapped(region), true))
                .map_err(AllocError::mapped);
        }
        debug_assert!(!(force_sys_alloc && force_mseg_alloc));
        if force_mseg_alloc || (may_use_mseg && !force_sys_alloc) {
            self.stats.mseg_alloc_calls += 1;
            if let Ok(segment) = with_mseg_opt(self.mseg_opt, |ma| ma.alloc(size, mseg_flags)) {
                return Ok((CarrierMemory::Segmented(segment), true));
            }
            if force_mseg_alloc {
                return Err(AllocError::NoSpace);
            }
        }
        self.stats.sys_alloc_calls += 1;
        let mapped = if mseg_flags == SegmentFlags::PowerOfTwo {
            RawRegion::map_aligned(size, SACRR_UNIT_SZ.max(page_size()))
        } else {
            RawRegion::map(size)
        };
        match mapped {
            Ok(region) => Ok((CarrierMemory::Mapped(region), false)),
            Err(sys_error) if !force_sys_alloc && !force_mseg_alloc && !may_use_mseg => {
                self.stats.mseg_alloc_calls += 1;
                with_mseg_opt(self.mseg_opt, |ma| ma.alloc(size, mseg_flags))
                    .map(|segment| (CarrierMemory::Segmented(segment), true))
                    .map_err(|_| AllocError::mapped(sys_error))
            }
            Err(error) => Err(AllocError::mapped(error)),
        }
    }
    /// Writes a block header of carrier `crr` (encoding the superaligned carrier offset for
    /// allocated MBC blocks), plus the carrier word and size footer of a free MBC block.
    /// Port of SET_MBC_ABLK_HDR/SET_MBC_FBLK_HDR/SET_SBC_BLK_HDR/SET_BLK_SZ_FTR,
    /// erl_alloc_util.c:225-269,323-325, OTP-29.1.1.
    #[inline(always)]
    fn write_block(&mut self, crr: CarrierRef, b: &Block) -> Result<(), AllocError> {
        let sbc = crr.is_sbc();
        let header = if sbc {
            b.size | SBC_BLK_HDR_FLG
        } else if !b.allocated {
            let flags =
                FREE | (if b.prev_free { PREV_FREE } else { 0 }) | (if b.last { LAST } else { 0 });
            b.size | flags
        } else {
            let flags = (if b.prev_free { PREV_FREE } else { 0 }) | (if b.last { LAST } else { 0 });
            mbc_ablk_hdr(b.offset, crr.start(), b.size, flags)
        };
        if !crr.holds(b.offset) {
            return Err(AllocError::Corrupt);
        }
        crr.store(b.offset, header);
        if !sbc && !b.allocated {
            crr.store(b.offset + WORD, crr.start());
        }
        if !b.allocated && !b.last {
            crr.store(b.offset + b.size - WORD, b.size);
        }
        Ok(())
    }

    /// Sets or clears PREV_FREE on the block following `b`.
    /// Port of SET_PREV_BLK_FREE/SET_PREV_BLK_ALLOCED, erl_alloc_util.c:237-250, OTP-29.1.1:
    /// the allocator owns this carrier, so the flag update is an ordinary header-word RMW.
    #[inline(always)]
    fn set_next_prev_free(
        &mut self,
        crr: CarrierRef,
        b: &Block,
        value: bool,
    ) -> Result<(), AllocError> {
        if b.last {
            return Ok(());
        }
        let next = b.offset + b.size;
        debug_assert!(crr.holds(next));
        if value {
            crr.set_prev_free(next);
        } else {
            crr.clear_prev_free(next);
        }
        Ok(())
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
    fn node_word(&self, node: usize, word: usize) -> Result<usize, AllocError> {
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
    fn tree_node_size(&self, node: usize) -> Result<usize, AllocError> {
        Ok(self.tn::<true>(node).size())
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
        let blk_order = match self.strategy {
            Strategy::AoffCaobf => 2,
            Strategy::AoffCbf => 3,
            _ => 1,
        };
        crr.store(crr.start() + AOFF_BLK_ORDER_WORD * WORD, blk_order);
        crr.aoff_root().set(0);
        self.insert_tree_node::<true>(&self.aoff_carrier_root, node, 0, true, false);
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
        self.insert_tree_node::<true>(&self.aoff_carrier_root, node, size, true, false);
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

    /// Inserts the free block into the OTP intrusive bestfit tree/list.
    /// Port of `bf_link_free_block` and `aobf_link_free_block`, `erl_bestfit_alloc.c:592-818`, OTP-29.1.1.
    fn link_free(&mut self, crr: CarrierRef, node: usize) -> Result<(), AllocError> {
        let size = self.blk_in(crr, node)?.size;
        self.link_free_in(crr, node, size);
        Ok(())
    }

    fn unlink_free(&mut self, crr: CarrierRef, node: usize) -> Result<(), AllocError> {
        self.blk_in(crr, node)?;
        (self.unlink_free_block)(self, node);
        Ok(())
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

    fn list_insert_after_head(&mut self, list: FreeListId, node: usize) {
        let head = self.list_head(list);
        if head == 0 {
            return self.list_push_front(list, node);
        }
        let next = self.list_word(head, LIST_NEXT_WORD);
        self.set_list_word(node, LIST_PREV_WORD, head);
        self.set_list_word(node, LIST_NEXT_WORD, next);
        if next != 0 {
            self.set_list_word(next, LIST_PREV_WORD, node);
        }
        self.set_list_word(head, LIST_NEXT_WORD, node);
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

    fn list_nodes(&self, list: FreeListId) -> Result<Vec<usize>, AllocError> {
        let mut nodes = Vec::new();
        let mut node = self.list_head(list);
        while node != 0 {
            nodes.push(node);
            node = self.word_at(node, LIST_NEXT_WORD)?;
        }
        Ok(nodes)
    }

    #[inline(always)]
    fn link_free_in(&mut self, crr: CarrierRef, node: usize, size: usize) {
        (self.link_free_block)(self, crr, node, size)
    }

    /// Port of aoff_link_free_block, erl_ao_firstfit_alloc.c, OTP-29.1.1.
    fn aoff_link_free_block(&mut self, crr: CarrierRef, node: usize, size: usize) {
        let order = crr.load(crr.start() + AOFF_BLK_ORDER_WORD * WORD);
        self.insert_tree_node::<true>(crr.aoff_root(), node, size, order == 1, order == 3);
        self.aoff_raise_carrier_max(crr, size);
    }

    fn link_non_aoff_free_block(&mut self, _crr: CarrierRef, node: usize, size: usize) {
        if self.strategy == Strategy::GoodFit {
            let bucket = goodfit_bucket(size, self.goodfit_interval_d);
            self.list_push_front(FreeListId::Bucket(bucket), node);
            self.goodfit_mask[bucket / 64] |= 1 << (bucket % 64);
            return;
        }
        if self.strategy == Strategy::Afit {
            let head = self.afit_head;
            if head != 0 && self.fblk_size(head) > size {
                self.list_insert_after_head(FreeListId::Afit, node);
            } else {
                self.list_push_front(FreeListId::Afit, node);
            }
            return;
        }
        self.insert_tree_node::<false>(
            &self.free_root,
            node,
            size,
            false,
            self.strategy == Strategy::BestFit,
        );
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
        by_address: bool,
        bestfit: bool,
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
                let x_size = x.size();
                if A && x.max() < size {
                    x.set_max(size);
                }
                if bestfit && size == x_size {
                    let head_next = x.next();
                    blk.set_flags(0);
                    blk.set_parent(x.key());
                    blk.set_next(head_next);
                    if head_next != 0 {
                        self.tn::<A>(head_next).set_parent(node);
                    }
                    x.set_next(node);
                    return;
                }
                let go_left = if by_address {
                    node < x.key()
                } else {
                    (size, node) < (x_size, x.key())
                };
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
        if bestfit {
            blk.set_flags(blk.flags() | TREE_NODE);
            blk.set_next(0);
        }
    }

    /// First non-empty goodfit bucket at or above `from`, via `bucket_mask` like erl_goodfit_alloc.c.
    #[inline]
    fn next_goodfit_bucket(&self, from: usize) -> Option<usize> {
        let mut word = from / 64;
        if word >= self.goodfit_mask.len() {
            return None;
        }
        let mut bits = self.goodfit_mask[word] & (!0u64 << (from % 64));
        loop {
            if bits != 0 {
                return Some(word * 64 + bits.trailing_zeros() as usize);
            }
            word += 1;
            bits = *self.goodfit_mask.get(word)?;
        }
    }

    /// The free block a request of `need` bytes takes in a non-AOFF strategy.
    /// Port of goodfit_get_free_block,
    /// erl_goodfit_alloc.c:393; afit_get_free_block, erl_afit_alloc.c:123; and
    /// bf_get_free_block / aobf_get_free_block, erl_bestfit_alloc.c:657-865, OTP-29.1.1.
    #[inline]
    fn choose_free(&self, need: usize) -> Option<usize> {
        if self.strategy == Strategy::Afit {
            let head = self.afit_head;
            if head == 0 || self.fblk_size(head) < need {
                return None;
            }
            return Some(head);
        }
        if self.strategy == Strategy::GoodFit {
            let first_bucket = goodfit_bucket(need, self.goodfit_interval_d);
            let mut next_bucket = first_bucket;
            while let Some(bucket) = self.next_goodfit_bucket(next_bucket) {
                next_bucket = bucket + 1;
                let mut best = None;
                let mut node = self.goodfit_heads[bucket];
                let mut searched = 0;
                while node != 0 && searched < self.options.max_bucket_search.max(1) {
                    let size = self.fblk_size(node);
                    if size >= need && best.is_none_or(|(_, best_size)| size < best_size) {
                        best = Some((node, size));
                        if size == need {
                            break;
                        }
                    }
                    searched += 1;
                    node = self.list_word(node, LIST_NEXT_WORD);
                }
                if let Some((node, _)) = best {
                    return Some(node);
                }
            }
            return None;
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
                Strategy::Afit => false,
                Strategy::GoodFit | Strategy::BestFit => candidate_size <= free_size,
                Strategy::AddressOrderBestFit => (candidate_size, candidate) < (free_size, free),
                Strategy::Aoff | Strategy::AoffCbf | Strategy::AoffCaobf => unreachable!(),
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
                self.goodfit_mask[index / 64] &= !(1 << (index % 64));
            }
            return;
        }
        if self.strategy == Strategy::Afit {
            self.list_remove(FreeListId::Afit, node);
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
    fn is_red(&self, node: usize) -> Result<bool, AllocError> {
        if node != 0 && !self.is_tree_node_address(node) {
            return Err(AllocError::Corrupt);
        }
        Ok(if is_aoff(self.strategy) {
            self.red::<true>(node)
        } else {
            self.red::<false>(node)
        })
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

    fn tree_free_blocks(&self) -> Result<HashSet<usize>, AllocError> {
        fn walk(
            allocator: &AllctrState,
            node: usize,
            parent: usize,
            lower: Option<(usize, usize)>,
            upper: Option<(usize, usize)>,
            seen: &mut HashSet<usize>,
        ) -> Result<usize, AllocError> {
            if node == 0 {
                return Ok(1);
            }
            if !seen.insert(node) {
                return Err(AllocError::Corrupt);
            }
            let block = allocator.blk(node)?;
            if block.allocated
                || allocator.node_word(node, TREE_PARENT_WORD)? != parent
                || (allocator.node_word(node, TREE_FLAGS_WORD)? & TREE_NODE != 0)
                    != matches!(allocator.strategy, Strategy::BestFit | Strategy::AoffCbf)
            {
                return Err(AllocError::Corrupt);
            }
            let key = match allocator.strategy {
                Strategy::Aoff => (0, node),
                Strategy::AoffCbf => (block.size, 0),
                _ => (block.size, node),
            };
            if lower.is_some_and(|bound| key <= bound) || upper.is_some_and(|bound| key >= bound) {
                return Err(AllocError::Corrupt);
            }
            let left = allocator.node_word(node, TREE_LEFT_WORD)?;
            let right = allocator.node_word(node, TREE_RIGHT_WORD)?;
            let red = allocator.is_red(node)?;
            if red && (allocator.is_red(left)? || allocator.is_red(right)?) {
                return Err(AllocError::Corrupt);
            }
            if matches!(allocator.strategy, Strategy::BestFit | Strategy::AoffCbf) {
                let mut list = allocator.node_word(node, BF_NEXT_WORD)?;
                let mut previous = node;
                while list != 0 {
                    if !seen.insert(list)
                        || allocator
                            .blk(list)
                            .map_or(true, |b| b.allocated || b.size != block.size)
                        || allocator.node_word(list, TREE_FLAGS_WORD)? & TREE_NODE != 0
                        || allocator.node_word(list, TREE_PARENT_WORD)? != previous
                    {
                        return Err(AllocError::Corrupt);
                    }
                    previous = list;
                    list = allocator.node_word(list, BF_NEXT_WORD)?;
                }
            }
            let left_height = walk(allocator, left, node, lower, Some(key), seen)?;
            let right_height = walk(allocator, right, node, Some(key), upper, seen)?;
            if left_height != right_height {
                return Err(AllocError::Corrupt);
            }
            Ok(left_height + usize::from(!red))
        }
        let mut seen = HashSet::default();
        match self.strategy {
            Strategy::GoodFit => {
                let mut nodes = HashSet::default();
                for bucket in 0..self.goodfit_heads.len() {
                    for node in self.list_nodes(FreeListId::Bucket(bucket))? {
                        if !nodes.insert(node) {
                            return Err(AllocError::Corrupt);
                        }
                    }
                }
                return Ok(nodes);
            }
            Strategy::Afit => {
                let nodes = self.list_nodes(FreeListId::Afit)?;
                let set = nodes.iter().copied().collect::<HashSet<_>>();
                if set.len() != nodes.len() {
                    return Err(AllocError::Corrupt);
                }
                return Ok(set);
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
            if root != 0 && self.is_red(root)? {
                return Err(AllocError::Corrupt);
            }
            walk(self, root, 0, None, None, &mut seen)?;
        }
        Ok(seen)
    }
    /// The free block before the block at `offset` of carrier `crr`, found through its size
    /// footer (`PREV_BLK_SZ`).
    #[inline(always)]
    fn previous_block(&self, crr: CarrierRef, offset: usize) -> Result<usize, AllocError> {
        let size = crr.load(offset - WORD);
        let previous = offset.checked_sub(size).ok_or(AllocError::Corrupt)?;
        if size == 0 || previous < crr.first_blk(self.mbc_header_size()) {
            return Err(AllocError::Corrupt);
        }
        Ok(previous)
    }

    /// Decodes the block header at `key` in whichever carrier holds it, for the validator.
    fn blk(&self, key: usize) -> Result<Block, AllocError> {
        let crr = self.carrier_of(key).ok_or(AllocError::Corrupt)?;
        self.blk_in(crr, key)
    }

    /// Destroys a carrier whose only block was just freed and never linked into a free index.
    ///
    /// Port of destroy_carrier, erl_alloc_util.c, OTP-29.1.1: `unlink_carrier`, `remove_mbc`,
    /// the carrier statistics, then the mapping goes back.
    fn remove_carrier(&mut self, crr: CarrierRef) -> Result<(), AllocError> {
        let (sbc, mseg, size) = (crr.is_sbc(), crr.is_mseg(), crr.size());
        self.carrier_removed(sbc, mseg, size);
        self.stats.carriers -= 1;
        self.stats.carriers_size -= size;
        if mseg {
            self.stats.mseg_carriers -= 1;
            self.stats.mseg_carriers_size -= size;
        } else {
            self.stats.sys_alloc_carriers -= 1;
            self.stats.sys_alloc_carriers_size -= size;
        }
        self.unlink_and_release_carrier(crr);
        Ok(())
    }

    /// Unlinks and releases a carrier whose counters have already been updated.
    // Port of `unlink_carrier` and `dealloc_carrier`, erl_alloc_util.c, OTP-29.1.1.
    fn unlink_and_release_carrier(&mut self, crr: CarrierRef) {
        let (sbc, mseg) = (crr.is_sbc(), crr.is_mseg());
        if !sbc && is_aoff(self.strategy) {
            self.aoff_remove_mbc(crr);
        }
        self.unlink_carrier(sbc, crr);
        self.release_carrier(crr);
        if mseg {
            self.stats.mseg_dealloc_calls += 1;
        } else {
            self.stats.sys_free_calls += 1;
        }
    }
    fn update_carrier_peak(&mut self) {
        self.stats.max_carriers = self.stats.max_carriers.max(self.stats.carriers);
        self.stats.max_carriers_size = self.stats.max_carriers_size.max(self.stats.carriers_size);
        self.stats.max_mseg_carriers = self.stats.max_mseg_carriers.max(self.stats.mseg_carriers);
        self.stats.max_sys_alloc_carriers = self
            .stats
            .max_sys_alloc_carriers
            .max(self.stats.sys_alloc_carriers);
        self.stats.max_mseg_carriers_size = self
            .stats
            .max_mseg_carriers_size
            .max(self.stats.mseg_carriers_size);
        self.stats.max_sys_alloc_carriers_size = self
            .stats
            .max_sys_alloc_carriers_size
            .max(self.stats.sys_alloc_carriers_size);
        self.stats.max_ever_carriers = self.stats.max_ever_carriers.max(self.stats.max_carriers);
        self.stats.max_ever_carriers_size = self
            .stats
            .max_ever_carriers_size
            .max(self.stats.max_carriers_size);
        self.stats.max_ever_mseg_carriers = self
            .stats
            .max_ever_mseg_carriers
            .max(self.stats.mseg_carriers);
        self.stats.max_ever_sys_alloc_carriers = self
            .stats
            .max_ever_sys_alloc_carriers
            .max(self.stats.sys_alloc_carriers);
        self.stats.max_ever_mseg_carriers_size = self
            .stats
            .max_ever_mseg_carriers_size
            .max(self.stats.mseg_carriers_size);
        self.stats.max_ever_sys_alloc_carriers_size = self
            .stats
            .max_ever_sys_alloc_carriers_size
            .max(self.stats.sys_alloc_carriers_size);
    }
    #[inline]
    fn update_series(series: &mut ValueSeries) {
        if series.current > series.max {
            series.max = series.current;
            series.max_ever = series.max_ever.max(series.max);
        }
    }
    /// Sets `blocks[ix].curr.size` and its peaks.
    ///
    /// Port of STAT_BLK_ALLOC_1 / STAT_BLK_FREE_1 (erl_alloc_util.c, OTP-29.1.1).
    #[inline(always)]
    fn set_blocks_size(&mut self, sbc: bool, current: usize) {
        let peak = &mut self.class_stats[usize::from(sbc)].blocks_size;
        peak.current = current;
        if current > peak.max {
            peak.max = current;
            peak.max_ever = peak.max_ever.max(current);
        }
    }
    #[inline(always)]
    fn block_added(&mut self, sbc: bool, size: usize) {
        let class = &mut self.class_stats[usize::from(sbc)];
        class.blocks.current += 1;
        Self::update_series(&mut class.blocks);
        self.set_blocks_size(sbc, self.blocks_size_current(sbc) + size);
    }
    #[inline(always)]
    fn block_removed(&mut self, sbc: bool, size: usize) {
        self.class_stats[usize::from(sbc)].blocks.current -= 1;
        self.set_blocks_size(sbc, self.blocks_size_current(sbc) - size);
    }
    fn block_resized(&mut self, sbc: bool, old_size: usize, new_size: usize) {
        self.set_blocks_size(sbc, self.blocks_size_current(sbc) - old_size + new_size);
    }
    fn carrier_added(&mut self, sbc: bool, mseg: bool, size: usize) {
        let class = &mut self.class_stats[usize::from(sbc)];
        class.carriers.current += 1;
        class.carriers_size.current += size;
        Self::update_series(&mut class.carriers);
        Self::update_series(&mut class.carriers_size);
        let (count, bytes) = if mseg {
            (&mut class.mseg_carriers, &mut class.mseg_carriers_size)
        } else {
            (&mut class.sys_carriers, &mut class.sys_carriers_size)
        };
        count.current += 1;
        bytes.current += size;
        Self::update_series(count);
        Self::update_series(bytes);
        if !sbc {
            self.set_new_allctr_abandon_limit();
        }
    }

    /// Port of set_new_allctr_abandon_limit, erl_alloc_util.c, OTP-29.1.1.
    #[inline(always)]
    fn set_new_allctr_abandon_limit(&mut self) {
        self.abandon_limit =
            percent_limit(self.class_stats[0].carriers_size.current, self.options.acul);
    }
    fn carrier_removed(&mut self, sbc: bool, mseg: bool, size: usize) {
        let class = &mut self.class_stats[usize::from(sbc)];
        class.carriers.current -= 1;
        class.carriers_size.current -= size;
        let (count, bytes) = if mseg {
            (&mut class.mseg_carriers, &mut class.mseg_carriers_size)
        } else {
            (&mut class.sys_carriers, &mut class.sys_carriers_size)
        };
        count.current -= 1;
        bytes.current -= size;
        if !sbc {
            self.set_new_allctr_abandon_limit();
        }
    }
    fn carrier_resized(&mut self, sbc: bool, mseg: bool, old_size: usize, new_size: usize) {
        let class = &mut self.class_stats[usize::from(sbc)];
        class.carriers_size.current = class.carriers_size.current - old_size + new_size;
        Self::update_series(&mut class.carriers_size);
        let bytes = if mseg {
            &mut class.mseg_carriers_size
        } else {
            &mut class.sys_carriers_size
        };
        bytes.current = bytes.current - old_size + new_size;
        Self::update_series(bytes);
    }
}

impl AllctrState {
    // Port of erl_alloc_util.c (erts_alcu_stop, destroy_carrier), OTP-29.1.1.
    fn stop(&mut self) {
        assert_eq!(
            self.dc_list.first, 0,
            "drain retired carriers on their owner before stopping"
        );
        while self.sbc_list.first != 0 {
            let crr = Self::crr_unlinked(self.sbc_list.first);
            self.free_sbc(crr, crr.start() + SBC_HEADER)
                .expect("standalone SBC has a live block");
        }
        while self.mbc_list.first != 0 {
            let crr = Self::crr_unlinked(self.mbc_list.first);
            self.destroy_mbc(crr, None);
        }
    }
}

/// Allocation failure with no unsafe or unchecked pointer API.
#[derive(Debug)]
pub enum AllocError {
    Map(std::io::ErrorKind),
    NoSpace,
    InvalidAllocation,
    OutOfBounds,
    Corrupt,
    Overflow,
}
impl AllocError {
    /// Keeps the error `Copy`-like: a payload with drop glue (`io::Error`) makes every eagerly
    /// built `ok_or(AllocError::..)` on the hot success path call a destructor.
    fn mapped(error: MapError) -> Self {
        Self::Map(error.0.kind())
    }
}
impl std::fmt::Display for AllocError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for AllocError {}

/// Port of the `min_block_size` setup in erts_alcu_start (erl_alloc_util.c:6790),
/// erl_goodfit_alloc.c:90 (`sizeof(GFFreeBlock_t)`), erl_afit_alloc.c:69 (`sizeof(AFFreeBlock_t)`),
/// erl_bestfit_alloc.c:115 (`sizeof(RBTreeList_t)` / `sizeof(RBTree_t)`), and
/// erl_ao_firstfit_alloc.c:190 (`sizeof(AOFF_RBTree_t)`), OTP-29.1.1.
fn min_block_size(strategy: Strategy) -> usize {
    let node_size = match strategy {
        Strategy::BestFit | Strategy::Aoff | Strategy::AoffCbf | Strategy::AoffCaobf => {
            BF_NODE_SIZE
        }
        Strategy::AddressOrderBestFit => RB_NODE_SIZE,
        Strategy::GoodFit | Strategy::Afit => LIST_NODE_SIZE,
    };
    align_const(node_size + FOOTER)
}

fn is_aoff(strategy: Strategy) -> bool {
    matches!(
        strategy,
        Strategy::Aoff | Strategy::AoffCbf | Strategy::AoffCaobf
    )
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

#[inline(always)]
fn goodfit_bucket(size: usize, interval_d: usize) -> usize {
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

fn call_count(total: u64) -> CallCount {
    CallCount {
        giga: total / 1_000_000_000,
        count: (total % 1_000_000_000) as u32,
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
fn block_size(n: usize, strategy: Strategy, atags: u8) -> Result<usize, AllocError> {
    let overhead = BLOCK_HEADER + if atags != 0 { ATAG_SIZE } else { 0 };
    align_up(
        overhead
            .checked_add(n)
            .ok_or(AllocError::Overflow)?
            .max(min_block_size(strategy)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ddq::DdStatus;
    use proptest::{prop_assert, prop_assert_eq, proptest, test_runner::Config as ProptestConfig};
    #[test]
    fn otp_header_layout_matches_arm64_abi() {
        similar_asserts::assert_eq!(BLOCK_HEADER, WORD);
        similar_asserts::assert_eq!(std::mem::size_of::<BlockLayout>(), 2 * WORD);
        similar_asserts::assert_eq!(LIST_NODE_SIZE, 4 * WORD);
        similar_asserts::assert_eq!(RB_NODE_SIZE, 6 * WORD);
        similar_asserts::assert_eq!(BF_NODE_SIZE, 7 * WORD);
        similar_asserts::assert_eq!(min_block_size(Strategy::GoodFit), GF_MIN_BLOCK);
        similar_asserts::assert_eq!(min_block_size(Strategy::Afit), 40);
        similar_asserts::assert_eq!(min_block_size(Strategy::AddressOrderBestFit), 56);
        similar_asserts::assert_eq!(min_block_size(Strategy::BestFit), 64);
        similar_asserts::assert_eq!(min_block_size(Strategy::AoffCbf), 64);
        similar_asserts::assert_eq!(ALIGN, 8);
        similar_asserts::assert_eq!(SBC_HEADER, 32);
        similar_asserts::assert_eq!(MBC_HEADER, 352);
        similar_asserts::assert_eq!(AOFF_MBC_HEADER, 424);
        similar_asserts::assert_eq!(AOFF_ROOT_WORD * WORD, 408);
        similar_asserts::assert_eq!(ATAG_SIZE, 2 * WORD);
        similar_asserts::assert_eq!(block_size(200_032, Strategy::BestFit, 0).unwrap(), 200_040);
        similar_asserts::assert_eq!(block_size(200_032, Strategy::BestFit, 1).unwrap(), 200_056);
        similar_asserts::assert_eq!(block_size(16, Strategy::BestFit, 1).unwrap(), 64);
    }
    #[test]
    fn aoff_carrier_header_holds_block_root_and_order() {
        crate::typed::configure(1, 0).unwrap();
        for (strategy, order) in [
            (Strategy::Aoff, 1),
            (Strategy::AoffCaobf, 2),
            (Strategy::AoffCbf, 3),
        ] {
            let mut a = AllocUtil::new(strategy, AllocUtilOptions::default());
            let first = a.alloc(64).unwrap();
            let second = a.alloc(64).unwrap();
            let carrier = a.carriers_of(a.mbc_list)[0];
            let read = |word: usize| carrier.load(carrier.start() + word * WORD);
            assert_eq!(read(AOFF_BLK_ORDER_WORD), order);
            assert_ne!(read(AOFF_ROOT_WORD), 0);
            a.free(first).unwrap();
            a.free(second).unwrap();
            a.validate().unwrap();
        }
    }
    #[test]
    fn bf_and_aobf_allocate_and_coalesce() {
        crate::typed::configure(1, 0).unwrap();
        for s in [
            Strategy::BestFit,
            Strategy::AddressOrderBestFit,
            Strategy::Aoff,
            Strategy::AoffCbf,
            Strategy::AoffCaobf,
            Strategy::GoodFit,
            Strategy::Afit,
        ] {
            let mut a = AllocUtil::new(
                s,
                AllocUtilOptions {
                    sbct: 4096,
                    smbcs: 8192,
                    mmbcs: 8192,
                    lmbcs: 8192,
                    ..Default::default()
                },
            );
            let x = a.alloc(128).unwrap();
            let y = a.alloc(128).unwrap();
            a.free(x).unwrap();
            a.free(y).unwrap();
            a.validate().unwrap();
            assert_eq!(a.block_count(), 0);
        }
    }
    #[test]
    fn sbc_threshold_uses_runtime_option() {
        crate::typed::configure(1, 0).unwrap();
        let o = AllocUtilOptions {
            sbct: 128,
            ..Default::default()
        };
        let mut a = AllocUtil::new(Strategy::BestFit, o);
        let x = a.alloc(128).unwrap();
        assert_eq!(a.stats().mseg_carriers + a.stats().sys_alloc_carriers, 1);
        a.validate().unwrap();
        a.free(x).unwrap();
        assert_eq!(a.stats().carriers, 0);

        let options = AllocUtilOptions {
            sbct: 128,
            mmsbc: 0,
            ..Default::default()
        };
        let mut fallback = AllocUtil::new(Strategy::BestFit, options);
        let block = fallback.alloc(128).unwrap();
        assert_eq!(fallback.stats().sys_alloc_carriers, 1);
        fallback.free(block).unwrap();
    }
    #[test]
    fn sbc_realloc_obeys_shrink_move_threshold_and_updates_calls() {
        crate::typed::configure(1, 0).unwrap();
        let options = AllocUtilOptions {
            sbct: 512,
            rsbcmt: 100,
            mmsbc: 0,
            ..Default::default()
        };
        let mut allocator = AllocUtil::new(Strategy::BestFit, options);
        let block = allocator.alloc(600).unwrap();
        let resized = allocator.realloc(block, 300).unwrap();
        assert_eq!(allocator.stats().sys_realloc_calls, 1);
        assert_eq!(allocator.info().sbcs.blocks, 1);
        assert_eq!(allocator.info().mbcs.blocks, 0);
        allocator.validate().unwrap();
        allocator.free(resized).unwrap();
    }
    #[test]
    fn sbc_mseg_realloc_preserves_payload_and_accounts_resize() {
        crate::typed::configure(1, 0).unwrap();
        let options = AllocUtilOptions {
            sbct: 512,
            mmsbc: 1,
            ..Default::default()
        };
        let mut allocator = AllocUtil::new(Strategy::BestFit, options);
        let block = allocator.alloc(600).unwrap();
        allocator.write(block, 0, &[0x5a, 0xa5]).unwrap();
        let resized = allocator.realloc(block, 5000).unwrap();
        let mut bytes = [0; 2];
        allocator.read(resized, 0, &mut bytes).unwrap();
        assert_eq!(bytes, [0x5a, 0xa5]);
        assert_eq!(allocator.stats().mseg_realloc_calls, 1);
        allocator.validate().unwrap();
        allocator.free(resized).unwrap();
    }
    #[test]
    fn rmbcmt_controls_mbc_shrink_moves() {
        crate::typed::configure(1, 0).unwrap();
        let options = AllocUtilOptions {
            sbct: 4096,
            smbcs: 16 * 1024,
            mmbcs: 16 * 1024,
            lmbcs: 16 * 1024,
            rmbcmt: 0,
            ..Default::default()
        };
        let mut allocator = AllocUtil::new(Strategy::BestFit, options);
        let large = allocator.alloc(1000).unwrap();
        let hole = allocator.alloc(128).unwrap();
        let _guard = allocator.alloc(1000).unwrap();
        let old_offset = large.id;
        allocator.free(hole).unwrap();
        let smaller = allocator.realloc(large, 16).unwrap();
        assert_ne!(smaller.id, old_offset);
        assert_eq!(allocator.stats().alloc_calls, 3);
        assert_eq!(allocator.stats().free_calls, 1);
        allocator.validate().unwrap();
    }
    #[test]
    fn mbc_main_carrier_uses_sys_alloc_then_mseg_limit_applies() {
        crate::typed::configure(1, 0).unwrap();
        let options = AllocUtilOptions {
            sbct: 64 * 1024,
            mmbcs: 8192,
            smbcs: 8192,
            lmbcs: 8192,
            mmmbc: 1,
            ..Default::default()
        };
        let mut allocator = AllocUtil::new(Strategy::BestFit, options);
        let first = allocator.alloc(13_000).unwrap();
        similar_asserts::assert_eq!(allocator.stats().sys_alloc_carriers, 1);
        let second = allocator.alloc(13_000).unwrap();
        similar_asserts::assert_eq!(allocator.stats().mseg_carriers, 1);
        let third = allocator.alloc(4000).unwrap();
        similar_asserts::assert_eq!(allocator.stats().mseg_carriers, 1);
        similar_asserts::assert_eq!(allocator.stats().sys_alloc_carriers, 2);
        assert!(allocator.stats().mseg_alloc_calls >= 1);
        allocator.validate().unwrap();
        allocator.free(first).unwrap();
        allocator.free(second).unwrap();
        allocator.free(third).unwrap();

        let limited_options = AllocUtilOptions {
            mmmbc: 0,
            ..options
        };
        let mut limited = AllocUtil::new(Strategy::BestFit, limited_options);
        let first = limited.alloc(13_000).unwrap();
        let second = limited.alloc(13_000).unwrap();
        assert_eq!(limited.stats().mseg_carriers, 0);
        assert_eq!(limited.stats().sys_alloc_carriers, 2);
        limited.free(first).unwrap();
        limited.free(second).unwrap();
    }
    #[test]
    fn bestfit_uses_smallest_fit_and_aobf_breaks_ties_by_address() {
        crate::typed::configure(1, 0).unwrap();
        let options = AllocUtilOptions {
            sbct: 4096,
            smbcs: 16 * 1024,
            mmbcs: 16 * 1024,
            lmbcs: 16 * 1024,
            ..Default::default()
        };
        let mut best = AllocUtil::new(Strategy::BestFit, options);
        let large = best.alloc(1000).unwrap();
        let spacer = best.alloc(16).unwrap();
        let small = best.alloc(500).unwrap();
        let _guard = best.alloc(1000).unwrap();
        let small_address = small.id;
        best.free(large).unwrap();
        best.free(small).unwrap();
        let chosen = best.alloc(400).unwrap();
        assert_eq!(chosen.id, small_address);
        best.free(spacer).unwrap();

        let mut address = AllocUtil::new(Strategy::AddressOrderBestFit, options);
        let lower = address.alloc(500).unwrap();
        let separator = address.alloc(16).unwrap();
        let higher = address.alloc(500).unwrap();
        let _guard = address.alloc(1000).unwrap();
        let lower_address = address.allocation_ptr(lower).unwrap() as usize;
        address.free(lower).unwrap();
        address.free(higher).unwrap();
        let chosen = address.alloc(500).unwrap();
        let chosen_address = address.allocation_ptr(chosen).unwrap() as usize;
        assert_eq!(chosen_address, lower_address);
        address.free(separator).unwrap();
        address.validate().unwrap();
    }

    #[test]
    fn literal_allocator_returns_empty_carriers_to_the_reserved_range() {
        crate::typed::configure(1, 0).unwrap();
        let (start, end) = crate::mmap::literal_mapper().range();
        let options = crate::allocator::allocator("literal_alloc", 1)
            .unwrap()
            .options;
        let mut allocator =
            AllocUtil::new_for_type(Strategy::AddressOrderBestFit, options, "literal_alloc");
        allocator.initialize_main_carrier().unwrap();

        let first = allocator.alloc(600 * 1024).unwrap();
        let second = allocator.alloc(600 * 1024).unwrap();
        let second_ptr = allocator.allocation_ptr(second).unwrap() as usize;
        assert!(second_ptr >= start && second_ptr < end);
        similar_asserts::assert_eq!(allocator.stats().carriers, 2);

        allocator.free(second).unwrap();
        similar_asserts::assert_eq!(allocator.stats().carriers, 1);
        let reused = allocator.alloc(600 * 1024).unwrap();
        similar_asserts::assert_eq!(
            allocator.allocation_ptr(reused).unwrap() as usize,
            second_ptr
        );
        allocator.free(reused).unwrap();
        allocator.free(first).unwrap();
        allocator.validate().unwrap();
        allocator.stop();
    }

    #[test]
    fn afit_selects_the_largest_block_at_the_free_list_head() {
        crate::typed::configure(1, 0).unwrap();
        let options = AllocUtilOptions {
            sbct: 32 * 1024,
            smbcs: 16 * 1024,
            mmbcs: 16 * 1024,
            lmbcs: 16 * 1024,
            ..Default::default()
        };
        let mut allocator = AllocUtil::new(Strategy::Afit, options);
        let small = allocator.alloc(128).unwrap();
        let _separator = allocator.alloc(16).unwrap();
        let large = allocator.alloc(1024).unwrap();
        let _separator = allocator.alloc(16).unwrap();
        let _guard = allocator.alloc(14_400).unwrap();
        let large_offset = large.id as usize;
        allocator.free(small).unwrap();
        allocator.free(large).unwrap();
        assert_eq!(allocator.afit_head, large_offset);
        let reused = allocator.alloc(512).unwrap();
        assert_eq!(reused.id as usize, large_offset);
        assert_eq!(allocator.info().mbcs.carriers, 1);
        allocator.validate().unwrap();
    }

    #[test]
    fn goodfit_searches_the_requested_bucket_then_larger_buckets() {
        crate::typed::configure(1, 0).unwrap();
        let options = AllocUtilOptions {
            sbct: 32 * 1024,
            smbcs: 64 * 1024,
            mmbcs: 64 * 1024,
            lmbcs: 64 * 1024,
            ..Default::default()
        };
        let mut allocator = AllocUtil::new(Strategy::GoodFit, options);
        let small = allocator.alloc(128).unwrap();
        let _separator = allocator.alloc(16).unwrap();
        let fitting = allocator.alloc(512).unwrap();
        let _separator = allocator.alloc(16).unwrap();
        let _guard = allocator.alloc(1024).unwrap();
        let fitting_offset = fitting.id as usize;
        allocator.free(small).unwrap();
        allocator.free(fitting).unwrap();
        similar_asserts::assert_eq!(
            allocator.choose_free(block_size(400, Strategy::GoodFit, 0).unwrap()),
            Some(fitting_offset)
        );
        allocator.validate().unwrap();
    }
    #[test]
    fn payload_bounds_and_realloc() {
        crate::typed::configure(1, 0).unwrap();
        let mut a = AllocUtil::new(Strategy::AddressOrderBestFit, AllocUtilOptions::default());
        let x = a.alloc(32).unwrap();
        a.write(x, 0, &[1, 2, 3]).unwrap();
        let y = a.realloc(x, 800).unwrap();
        let mut b = [0; 3];
        a.read(y, 0, &mut b).unwrap();
        assert_eq!(b, [1, 2, 3]);
        a.validate().unwrap();
    }
    #[test]
    fn info_reports_mbc_sbc_and_per_instance_calls() {
        crate::typed::configure(1, 0).unwrap();
        let options = AllocUtilOptions {
            sbct: 256,
            smbcs: 16 * 1024,
            mmbcs: 16 * 1024,
            lmbcs: 16 * 1024,
            ..Default::default()
        };
        let mut allocator = AllocUtil::new(Strategy::BestFit, options);
        let mbc_block = allocator.alloc(32).unwrap();
        let sbc_block = allocator.alloc(512).unwrap();
        let info = allocator.info();
        assert_eq!(info.mbcs.blocks, 1);
        assert_eq!(info.sbcs.blocks, 1);
        assert_eq!(info.mbcs.carriers, 1);
        assert_eq!(info.sbcs.carriers, 1);
        assert_eq!(info.calls.alloc_calls, 2);
        allocator.free(mbc_block).unwrap();
        allocator.free(sbc_block).unwrap();
        let info = allocator.info();
        // The main carrier survives being emptied (erl_alloc_util.c:2791).
        assert_eq!(info.mbcs.carriers, 1);
        assert_eq!(info.sbcs.carriers, 0);
        assert_eq!(info.calls.free_calls, 2);
        assert_eq!(info.mbcs.blocks_max, 1);
        assert_eq!(info.mbcs.blocks_max_ever, 1);
        assert_eq!(info.call_counts.free.count, 2);
    }

    #[test]
    fn call_counters_use_erts_giga_pairs() {
        assert_eq!(call_count(1_000_000_001), CallCount { giga: 1, count: 1 });
    }

    #[test]
    fn erl_eheap_defaults_match() {
        let d = AllocUtilOptions::default();
        assert_eq!(
            (
                d.sbct, d.asbcst, d.rsbcst, d.rsbcmt, d.rmbcmt, d.mmbcs, d.mmmbc, d.mmsbc, d.smbcs,
                d.lmbcs, d.mbcgs
            ),
            (
                524288,
                4145152,
                50,
                80,
                50,
                131072,
                usize::MAX,
                256,
                262144,
                5242880,
                10
            )
        );
        assert_eq!(
            (d.acful, d.acul, d.acnl, d.acfml, d.cpool),
            (0, 0, 0, 0, None)
        );
    }

    fn tree_writes_per_equal_size_pair(
        strategy: Strategy,
        free_blocks: usize,
        pairs: usize,
    ) -> f64 {
        let mut allocator = AllocUtil::new(
            strategy,
            AllocUtilOptions {
                sbct: 1 << 20,
                smbcs: 8 << 20,
                mmbcs: 8 << 20,
                lmbcs: 8 << 20,
                ..Default::default()
            },
        );
        let mut live = Vec::new();
        for index in 0..free_blocks * 2 {
            let size = 64 + (index % 7) * 16;
            live.push(allocator.alloc(size).unwrap());
        }
        for (index, allocation) in live.iter().enumerate() {
            if index % 2 == 1 {
                allocator.free(*allocation).unwrap();
            }
        }
        let size = 64 + 16;
        let warm = allocator.alloc(size).unwrap();
        allocator.free(warm).unwrap();
        allocator.validate().unwrap();
        let before = crate::raw::NODE_WRITES.with(|writes| writes.get());
        for _ in 0..pairs {
            let allocation = allocator.alloc(size).unwrap();
            allocator.free(allocation).unwrap();
        }
        let after = crate::raw::NODE_WRITES.with(|writes| writes.get());
        allocator.validate().unwrap();
        (after - before) as f64 / pairs as f64
    }

    fn tree_work_per_pair(strategy: Strategy, pairs: usize) -> (f64, f64, f64) {
        // One large MBC so the counts are `rbt_search`/`rbt_insert`/`rbt_delete` on the
        // free-block tree (`erl_ao_firstfit_alloc.c`), not the OS mmap layout of several
        // carriers in the address-ordered carrier tree.
        let mut allocator = AllocUtil::new(
            strategy,
            AllocUtilOptions {
                sbct: 1 << 20,
                smbcs: 8 << 20,
                mmbcs: 8 << 20,
                lmbcs: 8 << 20,
                ..Default::default()
            },
        );
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let background: Vec<Allocation> = (0..2000)
            .map(|_| allocator.alloc(16 + (next() % 20) as usize * 16).unwrap())
            .collect();
        for allocation in background.iter().step_by(2) {
            allocator.free(*allocation).unwrap();
        }
        let mut fragments = Vec::with_capacity(32);
        let counts = || {
            (
                crate::raw::NODE_READS.with(|c| c.get()),
                crate::raw::NODE_WRITES.with(|c| c.get()),
                crate::raw::NODE_CHECKS.with(|c| c.get()),
            )
        };
        let before = counts();
        for _ in 0..pairs / 26 {
            for _ in 0..26 {
                fragments.push(allocator.alloc(8 + (next() % 12) as usize * 8).unwrap());
            }
            for allocation in fragments.drain(..) {
                allocator.free(allocation).unwrap();
            }
        }
        let after = counts();
        let n = (pairs / 26 * 26) as f64;
        (
            (after.0 - before.0) as f64 / n,
            (after.1 - before.1) as f64 / n,
            (after.2 - before.2) as f64 / n,
        )
    }

    #[test]
    fn fragment_pairs_cost_bounded_node_work() {
        crate::typed::configure(1, 0).unwrap();
        let (reads, writes, checks) = tree_work_per_pair(Strategy::AoffCbf, 26 * 400);
        assert!(reads <= 36.0, "node reads per pair {reads}");
        assert!(writes <= 16.0, "node writes per pair {writes}");
        assert!(checks <= 18.0, "node address checks per pair {checks}");
    }

    #[test]
    fn equal_size_pairs_cost_constant_tree_writes() {
        crate::typed::configure(1, 0).unwrap();
        let small = tree_writes_per_equal_size_pair(Strategy::AoffCbf, 64, 1000);
        let large = tree_writes_per_equal_size_pair(Strategy::AoffCbf, 4096, 1000);
        assert!(small <= 24.0, "{small}");
        assert!(large <= small, "{small} vs {large}");
    }

    fn abandon_options() -> AllocUtilOptions {
        AllocUtilOptions {
            sbct: 1 << 20,
            mmbcs: 64 << 10,
            smbcs: 64 << 10,
            lmbcs: 64 << 10,
            mbcgs: 1,
            acul: 60,
            acful: 40,
            acnl: 1000,
            acfml: 64,
            cpool: Some('H'),
            ..AllocUtilOptions::default()
        }
    }

    /// A carrier pool for allocator instances whose auxiliary work IDs extend to `last`.
    fn pool_parts(last: usize) -> Arc<CarrierPool> {
        crate::typed::configure(last, 0).expect("start emulator allocators");
        arinsal_erts_process::ssi::init_sched_sleep_info(last, 0);
        crate::test_progress::register_current();
        CarrierPool::new()
    }

    fn pooled_instance(
        strategy: Strategy,
        options: AllocUtilOptions,
        ix: usize,
        pool: &Arc<CarrierPool>,
    ) -> AllocUtil {
        AllocUtil::new_for_instance(strategy, options, "eheap_alloc", ix, Some(Arc::clone(pool)))
    }

    /// Frees a block of the instance, in place when it is in the instance's pooled carrier, as
    /// `erts_alcu_free_thr_pref` does through `get_used_allctr`.
    fn free_own(allocator: &mut AllocUtil, allocation: Allocation) {
        let mut busy = None;
        let used = get_used_allctr_cpool(
            allocator.owner_address(),
            allocation.payload_address(),
            &mut busy,
        );
        similar_asserts::assert_eq!(used, allocator.owner_address());
        allocator.inc_free_calls();
        allocator.free_block(allocation, &mut busy).unwrap();
        allocator.clear_busy_pool_carrier(busy);
    }

    /// Hands the homecoming carriers queued for instance `ix` to it
    /// (`handle_delayed_dealloc`).
    fn take_homecomings(allocator: &mut AllocUtil) -> usize {
        let (_, tail) = crate::raw::allctr_delayed(allocator.owner_address());
        let mut head = crate::ddq::DdHead::new(tail);
        let mut taken = 0;
        for _ in 0..4 {
            head.check_incoming(tail);
            while let Some(node) = head.dequeue(tail) {
                let carrier = homecoming_carrier(node).expect("only carriers were queued");
                allocator.handle_homecoming(carrier);
                taken += 1;
            }
            crate::test_progress::advance();
        }
        taken
    }

    #[test]
    fn abandon_limits_follow_erts_rounding() {
        assert_eq!(percent_limit(1000, 60), 600);
        assert_eq!(percent_limit(1000, 1), 10);
        assert_eq!(percent_limit(150, 1), 1);
        assert_eq!(percent_limit(0, 45), 0);
    }

    #[test]
    fn abandon_decision_from_counters_matches_carrier_walk_and_frees_do_not_walk() {
        let parts = pool_parts(0);
        let mut allocator = pooled_instance(Strategy::AoffCbf, abandon_options(), 0, &parts);
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut live: Vec<Allocation> = Vec::new();
        let (mut abandoned, mut plain_frees) = (0, 0);
        for step in 0..30_000_usize {
            let grow_bias = if (step / 1500) % 2 == 0 { 75 } else { 25 };
            let roll = next() % 100;
            if live.is_empty() || roll < grow_bias {
                let size = 16 + (next() % 3000) as usize;
                live.push(allocator.alloc(size).unwrap());
            } else if roll % 9 == 0 {
                let at = (next() as usize) % live.len();
                let size = 16 + (next() % 3000) as usize;
                // A block of the pooled carrier is reallocated by the instance layer.
                if get_used_allctr(live[at].payload_address()).flags() == 0
                    && let Ok(moved) = allocator.realloc(live[at], size)
                {
                    live[at] = moved;
                }
            } else {
                let at = (next() as usize) % live.len();
                let victim = live.swap_remove(at);
                let walks = allocator.carrier_walks.get();
                let pooled = allocator.cpool_no_carriers();
                free_own(&mut allocator, victim);
                if allocator.cpool_no_carriers() == pooled {
                    similar_asserts::assert_eq!(
                        allocator.carrier_walks.get(),
                        walks,
                        "step {step}"
                    );
                    plain_frees += 1;
                } else if allocator.cpool_no_carriers() > pooled {
                    abandoned += 1;
                }
            }
            if step % 97 == 0 {
                allocator.validate().unwrap_or_else(|error| {
                    panic!("allocator invalid after step {step}: {error:?}")
                });
            }
        }
        allocator.validate().unwrap();
        assert!(abandoned >= 3, "{abandoned}");
        assert!(plain_frees >= 3000, "{plain_frees}");
        assert!(
            allocator.cpool_stat.fetch.count > 0,
            "pooled carriers are fetched back"
        );
        for allocation in live {
            free_own(&mut allocator, allocation);
        }
        similar_asserts::assert_eq!(allocator.cpool_no_carriers(), 0);
        assert!(parts.is_empty());
        allocator.validate().unwrap();
    }

    #[test]
    fn aoff_block_orders_follow_the_strategy() {
        crate::typed::configure(1, 0).unwrap();
        for (strategy, best_fit_block) in [
            (Strategy::Aoff, false),
            (Strategy::AoffCbf, true),
            (Strategy::AoffCaobf, true),
        ] {
            let mut allocator = AllocUtil::new(strategy, AllocUtilOptions::default());
            let large = allocator.alloc(200).unwrap();
            let _fence_a = allocator.alloc(32).unwrap();
            let small = allocator.alloc(100).unwrap();
            let _fence_b = allocator.alloc(32).unwrap();
            allocator.free(large).unwrap();
            allocator.free(small).unwrap();
            let picked = allocator.alloc(90).unwrap();
            let expected = if best_fit_block { small } else { large };
            assert_eq!(picked.id, expected.id, "{strategy:?}");
            allocator.validate().unwrap();
        }
    }

    #[test]
    #[ignore = "timing: cargo test --release -p arinsal_alloc abandon_check_bench -- --ignored --nocapture"]
    fn abandon_check_bench() {
        let mut allocator = AllocUtil::new_for_instance(
            Strategy::AoffCbf,
            AllocUtilOptions {
                acul: 45,
                acful: 25,
                acnl: 1000,
                acfml: 0,
                mmmbc: 0,
                ..abandon_options()
            },
            "eheap_alloc",
            0,
            Some(pool_parts(0)),
        );
        allocator.state_mut().verify_abandon_by_walk = false;
        let mut blocks = Vec::new();
        for _ in 0..2300 {
            blocks.push(allocator.alloc(100).unwrap());
        }
        for (index, allocation) in blocks.iter().enumerate() {
            let Ok((crr, _)) = allocator.live_block(allocation.id as usize) else {
                continue;
            };
            if index % 4 == 1 && crr.start() != allocator.main_carrier {
                allocator.free(*allocation).unwrap();
            }
        }
        assert_eq!(allocator.cpool_no_carriers(), 0);
        let cycles: usize = std::env::var("FRAG_CYCLES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(500_000);
        let started = std::time::Instant::now();
        for _ in 0..cycles {
            let allocation = allocator.alloc(100).unwrap();
            allocator.free(allocation).unwrap();
        }
        let nanos = started.elapsed().as_nanos() as f64;
        eprintln!(
            "abandon check: {:.1} ns per alloc+free pair, {} carriers, {} walks, {} pooled",
            nanos / cycles as f64,
            allocator.class_stats[0].carriers.current,
            allocator.carrier_walks.get(),
            allocator.cpool_no_carriers()
        );
    }

    #[test]
    #[ignore = "timing: cargo test --release -p arinsal_alloc fragment_cycle_bench -- --ignored --nocapture"]
    fn fragment_cycle_bench() {
        crate::typed::configure(1, 0).unwrap();
        for strategy in [Strategy::AoffCbf, Strategy::Aoff] {
            let mut allocator = AllocUtil::new(strategy, AllocUtilOptions::default());
            let mut state = 0x2545_f491_4f6c_dd1d_u64;
            let mut next = move || {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state
            };
            let background: Vec<Allocation> = (0..2000)
                .map(|_| allocator.alloc(16 + (next() % 20) as usize * 16).unwrap())
                .collect();
            for allocation in background.iter().step_by(2) {
                allocator.free(*allocation).unwrap();
            }
            let cycles: usize = std::env::var("FRAG_CYCLES")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(20_000);
            let mut fragments = Vec::with_capacity(32);
            let started = std::time::Instant::now();
            for _ in 0..cycles {
                for _ in 0..26 {
                    fragments.push(allocator.alloc(8 + (next() % 12) as usize * 8).unwrap());
                }
                for allocation in fragments.drain(..) {
                    allocator.free(allocation).unwrap();
                }
            }
            let nanos = started.elapsed().as_nanos() as f64;
            eprintln!(
                "{strategy:?}: {:.1} ns per alloc+free pair",
                nanos / (cycles as f64 * 26.0)
            );
        }
    }

    #[test]
    fn randomized_operations_preserve_allocator_invariants() {
        crate::typed::configure(1, 0).unwrap();
        proptest!(ProptestConfig::with_cases(96), |(ops in proptest::collection::vec((0u8..3, 1u16..2048), 1..120))| {
            for strategy in [
                Strategy::BestFit,
                Strategy::AddressOrderBestFit,
                Strategy::Aoff,
                Strategy::AoffCbf,
                Strategy::AoffCaobf,
                Strategy::GoodFit,
                Strategy::Afit,
            ] {
                let mut allocator = AllocUtil::new(
                    strategy,
                    AllocUtilOptions { sbct: 4096, smbcs: 16 * 1024, mmbcs: 16 * 1024, lmbcs: 64 * 1024, ..Default::default() },
                );
                let mut live: Vec<Option<Allocation>> = Vec::new();
                for (operation_index, (op, raw_size)) in ops.iter().enumerate() {
                    let size = usize::from(*raw_size);
                    match *op {
                        0 | 1 if live.iter().any(Option::is_none) || live.is_empty() => {
                            let allocation = allocator.alloc(size).unwrap();
                            if let Some(slot) = live.iter_mut().find(|slot| slot.is_none()) { *slot = Some(allocation); }
                            else { live.push(Some(allocation)); }
                        }
                        0 => {
                            let index = usize::from(*raw_size) % live.len();
                            if let Some(allocation) = live[index].take() { allocator.free(allocation).unwrap(); }
                        }
                        1 => {
                            let index = usize::from(*raw_size) % live.len();
                            if let Some(allocation) = live[index] {
                                let resized = allocator.realloc(allocation, size);
                                prop_assert!(
                                    resized.is_ok(),
                                    "realloc failed: strategy={strategy:?}, op_index={operation_index}, size={size}, allocation={allocation:?}, error={:?}",
                                    resized.as_ref().err(),
                                );
                                live[index] = Some(resized.unwrap());
                            }
                        }
                        _ => {
                            let allocation = allocator.alloc(size).unwrap();
                            live.push(Some(allocation));
                        }
                    }
                    prop_assert!(
                        allocator.validate().is_ok(),
                        "strategy={strategy:?}, op_index={operation_index}, op={op}, size={raw_size}, free_root={}, tree={:?}",
                        allocator.free_root.get(),
                        allocator.tree_free_blocks(),
                    );
                    prop_assert_eq!(allocator.block_count(), live.iter().filter(|a| a.is_some()).count());
                }
            }
        });
    }

    /// Deep trees: thousands of live blocks force rotations and recolors in the aoff and
    /// bestfit trees, which the short proptest sequences rarely reach.
    #[test]
    fn many_blocks_keep_tree_invariants_for_tree_strategies() {
        crate::typed::configure(1, 0).unwrap();
        for strategy in [
            Strategy::BestFit,
            Strategy::AddressOrderBestFit,
            Strategy::Aoff,
            Strategy::AoffCbf,
            Strategy::AoffCaobf,
        ] {
            let mut allocator = AllocUtil::new(
                strategy,
                AllocUtilOptions {
                    sbct: 64 * 1024,
                    smbcs: 256 * 1024,
                    mmbcs: 256 * 1024,
                    lmbcs: 1024 * 1024,
                    ..Default::default()
                },
            );
            let mut state = 0x9e37_79b9_7f4a_7c15_u64;
            let mut next = move || {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state
            };
            let mut live: Vec<Allocation> = Vec::new();
            for step in 0..3000 {
                let roll = next() % 100;
                if roll < 55 || live.is_empty() {
                    let size = 8 + (next() % 700) as usize;
                    live.push(allocator.alloc(size).unwrap());
                } else {
                    let index = (next() % live.len() as u64) as usize;
                    allocator.free(live.swap_remove(index)).unwrap();
                }
                if step % 25 == 0 {
                    assert!(
                        allocator.validate().is_ok(),
                        "{strategy:?} invalid after step {step}"
                    );
                }
            }
            for allocation in live {
                allocator.free(allocation).unwrap();
            }
            assert!(allocator.validate().is_ok(), "{strategy:?} invalid at end");
        }
    }

    #[test]
    fn otp_default_thresholds_are_read_from_erl() {
        let eval = "[{instance,0,Info}|_] = erlang:system_info({allocator,eheap_alloc}), O = proplists:get_value(options,Info), io:format(\"~p ~p ~p ~p ~p ~p ~p ~p ~p ~p ~p ~p ~p ~p ~p ~p\", [proplists:get_value(sbct,O),proplists:get_value(asbcst,O),proplists:get_value(rsbcst,O),proplists:get_value(rsbcmt,O),proplists:get_value(rmbcmt,O),proplists:get_value(mmbcs,O),proplists:get_value(mmmbc,O),proplists:get_value(mmsbc,O),proplists:get_value(smbcs,O),proplists:get_value(lmbcs,O),proplists:get_value(mbcgs,O),proplists:get_value(acful,O),proplists:get_value(acul,O),proplists:get_value(acnl,O),proplists:get_value(acfml,O),proplists:get_value(cp,O)]), halt().";
        let output = std::process::Command::new("erl")
            .args(["-noshell", "-eval", eval])
            .output();
        let Ok(output) = output else {
            eprintln!("skipping OTP allocator defaults check: erl is not installed");
            return;
        };
        assert!(
            output.status.success(),
            "erl failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            format!(
                "524288 4145152 50 80 50 131072 {} 256 262144 5242880 10 0 0 0 0 undefined",
                usize::MAX
            )
        );
    }

    #[test]
    fn ablk_to_mbc_recovers_carrier_across_multi_unit_mbc_and_sbc() {
        let opts = AllocUtilOptions {
            sbct: 256 * 1024,
            mmbcs: 128 * 1024,
            smbcs: 512 * 1024,
            lmbcs: 512 * 1024,
            acul: 60,
            acnl: 8,
            cpool: Some('J'),
            ..Default::default()
        };
        let parts = pool_parts(7);
        let mut a = pooled_instance(Strategy::AoffCbf, opts, 3, &parts);
        // Fill main MBC, then allocate across >16 superalignment units (16 KiB each) in a 512 KiB MBC.
        let mut blocks = Vec::new();
        for _ in 0..150 {
            let alloc = a.alloc(4096).unwrap();
            similar_asserts::assert_eq!(alloc.payload_address() - alloc.id() as usize, 8);
            let (inst, id, umem) = used_block_from_payload(alloc.payload_address());
            similar_asserts::assert_eq!(inst, 3);
            similar_asserts::assert_eq!(id, alloc.id());
            assert!(umem >= 4096);
            blocks.push(alloc);
        }
        // Verify blocks at multi-unit offsets (>0 superaligned units from carrier base) existed.
        assert!(
            blocks.iter().any(|b| {
                let blk = b.id() as usize;
                let bhdr = a.word_at(blk, 0).unwrap();
                ablk_to_mbc(blk, bhdr) != (blk & SACRR_UNIT_MASK)
            }),
            "expected blocks past the first 16 KiB superaligned unit of an MBC"
        );
        // SBC block recovery via BLK_TO_SBC + crr->allctr.
        let sbc = a.alloc(300 * 1024).unwrap();
        similar_asserts::assert_eq!(sbc.payload_address() - sbc.id() as usize, 8);
        let (sbc_inst, sbc_id, sbc_umem) = used_block_from_payload(sbc.payload_address());
        similar_asserts::assert_eq!((sbc_inst, sbc_id), (3, sbc.id()));
        assert!(sbc_umem >= 300 * 1024);
        a.free(sbc).unwrap();

        // Free blocks in the second MBC until it is abandoned into the pool.
        let survivor = blocks.pop().unwrap();
        while let Some(alloc) = blocks.pop() {
            a.free(alloc).unwrap();
            if a.cpool_no_carriers() != 0 {
                break;
            }
        }
        similar_asserts::assert_eq!(a.cpool_no_carriers(), 1, "expected abandoned carrier");
        // Once pooled, crr->allctr names origin instance 3 with IN_POOL set, and the carrier is
        // in the origin's pooled_tree.
        let used = get_used_allctr(survivor.payload_address());
        similar_asserts::assert_eq!(
            (used.owner(), used.flags(), used.blk),
            (a.owner_address(), CRR_ALCTR_FLG_IN_POOL, survivor.id())
        );
        similar_asserts::assert_eq!(a.pooled_tree.get() != 0, true);
        similar_asserts::assert_eq!(parts.len(), 1);

        // Instance 7 has no room for a large block and fetches the carrier from the shared pool.
        let mut b = pooled_instance(Strategy::AoffCbf, opts, 7, &parts);
        let big = b.alloc(100 * 1024).unwrap();
        similar_asserts::assert_eq!(b.cpool_stat.fetch.count, 1);
        assert!(parts.is_empty());
        let fillers: Vec<_> = (0..100).map(|_| b.alloc(1024).unwrap()).collect();
        similar_asserts::assert_eq!(b.disable_abandon, CPOOL_MAX_DISABLE_ABANDON);
        let (moved_inst, moved_id, _) = used_block_from_payload(survivor.payload_address());
        similar_asserts::assert_eq!((moved_inst, moved_id), (7, survivor.id()));
        b.validate().unwrap();

        // Instance 7 frees until it abandons the carrier: it goes into the pool again and is
        // sent home, so crr->allctr names origin 3 with IN_POOL and HOMECOMING.
        crate::test_progress::advance();
        b.free(big).unwrap();
        for allocation in fillers.iter().take(99) {
            b.free(*allocation).unwrap();
        }
        similar_asserts::assert_eq!(b.disable_abandon, 0);
        let used = get_used_allctr(survivor.payload_address());
        similar_asserts::assert_eq!(
            (used.owner(), used.flags()),
            (
                a.owner_address(),
                CRR_ALCTR_FLG_IN_POOL | CRR_ALCTR_FLG_HOMECOMING
            )
        );
        similar_asserts::assert_eq!(a.cpool_no_carriers(), 1);
        similar_asserts::assert_eq!(parts.len(), 1);

        // The origin takes the homecoming message and pools the carrier in its pooled_tree.
        similar_asserts::assert_eq!(take_homecomings(&mut a), 1);
        let used = get_used_allctr(survivor.payload_address());
        similar_asserts::assert_eq!(
            (used.owner(), used.flags()),
            (a.owner_address(), CRR_ALCTR_FLG_IN_POOL)
        );
        similar_asserts::assert_eq!(a.pooled_tree.get() != 0, true);

        // The origin frees its blocks in place (BUSY): the emptied carrier leaves the pool and
        // is released.
        free_own(&mut a, survivor);
        for allocation in fillers.iter().skip(99) {
            free_own(&mut a, *allocation);
        }
        while let Some(al) = blocks.pop() {
            free_own(&mut a, al);
        }
        similar_asserts::assert_eq!(a.cpool_no_carriers(), 0);
        assert!(parts.is_empty());
        a.validate().unwrap();
        b.validate().unwrap();
    }

    #[test]
    fn emptied_pooled_carrier_waits_on_dc_list_for_thread_progress() {
        let opts = AllocUtilOptions {
            sbct: 256 * 1024,
            mmbcs: 128 * 1024,
            smbcs: 512 * 1024,
            lmbcs: 512 * 1024,
            acul: 60,
            acnl: 8,
            cpool: Some('J'),
            ..Default::default()
        };
        let parts = pool_parts(1);
        arinsal_thr_progress::erts_thr_progress_update();
        let mut a = pooled_instance(Strategy::AoffCbf, opts, 1, &parts);
        // Keep more than 100 allocated blocks in the non-main carrier: alloc_block resets the
        // counter to 1000, then each MBC free subtracts 10 before abandonment is checked.
        let mut blocks: Vec<Allocation> = (0..150).map(|_| a.alloc(4096).unwrap()).collect();
        similar_asserts::assert_eq!(a.disable_abandon, CPOOL_MAX_DISABLE_ABANDON);
        while a.cpool_no_carriers() == 0 {
            a.free(blocks.pop().unwrap()).unwrap();
        }
        similar_asserts::assert_eq!(a.disable_abandon, 0);
        let (pooled, home): (Vec<_>, Vec<_>) = blocks
            .into_iter()
            .partition(|al| get_used_allctr(al.payload_address()).flags() != 0);
        let carrier = get_used_allctr(pooled[0].payload_address()).carrier;
        // The origin empties its pooled carrier in place: cpool_delete stamps it with a later
        // thread progress value, so it waits on dc_list instead of being released.
        let calls = a.stats.sys_free_calls + a.stats.mseg_dealloc_calls;
        for al in pooled {
            free_own(&mut a, al);
        }
        assert!(parts.is_empty());
        similar_asserts::assert_eq!(a.dc_list.first, carrier);
        similar_asserts::assert_eq!(a.stats.sys_free_calls + a.stats.mseg_dealloc_calls, calls);
        // A miss in the free blocks takes it back from dc_list (the last place cpool_fetch
        // looks).
        let big = a.alloc(200 * 1024).unwrap();
        similar_asserts::assert_eq!(get_used_allctr(big.payload_address()).carrier, carrier);
        similar_asserts::assert_eq!(a.dc_list.first, 0);
        a.validate().unwrap();
        a.free(big).unwrap();
        similar_asserts::assert_eq!(a.dc_list.first, carrier);
        // Once thread progress passes the stamp, the pending carrier is released.
        let mut status = DdStatus::default();
        a.check_pending_dealloc_carrier(Some(&mut status));
        similar_asserts::assert_eq!(a.dc_list.first, carrier);
        assert!(status.need_thr_progress);
        let target = AllctrState::crr_unlinked(carrier).thr_prgr() as u64;
        similar_asserts::assert_eq!(status.earliest_thr_progress, Some(target));
        crate::test_progress::advance_to(target - 1);
        a.check_pending_dealloc_carrier(Some(&mut status));
        similar_asserts::assert_eq!(a.dc_list.first, carrier);
        assert!(status.need_thr_progress);
        crate::test_progress::advance_to(target);
        a.check_pending_dealloc_carrier(None);
        similar_asserts::assert_eq!(a.dc_list.first, 0);
        similar_asserts::assert_eq!(
            a.stats.sys_free_calls + a.stats.mseg_dealloc_calls,
            calls + 1
        );
        for al in home {
            free_own(&mut a, al);
        }
        a.validate().unwrap();
    }

    #[test]
    fn carrier_emptied_by_another_instance_is_sent_home_and_released() {
        let opts = AllocUtilOptions {
            sbct: 256 * 1024,
            mmbcs: 128 * 1024,
            smbcs: 512 * 1024,
            lmbcs: 512 * 1024,
            acul: 60,
            acnl: 8,
            cpool: Some('J'),
            ..Default::default()
        };
        let parts = pool_parts(7);
        let mut a = pooled_instance(Strategy::AoffCbf, opts, 3, &parts);
        let mut blocks: Vec<Allocation> = (0..150).map(|_| a.alloc(4096).unwrap()).collect();
        similar_asserts::assert_eq!(a.disable_abandon, CPOOL_MAX_DISABLE_ABANDON);
        while a.cpool_no_carriers() == 0 {
            a.free(blocks.pop().unwrap()).unwrap();
        }
        similar_asserts::assert_eq!(a.disable_abandon, 0);
        // The pooled carrier's blocks: the ones its header names as IN_POOL.
        let (pooled, home): (Vec<_>, Vec<_>) = blocks
            .into_iter()
            .partition(|al| get_used_allctr(al.payload_address()).flags() != 0);
        assert!(!pooled.is_empty());
        // Instance 7 never abandons (`acfml` above any block), fetches the carrier and frees
        // every block in it: the empty carrier goes home with HOMECOMING and no IN_POOL.
        let mut b = pooled_instance(
            Strategy::AoffCbf,
            AllocUtilOptions {
                acfml: usize::MAX,
                ..opts
            },
            7,
            &parts,
        );
        let big = b.alloc(100 * 1024).unwrap();
        similar_asserts::assert_eq!(b.cpool_stat.fetch.count, 1);
        let carrier = get_used_allctr(pooled[0].payload_address()).carrier;
        similar_asserts::assert_eq!(get_used_allctr(big.payload_address()).carrier, carrier);
        b.free(big).unwrap();
        for al in pooled {
            b.free(al).unwrap();
        }
        let owner = AllctrState::crr_unlinked(carrier)
            .allctr()
            .load(Ordering::Relaxed);
        similar_asserts::assert_eq!(
            owner,
            crr_allctr_word(a.owner_address(), CRR_ALCTR_FLG_HOMECOMING) as usize
        );
        assert!(parts.is_empty());
        // The origin takes it home and releases it.
        let calls = a.stats.sys_free_calls + a.stats.mseg_dealloc_calls;
        similar_asserts::assert_eq!(take_homecomings(&mut a), 1);
        similar_asserts::assert_eq!(
            a.stats.sys_free_calls + a.stats.mseg_dealloc_calls,
            calls + 1
        );
        for al in home {
            free_own(&mut a, al);
        }
        a.validate().unwrap();
        b.validate().unwrap();
    }

    #[test]
    fn ets_alloc_block_sizes_match_erl_differential() {
        crate::typed::configure(1, 0).unwrap();
        let eval = "\
RowBytes = fun(TupleFn) -> \
    T = ets:new(t, [ordered_set]), \
    [ets:insert(T, TupleFn(K)) || K <- lists:seq(1, 1000)], \
    B1 = erlang:memory(ets), \
    [ets:insert(T, TupleFn(K)) || K <- lists:seq(1001, 2000)], \
    B2 = erlang:memory(ets), \
    ets:delete(T), \
    (B2 - B1) div 1000 \
end, \
io:format(\"~p ~p ~p ~p\", [ \
    RowBytes(fun(K) -> {K} end), \
    RowBytes(fun(K) -> {K, a} end), \
    RowBytes(fun(K) -> {K, a, b} end), \
    RowBytes(fun(K) -> {K, a, b, c} end) \
]), \
erlang:halt(0).";
        let output = std::process::Command::new("erl")
            .args(["-noshell", "-eval", eval])
            .output();
        let Ok(output) = output else {
            eprintln!("skipping differential block-size check: erl is not installed");
            return;
        };
        assert!(
            output.status.success(),
            "erl failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let erl_sizes: Vec<usize> = String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .map(|tok| tok.parse::<usize>().expect("integer bytes/row"))
            .collect();
        // DbTreeTerm payload before ABLK_HDR_SZ: 5 header words + (arity + 1) tuple words.
        let arinsal_sizes: Vec<usize> = [7 * WORD, 8 * WORD, 9 * WORD, 10 * WORD]
            .into_iter()
            .map(|payload_bytes| {
                let mut alloc = AllocUtil::new(Strategy::AoffCbf, AllocUtilOptions::default());
                let before = alloc.blocks_size();
                let handle = alloc.alloc(payload_bytes).unwrap();
                let delta = alloc.blocks_size() - before;
                alloc.free(handle).unwrap();
                delta
            })
            .collect();
        similar_asserts::assert_eq!(arinsal_sizes, erl_sizes);
        similar_asserts::assert_eq!(arinsal_sizes, vec![64, 72, 80, 88]);
    }

    #[test]
    fn set_alloc_tag_priority_and_scan_match_erts() {
        use arinsal_erts_process::{
            ERTS_NIF_MOD_UNLOADED, ERTS_PROCESS_I_OFFSET, ErtsAuxWorkData, ErtsDriverHead,
            ErtsNifEnvHead, ErtsNifModHead, ErtsPortHead, ErtsProcessHead, ErtsSchedulerData,
            SchedulerType, ssi, unique,
        };
        use std::sync::atomic::{AtomicU32, AtomicU64};

        crate::typed::configure(1, 0).unwrap();

        // Construct a synthetic Process buffer whose `self_pid` (offset 0) and `i` (offset 248)
        // match `ErtsProcessHead`.
        #[repr(C, align(8))]
        struct FakeProc([u8; ERTS_PROCESS_I_OFFSET + 8]);
        let fake_pid: u64 = (1u64 << 4) | 3; // internal pid tag = 3
        let fake_cp: u64 = 0x1000_0000; // aligned CP tag = 0b00
        let mut fake_proc = FakeProc([0u8; ERTS_PROCESS_I_OFFSET + 8]);
        fake_proc.0[0..8].copy_from_slice(&fake_pid.to_ne_bytes());
        fake_proc.0[ERTS_PROCESS_I_OFFSET..ERTS_PROCESS_I_OFFSET + 8]
            .copy_from_slice(&(fake_cp as usize).to_ne_bytes());
        let proc_head = (&raw const fake_proc).cast::<ErtsProcessHead>();

        let fake_port_id: u64 = (2u64 << 4) | 7; // internal port tag = 7
        let fake_drv = ErtsDriverHead { name_atom: 42 };
        let fake_port = ErtsPortHead {
            id: AtomicU64::new(fake_port_id),
            drv_ptr: &raw const fake_drv,
        };

        let fake_nif_mod = ErtsNifModHead {
            module_atom: AtomicU32::new(99),
        };
        let fake_nif_env = ErtsNifEnvHead {
            mod_nif: &raw const fake_nif_mod,
        };

        let ssi_entry = Box::leak(Box::new(ssi::ErtsSchedulerSleepInfo::new(0)));
        let esdp = ErtsSchedulerData {
            worker: Some(0),
            sched_type: SchedulerType::Normal,
            flxctr_slot_no: Cell::new(0),
            current_process: Cell::new(std::ptr::null()),
            current_nif: Cell::new(std::ptr::null()),
            current_port: Cell::new(std::ptr::null()),
            ref_unique: unique::SchedRefUnique::new_normal(1),
            worker_count: 1,
            virtual_reds: Cell::new(0),
            rand_state: Cell::new(0),
            nif_select_fds: [const { Cell::new(-1) }; 5],
            reductions: AtomicU64::new(0),
            last_monotonic_time: Cell::new(0),
            last_os_monotonic_time: Cell::new(0),
            check_time_reds: Cell::new(0),
            ssi: ssi_entry,
            aux_work_data: ErtsAuxWorkData::new(1, ssi_entry, 2),
            timer_wheel: Cell::new(None),
            next_tmo_ref: Cell::new(None),
        };

        let opts = AllocUtilOptions {
            atags: 1,
            sbct: 4096,
            ..AllocUtilOptions::default()
        };
        let mut alloc = AllocUtil::new(Strategy::AoffCbf, opts);

        // 1. Off-scheduler -> id = system, term = THE_NON_VALUE (0).
        let h_sys = alloc.alloc(128).unwrap();
        let p_sys = alloc.allocation_ptr(h_sys).unwrap();
        set_alloc_tag(1, p_sys, crate::typed::ErtsAlcType::BINARY);

        let (h_proc, h_nif, h_unloaded, h_port, h_code) =
            crate::raw::with_test_scheduler_data(&esdp, || {
                // 2. Process only -> id = system, term = pid.
                esdp.current_process.set(proc_head);
                let h_proc = alloc.alloc(128).unwrap();
                let p_proc = alloc.allocation_ptr(h_proc).unwrap();
                set_alloc_tag(1, p_proc, crate::typed::ErtsAlcType::BINARY);

                // 3. Process + NIF -> id = nif module atom (99), term = pid.
                esdp.current_nif.set(&raw const fake_nif_env);
                let h_nif = alloc.alloc(128).unwrap();
                let p_nif = alloc.allocation_ptr(h_nif).unwrap();
                set_alloc_tag(1, p_nif, crate::typed::ErtsAlcType::NIF);

                // 4. Unloaded NIF module -> id falls back to system, term = pid.
                fake_nif_mod
                    .module_atom
                    .store(ERTS_NIF_MOD_UNLOADED, Ordering::Relaxed);
                let h_unloaded = alloc.alloc(128).unwrap();
                let p_unloaded = alloc.allocation_ptr(h_unloaded).unwrap();
                set_alloc_tag(1, p_unloaded, crate::typed::ErtsAlcType::NIF);
                fake_nif_mod.module_atom.store(99, Ordering::Relaxed);

                // 5. Port takes precedence over both process and NIF (immediate driver call).
                // Also test SBC (>= sbct) tagging + scanning.
                esdp.current_port.set(&raw const fake_port);
                let h_port = alloc.alloc(8192).unwrap();
                let p_port = alloc.allocation_ptr(h_port).unwrap();
                set_alloc_tag(1, p_port, crate::typed::ErtsAlcType::DRV);
                esdp.current_port.set(std::ptr::null());
                esdp.current_nif.set(std::ptr::null());

                // 6. Code tags (`atags == 2`) -> term = make_cp(p->i).
                set_code_atags_enabled();
                let h_code = alloc.alloc(128).unwrap();
                let p_code = alloc.allocation_ptr(h_code).unwrap();
                set_alloc_tag(2, p_code, crate::typed::ErtsAlcType::BINARY);

                (h_proc, h_nif, h_unloaded, h_port, h_code)
            });

        let mut scanned = Vec::new();
        let mut unscanned = 0usize;
        let mut cursor = BlockscanCursor::new(alloc.owner_address(), alloc.cpool_enabled());
        let mut ticks = 0usize;
        while alloc.blockscan_step_sweep(
            &mut cursor,
            false,
            false,
            &mut |tag, sz| {
                scanned.push((tag.id_atom_index(), tag.type_number(), tag.term, sz));
            },
            &mut unscanned,
        ) {
            ticks += 1;
            alloc.validate().unwrap();
        }
        assert!(
            ticks >= 2,
            "must yield between mbc_list and sbc_list sweeps"
        );
        assert_eq!(cursor.next_op, Some(BlockscanOp::Finish));
        assert_eq!(unscanned, 0);
        assert_eq!(scanned.len(), 6);
        assert!(scanned.iter().any(|&(id, ty, term, _)| {
            id == AM_SYSTEM_ATOM_INDEX
                && ty == crate::typed::ErtsAlcType::BINARY.type_index()
                && term == 0
        }));
        assert!(scanned.iter().any(|&(id, ty, term, _)| {
            id == AM_SYSTEM_ATOM_INDEX
                && ty == crate::typed::ErtsAlcType::BINARY.type_index()
                && term == fake_pid
        }));
        assert!(scanned.iter().any(|&(id, ty, term, _)| {
            id == 99 && ty == crate::typed::ErtsAlcType::NIF.type_index() && term == fake_pid
        }));
        assert!(scanned.iter().any(|&(id, ty, term, _)| {
            id == AM_SYSTEM_ATOM_INDEX
                && ty == crate::typed::ErtsAlcType::NIF.type_index()
                && term == fake_pid
        }));
        assert!(scanned.iter().any(|&(id, ty, term, sz)| {
            id == 42
                && ty == crate::typed::ErtsAlcType::DRV.type_index()
                && term == fake_port_id
                && sz >= 8192
        }));
        assert!(scanned.iter().any(|&(id, ty, term, _)| {
            id == AM_SYSTEM_ATOM_INDEX
                && ty == crate::typed::ErtsAlcType::BINARY.type_index()
                && term == fake_cp
        }));

        for h in [h_sys, h_proc, h_nif, h_unloaded, h_port, h_code] {
            alloc.free(h).unwrap();
        }
        let mut after_free = 0usize;
        let mut unscanned_after = 0usize;
        let mut cursor = BlockscanCursor::new(alloc.owner_address(), alloc.cpool_enabled());
        while alloc.blockscan_step_sweep(
            &mut cursor,
            false,
            false,
            &mut |_, _| after_free += 1,
            &mut unscanned_after,
        ) {}
        assert_eq!(after_free, 0);
    }

    #[test]
    fn blockscan_yielding_cursor_survives_interleaved_alloc_free_and_abort() {
        crate::typed::configure(1, 0).unwrap();
        let opts = AllocUtilOptions {
            atags: 1,
            sbct: 4096,
            lmbcs: 64 * 1024,
            smbcs: 64 * 1024,
            ..AllocUtilOptions::default()
        };
        let mut alloc = AllocUtil::new(Strategy::AoffCbf, opts);

        // Allocate enough tagged blocks across multiple MBCs (> BLOCKSCAN_REDUCTIONS) plus 3 SBCs.
        let mut mbc_handles = Vec::new();
        for _ in 0..600 {
            let h = alloc.alloc(512).unwrap();
            let p = alloc.allocation_ptr(h).unwrap();
            set_alloc_tag(1, p, crate::typed::ErtsAlcType::BINARY);
            mbc_handles.push(h);
        }
        let mut sbc_handles = Vec::new();
        for _ in 0..3 {
            let h = alloc.alloc(8192).unwrap();
            let p = alloc.allocation_ptr(h).unwrap();
            set_alloc_tag(1, p, crate::typed::ErtsAlcType::DRV);
            sbc_handles.push(h);
        }

        // 1. Thread-safe yielding (`reductions = 1` per tick): yields after every single carrier
        // in both mbc_list and sbc_list, with interleaved alloc/free while dummy carrier is linked.
        let mut cursor = BlockscanCursor::new(alloc.owner_address(), alloc.cpool_enabled());
        let mut mbc_ticks = 0usize;
        let mut sbc_ticks = 0usize;
        let mut seen_bin = 0usize;
        let mut seen_drv = 0usize;
        let mut unscanned = 0usize;
        let mut extra_sbc = None;
        while cursor.next_op != Some(BlockscanOp::Finish) {
            let op_before = cursor.next_op;
            assert!(alloc.blockscan_step_sweep(
                &mut cursor,
                true,
                false,
                &mut |tag, _| {
                    if tag.type_number() == crate::typed::ErtsAlcType::BINARY.type_index() {
                        seen_bin += 1;
                    } else if tag.type_number() == crate::typed::ErtsAlcType::DRV.type_index() {
                        seen_drv += 1;
                    }
                },
                &mut unscanned,
            ));
            alloc.validate().unwrap();
            match op_before {
                Some(BlockscanOp::SweepMbcs) => mbc_ticks += 1,
                Some(BlockscanOp::SweepSbcs) => {
                    sbc_ticks += 1;
                    // While yielded mid-sbc_list, free the first SBC and allocate a new SBC.
                    if sbc_ticks == 1 {
                        let freed = sbc_handles.remove(0);
                        alloc.free(freed).unwrap();
                        let h = alloc.alloc(8192).unwrap();
                        let p = alloc.allocation_ptr(h).unwrap();
                        set_alloc_tag(1, p, crate::typed::ErtsAlcType::DRV);
                        extra_sbc = Some(h);
                        alloc.validate().unwrap();
                    }
                }
                _ => {}
            }
        }
        assert!(
            mbc_ticks >= 3,
            "expected multi-tick MBC scan, got {mbc_ticks}"
        );
        assert!(
            sbc_ticks >= 4,
            "expected multi-tick SBC scan, got {sbc_ticks}"
        );
        assert_eq!(seen_bin, 600);
        assert_eq!(seen_drv, 4);
        assert_eq!(unscanned, 0);

        // 2. Abort mid-scan (`exiting = true`): unlinks dummy carrier cleanly and reaches Finish.
        let mut abort_cursor = BlockscanCursor::new(alloc.owner_address(), alloc.cpool_enabled());
        assert!(alloc.blockscan_step_sweep(
            &mut abort_cursor,
            true,
            false,
            &mut |_, _| {},
            &mut unscanned,
        ));
        assert_eq!(abort_cursor.next_op, Some(BlockscanOp::SweepMbcs));
        while abort_cursor.next_op != Some(BlockscanOp::Finish) {
            assert!(alloc.blockscan_step_sweep(
                &mut abort_cursor,
                true,
                true,
                &mut |_, _| {},
                &mut unscanned,
            ));
        }
        alloc.validate().unwrap();

        if let Some(h) = extra_sbc {
            alloc.free(h).unwrap();
        }
        for h in sbc_handles {
            alloc.free(h).unwrap();
        }
        for h in mbc_handles {
            alloc.free(h).unwrap();
        }
    }

    #[test]
    fn blockscan_carrier_info_reports_mbc_sbc_free_hist_and_yielding_abort() {
        crate::typed::configure(1, 0).unwrap();
        let opts = AllocUtilOptions {
            sbct: 4096,
            mmbcs: 64 * 1024,
            lmbcs: 64 * 1024,
            smbcs: 64 * 1024,
            ..AllocUtilOptions::default()
        };
        let mut alloc = AllocUtil::new_for_type(Strategy::AoffCbf, opts, "binary_alloc");
        let bin_ix = crate::typed::ALLOCATOR_NAMES
            .iter()
            .position(|&name| name == "binary_alloc")
            .unwrap();

        // Allocate alternating blocks and free every other one to create free blocks of known size.
        let mut mbc_handles = Vec::new();
        for _ in 0..300 {
            mbc_handles.push(alloc.alloc(512).unwrap());
        }
        let mut kept = Vec::new();
        for (i, h) in mbc_handles.into_iter().enumerate() {
            if i % 2 == 0 {
                alloc.free(h).unwrap();
            } else {
                kept.push(h);
            }
        }
        let mut sbc_handles = Vec::new();
        for _ in 0..3 {
            sbc_handles.push(alloc.alloc(8192).unwrap());
        }

        // hist_start = 512 -> hist_slot_start = 1024 (erl_alloc_util.c:8321), width = 14.
        let mut cursor = BlockscanCursor::new(alloc.owner_address(), alloc.cpool_enabled());
        let mut nodes = Vec::new();
        let mut ticks = 0usize;
        while cursor.next_op != Some(BlockscanOp::Finish) {
            assert!(alloc.blockscan_step_sweep_carriers(
                &mut cursor,
                true,
                false,
                512 * 2,
                14,
                &mut |node| nodes.push(node),
            ));
            ticks += 1;
            alloc.validate().unwrap();
        }
        assert!(ticks >= 5, "expected yielding across carriers, got {ticks}");
        assert!(
            nodes.len() >= 5,
            "expected >= 2 MBC + 3 SBC carriers, got {}",
            nodes.len()
        );

        let mut total_mbc_blocks = 0usize;
        let mut sbc_count = 0usize;
        let mut total_free_blocks = 0usize;
        for node in &nodes {
            assert!(!node.in_pool);
            assert!(node.carrier_size >= 8192);
            assert_eq!(node.unscanned_size, 0);
            assert_eq!(node.free_histogram.len(), 14);
            // erl_alloc_util.c:8087: slot = min(get_hist_slot(sz / (2*start)) + 1, width - 1) >= 1
            assert_eq!(node.free_histogram[0], 0);
            // Every allocator slot other than binary_alloc must be zero.
            for ix in 0..ALLOCATOR_COUNT {
                if ix != bin_ix {
                    assert_eq!(node.alloc_count[ix], 0);
                    assert_eq!(node.alloc_size[ix], 0);
                }
            }
            let free_sum: usize = node.free_histogram.iter().sum();
            let alloc_cnt = node.alloc_count[bin_ix];
            let alloc_sz = node.alloc_size[bin_ix];
            assert!(alloc_cnt + free_sum >= 1);
            assert!(free_sum <= alloc_cnt + 1);
            if free_sum == 0 && alloc_cnt == 1 && alloc_sz == node.carrier_size {
                sbc_count += 1;
            } else {
                total_mbc_blocks += alloc_cnt;
                total_free_blocks += free_sum;
            }
        }
        assert_eq!(sbc_count, 3);
        assert_eq!(total_mbc_blocks, kept.len());
        assert!(
            total_free_blocks >= 100,
            "expected freed holes in MBC free histograms, got {total_free_blocks}"
        );

        // Abort mid-scan (`exiting = true`) unlinks dummy carrier cleanly.
        let mut abort_cursor = BlockscanCursor::new(alloc.owner_address(), alloc.cpool_enabled());
        assert!(alloc.blockscan_step_sweep_carriers(
            &mut abort_cursor,
            true,
            false,
            1024,
            14,
            &mut |_| {},
        ));
        while abort_cursor.next_op != Some(BlockscanOp::Finish) {
            assert!(alloc.blockscan_step_sweep_carriers(
                &mut abort_cursor,
                true,
                true,
                1024,
                14,
                &mut |_| {},
            ));
        }
        alloc.validate().unwrap();

        for h in sbc_handles {
            alloc.free(h).unwrap();
        }
        for h in kept {
            alloc.free(h).unwrap();
        }
    }
}
