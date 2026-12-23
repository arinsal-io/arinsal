// Port of erts/emulator/beam/erl_hl_timer.c (`proc_btm_rbt_*`), OTP-29.1.1.
//! Raw intrusive process BIF-timer tree nodes.
//!
//! Port of erts/emulator/beam/erl_hl_timer.c (`proc_btm_rbt_*`), OTP-29.1.1. Each node is
//! embedded in its timer allocation and linked into the receiving process under its BTM lock.
//! A timer allocation remains live until its wheel and process-tree references are released.

use std::cell::Cell;
use std::cell::UnsafeCell;
use std::marker::{PhantomData, PhantomPinned};
use std::mem::{ManuallyDrop, align_of, offset_of, size_of};
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, Ordering, fence};

use crate::drv::{Port, PortRef};
use arinsal_alloc::sspa::SspaPool;
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType, fix_alloc_payload_at, fix_free_payload_at};
use arinsal_term::erl_hl_timer::{ErtsBifTimers, ErtsPausedBifTimers};
use arinsal_term::message::{HeapFragment, NodeFragment, from_message_buffer, into_message_buffer};
use arinsal_term::{Atom, Term};
use arinsal_thr_progress::InitOnceStatic;

use crate::thr_progress::ErtsThrPrgrLaterOp;
use crate::{
    ProcRef, Process, Scheduler, TimerCallback, thr_progress::ErtsThrPrgrData, twheel::TWheelTimer,
};

use super::cq::{CanceledQueueHead, CanceledTimerQueue};

impl crate::Process {
    /// Cancel the exiting process's BIF timers. Returns false when the tree walk yields.
    ///
    /// # Safety
    ///
    /// The caller holds this process's MAIN lock and has set EXITING under the minor locks.
    // Port of erts/emulator/beam/erl_process.c (erts_continue_exit_process: ERTS_CONTINUE_EXIT_TIMERS),
    // OTP-29.1.1.
    #[inline]
    pub unsafe fn continue_exit_timers(
        &self,
        esdp: &crate::ErtsSchedulerData,
        reds: &mut isize,
        yield_state: &mut Option<BifTimerYieldState>,
    ) -> bool {
        #[cfg(debug_assertions)]
        assert!(self.lc_owns(crate::process_lock::ERTS_PROC_LOCK_MAIN));
        debug_assert!(
            self.proc_state()
                .read_nob()
                .intersects(crate::psflg::EXITING)
        );
        // SAFETY: BTM was held when EXITING was set. Insertion and unlink check EXITING
        // under BTM before borrowing these fields, and pause/resume require MAIN.
        unsafe {
            let btm = &mut *self.bif_timers_ptr();
            if !btm.is_null() {
                if !super::erts_cancel_bif_timers(esdp, *btm, reds, yield_state) {
                    return false;
                }
                *btm = std::ptr::null_mut();
            }
            if !(*self.paused_bif_timers_ptr()).is_null() {
                super::erts_destroy_paused_bif_timers(self);
            }
        }
        true
    }
}

impl crate::CP<'_> {
    /// Cancel the exiting process's BIF timers while holding MAIN.
    pub fn continue_exit_timers(
        &mut self,
        esdp: &crate::ErtsSchedulerData,
        reds: &mut isize,
        yield_state: &mut Option<BifTimerYieldState>,
    ) -> bool {
        assert!(
            self.process()
                .proc_state()
                .read_nob()
                .intersects(crate::psflg::EXITING)
        );
        // SAFETY: CP holds MAIN and EXITING was set under the minor locks.
        unsafe { self.process().continue_exit_timers(esdp, reds, yield_state) }
    }
}

// Port of erts/emulator/beam/erl_hl_timer.c:98-108 (ERTS_TMR_ROFLG_*), OTP-29.1.1: the low
// bits of `roflgs` are the id of the scheduler whose service owns the timer.
pub(super) const ERTS_TMR_ROFLG_HLT: u32 = 1 << 11;
pub(super) const ERTS_TMR_ROFLG_BIF_TMR: u32 = 1 << 12;
pub(super) const ERTS_TMR_ROFLG_PRE_ALC: u32 = 1 << 13;
pub(super) const ERTS_TMR_ROFLG_REG_NAME: u32 = 1 << 14;
pub(super) const ERTS_TMR_ROFLG_PROC: u32 = 1 << 15;
pub(super) const ERTS_TMR_ROFLG_PORT: u32 = 1 << 16;
pub(super) const ERTS_TMR_ROFLG_CALLBACK: u32 = 1 << 17;
const ERTS_TMR_ROFLG_PAUSED: u32 = 1 << 18;
const ERTS_TMR_ROFLG_SID_MASK: u32 = ERTS_TMR_ROFLG_HLT - 1;

const BIF_TIMER_PREALC_SZ: usize = 100;
const PTIMER_PREALC_SZ: usize = 100;

// Port of erts/emulator/beam/erl_hl_timer.c (ERTS_SCHED_PREF_QUICK_ALLOC_IMPL(tw_timer,
// ErtsTWTimer, PTIMER_PREALC_SZ, ERTS_ALC_T_LL_PTIMER)), OTP-29.1.1.
static TW_TIMER_PRE: InitOnceStatic<SspaPool> = InitOnceStatic::new();

// Port of erts/emulator/beam/erl_hl_timer.c (erts_hl_timer_init: init_tw_timer_alloc),
// OTP-29.1.1.
pub(super) fn init_tw_timer_alloc(schedulers: usize) {
    const { assert!(align_of::<LlPTimer>() <= 8) };
    let pool = SspaPool::new(
        size_of::<LlPTimer>(),
        pre_alloc_size(PTIMER_PREALC_SZ),
        schedulers,
    )
    .expect("erts_hl_timer_init runs after erts_thr_progress_init");
    TW_TIMER_PRE.init(pool);
}

// Port of erts/emulator/beam/erl_alloc.h (ERTS_PRE_ALLOC_SIZE), OTP-29.1.1, as the release
// erts (the reference) defines it: a debug profile does not shrink the pools.
const fn pre_alloc_size(size: usize) -> usize {
    if size > 1 { size } else { 1 }
}

/// `bif_timer_pre`: the scheduler-preferred pool of short BIF timers.
// Port of erts/emulator/beam/erl_hl_timer.c (ERTS_SCHED_PREF_PALLOC_IMPL(bif_timer_pre,
// ErtsBifTimer, BIF_TIMER_PREALC_SZ)), OTP-29.1.1.
static BIF_TIMER_PRE: InitOnceStatic<SspaPool> = InitOnceStatic::new();

// Port of erts/emulator/beam/erl_hl_timer.c (erts_hl_timer_init: init_bif_timer_pre_alloc) and
// erl_alloc.h (ERTS_PRE_ALLOC_SIZE), OTP-29.1.1.
pub(super) fn init_bif_timer_pre_alloc(schedulers: usize) {
    let pool = SspaPool::new(
        size_of::<BifEntry>(),
        pre_alloc_size(BIF_TIMER_PREALC_SZ),
        schedulers,
    )
    .expect("erts_hl_timer_init runs after erts_thr_progress_init");
    BIF_TIMER_PRE.init(pool);
}

// Port of erts/emulator/beam/erl_alloc.h (ERTS_SCHED_PREF_PRE_ALLOC_IMPL: NAME##_alloc, NULL
// off a normal scheduler), OTP-29.1.1.
fn bif_timer_pre_alloc(bytes: usize) -> Option<NonNull<u8>> {
    let no = crate::erts_get_scheduler_id();
    let pool = BIF_TIMER_PRE.get();
    if no == 0 || bytes > pool.block_size() {
        return None;
    }
    pool.alloc(no - 1)
}

// Port of erts/emulator/beam/erl_alloc.h (ERTS_SCHED_PREF_PRE_ALLOC_IMPL: NAME##_free),
// OTP-29.1.1.
fn bif_timer_pre_free(block: NonNull<u8>) -> bool {
    let cix = crate::erts_get_scheduler_id() as isize - 1;
    BIF_TIMER_PRE.get().free(cix, block)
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
    arg: *mut std::ffi::c_void,
    next: *mut (),
}

