//! Thread progress for the managed (normal scheduler) threads.
//!
//! Port of erts/emulator/beam/erl_thr_progress.c and erl_thr_progress.h, OTP-29.1.1. Each
//! managed thread confirms the global progress value it has observed in its own slot; the
//! leader advances the global value once every managed thread confirmed it or waits. A
//! thread that needs every managed thread to pass a point (`block`) sets a flag that the
//! managed threads honour at their next progress update. Operations scheduled with
//! erts_schedule_thr_prgr_later_op (erl_process.c, via [`enqueue_later_op`]) run once the global value has reached `confirmed + 2`.
//!
//! Unmanaged threads (dirty schedulers, the main thread) may block and unblock thread
//! progress, and delay progress while they look at memory that a later operation frees
//! ([`erts_thr_progress_unmanaged_delay`]). They do not enqueue later
//! ops: erts `enqueue_later_op` asserts `esdp && !dirty`; those callers use
//! `erts_schedule_misc_aux_work` onto a normal scheduler.

use std::cell::{Cell, UnsafeCell};
use std::sync::atomic::{AtomicI32, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering, fence};

pub mod cache_line;
pub mod erl_alloc_types;
pub mod erl_init;
pub mod ethread;
/// Thread-event and later-operation pointer primitives.
pub mod raw;
pub use cache_line::ErtsCacheAligned;
pub use raw::{
    ErtsThrPrgrCallbacks, ErtsThrPrgrLaterOp, InitOnceStatic, LaterOpHandle,
    erts_thr_progress_register_managed_thread, erts_thr_progress_register_unmanaged_thread,
};

/// A delay of thread progress by an unmanaged thread (erts `ErtsThrPrgrDelayHandle`).
#[must_use]
pub enum DelayHandle {
    /// `ERTS_THR_PRGR_DHANDLE_MANAGED`: a managed thread delays progress by not passing a point.
    Managed,
    /// The index of the unmanaged reference count taken.
    Unmanaged(usize),
}

/// `ERTS_THR_PRGR_VAL_WAITING`.
const VAL_WAITING: u64 = u64::MAX;
/// `ERTS_THR_PRGR_LFLG_BLOCK`.
const LFLG_BLOCK: u32 = 1 << 31;
/// `ERTS_THR_PRGR_LFLG_NO_LEADER`.
const LFLG_NO_LEADER: u32 = 1 << 30;
/// `ERTS_THR_PRGR_LFLG_WAITING_UM`; never set without unmanaged delay handles.
const LFLG_WAITING_UM: u32 = 1 << 29;
/// `ERTS_THR_PRGR_LFLG_ACTIVE_MASK`: the count of active managed threads.
const LFLG_ACTIVE_MASK: u32 = !(LFLG_NO_LEADER | LFLG_BLOCK | LFLG_WAITING_UM);
/// `ERTS_THR_PRGR_BC_FLG_NOT_BLOCKING`.
const BC_FLG_NOT_BLOCKING: u32 = 1 << 31;
/// `ERTS_THR_PRGR_WAKEUP_DATA_SIZE`.
const WAKEUP_DATA_SIZE: usize = 4;
/// `ERTS_THR_PRGR_BM_BITS` / `ERTS_THR_PRGR_BM_SHIFT`.
const UNMANAGED_WAKEUP_BM_BITS: usize = 32;
/// `ERTS_MIN_THR_PRGR_LATER_OPS`: later operations run per pass at least.
const MIN_THR_PRGR_LATER_OPS: usize = 50;
/// `ERTS_SSI_AUX_WORK_THR_PRGR_LATER_OP` (erl_process.h).
pub const SSI_AUX_WORK_THR_PRGR_LATER_OP: u32 = 1 << 5;
// Port of erts/emulator/beam/erl_process.c:144-148
// (ERTS_THR_PRGR_LATER_CLEANUP_OP_THRESHOLD_*), OTP-29.1.1: the `+swct` levels.
pub const ERTS_THR_PRGR_LATER_CLEANUP_OP_THRESHOLD_VERY_LAZY: usize = 4 * 1024 * 1024;
pub const ERTS_THR_PRGR_LATER_CLEANUP_OP_THRESHOLD_LAZY: usize = 512 * 1024;
pub const ERTS_THR_PRGR_LATER_CLEANUP_OP_THRESHOLD_MEDIUM: usize = 64 * 1024;
pub const ERTS_THR_PRGR_LATER_CLEANUP_OP_THRESHOLD_EAGER: usize = 16 * 1024;
pub const ERTS_THR_PRGR_LATER_CLEANUP_OP_THRESHOLD_VERY_EAGER: usize = 1024;

/// `thr_prgr_later_cleanup_op_threshold`: bytes of later cleanup operations queued before a
/// thread progress wakeup is requested for them. `erts_sched_set_wake_cleanup_threshold`
/// (`+swct`) sets it before the schedulers start; erts keeps it in erl_process.c, it lives
/// here with the later-op code that reads it.
// Port of erts/emulator/beam/erl_process.c:150 (thr_prgr_later_cleanup_op_threshold),
// OTP-29.1.1.
pub static THR_PRGR_LATER_CLEANUP_OP_THRESHOLD: AtomicUsize =
    AtomicUsize::new(ERTS_THR_PRGR_LATER_CLEANUP_OP_THRESHOLD_MEDIUM);

#[inline(always)]
fn thr_prgr_later_cleanup_op_threshold() -> usize {
    THR_PRGR_LATER_CLEANUP_OP_THRESHOLD.load(Ordering::Relaxed)
}

fn next_val(val: u64) -> u64 {
    let next = val.wrapping_add(1);
    if next == VAL_WAITING { 0 } else { next }
}

// Port of erts/emulator/beam/erl_thr_progress.c (set_mb), OTP-29.1.1.
#[inline]
fn set_mb(slot: &AtomicU64, value: u64) {
    slot.store(value, MB_WRITE_ORDER);
    mb_after_write();
}

// Port of erts/include/internal/ethr_atomics.h (set_mb, add_read_mb, read_band_mb),
// OTP-29.1.1. On AArch64 a release write plus a full barrier also orders a following
// relaxed load. A Rust SeqCst store alone emits STLR, which lacks that ordering.
#[cfg(target_arch = "aarch64")]
const MB_WRITE_ORDER: Ordering = Ordering::Release;
#[cfg(not(target_arch = "aarch64"))]
const MB_WRITE_ORDER: Ordering = Ordering::SeqCst;

/// The barrier of an ethread `_mb` operation, or of an `_acqb` one its caller follows with loads
/// that must see what other threads wrote before they saw this write: on AArch64 an acquire
/// read-modify-write leaves its own write free to become visible after them.
#[inline(always)]
pub fn mb_after_write() {
    #[cfg(target_arch = "aarch64")]
    fence(Ordering::SeqCst);
}

// Port of erts/emulator/beam/erl_thr_progress.h (erts_thr_prgr_read_mb__), OTP-29.1.1.
#[inline]
fn read_mb(slot: &AtomicU64) -> u64 {
    fence(Ordering::SeqCst);
    slot.load(Ordering::Acquire)
}

// Port of erl_thr_progress.h (erts_thr_progress_current_to_later__), OTP-29.1.1.
fn current_to_later(val: u64) -> u64 {
    if val == VAL_WAITING - 2 {
        0
    } else if val == VAL_WAITING - 1 {
        1
    } else {
        val + 2
    }
}

// Port of erl_thr_progress.h (erts_thr_progress_has_passed__), OTP-29.1.1.
fn has_passed(val1: u64, val0: u64) -> bool {
    if ((1u64 << 63) & val1) ^ ((1u64 << 63) & val0) != 0
        && val1 < (1u64 << 62)
        && val0 > (3u64 << 62)
    {
        // `val1` has wrapped but `val0` has not yet wrapped.
        return true;
    }
    val1 > val0
}

/// Whether `val1` has passed `val0` in the wrapped thread-progress sequence.
// Port of erl_thr_progress.h (erts_thr_progress_has_passed), OTP-29.1.1.
pub fn erts_thr_progress_has_passed(val1: u64, val0: u64) -> bool {
    has_passed(val1, val0)
}

// Port of erl_thr_progress.h (erts_thr_progress_has_reached_this), OTP-29.1.1.
fn has_reached_this(this: u64, val: u64) -> bool {
    this == val || erts_thr_progress_has_passed(this, val)
}

/// Whether a cached scheduler progress value has reached `val`.
pub fn erts_thr_progress_has_reached_this(this: u64, val: u64) -> bool {
    has_reached_this(this, val)
}

// Port of erl_thr_progress.h (erts_thr_progress_cmp), OTP-29.1.1.
fn cmp(val1: u64, val2: u64) -> std::cmp::Ordering {
    if val1 == val2 {
        std::cmp::Ordering::Equal
    } else if has_passed(val1, val2) {
        std::cmp::Ordering::Greater
    } else {
        std::cmp::Ordering::Less
    }
}

/// Compare thread-progress values in their wrapped sequence.
pub fn erts_thr_progress_cmp(val1: u64, val2: u64) -> std::cmp::Ordering {
    cmp(val1, val2)
}

/// One managed thread's confirmed value on its own cache line (erts `ErtsThrPrgrArray`).
#[repr(C, align(64))]
struct Slot(AtomicU64);

/// Managed threads to wake when the global value reaches an index (erts
/// `ErtsThrPrgrManagedWakeupData`).
struct WakeupData<'a> {
    len: &'a AtomicU32,
    id: &'a [AtomicU32],
}

/// Two-level unmanaged wakeup bitmap from `ErtsThrPrgrUnmanagedWakeupData`.
struct UnmanagedWakeupData<'a> {
    len: &'a AtomicU32,
    high: &'a [AtomicU32],
    low: &'a [AtomicU32],
}

/// `ethr_event`: the platform event a thread sleeps on.
// Port of erts/include/internal/pthread/ethr_event.h (ethr_event), OTP-29.1.1.
#[derive(Debug)]
#[cfg(target_os = "macos")]
#[repr(C)]
pub struct EthrEvent {
    event: raw::DarwinEvent,
}

/// `ethr_event`: the platform event a thread sleeps on.
// Port of erts/include/internal/pthread/ethr_event.h (ethr_event), OTP-29.1.1.
#[derive(Debug)]
#[cfg(not(target_os = "macos"))]
#[repr(C)]
pub struct EthrEvent {
    event: raw::FutexEvent,
}

impl Default for EthrEvent {
    fn default() -> Self {
        Self::new()
    }
}

/// Outcome of a timed thread-event wait (`ethr_event_twait` return codes `0`, `ETIMEDOUT`,
/// `EINTR`).
// Port of erts/lib_src/pthread/ethr_event.c (`wait__`), OTP-29.1.1.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WaitResult {
    /// Event was set (`0`).
    Signaled,
    /// Timeout expired (`ETIMEDOUT`).
    TimedOut,
    /// Interrupted or spurious wakeup (`EINTR`); caller recomputes remaining timeout and retries.
    Interrupted,
}

