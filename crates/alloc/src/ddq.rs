//! The delayed-dealloc queue of an allocator instance, over the freed blocks themselves.
//!
//! Port of `ddq_enqueue`, `ddq_managed_thread_enqueue`, `ddq_dequeue`, `ddq_check_incoming`,
//! `check_insert_marker` and `init_dd_queue` in erts/emulator/beam/erl_alloc_util.c, OTP-29.1.1.
//! A block another thread frees becomes a node of the owner's queue: word 0 is the atomic `next`
//! link, word 1 is [`DdBlock`]'s `type`/`flags` word. Producers append with one CAS on the last
//! node; the owner reads the queue only up to `unref_end`, which moves forward once no producer
//! can still hold a pointer to a node before it (the unmanaged-thread reference counters
//! `um_refc` and thread progress for managed threads).
//!
//! This is the module that owns the raw memory access of the queue, so callers stay safe: a
//! node is named by the payload address of a block the caller owns and has just freed.

use crate::typed::ErtsAlcType;
use arinsal_thr_progress::{
    current_value, erts_thr_progress_cmp, has_reached_value, is_managed_thread, later_value,
    mb_after_write,
};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering, fence};

const NULL: usize = 0;

/// `ErtsAllctrDDBlock_t`: the first two words of a queued block's payload.
#[repr(C)]
struct DdBlock {
    next: AtomicUsize,
    allocation_type: ErtsAlcType,
    flags: u32,
}

/// The enqueue side of the queue (`ErtsDDTail_t`), written by every thread that frees a block of
/// the instance.
#[repr(C)]
pub(crate) struct ErtsDDTail {
    marker: DdBlock,
    last: AtomicUsize,
    um_refc: [AtomicUsize; 2],
    um_refc_ix: AtomicU32,
}

/// `ErtsAllctrDDQueue_t.tail`: the `data`/`align__` union that pads [`ErtsDDTail`] to whole
/// cache lines, so the owner-only head that follows it in `Allctr_t` starts on the next line
/// once `Allctr_t` itself sits at a cache-line aligned address. Size-only padding: the type is
/// word aligned, as `Allctr_t` is when `erts_alc_test` places it in a plain `erts_alloc` block.
// Port of erts/emulator/beam/erl_alloc_util.h (ErtsAllctrDDQueue_t.tail), OTP-29.1.1.
#[repr(C)]
pub(crate) struct DdTail {
    data: ErtsDDTail,
    align__: [u8; DD_TAIL_PAD],
}

/// `ERTS_ALC_CACHE_LINE_ALIGN_SIZE(sizeof(ErtsDDTail_t)) - sizeof(ErtsDDTail_t)`.
const DD_TAIL_PAD: usize =
    crate::typed::erts_alc_cache_line_align_size(size_of::<ErtsDDTail>()) - size_of::<ErtsDDTail>();

const _: () = assert!(size_of::<DdTail>().is_multiple_of(crate::typed::ERTS_CACHE_LINE_SIZE));

impl std::ops::Deref for DdTail {
    type Target = ErtsDDTail;

    #[inline(always)]
    fn deref(&self) -> &ErtsDDTail {
        &self.data
    }
}

impl DdTail {
    pub(crate) fn new() -> Self {
        Self {
            data: ErtsDDTail::new(),
            align__: [0; DD_TAIL_PAD],
        }
    }
}

/// The dequeue side (`ErtsAllctrDDQueue_t.head`), owned by whoever holds the instance.
///
/// The default value is the zeroed head of an `Allctr_t` before `init_dd_queue`.
#[derive(Default)]
pub(crate) struct DdHead {
    first: usize,
    unref_end: usize,
    next_thr_progress: u64,
    next_thr_progress_reached: bool,
    next_um_refc_ix: usize,
    next_unref_end: usize,
    used_marker: bool,
}

/// What a pass over the queue found out, for the owner's aux work.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DdStatus {
    /// A block waits behind the limit of the pass (`need_more_work`).
    pub more_work: bool,
    /// Deferred frees need another pass after thread progress (`need_thr_progress`).
    pub need_thr_progress: bool,
    /// Earliest pending queue or carrier epoch (`thr_prgr_p`).
    pub earliest_thr_progress: Option<u64>,
}

