//! Port of erts/emulator/beam/erl_process.c (scheduler thread-progress callbacks), OTP-29.1.1.

use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use arinsal_thr_progress::{
    ErtsThrPrgrCallbacks, ManagedThread, ThrProgress, UnmanagedRegistration,
    register_managed_thread, register_unmanaged_thread,
};

use super::{
    ErtsSchedulerSleepInfo, erts_sched_poke, thr_prgr_fin_wait, thr_prgr_prep_wait, thr_prgr_wait,
};
use crate::erl_poll::ErtsPollThread;

// Port of erl_process.c (aligned_sched_sleep_info), OTP-29.1.1.
static ALIGNED_SCHED_SLEEP_INFO: AtomicPtr<ErtsSchedulerSleepInfo> =
    AtomicPtr::new(ptr::null_mut());
static ERTS_NO_AUX_WORK_THREADS: AtomicUsize = AtomicUsize::new(0);

type Sleeper = &'static ErtsSchedulerSleepInfo;

#[derive(Default)]
pub(super) struct SleepListLinks {
    next: AtomicPtr<ErtsSchedulerSleepInfo>,
    prev: AtomicPtr<ErtsSchedulerSleepInfo>,
}

fn linked(link: &AtomicPtr<ErtsSchedulerSleepInfo>) -> Option<Sleeper> {
    // SAFETY: every non-null link was set from a process-lifetime SSI reference.
    unsafe { link.load(Ordering::Relaxed).as_ref() }
}

fn set_link(link: &AtomicPtr<ErtsSchedulerSleepInfo>, ssi: Option<Sleeper>) {
    link.store(
        ssi.map_or(ptr::null_mut(), |ssi| ptr::from_ref(ssi).cast_mut()),
        Ordering::Relaxed,
    );
}

/// `ErtsRunQueue.sleepers`: the dirty queue's mutex and circular SSI list.
// Port of erts/emulator/beam/erl_process.h (ErtsSchedulerSleepList), OTP-29.1.1.
#[derive(Default)]
pub struct ErtsSchedulerSleepList(Mutex<Option<Sleeper>>);

impl ErtsSchedulerSleepList {
    /// Join while holding the run queue lock. The entry after the head slept most recently.
    // Port of erts/emulator/beam/erl_process.c (scheduler_wait), OTP-29.1.1.
    pub fn insert(&self, ssi: Sleeper) {
        let mut list = self.0.lock().unwrap();
        debug_assert!(linked(&ssi.links.next).is_none() && linked(&ssi.links.prev).is_none());
        if let Some(head) = *list {
            let next = linked(&head.links.next).unwrap();
            set_link(&ssi.links.prev, Some(head));
            set_link(&ssi.links.next, Some(next));
            set_link(&head.links.next, Some(ssi));
            set_link(&next.links.prev, Some(ssi));
        } else {
            set_link(&ssi.links.next, Some(ssi));
            set_link(&ssi.links.prev, Some(ssi));
            *list = Some(ssi);
        }
    }

    /// Detach the sleeper selected by `wake_dirty_scheduler`. The caller wakes it unlocked.
    // Port of erts/emulator/beam/erl_process.c (wake_dirty_scheduler), OTP-29.1.1.
    pub fn pop(&self) -> Option<Sleeper> {
        let mut list = self.0.lock().unwrap();
        let head = (*list)?;
        let ssi = linked(&head.links.next).unwrap();
        self.unlink(&mut list, ssi, linked(&ssi.links.next).unwrap());
        Some(ssi)
    }

    /// Remove the scheduler on return from `scheduler_wait` if a waker left it linked.
    // Port of erts/emulator/beam/erl_process.c (scheduler_wait), OTP-29.1.1.
    pub fn remove(&self, ssi: Sleeper) {
        let mut list = self.0.lock().unwrap();
        if let Some(next) = linked(&ssi.links.next) {
            self.unlink(&mut list, ssi, next);
        }
    }

    fn unlink(&self, list: &mut Option<Sleeper>, ssi: Sleeper, next: Sleeper) {
        if ptr::eq(ssi, next) {
            *list = None;
        } else {
            if list.is_some_and(|head| ptr::eq(head, ssi)) {
                *list = Some(next);
            }
            let prev = linked(&ssi.links.prev).unwrap();
            set_link(&prev.links.next, Some(next));
            set_link(&next.links.prev, Some(prev));
        }
        set_link(&ssi.links.next, None);
        set_link(&ssi.links.prev, None);
    }
}

