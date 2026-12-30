//! The carrier pool of the thread specific aoff instances: abandoned multiblock carriers in a
//! lock-free list through their `crr->cpool.next/prev` words, the origin's `pooled_tree`, the
//! homecoming of carriers through the origin's delayed-dealloc queue, and the delayed release of
//! empty carriers after thread progress.
//!
//! Port of erts/emulator/beam/erl_alloc_util.c (`cpool_*`, `abandon_carrier`,
//! `poolify_my_carrier`, `enqueue_homecoming`, `clear_busy_pool_carrier`, `update_pooled_tree`,
//! `schedule_dealloc_carrier`, `dealloc_my_carrier`, `check_pending_dealloc_carrier` and the
//! `HOMECOMING_MBC_BLK_HDR` branch of `handle_delayed_dealloc`) and
//! erts/emulator/beam/erl_ao_firstfit_alloc.c (`aoff_add_pooled_mbc`, `aoff_remove_pooled_mbc`,
//! `aoff_lookup_pooled_mbc`), OTP-29.1.1.

use super::blockscan::BlockscanCursor;
use super::layout::{
    CARRIER_ALLCTR_WORD, CRR_ALCTR_FLG_HOMECOMING, CRR_ALCTR_FLG_IN_POOL, CRR_ALCTR_FLG_MASK,
    CarrierLayout, CarrierPoolLayout, FREE, LAST, MBC_FBLK_SZ_MASK, SACRR_UNIT_SZ, crr_allctr_word,
    get_used_allctr, is_sbc_blk_hdr,
};
use super::stats::inc_cc;
use super::strategy::aoff_crr_order;
use super::{
    ALLOCATOR_COUNT, AllctrState, Allocation, BLOCK_HEADER, CarrierList, WORD, percent_limit,
};
use crate::ddq::{DdStatus, set_node_info};
use crate::raw::{CarrierRef, CpoolRef, WordView};
use arinsal_thr_progress::erts_cache_aligned;
use std::sync::atomic::{AtomicUsize, Ordering};

/// `offsetof(Carrier_t, cpool)`: a pool node is the `cpool` field of its carrier.
pub(super) const CPOOL_BYTE: usize = std::mem::offset_of!(CarrierLayout, cpool);
const CPD_NEXT: usize = std::mem::offset_of!(CarrierPoolLayout, next);
const CPD_PREV: usize = std::mem::offset_of!(CarrierPoolLayout, prev);
const CPD_THR_PRGR: usize = std::mem::offset_of!(CarrierPoolLayout, thread_progress);
const CPD_MAX_SIZE: usize = std::mem::offset_of!(CarrierPoolLayout, max_size);
const CPD_STATE: usize = std::mem::offset_of!(CarrierPoolLayout, state);
const CPD_POOLED: usize = std::mem::offset_of!(CarrierPoolLayout, pooled_tree_node);
const CPD_HOMECOMING: usize = std::mem::offset_of!(CarrierPoolLayout, homecoming);
const CPD_ORIG_ALLCTR: usize = std::mem::offset_of!(CarrierPoolLayout, original_allocator);
const CPD_ABANDON_LIMIT: usize = std::mem::offset_of!(CarrierPoolLayout, abandon_limit);
const CPD_DISCARD_LIMIT: usize = std::mem::offset_of!(CarrierPoolLayout, discard_limit);
const CPD_BLOCKS: usize = std::mem::offset_of!(CarrierPoolLayout, blocks);
const CPD_BLOCKS_SIZE: usize = std::mem::offset_of!(CarrierPoolLayout, blocks_size);
const CPD_TOTAL_BLOCKS_SIZE: usize = std::mem::offset_of!(CarrierPoolLayout, total_blocks_size);

/// `HOMECOMING_MBC_BLK_HDR` (erl_alloc_util.h): the header of `crr->cpool.homecoming_dd.blk`,
/// a combination no queued block has, so the origin tells a homecoming carrier from a block.
pub(crate) const HOMECOMING_MBC_BLK_HDR: usize = FREE | LAST;

/// `ERTS_CRR_ALCTR_FLG_BUSY`: the origin frees into its pooled carrier in place.
pub(crate) const CRR_ALCTR_FLG_BUSY: usize = 1 << 1;

const PTR_MOD_MRK: usize = 1 << 0;
const PTR_DEL_MRK: usize = 1 << 1;
const PTR_MRKS: usize = PTR_MOD_MRK | PTR_DEL_MRK;

const MAX_DEALLOC_CARRIER: usize = 10;
const MAX_FETCH_INSPECT: isize = 100;
const MAX_BACKOFF: u32 = 1 << 8;

/// `ERTS_THR_PRGR_INVALID`.
pub(super) const THR_PRGR_INVALID: usize = usize::MAX;

/// `crr->cpool.state`.
const MBC_IS_HOME: usize = 0;
const MBC_WAS_POOLED: usize = 1;
const MBC_WAS_TRAITOR: usize = 2;

/// The `ErtsAlcCPoolData_t` sentinel of a pool: only its `next` / `prev` words are used, at the
/// offsets they have in a carrier's `cpool` field; the rest pads it to a whole
/// `ErtsAlcCPoolData_t`, as the C union holds one.
#[repr(C)]
struct Sentinel {
    homecoming: [usize; 2],
    next: AtomicUsize,
    prev: AtomicUsize,
    rest: [u8; SENTINEL_REST],
}

/// Bytes of `ErtsAlcCPoolData_t` after `prev`.
const SENTINEL_REST: usize = std::mem::size_of::<CarrierPoolLayout>() - CPD_PREV - WORD;

const _: () = {
    assert!(std::mem::offset_of!(Sentinel, next) == CPD_NEXT);
    assert!(std::mem::offset_of!(Sentinel, prev) == CPD_PREV);
    assert!(CPD_HOMECOMING == 0);
};

/// `allctr->cpool.stat` (the atomics): what the pool holds of the carriers an instance created.
/// Any thread that inserts or deletes such a carrier updates them, as erts updates
/// `orig_allctr->cpool.stat`.
#[derive(Default)]
pub(crate) struct CpoolStat {
    blocks_size: [AtomicUsize; ALLOCATOR_COUNT],
    no_blocks: [AtomicUsize; ALLOCATOR_COUNT],
    carriers_size: AtomicUsize,
    no_carriers: AtomicUsize,
}

/// `ERTS_ALC_CPOOL_MAX_FAILED_STAT_READS` (erl_alloc_util.c).
const ERTS_ALC_CPOOL_MAX_FAILED_STAT_READS: usize = 3;

/// The carrier pool sentinel of the lock-free carrier list.
///
/// Port of `ErtsAlcCrrPool_t` (`firstfit_carrier_pools[cp]`) and the `stat` atomics of
/// `Allctr_t.cpool`, erl_alloc_util.c, OTP-29.1.1.
#[repr(C, align(64))]
pub struct CarrierPool {
    sentinel: Sentinel,
}

/// `ERTS_ALC_NO_CPOOLS` (erl_alloc_util.h): one pool per allocator number, `ERTS_ALC_A_MAX + 1`.
pub(crate) const ERTS_ALC_NO_CPOOLS: usize = crate::raw::ERTS_ALC_A_MAX + 1;

/// `ERTS_ALC_TEST_CPOOL_IX` (erl_alloc_util.h): `ERTS_ALC_A_INVALID`, the pool every
/// `test_alloc` instance uses whether or not its carrier pool is enabled.
pub(crate) const ERTS_ALC_TEST_CPOOL_IX: usize = 0;

/// `ERTS_ALC_COMMON_CPOOL_IX` (erl_alloc_util.h): `ERTS_ALC_A_SYSTEM`, the pool of `+M<X>cp @`.
pub(crate) const ERTS_ALC_COMMON_CPOOL_IX: usize = crate::raw::ERTS_ALC_A_SYSTEM;

