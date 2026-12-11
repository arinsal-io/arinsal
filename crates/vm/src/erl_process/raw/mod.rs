pub use crate::proc_ref::raw::with_task_main_lock;
mod emulator;
mod ets;
mod ptab_list;
pub(crate) use ets::erts_sched_ets_tables;
pub(crate) use ptab_list::{
    PtabBifInvocation, PtabListArray, PtabListData, PtabListDeleted, PtabListWrite,
};

use super::{DirtySignalHandlers, ErtsGcInfo, ErtsSchedSuspend, SchedulerSuspend};
use arinsal_alloc::ethread::{ErtsMtx, EthrMutexGuard};
use arinsal_thr_progress::InitOnceStatic;
use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;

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
static SCHDLR_SSPND: ErtsSchedSuspend = ErtsSchedSuspend::new();

pub(super) fn schdlr_sspnd() -> &'static ErtsSchedSuspend {
    &SCHDLR_SSPND
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c:84-86 (dirty signal handlers), OTP-29.1.1.
// `None` is the NULL of `erts_dirty_process_signal_handler*` until the handlers are spawned.
static ERTS_DIRTY_PROCESS_SIGNAL_HANDLERS: InitOnceStatic<Option<DirtySignalHandlers>> =
    InitOnceStatic::with_value(None);

pub(super) fn init_dirty_signal_handlers(handlers: DirtySignalHandlers) {
    ERTS_DIRTY_PROCESS_SIGNAL_HANDLERS.init(Some(handlers));
}

pub(crate) fn dirty_signal_handlers() -> Option<&'static DirtySignalHandlers> {
    ERTS_DIRTY_PROCESS_SIGNAL_HANDLERS.get().as_ref()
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

/// `sched_thread_func(void *vesdp)`.
// Port of erts/emulator/beam/erl_process.c (sched_thread_func), OTP-29.1.1.
pub(super) extern "C" fn sched_thread_func(vesdp: *mut c_void) -> *mut c_void {
    // Alternate signal stack etc.; must be done before anything else.
    crate::sys_signals::erts_sys_scheduler_init();
    super::worker_loop(esdp_of(vesdp));
    std::ptr::null_mut()
}

/// `sched_dirty_cpu_thread_func(void *vesdp)`.
// Port of erts/emulator/beam/erl_process.c (sched_dirty_cpu_thread_func), OTP-29.1.1.
pub(super) extern "C" fn sched_dirty_cpu_thread_func(vesdp: *mut c_void) -> *mut c_void {
    // Alternate signal stack etc.; must be done before anything else.
    crate::sys_signals::erts_sys_scheduler_init();
    super::dirty_scheduler_loop(esdp_of(vesdp));
    std::ptr::null_mut()
}

/// `sched_dirty_io_thread_func(void *vesdp)`.
// Port of erts/emulator/beam/erl_process.c (sched_dirty_io_thread_func), OTP-29.1.1.
pub(super) extern "C" fn sched_dirty_io_thread_func(vesdp: *mut c_void) -> *mut c_void {
    // Alternate signal stack etc.; must be done before anything else.
    crate::sys_signals::erts_sys_scheduler_init();
    super::dirty_scheduler_loop(esdp_of(vesdp));
    std::ptr::null_mut()
}

// `ErtsSchedulerData *esdp = vesdp`.
fn esdp_of(vesdp: *mut c_void) -> &'static super::ErtsSchedulerData {
    // SAFETY: `erts_start_schedulers` is the only creator of these threads and passes an
    // `ERTS_SCHEDULER_IX` / `ERTS_DIRTY_*_SCHEDULER_IX` entry, which lives for the whole run.
    unsafe { &*vesdp.cast_const().cast::<super::ErtsSchedulerData>() }
}

/// `esdp->current_port->common.id`, read without a lock as the crash dump does (`NULL` when
/// the scheduler runs no port).
// Port of erts/emulator/beam/erl_process.c (erts_print_scheduler_info: "Current Port"),
// OTP-29.1.1.
pub(crate) fn current_port_id(esdp: &crate::ErtsSchedulerData) -> Option<arinsal_term::Term> {
    let head = esdp.current_port.get();
    // SAFETY: `esdp->current_port` points at the prefix of a live port while the scheduler
    // executes it; the crash dump reads it with the schedulers stopped by the fatal block.
    // The slot holds the port's immediate identifier.
    Some(unsafe {
        arinsal_term::Term::from_raw_bits(
            head.as_ref()?.id.load(std::sync::atomic::Ordering::Relaxed),
        )
    })
}
