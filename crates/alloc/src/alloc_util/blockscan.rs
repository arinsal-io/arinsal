//! The yielding carrier and block scan.
//! Port of erts/emulator/beam/erl_alloc_util.c (blockscan_t, alcu_blockscan), OTP-29.1.1.

use super::atag::AlcuAtag;
use super::layout::{
    CPOOL_BLOCKS_BYTE, CPOOL_BLOCKS_SIZE_BYTE, CRR_ALCTR_FLG_IN_POOL, CRR_ALCTR_FLG_MASK, FREE,
    HIGH_BIT, LAST, MBC_ABLK_SZ_MASK, MBC_FBLK_SZ_MASK, SBC, SBC_BLK_SZ_MASK, crr_allctr_word,
};
use super::{
    ALLOCATOR_COUNT, ATAG_SIZE, AllctrState, AllocUtil, BLOCK_HEADER, CarrierList, WORD, cpool,
    stat_ix,
};
use crate::raw::CarrierRef;
use cpool::{carrier_list_relink, carrier_list_unlink};
use std::sync::atomic::Ordering;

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

impl AllocUtil {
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
}

impl AllctrState {
    /// The carriers of `list` in list order, for the cold paths that walk every carrier (info,
    /// the validator, teardown), as erts walks `mbc_list` / `sbc_list`.
    pub(super) fn carriers_of(&self, list: CarrierList) -> Vec<CarrierRef> {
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
            &mut |_alloc_no, mbc_header_size, crr| {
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
            &mut |alloc_no, mbc_header_size, crr| {
                Self::scan_carrier_info(
                    alloc_no,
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
        // A scan sees cached blocks as what they are: free.
        self.flush_block_cache();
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
        // Only a cursor of an instance with the pool enabled starts with this op.
        let pool = self.pool();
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

        let alloc_ix = self.alloc_no();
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
        let alloc_ix = self.alloc_no();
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
        alloc_no: usize,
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
            alloc_count[stat_ix(alloc_no)] = 1;
            alloc_size[stat_ix(alloc_no)] = carrier_size;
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
}