impl DdStatus {
    // Port of erl_alloc_util.c (store_earliest_thr_prgr), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn store_earliest_thr_prgr(&mut self, value: u64) {
        if self
            .earliest_thr_progress
            .is_none_or(|prev| erts_thr_progress_cmp(value, prev).is_lt())
        {
            self.earliest_thr_progress = Some(value);
        }
    }
}

impl ErtsDDTail {
    fn new() -> Self {
        Self {
            marker: DdBlock {
                next: AtomicUsize::new(NULL),
                allocation_type: ErtsAlcType::UNDEF,
                flags: 0,
            },
            last: AtomicUsize::new(NULL),
            um_refc: [AtomicUsize::new(0), AtomicUsize::new(0)],
            um_refc_ix: AtomicU32::new(0),
        }
    }

    /// Port of `init_dd_queue` (tail half): the queue holds only its marker. The tail must not
    /// move afterwards, as the marker's address is the queue's empty value.
    pub(crate) fn init(&self) {
        self.last.store(self.marker_address(), Ordering::Relaxed);
    }

    fn marker_address(&self) -> usize {
        std::ptr::addr_of!(self.marker) as usize
    }

    /// Whether the owner has anything to look at: the negation of the early exit of
    /// `ddq_check_incoming` ("nothing more to do") plus blocks it can dequeue.
    #[inline(always)]
    pub(crate) fn pending(&self, head: &DdHead) -> bool {
        let marker = self.marker_address();
        head.first != head.unref_end
            || self.last.load(Ordering::Relaxed) != marker
            || head.first != marker
    }

    /// Port of `ddq_enqueue`: appends the block whose payload starts at `node`, which the caller
    /// owns and just freed, and returns whether it went to the end of the queue (then the
    /// caller notifies the owner). The caller has already set the type and flags of an
    /// ordinary block.
    #[inline(always)]
    pub(crate) fn enqueue(&self, node: usize, cinit: usize) -> bool {
        debug_assert!(node.is_multiple_of(std::mem::align_of::<DdBlock>()));
        let managed = is_managed_thread();
        let mut um_refc_ix = 0;
        if !managed {
            um_refc_ix = self.um_refc_ix.load(Ordering::Acquire) as usize;
            loop {
                self.um_refc[um_refc_ix].fetch_add(1, Ordering::Acquire);
                // The owner sees this count, or the walk below starts behind its `unref_end`.
                mb_after_write();
                let current = self.um_refc_ix.load(Ordering::Acquire) as usize;
                if current == um_refc_ix {
                    break;
                }
                self.um_refc[um_refc_ix].fetch_sub(1, Ordering::Release);
                um_refc_ix = current;
            }
        }
        // SAFETY: `node` is the payload of a block this caller owns (its contract), at least
        // `sizeof(ErtsAllctrDDBlock_t)` long and word aligned.
        let last_elem = unsafe { self.managed_thread_enqueue(node, cinit) };
        if !managed {
            self.um_refc[um_refc_ix].fetch_sub(1, Ordering::Release);
        }
        last_elem
    }