impl EthrEvent {
    /// Port of `ethr_event_init` in erts/lib_src/pthread/ethr_event.c, OTP-29.1.1.
    pub const fn new() -> Self {
        #[cfg(target_os = "macos")]
        {
            Self {
                event: raw::DarwinEvent::new(),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            Self {
                event: raw::FutexEvent::new(),
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn event(&self) -> std::pin::Pin<&raw::DarwinEvent> {
        std::pin::Pin::new(&self.event)
    }

    #[cfg(not(target_os = "macos"))]
    fn event(&self) -> &raw::FutexEvent {
        &self.event
    }

    /// Port of `ethr_event_prepare_timed` in erts/lib_src/pthread/ethr_event.c, called from
    /// erts/emulator/beam/erl_process.c:sched_thread_func, OTP-29.1.1.
    #[cfg(target_os = "macos")]
    pub fn prepare_timed(&self) {
        self.event().prepare_timed();
    }

    /// Port of `ethr_event_reset__` in erts/include/internal/pthread/ethr_event.h, OTP-29.1.1.
    pub fn reset(&self) {
        self.event().reset();
    }

    /// Port of `ethr_event_set__` in erts/include/internal/pthread/ethr_event.h, OTP-29.1.1.
    pub fn signal(&self) {
        self.event().signal();
    }

    /// Port of `ethr_event_wait` in erts/lib_src/pthread/ethr_event.c, OTP-29.1.1. As in
    /// erts the event stays set: a waiter resets it before it publishes its next wait.
    pub fn wait(&self) {
        self.event().wait();
    }

    /// Port of `ethr_event_swait` in erts/lib_src/pthread/ethr_event.c, OTP-29.1.1.
    pub fn swait(&self, spincount: i32) {
        self.event().swait(spincount);
    }

    /// Port of `ethr_event_twait` in erts/lib_src/pthread/ethr_event.c, OTP-29.1.1.
    /// Returns [`WaitResult::Signaled`] (`0`), [`WaitResult::TimedOut`] (`ETIMEDOUT`), or
    /// [`WaitResult::Interrupted`] (`EINTR`); the event stays set.
    pub fn twait(&self, timeout: std::time::Duration) -> WaitResult {
        self.event().twait(timeout)
    }
}

/// The fields of `ErtsThrPrgrMiscData` share one cache line.
#[repr(C, align(64))]
struct Misc {
    lflgs: AtomicU32,
    block_count: AtomicU32,
    blocker_event: AtomicPtr<ethread::ErtsTse>,
    /// Unmanaged threads waiting in [`block_thread`] for an unblock, linked through
    /// `tse->next`.
    unmanaged_blockers: AtomicPtr<ethread::ErtsTse>,
    pref_wakeup_used: AtomicU32,
    managed_count: AtomicU32,
    managed_id: AtomicU32,
    unmanaged_next: AtomicU32,
    chk_next_ix: i32,
    umrefc_waiting: AtomicI32,
    umrefc_current: AtomicU32,
}

/// `ErtsThrPrgrUnmanagedRefc` isolates the two delay counters from each other.
#[repr(C, align(64))]
struct UnmanagedRefc(AtomicUsize);

erts_cache_aligned! {
    /// `ErtsThrPrgr.current` has the atomic's natural alignment in OTP-29.1.1.
    static CURRENT: AtomicU64 = AtomicU64::new(0);
}

erts_cache_aligned! {
    /// The furthest progress value any thread has asked for (`erts_thr_progress_later`, a wakeup
    /// request). Beyond erts: erts' leader advances `current` on every managed continuation; here
    /// an active leader steps only while `current` has not reached this value, a block is pending,
    /// or it took over. Values are only compared with [`has_reached_this`], so the wrapped
    /// sequence works as for `current`.
    static DEMAND: AtomicU64 = AtomicU64::new(0);
}

/// Ask the leader to advance progress until it reaches `value`.
#[inline]
fn demand(value: u64) {
    let mut seen = DEMAND.load(Ordering::Relaxed);
    while has_passed(value, seen) {
        match DEMAND.compare_exchange_weak(seen, value, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return,
            Err(now) => seen = now,
        }
    }
}

/// Initialize the shared progress word and the main thread's progress-data slot.
// Port of erts/emulator/beam/erl_thr_progress.c (erts_thr_progress_pre_init), OTP-29.1.1.
pub fn erts_thr_progress_pre_init() {
    raw::erts_thr_progress_pre_init();
}

/// Allocate `intrnl`: the indexed progress, callback and wakeup arrays.
///
/// Port of erts/emulator/beam/erl_thr_progress.c (erts_thr_progress_init), OTP-29.1.1.
/// `erl_start` calls it once on the main thread, before starting its readers.
pub fn erts_thr_progress_init(no_schedulers: usize, managed: usize, unmanaged: usize) {
    raw::erts_thr_progress_init(no_schedulers, managed, unmanaged);
}

/// `intrnl`.
#[inline(always)]
fn intrnl() -> &'static raw::Internal {
    &raw::INTRNL
}

/// Print the current thread-progress value and each managed thread's confirmation.
// Port of erts/emulator/beam/erl_thr_progress.c (erts_thr_progress_dbg_print_state), OTP-29.1.1.
pub fn debug_print_state() {
    eprintln!("--- thread progress ---");
    eprintln!("current={}", current_value());
    for (id, slot) in intrnl().confirmations().iter().enumerate() {
        let value = slot.0.load(Ordering::Relaxed);
        if value == VAL_WAITING {
            eprintln!("  id={id}, current=WAITING");
        } else {
            eprintln!("  id={id}, current={value}");
        }
    }
    eprintln!("-----------------------");
}

/// The process-wide `current_value()` value.
// Port of erts/emulator/beam/erl_thr_progress.h:183-187, OTP-29.1.1.
#[inline]
pub fn current_value() -> u64 {
    CURRENT.load(if is_managed_thread() {
        Ordering::Relaxed
    } else {
        Ordering::Acquire
    })
}

/// `erts_thr_progress_later(NULL)`, using the calling managed thread's confirmed value when set.
// Port of erts/emulator/beam/erl_thr_progress.h:245-260, OTP-29.1.1.
#[inline]
pub fn later_value() -> u64 {
    let confirmed = with_managed_tpd(|tpd| tpd.map(|tpd| tpd.confirmed.get()));
    let value = match confirmed {
        Some(confirmed) => {
            fence(Ordering::SeqCst);
            confirmed
        }
        None => read_mb(&CURRENT),
    };
    let later = current_to_later(value);
    demand(later);
    later
}

/// Whether process-wide thread progress has reached `value`.
// Port of erts/emulator/beam/erl_thr_progress.h:305-308, OTP-29.1.1.
#[inline]
pub fn has_reached_value(value: u64) -> bool {
    has_reached_this(current_value(), value)
}

/// Whether the caller is registered as a managed thread of the process-wide progress domain.
// Port of erts/emulator/beam/erl_thr_progress.c (erts_thr_progress_is_managed_thread), OTP-29.1.1.
#[inline]
pub fn is_managed_thread() -> bool {
    with_tpd(|tpd| tpd.is_some_and(|tpd| tpd.is_managed.get()))
}

/// The part of erts `ErtsThrPrgrData` before `wakeup_request`, which is all a temporary tpd
/// has (`tmp_thr_prgr_data` allocates `offsetof(ErtsThrPrgrData, wakeup_request)`).
// Port of erts/emulator/beam/erl_thr_progress.h (ErtsThrPrgrData), OTP-29.1.1.
///
/// The key and the owning scheduler reach the same tpd, and the inline header functions
/// (`erts_thr_progress_is_managed_thread`, `erts_thr_progress_later`) read it while a progress
/// operation of the same thread is in a callback, as erts reads the plain struct; the fields
/// that change are therefore `Cell`s, accessed through shared references only.
#[repr(C)]
pub struct TmpThrPrgrData {
    /// The managed or unmanaged id; unused for a temporary tpd (erts `-1`). A `Cell`:
    /// `erts_thr_progress_register_managed_thread` writes it into `esdp->thr_progress_data`.
    id: Cell<usize>,
    is_managed: Cell<bool>,
    is_blocking: Cell<u32>,
    /// `ERTS_ENABLE_LOCK_CHECK` `is_delaying`: "managed is always delaying".
    #[cfg(debug_assertions)]
    is_delaying: Cell<i32>,
    is_temporary: bool,
}

/// The part of erts `ErtsThrPrgrData` before `leader`, which is all a registered unmanaged
/// thread has (`erts_thr_progress_register_unmanaged_thread` allocates
/// `offsetof(ErtsThrPrgrData, leader)`).
#[repr(C)]
pub struct UnmanagedThrPrgrData {
    tmp: TmpThrPrgrData,
    /// "Part below only for registered threads".
    wakeup_request: [Cell<u64>; WAKEUP_DATA_SIZE],
}

/// erts `ErtsThrPrgrData` of a managed thread: a normal scheduler's is embedded in its
/// `ErtsSchedulerData` (`esdp->thr_progress_data`), another managed thread's comes from
/// `erts_alloc(ERTS_ALC_T_THR_PRGR_DATA, sizeof(ErtsThrPrgrData))` and is never freed.
#[repr(C)]
pub struct ErtsThrPrgrData {
    unmanaged: UnmanagedThrPrgrData,
    /// "Part below only for managed threads".
    leader: Cell<bool>,
    active: Cell<bool>,
    /// `tpd->is_deep_sleeper`: poll threads wake scheduler 1 when entering a wait.
    deep_sleeper: Cell<bool>,
    confirmed: Cell<u64>,
    leader_current: Cell<u64>,
    leader_next: Cell<u64>,
    chk_next_ix: Cell<usize>,
    /// `leader_state.umrefc_ix.waiting`: the slot this leader waits to drain, `-1` for none.
    leader_umrefc_waiting: Cell<i32>,
    /// `leader_state.umrefc_ix.current`.
    leader_umrefc_current: Cell<usize>,
    /// Beyond erts: the value of [`CODE_CHANGES`] at this thread's last instruction barrier.
    code_changes: Cell<u64>,
}

impl std::ops::Deref for UnmanagedThrPrgrData {
    type Target = TmpThrPrgrData;
    #[inline(always)]
    fn deref(&self) -> &TmpThrPrgrData {
        &self.tmp
    }
}

impl std::ops::Deref for ErtsThrPrgrData {
    type Target = UnmanagedThrPrgrData;
    #[inline(always)]
    fn deref(&self) -> &UnmanagedThrPrgrData {
        &self.unmanaged
    }
}

/// `ErtsAuxWorkData.later_op` first..last, size, list_len and cleanup progress counters.
// Port of erts/emulator/beam/erl_process.h (ErtsAuxWorkData.later_op), OTP-29.1.1.
#[derive(Default)]
pub(crate) struct LaterOpState {
    list: raw::LaterOpList,
    size: usize,
    thr_prgr: u64,
}

impl LaterOpState {
    pub(crate) fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    pub(crate) fn list_len(&self) -> usize {
        self.list.list_len
    }
}

/// `ErtsAuxWorkData.latest_wakeup` next to `later_op` (erl_process.h).
///
/// Lives inline in `ErtsAuxWorkData` (`esdp->aux_work_data`). Thread progress reaches it
/// through that scheduler data, as `enqueue_later_op` / `haw_thr_prgr_wakeup` do in
/// erl_process.c; `ThrPrgrData` does not hold a copy.
// Port of erts/emulator/beam/erl_process.h (`ErtsAuxWorkData`), OTP-29.1.1.
#[derive(Default)]
pub struct AuxWorkLater {
    /// `ErtsAuxWorkData.latest_wakeup` (`ERTS_THR_PRGR_VAL_FIRST` at init).
    latest_wakeup: u64,
    /// `ErtsAuxWorkData.current_thr_prgr` (`ERTS_THR_PRGR_INVALID` until first read).
    current_thr_prgr: u64,
    /// `ErtsAuxWorkData.later_op`.
    later_op: LaterOpState,
}

impl AuxWorkLater {
    /// erts init_aux_work_data: `latest_wakeup = FIRST`, `current = INVALID`, empty list.
    pub fn new() -> Self {
        Self {
            latest_wakeup: 0,
            current_thr_prgr: VAL_WAITING,
            later_op: LaterOpState::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.later_op.is_empty()
    }

    /// The number of operations on this scheduler's later-op list.
    pub fn list_len(&self) -> usize {
        self.later_op.list_len()
    }

    /// `erts_debug_later_op_foreach` for one scheduler: `func(later, data)` for every queued
    /// later op whose function is `callback`. Thread progress must be blocked.
    // Port of erts/emulator/beam/erl_process.c (erts_debug_later_op_foreach), OTP-29.1.1.
    pub fn debug_later_op_foreach(&self, callback: fn(*mut ()), func: impl FnMut(u64, *mut ())) {
        self.later_op.list.debug_foreach(callback, func);
    }

    /// The cached progress epoch from the current auxiliary-work pass.
    pub fn current_thr_prgr(&self) -> u64 {
        self.current_thr_prgr
    }
}

thread_local! {
    /// Process lookups without a reference this thread is inside (debug builds).
    static LOOKUP_DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// A process lookup that holds no reference: a managed thread must not wait (and so let
/// progress pass) until it ends. Debug builds check it, as erts' lock checker does.
pub struct LookupScope;

impl LookupScope {
    /// Enter a process lookup that borrows a table reference.
    #[inline]
    pub fn enter() -> Self {
        if cfg!(debug_assertions) {
            LOOKUP_DEPTH.with(|depth| depth.set(depth.get() + 1));
        }
        Self
    }
}

impl Drop for LookupScope {
    #[inline]
    fn drop(&mut self) {
        if cfg!(debug_assertions) {
            LOOKUP_DEPTH.with(|depth| depth.set(depth.get() - 1));
        }
    }
}

/// erl_start's early_init for a unit test: `erts_alloc_init` (tpds come from erts_alloc), then
/// `erts_thr_progress_pre_init` of this crate. The test binary links two copies of this crate
/// (the crate under test and the one `arinsal_alloc` depends on), each with its own key and
/// `current`: the allocator's early_init runs the other copy's pre_init, so the copy under test
/// runs its own, once per process as erl_start does.
#[cfg(test)]
pub(crate) fn test_early_init() {
    static PRE_INIT: std::sync::Once = std::sync::Once::new();
    arinsal_alloc::typed::configure(1, 0);
    PRE_INIT.call_once(erts_thr_progress_pre_init);
}

fn managed_no() -> usize {
    intrnl().confirmations().len()
}

// Port of erts/emulator/beam/erl_thr_progress.c (wakeup_managed), OTP-29.1.1.
fn wakeup_managed(id: usize) {
    intrnl().wakeup_managed(id);
}

// Port of erl_thr_progress.c:276 (wakeup_unmanaged), OTP-29.1.1.
fn wakeup_unmanaged(id: usize) {
    intrnl().wakeup_unmanaged(id);
}

// Port of erl_thr_progress.c:361 (block_count_dec), OTP-29.1.1.
fn block_count_dec() -> bool {
    let misc = intrnl().misc();
    let block_count = misc.block_count.fetch_sub(1, MB_WRITE_ORDER) - 1;
    mb_after_write();
    if block_count == 0 {
        if let Some(event) = raw::blocker_event_load(&misc.blocker_event) {
            ethread::erts_tse_set(event);
        }
        return true;
    }
    block_count & BC_FLG_NOT_BLOCKING == 0
}

// Port of erl_thr_progress.c:378 (block_count_inc), OTP-29.1.1.
fn block_count_inc() -> bool {
    let block_count = intrnl().misc().block_count.fetch_add(1, MB_WRITE_ORDER) + 1;
    mb_after_write();
    block_count & BC_FLG_NOT_BLOCKING == 0
}

// Port of erl_thr_progress.c:1048 (has_reached_wakeup), OTP-29.1.1.
fn has_reached_wakeup(wakeup: u64) -> bool {
    has_reached_this(CURRENT.load(Ordering::Acquire), wakeup)
}

// Port of erl_thr_progress.c:1268 (handle_wakeup_requests), OTP-29.1.1.
fn handle_wakeup_requests(current: u64) {
    let wix = (current as usize) & (WAKEUP_DATA_SIZE - 1);
    let data = intrnl().managed_wakeup(wix);
    let len = data.len.load(Ordering::Relaxed) as usize;
    if len != 0 {
        for id in &data.id[..len] {
            wakeup_managed(id.load(Ordering::Relaxed) as usize);
        }
        data.len.store(0, Ordering::Relaxed);
    }
    let data = intrnl().unmanaged_wakeup(wix);
    if data.len.load(Ordering::Relaxed) != 0 {
        for (hix, high) in data.high.iter().enumerate() {
            let mut hmask = high.load(Ordering::Relaxed);
            while hmask != 0 {
                let hbit = hmask.trailing_zeros() as usize;
                hmask &= hmask - 1;
                let lix = hix * UNMANAGED_WAKEUP_BM_BITS + hbit;
                if let Some(low) = data.low.get(lix) {
                    let mut lmask = low.load(Ordering::Relaxed);
                    while lmask != 0 {
                        let lbit = lmask.trailing_zeros() as usize;
                        lmask &= lmask - 1;
                        wakeup_unmanaged(lix * UNMANAGED_WAKEUP_BM_BITS + lbit);
                    }
                    low.store(0, Ordering::Relaxed);
                }
            }
            high.store(0, Ordering::Relaxed);
        }
        data.len.store(0, Ordering::Relaxed);
    }
}

// Port of erl_thr_progress.c:1288 (got_sched_wakeups), OTP-29.1.1.
fn got_sched_wakeups() -> bool {
    fence(Ordering::SeqCst);
    (0..WAKEUP_DATA_SIZE).any(|ix| intrnl().managed_wakeup(ix).len.load(Ordering::Relaxed) != 0)
        || (0..WAKEUP_DATA_SIZE)
            .any(|ix| intrnl().unmanaged_wakeup(ix).len.load(Ordering::Relaxed) != 0)
}

// Port of erl_thr_progress.c:1308 (block_thread), OTP-29.1.1: callbacks belong to the thread
// (`cbp = &intrnl->managed.callbacks[tpd->id]`).
fn block_thread(tpdp: raw::TpdPtr) -> u32 {
    let Some(tpd) = tpdp.managed() else {
        return block_unmanaged_thread();
    };
    block_managed_thread(tpd)
}

/// `block_thread` of a managed thread.
// Port of erl_thr_progress.c:1308 (block_thread), OTP-29.1.1.
fn block_managed_thread(tpd: &ErtsThrPrgrData) -> u32 {
    let cbp = intrnl().managed_callbacks(tpd.id.get());
    let mut lflgs;
    loop {
        block_count_dec();
        loop {
            cbp.prepare_wait();
            lflgs = intrnl().misc().lflgs.load(Ordering::Relaxed);
            if lflgs & LFLG_BLOCK != 0 {
                cbp.wait();
            } else {
                break;
            }
        }
        if !block_count_inc() {
            break;
        }
    }
    // Port of erl_thr_progress.c:1327 (`erts_code_ix_finalize_wait` in `block_thread`).
    erts_code_ix_finalize_wait(tpd);
    cbp.finalize_wait();
    lflgs
}

/// `block_thread` of a thread that is not managed: it has no `managed.callbacks` slot (erts
/// indexes `managed.callbacks[tpd->id]` with the unmanaged or temporary `-1` id there) and is
/// not counted in `block_count`, so it does not touch the count and sleeps on its own tse
/// until the unblock clears `LFLG_BLOCK` and wakes it.
// Port of erl_thr_progress.c:1308 (block_thread) for `!tpd->is_managed`; the waiter link and
// wait loop are those of erl_process_lock.c (enqueue_waiter, wait_for_locks), OTP-29.1.1.
fn block_unmanaged_thread() -> u32 {
    let misc = intrnl().misc();
    let tse = ethread::erts_tse_fetch();
    let lflgs = loop {
        tse.uflgs.store(1, Ordering::Relaxed);
        ethread::tse_push(&misc.unmanaged_blockers, tse);
        // The unblocker clears `LFLG_BLOCK` and then takes the list: either it sees this tse
        // or this load sees the flag clear, and the waiter wakes the list itself.
        if misc.lflgs.load(Ordering::SeqCst) & LFLG_BLOCK == 0 {
            wakeup_unmanaged_blockers();
        }
        loop {
            ethread::erts_tse_reset(tse);
            if tse.uflgs.load(Ordering::Acquire) == 0 {
                break;
            }
            ethread::erts_tse_wait(tse);
        }
        let lflgs = misc.lflgs.load(Ordering::Relaxed);
        if lflgs & LFLG_BLOCK == 0 {
            break lflgs;
        }
    };
    ethread::erts_tse_return(tse);
    lflgs
}

/// Wake every unmanaged thread waiting in [`block_unmanaged_thread`].
fn wakeup_unmanaged_blockers() {
    let mut next = ethread::tse_take(&intrnl().misc().unmanaged_blockers);
    while let Some(tse) = next {
        // Read the link first: once woken the waiter may link its tse again.
        next = tse.next();
        tse.uflgs.store(0, Ordering::Release);
        ethread::erts_tse_set(tse);
    }
}

erts_cache_aligned! {
    /// The threads that have asked for a block of thread progress and not released it yet.
    ///
    /// Beyond erts, whose scheduler finds `ERTS_THR_PRGR_LFLG_BLOCK` in `update()` at every pass of
    /// `erts_schedule`. A scheduler here calls `update()` by the reductions it executed
    /// (docs/runtime/scheduler-duties.md), which a process that stays long in native code does not
    /// count, so it reads this word at every pass and calls `update()` when it is not zero. `lflgs`
    /// is written at each change of activity of any thread; this word only by a block.
    static BLOCK_REQUESTS: AtomicU32 = AtomicU32::new(0);
}

/// Whether a thread waits for all others to block, or holds them blocked: the pass of
/// `erts_schedule` that begins then reports its progress whatever the reductions since the
/// last report, as every pass does in erts.
#[inline(always)]
pub fn erts_thr_progress_block_requested() -> bool {
    BLOCK_REQUESTS.load(Ordering::Relaxed) != 0
}

erts_cache_aligned! {
    /// The blocking code barriers of this node so far. Written with thread progress blocked.
    ///
    /// Beyond erts, whose `outstanding_blocking_code_barriers` (code_ix.c) goes back to zero after one
    /// thread-progress round. Such a round does not wait for a thread that sleeps, so one that slept
    /// through it would go on without the barrier; it finds this count changed whenever it wakes.
    static CODE_CHANGES: AtomicU64 = AtomicU64::new(0);
}

#[cfg(debug_assertions)]
erts_cache_aligned! {
    /// The blocker of thread progress stored into code and has not issued the barrier yet. Only a
    /// debug build keeps it, for [`erts_debug_code_stored`].
    static CODE_STORED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
}

/// Checks in a debug build that this thread may store into code that schedulers run, i.e. that it
/// blocks thread progress, and has the unblock check that a code barrier followed the store.
pub fn erts_debug_code_stored() {
    debug_assert!(
        erts_thr_progress_is_blocking(),
        "a store into code that schedulers may be running"
    );
    #[cfg(debug_assertions)]
    CODE_STORED.store(true, Ordering::Relaxed);
}

/// Port of erts/emulator/beam/erl_threads.h (`ERTS_THR_INSTRUCTION_BARRIER`), OTP-29.1.1.
pub fn erts_thr_instruction_barrier() {
    raw::instruction_barrier();
}

/// Issues an instruction barrier on this thread, and on every other managed thread before it goes
/// on after the block of thread progress that the caller holds.
// Port of erts/emulator/beam/code_ix.c:612-640 (schedule_blocking_code_barriers,
// erts_blocking_code_barrier), OTP-29.1.1.
pub fn erts_blocking_code_barrier() {
    debug_assert!(erts_thr_progress_is_blocking());
    let changes = CODE_CHANGES.load(Ordering::Relaxed) + 1;
    // The unblock publishes the count together with the changed code.
    CODE_CHANGES.store(changes, Ordering::Release);
    #[cfg(debug_assertions)]
    CODE_STORED.store(false, Ordering::Relaxed);
    erts_thr_instruction_barrier();
    if let Some(tpd) = perhaps_thr_prgr_data().and_then(|tpd| tpd.managed()) {
        tpd.code_changes.set(changes);
    }
}

/// A managed thread that waited, or that a block of thread progress stopped, goes on: it issues
/// the instruction barrier of the code changes made meanwhile.
// Port of erts/emulator/beam/code_ix.c:642 (`erts_code_ix_finalize_wait`), OTP-29.1.1.
fn erts_code_ix_finalize_wait(tpd: &ErtsThrPrgrData) {
    let changes = CODE_CHANGES.load(Ordering::Acquire);
    if tpd.code_changes.get() != changes {
        erts_thr_instruction_barrier();
        tpd.code_changes.set(changes);
    }
}

/// Checks in a debug build that this managed thread has issued an instruction barrier since the
/// last change of code: called before it runs the code of a module.
pub fn erts_debug_check_code_barrier(tpd: &ErtsThrPrgrData) {
    debug_assert_eq!(
        tpd.code_changes.get(),
        CODE_CHANGES.load(Ordering::Acquire),
        "code changed without an instruction barrier on this thread"
    );
}

// Port of erts/emulator/beam/erl_thr_progress.c (leader_update), OTP-29.1.1.
fn leader_update(tpd: &ErtsThrPrgrData) -> bool {
    if !tpd.leader.get() {
        // Probably need to block...
        block_managed_thread(tpd);
        return tpd.leader.get();
    }
    let misc = intrnl().misc();
    let thr = intrnl().confirmations();
    let my_ix = tpd.id.get();
    if tpd.leader_current.get() == VAL_WAITING {
        // Took over as leader from another thread.
        tpd.leader_current.set(CURRENT.load(Ordering::Relaxed));
        tpd.leader_next.set(next_val(tpd.leader_current.get()));
        tpd.chk_next_ix.set(misc.chk_next_ix as usize);
        tpd.leader_umrefc_waiting
            .set(misc.umrefc_waiting.load(Ordering::Relaxed));
        tpd.leader_umrefc_current
            .set(misc.umrefc_current.load(Ordering::Relaxed) as usize);
        if tpd.confirmed.get() == tpd.leader_current.get() {
            let val = next_val(tpd.leader_current.get());
            tpd.confirmed.set(val);
            set_mb(&thr[my_ix].0, val);
        }
    }
    let next = tpd.leader_next.get();
    let no_managed = thr.len();
    let mut caught_up = true;
    for (ix, slot) in thr.iter().enumerate().skip(tpd.chk_next_ix.get()) {
        if ix == my_ix {
            continue;
        }
        let tmp = slot.0.load(Ordering::Relaxed);
        if tmp != next && tmp != VAL_WAITING {
            tpd.chk_next_ix.set(ix);
            caught_up = false;
            break;
        }
    }
    // Check unmanaged threads.
    let mut waiting_unmanaged = caught_up && tpd.leader_umrefc_waiting.get() != -1;
    let umrefc_ix = if waiting_unmanaged {
        tpd.leader_umrefc_waiting.get() as usize
    } else {
        tpd.leader_umrefc_current.get()
    };
    if caught_up && intrnl().umrefc(umrefc_ix).load(Ordering::Relaxed) != 0 {
        if waiting_unmanaged {
            caught_up = false;
        } else {
            let new_umrefc_ix = (umrefc_ix + 1) & 1;
            tpd.leader_umrefc_waiting.set(umrefc_ix as i32);
            tpd.chk_next_ix.set(no_managed);
            misc.umrefc_current
                .store(new_umrefc_ix as u32, Ordering::Relaxed);
            tpd.leader_umrefc_current.set(new_umrefc_ix);
            fence(Ordering::SeqCst);
            waiting_unmanaged = true;
            if intrnl().umrefc(umrefc_ix).load(Ordering::Relaxed) != 0 {
                caught_up = false;
            }
        }
    }
    if caught_up {
        // Make progress.
        let current = next;
        let next = next_val(next);
        thr[my_ix].0.store(next, Ordering::Relaxed);
        set_mb(&CURRENT, current);
        tpd.confirmed.set(next);
        tpd.leader_next.set(next);
        tpd.leader_current.set(current);
        handle_wakeup_requests(current);
        if waiting_unmanaged {
            waiting_unmanaged = false;
            tpd.leader_umrefc_waiting.set(-1);
            misc.lflgs.fetch_and(!LFLG_WAITING_UM, Ordering::Relaxed);
        }
        tpd.chk_next_ix.set(0);
    }
    if tpd.active.get() {
        if misc.lflgs.load(Ordering::Relaxed) & LFLG_BLOCK != 0 {
            block_managed_thread(tpd);
        }
    } else {
        tpd.leader.set(false);
        tpd.leader_current.set(VAL_WAITING);
        misc.umrefc_waiting
            .store(tpd.leader_umrefc_waiting.get(), Ordering::Relaxed);
        let mut set_flags = LFLG_NO_LEADER;
        if waiting_unmanaged {
            set_flags |= LFLG_WAITING_UM;
        }
        let lflgs = misc.lflgs.fetch_or(set_flags, Ordering::Release) | set_flags;
        if lflgs & LFLG_BLOCK != 0 {
            block_managed_thread(tpd);
        }
        if waiting_unmanaged {
            // Need to check umrefc again.
            fence(Ordering::SeqCst);
            if intrnl().umrefc(umrefc_ix).load(Ordering::Relaxed) == 0 && got_sched_wakeups() {
                // Someone needs to make progress.
                wakeup_managed(tpd.id.get());
            }
        }
    }
    tpd.leader.get()
}

// Port of erl_thr_progress.c:821 (update), OTP-29.1.1.
#[inline(always)]
fn update(tpd: &ErtsThrPrgrData) -> bool {
    if tpd.leader.get() {
        // erts returns 1. An active leader with nothing asked of it skips leader_update (see
        // DEMAND); an inactive one must still resign there.
        let current = tpd.leader_current.get();
        let demand = DEMAND.load(Ordering::Relaxed);
        return !tpd.active.get()
            || current == VAL_WAITING
            || current != demand && !has_passed(current, demand)
            || intrnl().misc().lflgs.load(Ordering::Relaxed) & LFLG_BLOCK != 0;
    }
    update_non_leader(tpd)
}

// The non-leader half of erl_thr_progress.c:821 (update), OTP-29.1.1.
fn update_non_leader(tpd: &ErtsThrPrgrData) -> bool {
    let val = CURRENT.load(Ordering::Acquire);
    if tpd.confirmed.get() == val {
        let val = next_val(val);
        tpd.confirmed.set(val);
        set_mb(&intrnl().confirmations()[tpd.id.get()].0, val);
    }
    let misc = intrnl().misc();
    let lflgs = misc.lflgs.load(Ordering::Relaxed);
    // Need to block in leader_update().
    let mut res = lflgs & LFLG_BLOCK != 0;
    if lflgs & LFLG_NO_LEADER != 0 && (tpd.active.get() || lflgs & LFLG_ACTIVE_MASK == 0) {
        // Try to take over leadership.
        let old = misc.lflgs.fetch_and(!LFLG_NO_LEADER, Ordering::Acquire);
        if old & LFLG_NO_LEADER != 0 {
            tpd.leader.set(true);
        }
    }
    res |= tpd.leader.get();
    res
}

/// Whether the unmanaged threads the last leader waited for (`LFLG_WAITING_UM`) have left since.
///
/// Beyond erts, whose `erts_thr_progress_prepare_wait` takes the flag for a promise that the last
/// of them wakes a thread. It does, and so does the leader that resigns just after it left, but
/// `erts_sched_poke` wakes only a thread that has announced its sleep: one still on its way here
/// has to look itself, or a requested value is never reached while all threads sleep.
#[cold]
fn unmanaged_are_gone() -> bool {
    // The resigning leader stored the index before it set the flag; -1 if a new one took over.
    let waiting = intrnl().misc().umrefc_waiting.load(Ordering::Relaxed);
    usize::try_from(waiting).is_ok_and(|ix| intrnl().umrefc(ix).load(Ordering::Relaxed) == 0)
}

// Port of erl_thr_progress.c:884 (erts_thr_progress_prepare_wait), OTP-29.1.1.
fn prepare_wait(tpd: &ErtsThrPrgrData) {
    block_count_dec();
    tpd.confirmed.set(VAL_WAITING);
    set_mb(&intrnl().confirmations()[tpd.id.get()].0, VAL_WAITING);
    let lflgs = intrnl().misc().lflgs.load(Ordering::Acquire);
    let alone = lflgs & (LFLG_NO_LEADER | LFLG_ACTIVE_MASK) == LFLG_NO_LEADER;
    if alone && (lflgs & LFLG_WAITING_UM == 0 || unmanaged_are_gone()) && got_sched_wakeups() {
        // Someone needs to make progress.
        wakeup_managed(if tpd.deep_sleeper.get() {
            1
        } else {
            tpd.id.get()
        });
    }
}

// Port of erl_thr_progress.c:913 (erts_thr_progress_finalize_wait), OTP-29.1.1.
fn finalize_wait(tpd: &ErtsThrPrgrData) {
    // Not allowed to continue until this thread's progress is past global current.
    let mut current = CURRENT.load(Ordering::Acquire);
    let mut val = current;
    loop {
        val = next_val(val);
        tpd.confirmed.set(val);
        set_mb(&intrnl().confirmations()[tpd.id.get()].0, val);
        val = CURRENT.load(Ordering::Acquire);
        if current == val {
            break;
        }
        current = val;
    }
    if block_count_inc() {
        block_managed_thread(tpd);
    } else {
        erts_code_ix_finalize_wait(tpd);
    }
    if update(tpd) {
        leader_update(tpd);
    }
}

// Port of erl_thr_progress.c:952 (erts_thr_progress_active), OTP-29.1.1.
fn set_active(tpd: &ErtsThrPrgrData, on: bool) {
    if on {
        tpd.active.set(true);
        intrnl().misc().lflgs.fetch_add(1, Ordering::Relaxed);
    } else {
        tpd.active.set(false);
        intrnl().misc().lflgs.fetch_sub(1, Ordering::Relaxed);
        if update(tpd) {
            leader_update(tpd);
        }
    }
}

// Port of erl_thr_progress.c:1093 (request_wakeup_managed), OTP-29.1.1.
fn request_wakeup_managed(tpd: &ErtsThrPrgrData, mut value: u64) {
    if has_reached_wakeup(value) {
        wakeup_managed(tpd.id.get());
        return;
    }
    let mut wix = (value as usize) & (WAKEUP_DATA_SIZE - 1);
    if tpd.wakeup_request[wix].get() == value {
        // Already got a request registered.
        return;
    }
    if tpd.confirmed.get() == value {
        // Already confirmed: request a later value so progress cannot reach the
        // requested one while the request is written.
        value = next_val(value);
        wix = (value as usize) & (WAKEUP_DATA_SIZE - 1);
        if tpd.wakeup_request[wix].get() == value {
            return;
        }
    }
    tpd.wakeup_request[wix].set(value);
    demand(value);
    let data = intrnl().managed_wakeup(wix);
    let ix = data.len.fetch_add(1, Ordering::Relaxed) as usize;
    assert!(
        ix < managed_no(),
        "too many thread progress wakeup requests"
    );
    data.id[ix].store(tpd.id.get() as u32, Ordering::Relaxed);
}

// Port of erl_thr_progress.c:1172 (request_wakeup_unmanaged), OTP-29.1.1.
fn request_wakeup_unmanaged(tpd: &UnmanagedThrPrgrData, value: u64) {
    if has_reached_wakeup(value) {
        wakeup_unmanaged(tpd.id.get());
        return;
    }
    let wix = (value as usize) & (WAKEUP_DATA_SIZE - 1);
    if tpd.wakeup_request[wix].get() == value {
        return;
    }
    demand(value);
    let data = intrnl().unmanaged_wakeup(wix);
    let low_ix = tpd.id.get() >> 5;
    let low_bit = tpd.id.get() & 0x1f;
    let high_ix = low_ix >> 5;
    let high_bit = low_ix & 0x1f;
    data.low[low_ix].fetch_or(1 << low_bit, Ordering::Relaxed);
    data.high[high_ix].fetch_or(1 << high_bit, Ordering::Relaxed);
    data.len.fetch_add(1, MB_WRITE_ORDER);
    mb_after_write();
    if has_reached_value(value) {
        wakeup_unmanaged(tpd.id.get());
    } else {
        tpd.wakeup_request[wix].set(value);
    }
}

/// Wake the calling registered thread through its callbacks once thread progress reaches
/// `value`.
// Port of erts/emulator/beam/erl_thr_progress.c:1214 (erts_thr_progress_wakeup), OTP-29.1.1.
pub fn erts_thr_progress_wakeup(value: u64) {
    let tpdp = perhaps_thr_prgr_data().expect("erts_thr_progress_wakeup on a registered thread");
    if let Some(tpd) = tpdp.managed() {
        request_wakeup_managed(tpd, value);
    } else {
        let tpd = tpdp
            .unmanaged()
            .expect("erts_thr_progress_wakeup on a registered thread");
        request_wakeup_unmanaged(tpd, value);
    }
}

// Port of erl_thr_progress.c:1337 (thr_progress_block), OTP-29.1.1.
fn thr_progress_block(tpdp: raw::TpdPtr, wait: bool) -> u32 {
    let tpd = tpdp.get();
    let misc = intrnl().misc();
    tpd.is_blocking.set(tpd.is_blocking.get() + 1);
    if tpd.is_blocking.get() > 1 {
        return 0;
    }
    // Before the flag, and until the unblock: also while this thread waits for the block of
    // another one to end.
    BLOCK_REQUESTS.fetch_add(1, Ordering::Relaxed);
    while misc.lflgs.fetch_or(LFLG_BLOCK, Ordering::Relaxed) & LFLG_BLOCK != 0 {
        block_thread(tpdp);
    }
    debug_assert!(raw::blocker_event_load(&misc.blocker_event).is_none());
    let event = wait.then(|| {
        let event = ethread::erts_tse_fetch();
        ethread::erts_tse_reset(event);
        raw::blocker_event_store(&misc.blocker_event, event);
        event
    });
    if tpd.is_managed.get() {
        misc.block_count.fetch_sub(1, Ordering::Relaxed);
    }
    let mut bc = misc
        .block_count
        .fetch_and(!BC_FLG_NOT_BLOCKING, MB_WRITE_ORDER)
        & !BC_FLG_NOT_BLOCKING;
    mb_after_write();
    if let Some(event) = event {
        while bc != 0 {
            ethread::erts_tse_wait(event);
            ethread::erts_tse_reset(event);
            bc = misc.block_count.load(Ordering::Acquire);
        }
    }
    // The tse returns in erts_thr_progress_unblock.
    bc
}

// Port of erl_thr_progress.c:1441 (erts_thr_progress_unblock), OTP-29.1.1.
fn thr_progress_unblock(tpdp: raw::TpdPtr) {
    let tpd = tpdp.get();
    debug_assert!(tpd.is_blocking.get() != 0);
    tpd.is_blocking.set(tpd.is_blocking.get() - 1);
    if tpd.is_blocking.get() != 0 {
        return;
    }
    #[cfg(debug_assertions)]
    assert!(
        !CODE_STORED.load(Ordering::Relaxed),
        "schedulers go on after a store into code without a code barrier"
    );
    let misc = intrnl().misc();
    let size = managed_no();
    let mut wakeup = true;
    let (mut id, break_id) = if !tpd.is_managed.get() {
        let id = if tpd.is_temporary {
            0
        } else {
            tpd.id.get() % size
        };
        (id, id)
    } else {
        let break_id = tpd.id.get();
        let id = if break_id + 1 >= size {
            0
        } else {
            break_id + 1
        };
        if id == break_id {
            wakeup = false;
        }
        misc.block_count.fetch_add(1, Ordering::Relaxed);
        (id, break_id)
    };
    let event = raw::blocker_event_take(&misc.blocker_event)
        .expect("erts_thr_progress_unblock: blocker_event set by the block");
    misc.block_count
        .fetch_or(BC_FLG_NOT_BLOCKING, Ordering::Release);
    misc.lflgs.fetch_and(!LFLG_BLOCK, MB_WRITE_ORDER);
    mb_after_write();
    BLOCK_REQUESTS.fetch_sub(1, Ordering::Relaxed);
    wakeup_unmanaged_blockers();
    if wakeup {
        loop {
            if intrnl().confirmations()[id].0.load(Ordering::Relaxed) != VAL_WAITING {
                wakeup_managed(id);
            }
            id += 1;
            if id >= size {
                id = 0;
            }
            if id == break_id {
                break;
            }
        }
    }
    return_tmp_thr_prgr_data(tpdp);
    ethread::erts_tse_return(event);
}

thread_local! {
    /// `erts_thr_prgr_data_key__`: a word of the thread's static TLS, read with one load
    /// (docs/runtime/thread-local-words.md).
    static THR_PRGR_DATA: Cell<Option<raw::TpdPtr>> = const { Cell::new(None) };
}

/// `perhaps_thr_prgr_data(NULL)`: the tpd in `erts_thr_prgr_data_key__`, if any.
// Port of erl_thr_progress.c:290 (perhaps_thr_prgr_data), OTP-29.1.1.
#[inline(always)]
fn perhaps_thr_prgr_data() -> Option<raw::TpdPtr> {
    THR_PRGR_DATA.get()
}

/// `tmp_thr_prgr_data(NULL)`: the calling thread's tpd, or a temporary one set in the key.
// Port of erl_thr_progress.c:307,320 (init_tmp_thr_prgr_data, tmp_thr_prgr_data), OTP-29.1.1.
fn tmp_thr_prgr_data() -> raw::TpdPtr {
    if let Some(tpd) = perhaps_thr_prgr_data() {
        return tpd;
    }
    let tpd = raw::TpdPtr::alloc_tmp(TmpThrPrgrData::new(usize::MAX, false, 0, true));
    set_thr_prgr_data(Some(tpd));
    tpd
}

/// `erts_tsd_set(erts_thr_prgr_data_key__, tpd)`.
fn set_thr_prgr_data(tpd: Option<raw::TpdPtr>) {
    THR_PRGR_DATA.set(tpd);
}

/// Clear a temporary tpd from `erts_thr_prgr_data_key__` and free it.
// Port of erl_thr_progress.c:347 (return_tmp_thr_prgr_data), OTP-29.1.1.
fn return_tmp_thr_prgr_data(tpd: raw::TpdPtr) {
    if tpd.get().is_temporary {
        set_thr_prgr_data(None);
        raw::TpdPtr::free(tpd);
    }
}

fn with_tpd<R>(body: impl FnOnce(Option<&TmpThrPrgrData>) -> R) -> R {
    body(perhaps_thr_prgr_data().map(raw::TpdPtr::get))
}

/// [`with_tpd`] for code that runs on managed threads only: other threads see `None`.
fn with_managed_tpd<R>(body: impl FnOnce(Option<&ErtsThrPrgrData>) -> R) -> R {
    body(perhaps_thr_prgr_data().and_then(raw::TpdPtr::managed))
}

/// `erts_thr_progress_data()`: the calling managed thread's tpd from the key (erts_poll_wait,
/// sys_msg_dispatcher and other managed threads without scheduler data).
// Port of erl_thr_progress.c:512 (erts_thr_progress_data), OTP-29.1.1.
pub fn erts_thr_progress_data() -> Option<&'static ErtsThrPrgrData> {
    // A managed tpd lives for the process.
    perhaps_thr_prgr_data().and_then(raw::TpdPtr::managed)
}

impl TmpThrPrgrData {
    /// The first fields as `init_tmp_thr_prgr_data` and
    /// `erts_thr_progress_register_{managed,unmanaged}_thread` set them (erl_thr_progress.c,
    /// OTP-29.1.1).
    fn new(id: usize, is_managed: bool, is_blocking: u32, is_temporary: bool) -> Self {
        Self {
            id: Cell::new(id),
            is_managed: Cell::new(is_managed),
            is_blocking: Cell::new(is_blocking),
            #[cfg(debug_assertions)]
            is_delaying: Cell::new(i32::from(is_managed)),
            is_temporary,
        }
    }
}

impl UnmanagedThrPrgrData {
    fn new(tmp: TmpThrPrgrData) -> Self {
        Self {
            tmp,
            // erl_thr_progress.c (init_wakeup_request_array): no slot matches its index.
            wakeup_request: std::array::from_fn(|ix| Cell::new((ix as u64).wrapping_sub(1))),
        }
    }
}

impl ErtsThrPrgrData {
    /// `esdp->thr_progress_data` as `erts_init_scheduling` allocates it, before the scheduler
    /// thread registers (a dirty scheduler never does).
    // Port of erts/emulator/beam/erl_process.c (erts_init_scheduling, init_scheduler_data),
    // OTP-29.1.1: the memory is left for erts_thr_progress_register_managed_thread to fill.
    pub fn new_esdp() -> Self {
        Self::new(
            UnmanagedThrPrgrData::new(TmpThrPrgrData::new(usize::MAX, false, 0, false)),
            false,
        )
    }

    /// The field writes of `erts_thr_progress_register_managed_thread(esdp, ...)` into
    /// `esdp->thr_progress_data`.
    // Port of erl_thr_progress.c:576 (erts_thr_progress_register_managed_thread), OTP-29.1.1.
    pub(crate) fn register_managed(&self, id: usize, is_blocking: u32, deep_sleeper: bool) {
        assert!(!self.is_managed.get(), "Double register of thread");
        self.id.set(id);
        self.is_managed.set(true);
        self.is_blocking.set(is_blocking);
        #[cfg(debug_assertions)]
        self.is_delaying.set(1);
        self.deep_sleeper.set(deep_sleeper);
        for (ix, request) in self.wakeup_request.iter().enumerate() {
            request.set((ix as u64).wrapping_sub(1));
        }
        self.leader.set(false);
        self.active.set(true);
        self.confirmed.set(0);
        self.leader_current.set(VAL_WAITING);
    }

    // Port of erl_thr_progress.c:576 (erts_thr_progress_register_managed_thread), OTP-29.1.1.
    fn new(unmanaged: UnmanagedThrPrgrData, deep_sleeper: bool) -> Self {
        Self {
            unmanaged,
            leader: Cell::new(false),
            active: Cell::new(true),
            deep_sleeper: Cell::new(deep_sleeper),
            confirmed: Cell::new(0),
            leader_current: Cell::new(VAL_WAITING),
            leader_next: Cell::new(0),
            chk_next_ix: Cell::new(0),
            leader_umrefc_waiting: Cell::new(-1),
            leader_umrefc_current: Cell::new(0),
            code_changes: Cell::new(0),
        }
    }
}

/// Confirm progress and report whether this thread must lead or enter a block.
// Port of erts/emulator/beam/erl_thr_progress.c:865 (erts_thr_progress_update), OTP-29.1.1.
#[inline]
pub fn erts_thr_progress_update(tpd: &ErtsThrPrgrData) -> bool {
    update(tpd)
}

/// Advance global progress or honor a pending thread-progress block.
// Port of erts/emulator/beam/erl_thr_progress.c:878 (erts_thr_progress_leader_update),
// OTP-29.1.1.
#[inline]
pub fn erts_thr_progress_leader_update(tpd: &ErtsThrPrgrData) -> bool {
    leader_update(tpd)
}

/// Set the managed thread's active state.
// Port of erl_thr_progress.c:952 (erts_thr_progress_active), OTP-29.1.1.
pub fn erts_thr_progress_active(tpd: &ErtsThrPrgrData, active: bool) {
    debug_assert_ne!(tpd.active.get(), active);
    set_active(tpd, active);
}

/// Mark the managed thread as waiting for thread progress.
// Port of erl_thr_progress.c:884 (erts_thr_progress_prepare_wait), OTP-29.1.1.
pub fn erts_thr_progress_prepare_wait(tpd: &ErtsThrPrgrData) {
    prepare_wait(tpd);
}

/// Finalize the managed thread's wait for thread progress.
// Port of erl_thr_progress.c:913 (erts_thr_progress_finalize_wait), OTP-29.1.1.
pub fn erts_thr_progress_finalize_wait(tpd: &ErtsThrPrgrData) {
    finalize_wait(tpd);
}

/// The calling thread's registration with the runtime's thread-progress domain.
pub struct UnmanagedRegistration {
    id: usize,
    tpd: raw::TpdPtr,
    _same_thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

/// Hold the current progress point while looking up unreferenced data: a managed thread
/// returns `ERTS_THR_PRGR_DHANDLE_MANAGED` without touching the shared state; only an
/// unmanaged thread reaches `intrnl`.
// Port of erts/emulator/beam/erl_thr_progress.h (erts_thr_progress_unmanaged_delay),
// OTP-29.1.1.
#[inline]
pub fn erts_thr_progress_unmanaged_delay() -> UnmanagedDelay {
    UnmanagedDelay {
        handle: Some(if is_managed_thread() {
            DelayHandle::Managed // Nothing to do
        } else {
            erts_thr_progress_unmanaged_delay__()
        }),
    }
}

// Port of erl_thr_progress.c:574 (erts_thr_progress_unregister_unmanaged_thread), OTP-29.1.1.
impl Drop for UnmanagedRegistration {
    fn drop(&mut self) {
        intrnl().clear_unmanaged_callback_arg(self.id);
        set_thr_prgr_data(None);
        raw::TpdPtr::free(self.tpd);
    }
}

/// Drop the calling test thread's registration (a scheduler never ends its loop); the tpd
/// stays allocated, as a managed tpd does in erts.
#[cfg(test)]
pub fn unregister_managed_thread() {
    set_thr_prgr_data(None);
}

/// Delay thread progress while an unmanaged thread looks at memory a later operation may
/// free.
// Port of erts/emulator/beam/erl_thr_progress.c:1025 (erts_thr_progress_unmanaged_delay__),
// OTP-29.1.1.
pub fn erts_thr_progress_unmanaged_delay__() -> DelayHandle {
    debug_assert!(!is_managed_thread());
    let misc = intrnl().misc();
    let mut umrefc_ix = misc.umrefc_current.load(Ordering::Acquire) as usize;
    loop {
        intrnl().umrefc(umrefc_ix).fetch_add(1, Ordering::Acquire);
        // The leader sees this count, or the lookups after it see what was unlinked before.
        mb_after_write();
        let tmp_ix = misc.umrefc_current.load(Ordering::Acquire) as usize;
        if tmp_ix == umrefc_ix {
            break;
        }
        unmanaged_continue(umrefc_ix);
        umrefc_ix = tmp_ix;
    }
    #[cfg(debug_assertions)]
    {
        // ERTS_ENABLE_LOCK_CHECK: the delaying thread is marked in its (temporary) tpd.
        let tpd = tmp_thr_prgr_data().get();
        tpd.is_delaying.set(tpd.is_delaying.get() + 1);
    }
    DelayHandle::Unmanaged(umrefc_ix)
}

/// End an unmanaged [`erts_thr_progress_unmanaged_delay__`].
// Port of erts/emulator/beam/erl_thr_progress.c:1009 (erts_thr_progress_unmanaged_continue__),
// OTP-29.1.1.
fn erts_thr_progress_unmanaged_continue__(umrefc_ix: usize) {
    #[cfg(debug_assertions)]
    {
        let tpdp = perhaps_thr_prgr_data();
        let tpd = tpdp.map(raw::TpdPtr::get);
        assert!(tpd.is_some_and(|tpd| tpd.is_delaying.get() > 0));
        let tpd = tpd.expect("a delaying thread has a tpd");
        tpd.is_delaying.set(tpd.is_delaying.get() - 1);
        if tpd.is_delaying.get() == 0 {
            return_tmp_thr_prgr_data(tpdp.expect("a delaying thread has a tpd"));
        }
    }
    debug_assert!(!is_managed_thread());
    unmanaged_continue(umrefc_ix);
}

// Port of erts/emulator/beam/erl_thr_progress.c:985 (unmanaged_continue), OTP-29.1.1.
fn unmanaged_continue(umrefc_ix: usize) {
    debug_assert!(umrefc_ix == 0 || umrefc_ix == 1);
    let refc = intrnl().umrefc(umrefc_ix).fetch_sub(1, Ordering::Release) - 1;
    if refc == 0 {
        fence(Ordering::Acquire);
        // This thread sees that the leader resigned, or the leader that the count is 0.
        mb_after_write();
        let lflgs = intrnl().misc().lflgs.load(Ordering::Relaxed);
        if lflgs & (LFLG_NO_LEADER | LFLG_WAITING_UM | LFLG_ACTIVE_MASK)
            == (LFLG_NO_LEADER | LFLG_WAITING_UM)
            && got_sched_wakeups()
        {
            // Others waiting for us...
            wakeup_managed(1);
        }
    }
}

/// Whether the calling thread delays thread progress: a managed thread always does, an
/// unmanaged one while it holds an [`erts_thr_progress_unmanaged_delay`] (the lock checker's
/// view; debug builds only, as erts' `ERTS_ENABLE_LOCK_CHECK`).
// Port of erts/emulator/beam/erl_thr_progress.h:225 (erts_thr_progress_lc_is_delaying),
// OTP-29.1.1.
#[cfg(debug_assertions)]
pub fn erts_thr_progress_lc_is_delaying() -> bool {
    with_tpd(|tpd| tpd.is_some_and(|tpd| tpd.is_delaying.get() != 0))
}

/// A held `ErtsThrPrgrDelayHandle` that its holder ends with [`UnmanagedDelay::continue_`]
/// (erts `erts_thr_progress_unmanaged_continue(dhndl)`), or when it drops.
pub struct UnmanagedDelay {
    handle: Option<DelayHandle>,
    // The tpd it marks belongs to the delaying thread.
}

impl UnmanagedDelay {
    /// Whether this delay returned `ERTS_THR_PRGR_DHANDLE_MANAGED`.
    pub fn is_managed(&self) -> bool {
        matches!(self.handle, Some(DelayHandle::Managed))
    }

    /// `erts_thr_progress_unmanaged_continue(dhndl)`.
    pub fn continue_(mut self) {
        self.end();
    }

    // Port of erts/emulator/beam/erl_thr_progress.h:214 (erts_thr_progress_unmanaged_continue),
    // OTP-29.1.1.
    fn end(&mut self) {
        if let Some(DelayHandle::Unmanaged(umrefc_ix)) = self.handle.take() {
            std::hint::cold_path();
            erts_thr_progress_unmanaged_continue__(umrefc_ix);
        }
    }
}

impl Drop for UnmanagedDelay {
    fn drop(&mut self) {
        self.end();
    }
}

/// Confirm progress and perform the leader update at a point with no run queue lock held.
// Port of erts/emulator/beam/erl_process.c (scheduler_wait, suspend_scheduler, aux_thread),
// OTP-29.1.1.
pub fn scheduler_progress(tpd: &ErtsThrPrgrData) {
    if update(tpd) {
        leader_update(tpd);
    }
}

/// Drain ready scheduler-owned later operations from `handle_aux_work`.
// Port of erts/emulator/beam/erl_process.c:2281 (handle_thr_prgr_later_op), OTP-29.1.1.
pub fn handle_thr_prgr_later_op(
    awdp: &UnsafeCell<AuxWorkLater>,
    current: u64,
    aux_work: &AtomicU32,
) -> LaterOpHandle {
    raw::handle_thr_prgr_later_op(
        awdp,
        current,
        MIN_THR_PRGR_LATER_OPS,
        thr_prgr_later_cleanup_op_threshold(),
        has_reached_this,
        aux_work,
        SSI_AUX_WORK_THR_PRGR_LATER_OP,
    )
}

/// Block thread progress: return once every other managed thread is waiting or blocked.
// Port of erl_thr_progress.c:1386 (erts_thr_progress_block), OTP-29.1.1.
pub fn erts_thr_progress_block() {
    thr_progress_block(tmp_thr_prgr_data(), true);
}

/// Release an [`erts_thr_progress_block`].
// Port of erl_thr_progress.c:1441 (erts_thr_progress_unblock), OTP-29.1.1.
pub fn erts_thr_progress_unblock() {
    let tpd = perhaps_thr_prgr_data().expect("erts_thr_progress_unblock after a block");
    thr_progress_unblock(tpd);
}

/// The `ErtsThrPrgrData tpd_buf` erl_crash_dump.c keeps on its stack for
/// [`erts_thr_progress_fatal_error_block`] on a thread without a tpd.
pub struct ErtsThrPrgrDataBuf(std::mem::MaybeUninit<TmpThrPrgrData>);

impl ErtsThrPrgrDataBuf {
    /// An uninitialized buffer.
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self(std::mem::MaybeUninit::uninit())
    }
}

/// `ERTS_THR_PRGR_FTL_ERR_BLCK_POLL_INTERVAL`: milliseconds between checks of the fatal wait.
const FTL_ERR_BLCK_POLL_INTERVAL: u64 = 100;

/// Order every managed thread of the process to block, without waiting, for a fatal error;
/// returns the number of managed threads not yet blocked. A thread without a tpd blocks with
/// a temporary one in `tmp_tpd_bufp`, set in the key: the block is never released (the node
/// exits next), so the key keeps it until then.
// Port of erts/emulator/beam/erl_thr_progress.c:1392 (erts_thr_progress_fatal_error_block),
// OTP-29.1.1.
pub fn erts_thr_progress_fatal_error_block(tmp_tpd_bufp: &mut ErtsThrPrgrDataBuf) -> u32 {
    let tpd = match perhaps_thr_prgr_data() {
        Some(tpd) => tpd,
        None => {
            // "We stack allocate since failure to allocate memory may have caused the problem
            // in the first place. This is ok since we never complete an unblock after a fatal
            // error block."
            let tpd = raw::TpdPtr::init_tmp_in(
                &mut tmp_tpd_bufp.0,
                TmpThrPrgrData::new(usize::MAX, false, 0, true),
            );
            set_thr_prgr_data(Some(tpd));
            tpd
        }
    };
    thr_progress_block(tpd, false)
}

/// Wait until every managed thread blocked after [`erts_thr_progress_fatal_error_block`], or
/// `timeout` milliseconds passed.
// Port of erts/emulator/beam/erl_thr_progress.c:1412 (erts_thr_progress_fatal_error_wait),
// OTP-29.1.1.
pub fn erts_thr_progress_fatal_error_wait(timeout: u64) {
    let misc = intrnl().misc();
    let mut time_left = i64::try_from(timeout).unwrap_or(i64::MAX);
    // "Counting poll intervals may give us a too long timeout if cpu is busy. We use timeout
    // time to try to prevent this."
    let timeout_time = std::time::Instant::now() + std::time::Duration::from_millis(timeout);
    loop {
        // erts_milli_sleep returns 0 when the whole interval was slept.
        std::thread::sleep(std::time::Duration::from_millis(FTL_ERR_BLCK_POLL_INTERVAL));
        time_left -= FTL_ERR_BLCK_POLL_INTERVAL as i64;
        if misc.block_count.load(Ordering::Acquire) == 0 {
            break; // Successfully blocked all managed threads.
        }
        if time_left <= 0 || timeout_time <= std::time::Instant::now() {
            break; // Timeout.
        }
    }
}

/// Whether the calling managed thread has blocked process-wide thread progress.
// Port of erts/emulator/beam/erl_thr_progress.c:1495 (erts_thr_progress_is_blocking), OTP-29.1.1.
pub fn erts_thr_progress_is_blocking() -> bool {
    with_tpd(|tpd| tpd.is_some_and(|tpd| tpd.is_blocking.get() != 0))
}

// Port of erts/emulator/beam/erl_process.c (haw_chk_later_cleanup_op_wakeup), OTP-29.1.1.
fn haw_chk_later_cleanup_op_wakeup(awdp: &mut AuxWorkLater, val: u64) {
    if !awdp.later_op.is_empty() && cmp(val, awdp.later_op.thr_prgr) != std::cmp::Ordering::Less {
        awdp.later_op.size = thr_prgr_later_cleanup_op_threshold();
    }
}

/// `haw_thr_prgr_wakeup(awdp, val)`; `tpd` is `erts_thr_prgr_data(awdp->esdp)`.
// Port of erts/emulator/beam/erl_process.c:1665 (haw_thr_prgr_wakeup), OTP-29.1.1.
pub fn haw_thr_prgr_wakeup(tpd: &ErtsThrPrgrData, awdp: &mut AuxWorkLater, val: u64) {
    let order = cmp(val, awdp.latest_wakeup);
    if order != std::cmp::Ordering::Equal {
        if order == std::cmp::Ordering::Greater {
            awdp.latest_wakeup = val;
            haw_chk_later_cleanup_op_wakeup(awdp, val);
        }
        request_wakeup_managed(tpd, val);
    }
}

/// Soft wake the current managed thread for a thread-progress value.
// Port of erts/emulator/beam/erl_process.c (haw_thr_prgr_soft_wakeup), OTP-29.1.1.
pub fn haw_thr_prgr_soft_wakeup(awdp: &mut AuxWorkLater, tpd: &ErtsThrPrgrData, value: u64) {
    if cmp(value, awdp.latest_wakeup) == std::cmp::Ordering::Greater {
        awdp.latest_wakeup = value;
        haw_chk_later_cleanup_op_wakeup(awdp, value);
        request_wakeup_managed(tpd, value);
    }
}

// Port of erts/emulator/beam/erl_process.c (haw_thr_prgr_later_cleanup_op_wakeup), OTP-29.1.1:
// cleanup operations ask for a wakeup only once their bytes passed the threshold; until then
// they run when the thread passes its progress points anyway. `tpd` is
// `erts_thr_prgr_data(awdp->esdp)`.
/// `haw_thr_prgr_later_cleanup_op_wakeup(awdp, val, size)`.
pub fn haw_thr_prgr_later_cleanup_op_wakeup(
    tpd: &ErtsThrPrgrData,
    awdp: &mut AuxWorkLater,
    val: u64,
    size: usize,
) {
    if cmp(val, awdp.latest_wakeup) == std::cmp::Ordering::Greater {
        awdp.later_op.thr_prgr = val;
        if awdp.later_op.size > size {
            awdp.later_op.size -= size;
        } else {
            awdp.latest_wakeup = val;
            awdp.later_op.size = thr_prgr_later_cleanup_op_threshold();
            request_wakeup_managed(tpd, val);
        }
    }
}

/// Port of erts/emulator/beam/erl_process.c:1703 (`haw_thr_prgr_current_reset`).
pub fn haw_thr_prgr_current_reset(awdp: &UnsafeCell<AuxWorkLater>) {
    raw::aux_work_later_current_reset(awdp);
}

/// Port of erts/emulator/beam/erl_process.c:1708 (`haw_thr_prgr_current`).
pub fn haw_thr_prgr_current(awdp: &UnsafeCell<AuxWorkLater>) -> u64 {
    raw::aux_work_later_current(awdp, current_value)
}

/// Port of erts/emulator/beam/erl_process.c:1720 (`haw_thr_prgr_current_check_progress`).
pub fn haw_thr_prgr_current_check_progress(cached: u64) -> bool {
    cached != VAL_WAITING && cached != current_value()
}

// Port of erl_process.c:2324 (`enqueue_later_op`), OTP-29.1.1: link `lop` into the later-op
// list of the normal scheduler whose tpd is `tpd` for `erts_thr_progress_later(esdp)`.
// `set_aux_work` is `set_aux_work_flags_wakeup_nob(esdp->ssi, ERTS_SSI_AUX_WORK_THR_PRGR_LATER_OP)`,
// whose sleep info lives above this crate. Returns `later` for the caller's wakeup.
/// `enqueue_later_op(esdp, ...)` on the later-op list `awdp` of the scheduler owning `tpd`.
pub fn enqueue_later_op(
    awdp: &mut AuxWorkLater,
    tpd: &ErtsThrPrgrData,
    set_aux_work: impl FnOnce(),
    later_func: fn(*mut ()),
    later_data: *mut (),
    lop: *mut ErtsThrPrgrLaterOp,
) -> u64 {
    let later = erts_thr_progress_later(tpd);
    raw::enqueue(&mut awdp.later_op.list, later, later_func, later_data, lop);
    set_aux_work();
    later
}

/// The next thread-progress value for work scheduled by the calling managed thread. It asks for
/// no wakeup: the caller does that (`haw_thr_prgr_soft_wakeup`).
// Port of erts/emulator/beam/erl_thr_progress.h:245 (erts_thr_progress_later), OTP-29.1.1.
pub fn erts_thr_progress_later(tpd: &ErtsThrPrgrData) -> u64 {
    let confirmed = tpd.confirmed.get();
    fence(Ordering::SeqCst);
    let later = current_to_later(confirmed);
    demand(later);
    later
}

// The unit tests run inside a whole runtime: erl_alloc.c and the emulator symbols it calls.
#[cfg(test)]
use arinsal_vm as _;

#[cfg(test)]
mod tests {
    use super::*;
    use raw::test_registrations::{register_event, register_probe, register_unmanaged_probe};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    fn register_managed_thread(id: usize) -> &'static ErtsThrPrgrData {
        register_event(Some(id), false)
    }

    pub(super) struct Probe {
        pub(super) event: EthrEvent,
        pub(super) waiting: std::sync::mpsc::Sender<()>,
    }

    pub(super) static UNREGISTERED_WAKEUP: AtomicBool = AtomicBool::new(false);

    #[test]
    fn managed_thread_registration_waits_for_all_callbacks() {
        init_progress(2);
        let (waiting, wait) = std::sync::mpsc::channel();
        let probe = Box::leak(Box::new(Probe {
            event: EthrEvent::new(),
            waiting,
        }));
        std::thread::scope(|scope| {
            let first = scope.spawn(move || {
                let managed = register_probe(probe, Some(1), false);
                assert!(managed.deep_sleeper.get());
                unregister_managed_thread();
            });
            wait.recv().unwrap();
            let early_registration = first.is_finished();
            register_managed_thread(0);
            unregister_managed_thread();
            assert!(!early_registration);
            first.join().unwrap();
        });
    }

    #[test]
    fn thr_progress_preferred_wakeup_is_assigned_once() {
        init_for_test(1, 3, 0);
        let (waiting, wait) = std::sync::mpsc::channel();
        let probe = Box::leak(Box::new(Probe {
            event: EthrEvent::new(),
            waiting,
        }));
        std::thread::scope(|scope| {
            let preferred = scope.spawn(move || {
                let managed = register_probe(probe, None, true);
                similar_asserts::assert_eq!(managed.id.get(), 0);
                unregister_managed_thread();
            });
            wait.recv().unwrap();
            scope.spawn(move || {
                let managed = register_event(None, true);
                similar_asserts::assert_eq!(managed.id.get(), 2);
                unregister_managed_thread();
            });
            register_managed_thread(1);
            unregister_managed_thread();
            preferred.join().unwrap();
        });
    }

    /// erl_start for a unit test of the algorithm: early_init, then `erts_thr_progress_init`
    /// of the process's one `intrnl` (nextest runs each test in its own process).
    fn init_for_test(schedulers: usize, managed: usize, unmanaged: usize) {
        test_early_init();
        erts_thr_progress_init(schedulers, managed, unmanaged);
    }

    fn init_progress(managed: usize) {
        init_for_test(managed, managed, 0);
    }

    #[test]
    fn values_wrap_like_erts() {
        similar_asserts::assert_eq!(next_val(VAL_WAITING - 1), 0);
        similar_asserts::assert_eq!(current_to_later(VAL_WAITING - 2), 0);
        similar_asserts::assert_eq!(current_to_later(5), 7);
        assert!(has_passed(1, 3u64 << 62 | 1));
        assert!(has_reached_this(7, 7));
        assert!(!has_reached_this(6, 7));
    }

    #[test]
    fn later_uses_the_calling_managed_threads_confirmation() {
        init_progress(1);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let managed = register_managed_thread(0);
                managed.confirmed.set(40);
                similar_asserts::assert_eq!(current_value(), 0);
                similar_asserts::assert_eq!(later_value(), 42);
                unregister_managed_thread();
            });
        });
    }

    struct FlagOp {
        later_op: ErtsThrPrgrLaterOp,
        flag: Arc<AtomicBool>,
    }

    fn set_flag(data: *mut ()) {
        // SAFETY: `data` is the live `FlagOp` the test owns until this later op runs.
        let op = unsafe { &*data.cast::<FlagOp>() };
        op.flag.store(true, Ordering::SeqCst);
    }

    static AUX_WORK_FLAGS: AtomicU32 = AtomicU32::new(0);

    // erl_process.c:2351/2361 on this test's managed thread: `enqueue_later_op`, then the
    // wakeup of `erts_schedule_thr_prgr_later_op` / `erts_schedule_thr_prgr_later_cleanup_op`.
    fn enqueue_on(
        awdp: &mut AuxWorkLater,
        aux_work: &AtomicU32,
        later_func: fn(*mut ()),
        later_data: *mut (),
        lop: &mut ErtsThrPrgrLaterOp,
    ) -> u64 {
        enqueue_later_op(
            awdp,
            erts_thr_progress_data().expect("a managed test thread"),
            || {
                aux_work.fetch_or(SSI_AUX_WORK_THR_PRGR_LATER_OP, Ordering::Relaxed);
            },
            later_func,
            later_data,
            lop,
        )
    }

    fn schedule_later_op(
        awdp: &mut AuxWorkLater,
        aux_work: &AtomicU32,
        later_func: fn(*mut ()),
        later_data: *mut (),
        lop: &mut ErtsThrPrgrLaterOp,
    ) {
        let later = enqueue_on(awdp, aux_work, later_func, later_data, lop);
        haw_thr_prgr_wakeup(
            erts_thr_progress_data().expect("a managed test thread"),
            awdp,
            later,
        );
    }

    fn schedule_later_cleanup_op(
        awdp: &mut AuxWorkLater,
        aux_work: &AtomicU32,
        later_func: fn(*mut ()),
        later_data: *mut (),
        lop: &mut ErtsThrPrgrLaterOp,
        size: usize,
    ) {
        let later = enqueue_on(awdp, aux_work, later_func, later_data, lop);
        haw_thr_prgr_later_cleanup_op_wakeup(
            erts_thr_progress_data().expect("a managed test thread"),
            awdp,
            later,
            size,
        );
    }

    fn schedule_flag(awdp: &mut AuxWorkLater, op: &mut FlagOp) {
        schedule_later_op(
            awdp,
            &AUX_WORK_FLAGS,
            set_flag,
            std::ptr::from_mut(op).cast(),
            &mut op.later_op,
        );
    }

    fn schedule_cleanup(awdp: &mut AuxWorkLater, node: &mut ErtsThrPrgrLaterOp, size: usize) {
        schedule_later_cleanup_op(
            awdp,
            &AUX_WORK_FLAGS,
            count_cleanup,
            std::ptr::null_mut(),
            node,
            size,
        );
    }

    fn drain(awdp: &mut AuxWorkLater, current: u64) {
        handle_thr_prgr_later_op(UnsafeCell::from_mut(awdp), current, &AUX_WORK_FLAGS);
    }

    #[test]
    fn single_managed_thread_leads_and_runs_later_ops() {
        init_progress(1);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let managed = register_managed_thread(0);
                let mut awdp = AuxWorkLater::new();
                let mut op = FlagOp {
                    later_op: ErtsThrPrgrLaterOp::new(),
                    flag: Arc::new(AtomicBool::new(false)),
                };
                schedule_flag(&mut awdp, &mut op);
                for _ in 0..8 {
                    scheduler_progress(managed);
                }
                drain(&mut awdp, current_value());
                similar_asserts::assert_eq!(op.flag.load(Ordering::SeqCst), true);
                assert!(has_reached_value(2));
                unregister_managed_thread();
            });
        });
    }

    /// erl_process.c (handle_thr_prgr_later_op): a later op whose progress value is still ahead
    /// keeps `ERTS_SSI_AUX_WORK_THR_PRGR_LATER_OP` set in `ssi->aux_work` and is reported as
    /// `Waiting`, which `handle_aux_work` masks from its return value; once progress reached it
    /// the op runs and the flag is cleared (`Empty`).
    #[test]
    fn later_op_waiting_keeps_flag_and_ready_op_clears_it() {
        init_progress(1);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let managed = register_managed_thread(0);
                let mut awdp = AuxWorkLater::new();
                let mut op = FlagOp {
                    later_op: ErtsThrPrgrLaterOp::new(),
                    flag: Arc::new(AtomicBool::new(false)),
                };
                AUX_WORK_FLAGS.store(0, Ordering::SeqCst);
                schedule_flag(&mut awdp, &mut op);
                let later = op.later_op.later.load(Ordering::Relaxed);
                let before = current_value();
                assert!(!has_reached_this(before, later));
                let handled = handle_thr_prgr_later_op(
                    UnsafeCell::from_mut(&mut awdp),
                    before,
                    &AUX_WORK_FLAGS,
                );
                assert!(matches!(handled, LaterOpHandle::Waiting));
                similar_asserts::assert_eq!(op.flag.load(Ordering::SeqCst), false);
                similar_asserts::assert_eq!(
                    AUX_WORK_FLAGS.load(Ordering::SeqCst) & SSI_AUX_WORK_THR_PRGR_LATER_OP,
                    SSI_AUX_WORK_THR_PRGR_LATER_OP
                );
                for _ in 0..8 {
                    scheduler_progress(managed);
                }
                let current = current_value();
                assert!(has_reached_this(current, later));
                let handled = handle_thr_prgr_later_op(
                    UnsafeCell::from_mut(&mut awdp),
                    current,
                    &AUX_WORK_FLAGS,
                );
                assert!(matches!(handled, LaterOpHandle::Empty));
                similar_asserts::assert_eq!(op.flag.load(Ordering::SeqCst), true);
                similar_asserts::assert_eq!(
                    AUX_WORK_FLAGS.load(Ordering::SeqCst) & SSI_AUX_WORK_THR_PRGR_LATER_OP,
                    0
                );
                unregister_managed_thread();
            });
        });
    }

    static CLEANED: AtomicUsize = AtomicUsize::new(0);

    fn count_cleanup(_: *mut ()) {
        CLEANED.fetch_add(1, Ordering::SeqCst);
    }

    /// erl_process.c (haw_thr_prgr_later_cleanup_op_wakeup): the first cleanup operation asks
    /// for a wakeup, later ones only once their bytes pass the threshold; a pass runs at most
    /// `ERTS_MIN_THR_PRGR_LATER_OPS + list_len / 8` operations (handle_thr_prgr_later_op).
    #[test]
    fn cleanup_ops_wake_by_size_and_run_in_limited_batches() {
        init_progress(1);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let managed = register_managed_thread(0);
                let mut awdp = AuxWorkLater::new();
                let mut nodes: Vec<_> = std::iter::repeat_with(ErtsThrPrgrLaterOp::new)
                    .take(403)
                    .collect();
                schedule_cleanup(&mut awdp, &mut nodes[0], 1024);
                let first = awdp.latest_wakeup;
                similar_asserts::assert_eq!(
                    awdp.later_op.size,
                    ERTS_THR_PRGR_LATER_CLEANUP_OP_THRESHOLD_MEDIUM
                );
                // Move progress on so later operations get a later value.
                for _ in 0..4 {
                    let tpd = managed;
                    if update(tpd) {
                        leader_update(tpd);
                    }
                }
                schedule_cleanup(&mut awdp, &mut nodes[1], 1024);
                similar_asserts::assert_eq!(
                    awdp.latest_wakeup,
                    first,
                    "small cleanup requests no wakeup"
                );
                similar_asserts::assert_eq!(
                    awdp.later_op.size,
                    ERTS_THR_PRGR_LATER_CLEANUP_OP_THRESHOLD_MEDIUM - 1024
                );
                schedule_cleanup(
                    &mut awdp,
                    &mut nodes[2],
                    ERTS_THR_PRGR_LATER_CLEANUP_OP_THRESHOLD_MEDIUM,
                );
                assert!(
                    awdp.latest_wakeup != first,
                    "the threshold requests a wakeup"
                );
                similar_asserts::assert_eq!(
                    awdp.later_op.size,
                    ERTS_THR_PRGR_LATER_CLEANUP_OP_THRESHOLD_MEDIUM
                );
                for node in &mut nodes[3..] {
                    schedule_cleanup(&mut awdp, node, 8);
                }
                let queued = awdp.list_len();
                CLEANED.store(0, Ordering::SeqCst);
                for _ in 0..4 {
                    let tpd = managed;
                    if update(tpd) {
                        leader_update(tpd);
                    }
                }
                drain(&mut awdp, current_value());
                similar_asserts::assert_eq!(
                    CLEANED.load(Ordering::SeqCst),
                    queued / 8 + MIN_THR_PRGR_LATER_OPS
                );
                while !awdp.is_empty() {
                    drain(&mut awdp, current_value());
                }
                similar_asserts::assert_eq!(CLEANED.load(Ordering::SeqCst), queued);
                unregister_managed_thread();
            });
        });
    }

    #[test]
    fn unmanaged_delay_holds_back_later_ops() {
        init_progress(1);
        let delay = erts_thr_progress_unmanaged_delay();
        assert!(!delay.is_managed());
        let ran = Arc::new(AtomicBool::new(false));
        let (held, wait_held) = std::sync::mpsc::channel();
        let (continued, wait_continued) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let managed = register_managed_thread(0);
                let mut awdp = AuxWorkLater::new();
                assert!(erts_thr_progress_unmanaged_delay().is_managed());
                let mut op = FlagOp {
                    later_op: ErtsThrPrgrLaterOp::new(),
                    flag: Arc::clone(&ran),
                };
                schedule_flag(&mut awdp, &mut op);
                for _ in 0..8 {
                    scheduler_progress(managed);
                }
                drain(&mut awdp, current_value());
                assert!(
                    !ran.load(Ordering::SeqCst),
                    "progress passed an unmanaged delay"
                );
                held.send(()).unwrap();
                wait_continued.recv().unwrap();
                for _ in 0..8 {
                    scheduler_progress(managed);
                }
                drain(&mut awdp, current_value());
                assert!(ran.load(Ordering::SeqCst));
                unregister_managed_thread();
            });
            wait_held.recv().unwrap();
            delay.continue_();
            continued.send(()).unwrap();
        });
    }

    /// The last unmanaged thread leaves, and wakes the thread the leader was, before that one
    /// has announced its sleep: the wakeup is spent, so the thread looks again before it sleeps.
    #[test]
    fn a_wakeup_request_outlives_an_unmanaged_delay_that_ends_before_the_sleep() {
        init_for_test(1, 2, 0);
        static POKED: AtomicBool = AtomicBool::new(false);
        let (resigned, wait_resigned) = std::sync::mpsc::channel();
        let (continued, wait_continued) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| {
                let other = raw::test_registrations::register_flag(&POKED, 0);
                erts_thr_progress_active(other, false);
                erts_thr_progress_prepare_wait(other);
                // Asleep for good: only the other thread's wakeups count here.
            });
            scope.spawn(move || {
                let managed = raw::test_registrations::register_flag(&POKED, 1);
                waiting.join().unwrap();
                request_wakeup_managed(managed, erts_thr_progress_later(managed));
                resigned.send(()).unwrap();
                wait_continued.recv().unwrap();
                // Resigns at once, waiting for the unmanaged thread.
                erts_thr_progress_active(managed, false);
                resigned.send(()).unwrap();
                wait_continued.recv().unwrap();
                assert!(
                    POKED.swap(false, Ordering::SeqCst),
                    "the last one out wakes a thread"
                );
                erts_thr_progress_prepare_wait(managed);
                assert!(
                    POKED.load(Ordering::SeqCst),
                    "asleep with a request nobody else will serve"
                );
            });
            wait_resigned.recv().unwrap();
            let delay = erts_thr_progress_unmanaged_delay();
            continued.send(()).unwrap();
            wait_resigned.recv().unwrap();
            delay.continue_();
            continued.send(()).unwrap();
        });
    }

    #[test]
    fn later_op_list_is_intrusive_first_last_list_len() {
        init_progress(1);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let managed = register_managed_thread(0);
                let mut awdp = AuxWorkLater::new();
                let mut nodes = [ErtsThrPrgrLaterOp::new(), ErtsThrPrgrLaterOp::new()];
                let first = std::ptr::from_mut(&mut nodes[0]);
                let second = std::ptr::from_mut(&mut nodes[1]);
                schedule_cleanup(&mut awdp, &mut nodes[0], 8);
                schedule_cleanup(&mut awdp, &mut nodes[1], 8);
                similar_asserts::assert_eq!(awdp.later_op.list_len(), 2);
                similar_asserts::assert_eq!(awdp.later_op.list.first, first);
                similar_asserts::assert_eq!(awdp.later_op.list.last, second);
                similar_asserts::assert_eq!(awdp.is_empty(), false);
                for _ in 0..8 {
                    scheduler_progress(managed);
                }
                while !awdp.is_empty() {
                    drain(&mut awdp, current_value());
                }
                unregister_managed_thread();
            });
        });
    }

    /// erl_process.c:2295-2346: `lop->func` may `erts_schedule_thr_prgr_later_cleanup_op`,
    /// which appends to the live `awdp->later_op` (`table_updater` → `scheduled_deleter`).
    #[test]
    fn nested_later_cleanup_op_from_callback_runs() {
        struct Nest {
            parent: ErtsThrPrgrLaterOp,
            child: ErtsThrPrgrLaterOp,
            awdp: *mut AuxWorkLater,
            ran_parent: AtomicUsize,
            ran_child: AtomicUsize,
        }
        fn parent_cb(data: *mut ()) {
            let nest = raw::later_data_mut::<Nest>(data);
            nest.ran_parent.fetch_add(1, Ordering::SeqCst);
            schedule_later_cleanup_op(
                raw::aux_work_from_ptr(nest.awdp),
                &AUX_WORK_FLAGS,
                child_cb,
                data,
                &mut nest.child,
                8,
            );
        }
        fn child_cb(data: *mut ()) {
            let nest = raw::later_data_mut::<Nest>(data);
            nest.ran_child.fetch_add(1, Ordering::SeqCst);
        }
        init_progress(1);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                AUX_WORK_FLAGS.store(0, Ordering::SeqCst);
                let managed = register_managed_thread(0);
                let awdp = UnsafeCell::new(AuxWorkLater::new());
                let mut nest = Nest {
                    parent: ErtsThrPrgrLaterOp::new(),
                    child: ErtsThrPrgrLaterOp::new(),
                    awdp: awdp.get(),
                    ran_parent: AtomicUsize::new(0),
                    ran_child: AtomicUsize::new(0),
                };
                schedule_later_op(
                    raw::aux_work_later_mut(&awdp),
                    &AUX_WORK_FLAGS,
                    parent_cb,
                    std::ptr::from_mut(&mut nest).cast(),
                    &mut nest.parent,
                );
                for _ in 0..8 {
                    scheduler_progress(managed);
                }
                handle_thr_prgr_later_op(&awdp, current_value(), &AUX_WORK_FLAGS);
                similar_asserts::assert_eq!(nest.ran_parent.load(Ordering::SeqCst), 1);
                similar_asserts::assert_eq!(nest.ran_child.load(Ordering::SeqCst), 0);
                assert!(
                    AUX_WORK_FLAGS.load(Ordering::SeqCst) & SSI_AUX_WORK_THR_PRGR_LATER_OP != 0,
                    "nested enqueue_later_op keeps ERTS_SSI_AUX_WORK_THR_PRGR_LATER_OP"
                );
                assert!(raw::list_len_matches_chain(
                    &raw::aux_work_later_ref(&awdp).later_op.list
                ));
                for _ in 0..8 {
                    scheduler_progress(managed);
                }
                handle_thr_prgr_later_op(&awdp, current_value(), &AUX_WORK_FLAGS);
                similar_asserts::assert_eq!(nest.ran_child.load(Ordering::SeqCst), 1);
                assert!(raw::aux_work_later_ref(&awdp).is_empty());
                unregister_managed_thread();
            });
        });
    }

    /// tprof-like: many later ops, a callback reuses a node after unlink, `list_len` is a
    /// node count (not cleanup-op bytes) and never underflows.
    #[test]
    fn later_op_list_len_never_underflows_under_tprof_like_nested_reuse() {
        struct TprofLike {
            extra: ErtsThrPrgrLaterOp,
            extra_stage: AtomicUsize,
            awdp: *mut AuxWorkLater,
            ran: AtomicUsize,
        }
        fn tprof_cb(data: *mut ()) {
            let this = raw::later_data_mut::<TprofLike>(data);
            this.ran.fetch_add(1, Ordering::SeqCst);
            if this
                .extra_stage
                .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                schedule_later_cleanup_op(
                    raw::aux_work_from_ptr(this.awdp),
                    &AUX_WORK_FLAGS,
                    extra_cb,
                    data,
                    &mut this.extra,
                    64,
                );
            }
        }
        fn extra_cb(data: *mut ()) {
            let this = raw::later_data_mut::<TprofLike>(data);
            this.ran.fetch_add(1, Ordering::SeqCst);
            if this
                .extra_stage
                .compare_exchange(1, 2, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                schedule_later_cleanup_op(
                    raw::aux_work_from_ptr(this.awdp),
                    &AUX_WORK_FLAGS,
                    extra_cb,
                    data,
                    &mut this.extra,
                    64,
                );
            }
        }
        init_progress(1);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                AUX_WORK_FLAGS.store(0, Ordering::SeqCst);
                let managed = register_managed_thread(0);
                let awdp = UnsafeCell::new(AuxWorkLater::new());
                let mut state = TprofLike {
                    extra: ErtsThrPrgrLaterOp::new(),
                    extra_stage: AtomicUsize::new(0),
                    awdp: awdp.get(),
                    ran: AtomicUsize::new(0),
                };
                let mut parents: Vec<_> = std::iter::repeat_with(ErtsThrPrgrLaterOp::new)
                    .take(8)
                    .collect();
                for parent in &mut parents {
                    schedule_later_op(
                        raw::aux_work_later_mut(&awdp),
                        &AUX_WORK_FLAGS,
                        tprof_cb,
                        std::ptr::from_mut(&mut state).cast(),
                        parent,
                    );
                    assert!(raw::list_len_matches_chain(
                        &raw::aux_work_later_ref(&awdp).later_op.list
                    ));
                }
                similar_asserts::assert_eq!(raw::aux_work_later_ref(&awdp).list_len(), 8);
                for _ in 0..8 {
                    scheduler_progress(managed);
                }
                while !raw::aux_work_later_ref(&awdp).is_empty() {
                    assert!(raw::list_len_matches_chain(
                        &raw::aux_work_later_ref(&awdp).later_op.list
                    ));
                    handle_thr_prgr_later_op(&awdp, current_value(), &AUX_WORK_FLAGS);
                    for _ in 0..4 {
                        scheduler_progress(managed);
                    }
                }
                assert!(raw::list_len_matches_chain(
                    &raw::aux_work_later_ref(&awdp).later_op.list
                ));
                similar_asserts::assert_eq!(raw::aux_work_later_ref(&awdp).list_len(), 0);
                similar_asserts::assert_eq!(state.ran.load(Ordering::SeqCst), 10);
                unregister_managed_thread();
            });
        });
    }

    #[test]
    fn unmanaged_registration_uses_erts_wakeup_bitmap() {
        init_for_test(1, 1, 1);
        let woke = Box::leak(Box::new(AtomicBool::new(false)));
        let registration = register_unmanaged_probe(woke);
        request_wakeup_unmanaged(
            perhaps_thr_prgr_data()
                .and_then(raw::TpdPtr::unmanaged)
                .unwrap(),
            2,
        );
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let managed = register_managed_thread(0);
                for _ in 0..8 {
                    scheduler_progress(managed);
                }
                unregister_managed_thread();
            });
        });
        assert!(woke.load(Ordering::SeqCst));
        drop(registration);
    }

    #[test]
    fn thr_progress_queued_wakeup_calls_unregistered_callback_with_null() {
        init_for_test(1, 1, 1);
        let woke = Box::leak(Box::new(AtomicBool::new(false)));
        let registration = register_unmanaged_probe(woke);
        request_wakeup_unmanaged(
            perhaps_thr_prgr_data()
                .and_then(raw::TpdPtr::unmanaged)
                .unwrap(),
            2,
        );
        UNREGISTERED_WAKEUP.store(false, Ordering::Relaxed);
        drop(registration);

        let managed = register_managed_thread(0);
        for _ in 0..8 {
            scheduler_progress(managed);
        }
        unregister_managed_thread();
        assert!(UNREGISTERED_WAKEUP.load(Ordering::Relaxed));
        assert!(!woke.load(Ordering::Relaxed));
    }

    #[test]
    fn block_waits_for_managed_threads_at_their_progress_point() {
        // `ethr_init`: the blocker fetches its tse through `ethr_ts_event_key__`.
        crate::ethread::ethr_ts_event_key_create();
        init_progress(2);
        let stop = Arc::new(AtomicBool::new(false));
        let passes = Arc::new(AtomicU64::new(0));
        std::thread::scope(|scope| {
            for id in 0..2 {
                let stop = Arc::clone(&stop);
                let passes = Arc::clone(&passes);
                scope.spawn(move || {
                    let managed = register_managed_thread(id);
                    while !stop.load(Ordering::SeqCst) {
                        scheduler_progress(managed);
                        passes.fetch_add(1, Ordering::SeqCst);
                    }
                    erts_thr_progress_active(managed, false);
                    erts_thr_progress_prepare_wait(managed);
                    unregister_managed_thread();
                });
            }
            // An unmanaged thread blocks: both managed threads stop at a progress point.
            erts_thr_progress_block();
            let frozen = passes.load(Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(20));
            assert!(passes.load(Ordering::SeqCst) <= frozen + 2);
            erts_thr_progress_unblock();
            stop.store(true, Ordering::SeqCst);
        });
    }

    /// Unmanaged threads with a temporary tpd (`tmp_thr_prgr_data`) that find another block
    /// in place wait in `block_thread` until its unblock, so only one blocks at a time, and
    /// the temporary tpd leaves the key with the unblock (`return_tmp_thr_prgr_data`).
    /// A temporary tpd is `offsetof(ErtsThrPrgrData, wakeup_request)` bytes of
    /// `ERTS_ALC_T_T_THR_PRGR_DATA` returned at the unblock, an unmanaged one
    /// `offsetof(ErtsThrPrgrData, leader)` bytes of `ERTS_ALC_T_THR_PRGR_DATA` freed at its
    /// unregistration (erl_thr_progress.c: tmp_thr_prgr_data, return_tmp_thr_prgr_data,
    /// erts_thr_progress_register_unmanaged_thread / _unregister_unmanaged_thread), all
    /// through the node's erts_alloc.
    #[test]
    fn tpds_come_from_their_erts_alloc_types() {
        similar_asserts::assert_eq!(
            std::mem::offset_of!(UnmanagedThrPrgrData, wakeup_request),
            size_of::<TmpThrPrgrData>()
        );
        similar_asserts::assert_eq!(
            std::mem::offset_of!(ErtsThrPrgrData, leader),
            size_of::<UnmanagedThrPrgrData>()
        );
        crate::ethread::ethr_ts_event_key_create();
        init_for_test(1, 1, 1);
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let managed = register_managed_thread(0);
                while !stop.load(Ordering::SeqCst) {
                    scheduler_progress(managed);
                }
                erts_thr_progress_active(managed, false);
                erts_thr_progress_prepare_wait(managed);
                unregister_managed_thread();
            });
            erts_thr_progress_block();
            assert!(erts_thr_progress_is_blocking());
            assert!(perhaps_thr_prgr_data().is_some_and(|tpd| tpd.get().is_temporary));
            erts_thr_progress_unblock();
            stop.store(true, Ordering::SeqCst);
        });
        assert!(perhaps_thr_prgr_data().is_none());

        let woke = Box::leak(Box::new(AtomicBool::new(false)));
        let registration = register_unmanaged_probe(woke);
        let tpd = perhaps_thr_prgr_data().unwrap();
        assert!(tpd.unmanaged().is_some() && tpd.managed().is_none());
        drop(registration);
        assert!(perhaps_thr_prgr_data().is_none());
    }

    /// erl_crash_dump.c: a thread without a tpd blocks every managed thread through its stack
    /// buffer, then the fatal wait sees them all blocked well before its timeout.
    #[test]
    fn fatal_error_block_stops_every_managed_thread() {
        crate::ethread::ethr_ts_event_key_create();
        init_for_test(1, 1, 0);
        let ran = Arc::new(AtomicU32::new(0));
        let thread_ran = Arc::clone(&ran);
        // The managed thread stays blocked: the node would exit next.
        std::thread::spawn(move || {
            let managed = register_managed_thread(0);
            loop {
                scheduler_progress(managed);
                thread_ran.fetch_add(1, Ordering::SeqCst);
            }
        });
        while ran.load(Ordering::SeqCst) == 0 {
            std::thread::yield_now();
        }
        assert!(perhaps_thr_prgr_data().is_none());
        let mut tpd_buf = ErtsThrPrgrDataBuf::new();
        erts_thr_progress_fatal_error_block(&mut tpd_buf);
        assert!(erts_thr_progress_is_blocking());
        let start = std::time::Instant::now();
        erts_thr_progress_fatal_error_wait(60000);
        assert!(start.elapsed() < std::time::Duration::from_secs(30));
        let misc = intrnl().misc();
        similar_asserts::assert_eq!(misc.block_count.load(Ordering::SeqCst), 0);
        let stopped = ran.load(Ordering::SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(50));
        similar_asserts::assert_eq!(ran.load(Ordering::SeqCst), stopped);
    }

    #[test]
    fn unmanaged_blockers_take_turns() {
        crate::ethread::ethr_ts_event_key_create();
        init_progress(1);
        let stop = AtomicBool::new(false);
        let inside = AtomicU32::new(0);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let managed = register_managed_thread(0);
                while !stop.load(Ordering::SeqCst) {
                    scheduler_progress(managed);
                }
                erts_thr_progress_active(managed, false);
                erts_thr_progress_prepare_wait(managed);
                unregister_managed_thread();
            });
            let blockers: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        for _ in 0..200 {
                            erts_thr_progress_block();
                            assert!(erts_thr_progress_is_blocking());
                            similar_asserts::assert_eq!(inside.fetch_add(1, Ordering::SeqCst), 0);
                            std::thread::yield_now();
                            inside.fetch_sub(1, Ordering::SeqCst);
                            erts_thr_progress_unblock();
                            assert!(perhaps_thr_prgr_data().is_none());
                        }
                    })
                })
                .collect();
            for blocker in blockers {
                blocker.join().unwrap();
            }
            stop.store(true, Ordering::SeqCst);
        });
    }

    /// erl_thr_progress.c block_thread waits on the blocked thread's own callbacks: the aux
    /// thread (a managed id past the schedulers) sleeps on its SSI event, the primitive its
    /// `wakeup` callback signals, so thr_progress_unblock wakes it.
    #[test]
    fn blocked_aux_thread_wakes_on_unblock() {
        // `ethr_init`: the blocker fetches its tse through `ethr_ts_event_key__`.
        crate::ethread::ethr_ts_event_key_create();
        init_progress(1);
        let stop = AtomicBool::new(false);
        let passes = AtomicU64::new(0);
        let woke = std::thread::scope(|scope| {
            scope.spawn(|| {
                let managed = register_managed_thread(0);
                while !stop.load(Ordering::SeqCst) {
                    scheduler_progress(managed);
                    passes.fetch_add(1, Ordering::SeqCst);
                }
                erts_thr_progress_active(managed, false);
                erts_thr_progress_prepare_wait(managed);
                unregister_managed_thread();
            });
            while passes.load(Ordering::SeqCst) == 0 {
                std::thread::yield_now();
            }
            erts_thr_progress_block();
            let frozen = passes.load(Ordering::SeqCst);
            // block() returns once the aux thread counted itself blocked; let it reach its wait.
            std::thread::sleep(std::time::Duration::from_millis(50));
            erts_thr_progress_unblock();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            let woke = loop {
                if passes.load(Ordering::SeqCst) > frozen + 1 {
                    break true;
                }
                if std::time::Instant::now() >= deadline {
                    break false;
                }
                std::thread::yield_now();
            };
            stop.store(true, Ordering::SeqCst);
            if !woke {
                // Release the lost waiter so the scope can join and the test report.
                intrnl()
                    .misc()
                    .lflgs
                    .fetch_and(!LFLG_BLOCK, Ordering::SeqCst);
                wakeup_managed(0);
            }
            woke
        });
        assert!(
            woke,
            "the blocked aux thread missed thr_progress_unblock's wakeup"
        );
    }

    /// A change of code reaches a thread that sleeps through it, and through any number of
    /// thread-progress rounds after it: it issues the instruction barrier when it wakes. The
    /// thread that changes the code and one that stood still have issued theirs.
    #[test]
    fn a_thread_that_slept_through_a_code_change_issues_its_barrier() {
        crate::ethread::ethr_ts_event_key_create();
        init_progress(2);
        let asleep = AtomicBool::new(false);
        let wake = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let sleeper = register_managed_thread(1);
                erts_thr_progress_active(sleeper, false);
                erts_thr_progress_prepare_wait(sleeper);
                asleep.store(true, Ordering::SeqCst);
                while !wake.load(Ordering::SeqCst) {
                    std::thread::yield_now();
                }
                assert_ne!(
                    sleeper.code_changes.get(),
                    CODE_CHANGES.load(Ordering::SeqCst)
                );
                erts_thr_progress_finalize_wait(sleeper);
                erts_debug_check_code_barrier(sleeper);
                erts_thr_progress_prepare_wait(sleeper);
                unregister_managed_thread();
            });
            let managed = register_managed_thread(0);
            while !asleep.load(Ordering::SeqCst) {
                scheduler_progress(managed);
            }
            for _ in 0..3 {
                erts_thr_progress_block();
                erts_blocking_code_barrier();
                erts_thr_progress_unblock();
                erts_debug_check_code_barrier(managed);
            }
            // The round after which erts forgets a blocking code barrier.
            let later = erts_thr_progress_later(managed);
            while !has_reached_value(later) {
                scheduler_progress(managed);
            }
            wake.store(true, Ordering::SeqCst);
            erts_thr_progress_active(managed, false);
            erts_thr_progress_prepare_wait(managed);
            unregister_managed_thread();
        });
    }

    /// The check that schedulers make before they run a process finds a missing barrier.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "code changed without an instruction barrier on this thread")]
    fn the_check_finds_a_missing_instruction_barrier() {
        init_progress(1);
        let managed = register_managed_thread(0);
        CODE_CHANGES.fetch_add(1, Ordering::SeqCst);
        erts_debug_check_code_barrier(managed);
    }

    /// A code barrier without the block of thread progress would leave the others running.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "erts_thr_progress_is_blocking")]
    fn a_blocking_code_barrier_needs_the_block() {
        init_progress(1);
        register_managed_thread(0);
        erts_blocking_code_barrier();
    }

    /// A store into code while the schedulers run, and one that no code barrier followed.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "a store into code that schedulers may be running")]
    fn the_check_finds_a_store_without_the_block() {
        init_progress(1);
        register_managed_thread(0);
        erts_debug_code_stored();
    }

    /// A block is on request from before its flag until its unblock, a nested one within it.
    #[test]
    fn a_block_is_on_request_until_its_unblock() {
        crate::ethread::ethr_ts_event_key_create();
        init_progress(1);
        register_managed_thread(0);
        assert!(!erts_thr_progress_block_requested());
        erts_thr_progress_block();
        erts_thr_progress_block();
        assert!(erts_thr_progress_block_requested());
        erts_thr_progress_unblock();
        assert!(erts_thr_progress_block_requested());
        erts_thr_progress_unblock();
        assert!(!erts_thr_progress_block_requested());
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "schedulers go on after a store into code without a code barrier")]
    fn the_check_finds_a_store_without_a_code_barrier() {
        crate::ethread::ethr_ts_event_key_create();
        init_progress(1);
        register_managed_thread(0);
        erts_thr_progress_block();
        erts_debug_code_stored();
        erts_thr_progress_unblock();
    }
}