/// `head.receiver`: the member `roflgs` names.
#[repr(C)]
#[derive(Clone, Copy)]
union TimerReceiver {
    /// `Process *`, holding one reference (`ProcRef::into_raw`).
    proc_: *mut Process,
    /// `Port *`, holding one reference (`PortRef::into_raw`).
    port: Port,
    /// The registered name of a BIF timer (`ERTS_TMR_ROFLG_REG_NAME`).
    name: Term,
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
            u: UnsafeCell::new(TimerData {
                arg: std::ptr::null_mut(),
            }),
            receiver: Cell::new(TimerReceiver {
                proc_: std::ptr::null_mut(),
            }),
        }
    }

    fn timer(flags: u32) -> Self {
        Self {
            roflgs: Cell::new(flags),
            refc: AtomicU32::new(1),
            ..Self::new()
        }
    }

    fn has(&self, flag: u32) -> bool {
        self.roflgs.get() & flag != 0
    }

    /// `tmr->head.roflgs |= flag`, before the timer is published.
    pub(super) fn set_flag(&self, flag: u32) {
        self.roflgs.set(self.roflgs.get() | flag);
    }

    /// `head.receiver.proc`; null while a BIF timer has none.
    fn receiver_proc(&self) -> *mut Process {
        debug_assert!(self.has(ERTS_TMR_ROFLG_PROC));
        // SAFETY: `ERTS_TMR_ROFLG_PROC` names the `proc_` member, written with the head.
        unsafe { self.receiver.get().proc_ }
    }

    fn set_receiver_proc(&self, proc_: *mut Process) {
        self.receiver.set(TimerReceiver { proc_ });
    }

    /// `receiver.proc = proc`, holding `proc`'s reference; `None` is `NULL`.
    pub(super) fn set_receiver_process(&self, process: Option<ProcRef>) {
        self.set_receiver_proc(process.map_or(std::ptr::null_mut(), ProcRef::into_raw));
    }

    /// `receiver.port = port`, holding `port`'s reference.
    pub(super) fn set_receiver_port(&self, port: PortRef) {
        self.receiver.set(TimerReceiver {
            port: port.into_port(),
        });
    }

    /// `receiver.name = name`.
    pub(super) fn set_receiver_name(&self, name: Atom) {
        self.receiver.set(TimerReceiver {
            name: Term::atom(name),
        });
    }

    /// `receiver.callback = callback`.
    pub(super) fn set_receiver_callback(&self, callback: TimerCallback) {
        self.receiver.set(TimerReceiver { callback });
    }

    fn receiver_port(&self) -> Port {
        debug_assert!(self.has(ERTS_TMR_ROFLG_PORT));
        // SAFETY: `ERTS_TMR_ROFLG_PORT` names the `port` member, written with the head.
        unsafe { self.receiver.get().port }
    }

    fn receiver_name(&self) -> Atom {
        debug_assert!(self.has(ERTS_TMR_ROFLG_REG_NAME));
        // SAFETY: `ERTS_TMR_ROFLG_REG_NAME` names the `name` member, written with the head.
        unsafe { self.receiver.get().name }
            .as_atom()
            .expect("timer name is an atom")
    }

    fn callback(&self) -> (TimerCallback, *mut std::ffi::c_void) {
        debug_assert!(self.has(ERTS_TMR_ROFLG_CALLBACK));
        // SAFETY: `ERTS_TMR_ROFLG_CALLBACK` names the `callback` member and `u.arg`; a
        // callback timer is never queued, so `u` still holds its argument.
        unsafe { (self.receiver.get().callback, (*self.u.get()).arg) }
    }

    pub(super) fn set_arg(&self, arg: *mut std::ffi::c_void) {
        // SAFETY: written only while the timer is unpublished.
        unsafe { *self.u.get() = TimerData { arg } };
    }

    pub(super) fn set_reference_count(&self, references: u32) {
        self.refc.store(references, Ordering::Relaxed);
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (timer_pre_dec_refc), OTP-29.1.1.
    pub(super) fn pre_dec_refc(&self) {
        let previous = self.refc.fetch_sub(1, Ordering::Relaxed);
        debug_assert!(previous > 1, "the timeout still holds the timer");
    }

    pub(super) fn release_reference(&self) -> bool {
        // erts lets the count reach -1: a canceller's cleanup runs `cancel_tw_timer` /
        // `hlt_delete_timer` and its own dec on a timer whose timeout already dropped the
        // wheel's reference. The destroy is scheduled at 0, so the later dec is harmless.
        let previous = self.refc.fetch_sub(1, Ordering::Release);
        if previous == 1 {
            fence(Ordering::Acquire);
            true
        } else {
            false
        }
    }

    pub(super) fn references(&self) -> u32 {
        self.refc.load(Ordering::Acquire)
    }

    fn queue_next(&self) -> &AtomicPtr<()> {
        // SAFETY: `u.next` is pointer-aligned, and queue access is atomic while the timer is
        // linked. A timer's non-queue `u` member is never read or written during that interval.
        unsafe { AtomicPtr::from_ptr(self.u.get().cast::<*mut ()>()) }
    }
}

/// `ErtsStartCallbackTimerRequest`: a callback timer that a thread without a normal scheduler
/// asks scheduler 1 to create.
// Port of erts/emulator/beam/erl_hl_timer.c (ErtsStartCallbackTimerRequest), OTP-29.1.1.
#[repr(C)]
pub(super) struct ErtsStartCallbackTimerRequest {
    pub(super) twt: bool,
    pub(super) timeout_pos: u64,
    pub(super) callback: TimerCallback,
    pub(super) arg: *mut std::ffi::c_void,
}

/// `erts_alloc(ERTS_ALC_T_TIMER_REQUEST)` of the request, then
/// `erts_schedule_misc_aux_work(1, scheduled_start_callback_timer, sctr)`.
// Port of erts/emulator/beam/erl_hl_timer.c (erts_start_timer_callback), OTP-29.1.1.
pub(super) fn schedule_start_callback_timer(request: ErtsStartCallbackTimerRequest) {
    let sctr = arinsal_alloc::typed::erts_alloc(
        ErtsAlcType::TIMER_REQUEST,
        size_of::<ErtsStartCallbackTimerRequest>(),
    )
    .cast::<ErtsStartCallbackTimerRequest>();
    // SAFETY: erts_alloc returned an unshared block sized and word-aligned for the request.
    unsafe { sctr.as_ptr().write(request) };
    // SAFETY: `scheduled_start_callback_timer` takes this request and frees it once.
    unsafe {
        crate::erts_schedule_misc_aux_work(1, scheduled_start_callback_timer, sctr.as_ptr().cast())
    };
}

// Port of erts/emulator/beam/erl_hl_timer.c (scheduled_start_callback_timer), OTP-29.1.1.
unsafe fn scheduled_start_callback_timer(vsctr: *mut std::ffi::c_void) {
    let sctr = NonNull::new(vsctr.cast::<ErtsStartCallbackTimerRequest>())
        .expect("a scheduled callback timer request");
    // SAFETY: `schedule_start_callback_timer` wrote the request and hands it to this one call.
    let request = unsafe { sctr.as_ptr().read() };
    super::scheduled_start_callback_timer(request);
    arinsal_alloc::typed::erts_free(ErtsAlcType::TIMER_REQUEST, sctr.cast());
}

// Port of erts/emulator/beam/erl_hl_timer.c (hlt_service_timeout), OTP-29.1.1.
pub(super) fn hlt_service_timeout(arg: *mut ()) {
    // SAFETY: create_hl_timer stores its permanent scheduler data in the embedded timer.
    // The callback runs on that scheduler's own wheel.
    let esdp = unsafe { &*arg.cast::<crate::ErtsSchedulerData>() };
    super::hlt_service_timeout(esdp);
}

impl Scheduler {
    /// Visits active BIF timer messages while all other managed threads are blocked.
    // Port of erts/emulator/beam/erl_hl_timer.c (erts_debug_bif_timer_foreach), OTP-29.1.1.
    pub(crate) fn erts_debug_bif_timer_foreach<R>(
        &self,
        f: impl Fn(super::TimerReceiverId, Term) -> R,
    ) -> Vec<R> {
        let mut results = Vec::new();
        self.with_thread_progress_blocked(|| {
            for esdp in crate::sched_data_key::erts_normal_schedulers() {
                if let Some(service) = esdp.timer_service() {
                    let timers = service.bif_timer_messages().into_iter();
                    results.extend(timers.map(|(receiver, message)| f(receiver, message)));
                }
            }
        });
        results
    }
}

const BIF_TIMER_ACTIVE: u32 = 0;
const BIF_TIMER_CANCELED: u32 = 1;
const BIF_TIMER_TIMED_OUT: u32 = 2;
const BTM_NOT_IN_TREE: usize = usize::MAX;

/// The `btm` part of `ErtsBifTimer`.
// Port of erts/emulator/beam/erl_hl_timer.c (struct ErtsBifTimer_), OTP-29.1.1.
#[repr(C)]
pub(crate) struct BifTimerNode {
    state: AtomicU32,
    refn: [u32; 3],
    /// `btm.proc_tree`: the receiver's `bif_timers` links.
    proc_tree: UnsafeCell<RbLinks>,
    /// `btm.tree`: the owning service's `btm_tree` links.
    tree: UnsafeCell<RbLinks>,
    message: Term,
    /// `btm.bp`, owned until the state transition transfers or frees it.
    bp: UnsafeCell<Option<NonNull<HeapFragment>>>,
    _pinned: PhantomPinned,
}

impl BifTimerNode {
    fn new(refn: [u32; 3], message: Term) -> Self {
        let (message, bp) = super::init_btm_message(message);
        Self {
            state: AtomicU32::new(BIF_TIMER_ACTIVE),
            refn,
            proc_tree: UnsafeCell::new(RbLinks::not_in_table()),
            tree: UnsafeCell::new(RbLinks::not_in_table()),
            message,
            bp: UnsafeCell::new(bp.map(into_message_buffer)),
            _pinned: PhantomPinned,
        }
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

    /// Take `btm.bp` after winning the state CAS, or before publishing the timer.
    pub(super) fn take_buffer(&self) -> Option<NodeFragment> {
        // SAFETY: the state CAS winner, unpublished timer creator or final destructor
        // exclusively owns bp. Each non-null bp came from into_message_buffer and is taken once.
        unsafe { (*self.bp.get()).take().map(|bp| from_message_buffer(bp)) }
    }

    pub(super) fn message(&self) -> Term {
        self.message
    }
}

impl Drop for BifTimerNode {
    fn drop(&mut self) {
        drop(self.take_buffer());
    }
}

/// One timer allocation (`ErtsTimer *`): created with one allocation by `create_tw_timer` /
/// `create_hl_timer`, linked by address into the wheel, the time tree and the receiver's tree,
/// and freed by its embedded later-op after its last reference.
pub(crate) struct TimerPtr(NonNull<TimerHead>, PhantomData<fn() -> crate::Process>);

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

impl Clone for TimerPtr {
    fn clone(&self) -> Self {
        *self
    }
}

impl Copy for TimerPtr {}

impl PartialEq for TimerPtr {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Eq for TimerPtr {}

impl std::fmt::Debug for TimerPtr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "TimerPtr({:p})", self.0)
    }
}

