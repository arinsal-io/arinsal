//! Raw thread-specific slot of `erts_sched_data_key`.
// Port of erts/emulator/beam/erl_process.h (erts_get_scheduler_data), OTP-29.1.1.

use crate::{ErtsSchedulerData, Task};
use arinsal_erts_process::sched_data_key;
use std::any::TypeId;
use std::cell::{Cell, UnsafeCell};
use std::mem::MaybeUninit;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

pub(super) use arinsal_erts_process::sched_data_key::Previous;

/// A permanent cache-aligned entry of the normal or dirty scheduler data.
// Port of erts/emulator/beam/erl_process.c (erts_aligned_scheduler_data,
// erts_init_scheduling), OTP-29.1.1.
#[repr(C, align(64))]
pub(crate) struct SchedulerSlot<T: Task> {
    data: UnsafeCell<MaybeUninit<ErtsSchedulerData<T>>>,
    initialized: AtomicBool,
}

// Port of erts/emulator/beam/erl_process.c (erts_aligned_scheduler_data), OTP-29.1.1.
static ALIGNED_SCHEDULER_DATA: OnceLock<(TypeId, AtomicPtr<()>, usize)> = OnceLock::new();

// SAFETY: the slot has permanent storage and is initialized once at boot. Cross-thread
// reads use the immutable SSI pointer, atomics or thread-progress-protected fields.
unsafe impl<T: Task> Sync for SchedulerSlot<T> {}

impl<T: Task> SchedulerSlot<T> {
    /// Publish the permanent array allocated for the normal schedulers.
    pub(crate) fn init_normal(count: usize) -> &'static [Self] {
        let slots = Self::allocate(count);
        assert!(
            ALIGNED_SCHEDULER_DATA
                .set((
                    TypeId::of::<T>(),
                    AtomicPtr::new(slots.as_ptr().cast_mut().cast()),
                    count,
                ))
                .is_ok(),
            "normal scheduler data is initialized once per OS process"
        );
        slots
    }

    /// The process-wide array used by `ERTS_SCHEDULER_IX`.
    pub(crate) fn normal_schedulers() -> &'static [Self] {
        let (task, data, count) = ALIGNED_SCHEDULER_DATA
            .get()
            .expect("normal scheduler data is initialized");
        assert_eq!(*task, TypeId::of::<T>());
        // SAFETY: init_normal published count slots of the checked task type. The array
        // has process lifetime and each slot synchronizes access to its scheduler data.
        unsafe { std::slice::from_raw_parts(data.load(Ordering::Relaxed).cast::<Self>(), *count) }
    }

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
        // SAFETY: erts_init_scheduling initializes each slot once before any scheduler starts.
        let esdp = unsafe {
            ptr.write(data);
            &*ptr
        };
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
        self.data()
            .map_or(0, |esdp| esdp.common.reductions.load(Ordering::Relaxed))
    }

    /// `rq->scheduler->ssi` is immutable after `init_scheduler_data`.
    pub(crate) fn ssi(&self) -> &'static arinsal_erts_process::ssi::ErtsSchedulerSleepInfo {
        self.data().expect("initialized scheduler data").ssi
    }

    pub(crate) fn sched_type(&self) -> crate::SchedulerType {
        self.data().expect("initialized scheduler data").sched_type
    }

    /// `read_dirty_sched_wall_time` reads only the dirty scheduler's atomic counters.
    pub(crate) fn dirty_wall_time(&self) -> &crate::erl_process::DirtySchedulerWallTime {
        match &self
            .data()
            .expect("initialized scheduler data")
            .sched_wall_time
        {
            crate::erl_process::SchedulerWallTimeData::Dirty(wall_time) => wall_time,
            crate::erl_process::SchedulerWallTimeData::Normal(_) => {
                unreachable!("dirty scheduler data")
            }
        }
    }

    /// Entry of the thread created with this scheduler data in `erts_start_schedulers`.
    pub(crate) fn run_normal(&'static self) {
        let esdp = self.data().expect("initialized scheduler data");
        crate::erl_process::worker_loop(esdp, esdp.worker.unwrap());
    }

    /// Entry of the dirty thread created with this scheduler data in `erts_start_schedulers`.
    pub(crate) fn run_dirty(&'static self) {
        crate::erl_process::dirty_scheduler_loop(self.data().expect("initialized scheduler data"));
    }

    pub(crate) fn data(&self) -> Option<&ErtsSchedulerData<T>> {
        // SAFETY: get acquired publication of this permanent slot. Cross-thread methods only
        // read immutable or atomic fields. `run` is called once, by the owning scheduler.
        unsafe { self.get().as_ref() }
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

/// The address of a scheduler's data (possibly null).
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
    // SAFETY: a non-null address comes from the current thread's typed TSD or from
    // `p->scheduler_data`, which is set for a normal slice and cleared at schedule-out.
    // Both name the calling scheduler's live, shared data. The reference cannot outlive `f`.
    Some(f(unsafe { &*data.0 }))
}

/// Select the scheduler of a running process before entering the caller's operation.
// Port of erts/emulator/beam/erl_process.h:2595 (erts_proc_sched_data), OTP-29.1.1.
#[inline]
pub(super) fn proc_sched_data<T: Task>(field: Option<&ProcSchedData<T>>) -> SchedDataAddr<T> {
    let data = field.map_or(SchedDataAddr(std::ptr::null()), ProcSchedData::addr);
    if data.0.is_null() {
        SchedDataAddr(sched_data_key::typed_data(TypeId::of::<T>()).cast())
    } else {
        data
    }
}
