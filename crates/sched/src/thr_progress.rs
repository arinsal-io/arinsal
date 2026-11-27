//! Thread progress for the managed (normal scheduler) threads.
//!
//! Port of erts/emulator/beam/erl_thr_progress.c and erl_thr_progress.h, OTP-29.1.1. Each
//! managed thread confirms the global progress value it has observed in its own slot; the
//! leader advances the global value once every managed thread confirmed it or waits. A
//! thread that needs every managed thread to pass a point (`block`) sets a flag that the
//! managed threads honour at their next progress update. Operations scheduled with
//! [`erts_schedule_thr_prgr_later_op`] run once the global value has reached `confirmed + 2`.
//!
//! Unmanaged threads (dirty schedulers, the main thread) may block and unblock thread
//! progress, and delay progress while they look at memory that a later operation frees
//! ([`unmanaged_delay`], erts `erts_thr_progress_unmanaged_delay`). They do not enqueue later
//! ops: erts `enqueue_later_op` asserts `esdp && !dirty`; those callers use
//! `erts_schedule_misc_aux_work` onto a normal scheduler.

use crate::ssi::{self, ErtsSchedulerSleepInfo};
use std::cell::{Cell, RefCell, UnsafeCell};
use std::sync::atomic::{
    AtomicI32, AtomicPtr, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering, fence,
};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

pub(crate) mod raw;
pub use raw::ErtsThrPrgrLaterOp;
pub(crate) use raw::LaterOpHandle;