impl TimerPtr {
    /// `tw_timer_alloc()` and `erts_twheel_init_timer`: an `ErtsTWTimer` from the
    /// scheduler's pool, else an `ERTS_ALC_T_LL_PTIMER` block, with `roflgs = 0`.
    // Port of erts/emulator/beam/erl_hl_timer.c (ERTS_SCHED_PREF_QUICK_ALLOC_IMPL(tw_timer)),
    // OTP-29.1.1.
    pub(super) fn tw_timer_alloc() -> Self {
        let no = crate::erts_get_scheduler_id();
        let pre = if no != 0 {
            TW_TIMER_PRE.get().alloc(no - 1)
        } else {
            None
        };
        let raw = match pre {
            Some(block) => block.as_ptr().cast::<LlPTimer>(),
            None => fix_alloc_payload_at(
                arinsal_alloc::thread_alloc_ix(),
                ErtsAlcType::LL_PTIMER,
                size_of::<LlPTimer>(),
            )
            .cast::<LlPTimer>(),
        };
        let timer = LlPTimer {
            tw: TwTimer::new(0),
            deadline: AtomicU64::new(0),
            tmo: AtomicU32::new(0),
            pos_tmo: AtomicU32::new(0),
        };
        // SAFETY: the block has the timer's size; it is initialized before its address is
        // published.
        unsafe { raw.write(timer) };
        Self::from_arg(raw.cast())
    }

    /// `erts_alloc(ERTS_ALC_T_HL_PTIMER, sizeof(ErtsHLTimer))` and
    /// `tmr->timeout = timeout_pos`.
    // Port of erts/emulator/beam/erl_hl_timer.c (create_hl_timer), OTP-29.1.1.
    pub(super) fn hl_ptimer_alloc(timeout_pos: u64) -> Self {
        let raw = fix_alloc_payload_at(
            arinsal_alloc::thread_alloc_ix(),
            ErtsAlcType::HL_PTIMER,
            size_of::<HlTimer>(),
        )
        .cast::<HlTimer>();
        // SAFETY: as in `tw_timer_alloc`.
        unsafe { raw.write(HlTimer::new(ERTS_TMR_ROFLG_HLT, timeout_pos)) };
        Self::from_arg(raw.cast())
    }

    /// A `bif_timer_pre` block for a short timer, any other, or one finding the pool empty,
    /// an `ERTS_ALC_T_BIF_TIMER` block; `true` for a pool block. `btm` is left for
    /// [`Self::init_btm`].
    // Port of erts/emulator/beam/erl_hl_timer.c (create_tw_timer, create_hl_timer:
    // `bif_timer_pre_alloc`, `alloc_bif_timer`), OTP-29.1.1.
    fn bif_timer_block(short_time: bool) -> (*mut BifEntry, bool) {
        // Pool blocks are 8-byte aligned.
        const { assert!(align_of::<BifEntry>() <= 8) };
        let bytes = size_of::<BifEntry>();
        match short_time.then(|| bif_timer_pre_alloc(bytes)).flatten() {
            Some(block) => (block.as_ptr().cast::<BifEntry>(), true),
            None => (
                fix_alloc_payload_at(
                    arinsal_alloc::thread_alloc_ix(),
                    ErtsAlcType::BIF_TIMER,
                    bytes,
                )
                .cast::<BifEntry>(),
                false,
            ),
        }
    }

    /// The wheel form of an `ErtsBifTimer`, with `roflgs = ERTS_TMR_ROFLG_BIF_TMR` and
    /// `ERTS_TMR_ROFLG_PRE_ALC` for a pool block.
    // Port of erts/emulator/beam/erl_hl_timer.c (create_tw_timer), OTP-29.1.1.
    pub(super) fn bif_tw_timer_alloc(short_time: bool) -> Self {
        let (raw, pre) = Self::bif_timer_block(short_time);
        let flags = ERTS_TMR_ROFLG_BIF_TMR | if pre { ERTS_TMR_ROFLG_PRE_ALC } else { 0 };
        // SAFETY: either allocator returned aligned storage of a BIF timer's size, whose
        // first member is the timer type.
        unsafe {
            (&raw mut (*raw).tmr)
                .cast::<TwTimer>()
                .write(TwTimer::new(flags))
        };
        Self::from_arg(raw.cast())
    }

    /// The high-level form, with `tmr->timeout = timeout_pos`; the flags as above with
    /// `ERTS_TMR_ROFLG_HLT`.
    // Port of erts/emulator/beam/erl_hl_timer.c (create_hl_timer), OTP-29.1.1.
    pub(super) fn bif_hl_timer_alloc(short_time: bool, timeout_pos: u64) -> Self {
        let (raw, pre) = Self::bif_timer_block(short_time);
        let flags = ERTS_TMR_ROFLG_HLT
            | ERTS_TMR_ROFLG_BIF_TMR
            | if pre { ERTS_TMR_ROFLG_PRE_ALC } else { 0 };
        // SAFETY: as in `bif_tw_timer_alloc`.
        unsafe {
            (&raw mut (*raw).tmr)
                .cast::<HlTimer>()
                .write(HlTimer::new(flags, timeout_pos))
        };
        Self::from_arg(raw.cast())
    }

    /// `init_btm_message`, `btm.refn`, `btm.proc_tree.parent = NOT_IN_TABLE` and the active
    /// state of a freshly allocated BIF timer.
    // Port of erts/emulator/beam/erl_hl_timer.c (init_btm_specifics), OTP-29.1.1.
    pub(super) fn init_btm(self, refn: [u32; 3], message: Term) {
        // SAFETY: the unpublished block is a `BifEntry` from `bif_timer_block`, whose `btm`
        // is written here for the first time.
        unsafe { self.bif_node_ptr().write(BifTimerNode::new(refn, message)) };
    }

    pub(crate) fn is_bif_timer(self) -> bool {
        self.get().has(ERTS_TMR_ROFLG_BIF_TMR)
    }

    pub(crate) fn is_proc_timer(self) -> bool {
        self.get().has(ERTS_TMR_ROFLG_PROC)
    }

    pub(crate) fn is_port_timer(self) -> bool {
        self.get().has(ERTS_TMR_ROFLG_PORT)
    }

    pub(super) fn is_callback_timer(self) -> bool {
        self.get().has(ERTS_TMR_ROFLG_CALLBACK)
    }

    pub(super) fn hlt(self) -> bool {
        self.get().has(ERTS_TMR_ROFLG_HLT)
    }

    /// `tmr->head.receiver.name` of a BIF timer set to a registered name.
    pub(crate) fn receiver_name(self) -> Option<Atom> {
        let head = self.get();
        head.has(ERTS_TMR_ROFLG_REG_NAME)
            .then(|| head.receiver_name())
    }

    /// `tmr->head.receiver.proc`, borrowed under the timer's reference.
    // Port of erts/emulator/beam/erl_hl_timer.c (bif_timer_timeout, tw_proc_timeout,
    // cancel_bif_timer: `proc = tmr->head.receiver.proc`), OTP-29.1.1.
    pub(crate) fn with_receiver_proc<R>(self, f: impl FnOnce(&ProcRef) -> R) -> Option<R> {
        let head = self.get();
        if !head.has(ERTS_TMR_ROFLG_PROC) {
            return None;
        }
        let raw = head.receiver_proc();
        if raw.is_null() {
            return None;
        }
        // SAFETY: the word holds a `ProcRef` reference given up by `into_raw`, kept until
        // the timer's destroy is scheduled, which the caller's timer reference precedes.
        Some(unsafe { ProcRef::with_borrowed(raw, f) })
    }

    /// `tmr->head.receiver.proc = proc` with `ERTS_P2P_FLG_INC_REFC`.
    pub(crate) fn set_bif_receiver(self, process: ProcRef) {
        self.get().set_receiver_proc(process.into_raw());
    }

    /// `tmr->head.receiver.port` of a port timer, borrowed under the timer's reference.
    // Port of erts/emulator/beam/erl_hl_timer.c (tw_port_timeout, hlt_port_timeout), OTP-29.1.1.
    pub(super) fn receiver_port(self) -> Port {
        // The timer head retains the port until the expiry releases its reference.
        self.get().receiver_port()
    }

    /// `(*tmr->head.receiver.callback)(tmr->head.u.arg)`.
    pub(crate) fn run_callback(self) {
        let (callback, arg) = self.callback();
        callback(arg);
    }

    pub(super) fn callback(self) -> (TimerCallback, *mut std::ffi::c_void) {
        self.get().callback()
    }

