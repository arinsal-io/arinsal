//! Intrusive later-op list: caller-owned nodes, first/last/list_len.
//!
//! Port of erts/emulator/beam/erl_thr_progress.h (`ErtsThrPrgrLaterOp`) and
//! erl_process.c (`enqueue_later_op`, `handle_thr_prgr_later_op`), OTP-29.1.1.
//! Every `unsafe` of the later-op links lives here.

use std::cell::UnsafeCell;
use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};

thread_local! {
    /// Port of erts/emulator/beam/erl_threads.h (`erts_tse_fetch` / `ethr_get_ts_event`).
    static TSE: super::ThreadEvent = super::ThreadEvent::new();
}

/// Port of erts/emulator/beam/erl_threads.h (`erts_tse_fetch`), OTP-29.1.1.
///
/// The thread-local `erts_tse` lives until thread exit (`ethr_get_ts_event`).
pub(crate) fn erts_tse_fetch() -> &'static super::ThreadEvent {
    TSE.with(|event| {
        let p = ptr::from_ref(event);
        // SAFETY: `TSE` is this thread's `erts_tse`; erts keeps that object until the
        // thread is gone, so a `'static` borrow is the fetch's lifetime.
        unsafe { &*p }
    })
}

/// Port of erts/emulator/beam/erl_threads.h (`erts_tse_reset`), OTP-29.1.1.
pub(crate) fn erts_tse_reset(event: &super::ThreadEvent) {
    event.reset();
}

/// Port of erts/emulator/beam/erl_threads.h (`erts_tse_set`), OTP-29.1.1.
pub(crate) fn erts_tse_set(event: &super::ThreadEvent) {
    event.signal();
}

/// Port of erts/emulator/beam/erl_threads.h (`erts_tse_wait`), OTP-29.1.1.
pub(crate) fn erts_tse_wait(event: &super::ThreadEvent) {
    event.wait();
}

/// Port of erts/emulator/beam/erl_threads.h (`erts_tse_return`), OTP-29.1.1: the thread-local
/// event stays with the thread, as `ethr_leave_ts_event` of a fetch from `ethr_get_ts_event`.
pub(crate) fn erts_tse_return(_event: &super::ThreadEvent) {}

/// `intrnl->misc.data.blocker_event` load of a possibly-null tse.
pub(crate) fn blocker_event_load(
    slot: &AtomicPtr<super::ThreadEvent>,
) -> Option<&'static super::ThreadEvent> {
    tse_from_ptr(slot.load(Ordering::Relaxed))
}

/// `erts_atomic_set_nob(&intrnl->misc.data.blocker_event, event)`.
pub(crate) fn blocker_event_store(
    slot: &AtomicPtr<super::ThreadEvent>,
    event: &super::ThreadEvent,
) {
    slot.store(ptr::from_ref(event).cast_mut(), Ordering::Relaxed);
}

/// `erts_atomic_xchg` / read-and-clear of `blocker_event` in `erts_thr_progress_unblock`.
pub(crate) fn blocker_event_take(
    slot: &AtomicPtr<super::ThreadEvent>,
) -> Option<&'static super::ThreadEvent> {
    tse_from_ptr(slot.swap(ptr::null_mut(), Ordering::Relaxed))
}

fn tse_from_ptr(event: *mut super::ThreadEvent) -> Option<&'static super::ThreadEvent> {
    if event.is_null() {
        None
    } else {
        // SAFETY: stored by `blocker_event_store` from `erts_tse_fetch`; live until take.
        Some(unsafe { &*event })
    }
}

/// `esdp->aux_work_data` later-op fields: only the owning scheduler thread mutates them.
///
/// `UnsafeCell` is the erts `awdp` pointer: `&self` on the owning `esdp` yields `&mut` of
/// the inline later-op state.
#[expect(clippy::mut_from_ref)]
pub(crate) fn aux_work_later_mut(
    later: &UnsafeCell<super::AuxWorkLater>,
) -> &mut super::AuxWorkLater {
    // SAFETY: `later` is the inline `ErtsAuxWorkData` cell; the scheduler thread that owns
    // this `esdp` is the only mutator (`enqueue_later_op` asserts `esdp && !dirty`).
    unsafe { &mut *later.get() }
}