/// A delay of thread progress by an unmanaged thread (erts `ErtsThrPrgrDelayHandle`).
#[must_use]
pub(crate) enum DelayHandle {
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
const SSI_AUX_WORK_THR_PRGR_LATER_OP: u32 = 1 << 5;
/// `thr_prgr_later_cleanup_op_threshold` at its default
/// (`ERTS_THR_PRGR_LATER_CLEANUP_OP_THRESHOLD_MEDIUM`, `+swct medium`): bytes of later cleanup
/// operations queued before a thread progress wakeup is requested for them.
const LATER_CLEANUP_OP_THRESHOLD: usize = 64 * 1024;

fn next_val(val: u64) -> u64 {
    let next = val.wrapping_add(1);
    if next == VAL_WAITING { 0 } else { next }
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
pub(crate) fn erts_thr_progress_has_passed(val1: u64, val0: u64) -> bool {
    has_passed(val1, val0)
}

// Port of erl_thr_progress.h (erts_thr_progress_has_reached_this), OTP-29.1.1.
fn has_reached_this(this: u64, val: u64) -> bool {
    this == val || erts_thr_progress_has_passed(this, val)
}

/// Whether a cached scheduler progress value has reached `val`.
pub(crate) fn erts_thr_progress_has_reached_this(this: u64, val: u64) -> bool {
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
pub(crate) fn erts_thr_progress_cmp(val1: u64, val2: u64) -> std::cmp::Ordering {
    cmp(val1, val2)
}

/// One managed thread's confirmed value on its own cache line (erts `ErtsThrPrgrArray`).
#[repr(align(128))]
struct Slot(AtomicU64);

/// Managed threads to wake when the global value reaches an index (erts
/// `ErtsThrPrgrManagedWakeupData`).
struct WakeupData {
    len: AtomicU32,
    id: Box<[AtomicUsize]>,
}

/// Two-level unmanaged wakeup bitmap from `ErtsThrPrgrUnmanagedWakeupData`.
struct UnmanagedWakeupData {
    len: AtomicU32,
    high: Box<[AtomicU32]>,
    low: Box<[AtomicU32]>,
}

struct UnmanagedTpd {
    /// Used by `request_wakeup_unmanaged` (tests and erts unmanaged wait).
    #[allow(dead_code)]
    progress: Arc<ThrProgress>,
    id: usize,
    #[allow(dead_code)]
    wakeup_request: [u64; WAKEUP_DATA_SIZE],
}

type UnmanagedWakeupCallback = Arc<dyn Fn() + Send + Sync>;
type UnmanagedWakeupCallbackSlot = Mutex<Option<UnmanagedWakeupCallback>>;

/// The per-thread event erts exposes as `erts_tse_t`.
#[derive(Debug)]
#[cfg(target_os = "macos")]
pub(crate) struct ThreadEvent {
    event: raw::DarwinEvent,
    /// The process lock waiter fields of `erts_tse_t`.
    pub(crate) waiter: crate::process_lock::flags::ErtsProcLockWaiter,
    /// `mtix`, the main thread number, with `iflgs & ETHR_TS_EV_MAIN_THR` as `mtix != 0`:
    /// ethr sets and clears the two together. Only the owning thread touches it.
    mtix: AtomicU16,
}

/// The per-thread event erts exposes as `erts_tse_t`.
#[derive(Debug)]
#[cfg(not(target_os = "macos"))]
pub(crate) struct ThreadEvent {
    signaled: Mutex<bool>,
    event: Condvar,
    /// The process lock waiter fields of `erts_tse_t`.
    pub(crate) waiter: crate::process_lock::flags::ErtsProcLockWaiter,
    /// `mtix`, the main thread number, with `iflgs & ETHR_TS_EV_MAIN_THR` as `mtix != 0`:
    /// ethr sets and clears the two together. Only the owning thread touches it.
    mtix: AtomicU16,
}

/// `erts_thr_set_main_status(on, no)`: make the calling thread main thread `no` (one-based)
/// or no main thread.
// Port of erts/emulator/beam/erl_threads.h:2532-2537 (erts_thr_set_main_status) and
// erts/lib_src/common/ethr_aux.c:602-618 (ethr_set_main_thr_status), OTP-29.1.1.
pub(crate) fn erts_thr_set_main_status(on: bool, no: usize) {
    let mtix = if on {
        // `if (no < 1 || main_threads < no) return EINVAL`, a fatal error in erts.
        u16::try_from(no)
            .ok()
            .filter(|no| *no >= 1)
            .expect("set thread main status")
    } else {
        0
    };
    raw::erts_tse_fetch().mtix.store(mtix, Ordering::Relaxed);
}

/// `erts_thr_get_main_status()`: whether the calling thread is a main thread.
// Port of erts/emulator/beam/erl_threads.h:2539-2546 (erts_thr_get_main_status) and
// erts/lib_src/common/ethr_aux.c:620-628 (ethr_get_main_thr_status), OTP-29.1.1.
pub(crate) fn erts_thr_get_main_status() -> bool {
    raw::erts_tse_fetch().mtix.load(Ordering::Relaxed) != 0
}

impl ThreadEvent {
    /// Port of `ethr_event_init` in erts/lib_src/pthread/ethr_event.c, OTP-29.1.1.
    pub(crate) fn new() -> Self {
        #[cfg(target_os = "macos")]
        {
            Self {
                event: raw::DarwinEvent::new(),
                waiter: crate::process_lock::flags::ErtsProcLockWaiter::new(),
                mtix: AtomicU16::new(0),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            Self {
                signaled: Mutex::new(false),
                event: Condvar::new(),
                waiter: crate::process_lock::flags::ErtsProcLockWaiter::new(),
                mtix: AtomicU16::new(0),
            }
        }
    }

    /// Port of `ethr_event_prepare_timed` in erts/lib_src/pthread/ethr_event.c, called from
    /// erts/emulator/beam/erl_process.c:sched_thread_func, OTP-29.1.1.
    #[cfg(target_os = "macos")]
    pub(crate) fn prepare_timed(&self) {
        self.event.prepare_timed();
    }

    /// Port of `ethr_event_reset__` in erts/include/internal/pthread/ethr_event.h, OTP-29.1.1.
    pub(crate) fn reset(&self) {
        #[cfg(target_os = "macos")]
        self.event.reset();
        #[cfg(not(target_os = "macos"))]
        {
            *self
                .signaled
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = false;
        }
    }

    /// Port of `ethr_event_set__` in erts/include/internal/pthread/ethr_event.h, OTP-29.1.1.
    pub(crate) fn signal(&self) {
        #[cfg(target_os = "macos")]
        self.event.signal();
        #[cfg(not(target_os = "macos"))]
        {
            let mut signaled = self
                .signaled
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            *signaled = true;
            self.event.notify_one();
        }
    }

    /// Port of `ethr_event_wait` in erts/lib_src/pthread/ethr_event.c, OTP-29.1.1.
    pub(crate) fn wait(&self) {
        #[cfg(target_os = "macos")]
        self.event.wait();
        #[cfg(not(target_os = "macos"))]
        {
            let mut signaled = self
                .signaled
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            while !*signaled {
                signaled = self
                    .event
                    .wait(signaled)
                    .unwrap_or_else(|error| error.into_inner());
            }
            *signaled = false;
        }
    }

    /// Port of `ethr_event_twait` in erts/lib_src/pthread/ethr_event.c, OTP-29.1.1.
    /// Returns true when set; callers reset the event before publishing the next wait.
    pub(crate) fn twait(&self, timeout: std::time::Duration) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.event.twait(timeout)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let signaled = self
                .signaled
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let (mut signaled, _) = self
                .event
                .wait_timeout_while(signaled, timeout, |signaled| !*signaled)
                .unwrap_or_else(|error| error.into_inner());
            std::mem::replace(&mut *signaled, false)
        }
    }
}

/// Shared thread progress state (erts `ErtsThrPrgrInternalData` and `erts_thr_prgr__`).
pub(crate) struct ThrProgress {
    current: AtomicU64,
    thr: Box<[Slot]>,
    lflgs: AtomicU32,
    block_count: AtomicU32,
    /// The blocker's event (`blocker_event`) and the wait of unmanaged threads for an
    /// unblock.
    event: (Mutex<()>, Condvar),
    /// `intrnl->misc.data.blocker_event`: the erts_tse the blocker waits on.
    blocker_event: AtomicPtr<ThreadEvent>,
    wakeup: [WakeupData; WAKEUP_DATA_SIZE],
    unmanaged_wakeup: [UnmanagedWakeupData; WAKEUP_DATA_SIZE],
    unmanaged_callbacks: Box<[UnmanagedWakeupCallbackSlot]>,
    unmanaged_next: AtomicUsize,
    /// `intrnl->managed.callbacks[id]`: each managed thread's own wake and wait callbacks.
    callbacks: Box<[OnceLock<Arc<dyn ManagedThreadCallbacks>>]>,
    /// `intrnl->misc.data.managed_count`: the registration rendezvous.
    managed_count: AtomicUsize,
    /// `intrnl->misc.data.managed_id`, for managed threads without scheduler data.
    managed_id: AtomicUsize,
    /// `intrnl->umrefc`: unmanaged threads delaying progress, counted in one of two slots.
    umrefc: [AtomicUsize; 2],
    /// `intrnl->misc.data.umrefc_ix.current`: the slot new delays count in.
    umrefc_current: AtomicUsize,
    /// `intrnl->misc.data.umrefc_ix.waiting`: the slot a leader that gave up leadership was
    /// waiting to drain, `-1` for none.
    umrefc_waiting: std::sync::atomic::AtomicI32,
}

/// The four callbacks stored in `ErtsThrPrgrCallbacks` for one managed thread.
///
/// Port of `erts/emulator/beam/erl_thr_progress.h` (`ErtsThrPrgrCallbacks`), OTP-29.1.1.
pub trait ManagedThreadCallbacks: Send + Sync {
    /// Wake the thread's blocking primitive.
    fn wakeup(&self);

    /// Publish that the thread is about to wait.
    fn prepare_wait(&self);

    /// Wait until the thread is woken.
    fn wait(&self);

    /// Finish the thread's wait.
    fn finalize_wait(&self);
}

// Port of erl_process.c:3121-3160 (thr_prgr_wakeup, thr_prgr_prep_wait,
// thr_prgr_wait, thr_prgr_fin_wait), OTP-29.1.1.
impl ManagedThreadCallbacks for ErtsSchedulerSleepInfo {
    fn wakeup(&self) {
        ssi::erts_sched_poke(self, || self.erts_check_io_interrupt());
    }

    fn prepare_wait(&self) {
        ssi::thr_prgr_prep_wait(self);
    }

    fn wait(&self) {
        ssi::thr_prgr_wait(self);
    }

    fn finalize_wait(&self) {
        ssi::thr_prgr_fin_wait(self);
    }
}

/// The thread progress of the OS process (erts `intrnl`, erl_thr_progress.c): one set of managed
/// threads for the whole process, created once by [`init`].
static INTRNL: OnceLock<Arc<ThrProgress>> = OnceLock::new();

/// Creates the indexed progress and callback arrays and publishes them to the allocators.
///
/// Port of erts/emulator/beam/erl_thr_progress.c (erts_thr_progress_init), OTP-29.1.1, which
/// `erl_start` runs once: erts has one runtime per OS process, so a second runtime in the same
/// process is refused here instead of getting a thread progress of its own.
pub(crate) fn init(schedulers: usize, managed: usize, unmanaged: usize) -> Arc<ThrProgress> {
    let progress = Arc::new(ThrProgress::new_with_counts(schedulers, managed, unmanaged));
    assert!(
        INTRNL.set(Arc::clone(&progress)).is_ok(),
        "thread progress is initialized once per OS process (erts_thr_progress_init): \
         one runtime per process"
    );
    let installed = arinsal_alloc::sspa::install_progress_ops(arinsal_alloc::sspa::ProgressOps {
        current: sspa_current,
        later: sspa_later,
        has_reached: sspa_has_reached,
        is_managed: sspa_is_managed,
    });
    assert!(
        installed.is_ok(),
        "allocator thread progress installed twice"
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
    for (id, slot) in progress.thr.iter().enumerate() {
        let value = slot.0.load(Ordering::Acquire);
        if value == VAL_WAITING {
            println!("  id={id}, current=WAITING");
        } else {
            println!("  id={id}, current={value}");
        }
    }
    println!("-----------------------");
}

// Port of erl_thr_progress.h (erts_thr_progress_current): the global value of the process,
// read alike by managed and unmanaged threads.
fn sspa_current(_: usize) -> u64 {
    INTRNL
        .get()
        .map_or(0, |progress| progress.current.load(Ordering::Acquire))
}

/// The process-wide `erts_thr_progress_current()` value used by `ErtsThrQ_t` cleanup.
// Port of erts/emulator/beam/erl_thr_progress.h:183-187, OTP-29.1.1.
pub(crate) fn current_value() -> u64 {
    INTRNL
        .get()
        .expect("thread progress is initialized before scheduler queues")
        .current
        .load(Ordering::Acquire)
}

/// `erts_thr_progress_later(NULL)`, using the calling managed thread's confirmed value when set.
// Port of erts/emulator/beam/erl_thr_progress.h:245-260, OTP-29.1.1.
pub(crate) fn later_value() -> u64 {
    with_tpd(|tpd| {
        if let Some(tpd) = tpd {
            fence(Ordering::SeqCst);
            current_to_later(tpd.confirmed)
        } else {
            current_to_later(
                INTRNL
                    .get()
                    .expect("thread progress is initialized before scheduler queues")
                    .current
                    .load(Ordering::SeqCst),
            )
        }
    })
}

/// Whether process-wide thread progress has reached `value`.
// Port of erts/emulator/beam/erl_thr_progress.h:305-308, OTP-29.1.1.
pub(crate) fn has_reached_value(value: u64) -> bool {
    INTRNL
        .get()
        .expect("thread progress is initialized before scheduler queues")
        .reached(value)
}

/// Whether the caller is registered as a managed thread of the process-wide progress domain.
// Port of erts/emulator/beam/erl_thr_progress.c (erts_thr_progress_is_managed_thread), OTP-29.1.1.
pub(crate) fn is_managed_thread() -> bool {
    MANAGED_OF.with(Cell::get) != 0
}

// Port of erts_thr_progress_later(NULL), erl_thr_progress.h:245, OTP-29.1.1.
fn sspa_later() -> u64 {
    if sspa_is_managed() {
        with_tpd(|tpd| {
            let tpd = tpd.expect("managed thread has thread progress data");
            fence(Ordering::SeqCst);
            current_to_later(tpd.confirmed)
        })
    } else {
        current_to_later(sspa_current(0))
    }
}

fn sspa_has_reached(scheduler: usize, value: u64) -> bool {
    has_reached_this(sspa_current(scheduler), value)
}

fn sspa_is_managed() -> bool {
    MANAGED_OF.with(|of| of.get() != 0)
}

/// Per thread data of a managed thread (erts `ErtsThrPrgrData`).
struct ThrPrgrData {
    progress: Arc<ThrProgress>,
    id: usize,
    /// `tpd->is_deep_sleeper`: poll threads wake scheduler 1 when entering a wait.
    deep_sleeper: bool,
    is_blocking: u32,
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

    #[cfg(test)]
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
pub(crate) struct AuxWorkLater {
    /// `ErtsAuxWorkData.latest_wakeup` (`ERTS_THR_PRGR_VAL_FIRST` at init).
    latest_wakeup: u64,
    /// `ErtsAuxWorkData.current_thr_prgr` (`ERTS_THR_PRGR_INVALID` until first read).
    current_thr_prgr: u64,
    /// `ErtsAuxWorkData.later_op`.
    later_op: LaterOpState,
}

impl AuxWorkLater {
    /// erts init_aux_work_data: `latest_wakeup = FIRST`, `current = INVALID`, empty list.
    pub(crate) fn new() -> Self {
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

    #[cfg(test)]
    pub(crate) fn list_len(&self) -> usize {
        self.later_op.list_len()
    }

    pub(crate) fn current_thr_prgr(&self) -> u64 {
        self.current_thr_prgr
    }
}

thread_local! {
    /// erts `erts_thr_prgr_data_key__`.
    static TPD: RefCell<Option<ManagedThread>> = const { RefCell::new(None) };
    /// `intrnl->unmanaged.callbacks` entry of the registered thread.
    static UNMANAGED_TPD: RefCell<Option<UnmanagedTpd>> = const { RefCell::new(None) };
    /// Block nesting of an unmanaged thread (erts temporary `ErtsThrPrgrData`).
    static UNMANAGED_BLOCKING: Cell<u32> = const { Cell::new(0) };
    /// The thread progress this thread is a managed thread of, compared by address only
    /// (erts_thr_progress_is_managed_thread).
    static MANAGED_OF: Cell<usize> = const { Cell::new(0) };
    /// Process lookups without a reference this thread is inside (debug builds).
    static LOOKUP_DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// A process lookup that holds no reference: a managed thread must not wait (and so let
/// progress pass) until it ends. Debug builds check it, as erts' lock checker does.
pub(crate) struct LookupScope;

impl LookupScope {
    #[inline]
    pub(crate) fn enter() -> Self {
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
        let wakeup = std::array::from_fn(|_| WakeupData {
            len: AtomicU32::new(0),
            id: (0..managed).map(|_| AtomicUsize::new(0)).collect(),
        });
        let low = unmanaged.div_ceil(UNMANAGED_WAKEUP_BM_BITS);
        let high = low.div_ceil(UNMANAGED_WAKEUP_BM_BITS);
        let unmanaged_wakeup = std::array::from_fn(|_| UnmanagedWakeupData {
            len: AtomicU32::new(0),
            high: (0..high).map(|_| AtomicU32::new(0)).collect(),
            low: (0..low).map(|_| AtomicU32::new(0)).collect(),
        });
        Self {
            current: AtomicU64::new(0),
            thr: (0..managed).map(|_| Slot(AtomicU64::new(0))).collect(),
            lflgs: AtomicU32::new(LFLG_NO_LEADER),
            block_count: AtomicU32::new(BC_FLG_NOT_BLOCKING | managed as u32),
            event: (Mutex::new(()), Condvar::new()),
            blocker_event: AtomicPtr::new(std::ptr::null_mut()),
            wakeup,
            unmanaged_wakeup,
            unmanaged_callbacks: (0..unmanaged).map(|_| Mutex::new(None)).collect(),
            unmanaged_next: AtomicUsize::new(0),
            callbacks: std::iter::repeat_with(OnceLock::new)
                .take(managed)
                .collect(),
            managed_count: AtomicUsize::new(0),
            managed_id: AtomicUsize::new(schedulers + 1),
            umrefc: [AtomicUsize::new(0), AtomicUsize::new(0)],
            umrefc_current: AtomicUsize::new(0),
            umrefc_waiting: std::sync::atomic::AtomicI32::new(-1),
        }
    }

    fn managed_no(&self) -> usize {
        self.thr.len()
    }

    /// The managed `wakeup` callback (erts wakeup_managed).
    // Port of erts/emulator/beam/erl_process.c:3121 (thr_prgr_wakeup: erts_sched_poke),
    // OTP-29.1.1.
    fn wakeup_managed(&self, id: usize) {
        self.callbacks[id]
            .get()
            .expect("managed thread registered its callbacks")
            .wakeup();
    }

    // Port of erl_thr_progress.c:276 (wakeup_unmanaged), OTP-29.1.1.
    fn wakeup_unmanaged(&self, id: usize) {
        let callback = self.unmanaged_callbacks[id]
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        if let Some(callback) = callback {
            callback();
        }
    }

    fn notify_event(&self) {
        let _guard = self.event.0.lock().unwrap();
        self.event.1.notify_all();
    }

    // Port of erl_thr_progress.c:361 (block_count_dec), OTP-29.1.1.
    fn block_count_dec(&self) -> bool {
        let block_count = self.block_count.fetch_sub(1, Ordering::SeqCst) - 1;
        if block_count == 0 {
            if let Some(event) = raw::blocker_event_load(&self.blocker_event) {
                raw::erts_tse_set(event);
            }
            return true;
        }
        block_count & BC_FLG_NOT_BLOCKING == 0
    }

    // Port of erl_thr_progress.c:378 (block_count_inc), OTP-29.1.1.
    fn block_count_inc(&self) -> bool {
        let block_count = self.block_count.fetch_add(1, Ordering::SeqCst) + 1;
        block_count & BC_FLG_NOT_BLOCKING == 0
    }

    // Port of erl_thr_progress.c:1048 (has_reached_wakeup), OTP-29.1.1.
    fn has_reached_wakeup(&self, wakeup: u64) -> bool {
        has_reached_this(self.current.load(Ordering::Acquire), wakeup)
    }

    // Port of erl_thr_progress.c:1268 (handle_wakeup_requests), OTP-29.1.1.
    fn handle_wakeup_requests(&self, current: u64) {
        let wix = (current as usize) & (WAKEUP_DATA_SIZE - 1);
        let data = &self.wakeup[wix];
        let len = data.len.load(Ordering::Acquire) as usize;
        if len != 0 {
            for id in &data.id[..len] {
                self.wakeup_managed(id.load(Ordering::Acquire));
            }
            data.len.store(0, Ordering::Relaxed);
        }
        let data = &self.unmanaged_wakeup[wix];
        if data.len.load(Ordering::Acquire) != 0 {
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
        self.wakeup
            .iter()
            .any(|data| data.len.load(Ordering::Relaxed) != 0)
            || self
                .unmanaged_wakeup
                .iter()
                .any(|data| data.len.load(Ordering::Relaxed) != 0)
    }

    /// Whether the global value has reached `val` (erts erts_thr_progress_has_reached).
    #[cfg(test)]
    fn has_reached(&self, val: u64) -> bool {
        has_reached_this(self.current.load(Ordering::Acquire), val)
    }

    /// Current thread progress value for intrusive retired-block lists.
    pub(crate) fn current_value(&self) -> u64 {
        self.current.load(Ordering::Acquire)
    }

    /// Progress point two steps beyond the current value, used by erts later operations.
    pub(crate) fn later_value(&self) -> u64 {
        current_to_later(self.current_value())
    }

    /// Whether thread progress has reached a value captured by a retired block.
    pub(crate) fn reached(&self, val: u64) -> bool {
        has_reached_this(self.current_value(), val)
    }
}

// Port of erl_thr_progress.c:1308 (block_thread), OTP-29.1.1: callbacks belong to the thread
// (`cbp = &intrnl->managed.callbacks[tpd->id]`).
fn block_thread(tpd: &mut ThrPrgrData) -> u32 {
    let progress = Arc::clone(&tpd.progress);
    let cbp = progress.callbacks[tpd.id]
        .get()
        .expect("managed thread registered its callbacks");
    let mut lflgs;
    loop {
        progress.block_count_dec();
        loop {
            cbp.prepare_wait();
            lflgs = progress.lflgs.load(Ordering::Acquire);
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
    let my_ix = tpd.id;
    if tpd.leader_current == VAL_WAITING {
        // Took over as leader from another thread.
        tpd.leader_current = progress.current.load(Ordering::Relaxed);
        tpd.leader_next = next_val(tpd.leader_current);
        tpd.chk_next_ix = 0;
        tpd.leader_umrefc_waiting = progress.umrefc_waiting.load(Ordering::Relaxed);
        tpd.leader_umrefc_current = progress.umrefc_current.load(Ordering::Relaxed);
        if tpd.confirmed == tpd.leader_current {
            let val = next_val(tpd.leader_current);
            tpd.confirmed = val;
            progress.thr[my_ix].0.store(val, Ordering::SeqCst);
        }
    }
    let next = tpd.leader_next;
    let no_managed = progress.managed_no();
    let mut caught_up = true;
    for ix in tpd.chk_next_ix..no_managed {
        if ix == my_ix {
            continue;
        }
        let tmp = progress.thr[ix].0.load(Ordering::Relaxed);
        if tmp != next && tmp != VAL_WAITING {
            tpd.chk_next_ix = ix;
            caught_up = false;
            break;
        }
    }
    // Check unmanaged threads.
    let mut waiting_unmanaged = tpd.leader_umrefc_waiting != -1;
    let umrefc_ix = if waiting_unmanaged {
        tpd.leader_umrefc_waiting as usize
    } else {
        tpd.leader_umrefc_current
    };
    if caught_up && progress.umrefc[umrefc_ix].load(Ordering::Relaxed) != 0 {
        if waiting_unmanaged {
            caught_up = false;
        } else {
            let new_umrefc_ix = (umrefc_ix + 1) & 1;
            tpd.leader_umrefc_waiting = umrefc_ix as i32;
            tpd.chk_next_ix = no_managed;
            progress
                .umrefc_current
                .store(new_umrefc_ix, Ordering::Relaxed);
            tpd.leader_umrefc_current = new_umrefc_ix;
            fence(Ordering::SeqCst);
            waiting_unmanaged = true;
            if progress.umrefc[umrefc_ix].load(Ordering::Relaxed) != 0 {
                caught_up = false;
            }
        }
    }
    if caught_up {
        // Make progress.
        let current = next;
        let next = next_val(next);
        progress.thr[my_ix].0.store(next, Ordering::Relaxed);
        progress.current.store(current, Ordering::SeqCst);
        tpd.confirmed = next;
        tpd.leader_next = next;
        tpd.leader_current = current;
        progress.handle_wakeup_requests(current);
        if waiting_unmanaged {
            waiting_unmanaged = false;
            tpd.leader_umrefc_waiting = -1;
            progress
                .lflgs
                .fetch_and(!LFLG_WAITING_UM, Ordering::Relaxed);
        }
        tpd.chk_next_ix = 0;
    }
    if tpd.active {
        if progress.lflgs.load(Ordering::Relaxed) & LFLG_BLOCK != 0 {
            block_thread(tpd);
        }
    } else {
        tpd.leader = false;
        tpd.leader_current = VAL_WAITING;
        progress
            .umrefc_waiting
            .store(tpd.leader_umrefc_waiting, Ordering::Relaxed);
        let mut set_flags = LFLG_NO_LEADER;
        if waiting_unmanaged {
            set_flags |= LFLG_WAITING_UM;
        }
        let lflgs = progress.lflgs.fetch_or(set_flags, Ordering::Release) | set_flags;
        if lflgs & LFLG_BLOCK != 0 {
            block_thread(tpd);
        }
        if waiting_unmanaged {
            // Need to check umrefc again.
            fence(Ordering::SeqCst);
            let progress = &*tpd.progress;
            if progress.umrefc[umrefc_ix].load(Ordering::Relaxed) == 0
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
    let val = progress.current.load(Ordering::Acquire);
    if tpd.confirmed == val {
        let val = next_val(val);
        tpd.confirmed = val;
        progress.thr[tpd.id].0.store(val, Ordering::SeqCst);
    }
    let lflgs = progress.lflgs.load(Ordering::Relaxed);
    // Need to block in leader_update().
    let mut res = lflgs & LFLG_BLOCK != 0;
    if lflgs & LFLG_NO_LEADER != 0 && (tpd.active || lflgs & LFLG_ACTIVE_MASK == 0) {
        // Try to take over leadership.
        let old = progress.lflgs.fetch_and(!LFLG_NO_LEADER, Ordering::Acquire);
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
    progress.thr[tpd.id].0.store(VAL_WAITING, Ordering::SeqCst);
    let lflgs = progress.lflgs.load(Ordering::Relaxed);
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
    let mut current = progress.current.load(Ordering::Acquire);
    let mut val = current;
    loop {
        val = next_val(val);
        tpd.confirmed = val;
        progress.thr[tpd.id].0.store(val, Ordering::SeqCst);
        val = progress.current.load(Ordering::Acquire);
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
        tpd.progress.lflgs.fetch_add(1, Ordering::Relaxed);
    } else {
        tpd.active = false;
        tpd.progress.lflgs.fetch_sub(1, Ordering::Relaxed);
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
    let data = &progress.wakeup[wix];
    let ix = data.len.fetch_add(1, Ordering::AcqRel) as usize;
    assert!(
        ix < progress.managed_no(),
        "too many thread progress wakeup requests"
    );
    data.id[ix].store(tpd.id, Ordering::Release);
}

// Port of erl_thr_progress.c:1172 (request_wakeup_unmanaged), OTP-29.1.1.
#[cfg(test)]
fn request_wakeup_unmanaged(tpd: &mut UnmanagedTpd, value: u64) {
    let progress = Arc::clone(&tpd.progress);
    if progress.has_reached_wakeup(value) {
        progress.wakeup_unmanaged(tpd.id);
        return;
    }
    let wix = (value as usize) & (WAKEUP_DATA_SIZE - 1);
    if tpd.wakeup_request[wix] == value {
        return;
    }
    let data = &progress.unmanaged_wakeup[wix];
    let low_ix = tpd.id >> 5;
    let low_bit = tpd.id & 0x1f;
    let high_ix = low_ix >> 5;
    let high_bit = low_ix & 0x1f;
    data.low[low_ix].fetch_or(1 << low_bit, Ordering::Relaxed);
    data.high[high_ix].fetch_or(1 << high_bit, Ordering::Relaxed);
    data.len.fetch_add(1, Ordering::SeqCst);
    if progress.has_reached_wakeup(value) {
        progress.wakeup_unmanaged(tpd.id);
    } else {
        tpd.wakeup_request[wix] = value;
    }
}

// Port of erl_thr_progress.c:1337 (thr_progress_block), OTP-29.1.1.
fn thr_progress_block(progress: &ThrProgress, tpd: Option<&mut ThrPrgrData>) {
    let managed = tpd.is_some();
    match tpd {
        Some(tpd) => {
            tpd.is_blocking += 1;
            if tpd.is_blocking > 1 {
                return;
            }
            while progress.lflgs.fetch_or(LFLG_BLOCK, Ordering::Relaxed) & LFLG_BLOCK != 0 {
                block_thread(tpd);
            }
        }
        None => {
            let nested = UNMANAGED_BLOCKING.get();
            UNMANAGED_BLOCKING.set(nested + 1);
            if nested != 0 {
                return;
            }
            while progress.lflgs.fetch_or(LFLG_BLOCK, Ordering::Relaxed) & LFLG_BLOCK != 0 {
                // Another thread blocks: wait for its unblock like a blocked thread.
                let mut guard = progress.event.0.lock().unwrap();
                while progress.lflgs.load(Ordering::Acquire) & LFLG_BLOCK != 0 {
                    guard = progress.event.1.wait(guard).unwrap();
                }
            }
        }
    }
    // Port of erl_thr_progress.c:1361-1377: `erts_tse_fetch`, publish `blocker_event`, wait.
    let event = raw::erts_tse_fetch();
    raw::erts_tse_reset(event);
    raw::blocker_event_store(&progress.blocker_event, event);
    if managed {
        progress.block_count.fetch_sub(1, Ordering::Relaxed);
    }
    let mut bc = progress
        .block_count
        .fetch_and(!BC_FLG_NOT_BLOCKING, Ordering::SeqCst)
        & !BC_FLG_NOT_BLOCKING;
    while bc != 0 {
        raw::erts_tse_wait(event);
        raw::erts_tse_reset(event);
        bc = progress.block_count.load(Ordering::Acquire);
    }
}

// Port of erl_thr_progress.c:1441 (erts_thr_progress_unblock), OTP-29.1.1.
fn thr_progress_unblock(progress: &ThrProgress, tpd: Option<&mut ThrPrgrData>) {
    let size = progress.managed_no();
    let (mut id, break_id, wakeup) = match tpd {
        Some(tpd) => {
            tpd.is_blocking -= 1;
            if tpd.is_blocking != 0 {
                return;
            }
            let break_id = tpd.id;
            let id = if break_id + 1 >= size {
                0
            } else {
                break_id + 1
            };
            progress.block_count.fetch_add(1, Ordering::Relaxed);
            (id, break_id, id != break_id)
        }
        None => {
            let nested = UNMANAGED_BLOCKING.get() - 1;
            UNMANAGED_BLOCKING.set(nested);
            if nested != 0 {
                return;
            }
            (0, 0, size != 0)
        }
    };
    let event = raw::blocker_event_take(&progress.blocker_event);
    progress
        .block_count
        .fetch_or(BC_FLG_NOT_BLOCKING, Ordering::Release);
    progress.lflgs.fetch_and(!LFLG_BLOCK, Ordering::SeqCst);
    // Unmanaged threads waiting to take `LFLG_BLOCK` wait on this event.
    progress.notify_event();
    if let Some(event) = event {
        raw::erts_tse_return(event);
    }
    if wakeup {
        loop {
            if progress.thr[id].0.load(Ordering::Relaxed) != VAL_WAITING {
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
}

fn with_tpd<R>(body: impl FnOnce(Option<&mut ThrPrgrData>) -> R) -> R {
    let Some(tpd) = TPD.with(|tpd| tpd.borrow().clone()) else {
        return body(None);
    };
    body(Some(&mut tpd.0.borrow_mut()))
}

/// The thread progress data of a managed thread, shared by its thread-specific key and the
/// scheduler that owns it.
///
/// Port of erts/emulator/beam/erl_thr_progress.h:171-175 (erts_thr_prgr_data: a scheduler
/// reads `esdp->thr_progress_data`, other code the thread-specific key), OTP-29.1.1.
#[derive(Clone)]
pub(crate) struct ManagedThread(std::rc::Rc<RefCell<ThrPrgrData>>);

/// Register the calling thread as managed thread `id` of `progress`.
// Port of erl_thr_progress.c:576 (erts_thr_progress_register_managed_thread), OTP-29.1.1.
pub(crate) fn register_managed_thread(
    progress: &Arc<ThrProgress>,
    id: usize,
    callbacks: Arc<dyn ManagedThreadCallbacks>,
) -> ManagedThread {
    register_managed_thread_with_callbacks(progress, id, false, callbacks)
}

fn register_managed_thread_with_callbacks(
    progress: &Arc<ThrProgress>,
    id: usize,
    deep_sleeper: bool,
    callbacks: Arc<dyn ManagedThreadCallbacks>,
) -> ManagedThread {
    assert!(id < progress.managed_no(), "too many managed threads");
    let managed = ManagedThread(std::rc::Rc::new(RefCell::new(ThrPrgrData {
        progress: Arc::clone(progress),
        id,
        deep_sleeper,
        is_blocking: UNMANAGED_BLOCKING.replace(0),
        leader: false,
        active: true,
        confirmed: 0,
        leader_current: VAL_WAITING,
        leader_next: 0,
        chk_next_ix: 0,
        // erl_thr_progress.c:499 (init_wakeup_request_array): no slot matches its index.
        wakeup_request: std::array::from_fn(|ix| (ix as u64).wrapping_sub(1)),
        leader_umrefc_waiting: -1,
        leader_umrefc_current: 0,
    })));
    TPD.with(|tpd| {
        assert!(
            tpd.borrow_mut().replace(managed.clone()).is_none(),
            "managed thread registered twice"
        );
    });
    MANAGED_OF.with(|of| of.set(Arc::as_ptr(progress) as usize));
    progress.lflgs.fetch_add(1, Ordering::Relaxed);
    let slot = &progress.callbacks[id];
    assert!(slot.set(callbacks).is_ok(), "managed id registered twice");
    let callbacks = slot.get().expect("managed thread registered its callbacks");

    callbacks.prepare_wait();
    let mut count = progress.managed_count.fetch_add(1, Ordering::AcqRel) + 1;
    if count == progress.managed_no() {
        for registered_id in 0..count {
            if registered_id != id {
                progress.wakeup_managed(registered_id);
            }
        }
    } else {
        loop {
            callbacks.wait();
            callbacks.prepare_wait();
            count = progress.managed_count.load(Ordering::Acquire);
            if count == progress.managed_no() {
                break;
            }
        }
    }
    callbacks.finalize_wait();
    managed
}

/// Register a managed thread without scheduler data in the process thread-progress table.
///
/// Port of `erts_thr_progress_register_managed_thread(NULL, callbacks, 0, deep_sleeper)` in
/// `erts/emulator/beam/erl_thr_progress.c`, OTP-29.1.1. The managed id is allocated after the
/// scheduler and auxiliary thread slots, as `intrnl->misc.data.managed_id` does.
pub fn erts_thr_progress_register_managed_thread(
    deep_sleeper: bool,
    callbacks: Arc<dyn ManagedThreadCallbacks>,
) {
    register_managed_thread_without_esdp(
        INTRNL.get().expect("thread progress initialized"),
        deep_sleeper,
        callbacks,
    );
}

// Port of erts/emulator/beam/erl_thr_progress.c:600 (managed_id with a null esdp), OTP-29.1.1.
pub(crate) fn register_managed_thread_without_esdp(
    progress: &Arc<ThrProgress>,
    deep_sleeper: bool,
    callbacks: Arc<dyn ManagedThreadCallbacks>,
) -> ManagedThread {
    let id = progress.managed_id.fetch_add(1, Ordering::Relaxed);
    register_managed_thread_with_callbacks(progress, id, deep_sleeper, callbacks)
}

/// Update progress from a managed thread without a scheduler run queue.
// Port of erl_trace.c (sys_msg_dispatcher_func -> erts_thr_progress_update,
// erts_thr_progress_leader_update), OTP-29.1.1.
pub fn erts_thr_progress_update() {
    with_tpd(|tpd| {
        let tpd = tpd.expect("registered managed thread");
        if update(tpd) {
            leader_update(tpd);
        }
    });
}

/// Set the calling managed thread's active state.
// Port of erl_thr_progress.c:952 (erts_thr_progress_active), OTP-29.1.1.
pub fn erts_thr_progress_active(active: bool) {
    with_tpd(|tpd| {
        let tpd = tpd.expect("registered managed thread");
        debug_assert_ne!(tpd.active, active);
        set_active(tpd, active);
    });
}

/// Mark the calling managed thread as waiting for thread progress.
// Port of erl_thr_progress.c:884 (erts_thr_progress_prepare_wait), OTP-29.1.1.
pub fn erts_thr_progress_prepare_wait() {
    with_tpd(|tpd| prepare_wait(tpd.expect("registered managed thread")));
}

/// Finalize the calling managed thread's wait for thread progress.
// Port of erl_thr_progress.c:913 (erts_thr_progress_finalize_wait), OTP-29.1.1.
pub fn erts_thr_progress_finalize_wait() {
    with_tpd(|tpd| finalize_wait(tpd.expect("registered managed thread")));
}

/// Register a dirty scheduler as an unmanaged thread with its SSI poke callback.
// Port of erl_thr_progress.c:517 (erts_thr_progress_register_unmanaged_thread), OTP-29.1.1.
pub(crate) fn register_unmanaged_thread(
    progress: &Arc<ThrProgress>,
    wakeup: impl Fn() + Send + Sync + 'static,
) -> UnmanagedRegistration {
    assert!(TPD.with(|tpd| tpd.borrow().is_none()));
    assert!(UNMANAGED_TPD.with(|tpd| tpd.borrow().is_none()));
    let id = progress.unmanaged_next.fetch_add(1, Ordering::Relaxed);
    let callback = progress
        .unmanaged_callbacks
        .get(id)
        .expect("unmanaged thread count matches scheduler configuration");
    *callback.lock().unwrap_or_else(|error| error.into_inner()) = Some(Arc::new(wakeup));
    UNMANAGED_TPD.with(|tpd| {
        *tpd.borrow_mut() = Some(UnmanagedTpd {
            progress: Arc::clone(progress),
            id,
            wakeup_request: std::array::from_fn(|ix| (ix as u64).wrapping_sub(1)),
        });
    });
    UnmanagedRegistration {
        progress: Arc::clone(progress),
        id,
        _same_thread: std::marker::PhantomData,
    }
}

/// The calling thread's registration with the runtime's thread-progress domain.
pub struct UnmanagedRegistration {
    progress: Arc<ThrProgress>,
    id: usize,
    _same_thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

/// Register an unmanaged thread for the lifetime of the returned registration.
// Port of erts/emulator/beam/erl_thr_progress.c (erts_thr_progress_register_unmanaged_thread),
// OTP-29.1.1.
pub fn erts_thr_progress_register_unmanaged_thread(
    wakeup: impl Fn() + Send + Sync + 'static,
) -> UnmanagedRegistration {
    register_unmanaged_thread(INTRNL.get().expect("thread progress initialized"), wakeup)
}

/// Hold the current progress point while looking up unreferenced data, as
/// `erts_thr_progress_unmanaged_delay()` does on managed and unmanaged threads.
#[inline]
pub fn erts_thr_progress_unmanaged_delay() -> UnmanagedDelay<'static> {
    let progress = INTRNL.get().expect("thread progress initialized");
    assert!(
        is_managed_thread_of(progress) || UNMANAGED_TPD.with(|tpd| tpd.borrow().is_some()),
        "the caller is registered with thread progress"
    );
    UnmanagedDelay::new(progress)
}

impl Drop for UnmanagedRegistration {
    fn drop(&mut self) {
        UNMANAGED_TPD.with(|tpd| {
            let mut tpd = tpd.borrow_mut();
            if tpd.as_ref().is_some_and(|tpd| tpd.id == self.id) {
                tpd.take();
            }
        });
        *self.progress.unmanaged_callbacks[self.id]
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }
}

/// Drop the calling test thread's registration (a scheduler never ends its loop).
#[cfg(test)]
pub(crate) fn unregister_managed_thread() {
    MANAGED_OF.with(|of| of.set(0));
    TPD.with(|tpd| tpd.borrow_mut().take());
}

/// Whether the calling thread is a managed thread of `progress`
/// (erts_thr_progress_is_managed_thread).
pub(crate) fn is_managed_thread_of(progress: &ThrProgress) -> bool {
    MANAGED_OF.with(Cell::get) == std::ptr::from_ref(progress) as usize
}

/// Delay thread progress while an unmanaged thread looks at memory a later operation may free;
/// a managed thread needs no delay.
///
/// Port of erts/emulator/beam/erl_thr_progress.c (erts_thr_progress_unmanaged_delay__) and
/// erl_thr_progress.h (erts_thr_progress_unmanaged_delay), OTP-29.1.1.
pub(crate) fn unmanaged_delay(progress: &ThrProgress) -> DelayHandle {
    if is_managed_thread_of(progress) {
        return DelayHandle::Managed;
    }
    let mut umrefc_ix = progress.umrefc_current.load(Ordering::Acquire);
    loop {
        progress.umrefc[umrefc_ix].fetch_add(1, Ordering::Acquire);
        let tmp_ix = progress.umrefc_current.load(Ordering::Acquire);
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
pub(crate) fn unmanaged_continue(progress: &ThrProgress, handle: DelayHandle) {
    if let DelayHandle::Unmanaged(umrefc_ix) = handle {
        unmanaged_continue_ix(progress, umrefc_ix);
    }
}

fn unmanaged_continue_ix(progress: &ThrProgress, umrefc_ix: usize) {
    let refc = progress.umrefc[umrefc_ix].fetch_sub(1, Ordering::Release) - 1;
    if refc == 0 {
        fence(Ordering::Acquire);
        let lflgs = progress.lflgs.load(Ordering::Relaxed);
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
    progress: &'a ThrProgress,
    handle: Option<DelayHandle>,
}

impl<'a> UnmanagedDelay<'a> {
    /// `erts_thr_progress_unmanaged_delay()`.
    pub(crate) fn new(progress: &'a ThrProgress) -> Self {
        Self {
            progress,
            handle: Some(unmanaged_delay(progress)),
        }
    }

    /// `erts_thr_progress_unmanaged_continue(dhndl)`.
    pub fn continue_(mut self) {
        self.end();
    }

    fn end(&mut self) {
        if let Some(handle) = self.handle.take() {
            unmanaged_continue(self.progress, handle);
        }
    }
}

impl Drop for UnmanagedDelay<'_> {
    fn drop(&mut self) {
        self.end();
    }
}

/// The scheduler's progress point: update, lead and block if requested.
// Port of erl_process.c:9857-9866 (schedule: erts_thr_progress_update and
// erts_thr_progress_leader_update), OTP-29.1.1.
///
/// `run_queue_held` is the scheduler's run queue lock analogue. Port of
/// erts/emulator/beam/erl_process.c:9857-9866 (schedule), OTP-29.1.1: `erts_thr_progress_update`
/// runs with the run queue locked; `erts_thr_progress_leader_update`, which can block the thread
/// for a thread progress blocker, and the aux work run with it unlocked, so a thief retrying this
/// victim cannot keep the blocker waiting.
pub(crate) fn scheduler_progress(managed: &ManagedThread, run_queue: &mut dyn RunQueueHold) {
    let held = run_queue.is_held();
    let mut released = false;
    {
        let tpd = &mut *managed.0.borrow_mut();
        if update(tpd) {
            run_queue.release();
            released = true;
            leader_update(tpd);
        }
    }
    if released && held {
        run_queue.reacquire();
    }
}

/// Drain ready scheduler-owned later operations from `handle_aux_work`.
// Port of erts/emulator/beam/erl_process.c:2281 (handle_thr_prgr_later_op), OTP-29.1.1.
pub(crate) fn handle_thr_prgr_later_op(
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

/// The scheduler's hold on its run queue lock across `erts_schedule`.
pub(crate) trait RunQueueHold {
    /// The scheduler holds the run queue lock now.
    fn is_held(&self) -> bool;
    /// `erts_runq_unlock`.
    fn release(&mut self);
    /// `erts_runq_lock`.
    fn reacquire(&mut self);
}

/// A thread without a run queue (tests, unmanaged callers).
impl RunQueueHold for () {
    fn is_held(&self) -> bool {
        false
    }
    fn release(&mut self) {}
    fn reacquire(&mut self) {}
}

/// Before a managed thread sleeps: it stops counting as active and waits.
// Port of erl_process.c:3576-3579 (scheduler_wait: erts_thr_progress_active(0) and
// erts_thr_progress_prepare_wait), OTP-29.1.1.
pub(crate) fn scheduler_prepare_wait() {
    with_tpd(|tpd| {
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
pub(crate) fn scheduler_finalize_wait() {
    with_tpd(|tpd| {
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
pub(crate) fn block(progress: &ThrProgress) {
    with_tpd(|tpd| {
        let tpd = tpd.filter(|tpd| std::ptr::eq(Arc::as_ptr(&tpd.progress), progress));
        thr_progress_block(progress, tpd);
    });
}

/// Release a [`block`].
// Port of erl_thr_progress.c:1441 (erts_thr_progress_unblock), OTP-29.1.1.
pub(crate) fn unblock(progress: &ThrProgress) {
    with_tpd(|tpd| {
        let tpd = tpd.filter(|tpd| std::ptr::eq(Arc::as_ptr(&tpd.progress), progress));
        thr_progress_unblock(progress, tpd);
    });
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
pub(crate) fn haw_thr_prgr_soft_wakeup(
    awdp: &mut AuxWorkLater,
    managed: &ManagedThread,
    value: u64,
) {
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
pub(crate) fn haw_thr_prgr_current_reset(awdp: &UnsafeCell<AuxWorkLater>) {
    raw::aux_work_later_current_reset(awdp);
}

/// Port of erts/emulator/beam/erl_process.c:1708 (`haw_thr_prgr_current`).
pub(crate) fn haw_thr_prgr_current(awdp: &UnsafeCell<AuxWorkLater>, progress: &ThrProgress) -> u64 {
    raw::aux_work_later_current(awdp, progress.current.load(Ordering::Acquire))
}

/// Port of erts/emulator/beam/erl_process.c:1720 (`haw_thr_prgr_current_check_progress`).
pub(crate) fn haw_thr_prgr_current_check_progress(cached: u64, progress: &ThrProgress) -> bool {
    cached != VAL_WAITING && cached != progress.current.load(Ordering::Acquire)
}

/// Port of erts/emulator/beam/erl_process.c:2351 (`erts_schedule_thr_prgr_later_op`).
#[cfg(test)]
pub(crate) fn erts_schedule_thr_prgr_later_op(
    progress: &ThrProgress,
    awdp: &mut AuxWorkLater,
    aux_work: &AtomicU32,
    later_func: fn(*mut ()),
    later_data: *mut (),
    lop: &mut ErtsThrPrgrLaterOp,
) {
    enqueue_later_op(progress, awdp, aux_work, later_func, later_data, lop, None);
}

/// Port of erts/emulator/beam/erl_process.c:2361 (`erts_schedule_thr_prgr_later_cleanup_op`).
#[cfg(test)]
pub(crate) fn erts_schedule_thr_prgr_later_cleanup_op(
    progress: &ThrProgress,
    awdp: &mut AuxWorkLater,
    aux_work: &AtomicU32,
    later_func: fn(*mut ()),
    later_data: *mut (),
    lop: &mut ErtsThrPrgrLaterOp,
    size: usize,
) {
    enqueue_later_op(
        progress,
        awdp,
        aux_work,
        later_func,
        later_data,
        lop,
        Some(size),
    );
}

// Port of erl_process.c:2324 (`enqueue_later_op`), OTP-29.1.1.
#[cfg(test)]
pub(crate) fn enqueue_later_op(
    progress: &ThrProgress,
    awdp: &mut AuxWorkLater,
    aux_work: &AtomicU32,
    later_func: fn(*mut ()),
    later_data: *mut (),
    lop: &mut ErtsThrPrgrLaterOp,
    cleanup_size: Option<usize>,
) {
    with_tpd(|tpd| {
        let Some(tpd) = tpd.filter(|tpd| std::ptr::eq(Arc::as_ptr(&tpd.progress), progress)) else {
            debug_assert!(
                false,
                "enqueue_later_op requires a normal scheduler (erts ASSERT esdp && !dirty)"
            );
            return;
        };
        // erts_thr_progress_later: read confirmed, then a full barrier, then current_to_later.
        let later = current_to_later(tpd.confirmed);
        fence(Ordering::SeqCst);
        raw::enqueue(&mut awdp.later_op.list, later, later_func, later_data, lop);
        // Port of erl_process.c:2344 (`set_aux_work_flags_wakeup_nob` in `enqueue_later_op`).
        aux_work.fetch_or(SSI_AUX_WORK_THR_PRGR_LATER_OP, Ordering::Release);
        match cleanup_size {
            Some(size) => haw_thr_prgr_later_cleanup_op_wakeup(tpd, awdp, later, size),
            None => haw_thr_prgr_wakeup(tpd, awdp, later),
        }
    });
}

/// `enqueue_later_op` of a node already packed as `LaterOpArgs` (erts dirty/non-scheduler
/// callers that first `erts_schedule_misc_aux_work`).
///
/// `poke` is `erts_sched_poke` of `set_aux_work_flags_wakeup_nob` when the later-op flag
/// was not already set.
pub(crate) fn enqueue_later_op_args(
    awdp: &mut AuxWorkLater,
    aux_work: &AtomicU32,
    poke: impl FnOnce(),
    args: raw::LaterOpArgs,
) {
    with_tpd(|tpd| {
        let Some(tpd) = tpd else {
            debug_assert!(
                false,
                "enqueue_later_op requires a normal scheduler (erts ASSERT esdp && !dirty)"
            );
            return;
        };
        // erts_thr_progress_later: read confirmed, then a full barrier, then current_to_later.
        let later = current_to_later(tpd.confirmed);
        fence(Ordering::SeqCst);
        let cleanup_size = args.size;
        args.enqueue(&mut awdp.later_op.list, later);
        // Port of erl_process.c:2344 (`set_aux_work_flags_wakeup_nob` in `enqueue_later_op`).
        let previous = aux_work.fetch_or(SSI_AUX_WORK_THR_PRGR_LATER_OP, Ordering::Release);
        if previous & SSI_AUX_WORK_THR_PRGR_LATER_OP != SSI_AUX_WORK_THR_PRGR_LATER_OP {
            poke();
        }
        match cleanup_size {
            Some(size) => haw_thr_prgr_later_cleanup_op_wakeup(tpd, awdp, later, size),
            None => haw_thr_prgr_wakeup(tpd, awdp, later),
        }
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
pub(crate) fn erts_thr_progress_later(managed: &ManagedThread) -> u64 {
    let confirmed = managed.0.borrow().confirmed;
    fence(Ordering::SeqCst);
    current_to_later(confirmed)
}

/// Whether the global thread-progress value reached `value`.
pub(crate) fn erts_thr_progress_has_reached(progress: &ThrProgress, value: u64) -> bool {
    has_reached_this(progress.current.load(Ordering::Acquire), value)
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
    let managed = with_tpd(|tpd| {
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
        with_tpd(|tpd| {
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
    use std::sync::atomic::AtomicBool;

    fn register_managed_thread(progress: &Arc<ThrProgress>, id: usize) -> ManagedThread {
        super::register_managed_thread(
            progress,
            id,
            Arc::new(ErtsSchedulerSleepInfo::new(0, crate::sched_poll_interrupt)),
        )
    }

    #[test]
    fn managed_thread_registration_waits_for_all_callbacks() {
        struct Probe {
            ssi: ErtsSchedulerSleepInfo,
            waiting: std::sync::mpsc::Sender<()>,
        }
        impl ManagedThreadCallbacks for Probe {
            fn wakeup(&self) {
                self.ssi.wakeup();
            }
            fn prepare_wait(&self) {
                self.ssi.prepare_wait();
            }
            fn wait(&self) {
                self.waiting.send(()).unwrap();
                self.ssi.wait();
            }
            fn finalize_wait(&self) {
                self.ssi.finalize_wait();
            }
        }

        let progress = progress(2);
        let (waiting, wait) = std::sync::mpsc::channel();
        let probe = Arc::new(Probe {
            ssi: ErtsSchedulerSleepInfo::new(0, crate::sched_poll_interrupt),
            waiting,
        });
        std::thread::scope(|scope| {
            let progress_ref = &progress;
            let first = scope.spawn(move || {
                let managed = register_managed_thread_with_callbacks(progress_ref, 1, true, probe);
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

    fn progress(managed: usize) -> Arc<ThrProgress> {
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
                similar_asserts::assert_eq!(sspa_current(0), 0);
                similar_asserts::assert_eq!(sspa_later(), 42);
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

    fn schedule_flag(progress: &ThrProgress, awdp: &mut AuxWorkLater, op: &mut FlagOp) {
        erts_schedule_thr_prgr_later_op(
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
        erts_schedule_thr_prgr_later_cleanup_op(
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
                    scheduler_progress(&managed, &mut ());
                }
                drain(&mut awdp, progress.current.load(Ordering::Acquire));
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
                let later = op.later_op.later;
                let before = progress.current.load(Ordering::Acquire);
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
                    scheduler_progress(&managed, &mut ());
                }
                let current = progress.current.load(Ordering::Acquire);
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
                let mut nodes = vec![ErtsThrPrgrLaterOp::new(); 403];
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
                drain(&mut awdp, progress.current.load(Ordering::Acquire));
                similar_asserts::assert_eq!(
                    CLEANED.load(Ordering::SeqCst),
                    queued / 8 + MIN_THR_PRGR_LATER_OPS
                );
                while !awdp.is_empty() {
                    drain(&mut awdp, progress.current.load(Ordering::Acquire));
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
                    scheduler_progress(&managed, &mut ());
                }
                drain(&mut awdp, progress.current.load(Ordering::Acquire));
                assert!(
                    !ran.load(Ordering::SeqCst),
                    "progress passed an unmanaged delay"
                );
                unmanaged_continue(&progress, delay);
                for _ in 0..8 {
                    scheduler_progress(&managed, &mut ());
                }
                drain(&mut awdp, progress.current.load(Ordering::Acquire));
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
                    scheduler_progress(&managed, &mut ());
                }
                while !awdp.is_empty() {
                    drain(&mut awdp, progress.current.load(Ordering::Acquire));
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
            erts_schedule_thr_prgr_later_cleanup_op(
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
                erts_schedule_thr_prgr_later_op(
                    &progress,
                    raw::aux_work_later_mut(&awdp),
                    &AUX_WORK_FLAGS,
                    parent_cb,
                    std::ptr::from_mut(&mut nest).cast(),
                    &mut nest.parent,
                );
                for _ in 0..8 {
                    scheduler_progress(&managed, &mut ());
                }
                handle_thr_prgr_later_op(
                    &awdp,
                    progress.current.load(Ordering::Acquire),
                    &AUX_WORK_FLAGS,
                );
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
                    scheduler_progress(&managed, &mut ());
                }
                handle_thr_prgr_later_op(
                    &awdp,
                    progress.current.load(Ordering::Acquire),
                    &AUX_WORK_FLAGS,
                );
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
                erts_schedule_thr_prgr_later_cleanup_op(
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
                erts_schedule_thr_prgr_later_cleanup_op(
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
                let mut parents = vec![ErtsThrPrgrLaterOp::new(); 8];
                for parent in &mut parents {
                    erts_schedule_thr_prgr_later_op(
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
                    scheduler_progress(&managed, &mut ());
                }
                while !raw::aux_work_later_ref(&awdp).is_empty() {
                    assert!(raw::list_len_matches_chain(
                        &raw::aux_work_later_ref(&awdp).later_op.list
                    ));
                    handle_thr_prgr_later_op(
                        &awdp,
                        progress.current.load(Ordering::Acquire),
                        &AUX_WORK_FLAGS,
                    );
                    for _ in 0..4 {
                        scheduler_progress(&managed, &mut ());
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
        let woke = Arc::new(AtomicBool::new(false));
        let callback_woke = Arc::clone(&woke);
        let registration = register_unmanaged_thread(&progress, move || {
            callback_woke.store(true, Ordering::SeqCst)
        });
        UNMANAGED_TPD.with(|tpd| {
            request_wakeup_unmanaged(tpd.borrow_mut().as_mut().unwrap(), 2);
        });
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let managed = register_managed_thread(&progress, 0);
                for _ in 0..8 {
                    scheduler_progress(&managed, &mut ());
                }
                unregister_managed_thread();
            });
        });
        assert!(woke.load(Ordering::SeqCst));
        drop(registration);
    }

    #[test]
    fn block_waits_for_managed_threads_at_their_progress_point() {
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
                        scheduler_progress(&managed, &mut ());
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

    /// erl_thr_progress.c block_thread waits on the blocked thread's own callbacks: the aux
    /// thread (a managed id past the schedulers) sleeps on its SSI event, the primitive its
    /// `wakeup` callback signals, so thr_progress_unblock wakes it.
    #[test]
    fn blocked_aux_thread_wakes_on_unblock() {
        let progress = Arc::new(ThrProgress::new(1));
        let stop = AtomicBool::new(false);
        let passes = AtomicU64::new(0);
        let woke = std::thread::scope(|scope| {
            scope.spawn(|| {
                let managed = register_managed_thread(&progress, 0);
                while !stop.load(Ordering::SeqCst) {
                    scheduler_progress(&managed, &mut ());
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
                progress.lflgs.fetch_and(!LFLG_BLOCK, Ordering::SeqCst);
                progress.callbacks[0]
                    .get()
                    .expect("scheduler callback installed")
                    .wakeup();
            }
            woke
        });
        assert!(
            woke,
            "the blocked aux thread missed thr_progress_unblock's wakeup"
        );
    }
}

#[cfg(test)]
mod main_status_tests {
    /// A thread is no main thread until it sets the status, which is per thread
    /// (ethr_set_main_thr_status writes its own `ethr_ts_event`).
    #[test]
    fn main_status_is_per_thread() {
        std::thread::spawn(|| {
            assert!(!super::erts_thr_get_main_status());
            super::erts_thr_set_main_status(true, 3);
            assert!(super::erts_thr_get_main_status());
            std::thread::spawn(|| assert!(!super::erts_thr_get_main_status()))
                .join()
                .unwrap();
            super::erts_thr_set_main_status(false, 0);
            assert!(!super::erts_thr_get_main_status());
        })
        .join()
        .unwrap();
    }
}
