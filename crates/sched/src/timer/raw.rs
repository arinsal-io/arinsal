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

use arinsal_alloc::sspa::SspaPool;
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType, fix_alloc_payload_at, fix_free_payload_at};
use arinsal_term::Atom;

use crate::thr_progress::ErtsThrPrgrLaterOp;
use crate::{
    ErtsSchedulerData, ProcRef, Scheduler, Task, TimerCallback,
    thr_progress::{ManagedThread, ThrProgress},
    twheel::TWheelTimer,
};

use super::cq::{CanceledQueueHead, CanceledTimerQueue};

// Port of erts/emulator/beam/erl_hl_timer.c:98-108 (ERTS_TMR_ROFLG_*), OTP-29.1.1: the low
// bits of `roflgs` are the id of the scheduler whose service owns the timer.
const ERTS_TMR_ROFLG_HLT: u32 = 1 << 11;
const ERTS_TMR_ROFLG_BIF_TMR: u32 = 1 << 12;
const ERTS_TMR_ROFLG_PRE_ALC: u32 = 1 << 13;
const ERTS_TMR_ROFLG_REG_NAME: u32 = 1 << 14;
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
pub(super) fn init_bif_timer_pre_alloc<T: Task>(schedulers: usize) {
    let size = if cfg!(debug_assertions) {
        BIF_TIMER_PREALC_SZ / 10 + 10
    } else {
        BIF_TIMER_PREALC_SZ
    };
    let pool = SspaPool::new(std::mem::size_of::<BifEntry<T>>(), size, schedulers)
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
#[derive(Clone, Copy)]
union TimerData {
    arg: usize,
    next: *mut (),
}

/// `head.receiver`: the member `roflgs` names.
#[repr(C)]
#[derive(Clone, Copy)]
union TimerReceiver {
    /// `Process *`, holding one reference (`ProcRef::into_raw`).
    proc_: *mut (),
    /// `Port *`; its reference is `Entry::port_owner`.
    port: *mut (),
    /// The registered name of a BIF timer (`ERTS_TMR_ROFLG_REG_NAME`).
    name: Atom,
    /// `void (*callback)(void *)`, called with `u.arg`.
    callback: TimerCallback,
}

/// The `ErtsTmrHead` prefix of every timer.
// Port of erts/emulator/beam/erl_hl_timer.c (ErtsTmrHead), OTP-29.1.1.
#[repr(C)]
pub(super) struct TimerHead {
    roflgs: Cell<u32>,
    refc: AtomicU32,
    u: UnsafeCell<TimerData>,
    receiver: Cell<TimerReceiver>,
}

impl TimerHead {
    pub(super) fn new() -> Self {
        Self {
            roflgs: Cell::new(0),
            refc: AtomicU32::new(0),
            u: UnsafeCell::new(TimerData { arg: 0 }),
            receiver: Cell::new(TimerReceiver {
                proc_: std::ptr::null_mut(),
            }),
        }
    }

    fn has(&self, flag: u32) -> bool {
        self.roflgs.get() & flag != 0
    }

    fn set_flag(&self, flag: u32) {
        self.roflgs.set(self.roflgs.get() | flag);
    }

    /// `head.receiver.proc`; null while a BIF timer has none.
    fn receiver_proc(&self) -> *mut () {
        debug_assert!(self.has(ERTS_TMR_ROFLG_PROC));
        // SAFETY: `ERTS_TMR_ROFLG_PROC` names the `proc_` member, written with the head.
        unsafe { self.receiver.get().proc_ }
    }

    fn set_receiver_proc(&self, proc_: *mut ()) {
        self.receiver.set(TimerReceiver { proc_ });
    }

    fn receiver_port(&self) -> *mut () {
        debug_assert!(self.has(ERTS_TMR_ROFLG_PORT));
        // SAFETY: `ERTS_TMR_ROFLG_PORT` names the `port` member, written with the head.
        unsafe { self.receiver.get().port }
    }

    fn receiver_name(&self) -> Atom {
        debug_assert!(self.has(ERTS_TMR_ROFLG_REG_NAME));
        // SAFETY: `ERTS_TMR_ROFLG_REG_NAME` names the `name` member, written with the head.
        unsafe { self.receiver.get().name }
    }

    fn callback(&self) -> (TimerCallback, usize) {
        debug_assert!(self.has(ERTS_TMR_ROFLG_CALLBACK));
        // SAFETY: `ERTS_TMR_ROFLG_CALLBACK` names the `callback` member and `u.arg`; a
        // callback timer is never queued, so `u` still holds its argument.
        unsafe { (self.receiver.get().callback, (*self.u.get()).arg) }
    }

    fn arg(&self) -> usize {
        // SAFETY: only read for a timer not linked in the canceled queue, where `u` is `arg`.
        unsafe { (*self.u.get()).arg }
    }

    fn set_arg(&self, arg: usize) {
        // SAFETY: written only while the timer is unpublished.
        unsafe { *self.u.get() = TimerData { arg } };
    }

    fn set_reference_count(&self, references: u32) {
        self.refc.store(references, Ordering::Relaxed);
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
        unsafe { AtomicPtr::from_ptr(self.u.get().cast::<*mut ()>()) }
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
}

/// Accesses the timer service embedded in its scheduler data.
///
/// Port of erts/emulator/beam/erl_process.h (`ErtsSchedulerData.timer_wheel`), OTP-29.1.1.
/// The scheduler thread is the sole owner. Timer callbacks that create a timer reach the
/// wheel through [`TimerWalk`] instead of acquiring this pointer again.
pub(crate) fn with_scheduler_timer_service<T: Task, R>(
    service: &crate::TimerService<T>,
    f: impl FnOnce(&mut crate::Wheel<T>) -> R,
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
pub(crate) struct TimerWalk<T: Task> {
    wheel: Cell<Option<LentWheel<T>>>,
}

/// `esdp->timer_wheel` split as the walk holds it: the wheel and the service data.
type LentWheel<T> = (
    NonNull<crate::twheel::TimerWheel>,
    NonNull<super::WheelData<T>>,
);

impl<T: Task> TimerWalk<T> {
    pub(crate) const fn new() -> Self {
        Self {
            wheel: Cell::new(None),
        }
    }

    /// Runs one timeout with the walk's wheel lent to it.
    pub(crate) fn enter<R>(
        &self,
        tw: &mut crate::twheel::TimerWheel,
        data: &mut super::WheelData<T>,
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
        f: impl FnOnce(&mut crate::twheel::TimerWheel, &mut super::WheelData<T>) -> R,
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

const BIF_TIMER_ACTIVE: u32 = 0;
const BIF_TIMER_CANCELED: u32 = 1;
const BIF_TIMER_TIMED_OUT: u32 = 2;
const BTM_NOT_IN_TREE: usize = usize::MAX;

/// The `btm` part of `ErtsBifTimer`.
// Port of erts/emulator/beam/erl_hl_timer.c (struct ErtsBifTimer_), OTP-29.1.1.
pub(crate) struct BifTimerNode<T: Task> {
    state: AtomicU32,
    refn: [u32; 3],
    /// `btm.proc_tree`: the receiver's `bif_timers` links.
    proc_tree: RbLinks<T>,
    /// `btm.tree`: the owning service's `btm_tree` links.
    tree: RbLinks<T>,
    /// `btm.message` with its heap fragment `btm.bp`.
    message: UnsafeCell<Option<T::Message>>,
    _pinned: PhantomPinned,
}

impl<T: Task> BifTimerNode<T> {
    fn new(key: u64, message: Option<T::Message>) -> Self {
        Self {
            state: AtomicU32::new(BIF_TIMER_ACTIVE),
            refn: ref_words(key),
            proc_tree: RbLinks::not_in_table(),
            tree: RbLinks::not_in_table(),
            message: UnsafeCell::new(message),
            _pinned: PhantomPinned,
        }
    }

    /// Mark the process-tree half destroyed and return its containing timer, its
    /// owner's scheduler id (`roflgs & ERTS_TMR_ROFLG_SID_MASK`) and whether this cancel won.
    // Port of erts/emulator/beam/erl_hl_timer.c (exit_cancel_bif_timer), OTP-29.1.1.
    pub(crate) fn exit_cancel(self: Pin<&mut Self>) -> (TimerPtr<T>, usize, bool) {
        // SAFETY: the process BTM lock protects the intrusive links.
        let node = unsafe { self.get_unchecked_mut() };
        debug_assert_ne!(node.proc_tree.parent, BTM_NOT_IN_TREE);
        let timer = TimerPtr::of_bif_node(std::ptr::from_mut(node));
        let sid = timer.sid();
        let canceled = node.cancel();
        node.proc_tree.parent = BTM_NOT_IN_TREE;
        if canceled {
            drop(node.take_message());
        }
        (timer, sid, canceled)
    }

    /// The process tree dropped the last reference to its timer, which the wheel already let
    /// go (`exit_cancel_bif_timer` on a timer that timed out or was canceled while its
    /// receiver exited).
    // Port of erts/emulator/beam/erl_hl_timer.c (exit_cancel_bif_timer -> tw_timer_dec_refc ->
    // schedule_tw_timer_destroy, hl_timer_dec_refc -> schedule_hl_timer_destroy), OTP-29.1.1.
    pub(crate) fn destroy_released_timer(self: Pin<&mut Self>, schedule: ScheduleLaterCleanup) {
        // SAFETY: the caller dropped the last reference, so no other thread reaches the timer.
        let node = unsafe { self.get_unchecked_mut() };
        debug_assert!(!BtmRbt::in_table(std::ptr::from_mut(node)));
        let timer = TimerPtr::of_bif_node(std::ptr::from_mut(node));
        debug_assert_eq!(timer.get().references(), 0);
        timer.schedule_destroy(schedule);
    }

    /// Release the process-tree reference from the containing timer.
    // Port of erts/emulator/beam/erl_hl_timer.c (timer_pre_dec_refc, tw_timer_dec_refc,
    // hl_timer_dec_refc), OTP-29.1.1.
    pub(crate) fn release_timer_btm_reference(self: Pin<&Self>) -> bool {
        let node = std::ptr::from_ref(self.get_ref()).cast_mut();
        TimerPtr::of_bif_node(node).get().release_reference()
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

    /// The message of a timer whose `btm.state` the caller moved from active.
    pub(super) fn take_message(&self) -> Option<T::Message> {
        // SAFETY: only the winner of the state CAS (or the creator of a never published
        // timer) takes the message. Debug readers hold a thread-progress block.
        unsafe { (*self.message.get()).take() }
    }

    pub(super) fn message(&self) -> Option<&T::Message> {
        // SAFETY: read by the debug walk under a thread-progress block.
        unsafe { (*self.message.get()).as_ref() }
    }
}

/// `aux_work_tmo->timer`: one wheel timer, not an `ErtsTimer`, set by `start_aux_work_timer`
/// on a scheduler's wheel with `aux_work_timeout` as its callback.
// Port of erts/emulator/beam/erl_process.c (ErtsAuxWorkTmo, start_aux_work_timer),
// OTP-29.1.1.
pub(crate) struct AuxWorkTmoTimer(Pin<Box<TWheelTimer>>);

// SAFETY: `aux_work_tmo.refc` lets one scheduler at a time arm the timer, and only the
// scheduler whose wheel holds it touches it until it fires.
unsafe impl Send for AuxWorkTmoTimer {}
// SAFETY: as for `Send`.
unsafe impl Sync for AuxWorkTmoTimer {}

impl AuxWorkTmoTimer {
    pub(crate) fn new() -> Self {
        Self(Box::pin(TWheelTimer::new()))
    }

    /// `erts_twheel_set_timer(esdp->timer_wheel, &aux_work_tmo->timer, aux_work_timeout, ..)`.
    pub(crate) fn set<T: Task>(
        &self,
        wheel: &mut crate::twheel::TimerWheel,
        inner: &crate::Inner<T>,
        pos: u64,
    ) {
        wheel.set_timer(
            self.0.as_ref(),
            aux_work_timeout::<T>,
            std::ptr::from_ref(inner).cast_mut().cast(),
            pos.min(i64::MAX as u64) as i64,
        );
    }
}

// Port of erts/emulator/beam/erl_process.c (aux_work_timeout), OTP-29.1.1.
fn aux_work_timeout<T: Task>(
    wheel: &mut crate::twheel::TimerWheel,
    _esdp: &mut dyn crate::twheel::TimeoutContext,
    arg: *mut (),
) {
    // SAFETY: `set` stored the `Inner` whose scheduler thread runs this wheel; the thread
    // holds it for as long as it bumps the wheel.
    let inner = unsafe { &*arg.cast::<crate::Inner<T>>() };
    inner.aux_work_timeout(wheel);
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
        let timer = super::TimerPtr::<PortTask>::create(false, 1, 0);
        timer.set_port_receiver(receiver);
        assert!(timer.port_timeout());
        similar_asserts::assert_eq!(crate::timer_test_support::port_timeout(), (pointer, 73));
        timer.destroy();
    }

    /// A task type for the port timer's allocation.
    struct PortTask {
        id: u64,
    }

    impl crate::Task for PortTask {
        type Message = u32;
        type SchedulerData = ();
        const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, id);
        fn common_id_mut(&mut self) -> &mut u64 {
            &mut self.id
        }
        fn run(
            _: &mut crate::CP<'_, Self>,
            _: &crate::ErtsSchedulerData<Self>,
            _: u32,
            _: &mut u32,
        ) {
            unreachable!("a timer test task never runs")
        }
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
pub(crate) struct TimerPtr<T: Task>(NonNull<Entry<T>>);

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

impl<T: Task> Clone for TimerPtr<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: Task> Copy for TimerPtr<T> {}

impl<T: Task> PartialEq for TimerPtr<T> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<T: Task> Eq for TimerPtr<T> {}

impl<T: Task> std::fmt::Debug for TimerPtr<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "TimerPtr({:p})", self.0)
    }
}

impl<T: Task> TimerPtr<T> {
    /// The allocation and common head of `create_tw_timer` / `create_hl_timer` for a
    /// receive, port or callback timer: an `ERTS_ALC_T_LL_PTIMER` or
    /// `ERTS_ALC_T_HL_PTIMER` block. The caller sets the receiver.
    // Port of erts/emulator/beam/erl_hl_timer.c (create_tw_timer, create_hl_timer), OTP-29.1.1.
    pub(super) fn create(hlt: bool, sid: usize, timeout: u64) -> Self {
        let ty = if hlt {
            ErtsAlcType::HL_PTIMER
        } else {
            ErtsAlcType::LL_PTIMER
        };
        let bytes = std::mem::size_of::<Entry<T>>();
        let raw = fix_alloc_payload_at(arinsal_alloc::thread_alloc_ix(), ty, bytes)
            .expect("ERTS_ALC_T_PTIMER allocation")
            .cast::<Entry<T>>();
        // SAFETY: the block has the timer's size; it is initialized before its address is
        // published.
        unsafe { raw.write(Entry::empty()) };
        let timer = Self(NonNull::new(raw).expect("timer allocator returned a non-null block"));
        timer.init_head(hlt, sid, timeout, 0);
        timer
    }

    /// The same for a BIF timer: a `bif_timer_pre` block for a short timer, any other, or
    /// one finding the pool empty, an `ERTS_ALC_T_BIF_TIMER` block. `init_btm_specifics`
    /// writes `btm.refn`, `btm.message` and the active state; `name` is the registered name
    /// receiver, else the receiver is a process whose `Process *` the caller sets.
    // Port of erts/emulator/beam/erl_hl_timer.c (create_tw_timer, create_hl_timer,
    // init_btm_specifics), OTP-29.1.1.
    pub(super) fn create_bif(
        hlt: bool,
        short_time: bool,
        sid: usize,
        timeout: u64,
        name: Option<Atom>,
        refn: u64,
        message: T::Message,
    ) -> Self {
        // Pool blocks are 8-byte aligned.
        const { assert!(std::mem::align_of::<BifEntry<T>>() <= 8) };
        let bytes = std::mem::size_of::<BifEntry<T>>();
        let pre = short_time.then(|| bif_timer_pre_alloc(bytes)).flatten();
        let raw = match pre {
            Some(block) => block.as_ptr().cast::<BifEntry<T>>(),
            None => fix_alloc_payload_at(
                arinsal_alloc::thread_alloc_ix(),
                ErtsAlcType::BIF_TIMER,
                bytes,
            )
            .expect("ERTS_ALC_T_BIF_TIMER allocation")
            .cast::<BifEntry<T>>(),
        };
        // SAFETY: either allocator returned aligned storage of the timer size; the timer is
        // initialized before its address is published to the wheel or BTM tree.
        unsafe {
            raw.write(BifEntry {
                tmr: Entry::empty(),
                btm: BifTimerNode::new(refn, Some(message)),
            });
        }
        // `repr(C)`: the common part is the first member.
        let timer = Self(NonNull::new(raw.cast()).expect("allocated timer"));
        let mut flags = ERTS_TMR_ROFLG_BIF_TMR;
        if pre.is_some() {
            flags |= ERTS_TMR_ROFLG_PRE_ALC;
        }
        timer.init_head(hlt, sid, timeout, flags);
        let head = &timer.get().head;
        match name {
            Some(name) => {
                head.set_flag(ERTS_TMR_ROFLG_REG_NAME);
                head.receiver.set(TimerReceiver { name });
                head.set_reference_count(1);
            }
            None => {
                // One reference for the wheel, one for the receiver's tree.
                head.set_flag(ERTS_TMR_ROFLG_PROC);
                head.set_reference_count(2);
            }
        }
        timer
    }

    fn init_head(self, hlt: bool, sid: usize, timeout: u64, flags: u32) {
        debug_assert!(sid as u32 <= ERTS_TMR_ROFLG_SID_MASK);
        let entry = self.get();
        entry
            .head
            .roflgs
            .set(sid as u32 | flags | if hlt { ERTS_TMR_ROFLG_HLT } else { 0 });
        entry.head.set_reference_count(1);
        entry.timeout.set(timeout);
    }

    /// `ERTS_TMR_PROC`: `receiver.proc = c_p` with a reference (`ProcRef::into_raw`), one
    /// timer reference for the wheel and one for `c_p->common.timer`.
    pub(super) fn set_proc_receiver(self, proc_: *mut ()) {
        let head = &self.get().head;
        head.set_flag(ERTS_TMR_ROFLG_PROC);
        head.set_receiver_proc(proc_);
        head.set_reference_count(2);
    }

    /// `ERTS_TMR_PORT`: `receiver.port`, one reference for the wheel and one for
    /// `prt->common.timer`.
    pub(super) fn set_port_receiver(self, receiver: PortTimerReceiver) {
        let entry = self.get();
        let (port, epoch, owner) = receiver.into_parts();
        entry.head.set_flag(ERTS_TMR_ROFLG_PORT);
        entry.head.set_arg(epoch as usize);
        entry.head.receiver.set(TimerReceiver {
            port: port.as_ptr(),
        });
        // SAFETY: the timer is unpublished.
        unsafe { *entry.port_owner.get() = Some(owner) };
        entry.head.set_reference_count(2);
    }

    /// `ERTS_TMR_CALLBACK`: `receiver.callback` and `u.arg`.
    pub(super) fn set_callback(self, callback: TimerCallback, arg: usize) {
        let head = &self.get().head;
        head.set_flag(ERTS_TMR_ROFLG_CALLBACK);
        head.set_arg(arg);
        head.receiver.set(TimerReceiver { callback });
    }

    pub(crate) fn is_bif_timer(self) -> bool {
        self.get().head.has(ERTS_TMR_ROFLG_BIF_TMR)
    }

    pub(crate) fn is_proc_timer(self) -> bool {
        self.get().head.has(ERTS_TMR_ROFLG_PROC)
    }

    pub(crate) fn is_port_timer(self) -> bool {
        self.get().head.has(ERTS_TMR_ROFLG_PORT)
    }

    pub(super) fn hlt(self) -> bool {
        self.get().head.has(ERTS_TMR_ROFLG_HLT)
    }

    /// `tmr->head.receiver.name` of a BIF timer set to a registered name.
    pub(crate) fn receiver_name(self) -> Option<Atom> {
        let head = &self.get().head;
        head.has(ERTS_TMR_ROFLG_REG_NAME)
            .then(|| head.receiver_name())
    }

    /// `tmr->head.receiver.proc`, borrowed under the timer's reference.
    // Port of erts/emulator/beam/erl_hl_timer.c (bif_timer_timeout, tw_proc_timeout,
    // cancel_bif_timer: `proc = tmr->head.receiver.proc`), OTP-29.1.1.
    pub(crate) fn with_receiver_proc<R>(self, f: impl FnOnce(&ProcRef<T>) -> R) -> Option<R> {
        let head = &self.get().head;
        if !head.has(ERTS_TMR_ROFLG_PROC) {
            return None;
        }
        let raw = head.receiver_proc();
        if raw.is_null() {
            return None;
        }
        // SAFETY: the word holds a `ProcRef<T>` reference given up by `into_raw`, kept until
        // the timer's destroy is scheduled, which the caller's timer reference precedes.
        Some(unsafe { ProcRef::<T>::with_borrowed(raw, f) })
    }

    /// `tmr->head.receiver.proc = proc` with `ERTS_P2P_FLG_INC_REFC`.
    pub(crate) fn set_bif_receiver(self, process: ProcRef<T>) {
        self.get().head.set_receiver_proc(process.into_raw());
    }

    /// `port_timeout_common(tmr->head.receiver.port, tmr)`: `true` when the timeout won
    /// `prt->common.timer`.
    // Port of erts/emulator/beam/erl_hl_timer.c (port_timeout_common), OTP-29.1.1.
    pub(crate) fn port_timeout(self) -> bool {
        unsafe extern "Rust" {
            fn erts_port_timeout_proc(port: *mut (), epoch: u64, tmr: u64) -> bool;
        }
        let head = &self.get().head;
        let (port, epoch) = (head.receiver_port(), head.arg() as u64);
        // SAFETY: `set_port_receiver` stored the live port header; `port_owner` keeps it
        // alive until the timer's destroy is scheduled.
        unsafe { erts_port_timeout_proc(port, epoch, self.to_word()) }
    }

    /// `(*tmr->head.receiver.callback)(tmr->head.u.arg)`.
    pub(crate) fn run_callback(self) {
        let (callback, arg) = self.get().head.callback();
        callback(arg);
    }

    /// "Reference to process/port can be dropped at once."
    // Port of erts/emulator/beam/erl_hl_timer.c (schedule_tw_timer_destroy,
    // schedule_hl_timer_destroy), OTP-29.1.1.
    fn drop_receiver(self) {
        let entry = self.get();
        if entry.head.has(ERTS_TMR_ROFLG_PROC) {
            let raw = entry.head.receiver_proc();
            if !raw.is_null() {
                entry.head.set_receiver_proc(std::ptr::null_mut());
                // SAFETY: the word held the reference `into_raw` gave up; taken back once.
                drop(unsafe { ProcRef::<T>::from_raw(raw) });
            }
        } else if entry.head.has(ERTS_TMR_ROFLG_PORT) {
            // SAFETY: only the thread retiring the timer reaches the port reference.
            unsafe { (*entry.port_owner.get()).take() };
        }
    }

    /// The timer as the `arg` of its wheel timer (`tw_tmr.arg = tmr`).
    pub(super) fn as_arg(self) -> *mut () {
        self.0.as_ptr().cast()
    }

    /// The reference key (`btm.refn`) of a BIF timer.
    #[cfg(test)]
    pub(crate) fn refn_value(self) -> u64 {
        ref_key(self.btm().refn)
    }

    /// `tmr->head.roflgs & ERTS_TMR_ROFLG_SID_MASK`: the scheduler whose service owns the
    /// timer. `roflgs` is written before the timer is published and never changes after.
    pub(crate) fn sid(self) -> usize {
        (self.get().head.roflgs.get() & ERTS_TMR_ROFLG_SID_MASK) as usize
    }

    /// The timer as the word a handle stores (`(erts_aint_t) tmr` in `c_p->common.timer`).
    pub(crate) fn to_word(self) -> u64 {
        self.0.as_ptr().expose_provenance() as u64
    }

    /// The timer a handle word names. The handle holds a reference, so the timer is live.
    pub(crate) fn from_word(word: u64) -> Self {
        Self::from_arg(std::ptr::with_exposed_provenance_mut(word as usize))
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

    /// `(ErtsBifTimer *) tmr`.
    fn bif_ptr(self) -> *mut BifEntry<T> {
        debug_assert!(self.is_bif_timer());
        self.0.as_ptr().cast()
    }

    /// `&tmr->btm`: the BIF-timer part, linked into both trees.
    pub(super) fn bif_node_ptr(self) -> *mut BifTimerNode<T> {
        // SAFETY: only the field address of the live BIF timer allocation is taken.
        unsafe { &raw mut (*self.bif_ptr()).btm }
    }

    /// `tmr->btm` of a BIF timer.
    pub(crate) fn btm<'a>(self) -> Pin<&'a BifTimerNode<T>> {
        // SAFETY: the node is embedded in the pinned, live BIF timer allocation.
        unsafe { Pin::new_unchecked(&*self.bif_node_ptr()) }
    }

    /// `&tmr->btm` for the process tree, under the receiver's BTM lock.
    pub(super) fn btm_mut<'a>(self) -> Pin<&'a mut BifTimerNode<T>> {
        // SAFETY: as `btm`; the tree links are only touched under their lock.
        unsafe { Pin::new_unchecked(&mut *self.bif_node_ptr()) }
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (cancel_bif_timer), OTP-29.1.1: the removal
    // from the receiver's tree under its BTM lock.
    pub(super) fn unlink_bif_target(self) -> bool {
        self.with_receiver_proc(|process| {
            let exiting =
                process.input.state().load(Ordering::Acquire) & crate::psflg::EXITING != 0;
            let mut btm = process.lock_btm();
            !exiting && btm.tree.delete_timer(self)
        })
        .unwrap_or(false)
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (access_btm, cancel_bif_timer), OTP-29.1.1.
    pub(crate) fn access_btm(self, cancel: bool, now: impl FnOnce() -> u64) -> Option<(u64, bool)> {
        let entry = self.get();
        let timeout = if self.hlt() {
            entry.timeout()
        } else {
            entry.tw().read_timeout() as u64
        };
        let node = self.btm();
        let unlinked = if cancel {
            if !node.cancel() {
                return None;
            }
            drop(node.take_message());
            self.unlink_bif_target()
        } else {
            if !node.is_active() {
                return None;
            }
            false
        };
        Some((timeout.saturating_sub(now()), unlinked))
    }

    /// The timer a tree node is embedded in (`ErtsBifTimer *` is the node's container).
    fn of_bif_node(node: *mut BifTimerNode<T>) -> Self {
        let offset = std::mem::offset_of!(BifEntry<T>, btm);
        let entry = node.cast::<u8>().wrapping_sub(offset).cast::<Entry<T>>();
        Self(NonNull::new(entry).expect("a tree node is embedded in a timer"))
    }

    fn queue_link(self) -> *mut () {
        self.0.as_ptr().cast()
    }
    /// The live timer. The owning service holds a reference to it for as long as it reaches it
    /// through its wheel, time tree or BTM tree.
    pub(super) fn get<'a>(self) -> Pin<&'a Entry<T>> {
        // SAFETY: the allocation is pinned and stays live until its destroy later-op runs,
        // which is scheduled only after the last reference is gone.
        unsafe { Pin::new_unchecked(&*self.0.as_ptr()) }
    }

    /// The last reference is gone: free the timer once every thread that may still read it
    /// (a remote canceller after its `refc` decrement) has passed thread progress.
    // Port of erts/emulator/beam/erl_hl_timer.c (schedule_tw_timer_destroy,
    // schedule_hl_timer_destroy), OTP-29.1.1.
    pub(super) fn schedule_destroy(self, schedule: ScheduleLaterCleanup) {
        self.drop_receiver();
        let lop = self.get().cleanup.get();
        let size = if self.is_bif_timer() {
            std::mem::size_of::<BifEntry<T>>()
        } else {
            std::mem::size_of::<Entry<T>>()
        };
        let scheduled = schedule(scheduled_timer_destroy::<T>, self.as_arg(), lop, size);
        assert!(scheduled, "a timer is destroyed on a scheduler thread");
    }

    /// Destroys a timer that was never shared or whose scheduler has stopped.
    pub(super) fn destroy(self) {
        self.drop_receiver();
        scheduled_timer_destroy::<T>(self.as_arg());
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

    fn with_head_mut<T: Task>(
        &self,
        owner: &crate::TimerService<T>,
        f: impl FnOnce(&mut CanceledQueueHead),
    ) {
        assert!(std::ptr::eq(self, &owner.canceled_queue));
        let head = self.head.get();
        // SAFETY: the owner is the timer service embedded in one scheduler's data. Its wheel
        // contains an UnsafeCell and makes the service !Sync; only that scheduler calls these
        // private operations, and their closures do not re-enter while the head is borrowed.
        f(unsafe { &mut *head });
    }

    fn next<T: Task>(&self, node: *mut ()) -> &AtomicPtr<()> {
        if node == self.marker() {
            self.tail.marker.queue_next()
        } else {
            TimerPtr::<T>::from_arg(node)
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
pub(super) fn cq_enqueue<T: Task>(
    cq: &CanceledTimerQueue,
    timer: TimerPtr<T>,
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
    let itmp = cq.next::<T>(enq).compare_exchange(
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
            .next::<T>(enq)
            .compare_exchange(itmp, this, Ordering::Release, Ordering::Relaxed)
        {
            Ok(_) => return false,
            Err(itmp2) => {
                if i & 1 == 0 {
                    itmp = itmp2;
                } else {
                    enq = itmp2;
                    itmp = cq.next::<T>(enq).load(Ordering::Acquire);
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
fn check_insert_marker<T: Task>(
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
            .next::<T>(last)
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
fn cq_dequeue<T: Task>(
    cq: &CanceledTimerQueue,
    owner: &crate::TimerService<T>,
) -> Option<TimerPtr<T>> {
    let mut result = None;
    cq.with_head_mut(owner, |head| {
        if head.first == head.unref_end {
            return;
        }

        let mut timer = head.first;
        if timer == cq.marker() {
            assert_ne!(head.used_marker, 0);
            head.used_marker = 0;
            timer = cq.next::<T>(timer).load(Ordering::Relaxed);
            if timer == head.unref_end {
                head.first = timer;
                return;
            }
        }

        head.first = cq.next::<T>(timer).load(Ordering::Relaxed);
        assert!(!head.first.is_null());
        result = Some(TimerPtr::from_arg(timer));
    });
    result
}

// Port of erts/emulator/beam/erl_hl_timer.c:1660-1687 (cq_check_incoming), OTP-29.1.1.
fn cq_check_incoming<T: Task>(
    cq: &CanceledTimerQueue,
    owner: &crate::TimerService<T>,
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
            ilast = check_insert_marker::<T>(cq, head, ilast);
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
fn store_earliest_thr_prgr<T: Task>(
    previous: &mut Option<u64>,
    cq: &CanceledTimerQueue,
    owner: &crate::TimerService<T>,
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
pub(crate) fn handle_canceled_queue<T: Task>(
    cq: &CanceledTimerQueue,
    owner: &crate::TimerService<T>,
    progress: &ThrProgress,
    managed: &ManagedThread,
    use_limit: bool,
    ops_limit: usize,
    mut cleanup: impl FnMut(TimerPtr<T>),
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
            let need_progress = cq_check_incoming::<T>(cq, owner, progress, managed);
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
        let need_progress = cq_check_incoming::<T>(cq, owner, progress, managed);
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
    timer: TimerPtr<T>,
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
fn scheduled_timer_destroy<T: Task>(data: *mut ()) {
    let timer = TimerPtr::<T>::from_arg(data);
    let head = &timer.get().head;
    let (btm, hlt, pre) = (
        head.has(ERTS_TMR_ROFLG_BIF_TMR),
        head.has(ERTS_TMR_ROFLG_HLT),
        head.has(ERTS_TMR_ROFLG_PRE_ALC),
    );
    if btm {
        let raw = data.cast::<BifEntry<T>>();
        // SAFETY: the BIF timer's last reference passed thread progress; it is not shared.
        unsafe { std::ptr::drop_in_place(raw) };
        if pre {
            let freed = NonNull::new(raw.cast::<u8>()).is_some_and(bif_timer_pre_free);
            debug_assert!(freed, "a pre-allocated timer is a bif_timer_pre block");
        } else {
            let _ = fix_free_payload_at(
                ErtsAlcType::BIF_TIMER,
                raw.cast(),
                std::mem::size_of::<BifEntry<T>>(),
            );
        }
    } else {
        let raw = data.cast::<Entry<T>>();
        // SAFETY: as above.
        unsafe { std::ptr::drop_in_place(raw) };
        let ty = if hlt {
            ErtsAlcType::HL_PTIMER
        } else {
            ErtsAlcType::LL_PTIMER
        };
        let _ = fix_free_payload_at(ty, raw.cast(), std::mem::size_of::<Entry<T>>());
    }
}

/// `ErtsTWTimer` / `ErtsHLTimer`: the part of a timer every kind has.
#[repr(C)]
pub(super) struct Entry<T: Task> {
    head: TimerHead,
    tw: TWheelTimer,
    /// `hlt.timeout`.
    timeout: Cell<u64>,
    time_parent: Cell<usize>,
    time_links: Cell<TimeLinks>,
    time_same_time: Cell<*mut ()>,
    /// `tmr->u.cleanup` / `tmr->time.cleanup`: the later-op that frees this allocation once
    /// thread progress has passed its last reference.
    cleanup: UnsafeCell<ErtsThrPrgrLaterOp>,
    /// The reference `receiver.port` holds (`erts_port_inc_refc`).
    port_owner: UnsafeCell<Option<Arc<dyn crate::RunPort>>>,
    _pinned: PhantomPinned,
    _task: std::marker::PhantomData<fn() -> T>,
}

/// `ErtsBifTimer`: `type` then `btm`.
#[repr(C)]
struct BifEntry<T: Task> {
    tmr: Entry<T>,
    btm: BifTimerNode<T>,
}

impl<T: Task> Entry<T> {
    fn empty() -> Self {
        Self {
            head: TimerHead::new(),
            tw: TWheelTimer::new(),
            timeout: Cell::new(0),
            time_parent: Cell::new(TIME_RBT_NOT_IN_TABLE),
            time_links: Cell::new(TimeLinks {
                tree: TimeTreeBranch {
                    left: std::ptr::null_mut(),
                    right: std::ptr::null_mut(),
                },
            }),
            time_same_time: Cell::new(std::ptr::null_mut()),
            cleanup: UnsafeCell::new(ErtsThrPrgrLaterOp::new()),
            port_owner: UnsafeCell::new(None),
            _pinned: PhantomPinned,
            _task: std::marker::PhantomData,
        }
    }

    /// Drop a reference other than the wheel's (a receive-timer handle, or the process-tree
    /// reference a canceller passed with the timer); `true` when it was the last one.
    pub(super) fn release_handle_reference(&self) -> bool {
        self.release_reference()
    }

    pub(super) fn timeout(&self) -> u64 {
        self.timeout.get()
    }

    pub(super) fn tw(self: Pin<&Self>) -> Pin<&TWheelTimer> {
        // SAFETY: `tw` is embedded in this pinned timer allocation.
        unsafe { self.map_unchecked(|entry| &entry.tw) }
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
        if self.head.has(ERTS_TMR_ROFLG_HLT) {
            self.time_parent.get() != TIME_RBT_NOT_IN_TABLE
        } else {
            self.tw().is_active()
        }
    }
}

/// One timer [`BifTimerTree::pause_all`] took out of the process tree.
pub(crate) struct PausedBtm<T: Task> {
    /// `time_left_for_timer_in_msec`.
    pub(crate) remaining: u64,
    /// `pbtmr->tmr.btm.message`.
    pub(crate) message: T::Message,
    /// The canceled timer (`ErtsTimer *` word, carrying the process tree's reference) and its
    /// owner's scheduler id, for its owner's cleanup.
    pub(crate) timer: TimerPtr<T>,
    pub(crate) sid: usize,
}

/// An `erl_rbtree.h` tree of BIF timers; `I` names the instance (its link field).
pub(crate) struct Rbt<T: Task, I: RbtInstance> {
    root: *mut BifTimerNode<T>,
    _instance: std::marker::PhantomData<I>,
}

/// `Process.bif_timers`, protected by `ERTS_PROC_LOCK_BTM`.
pub(crate) type BifTimerTree<T> = Rbt<T, ProcBtmRbt>;

/// `srv->btm_tree`: the active BIF timers of one timer service by `refn`.
pub(crate) type BtmTree<T> = Rbt<T, BtmRbt>;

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

// SAFETY: the root and node links are only accessed under ERTS_PROC_LOCK_BTM (`Process.btm`) or
// by the owning scheduler (btm).
unsafe impl<T: Task, I: RbtInstance> Send for Rbt<T, I> {}

impl<T: Task, I: RbtInstance> Default for Rbt<T, I> {
    fn default() -> Self {
        Self {
            root: std::ptr::null_mut(),
            _instance: std::marker::PhantomData,
        }
    }
}

impl<T: Task, I: RbtInstance> Rbt<T, I> {
    pub(crate) fn insert(&mut self, node: Pin<&mut BifTimerNode<T>>) {
        // SAFETY: the caller owns a pinned timer node for the duration of insertion.
        let node = unsafe { Pin::get_unchecked_mut(node) as *mut BifTimerNode<T> };
        self.insert_node(node);
    }

    /// `btm_rbt_insert(&srv->btm_tree, tmr)` (init_btm_specifics).
    pub(super) fn insert_timer(&mut self, timer: TimerPtr<T>) {
        self.insert_node(timer.bif_node_ptr());
    }

    /// `if (tmr->btm.tree.parent != ERTS_HLT_PFIELD_NOT_IN_TABLE) { btm_rbt_delete(...);
    /// tmr->btm.tree.parent = ERTS_HLT_PFIELD_NOT_IN_TABLE; }`, as every remover writes it.
    pub(super) fn delete_timer(&mut self, timer: TimerPtr<T>) -> bool {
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
    pub(crate) fn lookup_timer(&self, key: u64) -> Option<TimerPtr<T>> {
        self.lookup(key).map(TimerPtr::of_bif_node)
    }

    /// `btm_rbt_foreach(srv->btm_tree, ...)` over the timers.
    pub(super) fn for_each_timer(&self, mut op: impl FnMut(TimerPtr<T>)) {
        self.for_each_node(|node| op(TimerPtr::of_bif_node(node)));
    }

    // Port of erts/emulator/beam/erl_rbtree.h (rbt_insert) as erl_hl_timer.c:530-625
    // instantiates it for btm and proc_btm, OTP-29.1.1.
    fn insert_node(&mut self, node: *mut BifTimerNode<T>) {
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
    pub(crate) fn remove(&mut self, node: Pin<&mut BifTimerNode<T>>) {
        // Port of erts/emulator/beam/erl_hl_timer.c:580-637 (proc_btm_rbt_delete),
        // using erl_rbtree.h, OTP-29.1.1.
        // SAFETY: the caller owns a pinned timer node for the duration of removal.
        let node = unsafe { Pin::get_unchecked_mut(node) as *mut BifTimerNode<T> };
        self.delete(node);
    }

    /// `proc_btm_rbt_delete` of a linked node; the node stays pinned in its timer allocation.
    fn delete(&mut self, node: *mut BifTimerNode<T>) {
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
    fn lookup(&self, key: u64) -> Option<*mut BifTimerNode<T>> {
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
    fn for_each_node(&self, mut op: impl FnMut(*mut BifTimerNode<T>)) {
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
    fn insert_fixup(&mut self, mut node: *mut BifTimerNode<T>) {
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
    fn rotate_left(&mut self, x: *mut BifTimerNode<T>) {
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
    fn rotate_right(&mut self, x: *mut BifTimerNode<T>) {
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
    fn transplant(&mut self, old: *mut BifTimerNode<T>, new: *mut BifTimerNode<T>) {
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
    fn delete_fixup(&mut self, mut node: *mut BifTimerNode<T>, mut p: *mut BifTimerNode<T>) {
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

impl<T: Task> Rbt<T, ProcBtmRbt> {
    pub(crate) fn len(&self) -> usize {
        let mut len = 0;
        self.for_each(|_| len += 1);
        len
    }

    /// Destroy the process BTM tree in OTP's post-order walk, resuming at its saved cursor.
    // Port of erts/emulator/beam/erl_rbtree.h (foreach_unordered__,
    // proc_btm_rbt_foreach_destroy_yielding), OTP-29.1.1.
    pub(crate) fn foreach_destroy_yielding(
        &mut self,
        state: &mut BifTimerYieldCursor,
        mut reds: isize,
        mut op: impl FnMut(Pin<&mut BifTimerNode<T>>, isize) -> isize,
    ) -> isize {
        let resume = !state.x.is_null();
        let mut x = if resume {
            debug_assert!(state.up);
            state.x.cast::<BifTimerNode<T>>()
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
    pub(crate) fn pause_all(&mut self, now: u64) -> Vec<PausedBtm<T>> {
        let mut worklist = Vec::new();
        self.for_each_node(|x| worklist.push(x));
        let mut paused = Vec::new();
        while let Some(x) = worklist.pop() {
            let node = node_ref(x);
            if !node.cancel() {
                continue;
            }
            let timer = TimerPtr::of_bif_node(x);
            let remaining = timer.get().timeout().saturating_sub(now);
            // cancel_bif_timer: the canceller that won the state CAS owns the message
            // (`free_message_buffer(tmr->btm.bp)` runs on its thread); the paused timer keeps it.
            let message = node
                .take_message()
                .expect("an active BIF timer holds its message");
            self.delete(x);
            P::set_not_in_table(x);
            // The process tree's reference goes with the timer to its owner's cleanup.
            paused.push(PausedBtm {
                remaining,
                message,
                timer,
                sid: timer.sid(),
            });
        }
        paused
    }

    #[cfg(test)]
    pub(crate) fn entries(&self) -> Vec<u64> {
        let mut result = Vec::new();
        self.for_each(|key| result.push(key));
        result
    }

    /// Traverse each timer without an auxiliary stack.
    // Port of erts/emulator/beam/erl_rbtree.h (proc_btm_rbt_foreach), OTP-29.1.1.
    pub(crate) fn for_each(&self, mut op: impl FnMut(u64)) {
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
                op(ref_key(node_ref(node).refn));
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
fn node_key<T: Task>(node: *mut BifTimerNode<T>) -> [u32; 3] {
    node_ref(node).refn
}

/// A linked node of the process tree, read under its BTM lock.
fn node_ref<'a, T: Task>(node: *mut BifTimerNode<T>) -> &'a BifTimerNode<T> {
    // SAFETY: callers pass a non-null node held by a live timer or reachable from the root of
    // a process tree whose BTM lock they hold; the tree reference keeps its timer allocated.
    unsafe { &*node }
}

// Port of erts/emulator/beam/erl_hl_timer.c:319-337 (refn_is_lt/refn_is_eq), OTP-29.1.1.
fn refn_is_lt(x: [u32; 3], y: [u32; 3]) -> bool {
    x[2] < y[2] || (x[2] == y[2] && (x[1] < y[1] || (x[1] == y[1] && x[0] < y[0])))
}

// Port of erts/emulator/beam/erl_bif_unique.h (erts_get_ref_numbers_value), OTP-29.1.1.
fn ref_key(words: [u32; 3]) -> u64 {
    crate::unique::ordinary_ref_key(words)
}

// Port of erts/emulator/beam/erl_bif_unique.h (erts_set_ref_numbers), OTP-29.1.1.
fn ref_words(key: u64) -> [u32; 3] {
    crate::unique::ordinary_ref_words(key)
}

/// The `parent`/`left`/`right` links of one tree an `ErtsBifTimer` is in. The parent word
/// carries the colour in bit 0, as `ERTS_RBT_GET_PARENT`/`ERTS_RBT_IS_RED` read it.
pub(crate) struct RbLinks<T: Task> {
    parent: usize,
    left: *mut BifTimerNode<T>,
    right: *mut BifTimerNode<T>,
}

impl<T: Task> RbLinks<T> {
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
    fn links<T: Task>(node: *mut BifTimerNode<T>) -> *mut RbLinks<T>;

    fn parent<T: Task>(node: *mut BifTimerNode<T>) -> *mut BifTimerNode<T> {
        if node.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: non-null tree nodes stay allocated while they are linked.
        let parent = unsafe { (*Self::links(node)).parent };
        if parent == BTM_NOT_IN_TREE {
            std::ptr::null_mut()
        } else {
            (parent & !3) as *mut BifTimerNode<T>
        }
    }

    fn left<T: Task>(node: *mut BifTimerNode<T>) -> *mut BifTimerNode<T> {
        if node.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: non-null tree nodes stay allocated while they are linked.
        unsafe { (*Self::links(node)).left }
    }

    fn right<T: Task>(node: *mut BifTimerNode<T>) -> *mut BifTimerNode<T> {
        if node.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: non-null tree nodes stay allocated while they are linked.
        unsafe { (*Self::links(node)).right }
    }

    fn is_red<T: Task>(node: *mut BifTimerNode<T>) -> bool {
        // SAFETY: non-null tree nodes stay allocated while the tree's lock is held.
        !node.is_null() && unsafe { (*Self::links(node)).parent & 1 != 0 }
    }

    fn set_parent<T: Task>(node: *mut BifTimerNode<T>, value: *mut BifTimerNode<T>) {
        if !node.is_null() {
            // SAFETY: non-null tree nodes stay allocated while the tree's lock is held.
            unsafe {
                let links = Self::links(node);
                let flags = (*links).parent & 3;
                (*links).parent = value as usize | flags;
            }
        }
    }

    fn set_left<T: Task>(node: *mut BifTimerNode<T>, value: *mut BifTimerNode<T>) {
        if !node.is_null() {
            // SAFETY: non-null tree nodes stay allocated while the tree's lock is held.
            unsafe { (*Self::links(node)).left = value };
        }
    }

    fn set_right<T: Task>(node: *mut BifTimerNode<T>, value: *mut BifTimerNode<T>) {
        if !node.is_null() {
            // SAFETY: non-null tree nodes stay allocated while the tree's lock is held.
            unsafe { (*Self::links(node)).right = value };
        }
    }

    fn set_red<T: Task>(node: *mut BifTimerNode<T>, value: bool) {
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
    fn init_empty_tnode<T: Task>(node: *mut BifTimerNode<T>) {
        // SAFETY: the caller holds a reference to the unlinked node it is about to insert.
        unsafe {
            let links = Self::links(node);
            (*links).parent = 0;
            (*links).left = std::ptr::null_mut();
            (*links).right = std::ptr::null_mut();
        }
    }

    /// `ERTS_RBT_PFIELD_NOT_IN_TABLE` written into this instance's parent field.
    fn set_not_in_table<T: Task>(node: *mut BifTimerNode<T>) {
        // SAFETY: the caller has just unlinked the node it holds a reference to.
        unsafe { (*Self::links(node)).parent = BTM_NOT_IN_TREE };
    }

    fn in_table<T: Task>(node: *mut BifTimerNode<T>) -> bool {
        // SAFETY: the caller holds a reference to the timer embedding the node.
        unsafe { (*Self::links(node)).parent != BTM_NOT_IN_TREE }
    }

    // Port of erts/emulator/beam/erl_rbtree.h (rbt_delete: the smallest node of a subtree),
    // OTP-29.1.1.
    fn minimum<T: Task>(mut node: *mut BifTimerNode<T>) -> *mut BifTimerNode<T> {
        while !Self::left(node).is_null() {
            node = Self::left(node);
        }
        node
    }
}

/// `proc_btm_rbt_*`: `Process.bif_timers`, links in `btm.proc_tree`, under `ERTS_PROC_LOCK_BTM`.
pub(crate) enum ProcBtmRbt {}

impl RbtInstance for ProcBtmRbt {
    fn links<T: Task>(node: *mut BifTimerNode<T>) -> *mut RbLinks<T> {
        // SAFETY: only the field address is taken; callers pass a live node.
        unsafe { &raw mut (*node).proc_tree }
    }
}

/// `btm_rbt_*`: `srv->btm_tree`, links in `btm.tree`, touched only by the owning scheduler.
pub(crate) enum BtmRbt {}

impl RbtInstance for BtmRbt {
    fn links<T: Task>(node: *mut BifTimerNode<T>) -> *mut RbLinks<T> {
        // SAFETY: only the field address is taken; callers pass a live node.
        unsafe { &raw mut (*node).tree }
    }
}

type P = ProcBtmRbt;

#[cfg(test)]
mod tests {
    use super::*;

    /// A task type for timers carrying a `u32` message.
    struct TestTask {
        id: u64,
    }

    impl Task for TestTask {
        type Message = u32;
        type SchedulerData = ();
        const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, id);
        fn common_id_mut(&mut self) -> &mut u64 {
            &mut self.id
        }
        fn run(
            _: &mut crate::CP<'_, Self>,
            _: &crate::ErtsSchedulerData<Self>,
            _: u32,
            _: &mut u32,
        ) {
            unreachable!("a timer test task never runs")
        }
    }

    /// A BIF timer to a process (no `receiver.proc`), outside any wheel.
    fn bif_timer(refn: u64, timeout: u64, sid: usize, message: u32) -> TimerPtr<TestTask> {
        TimerPtr::create_bif(false, false, sid, timeout, None, refn, message)
    }

    fn validate<T: Task>(
        node: *mut BifTimerNode<T>,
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

    fn validate_tree(tree: &BifTimerTree<TestTask>) {
        assert!(!P::is_red(tree.root));
        assert_eq!(P::parent(tree.root), std::ptr::null_mut());
        let count = validate(tree.root, None, None).1;
        assert_eq!(tree.len(), count);
        assert_eq!(tree.entries().len(), count);
    }

    fn post_order(node: *mut BifTimerNode<TestTask>, out: &mut Vec<u64>) {
        if node.is_null() {
            return;
        }
        post_order(P::left(node), out);
        post_order(P::right(node), out);
        let node_key = node_key(node);
        out.push(ref_key(node_key));
    }

    #[test]
    fn intrusive_process_tree_insert_delete_fixups_preserve_invariants() {
        let mut tree = BifTimerTree::<TestTask>::default();
        let mut nodes = (1..=2_000)
            .map(|key| Box::pin(BifTimerNode::<TestTask>::new(key, None)))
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
        let mut tree = BifTimerTree::<TestTask>::default();
        // exit_cancel reads the containing timer's `roflgs`: the nodes live in timers.
        let timers = (1..=127u64)
            .map(|key| bif_timer(key, 100, key as usize % 8 + 1, 0))
            .collect::<Vec<_>>();
        for (index, timer) in timers.iter().enumerate() {
            tree.insert(timer.btm_mut());
            assert_eq!(index + 1, tree.len());
        }

        let mut expected = Vec::new();
        post_order(tree.root, &mut expected);
        let mut actual = Vec::new();
        let mut cancel = |mut node: Pin<&mut BifTimerNode<TestTask>>| {
            let key = ref_key(node.refn);
            let (timer, sid, canceled) = node.as_mut().exit_cancel();
            assert!(canceled);
            assert_eq!(sid, key as usize % 8 + 1);
            assert_eq!(timer.refn_value(), key);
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
        for timer in timers {
            timer.destroy();
        }
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (erts_pause_bif_timers, access_btm), OTP-29.1.1:
    // the pause takes every active timer out of the tree with its message; a timer whose
    // timeout already won the state CAS stays with its owner.
    #[test]
    fn pause_takes_active_timers_and_their_messages_out_of_the_process_tree() {
        let timers = (1..=5u64)
            .map(|key| bif_timer(key, 100 + key, 3, key as u32))
            .collect::<Vec<_>>();
        let mut tree = BifTimerTree::<TestTask>::default();
        for timer in &timers {
            tree.insert(timer.btm_mut());
        }
        assert!(timers[2].btm().time_out());

        let mut paused = tree.pause_all(100);
        paused.sort_by_key(|timer| timer.remaining);
        let got = paused
            .iter()
            .map(|timer| {
                (
                    timer.remaining,
                    timer.message,
                    timer.timer.to_word(),
                    timer.sid,
                )
            })
            .collect::<Vec<_>>();
        let expected =
            [1usize, 2, 4, 5].map(|key| (key as u64, key as u32, timers[key - 1].to_word(), 3));
        similar_asserts::assert_eq!(got, expected);
        assert_eq!(tree.entries(), vec![3]);
        for (index, timer) in timers.iter().enumerate() {
            // The wheel reference remains; a canceled one passes its tree reference on to the
            // owner's cleanup (queue_canceled_timer).
            assert_eq!(timer.get().references(), 2);
            assert_eq!(timer.btm().message().is_some(), index == 2);
        }
        tree.remove(timers[2].btm_mut());
        for timer in timers {
            timer.destroy();
        }
    }

    #[test]
    fn wheel_and_process_tree_references_keep_the_embedded_node_alive() {
        let timer = bif_timer(17, 100, 1, 1);
        assert!(!timer.get().release_wheel_reference());
        assert!(timer.btm().release_timer_btm_reference());
        assert_eq!(timer.get().references(), 0);
        timer.destroy();
    }
}
