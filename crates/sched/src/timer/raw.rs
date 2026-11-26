// Port of erts/emulator/beam/erl_hl_timer.c (`proc_btm_rbt_*`), OTP-29.1.1.
//! Raw intrusive process BIF-timer tree nodes.
//!
//! Port of erts/emulator/beam/erl_hl_timer.c (`proc_btm_rbt_*`), OTP-29.1.1. Each node is
//! embedded in its timer allocation and linked into the receiving process under its BTM lock.
//! A timer allocation remains live until its wheel and process-tree references are released.

use std::cell::Cell;
use std::cell::UnsafeCell;
use std::marker::PhantomPinned;
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering, fence};

use parking_lot::Mutex;

use arinsal_alloc::sspa::SspaPool;
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType, fix_alloc_payload_at, fix_free_payload_at};

use crate::thr_progress::ErtsThrPrgrLaterOp;
use crate::{
    ErasedProcRef, ErtsSchedulerData, ProcBtm, ProcRef, Scheduler, SignalMessage, Task,
    thr_progress::{ManagedThread, ThrProgress},
    twheel::TWheelTimer,
};

use super::TimerPayload;
use super::cq::{CanceledQueueHead, CanceledTimerQueue};

// Port of erts/emulator/beam/erl_hl_timer.c:98-108 (ERTS_TMR_ROFLG_*), OTP-29.1.1: the low
// bits of `roflgs` are the id of the scheduler whose service owns the timer.
const ERTS_TMR_ROFLG_HLT: u32 = 1 << 11;
const ERTS_TMR_ROFLG_BIF_TMR: u32 = 1 << 12;
const ERTS_TMR_ROFLG_PRE_ALC: u32 = 1 << 13;
const ERTS_TMR_ROFLG_PROC: u32 = 1 << 15;
const ERTS_TMR_ROFLG_PORT: u32 = 1 << 16;
const ERTS_TMR_ROFLG_CALLBACK: u32 = 1 << 17;
const ERTS_TMR_ROFLG_SID_MASK: u32 = ERTS_TMR_ROFLG_HLT - 1;

const BIF_TIMER_PREALC_SZ: usize = 100;

/// `bif_timer_pre`: the scheduler-preferred pool of short BIF timers.
// Port of erts/emulator/beam/erl_hl_timer.c (ERTS_SCHED_PREF_PALLOC_IMPL(bif_timer_pre,
// ErtsBifTimer, BIF_TIMER_PREALC_SZ)), OTP-29.1.1.
static BIF_TIMER_PRE: OnceLock<SspaPool> = OnceLock::new();

// Port of erts/emulator/beam/erl_hl_timer.c (erts_hl_timer_init: init_bif_timer_pre_alloc) and
// erl_alloc.h (ERTS_PRE_ALLOC_SIZE), OTP-29.1.1.
pub(super) fn init_bif_timer_pre_alloc<M: SignalMessage>(schedulers: usize) {
    // Pool blocks are 8-byte aligned.
    const { assert!(std::mem::align_of::<Entry<M>>() <= 8) };
    let size = if cfg!(debug_assertions) {
        BIF_TIMER_PREALC_SZ / 10 + 10
    } else {
        BIF_TIMER_PREALC_SZ
    };
    let pool = SspaPool::new(std::mem::size_of::<Entry<M>>(), size, schedulers)
        .expect("erts_hl_timer_init runs after erts_thr_progress_init");
    assert!(
        BIF_TIMER_PRE.set(pool).is_ok(),
        "erts_hl_timer_init runs once"
    );
}

// Port of erts/emulator/beam/erl_alloc.h (ERTS_SCHED_PREF_PRE_ALLOC_IMPL: NAME##_alloc, NULL
// off a normal scheduler), OTP-29.1.1.
fn bif_timer_pre_alloc(bytes: usize) -> Option<NonNull<u8>> {
    let (ix, scheduler) = arinsal_alloc::instances::thread_alloc_ix_and_scheduler();
    let pool = BIF_TIMER_PRE
        .get()
        .filter(|pool| scheduler && ix != 0 && bytes <= pool.block_size())?;
    pool.alloc(ix - 1)
}

// Port of erts/emulator/beam/erl_alloc.h (ERTS_SCHED_PREF_PRE_ALLOC_IMPL: NAME##_free),
// OTP-29.1.1.
fn bif_timer_pre_free(block: NonNull<u8>) -> bool {
    let (ix, scheduler) = arinsal_alloc::instances::thread_alloc_ix_and_scheduler();
    let cix = if scheduler { ix as isize - 1 } else { -1 };
    BIF_TIMER_PRE
        .get()
        .is_some_and(|pool| pool.free(cix, block))
}

// Port of erts/emulator/beam/erl_hl_timer.c (ERTS_HLT_PFLG_RED,
// ERTS_HLT_PFLG_SAME_TIME, ERTS_HLT_PFIELD_NOT_IN_TABLE), OTP-29.1.1.
pub(super) const TIME_RBT_RED: usize = 1;
pub(super) const TIME_RBT_SAME_TIME: usize = 2;
pub(super) const TIME_RBT_FLAGS: usize = TIME_RBT_RED | TIME_RBT_SAME_TIME;
pub(super) const TIME_RBT_NOT_IN_TABLE: usize = usize::MAX;

#[repr(C)]
union TimerData {
    arg: usize,
    next: *mut (),
}

#[repr(C)]
union TimerReceiver {
    proc: *mut (),
    port: *mut (),
    name: u64,
    callback: Option<unsafe extern "Rust" fn(*mut ())>,
}

/// The `ErtsTmrHead` prefix shared by wheel and high-level timers.
#[repr(C)]
pub(super) struct TimerHead {
    roflgs: Cell<u32>,
    refc: AtomicU32,
    u: TimerData,
    receiver: TimerReceiver,
}

impl TimerHead {
    pub(super) fn new() -> Self {
        Self {
            roflgs: Cell::new(0),
            refc: AtomicU32::new(0),
            u: TimerData { arg: 0 },
            receiver: TimerReceiver {
                port: std::ptr::null_mut(),
            },
        }
    }

    fn set_port(&mut self, port: *mut (), epoch: u64) {
        debug_assert!(self.roflgs.get() & ERTS_TMR_ROFLG_PORT != 0);
        self.u = TimerData {
            arg: epoch as usize,
        };
        self.receiver = TimerReceiver { port };
    }

    fn take_port(&self, owner: &mut Option<Arc<dyn crate::RunPort>>) -> Option<PortTimerReceiver> {
        if self.roflgs.get() & ERTS_TMR_ROFLG_PORT == 0 {
            return None;
        }
        // `roflgs` is read-only once the timer is created: the retained owner is what a taken
        // receiver gives up.
        let owner = owner.take()?;
        // SAFETY: `set_port` initializes the active union members before publishing the flag;
        // this scheduler thread owns the timer entry while taking the receiver.
        let port = unsafe { self.receiver.port };
        // SAFETY: `set_port` initialized `arg` for every port timer.
        let epoch = unsafe { self.u.arg as u64 };
        Some(PortTimerReceiver::from_head_parts(port, epoch, owner))
    }

    fn clear_port(&self, owner: &mut Option<Arc<dyn crate::RunPort>>) {
        *owner = None;
    }

    fn set_reference_count(&self, references: u32) {
        self.refc.store(references, Ordering::Relaxed);
    }

    fn retain_reference(&self) {
        self.refc.fetch_add(1, Ordering::Relaxed);
    }

    fn release_reference(&self) -> bool {
        let previous = self.refc.fetch_sub(1, Ordering::Release);
        assert!(previous > 0, "timer reference underflow");
        if previous == 1 {
            fence(Ordering::Acquire);
            true
        } else {
            false
        }
    }

    fn references(&self) -> u32 {
        self.refc.load(Ordering::Acquire)
    }

    fn queue_next(&self) -> &AtomicPtr<()> {
        // SAFETY: `u.next` is pointer-aligned, and queue access is atomic while the timer is
        // linked. A timer's non-queue `u` member is never read or written during that interval.
        unsafe { AtomicPtr::from_ptr(std::ptr::addr_of!(self.u.next).cast_mut()) }
    }
}

/// The `Port *` receiver of an OTP port timer, retained through the owning run-queue port.
pub struct PortTimerReceiver {
    port: NonNull<()>,
    epoch: u64,
    owner: Arc<dyn crate::RunPort>,
}

// SAFETY: the owner keeps the pointed-to port allocation alive; the timeout callback is
// serialized by that port's task queue and may run on any scheduler.
unsafe impl Send for PortTimerReceiver {}

impl PortTimerReceiver {
    /// Build an OTP-shaped port timer receiver.
    ///
    /// # Safety
    /// `port` must point to the port represented by `owner` and remain valid while `owner` is
    /// held. `erts_port_timeout_proc` must accept this port header and `epoch`.
    pub unsafe fn new(port: *mut (), epoch: u64, owner: Arc<dyn crate::RunPort>) -> Self {
        Self {
            port: NonNull::new(port).expect("a port timer has a port receiver"),
            epoch,
            owner,
        }
    }

    fn into_parts(self) -> (NonNull<()>, u64, Arc<dyn crate::RunPort>) {
        (self.port, self.epoch, self.owner)
    }

    fn from_head_parts(port: *mut (), epoch: u64, owner: Arc<dyn crate::RunPort>) -> Self {
        Self {
            port: NonNull::new(port).expect("a port timer head has a receiver"),
            epoch,
            owner,
        }
    }

    /// `port_timeout_common(port, tmr)`: `true` when the timeout won `prt->common.timer`, so
    /// the handle's reference is the timeout's to drop.
    // Port of erts/emulator/beam/erl_hl_timer.c (port_timeout_common), OTP-29.1.1.
    pub(crate) fn timeout(self, tmr: u64) -> bool {
        unsafe extern "Rust" {
            fn erts_port_timeout_proc(port: *mut (), epoch: u64, tmr: u64) -> bool;
        }

        // SAFETY: construction requires the exact live port header and the retained owner keeps
        // it alive through the callback. OTP's port_timeout_proc schedules its timeout task.
        let won = unsafe { erts_port_timeout_proc(self.port.as_ptr(), self.epoch, tmr) };
        drop(self.owner);
        won
    }
}

/// Accesses the timer service embedded in its scheduler data.
///
/// Port of erts/emulator/beam/erl_process.h (`ErtsSchedulerData.timer_wheel`), OTP-29.1.1.
/// The scheduler thread is the sole owner. Timer callbacks that create a timer reach the
/// wheel through [`TimerWalk`] instead of acquiring this pointer again.
pub(crate) fn with_scheduler_timer_service<M: SignalMessage, R>(
    service: &crate::TimerService<M>,
    f: impl FnOnce(&mut crate::Wheel<M>) -> R,
) -> R {
    let wheel_ptr = service.wheel.get();
    // SAFETY: only the scheduler owning this timer service accesses its wheel. Cross-scheduler
    // cancellation accesses the separate atomic CQ links and never the wheel.
    f(unsafe { &mut *wheel_ptr })
}