/// Allocate the standard aux, normal scheduler and extra aux SSI entries for process lifetime.
// Port of erl_process.c (erts_init_scheduling), OTP-29.1.1.
pub fn init_sched_sleep_info(
    schedulers: usize,
    dirty_allocators: usize,
) -> &'static [ErtsSchedulerSleepInfo] {
    let count = 1 + schedulers + dirty_allocators;
    let entries = Box::leak(
        (0..count)
            .map(|_| ErtsSchedulerSleepInfo::new(0))
            .collect::<Box<[_]>>(),
    );
    let aligned = entries.as_mut_ptr().wrapping_add(1);
    assert!(
        ERTS_NO_AUX_WORK_THREADS
            .compare_exchange(0, count, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok(),
        "scheduler sleep info is initialized once per OS process, as in erts"
    );
    ALIGNED_SCHED_SLEEP_INFO.store(aligned, Ordering::Release);
    aligned_sched_sleep_info()
}

/// All SSI entries in aux-work TID order, including the standard aux thread at TID zero.
pub fn aligned_sched_sleep_info() -> &'static [ErtsSchedulerSleepInfo] {
    let aligned = ALIGNED_SCHED_SLEEP_INFO.load(Ordering::Acquire);
    if aligned.is_null() {
        return &[];
    }
    let len = ERTS_NO_AUX_WORK_THREADS.load(Ordering::Relaxed);
    // SAFETY: init_sched_sleep_info publishes the second element of a permanent allocation
    // containing len initialized entries. The array remains immutable except for its atomics.
    unsafe { std::slice::from_raw_parts(aligned.sub(1), len) }
}

pub(super) fn poll_thread(ssi: &ErtsSchedulerSleepInfo) -> Option<&'static ErtsPollThread> {
    // SAFETY: SSI is initially unbound and set_poll_thread only stores process-lifetime records.
    unsafe { ssi.psi.load(Ordering::Acquire).as_ref() }
}

// Port of erl_process.c (thr_prgr_wakeup), OTP-29.1.1.
unsafe fn wakeup(arg: *mut c_void) {
    // SAFETY: A non-null argument is the process-lifetime SSI of the registered scheduler.
    // The unmanaged registration may have cleared its argument when a wakeup was queued.
    if let Some(ssi) = unsafe { arg.cast::<ErtsSchedulerSleepInfo>().as_ref() } {
        erts_sched_poke(ssi);
    }
}

// Port of erl_process.c (thr_prgr_prep_wait), OTP-29.1.1.
unsafe fn prepare_wait(arg: *mut c_void) {
    // SAFETY: Only the managed scheduler uses this callback, with its initialized SSI.
    thr_prgr_prep_wait(unsafe { &*arg.cast::<ErtsSchedulerSleepInfo>() });
}

// Port of erl_process.c (thr_prgr_wait), OTP-29.1.1.
unsafe fn wait(arg: *mut c_void) {
    // SAFETY: Only the managed scheduler uses this callback, with its initialized SSI.
    thr_prgr_wait(unsafe { &*arg.cast::<ErtsSchedulerSleepInfo>() });
}

// Port of erl_process.c (thr_prgr_fin_wait), OTP-29.1.1.
unsafe fn finalize_wait(arg: *mut c_void) {
    // SAFETY: Only the managed scheduler uses this callback, with its initialized SSI.
    thr_prgr_fin_wait(unsafe { &*arg.cast::<ErtsSchedulerSleepInfo>() });
}

// Port of erl_process.c (sched_thread_func, aux_thread), OTP-29.1.1.
/// Register a scheduler or aux thread as a managed thread.
pub fn register_managed(
    progress: &Arc<ThrProgress>,
    ssi: &'static ErtsSchedulerSleepInfo,
    scheduler_id: Option<usize>,
    pref_wakeup: bool,
) -> ManagedThread {
    let callbacks = ErtsThrPrgrCallbacks {
        arg: ptr::from_ref(ssi).cast_mut().cast(),
        wakeup: Some(wakeup),
        prepare_wait: Some(prepare_wait),
        wait: Some(wait),
        finalize_wait: Some(finalize_wait),
    };
    // SAFETY: Startup gives each scheduler its unique number and waits at registration
    // before scheduling work. SSI storage remains alive for every callback invocation.
    unsafe { register_managed_thread(progress, scheduler_id, callbacks, pref_wakeup, false) }
}

// Port of erl_process.c (sched_dirty_cpu_thread_func, sched_dirty_io_thread_func), OTP-29.1.1.
/// Register a dirty scheduler as an unmanaged thread.
pub fn register_unmanaged(
    progress: &Arc<ThrProgress>,
    ssi: &'static ErtsSchedulerSleepInfo,
) -> UnmanagedRegistration {
    let callbacks = ErtsThrPrgrCallbacks::unmanaged(ptr::from_ref(ssi).cast_mut().cast(), wakeup);
    // SAFETY: The permanent SSI is valid for outstanding wakeups and wakeup accepts null.
    unsafe { register_unmanaged_thread(progress, callbacks) }
}