erts_cache_aligned! {
    /// `firstfit_carrier_pools[ERTS_ALC_NO_CPOOLS]` of erl_alloc_util.c: the pools, indexed by
    /// `init->cp`. Their sentinels link to themselves from [`erts_alcu_init_cpools`] on.
    // Port of erts/emulator/beam/erl_alloc_util.c (firstfit_carrier_pools), OTP-29.1.1.
    pub(crate) static FIRSTFIT_CARRIER_POOLS: [CarrierPool; ERTS_ALC_NO_CPOOLS] =
        [const { CarrierPool::uninit() }; ERTS_ALC_NO_CPOOLS];
}

/// The sentinel loop of every pool, as the first part of `erts_alcu_init` writes it.
// Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_init), OTP-29.1.1.
pub(super) fn erts_alcu_init_cpools() {
    for pool in FIRSTFIT_CARRIER_POOLS.iter() {
        let me = pool.sentinel_ref().addr();
        pool.sentinel.next.store(me, Ordering::Relaxed);
        pool.sentinel.prev.store(me, Ordering::Relaxed);
    }
}

impl CarrierPool {
    /// A pool whose sentinel `erts_alcu_init` has not linked yet.
    const fn uninit() -> Self {
        Self {
            sentinel: Sentinel {
                homecoming: [0; 2],
                next: AtomicUsize::new(0),
                prev: AtomicUsize::new(0),
                rest: [0; SENTINEL_REST],
            },
        }
    }

    /// `&firstfit_carrier_pools[cp]`.
    pub(crate) fn of(cp: usize) -> &'static Self {
        &FIRSTFIT_CARRIER_POOLS[cp]
    }

    #[inline(always)]
    fn sentinel_ref(&self) -> CpoolRef {
        CpoolRef::of_sentinel(&self.sentinel)
    }
}

impl CpoolStat {
    /// `cpool_read_stat(allctr, alloc_no, ...)` of this instance: `(no_carriers, carriers_size,
    /// no_blocks[ix], blocks_size[ix])` for the slot `block_ix` (`alloc_no - ERTS_ALC_A_MIN`).
    // Port of erts/emulator/beam/erl_alloc_util.c (cpool_read_stat), OTP-29.1.1.
    pub(crate) fn read_stat(&self, block_ix: usize) -> (usize, usize, usize, usize) {
        let mut previous = (0, 0, 0, 0);
        for _ in 0..=ERTS_ALC_CPOOL_MAX_FAILED_STAT_READS {
            let current = (
                self.no_carriers.load(Ordering::Relaxed),
                self.carriers_size.load(Ordering::Relaxed),
                self.no_blocks[block_ix].load(Ordering::Relaxed),
                self.blocks_size[block_ix].load(Ordering::Relaxed),
            );
            if current == previous {
                break;
            }
            previous = current;
            std::sync::atomic::fence(Ordering::Acquire);
        }
        previous
    }
}

impl CarrierPool {
    /// A carrier containing `address`, when reached by following the live pool list from its
    /// sentinel. Port of `cpool_dbg_is_in_pool`, erl_alloc_util.c, OTP-29.1.1.
    pub(super) fn carrier_containing(&self, address: usize) -> Option<CarrierRef> {
        let sentinel = self.sentinel_ref();
        let mut node = sentinel;
        loop {
            node = sentinel.link(cpool_aint2cpd(cpool_read(node.word(CPD_NEXT))));
            if node == sentinel {
                return None;
            }
            let carrier = node.carrier(CPOOL_BYTE);
            if address >= carrier.start() && address < carrier.start() + carrier.size() {
                return Some(carrier);
            }
        }
    }

    /// Yielding carrier-pool walk for `blockscan_sweep_cpool`.
    ///
    /// Restores/unlinks any previous dummy cursor carrier, scans owned pooled carriers under
    /// `ERTS_CRR_ALCTR_FLG_BUSY` until `reductions <= 0` or `sentinel` is reached, and links
    /// the current dummy cursor carrier after the last scanned carrier when yielding mid-pool.
    /// Returns `true` if yielded mid-pool (caller should re-enter `SweepCpool`), `false` if
    /// the pool sweep completed or was aborted because `exiting` is set.
    // Port of erts/emulator/beam/erl_alloc_util.c:7188-7282
    // (`blockscan_restore_cpool_cursor`, `blockscan_save_cpool_cursor`, `blockscan_cpool_yielding`),
    // OTP-29.1.1.
    pub(super) fn blockscan_cpool_yielding(
        &self,
        owner: usize,
        cursor: &mut BlockscanCursor,
        reductions: &mut isize,
        exiting: bool,
        mut scan_carrier: impl FnMut(CarrierRef) -> usize,
    ) -> bool {
        let sentinel = self.sentinel_ref();
        let saved = sentinel.link(cursor.cpool_cursor);
        let mut node = sentinel.link(cpool_aint2cpd(cpool_read(saved.word(CPD_NEXT))));
        if saved == cursor.dummy_cpool() {
            cpool_unlink(cursor.dummy_cpool());
            cursor.mark_cpool_unlinked();
            cursor.flip_dummy();
        }
        if exiting {
            return false;
        }
        while node != sentinel {
            while node.carrier(CPOOL_BYTE).orig_allctr() != owner {
                node = sentinel.link(cpool_aint2cpd(cpool_read(node.word(CPD_NEXT))));
                if node == sentinel {
                    return false;
                }
            }
            let carrier = node.carrier(CPOOL_BYTE);
            let exp = carrier.allctr().load(Ordering::Acquire);
            if exp & CRR_ALCTR_FLG_IN_POOL != 0 {
                debug_assert_eq!(exp & !CRR_ALCTR_FLG_MASK, owner);
                debug_assert_eq!(exp & CRR_ALCTR_FLG_BUSY, 0);
                if cmpxchg(
                    carrier.allctr(),
                    exp | CRR_ALCTR_FLG_BUSY,
                    exp,
                    Ordering::Acquire,
                ) == exp
                {
                    if carrier.size() > 0 {
                        let blocks_scanned = scan_carrier(carrier);
                        *reductions -= blocks_scanned as isize;
                        if *reductions <= 0 {
                            let dummy = cursor.dummy_cpool();
                            cpool_link(dummy, node, node);
                            cursor.cpool_cursor = dummy.addr();
                            cursor.mark_cpool_linked();
                            carrier.allctr().store(exp, Ordering::Release);
                            return true;
                        }
                    }
                    carrier.allctr().store(exp, Ordering::Release);
                }
            }
            node = sentinel.link(cpool_aint2cpd(cpool_read(node.word(CPD_NEXT))));
        }
        false
    }

    /// Address of the pool sentinel (`allctr->cpool.sentinel`).
    #[inline(always)]
    pub(super) fn sentinel_addr(&self) -> usize {
        self.sentinel_ref().addr()
    }
}

/// Initialize a dummy blockscan cursor carrier's `cpool` fields and `allctr` word.
// Port of erts/emulator/beam/erl_alloc_util.c:7454-7458 (`blockscan_dispatch`), OTP-29.1.1.
pub(super) fn init_dummy_carrier(owner: usize, crr: CarrierRef) {
    crate::raw::allctr_state(owner).cpool_init_carrier_data(crr);
    crr.allctr().store(
        crr_allctr_word(owner, CRR_ALCTR_FLG_BUSY) as usize,
        Ordering::Relaxed,
    );
}

/// Port of cpool_aint2cpd.
#[inline(always)]
fn cpool_aint2cpd(aint: usize) -> usize {
    aint & !PTR_MRKS
}

