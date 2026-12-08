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
//! ([`unmanaged_delay`], erts `erts_thr_progress_unmanaged_delay`). They do not enqueue later
//! ops: erts `enqueue_later_op` asserts `esdp && !dirty`; those callers use
//! `erts_schedule_misc_aux_work` onto a normal scheduler.

use std::cell::{Cell, RefCell, UnsafeCell};
use std::sync::atomic::{AtomicI32, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering, fence};
use std::sync::{Arc, OnceLock};

pub mod ethread;
/// Thread-event and later-operation pointer primitives.
pub mod raw;
pub use raw::{
    ErtsThrPrgrCallbacks, ErtsThrPrgrLaterOp, LaterOpHandle,
    erts_thr_progress_register_managed_thread, erts_thr_progress_register_unmanaged_thread,
    register_managed_thread, register_unmanaged_thread,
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
/// `thr_prgr_later_cleanup_op_threshold` at its default
/// (`ERTS_THR_PRGR_LATER_CLEANUP_OP_THRESHOLD_MEDIUM`, `+swct medium`): bytes of later cleanup
/// operations queued before a thread progress wakeup is requested for them.
const LATER_CLEANUP_OP_THRESHOLD: usize = 64 * 1024;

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

#[inline]
fn mb_after_write() {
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

/// The confirmation, callback, and wakeup tables in `ErtsThrPrgrInternalData`.
pub struct ThrProgress {
    intrnl: raw::Internal,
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

/// The thread progress of the OS process (erts `intrnl`, erl_thr_progress.c): one set of managed
/// threads for the whole process, created once by [`init`].
static INTRNL: OnceLock<Arc<ThrProgress>> = OnceLock::new();

/// `ErtsThrPrgr.current` has the atomic's natural alignment in OTP-29.1.1.
static CURRENT: AtomicU64 = AtomicU64::new(0);

/// Initialize the shared progress word and the main thread's progress-data slot.
// Port of erts/emulator/beam/erl_thr_progress.c (erts_thr_progress_pre_init), OTP-29.1.1.
pub fn erts_thr_progress_pre_init() {
    TPD.set(None);
    CURRENT.store(0, Ordering::Relaxed);
}

/// Creates the indexed progress and callback arrays.
///
/// Port of erts/emulator/beam/erl_thr_progress.c (erts_thr_progress_init), OTP-29.1.1, which
/// `erl_start` runs once: erts has one runtime per OS process, so a second runtime in the same
/// process is refused here instead of getting a thread progress of its own.
pub fn init(schedulers: usize, managed: usize, unmanaged: usize) -> Arc<ThrProgress> {
    let progress = Arc::new(ThrProgress::new_with_counts(schedulers, managed, unmanaged));
    assert!(
        INTRNL.set(Arc::clone(&progress)).is_ok(),
        "thread progress is initialized once per OS process (erts_thr_progress_init): \
         one runtime per process"
    );
    progress
}

/// Print the current thread-progress value and each managed thread's confirmation.
// Port of erts/emulator/beam/erl_thr_progress.c (erts_thr_progress_dbg_print_state), OTP-29.1.1.
pub fn debug_print_state() {
    let Some(progress) = INTRNL.get() else {
        println!(
            "--- thread progress ---\ncurrent={}\n-----------------------",
            std::process::id()
        );
        return;
    };
    println!("--- thread progress ---\ncurrent={}", std::process::id());
    for (id, slot) in progress.intrnl.confirmations().iter().enumerate() {
        let value = slot.0.load(Ordering::Relaxed);
        if value == VAL_WAITING {
            println!("  id={id}, current=WAITING");
        } else {
            println!("  id={id}, current={value}");
        }
    }
    println!("-----------------------");
}

/// The process-wide `erts_thr_progress_current()` value.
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
    let confirmed = TPD.with_borrow(|tpd| {
        tpd.as_ref()
            .map(|tpd| tpd.0.borrow())
            .filter(|tpd| tpd.is_managed)
            .map(|tpd| tpd.confirmed)
    });
    let value = match confirmed {
        Some(confirmed) => {
            fence(Ordering::SeqCst);
            confirmed
        }
        None => read_mb(&CURRENT),
    };
    current_to_later(value)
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
    MANAGED_OF.with(Cell::get) != 0
}

/// Per thread data (erts `ErtsThrPrgrData`) of a managed, a registered unmanaged, or a
/// temporary thread; the fields past `wakeup_request` are used by managed threads only.
// Port of erts/emulator/beam/erl_thr_progress.h (ErtsThrPrgrData), OTP-29.1.1.
struct ThrPrgrData {
    progress: Arc<ThrProgress>,
    /// The managed or unmanaged id; unused for a temporary tpd (erts `-1`).
    id: usize,
    is_managed: bool,
    is_blocking: u32,
    is_temporary: bool,
    /// `tpd->is_deep_sleeper`: poll threads wake scheduler 1 when entering a wait.
    deep_sleeper: bool,
    leader: bool,
    active: bool,
    confirmed: u64,
    leader_current: u64,
    leader_next: u64,
    chk_next_ix: usize,
    wakeup_request: [u64; WAKEUP_DATA_SIZE],
    /// `leader_state.umrefc_ix.waiting`: the slot this leader waits to drain, `-1` for none.
    leader_umrefc_waiting: i32,
    /// `leader_state.umrefc_ix.current`.
    leader_umrefc_current: usize,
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

    /// The cached progress epoch from the current auxiliary-work pass.
    pub fn current_thr_prgr(&self) -> u64 {
        self.current_thr_prgr
    }
}

thread_local! {
    /// erts `erts_thr_prgr_data_key__`: the tpd of a managed, a registered unmanaged, or a
    /// temporary thread.
    static TPD: RefCell<Option<ManagedThread>> = const { RefCell::new(None) };
    /// The thread progress this thread is a managed thread of, compared by address only
    /// (erts_thr_progress_is_managed_thread).
    static MANAGED_OF: Cell<usize> = const { Cell::new(0) };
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

impl ThrProgress {
    /// The state `erts_thr_progress_init` (erl_thr_progress.c:396, OTP-29.1.1) allocates. The
    /// runtime gets the one of the process through [`init`]; unit tests of the algorithm build
    /// their own.
    #[cfg(test)]
    pub(crate) fn new(managed: usize) -> Self {
        Self::new_with_counts(managed, managed, 0)
    }

    // Port of erl_thr_progress.c (erts_thr_progress_init), OTP-29.1.1.
    fn new_with_counts(schedulers: usize, managed: usize, unmanaged: usize) -> Self {
        Self {
            intrnl: raw::Internal::new(schedulers, managed, unmanaged),
        }
    }

    fn managed_no(&self) -> usize {
        self.intrnl.confirmations().len()
    }

    // Port of erts/emulator/beam/erl_thr_progress.c (wakeup_managed), OTP-29.1.1.
    fn wakeup_managed(&self, id: usize) {
        self.intrnl.wakeup_managed(id);
    }

    // Port of erl_thr_progress.c:276 (wakeup_unmanaged), OTP-29.1.1.
    fn wakeup_unmanaged(&self, id: usize) {
        self.intrnl.wakeup_unmanaged(id);
    }

    // Port of erl_thr_progress.c:361 (block_count_dec), OTP-29.1.1.
    fn block_count_dec(&self) -> bool {
        let misc = self.intrnl.misc();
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
    fn block_count_inc(&self) -> bool {
        let block_count = self.intrnl.misc().block_count.fetch_add(1, MB_WRITE_ORDER) + 1;
        mb_after_write();
        block_count & BC_FLG_NOT_BLOCKING == 0
    }

    // Port of erl_thr_progress.c:1048 (has_reached_wakeup), OTP-29.1.1.
    fn has_reached_wakeup(&self, wakeup: u64) -> bool {
        has_reached_this(CURRENT.load(Ordering::Acquire), wakeup)
    }

    // Port of erl_thr_progress.c:1268 (handle_wakeup_requests), OTP-29.1.1.
    fn handle_wakeup_requests(&self, current: u64) {
        let wix = (current as usize) & (WAKEUP_DATA_SIZE - 1);
        let data = self.intrnl.managed_wakeup(wix);
        let len = data.len.load(Ordering::Relaxed) as usize;
        if len != 0 {
            for id in &data.id[..len] {
                self.wakeup_managed(id.load(Ordering::Relaxed) as usize);
            }
            data.len.store(0, Ordering::Relaxed);
        }
        let data = self.intrnl.unmanaged_wakeup(wix);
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
                            self.wakeup_unmanaged(lix * UNMANAGED_WAKEUP_BM_BITS + lbit);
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
    fn got_sched_wakeups(&self) -> bool {
        fence(Ordering::SeqCst);
        (0..WAKEUP_DATA_SIZE)
            .any(|ix| self.intrnl.managed_wakeup(ix).len.load(Ordering::Relaxed) != 0)
            || (0..WAKEUP_DATA_SIZE)
                .any(|ix| self.intrnl.unmanaged_wakeup(ix).len.load(Ordering::Relaxed) != 0)
    }

    /// Whether the global value has reached `val` (erts erts_thr_progress_has_reached).
    #[cfg(test)]
    fn has_reached(&self, val: u64) -> bool {
        has_reached_value(val)
    }

    /// Current thread progress value for intrusive retired-block lists.
    pub fn current_value(&self) -> u64 {
        current_value()
    }

    /// Progress point two steps beyond the current value, used by erts later operations.
    pub fn later_value(&self) -> u64 {
        later_value()
    }

    /// Whether thread progress has reached a value captured by a retired block.
    pub fn reached(&self, val: u64) -> bool {
        has_reached_this(self.current_value(), val)
    }
}

// Port of erl_thr_progress.c:1308 (block_thread), OTP-29.1.1: callbacks belong to the thread
// (`cbp = &intrnl->managed.callbacks[tpd->id]`).
fn block_thread(tpd: &mut ThrPrgrData) -> u32 {
    if !tpd.is_managed {
        return block_unmanaged_thread(&tpd.progress);
    }
    let progress = Arc::clone(&tpd.progress);
    let cbp = progress.intrnl.managed_callbacks(tpd.id);
    let mut lflgs;
    loop {
        progress.block_count_dec();
        loop {
            cbp.prepare_wait();
            lflgs = progress.intrnl.misc().lflgs.load(Ordering::Relaxed);
            if lflgs & LFLG_BLOCK != 0 {
                cbp.wait();
            } else {
                break;
            }
        }
        if !progress.block_count_inc() {
            break;
        }
    }
    // Port of erl_thr_progress.c:1327 (`erts_code_ix_finalize_wait` in `block_thread`).
    erts_code_ix_finalize_wait();
    cbp.finalize_wait();
    lflgs
}

/// `block_thread` of a thread that is not managed: it has no `managed.callbacks` slot (erts
/// indexes `managed.callbacks[tpd->id]` with the unmanaged or temporary `-1` id there) and is
/// not counted in `block_count`, so it does not touch the count and sleeps on its own tse
/// until the unblock clears `LFLG_BLOCK` and wakes it.
// Port of erl_thr_progress.c:1308 (block_thread) for `!tpd->is_managed`; the waiter link and
// wait loop are those of erl_process_lock.c (enqueue_waiter, wait_for_locks), OTP-29.1.1.
fn block_unmanaged_thread(progress: &ThrProgress) -> u32 {
    let misc = progress.intrnl.misc();
    let tse = ethread::erts_tse_fetch();
    let lflgs = loop {
        tse.uflgs.store(1, Ordering::Relaxed);
        ethread::tse_push(&misc.unmanaged_blockers, tse);
        // The unblocker clears `LFLG_BLOCK` and then takes the list: either it sees this tse
        // or this load sees the flag clear, and the waiter wakes the list itself.
        if misc.lflgs.load(Ordering::SeqCst) & LFLG_BLOCK == 0 {
            wakeup_unmanaged_blockers(progress);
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
fn wakeup_unmanaged_blockers(progress: &ThrProgress) {
    let mut next = ethread::tse_take(&progress.intrnl.misc().unmanaged_blockers);
    while let Some(tse) = next {
        // Read the link first: once woken the waiter may link its tse again.
        next = tse.next();
        tse.uflgs.store(0, Ordering::Release);
        ethread::erts_tse_set(tse);
    }
}

/// `outstanding_blocking_code_barriers` (code_ix.c).
static OUTSTANDING_BLOCKING_CODE_BARRIERS: AtomicI32 = AtomicI32::new(0);

/// Port of erts/emulator/beam/erl_threads.h (`ERTS_THR_INSTRUCTION_BARRIER`), OTP-29.1.1.
pub fn erts_thr_instruction_barrier() {
    raw::instruction_barrier();
}

/// Port of erts/emulator/beam/code_ix.c:642 (`erts_code_ix_finalize_wait`), OTP-29.1.1.
pub fn erts_code_ix_finalize_wait() {
    if OUTSTANDING_BLOCKING_CODE_BARRIERS.load(Ordering::Relaxed) != 0 {
        erts_thr_instruction_barrier();
    }
}

/// Port of erts/emulator/beam/code_ix.c:46 (`outstanding_blocking_code_barriers`).
pub fn outstanding_blocking_code_barriers() -> &'static AtomicI32 {
    &OUTSTANDING_BLOCKING_CODE_BARRIERS
}

// Port of erts/emulator/beam/erl_thr_progress.c (leader_update), OTP-29.1.1.
fn leader_update(tpd: &mut ThrPrgrData) -> bool {
    if !tpd.leader {
        // Probably need to block...
        block_thread(tpd);
        return tpd.leader;
    }
    let progress = &*tpd.progress;
    let misc = progress.intrnl.misc();
    let thr = progress.intrnl.confirmations();
    let my_ix = tpd.id;
    if tpd.leader_current == VAL_WAITING {
        // Took over as leader from another thread.
        tpd.leader_current = CURRENT.load(Ordering::Relaxed);
        tpd.leader_next = next_val(tpd.leader_current);
        tpd.chk_next_ix = misc.chk_next_ix as usize;
        tpd.leader_umrefc_waiting = misc.umrefc_waiting.load(Ordering::Relaxed);
        tpd.leader_umrefc_current = misc.umrefc_current.load(Ordering::Relaxed) as usize;
        if tpd.confirmed == tpd.leader_current {
            let val = next_val(tpd.leader_current);
            tpd.confirmed = val;
            set_mb(&thr[my_ix].0, val);
        }
    }
    let next = tpd.leader_next;
    let no_managed = thr.len();
    let mut caught_up = true;
    for (ix, slot) in thr.iter().enumerate().skip(tpd.chk_next_ix) {
        if ix == my_ix {
            continue;
        }
        let tmp = slot.0.load(Ordering::Relaxed);
        if tmp != next && tmp != VAL_WAITING {
            tpd.chk_next_ix = ix;
            caught_up = false;
            break;
        }
    }
    // Check unmanaged threads.
    let mut waiting_unmanaged = caught_up && tpd.leader_umrefc_waiting != -1;
    let umrefc_ix = if waiting_unmanaged {
        tpd.leader_umrefc_waiting as usize
    } else {
        tpd.leader_umrefc_current
    };
    if caught_up && progress.intrnl.umrefc(umrefc_ix).load(Ordering::Relaxed) != 0 {
        if waiting_unmanaged {
            caught_up = false;
        } else {
            let new_umrefc_ix = (umrefc_ix + 1) & 1;
            tpd.leader_umrefc_waiting = umrefc_ix as i32;
            tpd.chk_next_ix = no_managed;
            misc.umrefc_current
                .store(new_umrefc_ix as u32, Ordering::Relaxed);
            tpd.leader_umrefc_current = new_umrefc_ix;
            fence(Ordering::SeqCst);
            waiting_unmanaged = true;
            if progress.intrnl.umrefc(umrefc_ix).load(Ordering::Relaxed) != 0 {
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
        tpd.confirmed = next;
        tpd.leader_next = next;
        tpd.leader_current = current;
        progress.handle_wakeup_requests(current);
        if waiting_unmanaged {
            waiting_unmanaged = false;
            tpd.leader_umrefc_waiting = -1;
            misc.lflgs.fetch_and(!LFLG_WAITING_UM, Ordering::Relaxed);
        }
        tpd.chk_next_ix = 0;
    }
    if tpd.active {
        if misc.lflgs.load(Ordering::Relaxed) & LFLG_BLOCK != 0 {
            block_thread(tpd);
        }
    } else {
        tpd.leader = false;
        tpd.leader_current = VAL_WAITING;
        misc.umrefc_waiting
            .store(tpd.leader_umrefc_waiting, Ordering::Relaxed);
        let mut set_flags = LFLG_NO_LEADER;
        if waiting_unmanaged {
            set_flags |= LFLG_WAITING_UM;
        }
        let lflgs = misc.lflgs.fetch_or(set_flags, Ordering::Release) | set_flags;
        if lflgs & LFLG_BLOCK != 0 {
            block_thread(tpd);
        }
        if waiting_unmanaged {
            // Need to check umrefc again.
            fence(Ordering::SeqCst);
            let progress = &*tpd.progress;
            if progress.intrnl.umrefc(umrefc_ix).load(Ordering::Relaxed) == 0
                && progress.got_sched_wakeups()
            {
                // Someone needs to make progress.
                progress.wakeup_managed(tpd.id);
            }
        }
    }
    tpd.leader
}

// Port of erl_thr_progress.c:821 (update), OTP-29.1.1.
fn update(tpd: &mut ThrPrgrData) -> bool {
    if tpd.leader {
        return true;
    }
    let progress = &tpd.progress;
    let val = CURRENT.load(Ordering::Acquire);
    if tpd.confirmed == val {
        let val = next_val(val);
        tpd.confirmed = val;
        set_mb(&progress.intrnl.confirmations()[tpd.id].0, val);
    }
    let misc = progress.intrnl.misc();
    let lflgs = misc.lflgs.load(Ordering::Relaxed);
    // Need to block in leader_update().
    let mut res = lflgs & LFLG_BLOCK != 0;
    if lflgs & LFLG_NO_LEADER != 0 && (tpd.active || lflgs & LFLG_ACTIVE_MASK == 0) {
        // Try to take over leadership.
        let old = misc.lflgs.fetch_and(!LFLG_NO_LEADER, Ordering::Acquire);
        if old & LFLG_NO_LEADER != 0 {
            tpd.leader = true;
        }
    }
    res |= tpd.leader;
    res
}

// Port of erl_thr_progress.c:884 (erts_thr_progress_prepare_wait), OTP-29.1.1.
fn prepare_wait(tpd: &mut ThrPrgrData) {
    let progress = Arc::clone(&tpd.progress);
    progress.block_count_dec();
    tpd.confirmed = VAL_WAITING;
    set_mb(&progress.intrnl.confirmations()[tpd.id].0, VAL_WAITING);
    let lflgs = progress.intrnl.misc().lflgs.load(Ordering::Relaxed);
    if lflgs & (LFLG_NO_LEADER | LFLG_WAITING_UM | LFLG_ACTIVE_MASK) == LFLG_NO_LEADER
        && progress.got_sched_wakeups()
    {
        // Someone needs to make progress.
        progress.wakeup_managed(if tpd.deep_sleeper { 1 } else { tpd.id });
    }
}

// Port of erl_thr_progress.c:913 (erts_thr_progress_finalize_wait), OTP-29.1.1.
fn finalize_wait(tpd: &mut ThrPrgrData) {
    let progress = Arc::clone(&tpd.progress);
    // Not allowed to continue until this thread's progress is past global current.
    let mut current = CURRENT.load(Ordering::Acquire);
    let mut val = current;
    loop {
        val = next_val(val);
        tpd.confirmed = val;
        set_mb(&progress.intrnl.confirmations()[tpd.id].0, val);
        val = CURRENT.load(Ordering::Acquire);
        if current == val {
            break;
        }
        current = val;
    }
    if progress.block_count_inc() {
        block_thread(tpd);
    } else {
        erts_code_ix_finalize_wait();
    }
    if update(tpd) {
        leader_update(tpd);
    }
}

// Port of erl_thr_progress.c:952 (erts_thr_progress_active), OTP-29.1.1.
fn set_active(tpd: &mut ThrPrgrData, on: bool) {
    if on {
        tpd.active = true;
        tpd.progress
            .intrnl
            .misc()
            .lflgs
            .fetch_add(1, Ordering::Relaxed);
    } else {
        tpd.active = false;
        tpd.progress
            .intrnl
            .misc()
            .lflgs
            .fetch_sub(1, Ordering::Relaxed);
        if update(tpd) {
            leader_update(tpd);
        }
    }
}

// Port of erl_thr_progress.c:1093 (request_wakeup_managed), OTP-29.1.1.
fn request_wakeup_managed(tpd: &mut ThrPrgrData, mut value: u64) {
    let progress = Arc::clone(&tpd.progress);
    if progress.has_reached_wakeup(value) {
        progress.wakeup_managed(tpd.id);
        return;
    }
    let mut wix = (value as usize) & (WAKEUP_DATA_SIZE - 1);
    if tpd.wakeup_request[wix] == value {
        // Already got a request registered.
        return;
    }
    if tpd.confirmed == value {
        // Already confirmed: request a later value so progress cannot reach the
        // requested one while the request is written.
        value = next_val(value);
        wix = (value as usize) & (WAKEUP_DATA_SIZE - 1);
        if tpd.wakeup_request[wix] == value {
            return;
        }
    }
    tpd.wakeup_request[wix] = value;
    let data = progress.intrnl.managed_wakeup(wix);
    let ix = data.len.fetch_add(1, Ordering::Relaxed) as usize;
    assert!(
        ix < progress.managed_no(),
        "too many thread progress wakeup requests"
    );
    data.id[ix].store(tpd.id as u32, Ordering::Relaxed);
}

// Port of erl_thr_progress.c:1172 (request_wakeup_unmanaged), OTP-29.1.1.
fn request_wakeup_unmanaged(tpd: &mut ThrPrgrData, value: u64) {
    let progress = Arc::clone(&tpd.progress);
    if progress.has_reached_wakeup(value) {
        progress.wakeup_unmanaged(tpd.id);
        return;
    }
    let wix = (value as usize) & (WAKEUP_DATA_SIZE - 1);
    if tpd.wakeup_request[wix] == value {
        return;
    }
    let data = progress.intrnl.unmanaged_wakeup(wix);
    let low_ix = tpd.id >> 5;
    let low_bit = tpd.id & 0x1f;
    let high_ix = low_ix >> 5;
    let high_bit = low_ix & 0x1f;
    data.low[low_ix].fetch_or(1 << low_bit, Ordering::Relaxed);
    data.high[high_ix].fetch_or(1 << high_bit, Ordering::Relaxed);
    data.len.fetch_add(1, MB_WRITE_ORDER);
    mb_after_write();
    if has_reached_value(value) {
        progress.wakeup_unmanaged(tpd.id);
    } else {
        tpd.wakeup_request[wix] = value;
    }
}

/// Wake the calling registered thread through its callbacks once thread progress reaches
/// `value`.
// Port of erts/emulator/beam/erl_thr_progress.c:1214 (erts_thr_progress_wakeup), OTP-29.1.1.
pub fn erts_thr_progress_wakeup(value: u64) {
    with_tpd(|tpd| {
        let tpd = tpd.expect("erts_thr_progress_wakeup on a registered thread");
        debug_assert!(!tpd.is_temporary);
        if tpd.is_managed {
            request_wakeup_managed(tpd, value);
        } else {
            request_wakeup_unmanaged(tpd, value);
        }
    });
}

// Port of erl_thr_progress.c:1337 (thr_progress_block), OTP-29.1.1.
fn thr_progress_block(tpd: &mut ThrPrgrData, wait: bool) -> u32 {
    let progress = Arc::clone(&tpd.progress);
    let misc = progress.intrnl.misc();
    tpd.is_blocking += 1;
    if tpd.is_blocking > 1 {
        return 0;
    }
    while misc.lflgs.fetch_or(LFLG_BLOCK, Ordering::Relaxed) & LFLG_BLOCK != 0 {
        block_thread(tpd);
    }
    debug_assert!(raw::blocker_event_load(&misc.blocker_event).is_none());
    let event = wait.then(|| {
        let event = ethread::erts_tse_fetch();
        ethread::erts_tse_reset(event);
        raw::blocker_event_store(&misc.blocker_event, event);
        event
    });
    if tpd.is_managed {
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
fn thr_progress_unblock(tpd: &mut ThrPrgrData) {
    debug_assert!(tpd.is_blocking != 0);
    tpd.is_blocking -= 1;
    if tpd.is_blocking != 0 {
        return;
    }
    let progress = Arc::clone(&tpd.progress);
    let misc = progress.intrnl.misc();
    let size = progress.managed_no();
    let mut wakeup = true;
    let (mut id, break_id) = if !tpd.is_managed {
        let id = if tpd.is_temporary { 0 } else { tpd.id % size };
        (id, id)
    } else {
        let break_id = tpd.id;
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
    wakeup_unmanaged_blockers(&progress);
    if wakeup {
        loop {
            if progress.intrnl.confirmations()[id]
                .0
                .load(Ordering::Relaxed)
                != VAL_WAITING
            {
                progress.wakeup_managed(id);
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
    return_tmp_thr_prgr_data(tpd);
    ethread::erts_tse_return(event);
}

/// `perhaps_thr_prgr_data(NULL)`: the tpd in `erts_thr_prgr_data_key__`, if any.
// Port of erl_thr_progress.c:290 (perhaps_thr_prgr_data), OTP-29.1.1.
fn perhaps_thr_prgr_data() -> Option<ManagedThread> {
    TPD.with(|tpd| tpd.borrow().clone())
}

/// `tmp_thr_prgr_data(NULL)`: the calling thread's tpd, or a temporary one set in the key.
// Port of erl_thr_progress.c:307,320 (init_tmp_thr_prgr_data, tmp_thr_prgr_data), OTP-29.1.1.
fn tmp_thr_prgr_data(progress: &Arc<ThrProgress>) -> ManagedThread {
    if let Some(tpd) = perhaps_thr_prgr_data() {
        return tpd;
    }
    let tpd = ManagedThread(std::rc::Rc::new(RefCell::new(ThrPrgrData::new(
        Arc::clone(progress),
        usize::MAX,
        false,
        0,
        true,
    ))));
    TPD.with(|key| *key.borrow_mut() = Some(tpd.clone()));
    tpd
}

/// Clear a temporary tpd from `erts_thr_prgr_data_key__`; it is freed with its last handle.
// Port of erl_thr_progress.c:347 (return_tmp_thr_prgr_data), OTP-29.1.1.
fn return_tmp_thr_prgr_data(tpd: &ThrPrgrData) {
    if tpd.is_temporary {
        TPD.with(|key| key.borrow_mut().take());
    }
}

fn with_tpd<R>(body: impl FnOnce(Option<&mut ThrPrgrData>) -> R) -> R {
    let Some(tpd) = perhaps_thr_prgr_data() else {
        return body(None);
    };
    body(Some(&mut tpd.0.borrow_mut()))
}

/// [`with_tpd`] for code that runs on managed threads only: other threads see `None`.
fn with_managed_tpd<R>(body: impl FnOnce(Option<&mut ThrPrgrData>) -> R) -> R {
    with_tpd(|tpd| body(tpd.filter(|tpd| tpd.is_managed)))
}

impl ThrPrgrData {
    /// A tpd as `erts_thr_progress_register_{managed,unmanaged}_thread` and
    /// `init_tmp_thr_prgr_data` initialize it (erl_thr_progress.c, OTP-29.1.1).
    fn new(
        progress: Arc<ThrProgress>,
        id: usize,
        is_managed: bool,
        is_blocking: u32,
        is_temporary: bool,
    ) -> Self {
        Self {
            progress,
            id,
            is_managed,
            is_blocking,
            is_temporary,
            deep_sleeper: false,
            leader: false,
            active: true,
            confirmed: 0,
            leader_current: VAL_WAITING,
            leader_next: 0,
            chk_next_ix: 0,
            // erl_thr_progress.c (init_wakeup_request_array): no slot matches its index.
            wakeup_request: std::array::from_fn(|ix| (ix as u64).wrapping_sub(1)),
            leader_umrefc_waiting: -1,
            leader_umrefc_current: 0,
        }
    }
}

/// The thread progress data of a managed thread, shared by its thread-specific key and the
/// scheduler that owns it.
///
/// Port of erts/emulator/beam/erl_thr_progress.h:171-175 (erts_thr_prgr_data: a scheduler
/// reads `esdp->thr_progress_data`, other code the thread-specific key), OTP-29.1.1.
#[derive(Clone)]
pub struct ManagedThread(std::rc::Rc<RefCell<ThrPrgrData>>);

impl ManagedThread {
    /// Confirm progress and report whether this thread must lead or enter a block.
    // Port of erts/emulator/beam/erl_thr_progress.c (erts_thr_progress_update), OTP-29.1.1.
    #[inline]
    pub fn update(&self) -> bool {
        update(&mut self.0.borrow_mut())
    }

    /// Advance global progress or honor a pending thread-progress block.
    // Port of erts/emulator/beam/erl_thr_progress.c (erts_thr_progress_leader_update), OTP-29.1.1.
    #[inline]
    pub fn leader_update(&self) -> bool {
        leader_update(&mut self.0.borrow_mut())
    }
}

/// Update progress from a managed thread without a scheduler run queue.
// Port of erl_trace.c (sys_msg_dispatcher_func -> erts_thr_progress_update,
// erts_thr_progress_leader_update), OTP-29.1.1.
pub fn erts_thr_progress_update() {
    with_managed_tpd(|tpd| {
        let tpd = tpd.expect("registered managed thread");
        if update(tpd) {
            leader_update(tpd);
        }
    });
}

/// Set the calling managed thread's active state.
// Port of erl_thr_progress.c:952 (erts_thr_progress_active), OTP-29.1.1.
pub fn erts_thr_progress_active(active: bool) {
    with_managed_tpd(|tpd| {
        let tpd = tpd.expect("registered managed thread");
        debug_assert_ne!(tpd.active, active);
        set_active(tpd, active);
    });
}

/// Mark the calling managed thread as waiting for thread progress.
// Port of erl_thr_progress.c:884 (erts_thr_progress_prepare_wait), OTP-29.1.1.
pub fn erts_thr_progress_prepare_wait() {
    with_managed_tpd(|tpd| prepare_wait(tpd.expect("registered managed thread")));
}

/// Finalize the calling managed thread's wait for thread progress.
// Port of erl_thr_progress.c:913 (erts_thr_progress_finalize_wait), OTP-29.1.1.
pub fn erts_thr_progress_finalize_wait() {
    with_managed_tpd(|tpd| finalize_wait(tpd.expect("registered managed thread")));
}

/// The calling thread's registration with the runtime's thread-progress domain.
pub struct UnmanagedRegistration {
    progress: Arc<ThrProgress>,
    id: usize,
    _same_thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

/// Hold the current progress point while looking up unreferenced data, as
/// `erts_thr_progress_unmanaged_delay()` does on managed and unmanaged threads.
// Port of erts/emulator/beam/erl_thr_progress.h (erts_thr_progress_unmanaged_delay),
// OTP-29.1.1: a managed thread returns ERTS_THR_PRGR_DHANDLE_MANAGED without touching the
// shared state; only an unmanaged thread reaches `intrnl`.
#[inline]
pub fn erts_thr_progress_unmanaged_delay() -> UnmanagedDelay<'static> {
    if is_managed_thread() {
        return UnmanagedDelay {
            progress: None,
            handle: Some(DelayHandle::Managed),
        };
    }
    let progress = INTRNL.get().expect("thread progress initialized");
    // erl_thr_progress.c (erts_thr_progress_unmanaged_delay__) also accepts foreign threads.
    UnmanagedDelay::new(progress)
}

impl Drop for UnmanagedRegistration {
    fn drop(&mut self) {
        self.progress.intrnl.clear_unmanaged_callback_arg(self.id);
        TPD.with(|tpd| {
            let mut tpd = tpd.borrow_mut();
            if tpd.as_ref().is_some_and(|tpd| {
                let tpd = tpd.0.borrow();
                !tpd.is_managed && !tpd.is_temporary && tpd.id == self.id
            }) {
                tpd.take();
            }
        });
    }
}

/// Drop the calling test thread's registration (a scheduler never ends its loop).
#[cfg(test)]
pub fn unregister_managed_thread() {
    MANAGED_OF.with(|of| of.set(0));
    TPD.with(|tpd| tpd.borrow_mut().take());
}

/// Whether the calling thread is a managed thread of `progress`
/// (erts_thr_progress_is_managed_thread).
pub fn is_managed_thread_of(progress: &ThrProgress) -> bool {
    MANAGED_OF.with(Cell::get) == std::ptr::from_ref(progress) as usize
}

/// Delay thread progress while an unmanaged thread looks at memory a later operation may free;
/// a managed thread needs no delay.
///
/// Port of erts/emulator/beam/erl_thr_progress.c (erts_thr_progress_unmanaged_delay__) and
/// erl_thr_progress.h (erts_thr_progress_unmanaged_delay), OTP-29.1.1.
pub fn unmanaged_delay(progress: &ThrProgress) -> DelayHandle {
    if is_managed_thread_of(progress) {
        return DelayHandle::Managed;
    }
    let misc = progress.intrnl.misc();
    let mut umrefc_ix = misc.umrefc_current.load(Ordering::Acquire) as usize;
    loop {
        progress
            .intrnl
            .umrefc(umrefc_ix)
            .fetch_add(1, Ordering::Acquire);
        let tmp_ix = misc.umrefc_current.load(Ordering::Acquire) as usize;
        if tmp_ix == umrefc_ix {
            break;
        }
        unmanaged_continue_ix(progress, umrefc_ix);
        umrefc_ix = tmp_ix;
    }
    DelayHandle::Unmanaged(umrefc_ix)
}

/// End a [`unmanaged_delay`].
///
/// Port of erts/emulator/beam/erl_thr_progress.c (unmanaged_continue), OTP-29.1.1.
pub fn unmanaged_continue(progress: &ThrProgress, handle: DelayHandle) {
    if let DelayHandle::Unmanaged(umrefc_ix) = handle {
        unmanaged_continue_ix(progress, umrefc_ix);
    }
}

fn unmanaged_continue_ix(progress: &ThrProgress, umrefc_ix: usize) {
    let refc = progress
        .intrnl
        .umrefc(umrefc_ix)
        .fetch_sub(1, Ordering::Release)
        - 1;
    if refc == 0 {
        fence(Ordering::Acquire);
        let lflgs = progress.intrnl.misc().lflgs.load(Ordering::Relaxed);
        if lflgs & (LFLG_NO_LEADER | LFLG_WAITING_UM | LFLG_ACTIVE_MASK)
            == (LFLG_NO_LEADER | LFLG_WAITING_UM)
            && progress.got_sched_wakeups()
        {
            // Others are waiting for us.
            progress.wakeup_managed(1);
        }
    }
}

/// A held [`unmanaged_delay`] that its holder ends with [`UnmanagedDelay::continue_`] (erts
/// `erts_thr_progress_unmanaged_continue(dhndl)`), or when it drops.
pub struct UnmanagedDelay<'a> {
    /// The domain an unmanaged delay holds a reference count in; a managed delay has none.
    progress: Option<&'a ThrProgress>,
    handle: Option<DelayHandle>,
}

impl<'a> UnmanagedDelay<'a> {
    /// `erts_thr_progress_unmanaged_delay()`.
    pub fn new(progress: &'a ThrProgress) -> Self {
        Self {
            progress: Some(progress),
            handle: Some(unmanaged_delay(progress)),
        }
    }

    /// Whether this delay returned `ERTS_THR_PRGR_DHANDLE_MANAGED`.
    pub fn is_managed(&self) -> bool {
        matches!(self.handle, Some(DelayHandle::Managed))
    }

    /// `erts_thr_progress_unmanaged_continue(dhndl)`.
    pub fn continue_(mut self) {
        self.end();
    }

    fn end(&mut self) {
        if let Some(handle) = self.handle.take()
            && let Some(progress) = self.progress
        {
            unmanaged_continue(progress, handle);
        }
    }
}

impl Drop for UnmanagedDelay<'_> {
    fn drop(&mut self) {
        self.end();
    }
}

/// Confirm progress and perform the leader update at a point with no run queue lock held.
// Port of erts/emulator/beam/erl_process.c (scheduler_wait, suspend_scheduler, aux_thread),
// OTP-29.1.1.
pub fn scheduler_progress(managed: &ManagedThread) {
    let tpd = &mut *managed.0.borrow_mut();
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
        LATER_CLEANUP_OP_THRESHOLD,
        has_reached_this,
        aux_work,
        SSI_AUX_WORK_THR_PRGR_LATER_OP,
    )
}

/// Before a managed thread sleeps: it stops counting as active and waits.
// Port of erl_process.c:3576-3579 (scheduler_wait: erts_thr_progress_active(0) and
// erts_thr_progress_prepare_wait), OTP-29.1.1.
pub fn scheduler_prepare_wait() {
    with_managed_tpd(|tpd| {
        if let Some(tpd) = tpd {
            if tpd.active {
                set_active(tpd, false);
            }
            prepare_wait(tpd);
        }
    });
}

/// After a managed thread woke up.
// Port of erl_process.c:3611,3660 (scheduler_wait: erts_thr_progress_finalize_wait and
// erts_thr_progress_active(1)), OTP-29.1.1.
pub fn scheduler_finalize_wait() {
    with_managed_tpd(|tpd| {
        if let Some(tpd) = tpd {
            finalize_wait(tpd);
            if !tpd.active {
                set_active(tpd, true);
            }
        }
    });
}

/// Block thread progress: return once every other managed thread is waiting or blocked.
// Port of erl_thr_progress.c:1386 (erts_thr_progress_block), OTP-29.1.1.
pub fn block(progress: &Arc<ThrProgress>) {
    let tpd = tmp_thr_prgr_data(progress);
    let mut tpd = tpd.0.borrow_mut();
    debug_assert!(Arc::ptr_eq(&tpd.progress, progress));
    thr_progress_block(&mut tpd, true);
}

/// Release a [`block`].
// Port of erl_thr_progress.c:1441 (erts_thr_progress_unblock), OTP-29.1.1.
pub fn unblock(progress: &Arc<ThrProgress>) {
    let tpd = perhaps_thr_prgr_data().expect("erts_thr_progress_unblock after a block");
    let mut tpd = tpd.0.borrow_mut();
    debug_assert!(Arc::ptr_eq(&tpd.progress, progress));
    thr_progress_unblock(&mut tpd);
}

/// Block thread progress from a runtime thread using the process-wide progress state.
// Port of erl_thr_progress.c (erts_thr_progress_block), OTP-29.1.1.
pub fn erts_thr_progress_block() {
    block(INTRNL.get().expect("thread progress initialized"));
}

/// Release a process-wide [`erts_thr_progress_block`].
// Port of erl_thr_progress.c (erts_thr_progress_unblock), OTP-29.1.1.
pub fn erts_thr_progress_unblock() {
    unblock(INTRNL.get().expect("thread progress initialized"));
}

/// Whether the calling managed thread has blocked process-wide thread progress.
// Port of erts/emulator/beam/erl_thr_progress.c:1495 (erts_thr_progress_is_blocking), OTP-29.1.1.
pub fn erts_thr_progress_is_blocking() -> bool {
    with_tpd(|tpd| tpd.is_some_and(|tpd| tpd.is_blocking != 0))
}

// Port of erts/emulator/beam/erl_process.c (haw_chk_later_cleanup_op_wakeup), OTP-29.1.1.
fn haw_chk_later_cleanup_op_wakeup(awdp: &mut AuxWorkLater, val: u64) {
    if !awdp.later_op.is_empty() && cmp(val, awdp.later_op.thr_prgr) != std::cmp::Ordering::Less {
        awdp.later_op.size = LATER_CLEANUP_OP_THRESHOLD;
    }
}

// Port of erts/emulator/beam/erl_process.c (haw_thr_prgr_wakeup), OTP-29.1.1.
fn haw_thr_prgr_wakeup(tpd: &mut ThrPrgrData, awdp: &mut AuxWorkLater, val: u64) {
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
pub fn haw_thr_prgr_soft_wakeup(awdp: &mut AuxWorkLater, managed: &ManagedThread, value: u64) {
    if cmp(value, awdp.latest_wakeup) == std::cmp::Ordering::Greater {
        awdp.latest_wakeup = value;
        haw_chk_later_cleanup_op_wakeup(awdp, value);
        request_wakeup_managed(&mut managed.0.borrow_mut(), value);
    }
}

// Port of erts/emulator/beam/erl_process.c (haw_thr_prgr_later_cleanup_op_wakeup), OTP-29.1.1:
// cleanup operations ask for a wakeup only once their bytes passed the threshold; until then
// they run when the thread passes its progress points anyway.
fn haw_thr_prgr_later_cleanup_op_wakeup(
    tpd: &mut ThrPrgrData,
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
            awdp.later_op.size = LATER_CLEANUP_OP_THRESHOLD;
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
    raw::aux_work_later_current(awdp, current_value())
}

/// Port of erts/emulator/beam/erl_process.c:1720 (`haw_thr_prgr_current_check_progress`).
pub fn haw_thr_prgr_current_check_progress(cached: u64) -> bool {
    cached != VAL_WAITING && cached != current_value()
}

// Port of erl_process.c:2324 (`enqueue_later_op`), OTP-29.1.1: link `lop` into the calling
// normal scheduler's later-op list for `erts_thr_progress_later(esdp)`. `set_aux_work` is
// `set_aux_work_flags_wakeup_nob(esdp->ssi, ERTS_SSI_AUX_WORK_THR_PRGR_LATER_OP)`, whose sleep
// info lives above this crate. Returns `later` for the caller's wakeup.
pub fn enqueue_later_op(
    awdp: &mut AuxWorkLater,
    set_aux_work: impl FnOnce(),
    later_func: fn(*mut ()),
    later_data: *mut (),
    lop: *mut ErtsThrPrgrLaterOp,
) -> u64 {
    // erts: `ASSERT(esdp && !ERTS_SCHEDULER_IS_DIRTY(esdp))`; only a managed thread has data.
    let confirmed = with_managed_tpd(|tpd| {
        tpd.expect("enqueue_later_op on a normal scheduler")
            .confirmed
    });
    // erts_thr_progress_later: read confirmed, then a full barrier, then current_to_later.
    let later = current_to_later(confirmed);
    fence(Ordering::SeqCst);
    raw::enqueue(&mut awdp.later_op.list, later, later_func, later_data, lop);
    set_aux_work();
    later
}

/// `haw_thr_prgr_wakeup(awdp, val)` of the calling normal scheduler.
// Port of erts/emulator/beam/erl_process.c (haw_thr_prgr_wakeup), OTP-29.1.1.
pub fn erts_haw_thr_prgr_wakeup(awdp: &mut AuxWorkLater, val: u64) {
    with_managed_tpd(|tpd| haw_thr_prgr_wakeup(tpd.expect("managed thread"), awdp, val));
}

/// `haw_thr_prgr_later_cleanup_op_wakeup(awdp, val, size)` of the calling normal scheduler.
// Port of erts/emulator/beam/erl_process.c (haw_thr_prgr_later_cleanup_op_wakeup), OTP-29.1.1.
pub fn erts_haw_thr_prgr_later_cleanup_op_wakeup(awdp: &mut AuxWorkLater, val: u64, size: usize) {
    with_managed_tpd(|tpd| {
        haw_thr_prgr_later_cleanup_op_wakeup(tpd.expect("managed thread"), awdp, val, size);
    });
}

/// Whether `val` was reached (used by tests).
#[cfg(test)]
fn reached(progress: &ThrProgress, val: u64) -> bool {
    progress.has_reached(val)
}

/// The next thread-progress value for work scheduled by the calling managed thread. It asks for
/// no wakeup: the caller does that (`haw_thr_prgr_soft_wakeup`).
// Port of erts/emulator/beam/erl_thr_progress.h:245 (erts_thr_progress_later), OTP-29.1.1.
pub fn erts_thr_progress_later(managed: &ManagedThread) -> u64 {
    let confirmed = managed.0.borrow().confirmed;
    fence(Ordering::SeqCst);
    current_to_later(confirmed)
}

/// Run a blocking wait without holding back thread progress: a waiting managed thread
/// counts as waiting, so a thread blocking progress never waits for it.
///
/// Port of erts/emulator/beam/erl_thr_progress.c:884 (erts_thr_progress_prepare_wait) and
/// :913 (erts_thr_progress_finalize_wait), OTP-29.1.1; the caller must not hold locks that
/// a thread blocking progress needs.
pub fn thread_progress_wait<R>(wait: impl FnOnce() -> R) -> R {
    debug_assert!(
        MANAGED_OF.with(Cell::get) == 0 || LOOKUP_DEPTH.with(Cell::get) == 0,
        "a managed thread waits inside a process lookup that holds no reference"
    );
    // Port of erts/emulator/beam/erl_process.c:3576-3579,3611,3660 (scheduler_wait): a thread
    // that sleeps first stops counting as active, so the leader election sees no active
    // thread and a waking thread is not missed, then prepares to wait. Skipping the
    // deactivation leaves ERTS_THR_PRGR_LFLG_ACTIVE_MASK set, nobody becomes the leader,
    // and a later operation queued by a thread that went idle never runs.
    let managed = with_managed_tpd(|tpd| {
        tpd.map(|tpd| {
            let was_active = tpd.active;
            if was_active {
                set_active(tpd, false);
            }
            prepare_wait(tpd);
            was_active
        })
    });
    let result = wait();
    if let Some(was_active) = managed {
        with_managed_tpd(|tpd| {
            if let Some(tpd) = tpd {
                finalize_wait(tpd);
                if was_active && !tpd.active {
                    set_active(tpd, true);
                }
            }
        });
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use raw::test_registrations::{register_event, register_probe, register_unmanaged_probe};
    use std::sync::atomic::AtomicBool;

    fn register_managed_thread(progress: &Arc<ThrProgress>, id: usize) -> ManagedThread {
        register_event(progress, Some(id), false)
    }

    pub(super) struct Probe {
        pub(super) event: EthrEvent,
        pub(super) waiting: std::sync::mpsc::Sender<()>,
    }

    pub(super) static UNREGISTERED_WAKEUP: AtomicBool = AtomicBool::new(false);

    #[test]
    fn managed_thread_registration_waits_for_all_callbacks() {
        let progress = progress(2);
        let (waiting, wait) = std::sync::mpsc::channel();
        let probe = Box::leak(Box::new(Probe {
            event: EthrEvent::new(),
            waiting,
        }));
        std::thread::scope(|scope| {
            let progress_ref = &progress;
            let first = scope.spawn(move || {
                let managed = register_probe(progress_ref, probe, Some(1), false);
                assert!(managed.0.borrow().deep_sleeper);
                unregister_managed_thread();
            });
            wait.recv().unwrap();
            let early_registration = first.is_finished();
            register_managed_thread(&progress, 0);
            unregister_managed_thread();
            assert!(!early_registration);
            first.join().unwrap();
        });
    }

    #[test]
    fn thr_progress_preferred_wakeup_is_assigned_once() {
        let progress = Arc::new(ThrProgress::new_with_counts(1, 3, 0));
        erts_thr_progress_pre_init();
        let (waiting, wait) = std::sync::mpsc::channel();
        let probe = Box::leak(Box::new(Probe {
            event: EthrEvent::new(),
            waiting,
        }));
        std::thread::scope(|scope| {
            let progress = &progress;
            let preferred = scope.spawn(move || {
                let managed = register_probe(progress, probe, None, true);
                similar_asserts::assert_eq!(managed.0.borrow().id, 0);
                unregister_managed_thread();
            });
            wait.recv().unwrap();
            scope.spawn(move || {
                let managed = register_event(progress, None, true);
                similar_asserts::assert_eq!(managed.0.borrow().id, 2);
                unregister_managed_thread();
            });
            register_managed_thread(progress, 1);
            unregister_managed_thread();
            preferred.join().unwrap();
        });
    }

    fn progress(managed: usize) -> Arc<ThrProgress> {
        erts_thr_progress_pre_init();
        Arc::new(ThrProgress::new(managed))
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
        let progress = progress(1);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let managed = register_managed_thread(&progress, 0);
                managed.0.borrow_mut().confirmed = 40;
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
        progress: &ThrProgress,
        awdp: &mut AuxWorkLater,
        aux_work: &AtomicU32,
        later_func: fn(*mut ()),
        later_data: *mut (),
        lop: &mut ErtsThrPrgrLaterOp,
    ) -> u64 {
        assert!(with_tpd(|tpd| tpd.is_some_and(|tpd| std::ptr::eq(
            Arc::as_ptr(&tpd.progress),
            progress
        ))));
        enqueue_later_op(
            awdp,
            || {
                aux_work.fetch_or(SSI_AUX_WORK_THR_PRGR_LATER_OP, Ordering::Relaxed);
            },
            later_func,
            later_data,
            lop,
        )
    }

    fn schedule_later_op(
        progress: &ThrProgress,
        awdp: &mut AuxWorkLater,
        aux_work: &AtomicU32,
        later_func: fn(*mut ()),
        later_data: *mut (),
        lop: &mut ErtsThrPrgrLaterOp,
    ) {
        let later = enqueue_on(progress, awdp, aux_work, later_func, later_data, lop);
        erts_haw_thr_prgr_wakeup(awdp, later);
    }

    fn schedule_later_cleanup_op(
        progress: &ThrProgress,
        awdp: &mut AuxWorkLater,
        aux_work: &AtomicU32,
        later_func: fn(*mut ()),
        later_data: *mut (),
        lop: &mut ErtsThrPrgrLaterOp,
        size: usize,
    ) {
        let later = enqueue_on(progress, awdp, aux_work, later_func, later_data, lop);
        erts_haw_thr_prgr_later_cleanup_op_wakeup(awdp, later, size);
    }

    fn schedule_flag(progress: &ThrProgress, awdp: &mut AuxWorkLater, op: &mut FlagOp) {
        schedule_later_op(
            progress,
            awdp,
            &AUX_WORK_FLAGS,
            set_flag,
            std::ptr::from_mut(op).cast(),
            &mut op.later_op,
        );
    }

    fn schedule_cleanup(
        progress: &ThrProgress,
        awdp: &mut AuxWorkLater,
        node: &mut ErtsThrPrgrLaterOp,
        size: usize,
    ) {
        schedule_later_cleanup_op(
            progress,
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
        let progress = progress(1);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let managed = register_managed_thread(&progress, 0);
                let mut awdp = AuxWorkLater::new();
                let mut op = FlagOp {
                    later_op: ErtsThrPrgrLaterOp::new(),
                    flag: Arc::new(AtomicBool::new(false)),
                };
                schedule_flag(&progress, &mut awdp, &mut op);
                for _ in 0..8 {
                    scheduler_progress(&managed);
                }
                drain(&mut awdp, current_value());
                similar_asserts::assert_eq!(op.flag.load(Ordering::SeqCst), true);
                assert!(reached(&progress, 2));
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
        let progress = progress(1);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let managed = register_managed_thread(&progress, 0);
                let mut awdp = AuxWorkLater::new();
                let mut op = FlagOp {
                    later_op: ErtsThrPrgrLaterOp::new(),
                    flag: Arc::new(AtomicBool::new(false)),
                };
                AUX_WORK_FLAGS.store(0, Ordering::SeqCst);
                schedule_flag(&progress, &mut awdp, &mut op);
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
                    scheduler_progress(&managed);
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
        let progress = progress(1);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let managed = register_managed_thread(&progress, 0);
                let mut awdp = AuxWorkLater::new();
                let mut nodes: Vec<_> = std::iter::repeat_with(ErtsThrPrgrLaterOp::new)
                    .take(403)
                    .collect();
                schedule_cleanup(&progress, &mut awdp, &mut nodes[0], 1024);
                let first = awdp.latest_wakeup;
                similar_asserts::assert_eq!(awdp.later_op.size, LATER_CLEANUP_OP_THRESHOLD);
                // Move progress on so later operations get a later value.
                for _ in 0..4 {
                    let tpd = &mut *managed.0.borrow_mut();
                    if update(tpd) {
                        leader_update(tpd);
                    }
                }
                schedule_cleanup(&progress, &mut awdp, &mut nodes[1], 1024);
                similar_asserts::assert_eq!(
                    awdp.latest_wakeup,
                    first,
                    "small cleanup requests no wakeup"
                );
                similar_asserts::assert_eq!(awdp.later_op.size, LATER_CLEANUP_OP_THRESHOLD - 1024);
                schedule_cleanup(
                    &progress,
                    &mut awdp,
                    &mut nodes[2],
                    LATER_CLEANUP_OP_THRESHOLD,
                );
                assert!(
                    awdp.latest_wakeup != first,
                    "the threshold requests a wakeup"
                );
                similar_asserts::assert_eq!(awdp.later_op.size, LATER_CLEANUP_OP_THRESHOLD);
                for node in &mut nodes[3..] {
                    schedule_cleanup(&progress, &mut awdp, node, 8);
                }
                let queued = awdp.list_len();
                CLEANED.store(0, Ordering::SeqCst);
                for _ in 0..4 {
                    let tpd = &mut *managed.0.borrow_mut();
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
        let progress = progress(1);
        let delay = unmanaged_delay(&progress);
        assert!(matches!(delay, DelayHandle::Unmanaged(_)));
        let ran = Arc::new(AtomicBool::new(false));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let managed = register_managed_thread(&progress, 0);
                let mut awdp = AuxWorkLater::new();
                assert!(matches!(unmanaged_delay(&progress), DelayHandle::Managed));
                let mut op = FlagOp {
                    later_op: ErtsThrPrgrLaterOp::new(),
                    flag: Arc::clone(&ran),
                };
                schedule_flag(&progress, &mut awdp, &mut op);
                for _ in 0..8 {
                    scheduler_progress(&managed);
                }
                drain(&mut awdp, current_value());
                assert!(
                    !ran.load(Ordering::SeqCst),
                    "progress passed an unmanaged delay"
                );
                unmanaged_continue(&progress, delay);
                for _ in 0..8 {
                    scheduler_progress(&managed);
                }
                drain(&mut awdp, current_value());
                assert!(ran.load(Ordering::SeqCst));
                unregister_managed_thread();
            });
        });
    }

    #[test]
    fn later_op_list_is_intrusive_first_last_list_len() {
        let progress = progress(1);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let managed = register_managed_thread(&progress, 0);
                let mut awdp = AuxWorkLater::new();
                let mut nodes = [ErtsThrPrgrLaterOp::new(), ErtsThrPrgrLaterOp::new()];
                let first = std::ptr::from_mut(&mut nodes[0]);
                let second = std::ptr::from_mut(&mut nodes[1]);
                schedule_cleanup(&progress, &mut awdp, &mut nodes[0], 8);
                schedule_cleanup(&progress, &mut awdp, &mut nodes[1], 8);
                similar_asserts::assert_eq!(awdp.later_op.list_len(), 2);
                similar_asserts::assert_eq!(awdp.later_op.list.first, first);
                similar_asserts::assert_eq!(awdp.later_op.list.last, second);
                similar_asserts::assert_eq!(awdp.is_empty(), false);
                for _ in 0..8 {
                    scheduler_progress(&managed);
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
            progress: *const ThrProgress,
            awdp: *mut AuxWorkLater,
            ran_parent: AtomicUsize,
            ran_child: AtomicUsize,
        }
        fn parent_cb(data: *mut ()) {
            let nest = raw::later_data_mut::<Nest>(data);
            nest.ran_parent.fetch_add(1, Ordering::SeqCst);
            schedule_later_cleanup_op(
                raw::progress_from_ptr(nest.progress),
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
        let progress = progress(1);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                AUX_WORK_FLAGS.store(0, Ordering::SeqCst);
                let managed = register_managed_thread(&progress, 0);
                let awdp = UnsafeCell::new(AuxWorkLater::new());
                let mut nest = Nest {
                    parent: ErtsThrPrgrLaterOp::new(),
                    child: ErtsThrPrgrLaterOp::new(),
                    progress: Arc::as_ptr(&progress),
                    awdp: awdp.get(),
                    ran_parent: AtomicUsize::new(0),
                    ran_child: AtomicUsize::new(0),
                };
                schedule_later_op(
                    &progress,
                    raw::aux_work_later_mut(&awdp),
                    &AUX_WORK_FLAGS,
                    parent_cb,
                    std::ptr::from_mut(&mut nest).cast(),
                    &mut nest.parent,
                );
                for _ in 0..8 {
                    scheduler_progress(&managed);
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
                    scheduler_progress(&managed);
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
            progress: *const ThrProgress,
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
                    raw::progress_from_ptr(this.progress),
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
                    raw::progress_from_ptr(this.progress),
                    raw::aux_work_from_ptr(this.awdp),
                    &AUX_WORK_FLAGS,
                    extra_cb,
                    data,
                    &mut this.extra,
                    64,
                );
            }
        }
        let progress = progress(1);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                AUX_WORK_FLAGS.store(0, Ordering::SeqCst);
                let managed = register_managed_thread(&progress, 0);
                let awdp = UnsafeCell::new(AuxWorkLater::new());
                let mut state = TprofLike {
                    extra: ErtsThrPrgrLaterOp::new(),
                    extra_stage: AtomicUsize::new(0),
                    progress: Arc::as_ptr(&progress),
                    awdp: awdp.get(),
                    ran: AtomicUsize::new(0),
                };
                let mut parents: Vec<_> = std::iter::repeat_with(ErtsThrPrgrLaterOp::new)
                    .take(8)
                    .collect();
                for parent in &mut parents {
                    schedule_later_op(
                        &progress,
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
                    scheduler_progress(&managed);
                }
                while !raw::aux_work_later_ref(&awdp).is_empty() {
                    assert!(raw::list_len_matches_chain(
                        &raw::aux_work_later_ref(&awdp).later_op.list
                    ));
                    handle_thr_prgr_later_op(&awdp, current_value(), &AUX_WORK_FLAGS);
                    for _ in 0..4 {
                        scheduler_progress(&managed);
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
        let progress = Arc::new(ThrProgress::new_with_counts(1, 1, 1));
        let woke = Box::leak(Box::new(AtomicBool::new(false)));
        let registration = register_unmanaged_probe(&progress, woke);
        with_tpd(|tpd| request_wakeup_unmanaged(tpd.unwrap(), 2));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let managed = register_managed_thread(&progress, 0);
                for _ in 0..8 {
                    scheduler_progress(&managed);
                }
                unregister_managed_thread();
            });
        });
        assert!(woke.load(Ordering::SeqCst));
        drop(registration);
    }

    #[test]
    fn thr_progress_queued_wakeup_calls_unregistered_callback_with_null() {
        erts_thr_progress_pre_init();
        let progress = Arc::new(ThrProgress::new_with_counts(1, 1, 1));
        let woke = Box::leak(Box::new(AtomicBool::new(false)));
        let registration = register_unmanaged_probe(&progress, woke);
        with_tpd(|tpd| request_wakeup_unmanaged(tpd.unwrap(), 2));
        UNREGISTERED_WAKEUP.store(false, Ordering::Relaxed);
        drop(registration);

        let managed = register_managed_thread(&progress, 0);
        for _ in 0..8 {
            scheduler_progress(&managed);
        }
        unregister_managed_thread();
        assert!(UNREGISTERED_WAKEUP.load(Ordering::Relaxed));
        assert!(!woke.load(Ordering::Relaxed));
    }

    #[test]
    fn block_waits_for_managed_threads_at_their_progress_point() {
        // `ethr_init`: the blocker fetches its tse through `ethr_ts_event_key__`.
        crate::ethread::ethr_ts_event_key_create();
        let progress = progress(2);
        let stop = Arc::new(AtomicBool::new(false));
        let passes = Arc::new(AtomicU64::new(0));
        std::thread::scope(|scope| {
            for id in 0..2 {
                let progress = Arc::clone(&progress);
                let stop = Arc::clone(&stop);
                let passes = Arc::clone(&passes);
                scope.spawn(move || {
                    let managed = register_managed_thread(&progress, id);
                    while !stop.load(Ordering::SeqCst) {
                        scheduler_progress(&managed);
                        passes.fetch_add(1, Ordering::SeqCst);
                    }
                    scheduler_prepare_wait();
                    unregister_managed_thread();
                });
            }
            // An unmanaged thread blocks: both managed threads stop at a progress point.
            block(&progress);
            let frozen = passes.load(Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(20));
            assert!(passes.load(Ordering::SeqCst) <= frozen + 2);
            unblock(&progress);
            stop.store(true, Ordering::SeqCst);
        });
    }

    /// Unmanaged threads with a temporary tpd (`tmp_thr_prgr_data`) that find another block
    /// in place wait in `block_thread` until its unblock, so only one blocks at a time, and
    /// the temporary tpd leaves the key with the unblock (`return_tmp_thr_prgr_data`).
    #[test]
    fn unmanaged_blockers_take_turns() {
        crate::ethread::ethr_ts_event_key_create();
        let progress = progress(1);
        let stop = AtomicBool::new(false);
        let inside = AtomicU32::new(0);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let managed = register_managed_thread(&progress, 0);
                while !stop.load(Ordering::SeqCst) {
                    scheduler_progress(&managed);
                }
                scheduler_prepare_wait();
                unregister_managed_thread();
            });
            let blockers: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        for _ in 0..200 {
                            block(&progress);
                            assert!(erts_thr_progress_is_blocking());
                            similar_asserts::assert_eq!(inside.fetch_add(1, Ordering::SeqCst), 0);
                            std::thread::yield_now();
                            inside.fetch_sub(1, Ordering::SeqCst);
                            unblock(&progress);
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
        let progress = Arc::new(ThrProgress::new(1));
        let stop = AtomicBool::new(false);
        let passes = AtomicU64::new(0);
        let woke = std::thread::scope(|scope| {
            scope.spawn(|| {
                let managed = register_managed_thread(&progress, 0);
                while !stop.load(Ordering::SeqCst) {
                    scheduler_progress(&managed);
                    passes.fetch_add(1, Ordering::SeqCst);
                }
                scheduler_prepare_wait();
                unregister_managed_thread();
            });
            while passes.load(Ordering::SeqCst) == 0 {
                std::thread::yield_now();
            }
            block(&progress);
            let frozen = passes.load(Ordering::SeqCst);
            // block() returns once the aux thread counted itself blocked; let it reach its wait.
            std::thread::sleep(std::time::Duration::from_millis(50));
            unblock(&progress);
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
                progress
                    .intrnl
                    .misc()
                    .lflgs
                    .fetch_and(!LFLG_BLOCK, Ordering::SeqCst);
                progress.wakeup_managed(0);
            }
            woke
        });
        assert!(
            woke,
            "the blocked aux thread missed thr_progress_unblock's wakeup"
        );
    }
}
