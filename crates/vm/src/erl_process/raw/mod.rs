pub use crate::proc_ref::raw::with_task_main_lock;
mod ets;

use super::{DirtySignalHandlers, ErtsGcInfo, ErtsSchedSuspend, SchedulerSuspend};
use arinsal_alloc::ethread::{ErtsMtx, EthrMutexGuard};
use std::cell::UnsafeCell;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicPtr, Ordering};

// Port of erts/emulator/beam/erl_gc.c:198-201 (dirty_gc), OTP-29.1.1.
struct DirtyGc {
    mtx: ErtsMtx,
    info: UnsafeCell<ErtsGcInfo>,
}

// SAFETY: every access to `info` holds `mtx`.
unsafe impl Sync for DirtyGc {}

static DIRTY_GC: DirtyGc = DirtyGc {
    mtx: ErtsMtx::new(),
    info: UnsafeCell::new(ErtsGcInfo {
        reclaimed: 0,
        garbage_cols: 0,
    }),
};

/// Runs `f` on `dirty_gc.info` under `dirty_gc.mtx`.
// Port of erts/emulator/beam/erl_gc.c:922-927 (garbage_collect) and 3571-3576
// (reply_gc_info), OTP-29.1.1.
pub(super) fn with_dirty_gc<R>(f: impl FnOnce(&mut ErtsGcInfo) -> R) -> R {
    let _held = Pin::static_ref(&DIRTY_GC.mtx).lock();
    // SAFETY: `_held` excludes every other access to the dirty GC totals.
    f(unsafe { &mut *DIRTY_GC.info.get() })
}

/// `schdlr_sspnd.mtx` and the suspend state it protects.
// Port of erts/emulator/beam/erl_process.c:196 (schdlr_sspnd.mtx), OTP-29.1.1.
pub(super) struct SchdlrSspndMtx {
    mtx: ErtsMtx,
    state: UnsafeCell<SchedulerSuspend>,
}

// SAFETY: every access to the suspend state holds `mtx`.
unsafe impl Sync for SchdlrSspndMtx {}

/// The suspend state under `schdlr_sspnd.mtx`.
pub(super) struct SchdlrSspndLocked {
    _held: EthrMutexGuard<'static>,
    state: *mut SchedulerSuspend,
}

impl SchdlrSspndMtx {
    // Port of erts/emulator/beam/erl_process.c (erts_init_scheduling: erts_mtx_init of
    // schdlr_sspnd.mtx), OTP-29.1.1.
    pub(super) const fn new(state: SchedulerSuspend) -> Self {
        Self {
            mtx: ErtsMtx::new(),
            state: UnsafeCell::new(state),
        }
    }

    /// `erts_mtx_lock(&schdlr_sspnd.mtx)`.
    pub(super) fn lock(&'static self) -> SchdlrSspndLocked {
        SchdlrSspndLocked {
            _held: Pin::static_ref(&self.mtx).lock(),
            state: self.state.get(),
        }
    }
}

impl Deref for SchdlrSspndLocked {
    type Target = SchedulerSuspend;

    fn deref(&self) -> &Self::Target {
        // SAFETY: `_held` excludes every other access to the suspend state.
        unsafe { &*self.state }
    }
}

impl DerefMut for SchdlrSspndLocked {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: `_held` and the exclusive guard borrow make this the only reference.
        unsafe { &mut *self.state }
    }
}

// Port of erts/emulator/beam/erl_process.c:196 (schdlr_sspnd), OTP-29.1.1.
static SCHDLR_SSPND: OnceLock<AtomicPtr<()>> = OnceLock::new();

pub(super) fn init_scheduler_suspend(state: ErtsSchedSuspend) {
    let ptr = std::ptr::from_mut(Box::leak(Box::new(state))).cast();
    assert!(SCHDLR_SSPND.set(AtomicPtr::new(ptr)).is_ok());
}

pub(super) fn schdlr_sspnd() -> &'static ErtsSchedSuspend {
    let state = SCHDLR_SSPND
        .get()
        .expect("scheduler suspend state initialized");
    // SAFETY: the single runtime installed a permanent ErtsSchedSuspend at startup. Its mutex serializes all access to the process lists and counts.
    unsafe { &*state.load(Ordering::Relaxed).cast::<ErtsSchedSuspend>() }
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c:84-86 (dirty signal handlers), OTP-29.1.1.
static ERTS_DIRTY_PROCESS_SIGNAL_HANDLERS: OnceLock<AtomicPtr<()>> = OnceLock::new();

pub(super) fn init_dirty_signal_handlers(handlers: DirtySignalHandlers) {
    let ptr = std::ptr::from_mut(Box::leak(Box::new(handlers))).cast();
    assert!(
        ERTS_DIRTY_PROCESS_SIGNAL_HANDLERS
            .set(AtomicPtr::new(ptr))
            .is_ok()
    );
}

pub(super) fn dirty_signal_handlers() -> Option<&'static DirtySignalHandlers> {
    let handlers = ERTS_DIRTY_PROCESS_SIGNAL_HANDLERS.get()?;
    // SAFETY: startup published a permanent block . Its three
    // references keep the dirty-system-process targets live for the lifetime of the runtime.
    Some(unsafe {
        &*handlers
            .load(Ordering::Relaxed)
            .cast::<DirtySignalHandlers>()
    })
}

// Port of erts/emulator/beam/erl_threads.h (erts_rwmtx_set_reader_group), OTP-29.1.1.
pub(super) fn erts_rwmtx_set_reader_group(group: usize) {
    let group = u16::try_from(group).expect("reader group fits the ethread index");
    // SAFETY: scheduler bind callbacks run between slices and hold no ethread rwmutex.
    unsafe { arinsal_alloc::ethread::ethr_rwmutex_set_reader_group(group) }
        .expect("scheduler reader group");
}

// Port of erts/emulator/beam/erl_threads.h (erts_thr_set_main_status), OTP-29.1.1.
pub(super) fn erts_thr_set_main_status(on: bool, no: usize) {
    let index = if on {
        u16::try_from(no).expect("scheduler number fits the ethread index")
    } else {
        0
    };
    // SAFETY: each normal scheduler owns its index. The lifecycle call sites hold no
    // ethread rwmutex while switching between the scheduler's private slot and slot zero.
    unsafe { arinsal_alloc::ethread::ethr_set_main_thread_status(on, index) }
        .expect("scheduler main-thread status");
}