/// Port of backoff, erl_alloc_util.c, OTP-29.1.1.
#[inline]
fn backoff(n: u32) -> u32 {
    for _ in 0..n {
        std::hint::spin_loop();
    }
    if n >= MAX_BACKOFF {
        MAX_BACKOFF
    } else {
        n << 1
    }
}

/// `erts_atomic_cmpxchg_*`: the value the word had.
#[inline(always)]
fn cmpxchg(word: &AtomicUsize, new: usize, exp: usize, order: Ordering) -> usize {
    let failure = match order {
        Ordering::AcqRel | Ordering::SeqCst | Ordering::Acquire => Ordering::Acquire,
        _ => Ordering::Relaxed,
    };
    match word.compare_exchange(exp, new, order, failure) {
        Ok(old) | Err(old) => old,
    }
}

/// Port of cpool_read.
#[inline(always)]
fn cpool_read(word: &AtomicUsize) -> usize {
    word.load(Ordering::Acquire)
}

/// Port of cpool_init.
#[inline(always)]
fn cpool_init(word: &AtomicUsize, val: usize) {
    word.store(val, Ordering::Relaxed);
}

/// Port of cpool_set_mod_marked.
#[inline(always)]
fn cpool_set_mod_marked(word: &AtomicUsize, new: usize, old: usize) {
    debug_assert_eq!(word.load(Ordering::Relaxed), old | PTR_MOD_MRK);
    word.store(new, Ordering::Release);
}

/// Port of cpool_try_mod_mark_exp.
#[inline(always)]
fn cpool_try_mod_mark_exp(word: &AtomicUsize, exp: usize) -> usize {
    debug_assert_eq!(exp & PTR_MOD_MRK, 0);
    cmpxchg(word, exp | PTR_MOD_MRK, exp, Ordering::Relaxed)
}

/// Port of cpool_mod_mark_exp.
#[inline]
fn cpool_mod_mark_exp(word: &AtomicUsize, exp: usize) -> usize {
    debug_assert_eq!(exp & PTR_MOD_MRK, 0);
    loop {
        let mut act = cmpxchg(word, exp | PTR_MOD_MRK, exp, Ordering::Relaxed);
        if act == exp {
            return exp;
        }
        let mut b = 1;
        loop {
            if act & !PTR_MOD_MRK != exp {
                return act;
            }
            b = backoff(b);
            act = word.load(Ordering::Relaxed);
            if act == exp {
                break;
            }
        }
    }
}

/// Port of cpool_mod_mark.
#[inline]
fn cpool_mod_mark(word: &AtomicUsize) -> usize {
    let mut act = cpool_read(word);
    loop {
        let mut b = 1;
        while act & PTR_MOD_MRK != 0 {
            b = backoff(b);
            act = word.load(Ordering::Relaxed);
        }
        let exp = act;
        act = cmpxchg(word, exp | PTR_MOD_MRK, exp, Ordering::Acquire);
        if act == exp {
            return exp;
        }
    }
}

/// Waits until `word` holds `val` and mod-marks it (the loops of cpool_link / cpool_unlink).
#[inline]
fn cpool_mod_mark_exp_wait(word: &AtomicUsize, val: usize) {
    loop {
        let mut tmp = cpool_mod_mark_exp(word, val);
        if tmp == val {
            return;
        }
        let mut b = 1;
        while tmp != val {
            b = backoff(b);
            tmp = cpool_read(word);
        }
    }
}

/// Links `link` into the list after `start_after` but not further than after `end_after`,
/// which cannot be deleted (the sentinel).
///
/// Port of cpool_link, erl_alloc_util.c, OTP-29.1.1.
fn cpool_link(link: CpoolRef, start_after: CpoolRef, end_after: CpoolRef) {
    // Find a predecessor to be, and set mod marker on its next ptr.
    let mut prev = start_after;
    let mut val;
    loop {
        if prev == end_after {
            val = cpool_mod_mark(prev.word(CPD_NEXT));
            break;
        }
        val = cpool_read(prev.word(CPD_NEXT));
        if val & PTR_MRKS == 0 {
            let tmp = cpool_try_mod_mark_exp(prev.word(CPD_NEXT), val);
            if tmp == val {
                break;
            }
            val = tmp;
        }
        prev = prev.link(cpool_aint2cpd(val));
    }
    // Set mod marker on prev ptr of the to be successor.
    let next = prev.link(cpool_aint2cpd(val));
    cpool_init(link.word(CPD_NEXT), next.addr());
    cpool_init(link.word(CPD_PREV), prev.addr());
    cpool_mod_mark_exp_wait(next.word(CPD_PREV), prev.addr());
    // Write pointers to this element in successor and predecessor.
    cpool_set_mod_marked(prev.word(CPD_NEXT), link.addr(), next.addr());
    cpool_set_mod_marked(next.word(CPD_PREV), link.addr(), prev.addr());
}

/// Port of cpool_unlink, erl_alloc_util.c, OTP-29.1.1. The node may not be freed or
/// reinserted before thread progress passes the value stored in its `thr_prgr`.
fn cpool_unlink(unlink: CpoolRef) {
    // Set mod marker on next ptr of our predecessor.
    let prev = loop {
        let prev = unlink.link(cpool_aint2cpd(cpool_read(unlink.word(CPD_PREV))));
        if cpool_mod_mark_exp(prev.word(CPD_NEXT), unlink.addr()) == unlink.addr() {
            break prev;
        }
    };
    // Set mod marker on our next ptr.
    let val = cpool_mod_mark(unlink.word(CPD_NEXT));
    // Set mod marker on the prev ptr of our successor.
    let next = unlink.link(cpool_aint2cpd(val));
    cpool_mod_mark_exp_wait(next.word(CPD_PREV), unlink.addr());
    // Set mod marker on our prev ptr.
    cpool_mod_mark_exp_wait(unlink.word(CPD_PREV), prev.addr());
    // Write pointers past this element in predecessor and successor.
    cpool_set_mod_marked(prev.word(CPD_NEXT), next.addr(), unlink.addr());
    cpool_set_mod_marked(next.word(CPD_PREV), prev.addr(), unlink.addr());
    // Replace mod markers with delete markers on this element.
    cpool_set_mod_marked(
        unlink.word(CPD_NEXT),
        next.addr() | PTR_DEL_MRK,
        next.addr(),
    );
    cpool_set_mod_marked(
        unlink.word(CPD_PREV),
        prev.addr() | PTR_DEL_MRK,
        prev.addr(),
    );
    // Not allowed to free or re-insert this one until thread progress.
    unlink
        .word(CPD_THR_PRGR)
        .store(thr_progress_later(), Ordering::Relaxed);
}

/// `erts_thr_progress_later(NULL)`.
#[inline]
fn thr_progress_later() -> usize {
    arinsal_thr_progress::later_value() as usize
}

/// `erts_thr_progress_has_reached`.
#[inline]
fn thr_progress_has_reached(value: usize) -> bool {
    arinsal_thr_progress::has_reached_value(value as u64)
}

