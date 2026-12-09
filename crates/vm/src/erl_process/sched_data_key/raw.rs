//! Raw thread-specific slot of `erts_sched_data_key` and permanent cache-aligned
//! `erts_aligned_scheduler_data` / `erts_aligned_dirty_*_scheduler_data` arrays.
// Port of erts/emulator/beam/erl_process.h:752-760, 1869-1877 (`ErtsAlignedSchedulerData`,
// `ERTS_SCHEDULER_IX`, `ERTS_DIRTY_CPU_SCHEDULER_IX`, `ERTS_DIRTY_IO_SCHEDULER_IX`,
// `erts_get_scheduler_data`) and erl_process.c:6276-6316 (`erts_init_scheduling`), OTP-29.1.1.

use crate::ErtsSchedulerData;
use std::cell::Cell;
use std::sync::OnceLock;

// Port of erts/emulator/beam/erl_process.c (`erts_tsd_key_t erts_sched_data_key`): the
// `ErtsSchedulerData *` of the calling scheduler thread, NULL on any other thread.
thread_local! {
    static ERTS_SCHED_DATA_KEY: Cell<*const ErtsSchedulerData> =
        const { Cell::new(std::ptr::null()) };
}

/// The scheduler data that was bound before the current binding.
pub(crate) struct Previous(*const ErtsSchedulerData);

/// `erts_tsd_get(erts_sched_data_key)`.
#[inline(always)]
fn data() -> *const ErtsSchedulerData {
    ERTS_SCHED_DATA_KEY.with(Cell::get)
}

// SAFETY: `ErtsSchedulerData` entries live permanently in `erts_aligned_*scheduler_data`
// initialized before any scheduler thread starts. Per-thread `Cell` fields are touched only
// by the owning scheduler thread; cross-thread readers access only immutable pointers,
// atomics, or thread-progress-protected fields.
unsafe impl Sync for ErtsSchedulerData {}
// SAFETY: constructed in `erts_init_scheduling` before being handed to its scheduler thread.
unsafe impl Send for ErtsSchedulerData {}

// Port of erts/emulator/beam/erl_process.h:757-759, OTP-29.1.1.
static ERTS_ALIGNED_SCHEDULER_DATA: OnceLock<&'static [ErtsSchedulerData]> = OnceLock::new();
static ERTS_ALIGNED_DIRTY_CPU_SCHEDULER_DATA: OnceLock<&'static [ErtsSchedulerData]> =
    OnceLock::new();
static ERTS_ALIGNED_DIRTY_IO_SCHEDULER_DATA: OnceLock<&'static [ErtsSchedulerData]> =
    OnceLock::new();

/// Publish `erts_aligned_scheduler_data`, `erts_aligned_dirty_cpu_scheduler_data`, and
/// `erts_aligned_dirty_io_scheduler_data` permanently in `erts_init_scheduling`, linking
/// each run queue's `rq->scheduler` pointer and initializing each scheduler's random state.
// Port of erts/emulator/beam/erl_process.c:6000-6087, 6276-6316 (`init_scheduler_data`,
// `erts_init_scheduling`), OTP-29.1.1.
pub(crate) fn erts_init_scheduler_data(
    normal: Vec<ErtsSchedulerData>,
    dirty_cpu: Vec<ErtsSchedulerData>,
    dirty_io: Vec<ErtsSchedulerData>,
) {
    let normal: &'static [ErtsSchedulerData] = Box::leak(normal.into_boxed_slice());
    for esdp in normal {
        esdp.init_aux_work_data_esdp();
        esdp.initialize_random_state();
        esdp.runq().set_scheduler(esdp);
    }
    assert!(
        ERTS_ALIGNED_SCHEDULER_DATA.set(normal).is_ok(),
        "normal scheduler data is initialized once per OS process"
    );

    let dcpu_len = dirty_cpu.len();
    let mut dirty_all = dirty_cpu;
    dirty_all.extend(dirty_io);
    let dirty_slice: &'static [ErtsSchedulerData] = Box::leak(dirty_all.into_boxed_slice());
    let (dcpu, dio) = dirty_slice.split_at(dcpu_len);
    for (ix, esdp) in dcpu.iter().enumerate() {
        esdp.init_aux_work_data_esdp();
        esdp.initialize_random_state();
        if ix == 0 {
            // erl_process.c:6015-6021: multi-scheduling block finds dirty scheduler 1 here.
            esdp.runq().set_scheduler(esdp);
        }
    }
    for (ix, esdp) in dio.iter().enumerate() {
        esdp.init_aux_work_data_esdp();
        esdp.initialize_random_state();
        if ix == 0 {
            esdp.runq().set_scheduler(esdp);
        }
    }
    assert!(
        ERTS_ALIGNED_DIRTY_CPU_SCHEDULER_DATA.set(dcpu).is_ok(),
        "dirty CPU scheduler data is initialized once per OS process"
    );
    assert!(
        ERTS_ALIGNED_DIRTY_IO_SCHEDULER_DATA.set(dio).is_ok(),
        "dirty I/O scheduler data is initialized once per OS process"
    );
}

/// `erts_aligned_scheduler_data[0..erts_no_schedulers]`.
#[inline(always)]
pub(crate) fn erts_normal_schedulers() -> &'static [ErtsSchedulerData] {
    ERTS_ALIGNED_SCHEDULER_DATA
        .get()
        .expect("normal scheduler data is initialized")
}

