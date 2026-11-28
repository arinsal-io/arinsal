//! Raw thread-specific slot of `erts_sched_data_key`.
// Port of erts/emulator/beam/erl_process.h (erts_get_scheduler_data), OTP-29.1.1.

use crate::{ErtsSchedulerData, Task};
use arinsal_erts_process::sched_data_key;
use std::any::TypeId;
use std::cell::{Cell, UnsafeCell};
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) use arinsal_erts_process::sched_data_key::Previous;

/// The permanent cache-aligned entry for a normal scheduler.
// Port of erts/emulator/beam/erl_process.c (erts_aligned_scheduler_data,
// erts_init_scheduling), OTP-29.1.1.
#[repr(C, align(64))]
pub(crate) struct SchedulerSlot<T: Task> {
    data: UnsafeCell<MaybeUninit<ErtsSchedulerData<T>>>,
    initialized: AtomicBool,
}

// SAFETY: the slot has permanent storage and one initializing scheduler. Other threads get
// only a raw pointer after publication and use it for atomic or thread-progress-protected reads.
unsafe impl<T: Task> Sync for SchedulerSlot<T> {}

impl<T: Task> SchedulerSlot<T> {
    pub(crate) fn allocate(count: usize) -> &'static [Self] {
        Box::leak(
            (0..count)
                .map(|_| Self {
                    data: UnsafeCell::new(MaybeUninit::uninit()),
                    initialized: AtomicBool::new(false),
                })
                .collect(),
        )
    }

    pub(crate) fn init(&'static self, data: ErtsSchedulerData<T>) -> &'static ErtsSchedulerData<T> {
        debug_assert!(!self.initialized.load(Ordering::Relaxed));
        let ptr = self.data.get().cast::<ErtsSchedulerData<T>>();
        // SAFETY: each normal scheduler initializes its unique slot before entering its loop.
        let esdp = unsafe {
            ptr.write(data);
            &*ptr
        };
        // init_canceled_queue links its embedded marker at its final address.
        esdp.timer_wheel
            .as_ref()
            .expect("normal scheduler timer service")
            .canceled_queue
            .init(esdp.run_queue.progress.current_value());
        self.initialized.store(true, Ordering::Release);
        esdp
    }

    pub(crate) fn get(&self) -> *const ErtsSchedulerData<T> {
        if self.initialized.load(Ordering::Acquire) {
            self.data.get().cast()
        } else {
            std::ptr::null()
        }
    }

    pub(crate) fn reductions(&self) -> u64 {
        let esdp = self.get();
        if esdp.is_null() {
            return 0;
        }
        // SAFETY: get acquired publication of this permanent slot. Only the atomic field is read.
        unsafe { (*esdp).common.reductions.load(Ordering::Relaxed) }
    }
}

pub(super) fn set<T: Task>(esdp: &ErtsSchedulerData<T>) -> Previous {
    debug_assert_eq!(std::mem::offset_of!(ErtsSchedulerData<T>, common), 0);
    // SAFETY: common is the first field of the repr(C) scheduler data, which stays
    // at this address until its thread drops the binding.
    unsafe { sched_data_key::set(std::ptr::from_ref(esdp).cast(), TypeId::of::<T>()) }
}

pub(super) fn restore(previous: &Previous) {
    // SAFETY: the scheduler's stack guard restores its TLS binding on the same thread.
    unsafe { sched_data_key::restore(previous) }
}

#[inline]
pub(super) fn with<T: Task, R>(f: impl for<'a> FnOnce(&'a ErtsSchedulerData<T>) -> R) -> Option<R> {
    let data = sched_data_key::typed_data(TypeId::of::<T>());
    // SAFETY: `SchedDataKey::set` stored the address of an `ErtsSchedulerData<T>` (the type
    // id matches) that its scheduler thread keeps in place, reached only by shared reference,
    // until the guard's drop clears this slot; the slot is thread-local, so the data belongs
    // to the calling thread. The reference cannot outlive `f`.
    unsafe { data.cast::<ErtsSchedulerData<T>>().as_ref() }.map(f)
}

/// `p->scheduler_data`: the address of the scheduler data of the normal scheduler running
/// the process, or null.
pub struct ProcSchedData<T: Task>(Cell<*const ErtsSchedulerData<T>>);

impl<T: Task> ProcSchedData<T> {
    pub(super) const fn null() -> Self {
        Self(Cell::new(std::ptr::null()))
    }

    pub(super) fn set(&self, esdp: Option<&ErtsSchedulerData<T>>) {
        self.0
            .set(esdp.map_or(std::ptr::null(), std::ptr::from_ref));
    }

    pub(super) fn is_set(&self) -> bool {
        !self.0.get().is_null()
    }

    /// The value of `p->scheduler_data`, to reach the scheduler data after the borrow of the
    /// process ends (the C caller of `erts_schedule` holds only `Process *`).
    pub fn addr(&self) -> SchedDataAddr<T> {
        SchedDataAddr(self.0.get())
    }
}

/// A value read from `p->scheduler_data` (possibly null).
pub struct SchedDataAddr<T: Task>(*const ErtsSchedulerData<T>);

impl<T: Task> Clone for SchedDataAddr<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: Task> Copy for SchedDataAddr<T> {}

/// Runs `f` on the scheduler data at `data`, or returns `None` when it is null.
#[inline]
pub(super) fn with_addr<T: Task, R>(
    data: SchedDataAddr<T>,
    f: impl for<'a> FnOnce(&'a ErtsSchedulerData<T>) -> R,
) -> Option<R> {
    if data.0.is_null() {
        return None;
    }
    // SAFETY: a `SchedDataAddr` is only read from `p->scheduler_data` (`ProcSchedData::addr`),
    // which `set` stores at the schedule-in of a slice (erts_schedule) and clears at its
    // schedule-out; the process is reached only by the code of its slice on that scheduler
    // thread, which keeps its data in place, reached only by shared reference, for its whole
    // life. The reference cannot outlive `f`.
    Some(f(unsafe { &*data.0 }))
}

/// Runs `f` on `c_p` and the scheduler data `c_p->scheduler_data` points to, or returns
/// `None` when it is null.
#[inline]
pub(super) fn with_proc<T: Task, R, F>(c_p: &mut T, f: F) -> Result<R, F>
where
    F: for<'a> FnOnce(&mut T, &'a ErtsSchedulerData<T>) -> R,
{
    let data = c_p
        .scheduler_data()
        .map_or(std::ptr::null(), |slot| slot.0.get());
    if data.is_null() {
        return Err(f);
    }
    // SAFETY: `set` stored the address of the scheduler data of the normal scheduler that
    // runs the process, at schedule-in of its slice (erts_schedule), and clears it at the
    // schedule-out of that slice. The scheduler thread keeps that data in place, reached only
    // by shared reference, for its whole life; the process is reached here only by the code
    // of its slice on that thread, so the data is live. The reference cannot outlive `f`.
    Ok(f(c_p, unsafe { &*data }))
}

/// The shared-access form of `erts_proc_sched_data(c_p)`.
#[inline]
pub(super) fn with_proc_ref<T: Task, R, F>(c_p: &T, f: F) -> Result<R, F>
where
    F: for<'a> FnOnce(&'a ErtsSchedulerData<T>) -> R,
{
    let data = c_p
        .scheduler_data()
        .map_or(SchedDataAddr(std::ptr::null()), ProcSchedData::addr);
    if data.0.is_null() {
        return Err(f);
    }
    Ok(with_addr(data, f).expect("p->scheduler_data is set"))
}