/// The carrier pool fields of the carrier header (`crr->cpool`, `crr->allctr`).
impl CarrierRef {
    /// `crr->allctr`: the owner word, `ERTS_CRR_ALCTR_FLG_*` in the low bits.
    #[inline(always)]
    pub(super) fn allctr(self) -> &'static AtomicUsize {
        self.atomic(self.start() + CARRIER_ALLCTR_WORD * WORD)
    }

    /// `&crr->cpool`, the carrier's node in the pool list.
    #[inline(always)]
    fn cpd(self) -> CpoolRef {
        CpoolRef::of_carrier(self, CPOOL_BYTE)
    }

    /// `crr->cpool.max_size`.
    #[inline(always)]
    fn max_size(self) -> &'static AtomicUsize {
        self.atomic(self.start() + CPOOL_BYTE + CPD_MAX_SIZE)
    }

    /// `crr->cpool.thr_prgr`.
    #[inline(always)]
    pub(super) fn thr_prgr(self) -> usize {
        self.load(self.start() + CPOOL_BYTE + CPD_THR_PRGR)
    }

    /// `crr->cpool.state`, written only by the origin.
    #[inline(always)]
    fn state(self) -> usize {
        self.load(self.start() + CPOOL_BYTE + CPD_STATE)
    }

    #[inline(always)]
    fn set_state(self, state: usize) {
        self.store(self.start() + CPOOL_BYTE + CPD_STATE, state);
    }

    /// `&crr->cpool.pooled`, the carrier's node in its origin's `pooled_tree`.
    #[inline(always)]
    pub(super) fn pooled_node(self) -> usize {
        self.start() + CPOOL_BYTE + CPD_POOLED
    }

    /// `BLK2UMEM(&crr->cpool.homecoming_dd.blk)`: the queue node of a homecoming carrier.
    #[inline(always)]
    fn homecoming_node(self) -> usize {
        self.start() + CPOOL_BYTE + CPD_HOMECOMING + BLOCK_HEADER
    }

    /// Port of is_abandoned.
    #[inline(always)]
    fn is_abandoned(self) -> bool {
        self.state() != MBC_IS_HOME
    }
}

/// The carrier whose homecoming queue node is `node`, when `node` is one: the word before it
/// (`blk->bhdr`) is `HOMECOMING_MBC_BLK_HDR`.
///
/// Port of the test at the top of the dequeue loop of handle_delayed_dealloc, OTP-29.1.1.
#[inline(always)]
pub(crate) fn homecoming_carrier(node: usize) -> Option<usize> {
    let bhdr = WordView::new((node - BLOCK_HEADER) as *mut u64, 1)
        .atomic_load(0, Ordering::Relaxed)
        .expect("queued block header") as usize;
    (bhdr == HOMECOMING_MBC_BLK_HDR).then(|| node - BLOCK_HEADER - CPD_HOMECOMING - CPOOL_BYTE)
}

/// Reads the owner of a live block from its carrier header. When the published owner matches
/// `pref`, the preferred allocator can claim its pooled carrier with BUSY and free in place.
///
/// Port of get_used_allctr, erl_alloc_util.c, OTP-29.1.1, for the thread-specific instances
/// (`ERTS_ALC_TS_PREF_LOCK_NO`; instance 0 and the dirty instances have the pool disabled).
#[inline(always)]
pub(crate) fn get_used_allctr_cpool(
    pref: usize,
    user: usize,
    busy: &mut Option<CarrierRef>,
) -> (usize, usize) {
    *busy = None;
    let used = get_used_allctr(user);
    let pref_word = crr_allctr_word(pref, CRR_ALCTR_FLG_IN_POOL) as usize;
    let mut iallctr = used.allctr;
    while iallctr & (!CRR_ALCTR_FLG_MASK | CRR_ALCTR_FLG_IN_POOL) == pref_word {
        // A single-block carrier never has IN_POOL set.
        let crr = AllctrState::crr_unlinked(used.carrier);
        debug_assert_eq!(iallctr & CRR_ALCTR_FLG_BUSY, 0);
        // A carrier just given back to us (HOMECOMING) needs the matching read barrier of the
        // write barrier in abandon_carrier; acquire covers both cases.
        let act = cmpxchg(
            crr.allctr(),
            iallctr | CRR_ALCTR_FLG_BUSY,
            iallctr,
            Ordering::Acquire,
        );
        if act == iallctr {
            *busy = Some(crr);
            break;
        }
        iallctr = act;
    }
    (iallctr & !CRR_ALCTR_FLG_MASK, used.size)
}

// Port of erts/emulator/beam/erl_alloc_util.c (dealloc_block), OTP-29.1.1.
fn account_fixed_dealloc(fix: &crate::instances::FixList, flags: u32) {
    if flags & crate::instances::FIX_SHRINK == 0 {
        fix.used.sub(1);
    }
    fix.allocated.sub(1);
}

impl AllctrState {
    /// `ERTS_ALC_IS_CPOOL_ENABLED(allctr)`.
    #[inline(always)]
    pub(crate) fn cpool_enabled(&self) -> bool {
        self.abandon
    }