/// Shared read of the owning scheduler's later-op list (`later_op_ready`).
pub(crate) fn aux_work_later_ref(later: &UnsafeCell<super::AuxWorkLater>) -> &super::AuxWorkLater {
    // SAFETY: as `aux_work_later_mut`; readers are that same scheduler thread.
    unsafe { &*later.get() }
}

/// Port of erts/emulator/beam/erl_threads.h (`ERTS_THR_INSTRUCTION_BARRIER` /
/// `ETHR_INSTRUCTION_BARRIER`), OTP-29.1.1.
pub(crate) fn instruction_barrier() {
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: `isb sy` is ETHR_INSTRUCTION_BARRIER on aarch64; it only serializes
        // instruction fetch on this thread.
        unsafe {
            core::arch::asm!("isb sy", options(nostack, preserves_flags));
        }
    }
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: `cpuid` with leaf 0 is ETHR_INSTRUCTION_BARRIER on x86_64; it serializes
        // instruction fetch. The intrinsic saves/restores rbx for LLVM.
        // `__cpuid` is a safe wrapper around the instruction; leaf 0 is ETHR_INSTRUCTION_BARRIER.
        let _ = core::arch::x86_64::__cpuid(0);
    }
}

/// A caller-owned later-op node (`ErtsThrPrgrLaterOp`).
///
/// Port of erts/emulator/beam/erl_thr_progress.h (`struct ErtsThrPrgrLaterOp_`), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ErtsThrPrgrLaterOp {
    /// `later`: the thread-progress value this op waits for.
    pub later: u64,
    /// `func`: runs `data` once progress has reached `later`.
    pub func: Option<fn(*mut ())>,
    /// `data`: the argument of `func`, usually the object that owns this node.
    pub data: *mut (),
    /// `next`: intrusive singly-linked list, owned by `ErtsAuxWorkData.later_op`.
    pub next: *mut ErtsThrPrgrLaterOp,
}

impl ErtsThrPrgrLaterOp {
    /// An unlinked node. `enqueue_later_op` fills every field.
    pub const fn new() -> Self {
        Self {
            later: 0,
            func: None,
            data: ptr::null_mut(),
            next: ptr::null_mut(),
        }
    }

    /// Address of this caller-owned node for `enqueue_later_op` (`&lop` in erts).
    pub fn as_list_node(&self) -> *mut Self {
        ptr::from_ref(self).cast_mut()
    }
}

impl Default for ErtsThrPrgrLaterOp {
    fn default() -> Self {
        Self::new()
    }
}

// SAFETY: erts treats the node as a plain C struct. The enqueueing thread owns it until
// `handle_thr_prgr_later_op` unlinks it and calls `func`; `func` may free the object that
// contains the node. The list is touched only by its scheduler.
unsafe impl Send for ErtsThrPrgrLaterOp {}
// SAFETY: as for `Send`: shared reads of an enqueued node are `later`/`func`/`data`/`next`
// while the node sits in a list the owner has not yet run.
unsafe impl Sync for ErtsThrPrgrLaterOp {}

/// `awdp->later_op.{first, last, list_len}`.
///
/// Port of erts/emulator/beam/erl_process.h (`ErtsAuxWorkData.later_op`), OTP-29.1.1.
pub(crate) struct LaterOpList {
    pub(crate) first: *mut ErtsThrPrgrLaterOp,
    pub(crate) last: *mut ErtsThrPrgrLaterOp,
    pub(crate) list_len: usize,
}