    /// "Reference to process/port can be dropped at once."
    // Port of erts/emulator/beam/erl_hl_timer.c (schedule_tw_timer_destroy,
    // schedule_hl_timer_destroy), OTP-29.1.1.
    fn drop_receiver(self) {
        let head = self.get();
        if head.has(ERTS_TMR_ROFLG_PROC) {
            let raw = head.receiver_proc();
            if !raw.is_null() {
                // SAFETY: the word held the reference `into_raw` gave up; taken back once.
                drop(unsafe { ProcRef::from_raw(raw) });
            }
        } else if head.has(ERTS_TMR_ROFLG_PORT) {
            // SAFETY: the last timer reference transfers the retained port count back once.
            drop(unsafe { PortRef::from_raw(head.receiver_port().as_ptr()) });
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
        (self.get().roflgs.get() & ERTS_TMR_ROFLG_SID_MASK) as usize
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
        Self(
            NonNull::new(arg.cast()).expect("timer arg is a timer allocation"),
            PhantomData,
        )
    }

    /// `tmr->time.tree.parent`, with the low bits holding the red and same-time flags.
    pub(super) fn time_parent_word(self) -> usize {
        self.time_tree().parent.get()
    }

    pub(super) fn set_time_parent_word(self, word: usize) {
        self.time_tree().parent.set(word);
    }

    pub(super) fn time_children(self) -> (Option<Self>, Option<Self>) {
        let links = self.time_tree().links.get();
        // SAFETY: this timer is a tree node whenever the RB-tree API reads its branch links.
        let branch = unsafe { links.tree };
        (
            Self::from_time_link(branch.left),
            Self::from_time_link(branch.right),
        )
    }

    pub(super) fn set_time_children(self, left: Option<Self>, right: Option<Self>) {
        self.time_tree().links.set(TimeLinks {
            tree: TimeTreeBranch {
                left: Self::time_link(left),
                right: Self::time_link(right),
            },
        });
    }

    pub(super) fn time_list_links(self) -> (Option<Self>, Option<Self>) {
        let links = self.time_tree().links.get();
        // SAFETY: this timer is a same-time list member whenever the list API reads these links.
        let list = unsafe { links.list };
        (
            Self::from_time_link(list.prev),
            Self::from_time_link(list.next),
        )
    }

    pub(super) fn set_time_list_links(self, prev: Option<Self>, next: Option<Self>) {
        self.time_tree().links.set(TimeLinks {
            list: SameTimeListLinks {
                prev: Self::time_link(prev),
                next: Self::time_link(next),
            },
        });
    }

    pub(super) fn time_same_time(self) -> Option<Self> {
        Self::from_time_link(self.time_tree().same_time.get())
    }

    pub(super) fn set_time_same_time(self, timer: Option<Self>) {
        self.time_tree().same_time.set(Self::time_link(timer));
    }

    /// The address of the `same_time` root slot, encoded in list-root parent pointers by erts.
    pub(super) fn time_same_time_slot(self) -> usize {
        std::ptr::from_ref(&self.time_tree().same_time).expose_provenance()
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
        NonNull::new(link.cast()).map(|head| Self(head, PhantomData))
    }

    /// `(ErtsBifTimer *) tmr`.
    fn bif_ptr(self) -> *mut BifEntry {
        debug_assert!(self.is_bif_timer());
        self.0.as_ptr().cast()
    }

    /// `&tmr->btm`: the BIF-timer part, linked into both trees.
    pub(super) fn bif_node_ptr(self) -> *mut BifTimerNode {
        // SAFETY: only the field address of the live BIF timer allocation is taken.
        unsafe { &raw mut (*self.bif_ptr()).btm }
    }

    /// `tmr->btm` of a BIF timer.
    pub(crate) fn btm<'a>(self) -> Pin<&'a BifTimerNode> {
        // SAFETY: the node is embedded in the pinned, live BIF timer allocation.
        unsafe { Pin::new_unchecked(&*self.bif_node_ptr()) }
    }

    /// `&tmr->btm` for the process tree, under the receiver's BTM lock.
    pub(super) fn btm_mut<'a>(self) -> Pin<&'a mut BifTimerNode> {
        // SAFETY: as `btm`; the tree links are only touched under their lock.
        unsafe { Pin::new_unchecked(&mut *self.bif_node_ptr()) }
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (bif_timer_timeout), OTP-29.1.1: the removal
    // from the receiver's tree under its BTM lock.
    pub(super) fn unlink_bif_timer(self, process: &ProcRef) -> bool {
        let mut btm = process.lock_btm();
        let exiting = process
            .proc_state()
            .read_acqb()
            .intersects(crate::psflg::EXITING);
        !exiting && process.bif_timers(&mut btm).delete_timer(self)
    }

    /// `tmr->btm.proc_tree.parent = ERTS_HLT_PFIELD_NOT_IN_TABLE` of a timer the exiting
    /// receiver's tree walk visits.
    // Port of erts/emulator/beam/erl_hl_timer.c (exit_cancel_bif_timer), OTP-29.1.1.
    pub(super) fn set_proc_tree_not_in_table(self) {
        let node = self.bif_node_ptr();
        debug_assert!(P::in_table(node));
        P::set_not_in_table(node);
    }

    /// Read the immutable timeout position of a timer still protected by thread progress.
    // Port of erts/emulator/beam/erl_hl_timer.c (time_left_for_timer_in_msec,
    // erts_read_port_timer, access_btm), OTP-29.1.1.
    pub(crate) fn read_timeout(self) -> u64 {
        if self.hlt() {
            self.hl_timeout()
        } else if self.is_proc_timer() && !self.is_bif_timer() {
            // A receive timer re-armed in place: its deadline, not the earlier wheel position.
            self.tw_deadline()
        } else {
            // SAFETY: the timer allocation stays live through the calling thread's progress
            // interval; the deadline and deferred-cleanup value share the first atomic word.
            unsafe { TWheelTimer::read_timeout_at(self.tw_ptr()) as u64 }
        }
    }

    /// The timer a tree node is embedded in (`ErtsBifTimer *` is the node's container).
    fn of_bif_node(node: *mut BifTimerNode) -> Self {
        let offset = offset_of!(BifEntry, btm);
        Self::from_arg(node.cast::<u8>().wrapping_sub(offset).cast())
    }

    fn queue_link(self) -> *mut () {
        self.0.as_ptr().cast()
    }
    /// The live timer. The owning service holds a reference to it for as long as it reaches it
    /// through its wheel, time tree or BTM tree.
    pub(super) fn get<'a>(self) -> &'a TimerHead {
        // SAFETY: every variant begins with its head and is kept alive through thread progress.
        unsafe { self.0.as_ref() }
    }

    fn hl_timer<'a>(self) -> &'a HlTimer {
        debug_assert!(self.hlt());
        // SAFETY: the flags select the high-level layout. The time union is interior mutable.
        unsafe { &*self.0.as_ptr().cast::<HlTimer>() }
    }

    pub(super) fn hl_timeout(self) -> u64 {
        self.hl_timer().timeout
    }

    fn time_tree<'a>(self) -> &'a HlTimeTree {
        // SAFETY: only the owning scheduler reads the time tree while this member is active.
        unsafe { &*self.hl_timer().time.get().cast::<HlTimeTree>() }
    }

    fn tw_ptr(self) -> *mut TWheelTimer {
        // Only the address of the wheel/cleanup union is taken.
        self.tw_timer().u.get().cast()
    }

    pub(super) fn tw<'a>(self) -> Pin<&'a TWheelTimer> {
        // SAFETY: the owning scheduler accesses its pinned wheel node before retirement.
        unsafe { Pin::new_unchecked(&*self.tw_ptr()) }
    }

    pub(super) fn wheel_active(self) -> bool {
        if self.hlt() {
            self.time_parent_word() != TIME_RBT_NOT_IN_TABLE
        } else {
            self.tw().is_active()
        }
    }

    /// The last reference is gone: free the timer once every thread that may still read it
    /// (a remote canceller after its `refc` decrement) has passed thread progress.
    // Port of erts/emulator/beam/erl_hl_timer.c (schedule_tw_timer_destroy,
    // schedule_hl_timer_destroy), OTP-29.1.1.
    pub(super) fn schedule_destroy(self) {
        debug_assert!(!self.wheel_active());
        debug_assert_eq!(self.get().references(), 0);
        debug_assert!(!self.is_bif_timer() || !BtmRbt::in_table(self.bif_node_ptr()));
        self.drop_receiver();
        let lop = if self.hlt() {
            self.hl_timer().time.get().cast::<ErtsThrPrgrLaterOp>()
        } else {
            self.tw_ptr().cast()
        };
        // Both OTP destroy schedulers charge sizeof(ErtsHLTimer) for a non-BIF timer.
        let size = if self.is_bif_timer() {
            size_of::<BifEntry>()
        } else {
            size_of::<HlTimer>()
        };
        crate::erts_schedule_thr_prgr_later_cleanup_op(
            scheduled_timer_destroy,
            self.as_arg(),
            lop,
            size,
        );
    }

    /// Destroys a timer that was never shared or whose scheduler has stopped.
    pub(super) fn destroy(self) {
        if !self.hlt() {
            // SAFETY: the unshared wheel node is still the active union member. Dropping the
            // node enforces that the wheel has unlinked it before its allocation is freed.
            unsafe { std::ptr::drop_in_place(self.tw_ptr()) };
        }
        self.drop_receiver();
        scheduled_timer_destroy(self.as_arg());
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

    fn with_head_mut(&self, owner: &crate::TimerService, f: impl FnOnce(&mut CanceledQueueHead)) {
        assert!(std::ptr::eq(self, &owner.canceled_queue));
        let head = self.head.get();
        // SAFETY: the service is !Sync. Only its scheduler calls these private operations,
        // and their closures do not re-enter while the head is borrowed.
        f(unsafe { &mut *head });
    }

    fn next(&self, node: *mut ()) -> &AtomicPtr<()> {
        if node == self.marker() {
            self.tail.marker.queue_next()
        } else {
            TimerPtr::from_arg(node).get().queue_next()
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
pub(super) fn cq_enqueue(cq: &CanceledTimerQueue, timer: TimerPtr, cinit: isize) -> bool {
    let this = timer.queue_link();
    timer
        .get()
        .queue_next()
        .store(std::ptr::null_mut(), Ordering::Relaxed);

    let mut enq = cq.tail.last.load(Ordering::Relaxed);
    let itmp = cq.next(enq).compare_exchange(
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
        timer.get().queue_next().store(itmp, Ordering::Relaxed);
        match cq
            .next(enq)
            .compare_exchange(itmp, this, Ordering::Release, Ordering::Relaxed)
        {
            Ok(_) => return false,
            Err(itmp2) => {
                if i & 1 == 0 {
                    itmp = itmp2;
                } else {
                    enq = itmp2;
                    itmp = cq.next(enq).load(Ordering::Acquire);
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
fn check_insert_marker(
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
            .next(last)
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
fn cq_dequeue(cq: &CanceledTimerQueue, owner: &crate::TimerService) -> Option<TimerPtr> {
    let mut result = None;
    cq.with_head_mut(owner, |head| {
        if head.first == head.unref_end {
            return;
        }

        let mut timer = head.first;
        if timer == cq.marker() {
            assert_ne!(head.used_marker, 0);
            head.used_marker = 0;
            timer = cq.next(timer).load(Ordering::Relaxed);
            if timer == head.unref_end {
                head.first = timer;
                return;
            }
        }

        head.first = cq.next(timer).load(Ordering::Relaxed);
        assert!(!head.first.is_null());
        result = Some(TimerPtr::from_arg(timer));
    });
    result
}

// Port of erts/emulator/beam/erl_hl_timer.c:1660-1687 (cq_check_incoming), OTP-29.1.1.
fn cq_check_incoming(
    cq: &CanceledTimerQueue,
    owner: &crate::TimerService,
    managed: &ErtsThrPrgrData,
) -> bool {
    let mut ilast = cq.tail.last.load(Ordering::Relaxed);
    let mut has_incoming = true;
    cq.with_head_mut(owner, |head| {
        if ilast == cq.marker() && head.first == cq.marker() {
            has_incoming = false;
            return;
        }

        if head.next.thr_progress_reached != 0
            || crate::thr_progress::has_reached_value(head.next.thr_progress)
        {
            head.next.thr_progress_reached = 1;
            fence(Ordering::Acquire);
            head.unref_end = head.next.unref_end;
            ilast = check_insert_marker(cq, head, ilast);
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
fn store_earliest_thr_prgr(
    previous: &mut Option<u64>,
    cq: &CanceledTimerQueue,
    owner: &crate::TimerService,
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
pub(crate) fn handle_canceled_queue(
    cq: &CanceledTimerQueue,
    owner: &crate::TimerService,
    managed: &ErtsThrPrgrData,
    use_limit: bool,
    ops_limit: usize,
    mut cleanup: impl FnMut(TimerPtr),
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
            let need_progress = cq_check_incoming(cq, owner, managed);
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
        let need_progress = cq_check_incoming(cq, owner, managed);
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

// Port of erts/emulator/beam/erl_hl_timer.c (scheduled_tw_timer_destroy,
// scheduled_hl_timer_destroy, timer_destroy), OTP-29.1.1.
fn scheduled_timer_destroy(data: *mut ()) {
    let timer = TimerPtr::from_arg(data);
    let head = timer.get();
    let (btm, hlt, pre) = (
        head.has(ERTS_TMR_ROFLG_BIF_TMR),
        head.has(ERTS_TMR_ROFLG_HLT),
        head.has(ERTS_TMR_ROFLG_PRE_ALC),
    );
    if btm {
        let raw = data.cast::<BifEntry>();
        // SAFETY: the BIF timer's payload stays initialized independently of its type union.
        // The last reference passed thread progress and the payload is never read again.
        unsafe { std::ptr::drop_in_place(&raw mut (*raw).btm) };
        if pre {
            let freed = NonNull::new(raw.cast::<u8>()).is_some_and(bif_timer_pre_free);
            debug_assert!(freed, "a pre-allocated timer is a bif_timer_pre block");
        } else {
            fix_free_payload_at(ErtsAlcType::BIF_TIMER, raw.cast());
        }
    } else {
        if hlt {
            fix_free_payload_at(ErtsAlcType::HL_PTIMER, data.cast());
        } else {
            let cix = crate::erts_get_scheduler_id() as isize - 1;
            let block = timer.0.cast();
            if !TW_TIMER_PRE.get().free(cix, block) {
                fix_free_payload_at(ErtsAlcType::LL_PTIMER, data.cast());
            }
        }
    }
}

/// `ErtsTWTimer.u`: the wheel node becomes a later-op once the last reference is gone.
#[repr(C)]
union TwTimerData {
    tw: ManuallyDrop<TWheelTimer>,
    cleanup: ManuallyDrop<ErtsThrPrgrLaterOp>,
}

/// `ErtsTWTimer`, allocated by `create_tw_timer`.
#[repr(C)]
struct TwTimer {
    head: TimerHead,
    u: UnsafeCell<TwTimerData>,
}

/// An `ERTS_ALC_T_LL_PTIMER` block: the wheel timer of a process or port. The words behind the
/// `ErtsTWTimer` are of a receive timer, and not in erts.
#[repr(C)]
struct LlPTimer {
    tw: TwTimer,
    /// The deadline the owner last armed, at or after the wheel position (a parked timer
    /// re-armed in place fires early and is re-inserted; see `rearm_parked_proc_timer`), or
    /// `DEADLINE_UNREAD` and the scheduler it was armed on.
    deadline: AtomicU64,
    /// The timeout last armed, in ms.
    tmo: AtomicU32,
    /// The timeout that led to the wheel position, in ms.
    pos_tmo: AtomicU32,
}

/// `LlPTimer::deadline`: the timer waits for `tmo` ms from a moment at which the clock was not
/// read; the low bits are the scheduler that reads it next (`UnreadDeadlines`).
const DEADLINE_UNREAD: u64 = 1 << 63;

impl TwTimer {
    fn new(flags: u32) -> Self {
        Self {
            head: TimerHead::timer(flags),
            u: UnsafeCell::new(TwTimerData {
                tw: ManuallyDrop::new(TWheelTimer::new()),
            }),
        }
    }
}

impl TimerPtr {
    fn tw_timer<'a>(self) -> &'a TwTimer {
        debug_assert!(!self.hlt());
        // SAFETY: a wheel timer (a BIF one through `BifEntry.tmr`) begins with the
        // `ErtsTWTimer` layout and stays allocated through thread progress; its fields are
        // interior mutable.
        unsafe { &*self.0.as_ptr().cast::<TwTimer>() }
    }

    /// A wheel timer of a process or port.
    fn ll_ptimer<'a>(self) -> &'a LlPTimer {
        debug_assert!(!self.hlt() && !self.is_bif_timer() && !self.is_paused());
        // SAFETY: `tw_timer_alloc` allocated the block and wrote all of it; it stays allocated
        // through thread progress, and its fields are interior mutable.
        unsafe { &*self.0.as_ptr().cast::<LlPTimer>() }
    }

    /// The deadline of a wheel receive timer that has been armed at a known time.
    pub(super) fn tw_deadline(self) -> u64 {
        let deadline = self.ll_ptimer().deadline.load(Ordering::Relaxed);
        debug_assert_eq!(deadline & DEADLINE_UNREAD, 0);
        deadline
    }

    /// The deadline of a wheel receive timer whose wheel position has come up, and the timeout
    /// it was armed with. `from_now` tells the deadline of a timeout that starts now, for a
    /// timer whose scheduler has not read the clock since it was armed.
    pub(super) fn fix_tw_deadline(self, from_now: impl FnOnce(i64) -> u64) -> (u64, u32) {
        let timer = self.ll_ptimer();
        let tmo = timer.tmo.load(Ordering::Relaxed);
        let armed = timer.deadline.load(Ordering::Relaxed);
        if armed & DEADLINE_UNREAD == 0 {
            return (armed, tmo);
        }
        let deadline = from_now(i64::from(tmo));
        match timer
            .deadline
            .compare_exchange(armed, deadline, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => (deadline, tmo),
            // Its scheduler has read the clock meanwhile.
            Err(read) => (read, tmo),
        }
    }

    /// The timeout of a wheel receive timer armed so recently that the clock has not been read
    /// since: all of it is left.
    pub(super) fn unread_tmo(self) -> Option<u32> {
        if self.hlt() {
            return None;
        }
        let timer = self.ll_ptimer();
        (timer.deadline.load(Ordering::Relaxed) & DEADLINE_UNREAD != 0)
            .then(|| timer.tmo.load(Ordering::Relaxed))
    }

    /// Links a wheel receive timer at `deadline`, `tmo` ms after some moment that has passed.
    pub(super) fn set_tw_deadline(self, deadline: u64, tmo: u32) {
        let timer = self.ll_ptimer();
        timer.deadline.store(deadline, Ordering::Relaxed);
        timer.tmo.store(tmo, Ordering::Relaxed);
        timer.pos_tmo.store(tmo, Ordering::Relaxed);
    }

    /// A deadline `tmo` ms from now is not before the wheel position, which is some earlier
    /// moment and [`LlPTimer::pos_tmo`]. Asked by the owner of a parked timer.
    pub(super) fn reaches_tw_pos(self, tmo: u32) -> bool {
        tmo >= self.ll_ptimer().pos_tmo.load(Ordering::Relaxed)
    }

    /// The owner arms its parked timer for `tmo` ms from now, a time that `esdp` reads later.
    pub(super) fn arm_tw_unread(self, esdp: &crate::ErtsSchedulerData, tmo: u32) {
        let timer = self.ll_ptimer();
        timer.tmo.store(tmo, Ordering::Relaxed);
        timer
            .deadline
            .store(DEADLINE_UNREAD | esdp.no as u64, Ordering::Relaxed);
    }

    /// The owner parked the timer, which has no deadline then.
    pub(super) fn clear_tw_deadline(self) {
        self.ll_ptimer().deadline.store(0, Ordering::Relaxed);
    }

    /// The wheel position a wheel timer is linked at, also of another scheduler's timer.
    pub(super) fn tw_pos(self) -> u64 {
        // SAFETY: the timer allocation stays live through the calling thread's progress
        // interval; the position is an atomic word.
        unsafe { TWheelTimer::read_timeout_at(self.tw_ptr()) as u64 }
    }
}

/// `ErtsHLTimerTimeTree`, in the scheduler tree or a same-time list.
#[repr(C)]
struct HlTimeTree {
    parent: Cell<usize>,
    links: Cell<TimeLinks>,
    same_time: Cell<*mut ()>,
}

/// `ErtsHLTimer.time`: the owning scheduler no longer uses the tree when it retires the timer.
#[repr(C)]
union HlTimerData {
    tree: ManuallyDrop<HlTimeTree>,
    cleanup: ManuallyDrop<ErtsThrPrgrLaterOp>,
}

/// `ErtsHLTimer`, allocated by `create_hl_timer`.
#[repr(C)]
struct HlTimer {
    head: TimerHead,
    timeout: u64,
    time: UnsafeCell<HlTimerData>,
}

impl HlTimer {
    fn new(flags: u32, timeout: u64) -> Self {
        Self {
            head: TimerHead::timer(flags),
            timeout,
            time: UnsafeCell::new(HlTimerData {
                tree: ManuallyDrop::new(HlTimeTree {
                    parent: Cell::new(TIME_RBT_NOT_IN_TABLE),
                    links: Cell::new(TimeLinks {
                        tree: TimeTreeBranch {
                            left: std::ptr::null_mut(),
                            right: std::ptr::null_mut(),
                        },
                    }),
                    same_time: Cell::new(std::ptr::null_mut()),
                }),
            }),
        }
    }
}

/// `ErtsBifTimer.type` has the layout of its wheel or high-level timer.
#[repr(C)]
union TimerType {
    twt: ManuallyDrop<TwTimer>,
    hlt: ManuallyDrop<HlTimer>,
}

/// `ErtsBifTimer`: the timer type, followed by its state, trees and message.
#[repr(C)]
struct BifEntry {
    tmr: TimerType,
    btm: BifTimerNode,
}

// erl_alloc.c erts_alloc_init: fix_type_sizes[LL_PTIMER, HL_PTIMER, BIF_TIMER] =
// erts_timer_type_size(...), the sizes of ErtsTWTimer, ErtsHLTimer and ErtsBifTimer.
const _: () = {
    assert!(size_of::<TimerHead>() == 24);
    assert!(size_of::<LlPTimer>() == arinsal_alloc::typed::LL_PTIMER_SIZE);
    assert!(size_of::<HlTimer>() == arinsal_alloc::typed::HL_PTIMER_SIZE);
    assert!(size_of::<BifEntry>() == arinsal_alloc::typed::BIF_TIMER_SIZE);
};

/// `ErtsPausedProcTimer`: the `ERTS_ALC_T_PAUSED_TIMER` block `c_p->common.timer` holds while
/// suspends hold the receive timer. The head copies the paused timer's `roflgs` (with
/// `ERTS_TMR_ROFLG_PAUSED`) and receiver, so the word stays an `ErtsTimer *`.
// Port of erts/emulator/beam/erl_hl_timer.c (ErtsPausedProcTimer), OTP-29.1.1.
#[repr(C)]
struct PausedProcTimer {
    head: TimerHead,
    time_left_in_msec: Cell<u64>,
    count: Cell<usize>,
}

impl TimerPtr {
    /// `tmr->head.roflgs & ERTS_TMR_ROFLG_PAUSED`: an [`PausedProcTimer`], not a live timer.
    pub(crate) fn is_paused(self) -> bool {
        self.get().has(ERTS_TMR_ROFLG_PAUSED)
    }

    fn paused_proc<'a>(self) -> &'a PausedProcTimer {
        debug_assert!(self.is_paused());
        // SAFETY: `ERTS_TMR_ROFLG_PAUSED` selects the paused layout; `c_p->common.timer` keeps
        // the block alive and only the owner, under MAIN, reaches it.
        unsafe { &*self.0.as_ptr().cast::<PausedProcTimer>() }
    }

    /// The paused copy of this receive timer: `roflgs | ERTS_TMR_ROFLG_PAUSED`, one reference,
    /// the same receiver, `count = 1`.
    // Port of erts/emulator/beam/erl_hl_timer.c:1029 (create_paused_proc_timer), OTP-29.1.1.
    pub(crate) fn create_paused_proc(self, time_left_in_msec: u64) -> Self {
        let head = self.get();
        debug_assert!(head.has(ERTS_TMR_ROFLG_PROC));
        let paused = TimerHead::timer(head.roflgs.get() | ERTS_TMR_ROFLG_PAUSED);
        paused.set_receiver_proc(head.receiver_proc());
        let block = paused_timer_alloc(PausedProcTimer {
            head: paused,
            time_left_in_msec: Cell::new(time_left_in_msec),
            count: Cell::new(1),
        });
        Self::from_arg(block.cast())
    }

    /// `pptmr->count++`: a nested suspend reuses the paused timer.
    pub(crate) fn paused_proc_inc(self) {
        let paused = self.paused_proc();
        paused.count.set(paused.count.get() + 1);
    }

    /// `pptmr->count -= 1`: the time left once the last suspend is gone.
    // Port of erts/emulator/beam/erl_hl_timer.c:2919 (erts_resume_paused_proc_timer), OTP-29.1.1.
    pub(crate) fn paused_proc_dec(self) -> Option<u64> {
        let paused = self.paused_proc();
        debug_assert!(paused.count.get() > 0);
        paused.count.set(paused.count.get() - 1);
        (paused.count.get() == 0).then(|| paused.time_left_in_msec.get())
    }

    /// Drop a reference to a paused timer and free it with the last one.
    // Port of erts/emulator/beam/erl_hl_timer.c:1060 (paused_proc_timer_dec_refc), OTP-29.1.1.
    pub(crate) fn paused_proc_timer_dec_refc(self) {
        if self.paused_proc().head.release_reference() {
            let _ = paused_timer_free(self.0.as_ptr().cast::<PausedProcTimer>());
        }
    }
}

/// `ErtsPausedBifTimer`: one held timer, an `ERTS_ALC_T_PAUSED_TIMER` block prepended to
/// `paused_bif_timers->list`.
// Port of erts/emulator/beam/erl_hl_timer.c (ErtsPausedBifTimer), OTP-29.1.1.
struct PausedBifTimerNode {
    next: *mut PausedBifTimerNode,
    timer: super::PausedBifTimer,
}

/// `ErtsPausedBifTimers`: the `ERTS_ALC_T_PAUSED_TIMER` block `p->paused_bif_timers` points
/// to while a suspend holds the process's BIF timers.
// Port of erts/emulator/beam/erl_hl_timer.c (ErtsPausedBifTimers), OTP-29.1.1.
pub(crate) struct PausedBifTimers {
    count: u32,
    list: *mut PausedBifTimerNode,
}

/// `p->paused_bif_timers`, borrowed exclusively: null, or the [`PausedBifTimers`] block a
/// suspend allocated.
// Port of erts/emulator/beam/erl_process.h (`Process.paused_bif_timers`), OTP-29.1.1.
pub(crate) struct PausedBifTimersPtr<'r>(&'r mut *mut ErtsPausedBifTimers);

fn paused_timer_alloc<T>(value: T) -> *mut T {
    let size = size_of::<T>();
    let block = arinsal_alloc::typed::erts_alloc_fnf(ErtsAlcType::PAUSED_TIMER, size)
        .unwrap_or_else(|_| {
            arinsal_alloc::typed::erts_alloc_enomem(ErtsAlcType::PAUSED_TIMER, size)
        })
        .cast::<T>();
    // SAFETY: the typed allocation is sized and word aligned for `T`, and still private.
    unsafe { block.as_ptr().write(value) };
    block.as_ptr()
}

fn paused_timer_free<T>(block: *mut T) -> T {
    let block = NonNull::new(block).expect("ERTS_ALC_T_PAUSED_TIMER block");
    // SAFETY: `block` came from `paused_timer_alloc::<T>` and its owner has just unlinked it.
    let value = unsafe { block.as_ptr().read() };
    arinsal_alloc::typed::erts_free(ErtsAlcType::PAUSED_TIMER, block.cast());
    value
}

impl<'r> PausedBifTimersPtr<'r> {
    /// The field `p->paused_bif_timers` as its owner borrows it.
    pub(crate) fn new(field: &'r mut *mut ErtsPausedBifTimers) -> Self {
        Self(field)
    }

    /// The block while a suspend holds the timers; erl_hl_timer.c completes
    /// `ErtsPausedBifTimers` as [`PausedBifTimers`].
    pub(crate) fn get(&mut self) -> Option<&mut PausedBifTimers> {
        // SAFETY: a non-null field owns its block, a `PausedBifTimers` from `create`; the
        // `&mut` borrow comes from the BTM lock.
        unsafe { (*self.0).cast::<PausedBifTimers>().as_mut() }
    }

    /// The first pause: `erts_alloc(ERTS_ALC_T_PAUSED_TIMER, sizeof(ErtsPausedBifTimers))` with
    /// `count = 1` and an empty list.
    // Port of erts/emulator/beam/erl_hl_timer.c (erts_pause_bif_timers), OTP-29.1.1.
    pub(crate) fn create(&mut self) -> &mut PausedBifTimers {
        debug_assert!(self.0.is_null());
        *self.0 = paused_timer_alloc(PausedBifTimers {
            count: 1,
            list: std::ptr::null_mut(),
        })
        .cast();
        self.get().expect("just allocated")
    }

    /// Free the remaining held timers with their messages and the block, and clear the field.
    // Port of erts/emulator/beam/erl_hl_timer.c (erts_destroy_paused_bif_timers, and the end of
    // erts_resume_paused_bif_timers), OTP-29.1.1.
    pub(crate) fn destroy(&mut self) {
        let block = std::mem::replace(self.0, std::ptr::null_mut());
        let mut paused = paused_timer_free(block.cast::<PausedBifTimers>());
        while paused.pop().is_some() {}
    }
}

impl PausedBifTimers {
    /// `++paused_bif_timers->count`: a nested suspend.
    pub(crate) fn inc(&mut self) {
        debug_assert!(self.count > 0);
        self.count += 1;
    }

    /// `--paused_bif_timers->count`: the suspends still active.
    pub(crate) fn dec(&mut self) -> u32 {
        debug_assert!(self.count > 0);
        self.count -= 1;
        self.count
    }

    /// Prepend a held timer in its own `ERTS_ALC_T_PAUSED_TIMER` block.
    // Port of erts/emulator/beam/erl_hl_timer.c (create_paused_bif_timer), OTP-29.1.1.
    pub(crate) fn push(&mut self, timer: super::PausedBifTimer) {
        debug_assert!(self.count > 0);
        self.list = paused_timer_alloc(PausedBifTimerNode {
            next: self.list,
            timer,
        });
    }

    /// Unlink the head of the list and free its block; the caller owns the timer's message.
    // Port of erts/emulator/beam/erl_hl_timer.c (destroy_paused_bif_timer), OTP-29.1.1.
    pub(crate) fn pop(&mut self) -> Option<super::PausedBifTimer> {
        if self.list.is_null() {
            return None;
        }
        let node = paused_timer_free(self.list);
        self.list = node.next;
        Some(node.timer)
    }
}

pub(crate) struct Rbt<'r, I: RbtInstance> {
    root: &'r Cell<*mut ErtsBifTimers>,
    _instance: PhantomData<(I, &'r mut *mut ErtsBifTimers)>,
}

/// `Process.bif_timers`, protected by `ERTS_PROC_LOCK_BTM`.
pub(crate) type BifTimerTree<'r> = Rbt<'r, ProcBtmRbt>;

/// `srv->btm_tree`: the active BIF timers of one timer service by `refn`.
pub(crate) type BtmTree<'r> = Rbt<'r, BtmRbt>;

/// The `srv->btm_tree` root word of one timer service.
#[derive(Default)]
pub(crate) struct BtmTreeRoot(Cell<*mut ErtsBifTimers>);

// SAFETY: the root and node links are touched only by the scheduler owning the service.
unsafe impl Send for BtmTreeRoot {}

impl BtmTreeRoot {
    /// `&srv->btm_tree` as the tree its `btm_rbt_*` calls work on.
    pub(crate) fn tree(&self) -> BtmTree<'_> {
        Rbt {
            root: &self.0,
            _instance: PhantomData,
        }
    }
}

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
    const WORDS: usize = 3;

    pub(crate) fn new(bif_timers: *mut ErtsBifTimers, cursor: BifTimerYieldCursor) -> Self {
        let mut block = AllocBlock::new(ErtsAlcType::BTM_YIELD_STATE, Self::WORDS);
        Self::write(&mut block, bif_timers, cursor);
        Self(block)
    }

    /// `ys->bif_timers`: the root of the tree being destroyed.
    pub(crate) fn bif_timers(&self) -> *mut ErtsBifTimers {
        self.0.as_slice()[0] as usize as *mut ErtsBifTimers
    }

    pub(crate) fn cursor(&self) -> BifTimerYieldCursor {
        let words = self.0.as_slice();
        BifTimerYieldCursor {
            x: words[1] as usize as *mut (),
            up: words[2] != 0,
        }
    }

    pub(crate) fn set(&mut self, bif_timers: *mut ErtsBifTimers, cursor: BifTimerYieldCursor) {
        Self::write(&mut self.0, bif_timers, cursor);
    }

    fn write(block: &mut AllocBlock, bif_timers: *mut ErtsBifTimers, cursor: BifTimerYieldCursor) {
        let words = block.as_mut_slice();
        words[0] = bif_timers as usize as u64;
        words[1] = cursor.x as usize as u64;
        words[2] = u64::from(cursor.up);
    }
}

// SAFETY: resumed under the exiting process's MAIN lock; the cursor points to a pinned
// unprocessed timer node that remains linked in the process tree.
unsafe impl Send for BifTimerYieldState {}

impl<'r, I: RbtInstance> Rbt<'r, I> {
    /// The tree rooted at `root`, as `&p->bif_timers` is passed to `proc_btm_rbt_*`.
    pub(crate) fn new(root: &'r mut *mut ErtsBifTimers) -> Self {
        Self {
            root: Cell::from_mut(root),
            _instance: PhantomData,
        }
    }

    /// The root node: erl_hl_timer.c completes `ErtsBifTimers` as the timer whose links are
    /// in its `btm` part.
    fn root(&self) -> *mut BifTimerNode {
        self.root.get().cast()
    }

    fn set_root(&self, node: *mut BifTimerNode) {
        self.root.set(node.cast());
    }

    pub(crate) fn insert(&mut self, node: Pin<&mut BifTimerNode>) {
        // SAFETY: the caller owns a pinned timer node for the duration of insertion.
        let node = unsafe { Pin::get_unchecked_mut(node) as *mut BifTimerNode };
        self.insert_node(node);
    }

    /// `btm_rbt_insert(&srv->btm_tree, tmr)` (init_btm_specifics).
    pub(super) fn insert_timer(&self, timer: TimerPtr) {
        self.insert_node(timer.bif_node_ptr());
    }

    /// `if (tmr->btm.tree.parent != ERTS_HLT_PFIELD_NOT_IN_TABLE) { btm_rbt_delete(...);
    /// tmr->btm.tree.parent = ERTS_HLT_PFIELD_NOT_IN_TABLE; }`, as every remover writes it.
    pub(super) fn delete_timer(&self, timer: TimerPtr) -> bool {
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
    pub(crate) fn lookup_timer(&self, key: [u32; 3]) -> Option<TimerPtr> {
        self.lookup(key).map(TimerPtr::of_bif_node)
    }

    /// `btm_rbt_foreach(srv->btm_tree, ...)` over the timers.
    pub(super) fn for_each_timer(&self, mut op: impl FnMut(TimerPtr)) {
        self.for_each_node(|node| op(TimerPtr::of_bif_node(node)));
    }

    // Port of erts/emulator/beam/erl_rbtree.h (rbt_insert) as erl_hl_timer.c:530-625
    // instantiates it for btm and proc_btm, OTP-29.1.1.
    fn insert_node(&self, node: *mut BifTimerNode) {
        debug_assert!(I::left(node).is_null() && I::right(node).is_null());
        // ERTS_RBT_INIT_EMPTY_TNODE.
        I::init_empty_tnode(node);

        let mut parent_node = std::ptr::null_mut();
        let mut cursor = self.root();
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
            self.set_root(node);
        } else if refn_is_lt(node_key(node), node_key(parent_node)) {
            I::set_left(parent_node, node);
        } else {
            I::set_right(parent_node, node);
        }
        self.insert_fixup(node);
    }

    #[cfg(test)]
    pub(crate) fn remove(&mut self, node: Pin<&mut BifTimerNode>) {
        // Port of erts/emulator/beam/erl_hl_timer.c:580-637 (proc_btm_rbt_delete),
        // using erl_rbtree.h, OTP-29.1.1.
        // SAFETY: the caller owns a pinned timer node for the duration of removal.
        let node = unsafe { Pin::get_unchecked_mut(node) as *mut BifTimerNode };
        self.delete(node);
    }

    /// `proc_btm_rbt_delete` of a linked node; the node stays pinned in its timer allocation.
    fn delete(&self, node: *mut BifTimerNode) {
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
    fn lookup(&self, key: [u32; 3]) -> Option<*mut BifTimerNode> {
        let mut x = self.root();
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
    fn for_each_node(&self, mut op: impl FnMut(*mut BifTimerNode)) {
        let mut node = self.root();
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
    fn insert_fixup(&self, mut node: *mut BifTimerNode) {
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
        I::set_red(self.root(), false);
    }

    // Port of erts/emulator/beam/erl_rbtree.h (proc_btm_rbt_insert), OTP-29.1.1.
    fn rotate_left(&self, x: *mut BifTimerNode) {
        let y = I::right(x);
        let beta = I::left(y);
        I::set_right(x, beta);
        I::set_parent(beta, x);
        let p = I::parent(x);
        I::set_parent(y, p);
        if p.is_null() {
            self.set_root(y);
        } else if x == I::left(p) {
            I::set_left(p, y);
        } else {
            I::set_right(p, y);
        }
        I::set_left(y, x);
        I::set_parent(x, y);
    }

    // Port of erts/emulator/beam/erl_rbtree.h (proc_btm_rbt_insert), OTP-29.1.1.
    fn rotate_right(&self, x: *mut BifTimerNode) {
        let y = I::left(x);
        let beta = I::right(y);
        I::set_left(x, beta);
        I::set_parent(beta, x);
        let p = I::parent(x);
        I::set_parent(y, p);
        if p.is_null() {
            self.set_root(y);
        } else if x == I::right(p) {
            I::set_right(p, y);
        } else {
            I::set_left(p, y);
        }
        I::set_right(y, x);
        I::set_parent(x, y);
    }

    // Port of erts/emulator/beam/erl_rbtree.h (proc_btm_rbt_delete), OTP-29.1.1.
    fn transplant(&self, old: *mut BifTimerNode, new: *mut BifTimerNode) {
        let p = I::parent(old);
        if p.is_null() {
            self.set_root(new);
        } else if old == I::left(p) {
            I::set_left(p, new);
        } else {
            I::set_right(p, new);
        }
        I::set_parent(new, p);
    }

    // Port of erts/emulator/beam/erl_rbtree.h (proc_btm_rbt_delete), OTP-29.1.1.
    fn delete_fixup(&self, mut node: *mut BifTimerNode, mut p: *mut BifTimerNode) {
        while node != self.root() && !I::is_red(node) {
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
                    node = self.root();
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
                    node = self.root();
                    p = std::ptr::null_mut();
                }
            }
        }
        I::set_red(node, false);
    }
}

impl Rbt<'_, ProcBtmRbt> {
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
        mut op: impl FnMut(TimerPtr, isize) -> isize,
    ) -> isize {
        let resume = !state.x.is_null();
        let mut x = if resume {
            debug_assert!(state.up);
            state.x.cast::<BifTimerNode>()
        } else {
            self.root()
        };
        if x.is_null() {
            return reds;
        }

        if resume {
            // `foreach_unordered__` jumps directly to `restart_up`, before the reduction check.
            // The saved callback is therefore always completed on resume.
            // SAFETY: the saved cursor remains an unprocessed node in the process tree.
            let p = P::parent(x);
            reds -= op(TimerPtr::of_bif_node(x), reds);
            if p.is_null() {
                self.set_root(std::ptr::null_mut());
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
                    reds -= op(TimerPtr::of_bif_node(x), reds);
                    if p.is_null() {
                        self.set_root(std::ptr::null_mut());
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
                // SAFETY: `x` is a live node reachable from the exiting process's tree under MAIN.
                let p = P::parent(x);
                reds -= op(TimerPtr::of_bif_node(x), reds);
                if p.is_null() {
                    self.set_root(std::ptr::null_mut());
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

    #[cfg(test)]
    pub(crate) fn entries(&self) -> Vec<u64> {
        let mut result = Vec::new();
        self.for_each(|key| result.push(key));
        result
    }

    /// Traverse each timer without an auxiliary stack.
    // Port of erts/emulator/beam/erl_rbtree.h (proc_btm_rbt_foreach), OTP-29.1.1.
    pub(crate) fn for_each(&self, mut op: impl FnMut(u64)) {
        let mut node = self.root();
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
fn node_key(node: *mut BifTimerNode) -> [u32; 3] {
    node_ref(node).refn
}

/// A linked node of the process tree, read under its BTM lock.
fn node_ref<'a>(node: *mut BifTimerNode) -> &'a BifTimerNode {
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

/// The `parent`/`left`/`right` links of one tree an `ErtsBifTimer` is in. The parent word
/// carries the colour in bit 0, as `ERTS_RBT_GET_PARENT`/`ERTS_RBT_IS_RED` read it.
#[repr(C)]
pub(crate) struct RbLinks {
    parent: usize,
    right: *mut BifTimerNode,
    left: *mut BifTimerNode,
}

impl RbLinks {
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
    fn links(node: *mut BifTimerNode) -> *mut RbLinks;

    fn parent(node: *mut BifTimerNode) -> *mut BifTimerNode {
        if node.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: non-null tree nodes stay allocated while they are linked.
        let parent = unsafe { (*Self::links(node)).parent };
        if parent == BTM_NOT_IN_TREE {
            std::ptr::null_mut()
        } else {
            (parent & !3) as *mut BifTimerNode
        }
    }

    fn left(node: *mut BifTimerNode) -> *mut BifTimerNode {
        if node.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: non-null tree nodes stay allocated while they are linked.
        unsafe { (*Self::links(node)).left }
    }

    fn right(node: *mut BifTimerNode) -> *mut BifTimerNode {
        if node.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: non-null tree nodes stay allocated while they are linked.
        unsafe { (*Self::links(node)).right }
    }

    fn is_red(node: *mut BifTimerNode) -> bool {
        // SAFETY: non-null tree nodes stay allocated while the tree's lock is held.
        !node.is_null() && unsafe { (*Self::links(node)).parent & 1 != 0 }
    }

    fn set_parent(node: *mut BifTimerNode, value: *mut BifTimerNode) {
        if !node.is_null() {
            // SAFETY: non-null tree nodes stay allocated while the tree's lock is held.
            unsafe {
                let links = Self::links(node);
                let flags = (*links).parent & 3;
                (*links).parent = value as usize | flags;
            }
        }
    }

    fn set_left(node: *mut BifTimerNode, value: *mut BifTimerNode) {
        if !node.is_null() {
            // SAFETY: non-null tree nodes stay allocated while the tree's lock is held.
            unsafe { (*Self::links(node)).left = value };
        }
    }

    fn set_right(node: *mut BifTimerNode, value: *mut BifTimerNode) {
        if !node.is_null() {
            // SAFETY: non-null tree nodes stay allocated while the tree's lock is held.
            unsafe { (*Self::links(node)).right = value };
        }
    }

    fn set_red(node: *mut BifTimerNode, value: bool) {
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
    fn init_empty_tnode(node: *mut BifTimerNode) {
        // SAFETY: the caller holds a reference to the unlinked node it is about to insert.
        unsafe {
            let links = Self::links(node);
            (*links).parent = 0;
            (*links).left = std::ptr::null_mut();
            (*links).right = std::ptr::null_mut();
        }
    }

    /// `ERTS_RBT_PFIELD_NOT_IN_TABLE` written into this instance's parent field.
    fn set_not_in_table(node: *mut BifTimerNode) {
        // SAFETY: the caller has just unlinked the node it holds a reference to.
        unsafe { (*Self::links(node)).parent = BTM_NOT_IN_TREE };
    }

    fn in_table(node: *mut BifTimerNode) -> bool {
        // SAFETY: the caller holds a reference to the timer embedding the node.
        unsafe { (*Self::links(node)).parent != BTM_NOT_IN_TREE }
    }

    // Port of erts/emulator/beam/erl_rbtree.h (rbt_delete: the smallest node of a subtree),
    // OTP-29.1.1.
    fn minimum(mut node: *mut BifTimerNode) -> *mut BifTimerNode {
        while !Self::left(node).is_null() {
            node = Self::left(node);
        }
        node
    }
}

/// `proc_btm_rbt_*`: `Process.bif_timers`, links in `btm.proc_tree`, under `ERTS_PROC_LOCK_BTM`.
pub(crate) enum ProcBtmRbt {}

impl RbtInstance for ProcBtmRbt {
    fn links(node: *mut BifTimerNode) -> *mut RbLinks {
        // SAFETY: only the field address is taken; callers pass a live node.
        UnsafeCell::raw_get(unsafe { &raw const (*node).proc_tree })
    }
}

/// `btm_rbt_*`: `srv->btm_tree`, links in `btm.tree`, touched only by the owning scheduler.
pub(crate) enum BtmRbt {}

impl RbtInstance for BtmRbt {
    fn links(node: *mut BifTimerNode) -> *mut RbLinks {
        // SAFETY: only the field address is taken; callers pass a live node.
        UnsafeCell::raw_get(unsafe { &raw const (*node).tree })
    }
}

type P = ProcBtmRbt;

/// Receive timers this scheduler armed since it last read the clock for them. Beyond erts
/// (docs/runtime/receive-timers.md): most receives that wait take their message within
/// microseconds, so the time at which one began to wait is read once for all that still wait at
/// the scheduler's next round of duties.
///
/// A timer in here may have been canceled meanwhile. Its block is freed after thread progress
/// (`schedule_destroy`), and the scheduler empties the list before it reports progress.
pub(crate) struct UnreadDeadlines {
    len: Cell<usize>,
    timers: [Cell<Option<TimerPtr>>; Self::LEN],
}

impl UnreadDeadlines {
    /// More than the shortest runs between two rounds of duties.
    pub(super) const LEN: usize = 16;

    pub(crate) const fn new() -> Self {
        Self {
            len: Cell::new(0),
            timers: [const { Cell::new(None) }; Self::LEN],
        }
    }

    /// Adds `tmr`, just armed by [`TimerPtr::arm_tw_unread`] on `esdp`.
    #[inline(always)]
    pub(super) fn push(&self, esdp: &crate::ErtsSchedulerData, tmr: TimerPtr) {
        let len = self.len.get();
        self.timers[len].set(Some(tmr));
        self.len.set(len + 1);
        if len + 1 == Self::LEN {
            self.read_clock(esdp);
        }
    }

    /// Before `esdp` looks at its timers, reports thread progress, or sleeps.
    #[inline(always)]
    pub(crate) fn settle(&self, esdp: &crate::ErtsSchedulerData) {
        if self.len.get() != 0 {
            self.read_clock(esdp);
        }
    }

    /// Gives every timer in the list that its owner still waits for its deadline, and empties
    /// the list. The clock is not read when none is left.
    #[inline(never)]
    fn read_clock(&self, esdp: &crate::ErtsSchedulerData) {
        let unread = DEADLINE_UNREAD | esdp.no as u64;
        let mut now = None;
        for slot in &self.timers[..self.len.replace(0)] {
            let timer = slot.get().expect("a filled slot").ll_ptimer();
            if timer.deadline.load(Ordering::Relaxed) != unread {
                continue;
            }
            let now = *now.get_or_insert_with(|| super::erts_get_monotonic_time(esdp));
            let deadline =
                super::get_timeout_pos(now, i64::from(timer.tmo.load(Ordering::Relaxed)));
            // Fails when the owner has parked it on another scheduler, or its wheel was faster.
            let _too_late = timer.deadline.compare_exchange(
                unread,
                deadline,
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;

    /// A BIF timer to a process (no `receiver.proc`), outside any wheel.
    fn bif_timer(refn: u64, sid: usize, message: u32) -> TimerPtr {
        let mut heap = arinsal_term::VecHeap::new();
        let message = Term::local_ref(&mut heap, crate::unique::ordinary_ref_words(message.into()));
        let timer = TimerPtr::bif_tw_timer_alloc(false);
        timer
            .get()
            .set_flag(sid as u32 | super::ERTS_TMR_ROFLG_PROC);
        timer.get().set_receiver_process(None);
        timer.get().set_reference_count(2);
        timer.init_btm(crate::unique::ordinary_ref_words(refn), message);
        timer
    }

    fn validate(
        node: *mut BifTimerNode,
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

    fn validate_tree(tree: &BifTimerTree) {
        let root = tree.root();
        assert!(!P::is_red(root));
        assert_eq!(P::parent(root), std::ptr::null_mut());
        let count = validate(root, None, None).1;
        assert_eq!(tree.len(), count);
        assert_eq!(tree.entries().len(), count);
    }

    fn post_order(node: *mut BifTimerNode, out: &mut Vec<u64>) {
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
        let mut root = std::ptr::null_mut();
        let mut tree = BifTimerTree::new(&mut root);
        let mut nodes = (1..=2_000)
            .map(|key| Box::pin(BifTimerNode::new([key, 0, 0], Term::NIL)))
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
        arinsal_alloc::typed::configure(1, 0);
        let mut root = std::ptr::null_mut();
        let mut tree = BifTimerTree::new(&mut root);
        // exit_cancel reads the containing timer's `roflgs`: the nodes live in timers.
        let timers = (1..=127u64)
            .map(|key| bif_timer(key, key as usize % 8 + 1, 0))
            .collect::<Vec<_>>();
        for (index, timer) in timers.iter().enumerate() {
            tree.insert(timer.btm_mut());
            assert_eq!(index + 1, tree.len());
        }

        let mut expected = Vec::new();
        post_order(tree.root(), &mut expected);
        let mut actual = Vec::new();
        let mut cancel = |timer: TimerPtr| {
            let key = timer.refn_value();
            // exit_cancel_bif_timer's tree part.
            assert!(timer.btm().cancel());
            timer.set_proc_tree_not_in_table();
            similar_asserts::assert_eq!(timer.sid(), key as usize % 8 + 1);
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
        similar_asserts::assert_eq!(actual, expected);
        assert!(tree.root().is_null());
        assert!(state.x.is_null());
        assert!(!state.up);
        for timer in timers {
            timer.destroy();
        }
    }

    #[test]
    fn wheel_and_process_tree_references_keep_the_embedded_node_alive() {
        arinsal_alloc::typed::configure(1, 0);
        let timer = bif_timer(17, 1, 1);
        assert!(!timer.get().release_reference());
        assert!(timer.get().release_reference());
        similar_asserts::assert_eq!(timer.get().references(), 0);
        timer.destroy();
    }
}