    #[inline(always)]
    pub(super) fn pool(&self) -> &'static CarrierPool {
        crate::raw::allctr(self.owner_address())
            .cpool
            .expect("allctr->cpool.sentinel set")
    }

    /// The owner word of this instance with `flags`.
    #[inline(always)]
    fn allctr_word(&self, flags: usize) -> usize {
        crr_allctr_word(self.owner_address(), flags) as usize
    }

    /// Port of cpool_insert, erl_alloc_util.c, OTP-29.1.1.
    fn cpool_insert(&self, crr: CarrierRef) {
        let pool = self.pool();
        let stat = crate::raw::allctr_cpool_stat(crr.orig_allctr());
        for ix in 0..ALLOCATOR_COUNT {
            let (blocks, blocks_size) = crr.blocks_stat_ix(ix);
            stat.blocks_size[ix].fetch_add(blocks_size, Ordering::Relaxed);
            stat.no_blocks[ix].fetch_add(blocks, Ordering::Relaxed);
        }
        stat.carriers_size.fetch_add(crr.size(), Ordering::Relaxed);
        stat.no_carriers.fetch_add(1, Ordering::Relaxed);
        debug_assert!(
            crr.thr_prgr() == THR_PRGR_INVALID || thr_progress_has_reached(crr.thr_prgr())
        );
        // We begin by passing one element before trying to insert. This in order to avoid
        // contention with threads fetching elements.
        let sentinel = pool.sentinel_ref();
        let start = sentinel.link(cpool_aint2cpd(cpool_read(&pool.sentinel.next)));
        cpool_link(crr.cpd(), start, sentinel);
    }

    /// Port of cpool_delete, erl_alloc_util.c, OTP-29.1.1.
    fn cpool_delete(&self, prev_allctr: usize, crr: CarrierRef) {
        debug_assert_eq!(crr.orig_allctr(), prev_allctr);
        cpool_unlink(crr.cpd());
        let stat = crate::raw::allctr_cpool_stat(prev_allctr);
        for ix in 0..ALLOCATOR_COUNT {
            let (blocks, blocks_size) = crr.blocks_stat_ix(ix);
            stat.blocks_size[ix].fetch_sub(blocks_size, Ordering::Relaxed);
            stat.no_blocks[ix].fetch_sub(blocks, Ordering::Relaxed);
        }
        stat.carriers_size.fetch_sub(crr.size(), Ordering::Relaxed);
        stat.no_carriers.fetch_sub(1, Ordering::Release);
    }

    /// `cpool_insert(allctr, crr)` of `erts_alcu_test` op `0x021`.
    pub(super) fn test_cpool_insert(&self, crr: CarrierRef) {
        self.cpool_insert(crr);
    }

    /// `cpool_delete(allctr, allctr, crr)` of `erts_alcu_test` op `0x022`.
    pub(super) fn test_cpool_delete(&self, crr: CarrierRef) {
        self.cpool_delete(self.owner_address(), crr);
    }

    /// Whether the pool sentinel links only to itself.
    // Port of erl_alloc_util.c (cpool_is_empty), OTP-29.1.1.
    pub(super) fn cpool_is_empty(&self) -> bool {
        let pool = self.pool();
        let sentinel = pool.sentinel_ref().addr();
        pool.sentinel.next.load(Ordering::Acquire) == sentinel
            && pool.sentinel.prev.load(Ordering::Acquire) == sentinel
    }

    /// Whether `crr` is reached by following the pool list from the sentinel.
    // Port of erl_alloc_util.c (cpool_dbg_is_in_pool), OTP-29.1.1.
    pub(super) fn cpool_dbg_is_in_pool(&self, crr: CarrierRef) -> bool {
        let sentinel = self.pool().sentinel_ref();
        let mut node = sentinel;
        loop {
            node = sentinel.link(cpool_aint2cpd(cpool_read(node.word(CPD_NEXT))));
            if node == sentinel {
                return false;
            }
            if node.carrier(CPOOL_BYTE).start() == crr.start() {
                return true;
            }
        }
    }

    /// `cpool_delete(allctr, allctr, crr)` of destroy_carrier for a BUSY pooled carrier.
    pub(super) fn cpool_delete_own(&mut self, crr: CarrierRef) {
        self.cpool_delete(self.owner_address(), crr);
    }

    /// The pool half of stat_cpool_mbc_blk_free: a block freed into a BUSY pooled carrier
    /// leaves its origin's pool statistics.
    pub(super) fn cpool_blk_free(&mut self, crr: CarrierRef, alloc_no: usize, size: usize) {
        let stat = crate::raw::allctr_cpool_stat(crr.orig_allctr());
        let ix = super::stat_ix(alloc_no);
        stat.no_blocks[ix].fetch_sub(1, Ordering::Relaxed);
        stat.blocks_size[ix].fetch_sub(size, Ordering::Relaxed);
    }

    /// `erts_atomic_read_nob(&allctr->cpool.stat.no_carriers)`.
    #[inline(always)]
    pub(super) fn cpool_no_carriers(&self) -> usize {
        crate::raw::allctr_cpool_stat(self.owner_address())
            .no_carriers
            .load(Ordering::Relaxed)
    }

    /// The carrier whose pooled node is `node`.
    #[inline(always)]
    fn pooled_node_carrier(node: usize) -> CarrierRef {
        Self::crr_unlinked(node - CPD_POOLED - CPOOL_BYTE)
    }

    /// Port of aoff_lookup_pooled_mbc, erl_ao_firstfit_alloc.c, OTP-29.1.1.
    fn aoff_lookup_pooled_mbc(&self, size: usize) -> Option<CarrierRef> {
        self.aoff_search(self.pooled_tree.get(), size)
            .map(Self::pooled_node_carrier)
    }

    /// Port of aoff_add_pooled_mbc, erl_ao_firstfit_alloc.c, OTP-29.1.1: the node is keyed by
    /// the carrier's `max_size` stored in its header word and ordered by address.
    fn aoff_add_pooled_mbc(&mut self, crr: CarrierRef) {
        debug_assert_eq!(crr.orig_allctr(), self.owner_address());
        let node = crr.pooled_node();
        let size = self.tn::<true>(node).size();
        self.insert_tree_node::<true>(&self.pooled_tree, node, size, aoff_crr_order(self.strategy));
    }

    /// Port of aoff_remove_pooled_mbc, erl_ao_firstfit_alloc.c, OTP-29.1.1.
    fn aoff_remove_pooled_mbc(&mut self, crr: CarrierRef) {
        debug_assert_eq!(crr.orig_allctr(), self.owner_address());
        let node = self.tn_in_carrier::<true>(crr.pooled_node(), crr);
        self.delete_tree_node(&self.pooled_tree, node);
    }

    /// Port of unlink_abandoned_carrier, erl_alloc_util.c, OTP-29.1.1.
    fn unlink_abandoned_carrier(&mut self, crr: CarrierRef) {
        if crr.state() == MBC_WAS_POOLED {
            self.aoff_remove_pooled_mbc(crr);
        }
    }

    /// Port of poolify_my_carrier, erl_alloc_util.c, OTP-29.1.1.
    fn poolify_my_carrier(&mut self, crr: CarrierRef) {
        debug_assert_eq!(crr.orig_allctr(), self.owner_address());
        let node = crr.pooled_node();
        crr.store(node, crr.max_size().load(Ordering::Relaxed));
        self.aoff_add_pooled_mbc(crr);
        crr.set_state(MBC_WAS_POOLED);
    }

    /// Port of update_pooled_tree, erl_alloc_util.c, OTP-29.1.1: a free into the origin's own
    /// pooled carrier may have made its largest free block larger.
    pub(super) fn update_pooled_tree(&mut self, crr: CarrierRef, blk_sz: usize) {
        if crr.orig_allctr() == self.owner_address() && crr.state() == MBC_WAS_POOLED {
            let node = self.tn::<true>(crr.pooled_node());
            if blk_sz > node.size() {
                node.raw.set_word(0, blk_sz);
                // Port of erts_aoff_larger_max_size, erl_ao_firstfit_alloc.c.
                let mut x = node;
                while blk_sz > x.max() {
                    x.set_max(blk_sz);
                    let parent = x.parent();
                    if parent == 0 {
                        break;
                    }
                    x = self.tn::<true>(parent);
                }
            }
        }
    }

    /// Port of clear_busy_pool_carrier, erl_alloc_util.c, OTP-29.1.1.
    pub(crate) fn clear_busy_pool_carrier(&mut self, busy: Option<CarrierRef>) {
        if let Some(crr) = busy {
            std::hint::cold_path();
            let max_size = self.aoff_largest_fblk_in_mbc(crr);
            crr.max_size().store(max_size, Ordering::Relaxed);
            let iallctr = crr.allctr().load(Ordering::Relaxed);
            debug_assert_eq!(
                iallctr & !CRR_ALCTR_FLG_HOMECOMING,
                self.allctr_word(CRR_ALCTR_FLG_IN_POOL | CRR_ALCTR_FLG_BUSY)
            );
            crr.allctr()
                .store(iallctr & !CRR_ALCTR_FLG_BUSY, Ordering::Release);
        }
    }

    /// Port of check_abandon_carrier, erl_alloc_util.c, OTP-29.1.1 (the tests after
    /// `ERTS_ALC_IS_CPOOL_ENABLED`, decided from counters only).
    #[inline(always)]
    pub(super) fn abandon_decision(&self, crr: CarrierRef) -> bool {
        if !self.abandon || self.blocks_size_current(false) > self.abandon_limit {
            return false;
        }
        if self.cpool_no_carriers() >= self.options.acnl {
            return false;
        }
        if crr.start() == self.main_carrier || crr.blocks_size() > crr.abandon_limit() {
            return false;
        }
        if crr.thr_prgr() != THR_PRGR_INVALID && !thr_progress_has_reached(crr.thr_prgr()) {
            return false;
        }
        self.aoff_largest_fblk_in_mbc(crr) >= self.options.acfml
    }

    /// Port of abandon_carrier, erl_alloc_util.c, OTP-29.1.1: STAT_MBC_CPOOL_ABANDON,
    /// `unlink_carrier(&allctr->mbc_list)`, `remove_mbc` (the carrier node only: the free blocks
    /// stay in the carrier's own tree), `carrier_mem_discard_free_blocks`, `cpool_insert`, then
    /// the owner word names the origin with IN_POOL set: the origin pools it in its
    /// `pooled_tree`, any other instance sends it home to be pooled there.
    #[inline(never)]
    pub(super) fn abandon_carrier(&mut self, crr: CarrierRef) {
        crr.max_size()
            .store(self.aoff_largest_fblk_in_mbc(crr), Ordering::Relaxed);
        let size = crr.size();
        let mseg = crr.is_mseg();
        // Port of STAT_MBC_CPOOL_ABANDON's block half, erl_alloc_util.c, OTP-29.1.1.
        for ix in 0..ALLOCATOR_COUNT {
            let (blocks, blocks_size) = crr.blocks_stat_ix(ix);
            self.stat_blk_free_1(false, ix + crate::raw::ERTS_ALC_A_MIN, blocks, blocks_size);
        }
        self.carrier_removed(false, mseg, size);
        self.unlink_carrier(false, crr);
        self.aoff_remove_mbc(crr);
        self.discard_free_blocks(crr);
        self.cpool_insert(crr);
        let iallctr = crr.allctr().load(Ordering::Relaxed);
        let orig = crr.orig_allctr();
        if orig == self.owner_address() {
            // Preserve the HOMECOMING flag.
            debug_assert_eq!(iallctr & !CRR_ALCTR_FLG_HOMECOMING, self.allctr_word(0));
            crr.allctr()
                .store(iallctr | CRR_ALCTR_FLG_IN_POOL, Ordering::Release);
            self.poolify_my_carrier(crr);
        } else {
            debug_assert_eq!(iallctr & !CRR_ALCTR_FLG_HOMECOMING, self.allctr_word(0));
            let iallctr =
                crr_allctr_word(orig, CRR_ALCTR_FLG_HOMECOMING | CRR_ALCTR_FLG_IN_POOL) as usize;
            if crr.allctr().swap(iallctr, Ordering::Release) & CRR_ALCTR_FLG_HOMECOMING == 0 {
                self.enqueue_homecoming(crr);
            }
        }
    }

    /// Port of enqueue_homecoming, erl_alloc_util.c, OTP-29.1.1: the carrier's
    /// `homecoming_dd` block goes on the origin's delayed-dealloc queue.
    fn enqueue_homecoming(&self, crr: CarrierRef) {
        let (orig, tail) = crate::raw::allctr_delayed(crr.orig_allctr());
        let cinit = orig.wrapping_sub(self.instance_index());
        debug_assert_eq!(
            crr.load(crr.homecoming_node() - BLOCK_HEADER),
            HOMECOMING_MBC_BLK_HDR
        );
        if tail.enqueue(crr.homecoming_node(), cinit) {
            arinsal_erts_process::erts_alloc_notify_delayed_dealloc(orig);
        }
    }

    /// Takes a pooled carrier with a free block of at least `size` bytes: first one of this
    /// instance's own pooled carriers, then any carrier of the shared pool, at last an empty
    /// carrier waiting for thread progress on `dc_list`.
    ///
    /// Port of cpool_fetch, erl_alloc_util.c, OTP-29.1.1.
    pub(super) fn cpool_fetch(&mut self, size: usize) -> Option<CarrierRef> {
        let mut i = MAX_FETCH_INSPECT;
        let mut reinsert_crr = None;
        // Search my own pooled_tree, i.e. my abandoned carriers that were in the pool last time
        // I checked.
        'pooled: loop {
            'body: {
                let Some(crr) = self.aoff_lookup_pooled_mbc(size) else {
                    break 'pooled;
                };
                debug_assert_eq!(crr.state(), MBC_WAS_POOLED);
                debug_assert_eq!(crr.orig_allctr(), self.owner_address());
                self.aoff_remove_pooled_mbc(crr);
                let mut exp = crr.allctr().load(Ordering::Relaxed);
                if exp & CRR_ALCTR_FLG_IN_POOL != 0 {
                    debug_assert_eq!(exp & !CRR_ALCTR_FLG_MASK, self.allctr_word(0));
                    if crr.max_size().load(Ordering::Relaxed) < size {
                        // This carrier has been fetched and inserted back again by a foreign
                        // allocator. That's why it has a stale search size.
                        debug_assert_ne!(exp & CRR_ALCTR_FLG_HOMECOMING, 0);
                        crr.store(crr.pooled_node(), crr.max_size().load(Ordering::Relaxed));
                        self.aoff_add_pooled_mbc(crr);
                        inc_cc(&mut self.cpool_stat.skip_size);
                        break 'body;
                    } else if exp & CRR_ALCTR_FLG_BUSY != 0 {
                        // This must be our own carrier as part of a realloc call. Skip it to
                        // make things simpler. Must wait to re-insert to not be found again
                        // by lookup.
                        debug_assert!(reinsert_crr.is_none());
                        reinsert_crr = Some(crr);
                        inc_cc(&mut self.cpool_stat.skip_busy);
                        break 'body;
                    }
                    // Try to fetch it...
                    let act = cmpxchg(
                        crr.allctr(),
                        exp & !CRR_ALCTR_FLG_IN_POOL,
                        exp,
                        Ordering::SeqCst,
                    );
                    if act == exp {
                        self.cpool_delete(self.owner_address(), crr);
                        crr.set_state(MBC_IS_HOME);
                        if let Some(reinsert) = reinsert_crr {
                            self.aoff_add_pooled_mbc(reinsert);
                        }
                        return Some(crr);
                    }
                    exp = act;
                    inc_cc(&mut self.cpool_stat.skip_race);
                } else {
                    inc_cc(&mut self.cpool_stat.skip_not_pooled);
                }
                // Not in pool anymore.
                debug_assert_eq!(exp & CRR_ALCTR_FLG_BUSY, 0);
                crr.set_state(MBC_WAS_TRAITOR);
            }
            i -= 1;
            if i <= 0 {
                break;
            }
        }
        if let Some(reinsert) = reinsert_crr {
            self.aoff_add_pooled_mbc(reinsert);
        }

        // Try find a nice cpool_entrance.
        let mut cpool_entrance = None;
        while self.pooled_tree.get() != 0 {
            let crr = Self::pooled_node_carrier(self.pooled_tree.get());
            let iallctr = crr.allctr().load(Ordering::Relaxed);
            if iallctr & CRR_ALCTR_FLG_IN_POOL != 0 {
                cpool_entrance = Some(crr.cpd());
                break;
            }
            // Not in pool anymore.
            debug_assert_eq!(iallctr & CRR_ALCTR_FLG_BUSY, 0);
            self.aoff_remove_pooled_mbc(crr);
            crr.set_state(MBC_WAS_TRAITOR);
            i -= 1;
            if i <= 0 {
                inc_cc(&mut self.cpool_stat.fail_pooled);
                return None;
            }
        }

        // Port of erl_alloc_util.c (cpool_fetch): read the sentinel from the allocator's pool.
        // The allocator keeps the pool alive throughout the search.
        let sentinel = self.pool().sentinel_ref();
        // No pooled carrier seen above: start at the sentinel, but begin by passing one element
        // before trying to fetch. This in order to avoid contention with threads inserting.
        let cpool_entrance = cpool_entrance
            .unwrap_or_else(|| sentinel.link(cpool_aint2cpd(cpool_read(sentinel.word(CPD_PREV)))));
        if cpool_entrance != sentinel {
            let mut cpdp = cpool_entrance;
            let mut seen_sentinel = false;
            loop {
                cpdp = cpdp.link(cpool_aint2cpd(cpool_read(cpdp.word(CPD_PREV))));
                if cpdp == sentinel {
                    if seen_sentinel {
                        // We been here before. cpool_entrance must have been removed.
                        inc_cc(&mut self.cpool_stat.entrance_removed);
                        break;
                    }
                    seen_sentinel = true;
                    if cpdp == cpool_entrance {
                        break;
                    }
                    continue;
                }
                debug_assert!(cpdp != cpool_entrance || seen_sentinel);
                let crr = cpdp.carrier(CPOOL_BYTE);
                let exp = crr.allctr().load(Ordering::Acquire);
                if cpdp.word(CPD_MAX_SIZE).load(Ordering::Relaxed) < size {
                    inc_cc(&mut self.cpool_stat.skip_size);
                } else if exp & (CRR_ALCTR_FLG_IN_POOL | CRR_ALCTR_FLG_BUSY)
                    == CRR_ALCTR_FLG_IN_POOL
                {
                    let want = self.allctr_word(exp & CRR_ALCTR_FLG_HOMECOMING);
                    // Try to fetch it...
                    let act = cmpxchg(crr.allctr(), want, exp, Ordering::SeqCst);
                    if act == exp {
                        self.cpool_delete(act & !CRR_ALCTR_FLG_MASK, crr);
                        if crr.orig_allctr() == self.owner_address() {
                            self.unlink_abandoned_carrier(crr);
                            crr.set_state(MBC_IS_HOME);
                        }
                        return Some(crr);
                    }
                }
                if exp & CRR_ALCTR_FLG_BUSY != 0 {
                    inc_cc(&mut self.cpool_stat.skip_busy);
                } else {
                    inc_cc(&mut self.cpool_stat.skip_race);
                }
                i -= 1;
                if i <= 0 {
                    inc_cc(&mut self.cpool_stat.fail_shared);
                    return None;
                }
                if cpdp == cpool_entrance {
                    break;
                }
            }
        }

        // Last; check our own pending dealloc carrier list...
        let mut next = self.dc_list.last;
        while next != 0 {
            let crr = Self::crr_unlinked(next);
            if crr.max_size().load(Ordering::Relaxed) >= size {
                carrier_list_unlink(&mut self.dc_list, crr);
                debug_assert_eq!(crr.allctr().load(Ordering::Relaxed), self.allctr_word(0));
                let blk = crr.first_blk(self.mbc_header_size());
                let blk_sz = crr.load(blk) & MBC_FBLK_SZ_MASK;
                self.link_free_in(crr, blk, blk_sz);
                return Some(crr);
            }
            next = crr.prev();
            i -= 1;
            if i <= 0 {
                inc_cc(&mut self.cpool_stat.fail_pend_dealloc);
                return None;
            }
        }
        if i != MAX_FETCH_INSPECT {
            inc_cc(&mut self.cpool_stat.fail);
        }
        None
    }

    /// Frees a delayed ordinary block or a block popped by fix shrink, or sends it
    /// to the current owner of its carrier.
    ///
    /// Port of dealloc_block, erl_alloc_util.c, OTP-29.1.1.
    pub(crate) fn dealloc_block(
        &mut self,
        allocation: Allocation,
        allocation_type: crate::typed::ErtsAlcType,
        flags: u32,
        fix: Option<&crate::instances::FixList>,
    ) {
        let header = WordView::new(allocation.id() as *mut u64, 1)
            .atomic_load(0, Ordering::Relaxed)
            .expect("live block header") as usize;
        if is_sbc_blk_hdr(header) {
            self.free_block_for_type(allocation, allocation_type, &mut None);
            if self.cpool_enabled()
                && let Some(fix) = fix
            {
                account_fixed_dealloc(fix, flags);
            }
            return;
        }
        if !self.cpool_enabled() {
            self.free_block_for_type(allocation, allocation_type, &mut None);
            return;
        }
        let mut busy = None;
        let (used, _) = get_used_allctr_cpool(
            self.owner_address(),
            allocation.payload_address(),
            &mut busy,
        );
        if used == self.owner_address() {
            if let Some(fix) = fix {
                account_fixed_dealloc(fix, flags);
            }
            self.free_block_for_type(allocation, allocation_type, &mut busy);
            self.clear_busy_pool_carrier(busy);
            return;
        }
        // Carrier migrated; need to redirect block to new owner...
        debug_assert!(busy.is_none());
        let payload = allocation.payload_address();
        set_node_info(payload, allocation_type, flags);
        if flags & crate::instances::DEALLOC_FLG_REDIRECTED != 0 {
            self.dec_free_calls();
        }
        let (owner, tail) = crate::raw::allctr_delayed(used);
        if tail.enqueue(payload, owner.wrapping_sub(self.instance_index())) {
            arinsal_erts_process::erts_alloc_notify_delayed_dealloc(owner);
        }
    }

    /// Port of schedule_dealloc_carrier, erl_alloc_util.c, OTP-29.1.1: an empty multiblock
    /// carrier is released by its origin, so carriers return to the mseg instance that mapped
    /// them.
    pub(super) fn schedule_dealloc_carrier(&mut self, crr: CarrierRef) {
        debug_assert!(!crr.is_sbc());
        if !self.cpool_enabled() {
            self.dealloc_mbc(crr);
            return;
        }
        let orig = crr.orig_allctr();
        if orig == self.owner_address() {
            if crr.allctr().load(Ordering::Relaxed) & CRR_ALCTR_FLG_HOMECOMING == 0 {
                self.dealloc_my_carrier(crr);
            }
            // Else the carrier was abandoned earlier by another thread and is still waiting
            // for us in the dd-queue; the homecoming handler takes it when it is dequeued.
        } else {
            // We send the carrier to its origin for deallocation.
            let iallctr = crr_allctr_word(orig, CRR_ALCTR_FLG_HOMECOMING) as usize;
            if crr.allctr().swap(iallctr, Ordering::Relaxed) & CRR_ALCTR_FLG_HOMECOMING == 0 {
                self.enqueue_homecoming(crr);
            }
        }
    }

    /// Port of dealloc_my_carrier, erl_alloc_util.c, OTP-29.1.1: a carrier another thread may
    /// still see in the pool waits on `dc_list` until thread progress passes its `thr_prgr`.
    fn dealloc_my_carrier(&mut self, crr: CarrierRef) {
        debug_assert_eq!(crr.orig_allctr(), self.owner_address());
        if crr.is_abandoned() {
            self.unlink_abandoned_carrier(crr);
            crr.set_state(MBC_IS_HOME);
        }
        if crr.thr_prgr() == THR_PRGR_INVALID || thr_progress_has_reached(crr.thr_prgr()) {
            self.dealloc_mbc(crr);
            return;
        }
        let blk = crr.first_blk(self.mbc_header_size());
        debug_assert_eq!(crr.load(blk) & (FREE | LAST), FREE | LAST);
        crr.max_size()
            .store(crr.load(blk) & MBC_FBLK_SZ_MASK, Ordering::Relaxed);
        let check_pending_dealloc = self.dc_list.last != 0;
        carrier_list_link(&mut self.dc_list, crr);
        if check_pending_dealloc {
            self.check_pending_dealloc_carrier(None);
        }
        // erts_alloc_ensure_handle_delayed_dealloc_call(allctr->ix)
        arinsal_erts_process::erts_alloc_ensure_handle_delayed_dealloc_call(self.instance_index());
    }

    /// Releases the carriers on `dc_list` that thread progress has passed, at most
    /// `ERTS_ALC_MAX_DEALLOC_CARRIER` of them, and reports in `status` what is left.
    ///
    /// Port of check_pending_dealloc_carrier, erl_alloc_util.c, OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn check_pending_dealloc_carrier(&mut self, status: Option<&mut DdStatus>) {
        if self.dc_list.first != 0 {
            self.check_pending_dealloc_carrier_nonempty(status);
        }
    }

    #[cold]
    #[inline(never)]
    fn check_pending_dealloc_carrier_nonempty(&mut self, status: Option<&mut DdStatus>) {
        let mut next = self.dc_list.first;
        let current = arinsal_thr_progress::current_value();
        let mut i = 0;
        loop {
            let crr = Self::crr_unlinked(next);
            if !arinsal_thr_progress::erts_thr_progress_has_reached_this(
                current,
                crr.thr_prgr() as u64,
            ) {
                break;
            }
            next = crr.next();
            self.dealloc_mbc(crr);
            i += 1;
            if next == 0 || i >= MAX_DEALLOC_CARRIER {
                break;
            }
        }
        self.dc_list.first = next;
        if next == 0 {
            self.dc_list.last = 0;
        } else {
            let crr = Self::crr_unlinked(next);
            crr.set_prev(0);
            if let Some(status) = status {
                let target = crr.thr_prgr() as u64;
                if arinsal_thr_progress::erts_thr_progress_has_reached_this(current, target) {
                    status.more_work = true;
                } else {
                    status.need_thr_progress = true;
                    status.store_earliest_thr_prgr(target);
                }
            }
        }
    }

    /// Takes back a carrier sent home through the delayed-dealloc queue: one that became empty
    /// is released, one that is in the pool goes into `pooled_tree`.
    ///
    /// Port of the `HOMECOMING_MBC_BLK_HDR` branch of handle_delayed_dealloc,
    /// erl_alloc_util.c, OTP-29.1.1.
    #[cold]
    #[inline(never)]
    pub(crate) fn handle_homecoming(&mut self, carrier: usize) {
        let crr = Self::crr_unlinked(carrier);
        debug_assert!(self.cpool_enabled());
        debug_assert_eq!(crr.orig_allctr(), self.owner_address());
        let mut iallctr = crr.allctr().load(Ordering::Relaxed);
        debug_assert_ne!(iallctr & CRR_ALCTR_FLG_HOMECOMING, 0);
        loop {
            if iallctr & (!CRR_ALCTR_FLG_MASK | CRR_ALCTR_FLG_IN_POOL) == self.allctr_word(0) {
                // Carrier is home (mine and not in pool).
                debug_assert_eq!(iallctr & CRR_ALCTR_FLG_BUSY, 0);
                crr.allctr().store(self.allctr_word(0), Ordering::Relaxed);
                let first_blk = crr.first_blk(self.mbc_header_size());
                if crr.load(first_blk) & (FREE | LAST) == FREE | LAST {
                    self.dealloc_my_carrier(crr);
                } else {
                    debug_assert_eq!(crr.state(), MBC_IS_HOME);
                }
            } else {
                let exp = iallctr;
                let want = iallctr & !CRR_ALCTR_FLG_HOMECOMING;
                iallctr = cmpxchg(crr.allctr(), want, exp, Ordering::Relaxed);
                if iallctr != exp {
                    continue; // retry
                }
                debug_assert_ne!(crr.state(), MBC_IS_HOME);
                self.unlink_abandoned_carrier(crr);
                if iallctr & CRR_ALCTR_FLG_IN_POOL != 0 {
                    self.poolify_my_carrier(crr);
                } else {
                    crr.set_state(MBC_WAS_TRAITOR);
                }
            }
            break;
        }
    }

    /// `crr->cpool` of a new multiblock carrier.
    ///
    /// Initialize the `cpool` field of multiblock carrier `crr` for this instance as its origin.
    // Port of erts/emulator/beam/erl_alloc_util.c (cpool_init_carrier_data), OTP-29.1.1.
    pub(super) fn cpool_init_carrier_data(&self, crr: CarrierRef) {
        let base = crr.start() + CPOOL_BYTE;
        crr.store(base + CPD_HOMECOMING, HOMECOMING_MBC_BLK_HDR);
        crr.atomic(base + CPD_NEXT).store(0, Ordering::Relaxed);
        crr.atomic(base + CPD_PREV).store(0, Ordering::Relaxed);
        crr.store(base + CPD_ORIG_ALLCTR, self.owner_address());
        crr.store(base + CPD_THR_PRGR, THR_PRGR_INVALID);
        crr.atomic(base + CPD_MAX_SIZE).store(0, Ordering::Relaxed);
        for ix in 0..ALLOCATOR_COUNT {
            crr.store(base + CPD_BLOCKS_SIZE + ix * WORD, 0);
            crr.store(base + CPD_BLOCKS + ix * WORD, 0);
        }
        crr.store(base + CPD_TOTAL_BLOCKS_SIZE, 0);
        let (abandon_limit, discard_limit) = if self.cpool_enabled() {
            (
                percent_limit(crr.size(), self.options.acul),
                percent_limit(crr.size(), self.options.acful),
            )
        } else {
            (0, 0)
        };
        crr.store(base + CPD_ABANDON_LIMIT, abandon_limit);
        crr.store(base + CPD_DISCARD_LIMIT, discard_limit);
        crr.set_state(MBC_IS_HOME);
    }

    /// Whether `crr` is this instance's pooled carrier that it claimed with BUSY, which it may
    /// touch although the carrier is on none of its lists; for debug checks.
    pub(super) fn is_own_busy_carrier(&self, start: usize) -> bool {
        self.abandon
            && start.is_multiple_of(SACRR_UNIT_SZ)
            && self.pool_side_carrier(start).is_some_and(|crr| {
                crr.start() == start
                    && crr.orig_allctr() == self.owner_address()
                    && crr.allctr().load(Ordering::Relaxed) & !CRR_ALCTR_FLG_HOMECOMING
                        == self.allctr_word(CRR_ALCTR_FLG_IN_POOL | CRR_ALCTR_FLG_BUSY)
            })
    }

    /// The pool-side carrier containing `key`, reached from the shared pool list or this
    /// instance's delayed-deallocation list; for tree-node debug checks.
    pub(super) fn pool_side_carrier(&self, key: usize) -> Option<CarrierRef> {
        if !self.abandon {
            return None;
        }
        if let Some(carrier) = self.pool().carrier_containing(key) {
            return Some(carrier);
        }
        let mut next = self.dc_list.first;
        while next != 0 {
            let carrier = Self::crr_unlinked(next);
            if key >= carrier.start() && key < carrier.start() + carrier.size() {
                return Some(carrier);
            }
            next = carrier.next();
        }
        None
    }
}