/// `erts_aligned_dirty_cpu_scheduler_data[0..erts_no_dirty_cpu_schedulers]`.
#[inline(always)]
pub(crate) fn erts_dirty_cpu_schedulers() -> &'static [ErtsSchedulerData] {
    ERTS_ALIGNED_DIRTY_CPU_SCHEDULER_DATA
        .get()
        .expect("dirty CPU scheduler data is initialized")
}

/// `erts_aligned_dirty_io_scheduler_data[0..erts_no_dirty_io_schedulers]`.
#[inline(always)]
pub(crate) fn erts_dirty_io_schedulers() -> &'static [ErtsSchedulerData] {
    ERTS_ALIGNED_DIRTY_IO_SCHEDULER_DATA
        .get()
        .expect("dirty I/O scheduler data is initialized")
}

/// `ERTS_SCHEDULER_IX(ix)`.
// Port of erts/emulator/beam/erl_process.h:1869-1871, OTP-29.1.1.
#[inline(always)]
pub(crate) fn erts_scheduler_ix(ix: usize) -> &'static ErtsSchedulerData {
    &erts_normal_schedulers()[ix]
}

/// `ERTS_DIRTY_CPU_SCHEDULER_IX(ix)`.
// Port of erts/emulator/beam/erl_process.h:1872-1874, OTP-29.1.1.
#[inline(always)]
pub(crate) fn erts_dirty_cpu_scheduler_ix(ix: usize) -> &'static ErtsSchedulerData {
    &erts_dirty_cpu_schedulers()[ix]
}

/// `ERTS_DIRTY_IO_SCHEDULER_IX(ix)`.
// Port of erts/emulator/beam/erl_process.h:1875-1877, OTP-29.1.1.
#[inline(always)]
pub(crate) fn erts_dirty_io_scheduler_ix(ix: usize) -> &'static ErtsSchedulerData {
    &erts_dirty_io_schedulers()[ix]
}

/// `erts_tsd_set(erts_sched_data_key, esdp)`: `esdp` is an entry of the permanent
/// `erts_aligned_*scheduler_data` arrays.
pub(super) fn set(esdp: &'static ErtsSchedulerData) -> Previous {
    Previous(ERTS_SCHED_DATA_KEY.with(|key| key.replace(std::ptr::from_ref(esdp))))
}

/// Restore the binding `set` replaced, on the thread that set it.
pub(super) fn restore(previous: &Previous) {
    ERTS_SCHED_DATA_KEY.with(|key| key.set(previous.0));
}

/// The bound scheduler data, which lives permanently.
#[inline]
pub(super) fn with_static() -> Option<&'static ErtsSchedulerData> {
    // SAFETY: only `set` binds the slot, with an entry of the permanent
    // `erts_aligned_*scheduler_data` arrays; the slot is thread-local.
    unsafe { data().as_ref() }
}

#[inline]
pub(super) fn with<R>(f: impl for<'a> FnOnce(Option<&'a ErtsSchedulerData>) -> R) -> R {
    let data = data();
    // SAFETY: only `SchedDataKey::set` binds the slot, with the address of an
    // `ErtsSchedulerData` that its scheduler thread keeps in place, reached only by shared reference,
    // until the guard's drop clears this slot; the slot is thread-local, so the data belongs
    // to the calling thread. The reference cannot outlive `f`.
    f(unsafe { data.cast::<ErtsSchedulerData>().as_ref() })
}

/// `p->scheduler_data`: the address of the scheduler data of the normal scheduler running
/// the process, or null.
#[repr(transparent)]
pub struct ProcSchedData(Cell<*const ErtsSchedulerData>);

impl ProcSchedData {
    pub(super) const fn null() -> Self {
        Self(Cell::new(std::ptr::null()))
    }

    pub(super) fn set(&self, esdp: Option<&ErtsSchedulerData>) {
        self.0
            .set(esdp.map_or(std::ptr::null(), std::ptr::from_ref));
    }

    pub(super) fn is_set(&self) -> bool {
        !self.0.get().is_null()
    }

    /// The value of `p->scheduler_data`, to reach the scheduler data after the borrow of the
    /// process ends (the C caller of `erts_schedule` holds only `Process *`).
    pub fn addr(&self) -> SchedDataAddr {
        SchedDataAddr(self.0.get())
    }
}

/// The address of a scheduler's data (possibly null).
pub struct SchedDataAddr(*const ErtsSchedulerData);

impl Clone for SchedDataAddr {
    fn clone(&self) -> Self {
        *self
    }
}

impl Copy for SchedDataAddr {}

/// Runs `f` on the scheduler data at `data`, or returns `None` when it is null.
#[inline]
pub(super) fn with_addr<R>(
    data: SchedDataAddr,
    f: impl for<'a> FnOnce(&'a ErtsSchedulerData) -> R,
) -> Option<R> {
    if data.0.is_null() {
        return None;
    }
    // SAFETY: a non-null address comes from the current thread's TSD or from
    // `p->scheduler_data`, which is set for a normal slice and cleared at schedule-out.
    // Both name the calling scheduler's live, shared data. The reference cannot outlive `f`.
    Some(f(unsafe { &*data.0 }))
}

/// Select the scheduler of a running process before entering the caller's operation.
// Port of erts/emulator/beam/erl_process.h:2595 (erts_proc_sched_data), OTP-29.1.1.
#[inline]
pub(super) fn proc_sched_data(field: &ProcSchedData) -> SchedDataAddr {
    let data = field.addr();
    if data.0.is_null() {
        SchedDataAddr(self::data())
    } else {
        data
    }
}
