//! Port of erts/emulator/beam/erl_process.c (scheduler thread-progress callbacks), OTP-29.1.1.

use std::ffi::c_void;
use std::pin::Pin;
use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

use arinsal_thr_progress::ethread::ErtsMtx;
use arinsal_thr_progress::{
    ErtsThrPrgrCallbacks, ErtsThrPrgrData, UnmanagedRegistration,
    erts_thr_progress_register_managed_thread, erts_thr_progress_register_unmanaged_thread,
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

/// `ssi->next` and `ssi->prev`, guarded by the sleep list's `lock`.
#[derive(Default)]
pub(super) struct SleepListLinks {
    next: AtomicPtr<ErtsSchedulerSleepInfo>,
    prev: AtomicPtr<ErtsSchedulerSleepInfo>,
}

fn linked(link: &AtomicPtr<ErtsSchedulerSleepInfo>) -> Option<Sleeper> {
    // SAFETY: every non-null link (and list head) was set from a process-lifetime SSI reference.
    unsafe { link.load(Ordering::Relaxed).as_ref() }
}

fn set_link(link: &AtomicPtr<ErtsSchedulerSleepInfo>, ssi: Option<Sleeper>) {
    link.store(
        ssi.map_or(ptr::null_mut(), |ssi| ptr::from_ref(ssi).cast_mut()),
        Ordering::Relaxed,
    );
}

/// `ErtsRunQueue.sleepers`: the dirty run queue's sleep-list lock and its circular LIFO list of
/// sleeping schedulers, linked through `ssi->next`/`ssi->prev`.
// Port of erts/emulator/beam/erl_process.h:357-360 (ErtsSchedulerSleepList), OTP-29.1.1.
#[derive(Default)]
pub struct ErtsSchedulerSleepList {
    /// `lock`: the `erts_mtx_t` "dirty_run_queue_sleep_list" (erl_process.c:6150).
    lock: ErtsMtx,
    /// `list`: the most recent sleeper ("points to last out"), guarded by `lock`.
    list: AtomicPtr<ErtsSchedulerSleepInfo>,
}

impl ErtsSchedulerSleepList {
    /// Join the list on entry to `scheduler_wait` of a dirty scheduler, with the run queue
    /// locked.
    // Port of erts/emulator/beam/erl_process.c:3470-3486 (scheduler_wait), OTP-29.1.1.
    pub fn insert(&'static self, ssi: Sleeper) {
        let _lock = Pin::static_ref(&self.lock).lock();
        debug_assert!(linked(&ssi.links.next).is_none()); // Not in sleepers list
        debug_assert!(linked(&ssi.links.prev).is_none());
        match linked(&self.list) {
            None => {
                set_link(&ssi.links.next, Some(ssi));
                set_link(&ssi.links.prev, Some(ssi));
                set_link(&self.list, Some(ssi));
            }
            Some(list) => {
                let next = linked(&list.links.next).unwrap();
                set_link(&ssi.links.prev, Some(list));
                set_link(&ssi.links.next, Some(next));
                set_link(&list.links.next, Some(ssi));
                set_link(&next.links.prev, Some(ssi));
            }
        }
    }

    /// Unlink the first-out sleeper (`lo_ssi->next`) for `wake_dirty_scheduler`; the caller
    /// wakes it after the lock is released, or wakes `rq->scheduler` on `None`.
    // Port of erts/emulator/beam/erl_process.c:3746-3784 (wake_dirty_scheduler), OTP-29.1.1.
    pub fn pop(&'static self) -> Option<Sleeper> {
        let _lock = Pin::static_ref(&self.lock).lock();
        let lo_ssi = linked(&self.list)?;
        let fo_ssi = linked(&lo_ssi.links.next).unwrap();
        debug_assert!(linked(&fo_ssi.links.prev).is_some_and(|prev| ptr::eq(prev, lo_ssi)));
        if ptr::eq(fo_ssi, lo_ssi) {
            debug_assert!(linked(&lo_ssi.links.prev).is_some_and(|prev| ptr::eq(prev, lo_ssi)));
            set_link(&self.list, None);
        } else {
            let fo_next = linked(&fo_ssi.links.next).unwrap();
            set_link(&lo_ssi.links.next, Some(fo_next));
            set_link(&fo_next.links.prev, linked(&fo_ssi.links.prev));
        }
        set_link(&fo_ssi.links.next, None);
        set_link(&fo_ssi.links.prev, None);
        Some(fo_ssi)
    }

    /// Leave the list on return from `scheduler_wait` if no waker unlinked this scheduler.
    // Port of erts/emulator/beam/erl_process.c:3637-3658 (scheduler_wait), OTP-29.1.1.
    pub fn remove(&'static self, ssi: Sleeper) {
        let _lock = Pin::static_ref(&self.lock).lock();
        if let Some(next) = linked(&ssi.links.next) {
            // Still in list...
            let prev = linked(&ssi.links.prev).unwrap();
            if ptr::eq(next, ssi) {
                debug_assert!(linked(&self.list).is_some_and(|list| ptr::eq(list, ssi)));
                debug_assert!(ptr::eq(prev, ssi));
                set_link(&self.list, None);
            } else {
                debug_assert!(!ptr::eq(prev, ssi));
                if linked(&self.list).is_some_and(|list| ptr::eq(list, ssi)) {
                    set_link(&self.list, Some(next));
                }
                set_link(&prev.links.next, Some(next));
                set_link(&next.links.prev, Some(prev));
            }
            set_link(&ssi.links.next, None);
            set_link(&ssi.links.prev, None);
        }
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
    ssi: &'static ErtsSchedulerSleepInfo,
    esdp: Option<(&'static ErtsThrPrgrData, usize)>,
    pref_wakeup: bool,
) -> &'static ErtsThrPrgrData {
    let callbacks = ErtsThrPrgrCallbacks {
        arg: ptr::from_ref(ssi).cast_mut().cast(),
        wakeup: Some(wakeup),
        prepare_wait: Some(prepare_wait),
        wait: Some(wait),
        finalize_wait: Some(finalize_wait),
    };
    // SAFETY: Startup gives each scheduler its unique number and waits at registration
    // before scheduling work. SSI storage remains alive for every callback invocation.
    unsafe { erts_thr_progress_register_managed_thread(esdp, callbacks, pref_wakeup, false) }
}

// Port of erl_process.c (sched_dirty_cpu_thread_func, sched_dirty_io_thread_func), OTP-29.1.1.
/// Register a dirty scheduler as an unmanaged thread.
pub fn register_unmanaged(ssi: &'static ErtsSchedulerSleepInfo) -> UnmanagedRegistration {
    let callbacks = ErtsThrPrgrCallbacks::unmanaged(ptr::from_ref(ssi).cast_mut().cast(), wakeup);
    // SAFETY: The permanent SSI is valid for outstanding wakeups and wakeup accepts null.
    unsafe { erts_thr_progress_register_unmanaged_thread(callbacks) }
}