/// Port of link_carrier, erl_alloc_util.c, OTP-29.1.1, for any carrier list.
pub(super) fn carrier_list_link(list: &mut CarrierList, crr: CarrierRef) {
    crr.set_next(0);
    if list.last == 0 {
        debug_assert_eq!(list.first, 0);
        list.first = crr.start();
        list.last = crr.start();
        crr.set_prev(0);
    } else {
        let last = AllctrState::crr_unlinked(list.last);
        debug_assert_eq!(last.next(), 0);
        crr.set_prev(list.last);
        last.set_next(crr.start());
        list.last = crr.start();
    }
}

/// Port of unlink_carrier, erl_alloc_util.c, OTP-29.1.1, for any carrier list.
pub(super) fn carrier_list_unlink(list: &mut CarrierList, crr: CarrierRef) {
    if list.first == crr.start() {
        debug_assert_eq!(crr.prev(), 0);
        list.first = crr.next();
    } else {
        AllctrState::crr_unlinked(crr.prev()).set_next(crr.next());
    }
    if list.last == crr.start() {
        debug_assert_eq!(crr.next(), 0);
        list.last = crr.prev();
    } else {
        AllctrState::crr_unlinked(crr.next()).set_prev(crr.prev());
    }
}

/// Port of `relink_carrier`, erts/emulator/beam/erl_alloc_util.c:1238-1253, OTP-29.1.1.
pub(super) fn carrier_list_relink(list: &mut CarrierList, crr: CarrierRef) {
    let next = crr.next();
    if next != 0 {
        let next_crr = AllctrState::crr_unlinked(next);
        if next_crr.prev() != crr.start() {
            next_crr.set_prev(crr.start());
        }
    } else if list.last != crr.start() {
        list.last = crr.start();
    }
    let prev = crr.prev();
    if prev != 0 {
        let prev_crr = AllctrState::crr_unlinked(prev);
        if prev_crr.next() != crr.start() {
            prev_crr.set_next(crr.start());
        }
    } else if list.first != crr.start() {
        list.first = crr.start();
    }
}
