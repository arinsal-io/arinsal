//! Raw thread-specific slot of `erts_sched_data_key` and permanent cache-aligned
//! `erts_aligned_scheduler_data` / `erts_aligned_dirty_*_scheduler_data` arrays.
// Port of erts/emulator/beam/erl_process.h:752-760, 1869-1877 (`ErtsAlignedSchedulerData`,
// `ERTS_SCHEDULER_IX`, `ERTS_DIRTY_CPU_SCHEDULER_IX`, `ERTS_DIRTY_IO_SCHEDULER_IX`,
// `erts_get_scheduler_data`) and erl_process.c:6276-6316 (`erts_init_scheduling`), OTP-29.1.1.

use crate::ErtsSchedulerData;
use arinsal_term::ErtsSchedulerDataHead;
use arinsal_thr_progress::InitOnceStatic;
use arinsal_thr_progress::ethread::{ErtsTsdKey, erts_tsd_get, erts_tsd_key_create, erts_tsd_set};
use std::cell::Cell;

static SCHED_DATA_KEY: InitOnceStatic<ErtsTsdKey> = InitOnceStatic::new();

/// Create the key before scheduler threads can publish their scheduler data.
// Port of erts/emulator/beam/erl_process.c (erts_pre_init_process), OTP-29.1.1.
pub(crate) fn erts_pre_init_process() {
    SCHED_DATA_KEY.init(erts_tsd_key_create("erts_sched_data_key"));
}

// Port of erts/emulator/beam/erl_process.c (erts_get_scheduler_data), OTP-29.1.1.
#[inline]
fn data() -> *const ErtsSchedulerData {
    erts_tsd_get(*SCHED_DATA_KEY.get()).cast()
}

// SAFETY: `ErtsSchedulerData` entries live permanently in `erts_aligned_*scheduler_data`
// initialized before any scheduler thread starts. Per-thread `Cell` fields are touched only
// by the owning scheduler thread; cross-thread readers access only immutable pointers,
// atomics, or thread-progress-protected fields.
unsafe impl Sync for ErtsSchedulerData {}
// SAFETY: constructed in `erts_init_scheduling` before being handed to its scheduler thread.
unsafe impl Send for ErtsSchedulerData {}

// Port of erts/emulator/beam/erl_process.h:757-759, OTP-29.1.1.
static ERTS_ALIGNED_SCHEDULER_DATA: InitOnceStatic<&'static [ErtsSchedulerData]> =
    InitOnceStatic::new();
static ERTS_ALIGNED_DIRTY_CPU_SCHEDULER_DATA: InitOnceStatic<&'static [ErtsSchedulerData]> =
    InitOnceStatic::new();
static ERTS_ALIGNED_DIRTY_IO_SCHEDULER_DATA: InitOnceStatic<&'static [ErtsSchedulerData]> =
    InitOnceStatic::new();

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
    ERTS_ALIGNED_SCHEDULER_DATA.init(normal);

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
    ERTS_ALIGNED_DIRTY_CPU_SCHEDULER_DATA.init(dcpu);
    ERTS_ALIGNED_DIRTY_IO_SCHEDULER_DATA.init(dio);
}

/// `erts_aligned_scheduler_data[0..erts_no_schedulers]`.
#[inline(always)]
pub(crate) fn erts_normal_schedulers() -> &'static [ErtsSchedulerData] {
    ERTS_ALIGNED_SCHEDULER_DATA.get()
}

/// `erts_aligned_dirty_cpu_scheduler_data[0..erts_no_dirty_cpu_schedulers]`.
#[inline(always)]
pub(crate) fn erts_dirty_cpu_schedulers() -> &'static [ErtsSchedulerData] {
    ERTS_ALIGNED_DIRTY_CPU_SCHEDULER_DATA.get()
}

/// `erts_aligned_dirty_io_scheduler_data[0..erts_no_dirty_io_schedulers]`.
#[inline(always)]
pub(crate) fn erts_dirty_io_schedulers() -> &'static [ErtsSchedulerData] {
    ERTS_ALIGNED_DIRTY_IO_SCHEDULER_DATA.get()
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

/// `erts_tsd_set(sched_data_key, esdp)`: `esdp` is an entry of the permanent
/// `erts_aligned_*scheduler_data` arrays.
// Port of erts/emulator/beam/erl_process.c (sched_thread_func, sched_dirty_cpu_thread_func,
// sched_dirty_io_thread_func), OTP-29.1.1.
pub(crate) fn set_sched_data(esdp: &'static ErtsSchedulerData) {
    erts_tsd_set(
        *SCHED_DATA_KEY.get(),
        std::ptr::from_ref(esdp).cast_mut().cast(),
    );
}

/// The bound scheduler data, which lives permanently.
#[inline]
pub(super) fn with_static() -> Option<&'static ErtsSchedulerData> {
    // SAFETY: only `set_sched_data` binds the key, with an entry of the permanent
    // `erts_aligned_*scheduler_data` arrays; the slot is thread-local.
    unsafe { data().as_ref() }
}

#[inline]
pub(super) fn with<R>(f: impl for<'a> FnOnce(Option<&'a ErtsSchedulerData>) -> R) -> R {
    f(with_static())
}

/// `p->scheduler_data`: the address of the scheduler data of the normal scheduler running
/// the process, or null.
#[repr(transparent)]
pub struct ProcSchedData(Cell<*const ErtsSchedulerDataHead>);

impl ProcSchedData {
    /// `p->scheduler_data` in the same process header as HTOP and STOP.
    // Port of erts/emulator/beam/erl_process.h:2595 (erts_proc_sched_data), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn from_heap(heap: &arinsal_term::ProcessHeap) -> &Self {
        let field = &heap.abi.scheduler_data;
        // SAFETY: ProcSchedData is transparent over a `Cell`, which is transparent over the
        // field's `UnsafeCell`. The returned view borrows the same live process header.
        unsafe { &*std::ptr::from_ref(field).cast::<Self>() }
    }

    pub(super) const fn null() -> Self {
        Self(Cell::new(std::ptr::null()))
    }

    pub(super) fn set(&self, esdp: Option<&ErtsSchedulerData>) {
        self.0.set(esdp.map_or(std::ptr::null(), |esdp| {
            std::ptr::from_ref(esdp).cast::<ErtsSchedulerDataHead>()
        }));
    }

    pub(super) fn is_set(&self) -> bool {
        !self.0.get().is_null()
    }

    /// The value of `p->scheduler_data`, to reach the scheduler data after the borrow of the
    /// process ends (the C caller of `erts_schedule` holds only `Process *`).
    pub fn addr(&self) -> SchedDataAddr {
        SchedDataAddr(self.0.get().cast::<ErtsSchedulerData>())
    }

    /// Read `c_p->scheduler_data` without resolving a null field through thread-local storage.
    // Port of erts/emulator/beam/erl_db_util.c:504 (get_match_pseudo_process), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn get(&self) -> Option<&ErtsSchedulerData> {
        // SAFETY: the process's scheduler-data field points to a permanent scheduler entry.
        unsafe { self.addr().0.as_ref() }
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