impl LaterOpList {
    pub(crate) const fn empty() -> Self {
        Self {
            first: ptr::null_mut(),
            last: ptr::null_mut(),
            list_len: 0,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.first.is_null()
    }
}

impl Default for LaterOpList {
    fn default() -> Self {
        Self::empty()
    }
}

/// Result of draining later operations from `ErtsAuxWorkData`.
pub(crate) enum LaterOpHandle {
    /// The drain reached its limit and more nodes remain.
    More,
    /// The first node waits for a later progress value.
    Waiting,
    /// The list is empty.
    Empty,
}

/// Port of `handle_thr_prgr_later_op` without retaining a Rust borrow across `lop->func`.
/// The C callback may enqueue another operation on this same scheduler's list.
///
/// Port of erts/emulator/beam/erl_process.c:2281-2321 (`handle_thr_prgr_later_op`), OTP-29.1.1:
/// unlink `first` then call `lop->func`; a nested `enqueue_later_op` appends to the live
/// `awdp->later_op` and sets `ERTS_SSI_AUX_WORK_THR_PRGR_LATER_OP` before this function looks
/// at `first` again. Only when `first` is still null after the callback does erts reset
/// `size`/`last` and `unset_aux_work_flags`.
pub(crate) fn handle_thr_prgr_later_op(
    later: &UnsafeCell<super::AuxWorkLater>,
    current: u64,
    minimum: usize,
    cleanup_threshold: usize,
    has_reached_this: fn(u64, u64) -> bool,
    aux_work: &AtomicU32,
    later_op_flag: u32,
) -> LaterOpHandle {
    let later = later.get();
    // SAFETY: the owning scheduler thread is the only mutator of its inline AuxWorkData. The
    // pointer is kept raw across callbacks so an op may enqueue on this list after unlink.
    // `list_len` is the erts node count (`Uint list_len`), not the cleanup-op byte `size`.
    unsafe {
        let limit = (*later).later_op.list.list_len / 8 + minimum;
        for _ in 0..limit {
            let lop = (*later).later_op.list.first;
            if lop.is_null() {
                later_op_list_became_empty(later, cleanup_threshold, aux_work, later_op_flag);
                return LaterOpHandle::Empty;
            }
            let op_later = (*lop).later;
            if !has_reached_this(current, op_later) {
                return LaterOpHandle::Waiting;
            }
            unlink_first(&mut (*later).later_op.list);
            exec(lop);
            if (*later).later_op.list.first.is_null() {
                later_op_list_became_empty(later, cleanup_threshold, aux_work, later_op_flag);
                return LaterOpHandle::Empty;
            }
        }
    }
    LaterOpHandle::More
}

/// Port of erl_process.c:2312-2317: empty list after a later-op callback (or at entry).
fn later_op_list_became_empty(
    later: *mut super::AuxWorkLater,
    cleanup_threshold: usize,
    aux_work: &AtomicU32,
    later_op_flag: u32,
) {
    // SAFETY: the owning scheduler thread is the only mutator; `first` is already null.
    unsafe {
        (*later).later_op.size = cleanup_threshold;
        (*later).later_op.list.last = ptr::null_mut();
    }
    aux_work.fetch_and(!later_op_flag, Ordering::AcqRel);
}

/// Reset `current_thr_prgr` in the scheduler-owned `ErtsAuxWorkData`.
pub(crate) fn aux_work_later_current_reset(later: &UnsafeCell<super::AuxWorkLater>) {
    // SAFETY: only the scheduler that owns this inline AuxWorkData resets its cached value.
    unsafe { (*later.get()).current_thr_prgr = super::VAL_WAITING }
}

/// Read and cache `current_thr_prgr` in the scheduler-owned `ErtsAuxWorkData`.
pub(crate) fn aux_work_later_current(later: &UnsafeCell<super::AuxWorkLater>, current: u64) -> u64 {
    // SAFETY: only the scheduler that owns this inline AuxWorkData accesses its cached value.
    unsafe {
        let later = &mut *later.get();
        if later.current_thr_prgr == super::VAL_WAITING {
            later.current_thr_prgr = current;
        }
        later.current_thr_prgr
    }
}

/// Port of erts/emulator/beam/erl_process.c (`enqueue_later_op` list linking), OTP-29.1.1.
pub(crate) fn enqueue(
    list: &mut LaterOpList,
    later: u64,
    func: fn(*mut ()),
    data: *mut (),
    lop: &mut ErtsThrPrgrLaterOp,
) {
    lop.func = Some(func);
    lop.data = data;
    lop.later = later;
    lop.next = ptr::null_mut();
    let lop = ptr::from_mut(lop);
    // erts `enqueue_later_op` of a node still in this list writes `last->next = lop` after
    // `lop->next = NULL`. When that node is already `last`, the list becomes a self-loop and
    // `handle_thr_prgr_later_op` unlinks past `list_len` (`list_len -= 1` overflow).
    debug_assert!(
        list.first != lop && list.last != lop,
        "enqueue_later_op of a node still in this list"
    );
    if list.last.is_null() {
        list.first = lop;
    } else {
        // SAFETY: `last` is a live caller-owned node still in this list.
        unsafe { (*list.last).next = lop };
    }
    list.last = lop;
    list.list_len += 1;
}

/// `lop->data` of a later-op callback in tests (`parent`/`child` state).
#[cfg(test)]
pub(crate) fn later_data_mut<'a, T>(data: *mut ()) -> &'a mut T {
    debug_assert!(!data.is_null());
    // SAFETY: `data` is the object the test stored as `later_data` and keeps alive until
    // every later op of that test has run.
    unsafe { &mut *data.cast() }
}

/// `awdp` pointer a later-op callback uses to nest `enqueue_later_op`.
#[cfg(test)]
pub(crate) fn aux_work_from_ptr(
    awdp: *mut super::AuxWorkLater,
) -> &'static mut super::AuxWorkLater {
    debug_assert!(!awdp.is_null());
    // SAFETY: `awdp` is the `UnsafeCell` the test thread owns for the drain; erts
    // `enqueue_later_op` from `lop->func` mutates the same `ErtsAuxWorkData`.
    unsafe { &mut *awdp }
}