    /// Port of `ddq_managed_thread_enqueue`.
    ///
    /// # Safety
    ///
    /// `this` is the exclusively owned payload of a block of at least
    /// `sizeof(ErtsAllctrDDBlock_t)`, and every
    /// node reachable from `last` is either the marker or a queued block that stays allocated
    /// until the owner dequeues it past `unref_end`, which cannot happen while the calling
    /// thread is counted in `um_refc` or has not passed a thread progress point.
    #[allow(unsafe_code)]
    #[inline(always)]
    unsafe fn managed_thread_enqueue(&self, this: usize, cinit: usize) -> bool {
        // SAFETY: see the function contract.
        let next = unsafe { node_next(this) };
        next.store(NULL, Ordering::Relaxed);
        // Enqueue at end of list...
        let mut enq = self.last.load(Ordering::Relaxed);
        // SAFETY: `enq` was `last`, so it is the marker or a node not yet released (see above).
        let first_try = unsafe { node_next(enq) }.compare_exchange(
            NULL,
            this,
            Ordering::Release,
            Ordering::Relaxed,
        );
        let mut itmp = match first_try {
            Ok(_) => {
                // We are required to move last pointer.
                self.last.store(this, Ordering::Release);
                return true;
            }
            Err(itmp) => itmp,
        };
        // We *need* to insert the element somewhere in between the last element we read
        // earlier and the actual last element.
        let mut i = cinit;
        loop {
            next.store(itmp, Ordering::Relaxed);
            // SAFETY: `enq` is a node reached from `last` through `next` links (see above).
            let itmp2 = match unsafe { node_next(enq) }.compare_exchange(
                itmp,
                this,
                Ordering::Release,
                Ordering::Relaxed,
            ) {
                Ok(_) => return false, // inserted this
                Err(itmp2) => itmp2,
            };
            if i & 1 == 0 {
                itmp = itmp2;
            } else {
                enq = itmp2;
                // SAFETY: as above, `itmp2` was linked from a live node.
                itmp = unsafe { node_next(enq) }.load(Ordering::Acquire);
                debug_assert_ne!(itmp, NULL);
            }
            i = i.wrapping_add(1);
        }
    }
}

/// Port of `init_dd_queue` (erl_alloc_util.c), OTP-29.1.1: both halves of `allctr->dd.q`, once
/// the `Allctr_t` is in place.
pub(crate) fn init_dd_queue(tail: &DdTail, head: &mut DdHead) {
    tail.init();
    *head = DdHead::new(tail);
}

impl DdHead {
    /// Port of `init_dd_queue` (head half) for the queue whose tail is `tail`.
    fn new(tail: &DdTail) -> Self {
        let marker = tail.marker_address();
        Self {
            first: marker,
            unref_end: marker,
            next_thr_progress: current_value(),
            next_thr_progress_reached: true,
            next_um_refc_ix: 1,
            next_unref_end: marker,
            used_marker: true,
        }
    }

    /// Whether blocks wait before `unref_end` (`ddq->head.first != ddq->head.unref_end`).
    #[inline(always)]
    pub(crate) fn has_dequeueable(&self) -> bool {
        self.first != self.unref_end
    }

    /// Port of `ddq_dequeue`: the payload address of the next block that no producer can still
    /// reach, or `None`.
    #[allow(unsafe_code)]
    #[inline(always)]
    pub(crate) fn dequeue(&mut self, tail: &DdTail) -> Option<usize> {
        if self.first == self.unref_end {
            return None;
        }
        let mut blk = self.first;
        if blk == tail.marker_address() {
            debug_assert!(self.used_marker);
            self.used_marker = false;
            // SAFETY: the marker lives as long as the tail.
            blk = unsafe { node_next(blk) }.load(Ordering::Relaxed);
            if blk == self.unref_end {
                self.first = blk;
                return None;
            }
        }
        // SAFETY: `blk` precedes `unref_end`, so no producer holds it (the owner's side of the
        // protocol of `managed_thread_enqueue`) and its link was published before `unref_end`
        // moved past it.
        self.first = unsafe { node_next(blk) }.load(Ordering::Relaxed);
        debug_assert_ne!(self.first, NULL);
        Some(blk)
    }

    /// Port of `ddq_check_incoming`: moves `unref_end` forward when the producers that could
    /// reference the nodes before it are gone. Returns whether blocks still wait for thread
    /// progress (the `need_thr_progress` result).
    #[inline(always)]
    pub(crate) fn check_incoming(&mut self, tail: &DdTail) -> bool {
        let marker = tail.marker_address();
        let ilast = tail.last.load(Ordering::Relaxed);
        if ilast == marker && self.first == marker {
            // Nothing more to do...
            return false;
        }
        self.check_incoming_nonempty(tail, ilast)
    }