impl<T: Task> Scheduler<T> {
    /// Visits active BIF timer messages while all other managed threads are blocked.
    // Port of erts/emulator/beam/erl_hl_timer.c (erts_debug_bif_timer_foreach), OTP-29.1.1.
    pub fn erts_debug_bif_timer_foreach<R>(&self, f: impl Fn(&T::Message) -> R) -> Vec<R> {
        let mut results = Vec::new();
        self.with_thread_progress_blocked(|| {
            for slot in &self.inner.scheduler_data {
                let esdp = slot.load(Ordering::Acquire);
                // SAFETY: the scheduler keeps its published data alive and has stopped
                // mutating its service for the duration of the thread progress block.
                let esdp = unsafe { esdp.as_ref() };
                if let Some(service) = esdp.and_then(|esdp| esdp.timer_wheel.as_ref()) {
                    // SAFETY: every writer of the wheel and of BIF timer messages is either
                    // this scheduler or a scheduler stopped by the thread progress block.
                    let wheel = unsafe { &*service.wheel.get() };
                    results.extend(wheel.bif_timer_messages().into_iter().map(&f));
                }
            }
        });
        results
    }
}

/// The wheel `erts_bump_timers` is walking on this scheduler, for a timeout callback that
/// creates a timer (`erts_start_timer_callback` from `tw_callback_timeout`): erts reaches
/// `esdp->timer_wheel` again, here the walk lends its exclusive borrow for the callback.
// Port of erts/emulator/beam/time.c:784 (erts_bump_timers: a timeout may set timers on the
// wheel being bumped) and erl_hl_timer.c:877 (create_tw_timer on esdp->timer_wheel),
// OTP-29.1.1.
pub(crate) struct TimerWalk<M: SignalMessage> {
    wheel: Cell<Option<LentWheel<M>>>,
}

/// `esdp->timer_wheel` split as the walk holds it: the wheel and the service data.
type LentWheel<M> = (
    NonNull<crate::twheel::TimerWheel>,
    NonNull<super::WheelData<M>>,
);

impl<M: SignalMessage> TimerWalk<M> {
    pub(crate) const fn new() -> Self {
        Self {
            wheel: Cell::new(None),
        }
    }

    /// Runs one timeout with the walk's wheel lent to it.
    pub(crate) fn enter<R>(
        &self,
        tw: &mut crate::twheel::TimerWheel,
        data: &mut super::WheelData<M>,
        timeout: impl FnOnce() -> R,
    ) -> R {
        let previous = self
            .wheel
            .replace(Some((NonNull::from(tw), NonNull::from(data))));
        let result = timeout();
        self.wheel.set(previous);
        result
    }

    /// The wheel lent by the walk in progress; `None` outside a walk.
    pub(crate) fn with<R>(
        &self,
        f: impl FnOnce(&mut crate::twheel::TimerWheel, &mut super::WheelData<M>) -> R,
    ) -> Option<R> {
        let (mut tw, mut data) = self.wheel.take()?;
        // SAFETY: `enter` derived both pointers from the walk's live exclusive borrows, which
        // the walk does not use until `timeout` returns; the cell is per scheduler thread, and
        // taking the pointers out keeps a nested access from making a second borrow.
        let (wheel, service) = unsafe { (tw.as_mut(), data.as_mut()) };
        let result = f(wheel, service);
        self.wheel.set(Some((tw, data)));
        Some(result)
    }
}

// TimerRef's Arinsal marker travels with the scheduler word while the tree key is `refn[3]`.
const REF_KEY_FLAG: u32 = 1 << 31;
const BIF_TIMER_ACTIVE: u32 = 0;
const BIF_TIMER_CANCELED: u32 = 1;
const BIF_TIMER_TIMED_OUT: u32 = 2;
const BTM_NOT_IN_TREE: usize = usize::MAX;

/// The receiving process retained by one BIF timer allocation and its BTM lock.
pub(crate) struct BifTimerOwner<M: SignalMessage> {
    btm: NonNull<Mutex<ProcBtm<M>>>,
    state: NonNull<AtomicU32>,
    _process: ErasedProcRef,
}

// SAFETY: `_process` retains the process allocation, and `btm` is only dereferenced to acquire
// the process's BTM mutex. The mutex serializes every access to `ProcBtm`.
unsafe impl<M: SignalMessage> Send for BifTimerOwner<M> {}
// SAFETY: shared access only reads process state and acquires its BTM mutex.
unsafe impl<M: SignalMessage> Sync for BifTimerOwner<M> {}

impl<M: SignalMessage> BifTimerOwner<M> {
    pub(crate) fn from_process<T: Task<Message = M>>(process: ProcRef<T>) -> Self {
        Self {
            btm: NonNull::from(&process.btm),
            state: NonNull::from(process.input.state()),
            _process: process.erase(),
        }
    }

    pub(crate) fn is_exiting(&self) -> bool {
        // SAFETY: `_process` retains the process allocation containing this state word.
        unsafe { self.state.as_ref() }.load(Ordering::Acquire) & crate::psflg::EXITING != 0
    }

    pub(crate) fn with_btm<R>(&self, f: impl FnOnce(&mut ProcBtm<M>) -> R) -> R {
        // SAFETY: the retained process reference keeps the embedded mutex alive; the pointer
        // was derived from this process's `btm` field and is only used under that mutex.
        let btm = unsafe { self.btm.as_ref() };
        f(&mut btm.lock())
    }
}

/// The intrusive `ErtsBifTimer.btm.proc_tree` node.
pub(crate) struct BifTimerNode<M: SignalMessage> {
    key: [u32; 3],
    worker: u32,
    state: AtomicU32,
    /// `btm.proc_tree`: the receiver's `bif_timers` links.
    proc_tree: RbLinks<M>,
    /// `btm.tree`: the owning service's `btm_tree` links.
    tree: RbLinks<M>,
    owner: Option<BifTimerOwner<M>>,
    _pinned: PhantomPinned,
}

// SAFETY: a node is moved only as a pinned box; its owner retains the process, and its links are
// read or written only while holding that process's BTM mutex.
unsafe impl<M: SignalMessage> Send for BifTimerNode<M> {}

impl<M: SignalMessage> BifTimerNode<M> {
    fn empty(key: u64, worker: usize) -> Self {
        Self {
            key: ref_words(key),
            worker: worker as u32 | (u32::from(key & super::REF_KEY_TIMER_BIT != 0) * REF_KEY_FLAG),
            state: AtomicU32::new(BIF_TIMER_ACTIVE),
            proc_tree: RbLinks::not_in_table(),
            tree: RbLinks::not_in_table(),
            owner: None,
            _pinned: PhantomPinned,
        }
    }

    #[cfg(test)]
    fn new(key: u64, worker: usize) -> Pin<Box<Self>> {
        Box::pin(Self::empty(key, worker))
    }

    pub(crate) fn set_owner(self: Pin<&mut Self>, owner: BifTimerOwner<M>) {
        // SAFETY: only this node's non-link owner field is changed; pinning protects its address.
        unsafe { self.get_unchecked_mut() }.owner = Some(owner);
    }

    pub(crate) fn clear_owner(self: Pin<&mut Self>) {
        // SAFETY: the node is unlinked before its process reference is released.
        unsafe { self.get_unchecked_mut() }.owner = None;
    }