/// `ThrProgress` pointer stored next to a test later-op node.
#[cfg(test)]
pub(crate) fn progress_from_ptr(
    progress: *const super::ThrProgress,
) -> &'static super::ThrProgress {
    debug_assert!(!progress.is_null());
    // SAFETY: `progress` is the `Arc` the test thread holds until unregister.
    unsafe { &*progress }
}

/// Walk `first`/`next` and check it against `list_len`/`last` (tprof-like drain invariant).
#[cfg(test)]
pub(crate) fn list_len_matches_chain(list: &LaterOpList) -> bool {
    let mut n = 0usize;
    let mut p = list.first;
    let mut last = ptr::null_mut();
    while !p.is_null() {
        n = n.saturating_add(1);
        last = p;
        // SAFETY: `p` is a live node in this list; stop if a cycle would overflow the count.
        p = unsafe { (*p).next };
        if n > list.list_len.saturating_add(1) {
            return false;
        }
    }
    n == list.list_len && last == list.last
}

/// The `later` of `first`, if any (`handle_thr_prgr_later_op` / `later_op_ready`).
pub(crate) fn first_later(list: &LaterOpList) -> Option<u64> {
    if list.first.is_null() {
        return None;
    }
    // SAFETY: `first` is a live node in this list.
    Some(unsafe { (*list.first).later })
}

/// Port of the `awdp->later_op.first = lop->next` unlink in `handle_thr_prgr_later_op`.
fn unlink_first(list: &mut LaterOpList) -> *mut ErtsThrPrgrLaterOp {
    debug_assert!(!list.first.is_null());
    let lop = list.first;
    // SAFETY: `first` is a live node; `next` is either null or the next live node.
    unsafe {
        list.first = (*lop).next;
        if list.first.is_null() {
            list.last = ptr::null_mut();
        }
        list.list_len -= 1;
    }
    lop
}

/// Load `func`/`data` then call, so `func` may free the node (erts `lop->func(lop->data)`).
fn exec(lop: *mut ErtsThrPrgrLaterOp) {
    debug_assert!(!lop.is_null());
    // SAFETY: `lop` was just unlinked and is still the live caller-owned node. `func` and
    // `data` are copied before the call; `func` may free the object that contains `lop`.
    unsafe {
        let func = (*lop).func;
        let data = (*lop).data;
        func.expect("enqueue_later_op filled func")(data);
    }
}

/// Arguments of `enqueue_later_op` moved to a normal scheduler via
/// `erts_schedule_misc_aux_work` (erl_process.c: dirty / non-scheduler callers).
#[derive(Debug)]
pub(crate) struct LaterOpArgs {
    pub func: fn(*mut ()),
    pub data: *mut (),
    pub lop: *mut ErtsThrPrgrLaterOp,
    pub size: Option<usize>,
}

// SAFETY: the pointers are the same caller-owned node and `data` erts passes through
// `erts_schedule_misc_aux_work` onto a normal scheduler, which then enqueues them.
unsafe impl Send for LaterOpArgs {}

impl LaterOpArgs {
    /// Link this deferred node into the scheduler's later-op list (`enqueue_later_op`).
    pub(crate) fn enqueue(self, list: &mut LaterOpList, later: u64) {
        debug_assert!(!self.lop.is_null());
        // SAFETY: `lop` is the live caller-owned node stored when this `LaterOpArgs` was built.
        enqueue(list, later, self.func, self.data, unsafe { &mut *self.lop });
    }
}