    #[inline(never)]
    fn check_incoming_nonempty(&mut self, tail: &DdTail, mut ilast: usize) -> bool {
        if self.next_thr_progress_reached || has_reached_value(self.next_thr_progress) {
            self.next_thr_progress_reached = true;
            let um_refc_ix = self.next_um_refc_ix;
            if tail.um_refc[um_refc_ix].load(Ordering::Relaxed) == 0 {
                // Move unreferenced end pointer forward...
                fence(Ordering::Acquire);
                self.unref_end = self.next_unref_end;
                ilast = self.check_insert_marker(tail, ilast);
                if self.unref_end != ilast {
                    self.next_unref_end = ilast;
                    self.next_thr_progress = later_value();
                    tail.um_refc_ix.store(um_refc_ix as u32, Ordering::Release);
                    self.next_um_refc_ix = if um_refc_ix == 0 { 1 } else { 0 };
                    self.next_thr_progress_reached = false;
                }
            }
        }
        true
    }

    // Port of erl_alloc_util.c (store_earliest_thr_prgr), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn store_earliest_thr_prgr(&self, status: &mut DdStatus) {
        status.need_thr_progress = true;
        if !self.next_thr_progress_reached {
            status.store_earliest_thr_prgr(self.next_thr_progress);
        }
    }

    /// Whether another pass can move the safety boundary without waiting for more scheduler
    /// progress or an unmanaged producer to leave the queue.
    pub(crate) fn can_advance(&self, tail: &DdTail) -> bool {
        (self.next_thr_progress_reached || has_reached_value(self.next_thr_progress))
            && tail.um_refc[self.next_um_refc_ix].load(Ordering::Acquire) == 0
    }

    /// Port of `check_insert_marker`.
    #[allow(unsafe_code)]
    fn check_insert_marker(&mut self, tail: &DdTail, ilast: usize) -> usize {
        if !self.used_marker && self.unref_end == ilast {
            tail.marker.next.store(NULL, Ordering::Relaxed);
            // SAFETY: `ilast` is the node `unref_end` points at, which the owner has not
            // released, or the marker.
            let appended = unsafe { node_next(ilast) }.compare_exchange(
                NULL,
                tail.marker_address(),
                Ordering::Release,
                Ordering::Relaxed,
            );
            if appended.is_ok() {
                self.used_marker = true;
                tail.last.store(tail.marker_address(), Ordering::Release);
                return tail.marker_address();
            }
        }
        ilast
    }
}

/// Writes the packed allocation type and flags of a block before queue publication.
// Port of erts/emulator/beam/erl_alloc_util.c (enqueue_dealloc_other_instance,
// handle_delayed_fix_dealloc, dealloc_block), OTP-29.1.1.
#[inline(always)]
pub(crate) fn set_node_info(node: usize, allocation_type: ErtsAlcType, flags: u32) {
    let block = node as *mut DdBlock;
    // SAFETY: the caller exclusively owns this live, word-aligned payload of at least
    // `sizeof(ErtsAllctrDDBlock_t)` until enqueue publishes it. The pointer is also used for
    // redirections
    // after dequeue has returned exclusive ownership.
    unsafe {
        (*block).allocation_type = allocation_type;
        (*block).flags = flags;
    }
}

/// Reads the type and flags from a block dequeued past the thread-progress barrier.
// Port of erts/emulator/beam/erl_alloc_util.c (handle_delayed_dealloc), OTP-29.1.1.
#[inline(always)]
#[allow(unsafe_code)]
pub(crate) fn node_info(node: usize) -> (ErtsAlcType, u32) {
    let block = node as *const DdBlock;
    // SAFETY: the owner dequeued a block with initialized metadata and a word-aligned
    // payload of at least `sizeof(ErtsAllctrDDBlock_t)`. Homecoming nodes are identified before
    // this call.
    unsafe { ((*block).allocation_type, (*block).flags) }
}

/// # Safety
///
/// `node` is the marker of a live tail or the word-aligned payload of a block of at least
/// `sizeof(ErtsAllctrDDBlock_t)` that stays allocated for the duration of the returned reference.
#[allow(unsafe_code)]
unsafe fn node_next<'a>(node: usize) -> &'a AtomicUsize {
    // SAFETY: see the function contract. Only the atomic link is shared with producers.
    unsafe { &*std::ptr::addr_of!((*(node as *const DdBlock)).next) }
}