    /// Mark the process-tree half destroyed and return its containing timer, its
    /// owner's scheduler id (`roflgs & ERTS_TMR_ROFLG_SID_MASK`) and whether this cancel won.
    // Port of erts/emulator/beam/erl_hl_timer.c (exit_cancel_bif_timer), OTP-29.1.1.
    pub(crate) fn exit_cancel(self: Pin<&mut Self>) -> (TimerPtr<M>, usize, bool) {
        // SAFETY: the process BTM lock protects the intrusive links and owner.
        let node = unsafe { self.get_unchecked_mut() };
        debug_assert_ne!(node.proc_tree.parent, BTM_NOT_IN_TREE);
        let timer = TimerPtr::from_entry(node.timer_entry());
        let sid = timer.sid();
        let canceled = node
            .state
            .compare_exchange(
                BIF_TIMER_ACTIVE,
                BIF_TIMER_CANCELED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok();
        node.proc_tree.parent = BTM_NOT_IN_TREE;
        if canceled {
            drop(node.timer_entry().take_payload_after_state_change());
        }
        (timer, sid, canceled)
    }

    /// The process tree dropped the last reference to its timer, which the wheel already let
    /// go (`exit_cancel_bif_timer` on a timer that timed out or was canceled while its
    /// receiver exited): the receiver reference goes at once and the timer is freed by its
    /// later-op on this thread, as `hl_timer_dec_refc`/`tw_timer_dec_refc` reaching zero does
    /// on whichever scheduler runs them.
    // Port of erts/emulator/beam/erl_hl_timer.c (exit_cancel_bif_timer -> tw_timer_dec_refc ->
    // schedule_tw_timer_destroy, hl_timer_dec_refc -> schedule_hl_timer_destroy), OTP-29.1.1.
    pub(crate) fn destroy_released_timer(self: Pin<&mut Self>, schedule: ScheduleLaterCleanup) {
        // SAFETY: the caller dropped the last reference, so no other thread reaches the timer.
        let node = unsafe { self.get_unchecked_mut() };
        debug_assert_eq!(node.timer_entry().references(), 0);
        debug_assert!(!BtmRbt::in_table(std::ptr::from_mut(node)));
        node.owner = None;
        let timer = TimerPtr::of_bif_node(std::ptr::from_mut(node));
        timer.get_mut().clear_port_receiver();
        timer.schedule_destroy(schedule);
    }

    pub(crate) fn retain_timer_btm_reference(&self) {
        self.timer_entry().retain_bif_reference();
    }

    /// Release the process-tree reference from the containing timer allocation.
    // Port of erts/emulator/beam/erl_hl_timer.c (timer_pre_dec_refc), OTP-29.1.1.
    pub(crate) fn release_timer_btm_reference(&self) -> bool {
        self.timer_entry().release_reference()
    }

    fn timer_entry(&self) -> &Entry<M> {
        let offset = std::mem::offset_of!(Entry<M>, bif_node);
        let entry = std::ptr::from_ref(self)
            .cast::<u8>()
            .wrapping_sub(offset)
            .cast::<Entry<M>>();
        // SAFETY: caller methods are used only for `bif_node` embedded in a live pinned `Entry`.
        unsafe { &*entry }
    }

    /// `tmr->btm.state`: only the active state can be canceled or time out.
    // Port of erts/emulator/beam/erl_hl_timer.c (cancel_bif_timer, bif_timer_timeout),
    // OTP-29.1.1.
    pub(crate) fn cancel(&self) -> bool {
        self.state
            .compare_exchange(
                BIF_TIMER_ACTIVE,
                BIF_TIMER_CANCELED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// `bif_timer_timeout` wins only while the timer remains active.
    pub(crate) fn time_out(&self) -> bool {
        self.state
            .compare_exchange(
                BIF_TIMER_ACTIVE,
                BIF_TIMER_TIMED_OUT,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// `access_btm` reports time left only while the timer is active.
    // Port of erts/emulator/beam/erl_hl_timer.c (access_btm), OTP-29.1.1.
    pub(crate) fn is_active(&self) -> bool {
        self.state.load(Ordering::Acquire) == BIF_TIMER_ACTIVE
    }
}

/// Test port receiver: the run-queue port and the `PortTimerReceiver` naming it.
#[cfg(test)]
pub(crate) mod port_timer_receiver_tests {
    use super::PortTimerReceiver;
    use crate::{PortExecution, PortRunQueue, RunPort};
    use std::sync::Arc;

    struct TestPort(PortRunQueue);

    impl RunPort for TestPort {
        fn run_queue(&self) -> &PortRunQueue {
            &self.0
        }

        fn execute(&self, _scheduler_id: usize) -> PortExecution {
            unreachable!()
        }
    }

    /// A receiver for a fresh test port and the port header address it names.
    pub(crate) fn test_port_receiver(epoch: u64) -> (PortTimerReceiver, usize) {
        let port = Arc::new(TestPort(PortRunQueue::new(0)));
        let pointer = Arc::as_ptr(&port).cast_mut().cast::<()>();
        // SAFETY: the test symbol records the pointer without dereferencing it, and the
        // receiver strongly owns `port` until its timeout returns or it is dropped.
        let receiver = unsafe { PortTimerReceiver::new(pointer, epoch, port) };
        (receiver, pointer.addr())
    }

    #[test]
    fn timeout_calls_the_fixed_erts_port_symbol() {
        crate::timer_test_support::reset_port_timeout();
        let (receiver, pointer) = test_port_receiver(73);
        assert!(receiver.timeout(0));
        similar_asserts::assert_eq!(crate::timer_test_support::port_timeout(), (pointer, 73));
    }
}

/// `erts_schedule_thr_prgr_later_cleanup_op` of the scheduler that owns a timer service,
/// resolved for its runtime's task type; `false` when the calling thread is no scheduler.
// Port of erts/emulator/beam/erl_process.c:2361 (erts_schedule_thr_prgr_later_cleanup_op),
// OTP-29.1.1.
pub(crate) type ScheduleLaterCleanup =
    fn(fn(*mut ()), *mut (), *mut ErtsThrPrgrLaterOp, usize) -> bool;

/// One timer allocation (`ErtsTimer *`): created with one allocation by `create_tw_timer` /
/// `create_hl_timer`, linked by address into the wheel, the time tree and the receiver's tree,
/// and freed by its embedded later-op after its last reference.
pub(crate) struct TimerPtr<M: SignalMessage>(NonNull<Entry<M>>);

#[repr(C)]
#[derive(Clone, Copy)]
struct TimeTreeBranch {
    right: *mut (),
    left: *mut (),
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SameTimeListLinks {
    prev: *mut (),
    next: *mut (),
}

#[repr(C)]
#[derive(Clone, Copy)]
union TimeLinks {
    tree: TimeTreeBranch,
    list: SameTimeListLinks,
}

impl<M: SignalMessage> Clone for TimerPtr<M> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<M: SignalMessage> Copy for TimerPtr<M> {}

impl<M: SignalMessage> PartialEq for TimerPtr<M> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<M: SignalMessage> Eq for TimerPtr<M> {}

impl<M: SignalMessage> std::fmt::Debug for TimerPtr<M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "TimerPtr({:p})", self.0)
    }
}

impl<M: SignalMessage> TimerPtr<M> {
    // Port of erts/emulator/beam/erl_hl_timer.c (create_tw_timer, create_hl_timer: a short
    // BIF timer is a `bif_timer_pre` block, any other, or one finding the pool empty, an
    // ERTS_ALC_T_BIF_TIMER block), OTP-29.1.1.
    pub(super) fn create(
        id: u64,
        deadline: u64,
        hlt: bool,
        short_time: bool,
        sid: usize,
        payload: TimerPayload<M>,
        port_receiver: Option<PortTimerReceiver>,
    ) -> Self {
        let is_bif_timer = matches!(
            &payload,
            TimerPayload::Message(..) | TimerPayload::ResolvedMessage(..)
        );
        let raw = if is_bif_timer {
            let bytes = std::mem::size_of::<Entry<M>>();
            let pre = short_time.then(|| bif_timer_pre_alloc(bytes)).flatten();
            let raw = match pre {
                Some(block) => block.as_ptr().cast::<Entry<M>>(),
                None => fix_alloc_payload_at(
                    arinsal_alloc::thread_alloc_ix(),
                    ErtsAlcType::BIF_TIMER,
                    bytes,
                )
                .expect("ERTS_ALC_T_BIF_TIMER allocation")
                .cast::<Entry<M>>(),
            };
            // SAFETY: either allocator returned aligned storage of the timer size; the entry is
            // initialized here before its address is published to the wheel or BTM tree.
            unsafe { raw.write(Entry::empty()) };
            // SAFETY: the fixed-size block is stable until `scheduled_timer_destroy` frees it.
            let mut entry = unsafe { Pin::new_unchecked(&mut *raw) };
            entry
                .as_mut()
                .initialize(id, deadline, hlt, sid, payload, port_receiver);
            if pre.is_some() {
                entry.set_pre_allocated();
            }
            raw
        } else {
            let mut entry = Entry::new();
            entry
                .as_mut()
                .initialize(id, deadline, hlt, sid, payload, port_receiver);
            // SAFETY: the allocation is never moved out of its box; it is freed only by
            // `scheduled_timer_destroy`, which rebuilds the same box.
            Box::into_raw(unsafe { Pin::into_inner_unchecked(entry) })
        };
        Self(NonNull::new(raw).expect("timer allocator returned a non-null block"))
    }

    /// The timer as the `arg` of its wheel timer (`tw_tmr.arg = tmr`).
    pub(super) fn as_arg(self) -> *mut () {
        self.0.as_ptr().cast()
    }

    /// `tmr->head.roflgs & ERTS_TMR_ROFLG_SID_MASK`: the scheduler whose service owns the
    /// timer. `roflgs` is written before the timer is published and never changes after.
    pub(crate) fn sid(self) -> usize {
        (self.get().head.roflgs.get() & ERTS_TMR_ROFLG_SID_MASK) as usize
    }

    /// The timer as the word a handle stores (`(erts_aint_t) tmr` in `c_p->common.timer`).
    pub(super) fn to_word(self) -> u64 {
        self.0.as_ptr().expose_provenance() as u64
    }

    /// The timer a handle word names. The handle holds a reference, so the timer is live.
    pub(crate) fn from_word(word: u64) -> Self {
        Self::from_arg(std::ptr::with_exposed_provenance_mut(word as usize))
    }

    pub(super) fn from_entry(entry: &Entry<M>) -> Self {
        Self(NonNull::from(entry))
    }

    /// The timer a wheel timeout's `arg` names.
    pub(super) fn from_arg(arg: *mut ()) -> Self {
        Self(NonNull::new(arg.cast()).expect("timer arg is a timer allocation"))
    }

    /// `tmr->time.tree.parent`, with the low bits holding the red and same-time flags.
    pub(super) fn time_parent_word(self) -> usize {
        self.get().time_parent.get()
    }

    pub(super) fn set_time_parent_word(self, word: usize) {
        self.get().time_parent.set(word);
    }

    pub(super) fn time_children(self) -> (Option<Self>, Option<Self>) {
        let links = self.get().time_links.get();
        // SAFETY: this timer is a tree node whenever the RB-tree API reads its branch links.
        let branch = unsafe { links.tree };
        (
            Self::from_time_link(branch.left),
            Self::from_time_link(branch.right),
        )
    }

    pub(super) fn set_time_children(self, left: Option<Self>, right: Option<Self>) {
        self.get().time_links.set(TimeLinks {
            tree: TimeTreeBranch {
                left: Self::time_link(left),
                right: Self::time_link(right),
            },
        });
    }

    pub(super) fn time_list_links(self) -> (Option<Self>, Option<Self>) {
        let links = self.get().time_links.get();
        // SAFETY: this timer is a same-time list member whenever the list API reads these links.
        let list = unsafe { links.list };
        (
            Self::from_time_link(list.prev),
            Self::from_time_link(list.next),
        )
    }

    pub(super) fn set_time_list_links(self, prev: Option<Self>, next: Option<Self>) {
        self.get().time_links.set(TimeLinks {
            list: SameTimeListLinks {
                prev: Self::time_link(prev),
                next: Self::time_link(next),
            },
        });
    }

    pub(super) fn time_same_time(self) -> Option<Self> {
        Self::from_time_link(self.get().time_same_time.get())
    }

    pub(super) fn set_time_same_time(self, timer: Option<Self>) {
        self.get().time_same_time.set(Self::time_link(timer));
    }

    /// The address of the `same_time` root slot, encoded in list-root parent pointers by erts.
    pub(super) fn time_same_time_slot(self) -> usize {
        // SAFETY: the field belongs to this live, pinned timer allocation.
        unsafe { std::ptr::addr_of!((*self.0.as_ptr()).time_same_time).expose_provenance() }
    }

    /// Read a same-time root slot encoded in a timer's parent pointer.
    pub(super) fn time_root_slot_get(slot: usize) -> Option<Self> {
        let cell = std::ptr::with_exposed_provenance::<Cell<*mut ()>>(slot);
        // SAFETY: callers pass an address returned by `time_same_time_slot` for a live timer.
        Self::from_time_link(unsafe { (*cell).get() })
    }

    /// Update a same-time root slot encoded in a timer's parent pointer.
    pub(super) fn time_root_slot_set(slot: usize, timer: Option<Self>) {
        let cell = std::ptr::with_exposed_provenance::<Cell<*mut ()>>(slot);
        // SAFETY: callers pass an address returned by `time_same_time_slot` for a live timer.
        unsafe { (*cell).set(Self::time_link(timer)) };
    }

    fn time_link(timer: Option<Self>) -> *mut () {
        timer.map_or(std::ptr::null_mut(), |timer| timer.as_arg())
    }

    fn from_time_link(link: *mut ()) -> Option<Self> {
        NonNull::new(link.cast()).map(Self)
    }

    /// `&tmr->btm`: the BIF-timer part embedded in the timer, linked into both trees.
    fn bif_node_ptr(self) -> *mut BifTimerNode<M> {
        // SAFETY: only the field address of the live allocation is taken.
        unsafe { &raw mut (*self.0.as_ptr()).bif_node }
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (cancel_bif_timer), OTP-29.1.1.
    pub(super) fn unlink_bif_target(self) -> bool {
        // SAFETY: the timeout winner holds the wheel reference. A remote cancel winner holds
        // the process-tree reference until it unlinks and queues it, and its receiver holds
        // MAIN. Borrow only the owner field since the BTM lock protects the neighboring links.
        let owner = unsafe { &(*self.bif_node_ptr()).owner };
        owner.as_ref().is_some_and(|owner| {
            owner.with_btm(|btm| !owner.is_exiting() && btm.tree.delete_timer(self))
        })
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (access_btm, cancel_bif_timer), OTP-29.1.1.
    pub(crate) fn access_btm(self, cancel: bool, now: impl FnOnce() -> u64) -> Option<(u64, bool)> {
        let entry = self.get();
        let deadline = if entry.hlt() {
            entry.deadline()
        } else {
            entry.tw().read_timeout() as u64
        };
        let unlinked = if cancel {
            if !entry.bif_node_ref().cancel() {
                return None;
            }
            drop(entry.take_payload_after_state_change());
            self.unlink_bif_target()
        } else {
            if !entry.bif_node_ref().is_active() {
                return None;
            }
            false
        };
        Some((deadline.saturating_sub(now()), unlinked))
    }

    /// The timer a tree node is embedded in (`ErtsBifTimer *` is the node's container).
    fn of_bif_node(node: *mut BifTimerNode<M>) -> Self {
        let offset = std::mem::offset_of!(Entry<M>, bif_node);
        let entry = node.cast::<u8>().wrapping_sub(offset).cast::<Entry<M>>();
        Self(NonNull::new(entry).expect("a tree node is embedded in a timer"))
    }

    fn queue_link(self) -> *mut () {
        self.0.as_ptr().cast()
    }
    /// The live timer. The owning service holds a reference to it for as long as it reaches it
    /// through its wheel, time tree or id index.
    pub(super) fn get<'a>(self) -> Pin<&'a Entry<M>> {
        // SAFETY: the allocation is pinned and stays live until its destroy later-op runs,
        // which is scheduled only after the last reference is gone.
        unsafe { Pin::new_unchecked(self.0.as_ref()) }
    }

    /// The live timer, mutably: only the owning scheduler, holding its timer service.
    pub(super) fn get_mut<'a>(mut self) -> Pin<&'a mut Entry<M>> {
        // SAFETY: as `get`; the owning scheduler is the sole mutable accessor of its timers'
        // wheel-side fields, and the allocation is never moved.
        unsafe { Pin::new_unchecked(self.0.as_mut()) }
    }

    /// The last reference is gone: free the timer once every thread that may still read it
    /// (a remote canceller after its `refc` decrement) has passed thread progress.
    // Port of erts/emulator/beam/erl_hl_timer.c (schedule_tw_timer_destroy,
    // schedule_hl_timer_destroy), OTP-29.1.1.
    pub(super) fn schedule_destroy(self, schedule: ScheduleLaterCleanup) {
        let lop = self.get().cleanup.get();
        let scheduled = schedule(
            scheduled_timer_destroy::<M>,
            self.as_arg(),
            lop,
            std::mem::size_of::<Entry<M>>(),
        );
        assert!(scheduled, "a timer is destroyed on a scheduler thread");
    }

    /// Destroys a timer that was never shared or whose scheduler has stopped.
    pub(super) fn destroy(self) {
        scheduled_timer_destroy::<M>(self.as_arg());
    }
}

// Port of erts/emulator/beam/erl_hl_timer.c:1547-1559 (init_canceled_queue), OTP-29.1.1.
impl CanceledTimerQueue {
    pub(crate) fn init(&self, current: u64) {
        let marker = self.marker();
        self.tail
            .marker
            .queue_next()
            .store(std::ptr::null_mut(), Ordering::Relaxed);
        self.tail.last.store(marker, Ordering::Relaxed);
        // SAFETY: called once after the timer service reaches its final scheduler-data address,
        // before the scheduler data is published to cancellation producers.
        unsafe {
            let head = &mut *self.head.get();
            head.first = marker;
            head.unref_end = marker;
            head.next.thr_progress = current;
            head.next.thr_progress_reached = 1;
            head.next.unref_end = marker;
            head.used_marker = 1;
        }
    }

    fn with_head_mut<M: SignalMessage>(
        &self,
        owner: &crate::TimerService<M>,
        f: impl FnOnce(&mut CanceledQueueHead),
    ) {
        assert!(std::ptr::eq(self, &owner.canceled_queue));
        let head = self.head.get();
        // SAFETY: the owner is the timer service embedded in one scheduler's data. Its wheel
        // contains an UnsafeCell and makes the service !Sync; only that scheduler calls these
        // private operations, and their closures do not re-enter while the head is borrowed.
        f(unsafe { &mut *head });
    }

    fn next<M: SignalMessage>(&self, node: *mut ()) -> &AtomicPtr<()> {
        if node == self.marker() {
            self.tail.marker.queue_next()
        } else {
            TimerPtr::<M>::from_arg(node)
                .get()
                .get_ref()
                .head
                .queue_next()
        }
    }
}

// SAFETY: queue producers only access `tail.last`, the marker's atomic next, and a timer's
// atomic next. The owning scheduler alone accesses `head`, through its UnsafeCell.
unsafe impl Sync for CanceledTimerQueue {}

// SAFETY: before sharing, the queue may move with its unique scheduler owner; after sharing,
// the scheduler head remains confined to that owner and producers touch only atomic links.
unsafe impl Send for CanceledTimerQueue {}

/// Work the owner must request after handling its canceled-timer queue.
pub(crate) struct CanceledQueueWork {
    pub(crate) need_thr_progress: bool,
    pub(crate) earliest_thr_progress: Option<u64>,
    pub(crate) more_work: bool,
}

// Port of erts/emulator/beam/erl_hl_timer.c:1561-1609 (cq_enqueue), OTP-29.1.1.
pub(super) fn cq_enqueue<M: SignalMessage>(
    cq: &CanceledTimerQueue,
    timer: TimerPtr<M>,
    cinit: isize,
) -> bool {
    let this = timer.queue_link();
    timer
        .get()
        .get_ref()
        .head
        .queue_next()
        .store(std::ptr::null_mut(), Ordering::Relaxed);

    let mut enq = cq.tail.last.load(Ordering::Relaxed);
    let itmp = cq.next::<M>(enq).compare_exchange(
        std::ptr::null_mut(),
        this,
        Ordering::Release,
        Ordering::Relaxed,
    );
    if itmp == Ok(std::ptr::null_mut()) {
        cq.tail.last.store(this, Ordering::Release);
        return true;
    }

    let mut itmp = itmp.expect_err("the read tail's next link is non-null");
    let mut i = cinit;
    loop {
        timer
            .get()
            .get_ref()
            .head
            .queue_next()
            .store(itmp, Ordering::Relaxed);
        match cq
            .next::<M>(enq)
            .compare_exchange(itmp, this, Ordering::Release, Ordering::Relaxed)
        {
            Ok(_) => return false,
            Err(itmp2) => {
                if i & 1 == 0 {
                    itmp = itmp2;
                } else {
                    enq = itmp2;
                    itmp = cq.next::<M>(enq).load(Ordering::Acquire);
                    assert!(
                        !itmp.is_null(),
                        "an inserted canceled timer has a successor"
                    );
                }
                i += 1;
            }
        }
    }
}

// Port of erts/emulator/beam/erl_hl_timer.c:1613-1631 (check_insert_marker), OTP-29.1.1.
fn check_insert_marker<M: SignalMessage>(
    cq: &CanceledTimerQueue,
    head: &mut CanceledQueueHead,
    mut ilast: *mut (),
) -> *mut () {
    if head.used_marker == 0 && head.unref_end == ilast {
        let last = ilast;
        cq.tail
            .marker
            .queue_next()
            .store(std::ptr::null_mut(), Ordering::Relaxed);
        if cq
            .next::<M>(last)
            .compare_exchange(
                std::ptr::null_mut(),
                cq.marker(),
                Ordering::Release,
                Ordering::Relaxed,
            )
            .is_ok()
        {
            ilast = cq.marker();
            head.used_marker = 1;
            cq.tail.last.store(ilast, Ordering::Release);
        }
    }
    ilast
}

// Port of erts/emulator/beam/erl_hl_timer.c:1634-1657 (cq_dequeue), OTP-29.1.1.
fn cq_dequeue<M: SignalMessage>(
    cq: &CanceledTimerQueue,
    owner: &crate::TimerService<M>,
) -> Option<TimerPtr<M>> {
    let mut result = None;
    cq.with_head_mut(owner, |head| {
        if head.first == head.unref_end {
            return;
        }

        let mut timer = head.first;
        if timer == cq.marker() {
            assert_ne!(head.used_marker, 0);
            head.used_marker = 0;
            timer = cq.next::<M>(timer).load(Ordering::Relaxed);
            if timer == head.unref_end {
                head.first = timer;
                return;
            }
        }

        head.first = cq.next::<M>(timer).load(Ordering::Relaxed);
        assert!(!head.first.is_null());
        result = Some(TimerPtr::from_arg(timer));
    });
    result
}

// Port of erts/emulator/beam/erl_hl_timer.c:1660-1687 (cq_check_incoming), OTP-29.1.1.
fn cq_check_incoming<M: SignalMessage>(
    cq: &CanceledTimerQueue,
    owner: &crate::TimerService<M>,
    progress: &ThrProgress,
    managed: &ManagedThread,
) -> bool {
    let mut ilast = cq.tail.last.load(Ordering::Relaxed);
    let mut has_incoming = true;
    cq.with_head_mut(owner, |head| {
        if ilast == cq.marker() && head.first == cq.marker() {
            has_incoming = false;
            return;
        }

        if head.next.thr_progress_reached != 0
            || crate::thr_progress::erts_thr_progress_has_reached(progress, head.next.thr_progress)
        {
            head.next.thr_progress_reached = 1;
            fence(Ordering::Acquire);
            head.unref_end = head.next.unref_end;
            ilast = check_insert_marker::<M>(cq, head, ilast);
            if head.unref_end != ilast {
                head.next.unref_end = ilast;
                head.next.thr_progress = crate::thr_progress::erts_thr_progress_later(managed);
                head.next.thr_progress_reached = 0;
            }
        }
    });
    has_incoming
}

// Port of erts/emulator/beam/erl_hl_timer.c:1690-1698 (store_earliest_thr_prgr), OTP-29.1.1.
fn store_earliest_thr_prgr<M: SignalMessage>(
    previous: &mut Option<u64>,
    cq: &CanceledTimerQueue,
    owner: &crate::TimerService<M>,
) {
    cq.with_head_mut(owner, |head| {
        if head.next.thr_progress_reached == 0
            && previous.is_none_or(|value| {
                crate::thr_progress::erts_thr_progress_cmp(head.next.thr_progress, value)
                    == std::cmp::Ordering::Less
            })
        {
            *previous = Some(head.next.thr_progress);
        }
    });
}

// Port of erts/emulator/beam/erl_hl_timer.c:1701-1750 (handle_canceled_queue), OTP-29.1.1.
pub(crate) fn handle_canceled_queue<M: SignalMessage>(
    cq: &CanceledTimerQueue,
    owner: &crate::TimerService<M>,
    progress: &ThrProgress,
    managed: &ManagedThread,
    use_limit: bool,
    ops_limit: usize,
    mut cleanup: impl FnMut(TimerPtr<M>),
) -> CanceledQueueWork {
    let mut need_thr_progress = false;
    let mut earliest_thr_progress = None;
    let mut more_work = false;
    let mut have_checked_incoming = false;
    let mut ops = 0;

    loop {
        if let Some(timer) = cq_dequeue(cq, owner) {
            cleanup(timer);
        } else {
            if have_checked_incoming {
                break;
            }
            let need_progress = cq_check_incoming::<M>(cq, owner, progress, managed);
            need_thr_progress |= need_progress;
            if need_progress {
                store_earliest_thr_prgr(&mut earliest_thr_progress, cq, owner);
            }
            have_checked_incoming = true;
            continue;
        }

        if use_limit && {
            ops += 1;
            ops >= ops_limit
        } {
            cq.with_head_mut(owner, |head| {
                if head.first != head.unref_end {
                    more_work = true;
                }
            });
            break;
        }
    }

    if !need_thr_progress && !more_work {
        let need_progress = cq_check_incoming::<M>(cq, owner, progress, managed);
        need_thr_progress |= need_progress;
        if need_progress {
            store_earliest_thr_prgr(&mut earliest_thr_progress, cq, owner);
        }
    }

    CanceledQueueWork {
        need_thr_progress,
        earliest_thr_progress,
        more_work,
    }
}

// Port of erts/emulator/beam/erl_hl_timer.c:1769-1775 (queue_canceled_timer), OTP-29.1.1.
pub(crate) fn queue_canceled_timer<T: Task>(
    scheduler_data: &AtomicPtr<ErtsSchedulerData<T>>,
    source_scheduler_no: usize,
    rsched_id: usize,
    timer: TimerPtr<T::Message>,
) -> bool {
    let target = scheduler_data.load(Ordering::Acquire);
    assert!(
        !target.is_null(),
        "the timer's scheduler data is initialized"
    );
    // SAFETY: each slot publishes its scheduler's stable `esdp` before that scheduler creates
    // timers; it remains live until the scheduler thread leaves its loop.
    let target = unsafe { &*target };
    let service = target
        .timer_wheel
        .as_ref()
        .expect("canceled timers are owned by a normal scheduler");
    cq_enqueue(
        &service.canceled_queue,
        timer,
        rsched_id as isize - source_scheduler_no as isize,
    )
}

// Port of erts/emulator/beam/erl_hl_timer.c (scheduled_tw_timer_destroy,
// scheduled_hl_timer_destroy, timer_destroy), OTP-29.1.1.
fn scheduled_timer_destroy<M: SignalMessage>(data: *mut ()) {
    let raw = data.cast::<Entry<M>>();
    // SAFETY: the later-op runs once after the timer's final reference has passed thread
    // progress, so its allocation class and entry fields are still readable here.
    let (is_bif_timer, pre_allocated) =
        unsafe { ((*raw).is_bif_timer(), (*raw).is_pre_allocated()) };
    if is_bif_timer {
        // SAFETY: this pointer came from a BIF timer allocator and is no longer shared.
        unsafe { std::ptr::drop_in_place(raw) };
        if pre_allocated {
            let freed = NonNull::new(raw.cast::<u8>()).is_some_and(bif_timer_pre_free);
            debug_assert!(freed, "a pre-allocated timer is a bif_timer_pre block");
        } else {
            let _ = fix_free_payload_at(
                ErtsAlcType::BIF_TIMER,
                raw.cast(),
                std::mem::size_of::<Entry<M>>(),
            );
        }
    } else {
        // SAFETY: non-BIF entries came from `Box::into_raw` in `TimerPtr::create`.
        drop(unsafe { Box::from_raw(raw) });
    }
}

/// One pinned timer allocation with distinct wheel and process-tree references.
#[repr(C)]
pub(super) struct Entry<M: SignalMessage> {
    head: TimerHead,
    tw: TWheelTimer,
    id: Cell<u64>,
    deadline: Cell<u64>,
    hlt: Cell<bool>,
    time_parent: Cell<usize>,
    time_links: Cell<TimeLinks>,
    time_same_time: Cell<*mut ()>,
    bif_node: BifTimerNode<M>,
    /// `tmr->u.cleanup` / `tmr->time.cleanup`: the later-op that frees this allocation once
    /// thread progress has passed its last reference.
    cleanup: UnsafeCell<ErtsThrPrgrLaterOp>,
    payload: UnsafeCell<Option<TimerPayload<M>>>,
    port_owner: Option<Arc<dyn crate::RunPort>>,
    _pinned: PhantomPinned,
}

// SAFETY: the allocation is only reached by its scheduler thread. The one mutable access path
// to its payload is through `Pin<&mut Entry>` while the scheduler owns the timer wheel.
unsafe impl<M: SignalMessage> Send for Entry<M> {}

impl<M: SignalMessage> Entry<M> {
    pub(super) fn new() -> Pin<Box<Self>> {
        Box::pin(Self::empty())
    }

    fn empty() -> Self {
        Self {
            head: TimerHead::new(),
            tw: TWheelTimer::new(),
            id: Cell::new(0),
            deadline: Cell::new(0),
            hlt: Cell::new(false),
            time_parent: Cell::new(TIME_RBT_NOT_IN_TABLE),
            time_links: Cell::new(TimeLinks {
                tree: TimeTreeBranch {
                    left: std::ptr::null_mut(),
                    right: std::ptr::null_mut(),
                },
            }),
            time_same_time: Cell::new(std::ptr::null_mut()),
            bif_node: BifTimerNode::empty(0, 0),
            cleanup: UnsafeCell::new(ErtsThrPrgrLaterOp::new()),
            payload: UnsafeCell::new(None),
            port_owner: None,
            _pinned: PhantomPinned,
        }
    }

    pub(super) fn initialize(
        self: Pin<&mut Self>,
        id: u64,
        deadline: u64,
        hlt: bool,
        sid: usize,
        payload: TimerPayload<M>,
        port_receiver: Option<PortTimerReceiver>,
    ) {
        // SAFETY: only Cell values and the movable payload are changed; pinned nodes stay put.
        let this = unsafe { self.get_unchecked_mut() };
        this.id.set(id);
        this.deadline.set(deadline);
        this.hlt.set(hlt);
        this.time_parent.set(TIME_RBT_NOT_IN_TABLE);
        this.time_links.set(TimeLinks {
            tree: TimeTreeBranch {
                left: std::ptr::null_mut(),
                right: std::ptr::null_mut(),
            },
        });
        this.time_same_time.set(std::ptr::null_mut());
        debug_assert!(sid as u32 <= ERTS_TMR_ROFLG_SID_MASK);
        // create_tw_timer / create_hl_timer: `roflgs = esdp->no` plus the type flags; refc 1
        // for the wheel and 1 more for a process or port receiver's `common.timer` handle.
        let type_flag = match payload {
            TimerPayload::Wake(_) => ERTS_TMR_ROFLG_PROC,
            TimerPayload::Port => ERTS_TMR_ROFLG_PORT,
            TimerPayload::Callback(..) | TimerPayload::AuxWorkTimeout => ERTS_TMR_ROFLG_CALLBACK,
            TimerPayload::Message(..) | TimerPayload::ResolvedMessage(..) => ERTS_TMR_ROFLG_BIF_TMR,
        };
        debug_assert_eq!(
            type_flag == ERTS_TMR_ROFLG_PORT,
            port_receiver.is_some(),
            "a port timer has a port receiver"
        );
        this.head
            .roflgs
            .set(sid as u32 | if hlt { ERTS_TMR_ROFLG_HLT } else { 0 } | type_flag);
        let handle = type_flag & (ERTS_TMR_ROFLG_PROC | ERTS_TMR_ROFLG_PORT) != 0;
        this.head.set_reference_count(1 + u32::from(handle));
        this.port_owner = None;
        if let Some(receiver) = port_receiver {
            let (port, epoch, owner) = receiver.into_parts();
            this.head.set_port(port.as_ptr(), epoch);
            this.port_owner = Some(owner);
        }
        *this.payload.get_mut() = Some(payload);
        this.bif_node.reset(id, sid - 1);
    }

    pub(super) fn take_port_receiver(self: Pin<&mut Self>) -> Option<PortTimerReceiver> {
        // SAFETY: only the owning wheel takes the receiver while mutably borrowing its entry.
        let this = unsafe { self.get_unchecked_mut() };
        this.head.take_port(&mut this.port_owner)
    }

    pub(super) fn clear_port_receiver(self: Pin<&mut Self>) {
        // SAFETY: only the owning wheel retires or reinitializes this entry.
        let this = unsafe { self.get_unchecked_mut() };
        this.head.clear_port(&mut this.port_owner);
    }

    pub(super) fn id(&self) -> u64 {
        self.id.get()
    }

    /// `roflgs & ERTS_TMR_ROFLG_BIF_TMR`: a timer started by `send_after`/`start_timer`.
    pub(super) fn is_bif_timer(&self) -> bool {
        self.head.roflgs.get() & ERTS_TMR_ROFLG_BIF_TMR != 0
    }

    /// `roflgs & ERTS_TMR_ROFLG_PRE_ALC`: the allocation is a `bif_timer_pre` block.
    fn is_pre_allocated(&self) -> bool {
        self.head.roflgs.get() & ERTS_TMR_ROFLG_PRE_ALC != 0
    }

    fn set_pre_allocated(&self) {
        self.head
            .roflgs
            .set(self.head.roflgs.get() | ERTS_TMR_ROFLG_PRE_ALC);
    }

    /// Drop a reference other than the wheel's (a receive-timer handle, or the process-tree
    /// reference a canceller passed with the timer); `true` when it was the last one.
    pub(super) fn release_handle_reference(&self) -> bool {
        self.release_reference()
    }

    pub(super) fn deadline(&self) -> u64 {
        self.deadline.get()
    }

    pub(super) fn hlt(&self) -> bool {
        self.hlt.get()
    }

    pub(super) fn tw(self: Pin<&Self>) -> Pin<&TWheelTimer> {
        // SAFETY: `tw` is embedded in this pinned timer allocation.
        unsafe { self.map_unchecked(|entry| &entry.tw) }
    }

    pub(super) fn bif_node(self: Pin<&mut Self>) -> Pin<&mut BifTimerNode<M>> {
        // SAFETY: `bif_node` is embedded in this pinned timer allocation.
        unsafe { self.map_unchecked_mut(|entry| &mut entry.bif_node) }
    }

    pub(super) fn bif_node_ref(self: Pin<&Self>) -> &BifTimerNode<M> {
        &self.get_ref().bif_node
    }

    pub(super) fn payload(&self) -> Option<&TimerPayload<M>> {
        // SAFETY: immutable access is used only when the owning wheel is immutably borrowed.
        unsafe { (&*self.payload.get()).as_ref() }
    }

    /// The message of a timer whose `btm.state` the caller moved from active.
    pub(super) fn take_payload_after_state_change(&self) -> Option<TimerPayload<M>> {
        // SAFETY: only the winner of the state CAS takes the payload. Debug readers hold a
        // thread-progress block, and the caller's timer reference keeps the allocation live.
        unsafe { (*self.payload.get()).take() }
    }

    pub(super) fn take_payload(self: Pin<&mut Self>) -> Option<TimerPayload<M>> {
        // SAFETY: only the owning wheel mutably borrows the pinned timer allocation.
        unsafe { self.get_unchecked_mut().payload.get_mut().take() }
    }
    pub(super) fn retain_bif_reference(&self) {
        self.head.retain_reference();
    }

    pub(super) fn release_wheel_reference(&self) -> bool {
        self.release_reference()
    }

    fn release_reference(&self) -> bool {
        self.head.release_reference()
    }

    pub(super) fn references(&self) -> u32 {
        self.head.references()
    }

    pub(super) fn wheel_active(self: Pin<&Self>) -> bool {
        if self.hlt() {
            self.time_parent.get() != TIME_RBT_NOT_IN_TABLE
        } else {
            self.tw().is_active()
        }
    }

    pub(super) fn clear_owner(self: Pin<&mut Self>) {
        self.bif_node().clear_owner();
    }
}

impl<M: SignalMessage> BifTimerNode<M> {
    fn reset(&mut self, key: u64, worker: usize) {
        // SAFETY: reset is called only after the previous membership has been removed.
        debug_assert!(self.owner.is_none());
        self.key = ref_words(key);
        self.worker =
            worker as u32 | (u32::from(key & super::REF_KEY_TIMER_BIT != 0) * REF_KEY_FLAG);
        self.state.store(BIF_TIMER_ACTIVE, Ordering::Relaxed);
        self.proc_tree = RbLinks::not_in_table();
    }
}

/// One timer [`BifTimerTree::pause_all`] took out of the process tree.
pub(crate) struct PausedBtm<M: SignalMessage> {
    /// `time_left_for_timer_in_msec`.
    pub(crate) remaining: u64,
    /// `pbtmr->tmr.btm.message`.
    pub(crate) payload: TimerPayload<M>,
    /// The canceled timer (`ErtsTimer *` word, carrying the process tree's reference) and its
    /// owner's scheduler id, for its owner's cleanup.
    pub(crate) timer: TimerPtr<M>,
    pub(crate) sid: usize,
}

/// An `erl_rbtree.h` tree of BIF timers; `I` names the instance (its link field).
pub(crate) struct Rbt<M: SignalMessage, I: RbtInstance> {
    root: *mut BifTimerNode<M>,
    _instance: std::marker::PhantomData<I>,
}

/// `Process.bif_timers`, protected by `ERTS_PROC_LOCK_BTM`.
pub(crate) type BifTimerTree<M> = Rbt<M, ProcBtmRbt>;

/// `srv->btm_tree`: the active BIF timers of one timer service by `refn`.
pub(crate) type BtmTree<M> = Rbt<M, BtmRbt>;

/// Stack cursor for one invocation of the process BIF-timer tree destruction walk.
#[derive(Clone, Copy, Default)]
pub(crate) struct BifTimerYieldCursor {
    x: *mut (),
    up: bool,
}

/// Allocated continuation for a process BIF-timer tree destruction walk that yielded.
// Port of erts/emulator/beam/erl_hl_timer.c (ErtsBifTimerYieldState), OTP-29.1.1.
pub struct BifTimerYieldState(AllocBlock);

impl BifTimerYieldState {
    const WORDS: usize = 2;

    pub(crate) fn new(cursor: BifTimerYieldCursor) -> Self {
        let mut block = AllocBlock::new(ErtsAlcType::BTM_YIELD_STATE, Self::WORDS)
            .expect("erts_alloc ERTS_ALC_T_BTM_YIELD_STATE");
        Self::write_cursor(&mut block, cursor);
        Self(block)
    }

    pub(crate) fn cursor(&self) -> BifTimerYieldCursor {
        let words = self.0.as_slice();
        BifTimerYieldCursor {
            x: words[0] as usize as *mut (),
            up: words[1] != 0,
        }
    }

    pub(crate) fn set_cursor(&mut self, cursor: BifTimerYieldCursor) {
        Self::write_cursor(&mut self.0, cursor);
    }

    fn write_cursor(block: &mut AllocBlock, cursor: BifTimerYieldCursor) {
        let words = block.as_mut_slice();
        words[0] = cursor.x as usize as u64;
        words[1] = u64::from(cursor.up);
    }
}

// SAFETY: resumed under the same process BTM lock; the cursor points to a pinned unprocessed
// timer node that remains linked in the process tree.
unsafe impl Send for BifTimerYieldState {}

// SAFETY: the root and node links are only accessed under `Process.btm`'s mutex (proc_btm) or
// by the owning scheduler (btm).
unsafe impl<M: SignalMessage, I: RbtInstance> Send for Rbt<M, I> {}

impl<M: SignalMessage, I: RbtInstance> Default for Rbt<M, I> {
    fn default() -> Self {
        Self {
            root: std::ptr::null_mut(),
            _instance: std::marker::PhantomData,
        }
    }
}

impl<M: SignalMessage, I: RbtInstance> Rbt<M, I> {
    pub(crate) fn insert(&mut self, node: Pin<&mut BifTimerNode<M>>) {
        // SAFETY: the caller owns a pinned timer node for the duration of insertion.
        let node = unsafe { Pin::get_unchecked_mut(node) as *mut BifTimerNode<M> };
        self.insert_node(node);
    }

    /// `btm_rbt_insert(&srv->btm_tree, tmr)` (init_btm_specifics).
    pub(super) fn insert_timer(&mut self, timer: TimerPtr<M>) {
        self.insert_node(timer.bif_node_ptr());
    }

    /// `if (tmr->btm.tree.parent != ERTS_HLT_PFIELD_NOT_IN_TABLE) { btm_rbt_delete(...);
    /// tmr->btm.tree.parent = ERTS_HLT_PFIELD_NOT_IN_TABLE; }`, as every remover writes it.
    pub(super) fn delete_timer(&mut self, timer: TimerPtr<M>) -> bool {
        let node = timer.bif_node_ptr();
        if I::in_table(node) {
            self.delete(node);
            I::set_not_in_table(node);
            true
        } else {
            false
        }
    }

    /// `btm_rbt_lookup(srv->btm_tree, trefn)`.
    pub(crate) fn lookup_timer(&self, key: u64) -> Option<TimerPtr<M>> {
        self.lookup(key).map(TimerPtr::of_bif_node)
    }

    /// `btm_rbt_foreach(srv->btm_tree, ...)` over the timers.
    pub(super) fn for_each_timer(&self, mut op: impl FnMut(TimerPtr<M>)) {
        self.for_each_node(|node| op(TimerPtr::of_bif_node(node)));
    }

    // Port of erts/emulator/beam/erl_rbtree.h (rbt_insert) as erl_hl_timer.c:530-625
    // instantiates it for btm and proc_btm, OTP-29.1.1.
    fn insert_node(&mut self, node: *mut BifTimerNode<M>) {
        debug_assert!(I::left(node).is_null() && I::right(node).is_null());
        // ERTS_RBT_INIT_EMPTY_TNODE.
        I::init_empty_tnode(node);

        let mut parent_node = std::ptr::null_mut();
        let mut cursor = self.root;
        while !cursor.is_null() {
            parent_node = cursor;
            cursor = if refn_is_lt(node_key(node), node_key(cursor)) {
                I::left(cursor)
            } else {
                I::right(cursor)
            };
        }
        I::set_parent(node, parent_node);
        I::set_left(node, std::ptr::null_mut());
        I::set_right(node, std::ptr::null_mut());
        I::set_red(node, true);
        if parent_node.is_null() {
            self.root = node;
        } else if refn_is_lt(node_key(node), node_key(parent_node)) {
            I::set_left(parent_node, node);
        } else {
            I::set_right(parent_node, node);
        }
        self.insert_fixup(node);
    }

    #[cfg(test)]
    pub(crate) fn remove(&mut self, node: Pin<&mut BifTimerNode<M>>) {
        // Port of erts/emulator/beam/erl_hl_timer.c:580-637 (proc_btm_rbt_delete),
        // using erl_rbtree.h, OTP-29.1.1.
        // SAFETY: the caller owns a pinned timer node for the duration of removal.
        let node = unsafe { Pin::get_unchecked_mut(node) as *mut BifTimerNode<M> };
        self.delete(node);
    }

    /// `proc_btm_rbt_delete` of a linked node; the node stays pinned in its timer allocation.
    fn delete(&mut self, node: *mut BifTimerNode<M>) {
        let mut moved = node;
        let mut moved_red = I::is_red(moved);
        let child;
        let child_parent;
        if I::left(node).is_null() {
            child = I::right(node);
            child_parent = I::parent(node);
            self.transplant(node, child);
        } else if I::right(node).is_null() {
            child = I::left(node);
            child_parent = I::parent(node);
            self.transplant(node, child);
        } else {
            moved = I::minimum(I::right(node));
            moved_red = I::is_red(moved);
            child = I::right(moved);
            if I::parent(moved) == node {
                child_parent = moved;
                if !child.is_null() {
                    I::set_parent(child, moved);
                }
            } else {
                child_parent = I::parent(moved);
                self.transplant(moved, child);
                let node_right = I::right(node);
                I::set_right(moved, node_right);
                I::set_parent(node_right, moved);
            }
            self.transplant(node, moved);
            let node_left = I::left(node);
            I::set_left(moved, node_left);
            I::set_parent(node_left, moved);
            I::set_red(moved, I::is_red(node));
        }
        if !moved_red {
            self.delete_fixup(child, child_parent);
        }
        I::set_parent(node, std::ptr::null_mut());
        I::set_left(node, std::ptr::null_mut());
        I::set_right(node, std::ptr::null_mut());
        I::set_red(node, false);
    }

    /// `proc_btm_rbt_lookup(c_p->bif_timers, trefn)`.
    // Port of erts/emulator/beam/erl_rbtree.h (rbt_lookup) as erl_hl_timer.c instantiates it
    // for proc_btm, OTP-29.1.1.
    fn lookup(&self, key: u64) -> Option<*mut BifTimerNode<M>> {
        let key = ref_words(key);
        let mut x = self.root;
        while !x.is_null() {
            let x_key = node_key(x);
            if x_key == key {
                return Some(x);
            }
            x = if refn_is_lt(key, x_key) {
                I::left(x)
            } else {
                I::right(x)
            };
        }
        None
    }

    /// `proc_btm_rbt_foreach` handing out the node pointers, for a worklist.
    // Port of erts/emulator/beam/erl_rbtree.h (proc_btm_rbt_foreach), OTP-29.1.1.
    fn for_each_node(&self, mut op: impl FnMut(*mut BifTimerNode<M>)) {
        let mut node = self.root;
        if node.is_null() {
            return;
        }
        loop {
            while !I::left(node).is_null() {
                node = I::left(node);
            }
            let child = I::right(node);
            if !child.is_null() {
                node = child;
                continue;
            }
            loop {
                let p = I::parent(node);
                op(node);
                if p.is_null() {
                    return;
                }
                let sibling = I::right(p);
                if !sibling.is_null() && sibling != node {
                    node = sibling;
                    break;
                }
                node = p;
            }
        }
    }

    // Port of erts/emulator/beam/erl_rbtree.h (proc_btm_rbt_insert), OTP-29.1.1.
    fn insert_fixup(&mut self, mut node: *mut BifTimerNode<M>) {
        while I::is_red(I::parent(node)) {
            let p = I::parent(node);
            let g = I::parent(p);
            if p == I::left(g) {
                let uncle = I::right(g);
                if I::is_red(uncle) {
                    I::set_red(p, false);
                    I::set_red(uncle, false);
                    I::set_red(g, true);
                    node = g;
                } else {
                    if node == I::right(p) {
                        node = p;
                        self.rotate_left(node);
                    }
                    let p = I::parent(node);
                    let g = I::parent(p);
                    I::set_red(p, false);
                    I::set_red(g, true);
                    self.rotate_right(g);
                }
            } else {
                let uncle = I::left(g);
                if I::is_red(uncle) {
                    I::set_red(p, false);
                    I::set_red(uncle, false);
                    I::set_red(g, true);
                    node = g;
                } else {
                    if node == I::left(p) {
                        node = p;
                        self.rotate_right(node);
                    }
                    let p = I::parent(node);
                    let g = I::parent(p);
                    I::set_red(p, false);
                    I::set_red(g, true);
                    self.rotate_left(g);
                }
            }
        }
        I::set_red(self.root, false);
    }

    // Port of erts/emulator/beam/erl_rbtree.h (proc_btm_rbt_insert), OTP-29.1.1.
    fn rotate_left(&mut self, x: *mut BifTimerNode<M>) {
        let y = I::right(x);
        let beta = I::left(y);
        I::set_right(x, beta);
        I::set_parent(beta, x);
        let p = I::parent(x);
        I::set_parent(y, p);
        if p.is_null() {
            self.root = y;
        } else if x == I::left(p) {
            I::set_left(p, y);
        } else {
            I::set_right(p, y);
        }
        I::set_left(y, x);
        I::set_parent(x, y);
    }

    // Port of erts/emulator/beam/erl_rbtree.h (proc_btm_rbt_insert), OTP-29.1.1.
    fn rotate_right(&mut self, x: *mut BifTimerNode<M>) {
        let y = I::left(x);
        let beta = I::right(y);
        I::set_left(x, beta);
        I::set_parent(beta, x);
        let p = I::parent(x);
        I::set_parent(y, p);
        if p.is_null() {
            self.root = y;
        } else if x == I::right(p) {
            I::set_right(p, y);
        } else {
            I::set_left(p, y);
        }
        I::set_right(y, x);
        I::set_parent(x, y);
    }

    // Port of erts/emulator/beam/erl_rbtree.h (proc_btm_rbt_delete), OTP-29.1.1.
    fn transplant(&mut self, old: *mut BifTimerNode<M>, new: *mut BifTimerNode<M>) {
        let p = I::parent(old);
        if p.is_null() {
            self.root = new;
        } else if old == I::left(p) {
            I::set_left(p, new);
        } else {
            I::set_right(p, new);
        }
        I::set_parent(new, p);
    }

    // Port of erts/emulator/beam/erl_rbtree.h (proc_btm_rbt_delete), OTP-29.1.1.
    fn delete_fixup(&mut self, mut node: *mut BifTimerNode<M>, mut p: *mut BifTimerNode<M>) {
        while node != self.root && !I::is_red(node) {
            if p.is_null() {
                break;
            }
            if node == I::left(p) {
                let mut sibling = I::right(p);
                if I::is_red(sibling) {
                    I::set_red(sibling, false);
                    I::set_red(p, true);
                    self.rotate_left(p);
                    sibling = I::right(p);
                }
                if !I::is_red(I::left(sibling)) && !I::is_red(I::right(sibling)) {
                    I::set_red(sibling, true);
                    node = p;
                    p = I::parent(node);
                } else {
                    if !I::is_red(I::right(sibling)) {
                        let sibling_left = I::left(sibling);
                        I::set_red(sibling_left, false);
                        I::set_red(sibling, true);
                        self.rotate_right(sibling);
                        sibling = I::right(p);
                    }
                    I::set_red(sibling, I::is_red(p));
                    I::set_red(p, false);
                    I::set_red(I::right(sibling), false);
                    self.rotate_left(p);
                    node = self.root;
                    p = std::ptr::null_mut();
                }
            } else {
                let mut sibling = I::left(p);
                if I::is_red(sibling) {
                    I::set_red(sibling, false);
                    I::set_red(p, true);
                    self.rotate_right(p);
                    sibling = I::left(p);
                }
                if !I::is_red(I::right(sibling)) && !I::is_red(I::left(sibling)) {
                    I::set_red(sibling, true);
                    node = p;
                    p = I::parent(node);
                } else {
                    if !I::is_red(I::left(sibling)) {
                        let sibling_right = I::right(sibling);
                        I::set_red(sibling_right, false);
                        I::set_red(sibling, true);
                        self.rotate_left(sibling);
                        sibling = I::left(p);
                    }
                    I::set_red(sibling, I::is_red(p));
                    I::set_red(p, false);
                    I::set_red(I::left(sibling), false);
                    self.rotate_right(p);
                    node = self.root;
                    p = std::ptr::null_mut();
                }
            }
        }
        I::set_red(node, false);
    }
}

impl<M: SignalMessage> Rbt<M, ProcBtmRbt> {
    pub(crate) fn len(&self) -> usize {
        let mut len = 0;
        self.for_each(|_, _| len += 1);
        len
    }

    /// Destroy the process BTM tree in OTP's post-order walk, resuming at its saved cursor.
    // Port of erts/emulator/beam/erl_rbtree.h (foreach_unordered__,
    // proc_btm_rbt_foreach_destroy_yielding), OTP-29.1.1.
    pub(crate) fn foreach_destroy_yielding(
        &mut self,
        state: &mut BifTimerYieldCursor,
        mut reds: isize,
        mut op: impl FnMut(Pin<&mut BifTimerNode<M>>, isize) -> isize,
    ) -> isize {
        let resume = !state.x.is_null();
        let mut x = if resume {
            debug_assert!(state.up);
            state.x.cast::<BifTimerNode<M>>()
        } else {
            self.root
        };
        if x.is_null() {
            return reds;
        }

        if resume {
            // `foreach_unordered__` jumps directly to `restart_up`, before the reduction check.
            // The saved callback is therefore always completed on resume.
            // SAFETY: the saved cursor remains an unprocessed node in the process tree.
            let p = P::parent(x);
            // SAFETY: BIF timer nodes are embedded in pinned timer allocations.
            reds -= op(unsafe { Pin::new_unchecked(&mut *x) }, reds);
            if p.is_null() {
                self.root = std::ptr::null_mut();
                state.x = std::ptr::null_mut();
                state.up = false;
                return if reds <= 0 { 1 } else { reds };
            }
            let sibling = P::right(p);
            if !sibling.is_null() && sibling != x {
                x = sibling;
            } else {
                x = p;
                loop {
                    if reds <= 0 {
                        state.x = x.cast();
                        state.up = true;
                        return 0;
                    }
                    // SAFETY: the node is an unprocessed ancestor in the process tree.
                    let p = P::parent(x);
                    // SAFETY: BIF timer nodes are embedded in pinned timer allocations.
                    reds -= op(unsafe { Pin::new_unchecked(&mut *x) }, reds);
                    if p.is_null() {
                        self.root = std::ptr::null_mut();
                        state.x = std::ptr::null_mut();
                        state.up = false;
                        return if reds <= 0 { 1 } else { reds };
                    }
                    let sibling = P::right(p);
                    if !sibling.is_null() && sibling != x {
                        x = sibling;
                        break;
                    }
                    x = p;
                }
            }
        }

        loop {
            loop {
                let child = P::left(x);
                if !child.is_null() {
                    x = child;
                    continue;
                }
                let child = P::right(x);
                if child.is_null() {
                    break;
                }
                x = child;
            }

            loop {
                if reds <= 0 {
                    state.x = x.cast();
                    state.up = true;
                    return 0;
                }
                // Capture the parent before the callback can retire the timer allocation.
                // SAFETY: `x` is a live node reachable from the tree under its BTM lock.
                let p = P::parent(x);
                // SAFETY: BIF timer nodes are embedded in pinned timer allocations.
                reds -= op(unsafe { Pin::new_unchecked(&mut *x) }, reds);
                if p.is_null() {
                    self.root = std::ptr::null_mut();
                    state.x = std::ptr::null_mut();
                    state.up = false;
                    return if reds <= 0 { 1 } else { reds };
                }
                let sibling = P::right(p);
                if !sibling.is_null() && sibling != x {
                    x = sibling;
                    break;
                }
                x = p;
            }
        }
    }

    /// `erts_pause_bif_timers` over this tree, under the receiver's BTM lock: every timer is
    /// put on a worklist (`proc_btm_rbt_foreach`), then each one is canceled (`access_btm` with
    /// `cancel = 1`: the `btm.state` CAS and the removal from this tree) and its message and
    /// time left are handed to the caller's paused list (`create_paused_bif_timer`). A timer
    /// whose timeout won the CAS is skipped, as `access_btm` returns -1 for it.
    // Port of erts/emulator/beam/erl_hl_timer.c:2874 (erts_pause_bif_timers,
    // add_bif_timer_to_worklist), :995 (create_paused_bif_timer), access_btm and
    // cancel_bif_timer, OTP-29.1.1.
    pub(crate) fn pause_all(&mut self, now: u64) -> Vec<PausedBtm<M>> {
        let mut worklist = Vec::new();
        self.for_each_node(|x| worklist.push(x));
        let mut paused = Vec::new();
        while let Some(x) = worklist.pop() {
            let node = node_ref(x);
            if !node.cancel() {
                continue;
            }
            let entry = node.timer_entry();
            let remaining = entry.deadline().saturating_sub(now);
            // cancel_bif_timer: the canceller that won the state CAS owns the message
            // (`free_message_buffer(tmr->btm.bp)` runs on its thread); the paused timer keeps it.
            let payload = entry
                .take_payload_after_state_change()
                .expect("an active BIF timer holds its message");
            self.delete(x);
            P::set_not_in_table(x);
            // The process tree's reference goes with the timer to its owner's cleanup.
            let timer = TimerPtr::from_entry(entry);
            paused.push(PausedBtm {
                remaining,
                payload,
                timer,
                sid: timer.sid(),
            });
        }
        paused
    }

    #[cfg(test)]
    pub(crate) fn entries(&self) -> Vec<(u64, usize)> {
        let mut result = Vec::new();
        self.for_each(|key, worker| result.push((key, worker)));
        result
    }

    /// Traverse each timer without an auxiliary stack.
    // Port of erts/emulator/beam/erl_rbtree.h (proc_btm_rbt_foreach), OTP-29.1.1.
    pub(crate) fn for_each(&self, mut op: impl FnMut(u64, usize)) {
        let mut node = self.root;
        if node.is_null() {
            return;
        }
        loop {
            while !P::left(node).is_null() {
                node = P::left(node);
            }
            let child = P::right(node);
            if !child.is_null() {
                node = child;
                continue;
            }
            loop {
                let entry = node_ref(node);
                op(
                    ref_key(entry.key, entry.worker & REF_KEY_FLAG != 0),
                    (entry.worker & !REF_KEY_FLAG) as usize,
                );
                let p = P::parent(node);
                if p.is_null() {
                    return;
                }
                let sibling = P::right(p);
                if !sibling.is_null() && sibling != node {
                    node = sibling;
                    break;
                }
                node = p;
            }
        }
    }
}

// Port of erts/emulator/beam/erl_rbtree.h (proc_btm_rbt_insert/delete), OTP-29.1.1.
fn node_key<M: SignalMessage>(node: *mut BifTimerNode<M>) -> [u32; 3] {
    node_ref(node).key
}

/// A linked node of the process tree, read under its BTM lock.
fn node_ref<'a, M: SignalMessage>(node: *mut BifTimerNode<M>) -> &'a BifTimerNode<M> {
    // SAFETY: callers pass a non-null node held by a live timer or reachable from the root of
    // a process tree whose BTM lock they hold; the tree reference keeps its timer allocated.
    unsafe { &*node }
}

// Port of erts/emulator/beam/erl_hl_timer.c:319-337 (refn_is_lt/refn_is_eq), OTP-29.1.1.
fn refn_is_lt(x: [u32; 3], y: [u32; 3]) -> bool {
    x[2] < y[2] || (x[2] == y[2] && (x[1] < y[1] || (x[1] == y[1] && x[0] < y[0])))
}

// Port of erts/emulator/beam/erl_bif_unique.h (erts_get_ref_numbers_value), OTP-29.1.1.
fn ref_key(words: [u32; 3], marked: bool) -> u64 {
    crate::unique::ordinary_ref_key(words) | (u64::from(marked) * super::REF_KEY_TIMER_BIT)
}

// Port of erts/emulator/beam/erl_bif_unique.h (erts_set_ref_numbers), OTP-29.1.1.
fn ref_words(key: u64) -> [u32; 3] {
    crate::unique::ordinary_ref_words(key & !super::REF_KEY_TIMER_BIT)
}

/// The `parent`/`left`/`right` links of one tree an `ErtsBifTimer` is in. The parent word
/// carries the colour in bit 0, as `ERTS_RBT_GET_PARENT`/`ERTS_RBT_IS_RED` read it.
pub(crate) struct RbLinks<M: SignalMessage> {
    parent: usize,
    left: *mut BifTimerNode<M>,
    right: *mut BifTimerNode<M>,
}

impl<M: SignalMessage> RbLinks<M> {
    const fn not_in_table() -> Self {
        Self {
            parent: BTM_NOT_IN_TREE,
            left: std::ptr::null_mut(),
            right: std::ptr::null_mut(),
        }
    }
}

/// One `erl_rbtree.h` instantiation over `ErtsBifTimer`: the instance names the link field
/// (`ERTS_RBT_GET_PARENT(T)` and friends), and the accessors below are the macros built on it.
// Port of erts/emulator/beam/erl_hl_timer.c:530-625 (the `btm` and `proc_btm` rbtree
// instances), OTP-29.1.1.
pub(crate) trait RbtInstance {
    /// The link field of this instance in `node`.
    fn links<M: SignalMessage>(node: *mut BifTimerNode<M>) -> *mut RbLinks<M>;

    fn parent<M: SignalMessage>(node: *mut BifTimerNode<M>) -> *mut BifTimerNode<M> {
        if node.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: non-null tree nodes stay allocated while they are linked.
        let parent = unsafe { (*Self::links(node)).parent };
        if parent == BTM_NOT_IN_TREE {
            std::ptr::null_mut()
        } else {
            (parent & !3) as *mut BifTimerNode<M>
        }
    }

    fn left<M: SignalMessage>(node: *mut BifTimerNode<M>) -> *mut BifTimerNode<M> {
        if node.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: non-null tree nodes stay allocated while they are linked.
        unsafe { (*Self::links(node)).left }
    }

    fn right<M: SignalMessage>(node: *mut BifTimerNode<M>) -> *mut BifTimerNode<M> {
        if node.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: non-null tree nodes stay allocated while they are linked.
        unsafe { (*Self::links(node)).right }
    }

    fn is_red<M: SignalMessage>(node: *mut BifTimerNode<M>) -> bool {
        // SAFETY: non-null tree nodes stay allocated while the tree's lock is held.
        !node.is_null() && unsafe { (*Self::links(node)).parent & 1 != 0 }
    }

    fn set_parent<M: SignalMessage>(node: *mut BifTimerNode<M>, value: *mut BifTimerNode<M>) {
        if !node.is_null() {
            // SAFETY: non-null tree nodes stay allocated while the tree's lock is held.
            unsafe {
                let links = Self::links(node);
                let flags = (*links).parent & 3;
                (*links).parent = value as usize | flags;
            }
        }
    }

    fn set_left<M: SignalMessage>(node: *mut BifTimerNode<M>, value: *mut BifTimerNode<M>) {
        if !node.is_null() {
            // SAFETY: non-null tree nodes stay allocated while the tree's lock is held.
            unsafe { (*Self::links(node)).left = value };
        }
    }

    fn set_right<M: SignalMessage>(node: *mut BifTimerNode<M>, value: *mut BifTimerNode<M>) {
        if !node.is_null() {
            // SAFETY: non-null tree nodes stay allocated while the tree's lock is held.
            unsafe { (*Self::links(node)).right = value };
        }
    }

    fn set_red<M: SignalMessage>(node: *mut BifTimerNode<M>, value: bool) {
        if !node.is_null() {
            // SAFETY: non-null tree nodes stay allocated while the tree's lock is held.
            unsafe {
                let links = Self::links(node);
                if value {
                    (*links).parent |= 1;
                } else {
                    (*links).parent &= !1;
                }
            }
        }
    }

    /// `ERTS_RBT_INIT_EMPTY_TNODE`: no parent, black, no children.
    fn init_empty_tnode<M: SignalMessage>(node: *mut BifTimerNode<M>) {
        // SAFETY: the caller holds a reference to the unlinked node it is about to insert.
        unsafe {
            let links = Self::links(node);
            (*links).parent = 0;
            (*links).left = std::ptr::null_mut();
            (*links).right = std::ptr::null_mut();
        }
    }

    /// `ERTS_RBT_PFIELD_NOT_IN_TABLE` written into this instance's parent field.
    fn set_not_in_table<M: SignalMessage>(node: *mut BifTimerNode<M>) {
        // SAFETY: the caller has just unlinked the node it holds a reference to.
        unsafe { (*Self::links(node)).parent = BTM_NOT_IN_TREE };
    }

    fn in_table<M: SignalMessage>(node: *mut BifTimerNode<M>) -> bool {
        // SAFETY: the caller holds a reference to the timer embedding the node.
        unsafe { (*Self::links(node)).parent != BTM_NOT_IN_TREE }
    }

    // Port of erts/emulator/beam/erl_rbtree.h (rbt_delete: the smallest node of a subtree),
    // OTP-29.1.1.
    fn minimum<M: SignalMessage>(mut node: *mut BifTimerNode<M>) -> *mut BifTimerNode<M> {
        while !Self::left(node).is_null() {
            node = Self::left(node);
        }
        node
    }
}

/// `proc_btm_rbt_*`: `Process.bif_timers`, links in `btm.proc_tree`, under `ERTS_PROC_LOCK_BTM`.
pub(crate) enum ProcBtmRbt {}

impl RbtInstance for ProcBtmRbt {
    fn links<M: SignalMessage>(node: *mut BifTimerNode<M>) -> *mut RbLinks<M> {
        // SAFETY: only the field address is taken; callers pass a live node.
        unsafe { &raw mut (*node).proc_tree }
    }
}

/// `btm_rbt_*`: `srv->btm_tree`, links in `btm.tree`, touched only by the owning scheduler.
pub(crate) enum BtmRbt {}

impl RbtInstance for BtmRbt {
    fn links<M: SignalMessage>(node: *mut BifTimerNode<M>) -> *mut RbLinks<M> {
        // SAFETY: only the field address is taken; callers pass a live node.
        unsafe { &raw mut (*node).tree }
    }
}

type P = ProcBtmRbt;

#[cfg(test)]
mod tests {
    use super::*;

    fn validate<M: SignalMessage>(
        node: *mut BifTimerNode<M>,
        low: Option<[u32; 3]>,
        high: Option<[u32; 3]>,
    ) -> (usize, usize) {
        if node.is_null() {
            return (1, 0);
        }
        let key = node_key(node);
        assert!(low.is_none_or(|bound| refn_is_lt(bound, key)));
        assert!(high.is_none_or(|bound| refn_is_lt(key, bound)));
        let l = P::left(node);
        let r = P::right(node);
        if P::is_red(node) {
            assert!(!P::is_red(l) && !P::is_red(r));
        }
        if !l.is_null() {
            assert_eq!(P::parent(l), node);
        }
        if !r.is_null() {
            assert_eq!(P::parent(r), node);
        }
        let (lb, ln) = validate(l, low, Some(key));
        let (rb, rn) = validate(r, Some(key), high);
        assert_eq!(lb, rb, "black height at key {key:?}");
        (lb + usize::from(!P::is_red(node)), ln + rn + 1)
    }

    fn validate_tree(tree: &BifTimerTree<u32>) {
        assert!(!P::is_red(tree.root));
        assert_eq!(P::parent(tree.root), std::ptr::null_mut());
        let count = validate(tree.root, None, None).1;
        assert_eq!(tree.len(), count);
        assert_eq!(tree.entries().len(), count);
    }

    fn post_order(node: *mut BifTimerNode<u32>, out: &mut Vec<u64>) {
        if node.is_null() {
            return;
        }
        post_order(P::left(node), out);
        post_order(P::right(node), out);
        let node_key = node_key(node);
        out.push(ref_key(node_key, false));
    }

    #[test]
    fn intrusive_process_tree_insert_delete_fixups_preserve_invariants() {
        let mut tree = BifTimerTree::<u32>::default();
        let mut nodes = (1..=2_000)
            .map(|key| BifTimerNode::new(key, key as usize % 8))
            .collect::<Vec<_>>();
        let mut order: Vec<usize> = (0..nodes.len()).collect();
        let mut seed = 0x1234_5678_u64;
        for i in (1..order.len()).rev() {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            order.swap(i, seed as usize % (i + 1));
        }
        for &index in &order {
            tree.insert(nodes[index].as_mut());
            validate_tree(&tree);
        }
        for &index in order.iter().rev() {
            tree.remove(nodes[index].as_mut());
            validate_tree(&tree);
        }
        assert_eq!(tree.len(), 0);
    }

    #[test]
    fn process_tree_destroy_walk_resumes_at_the_saved_post_order_cursor() {
        let mut tree = BifTimerTree::<u32>::default();
        // exit_cancel reads the containing timer's `roflgs`: the nodes live in timers.
        let mut entries = (1..=127u64)
            .map(|key| {
                let mut entry = Entry::<u32>::new();
                entry.as_mut().initialize(
                    key,
                    100,
                    false,
                    key as usize % 8 + 1,
                    TimerPayload::Message(crate::Pid::new(3, 1), 0, false),
                    None,
                );
                entry
            })
            .collect::<Vec<_>>();
        for (index, entry) in entries.iter_mut().enumerate() {
            tree.insert(entry.as_mut().bif_node());
            assert_eq!(index + 1, tree.len());
        }

        let mut expected = Vec::new();
        post_order(tree.root, &mut expected);
        let mut actual = Vec::new();
        let mut cancel = |mut node: Pin<&mut BifTimerNode<u32>>| {
            let key = ref_key(node.key, false);
            let (timer, sid, canceled) = node.as_mut().exit_cancel();
            assert!(canceled);
            assert_eq!(sid, key as usize % 8 + 1);
            assert_eq!(timer.get().id(), key);
            actual.push(key);
        };
        let mut state = BifTimerYieldCursor::default();
        let mut complete = tree.foreach_destroy_yielding(&mut state, 0, |node, _| {
            cancel(node);
            80
        }) > 0;
        while !complete {
            complete = tree.foreach_destroy_yielding(&mut state, 80, |node, _| {
                cancel(node);
                80
            }) > 0;
        }
        assert_eq!(actual, expected);
        assert!(tree.root.is_null());
        assert!(state.x.is_null());
        assert!(!state.up);
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (erts_pause_bif_timers, access_btm), OTP-29.1.1:
    // the pause takes every active timer out of the tree with its message; a timer whose
    // timeout already won the state CAS stays with its owner.
    #[test]
    fn pause_takes_active_timers_and_their_messages_out_of_the_process_tree() {
        let pid = crate::Pid::new(3, 1);
        let mut entries = (1..=5u64)
            .map(|key| {
                let mut entry = Entry::<u32>::new();
                entry.as_mut().initialize(
                    key | super::super::REF_KEY_TIMER_BIT,
                    100 + key,
                    false,
                    3,
                    TimerPayload::Message(pid, key as u32, true),
                    None,
                );
                entry
            })
            .collect::<Vec<_>>();
        let mut tree = BifTimerTree::<u32>::default();
        for entry in &mut entries {
            entry.as_ref().get_ref().retain_bif_reference();
            tree.insert(entry.as_mut().bif_node());
        }
        assert!(entries[2].as_ref().bif_node_ref().time_out());

        let mut paused = tree.pause_all(100);
        paused.sort_by_key(|timer| timer.remaining);
        let got = paused
            .iter()
            .map(|timer| {
                let TimerPayload::Message(_, message, _) = &timer.payload else {
                    panic!("a BIF timer carries a message");
                };
                (timer.remaining, *message, timer.timer.to_word(), timer.sid)
            })
            .collect::<Vec<_>>();
        let word = |entry: &Pin<Box<Entry<u32>>>| {
            std::ptr::from_ref(entry.as_ref().get_ref()).expose_provenance() as u64
        };
        let expected =
            [1usize, 2, 4, 5].map(|key| (key as u64, key as u32, word(&entries[key - 1]), 3));
        similar_asserts::assert_eq!(got, expected);
        assert_eq!(
            tree.entries(),
            vec![(3 | super::super::REF_KEY_TIMER_BIT, 2)]
        );
        for (index, entry) in entries.iter().enumerate() {
            // The wheel reference remains; a canceled one passes its tree reference on to the
            // owner's cleanup (queue_canceled_timer).
            assert_eq!(entry.as_ref().get_ref().references(), 2);
            assert_eq!(entry.as_ref().get_ref().payload().is_some(), index == 2);
        }
        tree.remove(entries[2].as_mut().bif_node());
    }

    #[test]
    fn wheel_and_process_tree_references_keep_the_embedded_node_alive() {
        let mut entry = Entry::<u32>::new();
        entry.as_mut().initialize(
            17,
            100,
            false,
            1,
            TimerPayload::Message(crate::Pid::new(3, 1), 1, false),
            None,
        );
        entry.as_ref().get_ref().retain_bif_reference();

        assert!(!entry.as_ref().get_ref().release_wheel_reference());
        assert!(entry.as_ref().bif_node_ref().release_timer_btm_reference());
        assert_eq!(entry.as_ref().get_ref().references(), 0);
    }
}
