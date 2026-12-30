//! Raw `time_sup` and `erts_time_sup__` state and time-correction state machine.
//!
//! Port of erts/emulator/beam/erl_time_sup.c and erts/emulator/beam/erl_time.h, OTP-29.1.1.

use super::{
    ERTS_CLKTCK_RESOLUTION, ERTS_MONOTONIC_BEGIN, ERTS_MONOTONIC_END, ERTS_MONOTONIC_OFFSET_MSEC,
    ERTS_MONOTONIC_OFFSET_NATIVE, ERTS_MONOTONIC_OFFSET_NSEC, ERTS_MONOTONIC_OFFSET_SEC,
    ERTS_MONOTONIC_OFFSET_USEC, ERTS_MONOTONIC_TIME_UNIT, ErtsMonotonicTime, ErtsSystemTime,
    ErtsTimeOffsetState, ErtsTimeWarpMode, LateInitCheckKind, LateInitTimeCorrectionPlan,
    MONOTONIC_TIME_START_EXTERNAL, OsMonotonicTimeSource, OsSystemTimeSource, StartOffset,
    check_os_monotonic_time, update_last_mtime,
};
use crate::ErtsSchedulerData;
use arinsal_erts_process::raw::sys_time::{
    self, erts_os_monotonic_time, erts_os_system_time, erts_os_times,
};
use arinsal_erts_process::twheel::TWheelTimer;
use arinsal_thr_progress::{ErtsCacheAligned, erts_cache_aligned};
use std::cell::UnsafeCell;
use std::pin::Pin;
use std::sync::atomic::{AtomicI32, AtomicI64, Ordering};
use std::sync::{Mutex, MutexGuard, RwLock};

// Time-correction constants from erts/emulator/beam/erl_time_sup.c:312-343, OTP-29.1.1.
const ERTS_TCORR_ERR_UNIT: ErtsMonotonicTime = 2048;
const ERTS_TCORR_ERR_LARGE_ADJ: ErtsMonotonicTime = 20;
const ERTS_TCORR_ERR_SMALL_ADJ: ErtsMonotonicTime = 1;

const ERTS_INIT_SHORT_INTERVAL_COUNTER: i32 = 10;
const ERTS_LONG_TIME_CORRECTION_CHECK: ErtsMonotonicTime = 60 * ERTS_MONOTONIC_TIME_UNIT;
const ERTS_SHORT_TIME_CORRECTION_CHECK: ErtsMonotonicTime = 15 * ERTS_MONOTONIC_TIME_UNIT;

const ERTS_TIME_DRIFT_MAX_ADJ_DIFF: ErtsMonotonicTime = 50 * 1_000;
const ERTS_TIME_DRIFT_MIN_ADJ_DIFF: ErtsMonotonicTime = 5 * 1_000;

const ERTS_MAX_MONOTONIC_DRIFT: ErtsMonotonicTime = 1_000_000; // 1 ms/s
const ERTS_ASSUMED_PRECISION_DROP: ErtsMonotonicTime = 32;
const ERTS_MIN_MONOTONIC_DRIFT_MEASUREMENT: ErtsMonotonicTime =
    ERTS_SHORT_TIME_CORRECTION_CHECK - 2 * ERTS_MAX_MONOTONIC_DRIFT;

const ERTS_MAX_DRIFT_INTERVALS: usize = 50;

/// `erts_time_sup__.r.o` from `erl_time.h:158-184`.
#[repr(C, align(64))]
pub(crate) struct ErtsTimeSupReadOnly {
    pub monotonic_time_unit: ErtsMonotonicTime,
    pub start: ErtsMonotonicTime,
    pub start_offset: StartOffset,
    pub clktck_resolution: ErtsMonotonicTime,
}

#[repr(C, align(64))]
struct ErtsTimeSupData {
    r_o: UnsafeCell<ErtsTimeSupReadOnly>,
}

// SAFETY: `r_o` is written only during single-threaded boot initialization
// (`erts_init_sys_time_sup` / `erts_init_time_sup`) before any scheduler thread starts.
unsafe impl Sync for ErtsTimeSupData {}

#[repr(C)]
#[derive(Clone, Copy)]
struct TimeSupAdj {
    large_diff: ErtsMonotonicTime,
    small_diff: ErtsMonotonicTime,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct TimeSupDriftAdj {
    error: ErtsMonotonicTime,
    resolution: ErtsMonotonicTime,
    intervals: i32,
    use_avg: bool,
}

/// `struct time_sup_read_only__` from `erl_time_sup.c:86-116`.
struct TimeSupReadOnly {
    get_time: fn(Option<&ErtsSchedulerData>) -> ErtsMonotonicTime,
    correction: bool,
    warp_mode: ErtsTimeWarpMode,
    moffset: ErtsMonotonicTime,
    os_corrected_monotonic_time: bool,
    os_monotonic_time_disable: bool,
    os_monotonic_time_func: &'static str,
    os_monotonic_time_clock_id: Option<&'static str>,
    os_monotonic_time_locked: bool,
    os_monotonic_time_resolution: u64,
    os_monotonic_time_used_resolution: u64,
    os_monotonic_time_extended: u64,
    os_system_time_func: &'static str,
    os_system_time_clock_id: Option<&'static str>,
    os_system_time_locked: bool,
    os_system_time_resolution: u64,
    os_system_time_extended: u64,
    adj: TimeSupAdj,
    drift_adj: TimeSupDriftAdj,
}

/// `ErtsMonotonicCorrection` from `erl_time_sup.c:118-121`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct ErtsMonotonicCorrection {
    pub drift: ErtsMonotonicTime,
    pub error: ErtsMonotonicTime,
}

/// `ErtsMonotonicCorrectionInstance` from `erl_time_sup.c:123-127`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct ErtsMonotonicCorrectionInstance {
    pub erl_mtime: ErtsMonotonicTime,
    pub os_mtime: ErtsMonotonicTime,
    pub correction: ErtsMonotonicCorrection,
}

#[derive(Clone, Copy)]
struct DriftPair {
    sys: ErtsMonotonicTime,
    mon: ErtsMonotonicTime,
}

#[derive(Clone, Copy)]
struct DriftInterval {
    diff: DriftPair,
    time: DriftPair,
}

/// `ErtsMonotonicDriftData` from `erl_time_sup.c:130-147`.
struct ErtsMonotonicDriftData {
    intervals: [DriftInterval; ERTS_MAX_DRIFT_INTERVALS],
    acc: DriftPair,
    ix: usize,
    dirty_counter: i32,
}

/// `ErtsMonotonicCorrectionInstances` from `erl_time_sup.c:149-152`.
#[derive(Clone, Copy)]
struct ErtsMonotonicCorrectionInstances {
    prev: ErtsMonotonicCorrectionInstance,
    curr: ErtsMonotonicCorrectionInstance,
}

struct TimeSupParmon {
    /// `time_sup.inf.c.parmon.rwmtx` + `cdata.insts`.
    insts: RwLock<ErtsMonotonicCorrectionInstances>,
    /// `time_sup.inf.c.parmon.timer` (owned and armed solely by scheduler 1).
    timer: TWheelTimer,
    /// `time_sup.inf.c.parmon.cdata.drift` (owned by init then scheduler 1's timer callback).
    drift: UnsafeCell<ErtsMonotonicDriftData>,
    /// `time_sup.inf.c.parmon.cdata.last_check`.
    last_check: UnsafeCell<ErtsMonotonicTime>,
    /// `time_sup.inf.c.parmon.cdata.short_check_interval`.
    short_check_interval: UnsafeCell<i32>,
}

/// `struct time_sup_infrequently_changed__` from `erl_time_sup.c:161-175`.
struct TimeSupInfrequentlyChanged {
    parmon: TimeSupParmon,
    minit: UnsafeCell<ErtsMonotonicTime>,
    sinit: UnsafeCell<ErtsSystemTime>,
    not_corrected_moffset: UnsafeCell<ErtsMonotonicTime>,
    offset: AtomicI64,
    shadow_offset: UnsafeCell<ErtsMonotonicTime>,
    preliminary_offset: AtomicI32,
}

/// `struct time_sup_frequently_changed__` from `erl_time_sup.c:177-183`.
struct TimeSupFrequentlyChanged {
    last_not_corrected_time: UnsafeCell<ErtsMonotonicTime>,
}

struct TimeSup {
    r_o: ErtsCacheAligned<UnsafeCell<TimeSupReadOnly>>,
    inf_c: ErtsCacheAligned<TimeSupInfrequentlyChanged>,
    f_c: ErtsCacheAligned<TimeSupFrequentlyChanged>,
}

// SAFETY:
// - `r_o` is written only during single-threaded boot (`erts_init_sys_time_sup` and
//   `erts_init_time_sup`) before any scheduler thread starts, and is read-only thereafter.
// - `inf_c.parmon.insts` is protected by its `RwLock`.
// - `inf_c.parmon.{timer, drift, last_check, short_check_interval}` and `inf_c.shadow_offset`
//   are written during single-threaded boot and thereafter solely by scheduler 1.
// - `inf_c.not_corrected_moffset` and `f_c.last_not_corrected_time` are protected by
//   `ERTS_GET_TIME_MTX`.
// - `inf_c.offset` and `inf_c.preliminary_offset` are atomics.
unsafe impl Sync for TimeSup {}

const ZERO_PAIR: DriftPair = DriftPair { sys: 0, mon: 0 };
const ZERO_INTERVAL: DriftInterval = DriftInterval {
    diff: ZERO_PAIR,
    time: ZERO_PAIR,
};
const ZERO_INSTANCE: ErtsMonotonicCorrectionInstance = ErtsMonotonicCorrectionInstance {
    erl_mtime: 0,
    os_mtime: 0,
    correction: ErtsMonotonicCorrection { drift: 0, error: 0 },
};

static ERTS_TIME_SUP: ErtsTimeSupData = ErtsTimeSupData {
    r_o: UnsafeCell::new(ErtsTimeSupReadOnly {
        monotonic_time_unit: ERTS_MONOTONIC_TIME_UNIT,
        start: MONOTONIC_TIME_START_EXTERNAL,
        start_offset: StartOffset {
            native: ERTS_MONOTONIC_OFFSET_NATIVE,
            nsec: ERTS_MONOTONIC_OFFSET_NSEC,
            usec: ERTS_MONOTONIC_OFFSET_USEC,
            msec: ERTS_MONOTONIC_OFFSET_MSEC,
            sec: ERTS_MONOTONIC_OFFSET_SEC,
        },
        clktck_resolution: ERTS_CLKTCK_RESOLUTION,
    }),
};

erts_cache_aligned! {
    static TIME_SUP: TimeSup = TimeSup {
        r_o: ErtsCacheAligned::new(UnsafeCell::new(TimeSupReadOnly {
            get_time: get_time_uninitialized,
            correction: true,
            warp_mode: ErtsTimeWarpMode::MultiTimeWarp,
            moffset: 0,
            os_corrected_monotonic_time: false,
            os_monotonic_time_disable: false,
            os_monotonic_time_func: "clock_gettime",
            os_monotonic_time_clock_id: None,
            os_monotonic_time_locked: false,
            os_monotonic_time_resolution: 1_000_000_000,
            os_monotonic_time_used_resolution: 1_000_000_000,
            os_monotonic_time_extended: 0,
            os_system_time_func: "clock_gettime",
            os_system_time_clock_id: None,
            os_system_time_locked: false,
            os_system_time_resolution: 1_000_000_000,
            os_system_time_extended: 0,
            adj: TimeSupAdj {
                large_diff: 500_000,
                small_diff: 50_000,
            },
            drift_adj: TimeSupDriftAdj {
                error: 0,
                resolution: 1_000_000_000,
                intervals: 0,
                use_avg: false,
            },
        })),
        inf_c: ErtsCacheAligned::new(TimeSupInfrequentlyChanged {
            parmon: TimeSupParmon {
                insts: RwLock::new(ErtsMonotonicCorrectionInstances {
                    prev: ZERO_INSTANCE,
                    curr: ZERO_INSTANCE,
                }),
                timer: TWheelTimer::new(),
                drift: UnsafeCell::new(ErtsMonotonicDriftData {
                    intervals: [ZERO_INTERVAL; ERTS_MAX_DRIFT_INTERVALS],
                    acc: ZERO_PAIR,
                    ix: 0,
                    dirty_counter: -1,
                }),
                last_check: UnsafeCell::new(0),
                short_check_interval: UnsafeCell::new(ERTS_INIT_SHORT_INTERVAL_COUNTER),
            },
            minit: UnsafeCell::new(0),
            sinit: UnsafeCell::new(0),
            not_corrected_moffset: UnsafeCell::new(0),
            offset: AtomicI64::new(0),
            shadow_offset: UnsafeCell::new(0),
            preliminary_offset: AtomicI32::new(0),
        }),
        f_c: ErtsCacheAligned::new(TimeSupFrequentlyChanged {
            last_not_corrected_time: UnsafeCell::new(0),
        }),
    };
}

erts_cache_aligned! {
    static ERTS_GET_TIME_MTX: Mutex<()> = Mutex::new(());
}
erts_cache_aligned! {
    static WALL_CLOCK_PREV: AtomicI64 = AtomicI64::new(0);
}
erts_cache_aligned! {
    static NOW_PREV: AtomicI64 = AtomicI64::new(0);
}

/// Acquire `erts_get_time_mtx` (also protects `time_offset_monitors` in `erl_time_sup.c`).
// Port of erts/emulator/beam/erl_time_sup.c (`erts_get_time_mtx`), OTP-29.1.1.
pub(crate) fn lock_get_time_mtx() -> MutexGuard<'static, ()> {
    ERTS_GET_TIME_MTX.lock().unwrap_or_else(|e| e.into_inner())
}

/// Borrow the permanently pinned `time_sup.inf.c.parmon.timer` node (owned by scheduler 1).
// Port of erts/emulator/beam/erl_time_sup.c (`time_sup.inf.c.parmon.timer`), OTP-29.1.1.
pub(crate) fn parmon_timer() -> Pin<&'static TWheelTimer> {
    Pin::static_ref(&TIME_SUP.inf_c.parmon.timer)
}

#[inline]
fn init_time_offset(offset: ErtsMonotonicTime) {
    TIME_SUP.inf_c.offset.store(offset, Ordering::Relaxed);
}

#[inline]
fn set_time_offset(offset: ErtsMonotonicTime) {
    TIME_SUP.inf_c.offset.store(offset, Ordering::Release);
}

#[inline]
pub(crate) fn get_time_offset() -> ErtsMonotonicTime {
    TIME_SUP.inf_c.offset.load(Ordering::Acquire)
}

#[cold]
fn get_time_uninitialized(_esdp: Option<&ErtsSchedulerData>) -> ErtsMonotonicTime {
    panic!("erts_init_time_sup must be called before reading monotonic time");
}

/// Dispatch `time_sup.r.o.get_time(esdp)` with zero extra branches on the hot path.
// Port of erts/emulator/beam/erl_time_sup.c (time_sup.r.o.get_time), OTP-29.1.1.
#[inline]
pub(crate) fn get_time(esdp: Option<&ErtsSchedulerData>) -> ErtsMonotonicTime {
    // SAFETY: `get_time` is written once by `erts_init_time_sup` during single-threaded boot
    // before any scheduler thread starts.
    let f = unsafe { (*TIME_SUP.r_o.get()).get_time };
    f(esdp)
}

/// `calc_corrected_erl_mtime` from `erl_time_sup.c:346-362`.
#[inline]
pub(crate) fn calc_corrected_erl_mtime(
    os_mtime: ErtsMonotonicTime,
    ci: &ErtsMonotonicCorrectionInstance,
    os_drift_corrected: bool,
) -> (ErtsMonotonicTime, ErtsMonotonicTime) {
    let mut diff = os_mtime - ci.os_mtime;
    debug_assert!(diff >= 0);
    if !os_drift_corrected {
        diff += ((i128::from(ci.correction.drift) * i128::from(diff))
            / i128::from(ERTS_MONOTONIC_TIME_UNIT)) as ErtsMonotonicTime;
    }
    let mut erl_mtime = ci.erl_mtime + diff;
    erl_mtime += ((i128::from(ci.correction.error) * i128::from(diff))
        / i128::from(ERTS_TCORR_ERR_UNIT)) as ErtsMonotonicTime;
    (erl_mtime, diff)
}

/// `read_corrected_time` from `erl_time_sup.c:365-389`.
#[inline]
fn read_corrected_time(
    os_drift_corrected: bool,
    esdp: Option<&ErtsSchedulerData>,
) -> ErtsMonotonicTime {
    let (os_mtime, ci) = {
        let insts = TIME_SUP
            .inf_c
            .parmon
            .insts
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let os_mtime = erts_os_monotonic_time();
        let ci = if os_mtime >= insts.curr.os_mtime {
            insts.curr
        } else {
            if os_mtime < insts.prev.os_mtime {
                eprintln!("OS monotonic time stepped backwards");
                std::process::abort();
            }
            insts.prev
        };
        (os_mtime, ci)
    };
    check_os_monotonic_time(esdp, os_mtime);
    calc_corrected_erl_mtime(os_mtime, &ci, os_drift_corrected).0
}

/// `get_os_drift_corrected_time` from `erl_time_sup.c:391-394`.
fn get_os_drift_corrected_time(esdp: Option<&ErtsSchedulerData>) -> ErtsMonotonicTime {
    read_corrected_time(true, esdp)
}

/// `get_corrected_time` from `erl_time_sup.c:396-399`.
fn get_corrected_time(esdp: Option<&ErtsSchedulerData>) -> ErtsMonotonicTime {
    read_corrected_time(false, esdp)
}

/// `get_os_corrected_time` from `erl_time_sup.c:779-786`.
fn get_os_corrected_time(esdp: Option<&ErtsSchedulerData>) -> ErtsMonotonicTime {
    // SAFETY: `r_o` is read-only once `erts_init_time_sup` installs `get_os_corrected_time`.
    let ro = unsafe { &*TIME_SUP.r_o.get() };
    debug_assert_eq!(ro.warp_mode, ErtsTimeWarpMode::MultiTimeWarp);
    let os_mtime = erts_os_monotonic_time();
    check_os_monotonic_time(esdp, os_mtime);
    os_mtime.wrapping_add(ro.moffset)
}

/// `get_not_corrected_time` from `erl_time_sup.c:951-984`.
fn get_not_corrected_time(_esdp: Option<&ErtsSchedulerData>) -> ErtsMonotonicTime {
    let _guard = ERTS_GET_TIME_MTX.lock().unwrap_or_else(|e| e.into_inner());
    let stime = erts_os_system_time();
    // SAFETY: `ERTS_GET_TIME_MTX` protects `not_corrected_moffset` and `last_not_corrected_time`;
    // `r_o` is immutable after init.
    unsafe {
        let moffset_p = TIME_SUP.inf_c.not_corrected_moffset.get();
        let last_p = TIME_SUP.f_c.last_not_corrected_time.get();
        let mut mtime = stime - *moffset_p;
        if mtime >= *last_p {
            *last_p = mtime;
        } else {
            mtime = *last_p;
            if (*TIME_SUP.r_o.get()).warp_mode == ErtsTimeWarpMode::MultiTimeWarp {
                let mut new_offset = stime - mtime;
                new_offset = (new_offset / 1_000) * 1_000;
                if *moffset_p != new_offset {
                    *moffset_p = new_offset;
                    set_time_offset(new_offset);
                }
            }
        }
        mtime
    }
}

#[inline]
fn get_timeout_pos(now: ErtsMonotonicTime, tmo_ms: ErtsMonotonicTime) -> ErtsMonotonicTime {
    ((now - 1) / 1_000_000) + tmo_ms + 1
}

/// `check_time_offset` state step from `erl_time_sup.c:789-832`.
/// Returns `(timeout_pos, changed_internal_offset)`.
pub(crate) fn check_time_offset_step(
    esdp: &ErtsSchedulerData,
) -> (ErtsMonotonicTime, Option<ErtsMonotonicTime>) {
    // SAFETY: `r_o` is read-only after single-threaded `erts_init_time_sup`.
    let ro = unsafe { &*TIME_SUP.r_o.get() };
    debug_assert_eq!(ro.warp_mode, ErtsTimeWarpMode::MultiTimeWarp);

    let (os_mtime, os_stime) = erts_os_times();
    check_os_monotonic_time(Some(esdp), os_mtime);

    let erl_mtime = os_mtime.wrapping_add(ro.moffset);
    let mut time_offset = TIME_SUP.inf_c.offset.load(Ordering::Acquire);
    let erl_stime = erl_mtime + time_offset;
    let sdiff = erl_stime - os_stime;

    let mut changed_offset = None;
    if sdiff < -2 * ro.adj.small_diff || 2 * ro.adj.small_diff < sdiff {
        time_offset -= sdiff;
        set_time_offset(time_offset);
        changed_offset = Some(time_offset);
    }

    let timeout = ERTS_LONG_TIME_CORRECTION_CHECK / 1_000_000;
    (get_timeout_pos(erl_mtime, timeout), changed_offset)
}

/// `init_check_time_correction` drift table initialization from `erl_time_sup.c:835-885`.
pub(crate) fn init_check_time_correction_step(esdp: Option<&ErtsSchedulerData>) {
    // SAFETY: `r_o` is read-only after init; `drift` is owned by scheduler 1's timer callback.
    let (ro, ddp) = unsafe {
        (
            &*TIME_SUP.r_o.get(),
            &mut *TIME_SUP.inf_c.parmon.drift.get(),
        )
    };
    let old_mtime = ddp.intervals[0].time.mon;
    let old_stime = ddp.intervals[0].time.sys;

    let (mtime, stime) = erts_os_times();
    check_os_monotonic_time(esdp, mtime);

    let mtime_diff = mtime - old_mtime;
    let mut stime_diff = stime - old_stime;
    let smtime_diff = stime_diff - mtime_diff;

    let max_drift = ERTS_MAX_MONOTONIC_DRIFT * (mtime_diff / ERTS_MONOTONIC_TIME_UNIT);
    if smtime_diff > ro.drift_adj.error + max_drift || smtime_diff < -ro.drift_adj.error - max_drift
    {
        // System time leaped: pretend no drift.
        stime_diff = mtime_diff;
    }

    let intervals = ro.drift_adj.intervals as usize;
    for slot in &mut ddp.intervals[..intervals] {
        slot.diff.mon = mtime_diff;
        slot.diff.sys = stime_diff;
        slot.time.mon = old_mtime;
        slot.time.sys = old_stime;
    }

    ddp.acc.sys = stime_diff * i64::from(ro.drift_adj.intervals);
    ddp.acc.mon = mtime_diff * i64::from(ro.drift_adj.intervals);
    ddp.ix = 0;
    ddp.dirty_counter = ro.drift_adj.intervals;
}

/// `check_time_correction` state step from `erl_time_sup.c:451-777`.
/// Returns `(timeout_pos, changed_internal_offset)`.
pub(crate) fn check_time_correction_step(
    esdp: Option<&ErtsSchedulerData>,
    init_drift_adj: bool,
) -> (ErtsMonotonicTime, Option<ErtsMonotonicTime>) {
    // SAFETY: `r_o` is read-only after init.
    let ro = unsafe { &*TIME_SUP.r_o.get() };
    let os_drift_corrected = ro.os_corrected_monotonic_time;

    let (os_mtime, os_stime, ci) = {
        let insts = TIME_SUP
            .inf_c
            .parmon
            .insts
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let (os_mtime, os_stime) = erts_os_times();
        (os_mtime, os_stime, insts.curr)
    };

    check_os_monotonic_time(esdp, os_mtime);

    if os_mtime < ci.os_mtime {
        eprintln!("OS monotonic time stepped backwards");
        std::process::abort();
    }

    let (mut erl_mtime, _mdiff) = calc_corrected_erl_mtime(os_mtime, &ci, os_drift_corrected);
    let mut time_offset = TIME_SUP.inf_c.offset.load(Ordering::Acquire);
    let erl_stime = erl_mtime + time_offset;
    let mut sdiff = erl_stime - os_stime;

    // SAFETY: `shadow_offset` is only mutated on scheduler 1's timer callback.
    let shadow_offset = unsafe { &mut *TIME_SUP.inf_c.shadow_offset.get() };
    if *shadow_offset != 0 {
        debug_assert_eq!(ro.warp_mode, ErtsTimeWarpMode::SingleTimeWarp);
        if TIME_SUP.inf_c.preliminary_offset.load(Ordering::Relaxed) != 0 {
            sdiff += *shadow_offset;
        } else {
            *shadow_offset = 0;
        }
    }

    let mut new_correction = ci.correction;
    let mut set_new_correction = false;
    let mut begin_short_intervals = false;
    let mut changed_offset = None;

    if ro.warp_mode == ErtsTimeWarpMode::MultiTimeWarp
        && (sdiff < -2 * ro.adj.small_diff || 2 * ro.adj.small_diff < sdiff)
    {
        time_offset -= sdiff;
        sdiff = 0;
        set_time_offset(time_offset);
        changed_offset = Some(time_offset);
        begin_short_intervals = true;
        if ci.correction.error != 0 {
            set_new_correction = true;
            new_correction.error = 0;
        }
    } else if ro.warp_mode == ErtsTimeWarpMode::SingleTimeWarp
        && TIME_SUP.inf_c.preliminary_offset.load(Ordering::Relaxed) != 0
        && (sdiff < -2 * ro.adj.small_diff || 2 * ro.adj.small_diff < sdiff)
    {
        *shadow_offset -= sdiff;
        sdiff = 0;
        begin_short_intervals = true;
        if ci.correction.error != 0 {
            set_new_correction = true;
            new_correction.error = 0;
        }
    } else if ci.correction.error == 0 {
        if sdiff < -ro.adj.small_diff {
            set_new_correction = true;
            new_correction.error = if sdiff < -ro.adj.large_diff {
                ERTS_TCORR_ERR_LARGE_ADJ
            } else {
                ERTS_TCORR_ERR_SMALL_ADJ
            };
        } else if sdiff > ro.adj.small_diff {
            set_new_correction = true;
            new_correction.error = if sdiff > ro.adj.large_diff {
                -ERTS_TCORR_ERR_LARGE_ADJ
            } else {
                -ERTS_TCORR_ERR_SMALL_ADJ
            };
        }
    } else if ci.correction.error > 0 {
        if sdiff < 0 {
            if ci.correction.error != ERTS_TCORR_ERR_LARGE_ADJ && sdiff < -ro.adj.large_diff {
                new_correction.error = ERTS_TCORR_ERR_LARGE_ADJ;
                set_new_correction = true;
            }
        } else if sdiff > ro.adj.small_diff {
            set_new_correction = true;
            new_correction.error = if sdiff > ro.adj.large_diff {
                -ERTS_TCORR_ERR_LARGE_ADJ
            } else {
                -ERTS_TCORR_ERR_SMALL_ADJ
            };
        } else {
            set_new_correction = true;
            new_correction.error = 0;
        }
    } else if sdiff > 0 {
        if ci.correction.error != -ERTS_TCORR_ERR_LARGE_ADJ && ro.adj.large_diff < sdiff {
            new_correction.error = -ERTS_TCORR_ERR_LARGE_ADJ;
            set_new_correction = true;
        }
    } else if sdiff < -ro.adj.small_diff {
        set_new_correction = true;
        new_correction.error = if sdiff < -ro.adj.large_diff {
            ERTS_TCORR_ERR_LARGE_ADJ
        } else {
            ERTS_TCORR_ERR_SMALL_ADJ
        };
    } else {
        set_new_correction = true;
        new_correction.error = 0;
    }

    // SAFETY: `drift`, `last_check`, `short_check_interval` are only mutated by scheduler 1's
    // self-rearming timer callback.
    let (ddp, last_check, short_check_interval) = unsafe {
        (
            &mut *TIME_SUP.inf_c.parmon.drift.get(),
            &mut *TIME_SUP.inf_c.parmon.last_check.get(),
            &mut *TIME_SUP.inf_c.parmon.short_check_interval.get(),
        )
    };

    if !os_drift_corrected {
        let mut ix = ddp.ix;
        let old_os_mtime = ddp.intervals[ix].time.mon;
        let mtime_diff = os_mtime - old_os_mtime;

        if (mtime_diff >= ERTS_MIN_MONOTONIC_DRIFT_MEASUREMENT) || init_drift_adj {
            let old_os_stime = ddp.intervals[ix].time.sys;
            let mut mtime_acc = ddp.acc.mon;
            let mut stime_acc = ddp.acc.sys;
            let avg_drift_adj = if mtime_acc != 0 {
                ((i128::from(stime_acc - mtime_acc) * i128::from(ERTS_MONOTONIC_TIME_UNIT))
                    / i128::from(mtime_acc)) as ErtsMonotonicTime
            } else {
                0
            };

            let stime_diff = os_stime - old_os_stime;
            let smtime_diff = stime_diff - mtime_diff;
            ix += 1;
            if ix >= ro.drift_adj.intervals as usize {
                ix = 0;
            }
            mtime_acc -= ddp.intervals[ix].diff.mon;
            mtime_acc += mtime_diff;
            stime_acc -= ddp.intervals[ix].diff.sys;
            stime_acc += stime_diff;

            ddp.intervals[ix].diff.mon = mtime_diff;
            ddp.intervals[ix].diff.sys = stime_diff;
            ddp.intervals[ix].time.mon = os_mtime;
            ddp.intervals[ix].time.sys = os_stime;

            ddp.ix = ix;
            ddp.acc.mon = mtime_acc;
            ddp.acc.sys = stime_acc;

            let max_drift = ERTS_MAX_MONOTONIC_DRIFT * (mtime_diff / ERTS_MONOTONIC_TIME_UNIT);

            let mut dirty_leap = smtime_diff > ro.drift_adj.error + max_drift
                || smtime_diff < -ro.drift_adj.error - max_drift;

            if !dirty_leap {
                if ddp.dirty_counter > 0 {
                    if init_drift_adj && mtime_diff != 0 {
                        new_correction.drift = ((i128::from(smtime_diff)
                            * i128::from(ERTS_MONOTONIC_TIME_UNIT))
                            / i128::from(mtime_diff))
                            as ErtsMonotonicTime;
                        set_new_correction = true;
                    }
                    ddp.dirty_counter -= 1;
                } else {
                    if ddp.dirty_counter == 0 {
                        set_new_correction = true;
                        ddp.dirty_counter -= 1;
                    }
                    let drift_adj = if ro.drift_adj.use_avg {
                        if mtime_acc != 0 {
                            ((i128::from(stime_acc - mtime_acc)
                                * i128::from(ERTS_MONOTONIC_TIME_UNIT))
                                / i128::from(mtime_acc))
                                as ErtsMonotonicTime
                        } else {
                            0
                        }
                    } else if mtime_diff != 0 {
                        ((i128::from(smtime_diff) * i128::from(ERTS_MONOTONIC_TIME_UNIT))
                            / i128::from(mtime_diff)) as ErtsMonotonicTime
                    } else {
                        0
                    };

                    let avg_diff = avg_drift_adj - drift_adj;
                    if !(-ERTS_TIME_DRIFT_MAX_ADJ_DIFF..=ERTS_TIME_DRIFT_MAX_ADJ_DIFF)
                        .contains(&avg_diff)
                    {
                        dirty_leap = true;
                    } else {
                        let mut drift_adj_diff = drift_adj - new_correction.drift;
                        if drift_adj_diff != 0 {
                            drift_adj_diff = drift_adj_diff
                                .clamp(-ERTS_TIME_DRIFT_MAX_ADJ_DIFF, ERTS_TIME_DRIFT_MAX_ADJ_DIFF);
                            new_correction.drift += drift_adj_diff;
                            if !(-ERTS_TIME_DRIFT_MIN_ADJ_DIFF..=ERTS_TIME_DRIFT_MIN_ADJ_DIFF)
                                .contains(&drift_adj_diff)
                            {
                                set_new_correction = true;
                            }
                        }
                    }
                }
            }

            if dirty_leap {
                ddp.dirty_counter = ro.drift_adj.intervals;
                begin_short_intervals = true;
            }
        }
    }

    begin_short_intervals |= set_new_correction;

    if begin_short_intervals {
        *short_check_interval = ERTS_INIT_SHORT_INTERVAL_COUNTER;
    } else if (os_mtime - *last_check
        >= ERTS_SHORT_TIME_CORRECTION_CHECK - ERTS_MONOTONIC_TIME_UNIT)
        && *short_check_interval > 0
    {
        *short_check_interval -= 1;
    }
    *last_check = os_mtime;

    let mut timeout = if new_correction.error == 0 {
        ERTS_LONG_TIME_CORRECTION_CHECK / 1_000_000
    } else {
        let ecorr = new_correction.error.abs();
        let abs_sdiff = sdiff.abs();
        if abs_sdiff > ecorr * (ERTS_LONG_TIME_CORRECTION_CHECK / ERTS_TCORR_ERR_UNIT) {
            ERTS_LONG_TIME_CORRECTION_CHECK / 1_000_000
        } else {
            let t = (((i128::from(ERTS_TCORR_ERR_UNIT) * i128::from(abs_sdiff)) / i128::from(ecorr))
                as ErtsMonotonicTime)
                / 1_000_000;
            t.max(10)
        }
    };

    if timeout > ERTS_SHORT_TIME_CORRECTION_CHECK / 1_000_000
        && (*short_check_interval != 0 || ddp.dirty_counter >= 0)
    {
        timeout = ERTS_SHORT_TIME_CORRECTION_CHECK / 1_000_000;
    }

    let timeout_pos = get_timeout_pos(erl_mtime, timeout);

    if set_new_correction {
        let new_os_mtime = {
            let mut insts = TIME_SUP
                .inf_c
                .parmon
                .insts
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let new_os_mtime = erts_os_monotonic_time();
            insts.prev = ci;
            let cstart_os_mtime = new_os_mtime + 2;
            erl_mtime = calc_corrected_erl_mtime(cstart_os_mtime, &ci, os_drift_corrected).0;
            insts.curr.erl_mtime = erl_mtime;
            insts.curr.os_mtime = cstart_os_mtime;
            insts.curr.correction = new_correction;
            new_os_mtime
        };
        check_os_monotonic_time(esdp, new_os_mtime);
    }

    (timeout_pos, changed_offset)
}

/// `finalize_corrected_time_offset` from `erl_time_sup.c:888-910`.
fn finalize_corrected_time_offset() -> (ErtsMonotonicTime, ErtsSystemTime) {
    // SAFETY: `r_o` is read-only after init.
    let os_drift_corrected = unsafe { (*TIME_SUP.r_o.get()).os_corrected_monotonic_time };
    let (os_mtime, stime, ci) = {
        let insts = TIME_SUP
            .inf_c
            .parmon
            .insts
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let (os_mtime, stime) = erts_os_times();
        (os_mtime, stime, insts.curr)
    };
    crate::sched_data_key::with_scheduler_data(|esdp| check_os_monotonic_time(esdp, os_mtime));

    if os_mtime < ci.os_mtime {
        eprintln!("OS monotonic time stepped backwards");
        std::process::abort();
    }

    (
        calc_corrected_erl_mtime(os_mtime, &ci, os_drift_corrected).0,
        stime,
    )
}

/// `erts_init_sys_time_sup` from `erl_time_sup.c:1007-1051`.
/// Called once during single-threaded `early_init` (`erl_sys_init`).
pub(crate) fn erts_init_sys_time_sup() {
    let res = sys_time::sys_init_time();
    // SAFETY: called once on the main thread during `early_init` before any reader exists.
    unsafe {
        let pub_ro = &mut *ERTS_TIME_SUP.r_o.get();
        pub_ro.monotonic_time_unit = res.os_monotonic_time_unit;
        pub_ro.clktck_resolution = res.sys_clock_resolution * 1_000;

        let ro = &mut *TIME_SUP.r_o.get();
        ro.os_monotonic_time_disable = !res.have_os_monotonic_time;
        ro.os_corrected_monotonic_time = res.have_corrected_os_monotonic_time;
        ro.os_monotonic_time_func = res.os_monotonic_time_info.func;
        ro.os_monotonic_time_clock_id = res.os_monotonic_time_info.clock_id;
        ro.os_monotonic_time_locked = res.os_monotonic_time_info.locked_use;
        ro.os_monotonic_time_resolution = res.os_monotonic_time_info.resolution;
        ro.os_monotonic_time_used_resolution = if res.os_monotonic_time_info.used_resolution == 0 {
            res.os_monotonic_time_info.resolution
        } else {
            res.os_monotonic_time_info.used_resolution
        };
        ro.os_monotonic_time_extended = res.os_monotonic_time_info.extended;

        ro.os_system_time_func = res.os_system_time_info.func;
        ro.os_system_time_clock_id = res.os_system_time_info.clock_id;
        ro.os_system_time_locked = res.os_system_time_info.locked_use;
        ro.os_system_time_resolution = res.os_system_time_info.resolution;
        ro.os_system_time_extended = res.os_system_time_info.extended;
    }
}

/// `erts_check_time_adj_support` from `erl_time_sup.c:986-999`.
pub(crate) fn erts_check_time_adj_support(
    time_correction: bool,
    _time_warp_mode: ErtsTimeWarpMode,
) -> bool {
    if !time_correction {
        return true;
    }
    // SAFETY: `os_monotonic_time_disable` is initialized by `erts_init_sys_time_sup` during
    // single-threaded `early_init`.
    unsafe { !(*TIME_SUP.r_o.get()).os_monotonic_time_disable }
}

/// `erts_init_time_sup` from `erl_time_sup.c:1054-1302`.
/// Called once during single-threaded `erl_init` after `erts_init_sys_time_sup`.
pub(crate) fn erts_init_time_sup(
    time_correction: bool,
    time_warp_mode: ErtsTimeWarpMode,
) -> ErtsMonotonicTime {
    // SAFETY: called once on the main thread during `erl_init` before any scheduler starts.
    unsafe {
        let pub_ro = &mut *ERTS_TIME_SUP.r_o.get();
        pub_ro.start = MONOTONIC_TIME_START_EXTERNAL;
        pub_ro.start_offset = StartOffset {
            native: ERTS_MONOTONIC_OFFSET_NATIVE,
            nsec: ERTS_MONOTONIC_OFFSET_NSEC,
            usec: ERTS_MONOTONIC_OFFSET_USEC,
            msec: ERTS_MONOTONIC_OFFSET_MSEC,
            sec: ERTS_MONOTONIC_OFFSET_SEC,
        };

        let ro = &mut *TIME_SUP.r_o.get();
        ro.correction = time_correction && !ro.os_monotonic_time_disable;
        ro.warp_mode = time_warp_mode;

        TIME_SUP.inf_c.preliminary_offset.store(
            i32::from(time_warp_mode == ErtsTimeWarpMode::SingleTimeWarp),
            Ordering::Relaxed,
        );
        *TIME_SUP.inf_c.shadow_offset.get() = 0;

        let mut resolution = ro.os_system_time_resolution as ErtsMonotonicTime;
        let mono_res = ro.os_monotonic_time_resolution as ErtsMonotonicTime;
        if resolution > mono_res {
            resolution = mono_res;
        }
        let resolution = resolution.max(1);

        let mut large_diff = (pub_ro.monotonic_time_unit * 50) / resolution;
        if large_diff < 500 * 1_000 {
            large_diff = 500 * 1_000;
        }
        ro.adj.large_diff = large_diff;
        ro.adj.small_diff = large_diff / 10;

        ro.drift_adj.resolution = resolution;
        let ddp = &mut *TIME_SUP.inf_c.parmon.drift.get();
        if ro.os_corrected_monotonic_time {
            ro.drift_adj.use_avg = false;
            ro.drift_adj.intervals = 0;
            ro.drift_adj.error = 0;
            ddp.dirty_counter = -1;
        } else {
            let short_isecs = ERTS_SHORT_TIME_CORRECTION_CHECK / ERTS_MONOTONIC_TIME_UNIT;
            let ilength =
                (ERTS_ASSUMED_PRECISION_DROP * ERTS_MONOTONIC_TIME_UNIT) / (resolution * 1_000);
            ro.drift_adj.use_avg = ilength > short_isecs;
            let intervals = if ilength == 0 {
                5
            } else {
                (ilength / short_isecs).clamp(5, ERTS_MAX_DRIFT_INTERVALS as i64)
            };
            ro.drift_adj.intervals = intervals as i32;
            ro.drift_adj.error = (ERTS_MONOTONIC_TIME_UNIT * ERTS_ASSUMED_PRECISION_DROP)
                / (resolution * short_isecs);
            ddp.dirty_counter = ro.drift_adj.intervals;
        }

        if ro.correction {
            let (minit, sinit) = erts_os_times();
            *TIME_SUP.inf_c.minit.get() = minit;
            *TIME_SUP.inf_c.sinit.get() = sinit;
            ro.moffset = -minit + ERTS_MONOTONIC_BEGIN;
            let offset = sinit - ERTS_MONOTONIC_BEGIN;
            init_time_offset(offset);

            ddp.intervals[0].time.sys = sinit;
            ddp.intervals[0].time.mon = minit;
            let init_inst = ErtsMonotonicCorrectionInstance {
                erl_mtime: ERTS_MONOTONIC_BEGIN,
                os_mtime: minit,
                correction: ErtsMonotonicCorrection { drift: 0, error: 0 },
            };
            {
                let mut insts = TIME_SUP
                    .inf_c
                    .parmon
                    .insts
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                insts.curr = init_inst;
                insts.prev = init_inst;
            }
            *TIME_SUP.inf_c.parmon.last_check.get() = minit;
            *TIME_SUP.inf_c.parmon.short_check_interval.get() = ERTS_INIT_SHORT_INTERVAL_COUNTER;

            if !ro.os_corrected_monotonic_time {
                ro.get_time = get_corrected_time;
            } else if ro.warp_mode == ErtsTimeWarpMode::MultiTimeWarp {
                ro.get_time = get_os_corrected_time;
            } else {
                ro.get_time = get_os_drift_corrected_time;
            }
        } else {
            ro.get_time = get_not_corrected_time;
            let stime = erts_os_system_time();
            *TIME_SUP.inf_c.sinit.get() = stime;
            let offset = stime - ERTS_MONOTONIC_BEGIN;
            *TIME_SUP.inf_c.not_corrected_moffset.get() = offset;
            init_time_offset(offset);
            *TIME_SUP.f_c.last_not_corrected_time.get() = 0;
        }

        WALL_CLOCK_PREV.store(0, Ordering::Relaxed);
        NOW_PREV.store(
            TIME_SUP.inf_c.offset.load(Ordering::Relaxed) / 1_000,
            Ordering::Relaxed,
        );
    }

    ERTS_CLKTCK_RESOLUTION / 1_000
}

/// `erts_late_init_time_sup` from `erl_time_sup.c:1305-1308`.
pub(crate) fn erts_late_init_time_sup() {
    sys_time::erts_late_sys_init_time();
}

/// `late_init_time_correction` plan from `erl_time_sup.c:913-947` and `1317-1321`.
pub(crate) fn late_init_time_correction_plan(
    esdp: &ErtsSchedulerData,
) -> Option<LateInitTimeCorrectionPlan> {
    if esdp.no != 1 {
        return None;
    }
    // SAFETY: `r_o` is read-only after single-threaded `erts_init_time_sup`.
    let ro = unsafe { &*TIME_SUP.r_o.get() };
    if !ro.correction {
        return None;
    }

    let mut quick_init_drift_adj = (ro.drift_adj.error / 1_000) == 0;
    let timeout = if quick_init_drift_adj {
        (ERTS_SHORT_TIME_CORRECTION_CHECK / 10) / 1_000_000
    } else {
        ERTS_SHORT_TIME_CORRECTION_CHECK / 1_000_000
    };

    let kind = if !ro.os_corrected_monotonic_time {
        LateInitCheckKind::InitCheckTimeCorrection
    } else if ro.warp_mode == ErtsTimeWarpMode::MultiTimeWarp {
        quick_init_drift_adj = false;
        LateInitCheckKind::CheckTimeOffset
    } else {
        LateInitCheckKind::CheckTimeCorrection
    };

    let now = get_time(Some(esdp));
    update_last_mtime(esdp, now as u64);
    let timeout_pos = get_timeout_pos(now, timeout);

    Some(LateInitTimeCorrectionPlan {
        kind,
        quick_init_drift_adj,
        timeout_pos,
    })
}

/// `erts_has_time_correction` from `erl_time_sup.c:1001-1005`.
pub(crate) fn erts_has_time_correction() -> bool {
    // SAFETY: `r_o` is read-only after init.
    unsafe { (*TIME_SUP.r_o.get()).correction }
}

/// `erts_time_warp_mode` from `erl_time_sup.c:1325-1328`.
pub(crate) fn erts_time_warp_mode() -> ErtsTimeWarpMode {
    // SAFETY: `r_o` is read-only after init.
    unsafe { (*TIME_SUP.r_o.get()).warp_mode }
}

/// `erts_time_offset_state` from `erl_time_sup.c:1330-1345`.
pub(crate) fn erts_time_offset_state() -> ErtsTimeOffsetState {
    match erts_time_warp_mode() {
        ErtsTimeWarpMode::NoTimeWarp => ErtsTimeOffsetState::Final,
        ErtsTimeWarpMode::SingleTimeWarp => {
            if TIME_SUP.inf_c.preliminary_offset.load(Ordering::Relaxed) != 0 {
                ErtsTimeOffsetState::Preliminary
            } else {
                ErtsTimeOffsetState::Final
            }
        }
        ErtsTimeWarpMode::MultiTimeWarp => ErtsTimeOffsetState::Volatile,
    }
}

/// `erts_finalize_time_offset` state step from `erl_time_sup.c:1359-1420`.
/// Returns `(previous_state, new_internal_offset_if_finalized)`.
pub(crate) fn finalize_time_offset_step() -> (ErtsTimeOffsetState, Option<ErtsMonotonicTime>) {
    match erts_time_warp_mode() {
        ErtsTimeWarpMode::NoTimeWarp => (ErtsTimeOffsetState::Final, None),
        ErtsTimeWarpMode::MultiTimeWarp => (ErtsTimeOffsetState::Volatile, None),
        ErtsTimeWarpMode::SingleTimeWarp => {
            let mut res = ErtsTimeOffsetState::Final;
            let mut changed_offset = None;
            let _guard = ERTS_GET_TIME_MTX.lock().unwrap_or_else(|e| e.into_inner());
            if TIME_SUP.inf_c.preliminary_offset.load(Ordering::Relaxed) != 0 {
                // SAFETY: `r_o` is read-only after init; `ERTS_GET_TIME_MTX` protects the
                // not-corrected state.
                let correction = unsafe { (*TIME_SUP.r_o.get()).correction };
                let mut new_offset = if !correction {
                    let stime = erts_os_system_time();
                    // SAFETY: `ERTS_GET_TIME_MTX` is held.
                    unsafe {
                        let moffset_p = TIME_SUP.inf_c.not_corrected_moffset.get();
                        let last_p = TIME_SUP.f_c.last_not_corrected_time.get();
                        let mtime = stime - *moffset_p;
                        if mtime >= *last_p {
                            *last_p = mtime;
                            *moffset_p
                        } else {
                            let mtime = *last_p;
                            let offset = stime - mtime;
                            *moffset_p = offset;
                            offset
                        }
                    }
                } else {
                    let (mtime, stime) = finalize_corrected_time_offset();
                    stime - mtime
                };
                new_offset = (new_offset / 1_000) * 1_000;
                set_time_offset(new_offset);
                TIME_SUP
                    .inf_c
                    .preliminary_offset
                    .store(0, Ordering::Relaxed);
                changed_offset = Some(new_offset);
                res = ErtsTimeOffsetState::Preliminary;
            }
            (res, changed_offset)
        }
    }
}

/// `erts_get_monotonic_start_time` from `erl_time_sup.c:2149-2152`.
pub(crate) fn erts_get_monotonic_start_time() -> ErtsMonotonicTime {
    // SAFETY: `ERTS_TIME_SUP.r_o` is read-only after init.
    unsafe { (*ERTS_TIME_SUP.r_o.get()).start }
}

/// `erts_get_monotonic_end_time` from `erl_time_sup.c:2155-2158` and `erl_time.h:403-407`.
pub(crate) fn erts_get_monotonic_end_time() -> ErtsMonotonicTime {
    let start = erts_get_monotonic_start_time();
    if start < 0 {
        start + (ERTS_MONOTONIC_END - ERTS_MONOTONIC_BEGIN)
    } else {
        ERTS_MONOTONIC_END - start
    }
}

/// `erts_monotonic_time_source` fields from `erl_time_sup.c:2161-2219`.
pub(crate) fn erts_monotonic_time_source() -> Option<OsMonotonicTimeSource> {
    // SAFETY: `r_o` is read-only after init.
    let ro = unsafe { &*TIME_SUP.r_o.get() };
    if ro.os_monotonic_time_disable {
        return None;
    }
    let time = erts_os_monotonic_time();
    Some(OsMonotonicTimeSource {
        function: ro.os_monotonic_time_func,
        clock_id: ro.os_monotonic_time_clock_id,
        resolution: ro.os_monotonic_time_resolution,
        used_resolution: ro.os_monotonic_time_used_resolution,
        extended: ro.os_monotonic_time_extended != 0,
        parallel: !ro.os_monotonic_time_locked,
        time,
    })
}

/// `erts_system_time_source` fields from `erl_time_sup.c:2222-2262`.
pub(crate) fn erts_system_time_source() -> OsSystemTimeSource {
    // SAFETY: `r_o` is read-only after init.
    let ro = unsafe { &*TIME_SUP.r_o.get() };
    let time = erts_os_system_time();
    OsSystemTimeSource {
        function: ro.os_system_time_func,
        clock_id: ro.os_system_time_clock_id,
        resolution: ro.os_system_time_resolution,
        parallel: true,
        time,
    }
}

/// `erts_wall_clock_elapsed_both` from `erl_time_sup.c:1491-1513`.
pub(crate) fn erts_wall_clock_elapsed_both(esdp: Option<&ErtsSchedulerData>) -> (i64, i64) {
    let now = get_time(esdp);
    if let Some(esdp) = esdp {
        update_last_mtime(esdp, now as u64);
    }
    let elapsed = (now / 1_000_000) - (ERTS_MONOTONIC_BEGIN / 1_000_000);
    let prev = WALL_CLOCK_PREV.swap(elapsed, Ordering::SeqCst);
    (elapsed, elapsed - prev)
}

/// `get_now` from `erl_time_sup.c:1853-1887`, returning strictly increasing microseconds.
pub(crate) fn get_now_micros(esdp: Option<&ErtsSchedulerData>) -> i64 {
    let mtime = get_time(esdp);
    let time_offset = TIME_SUP.inf_c.offset.load(Ordering::Acquire);
    if let Some(esdp) = esdp {
        update_last_mtime(esdp, mtime as u64);
    }
    let mut now = (mtime + time_offset) / 1_000;
    let mut prev = NOW_PREV.load(Ordering::Relaxed);
    loop {
        if now <= prev {
            now = prev + 1;
        }
        match NOW_PREV.compare_exchange_weak(prev, now, Ordering::SeqCst, Ordering::Relaxed) {
            Ok(_) => return now,
            Err(observed) => prev = observed,
        }
    }
}

/// Snapshot of `time_sup.r.o` fields for unit testing.
#[cfg(test)]
pub(crate) struct DebugTimeSupConfig {
    pub correction: bool,
    pub warp_mode: ErtsTimeWarpMode,
    pub os_corrected_monotonic_time: bool,
    pub adj_large_diff: ErtsMonotonicTime,
    pub adj_small_diff: ErtsMonotonicTime,
    pub drift_intervals: i32,
}

#[cfg(test)]
pub(crate) fn debug_config() -> DebugTimeSupConfig {
    // SAFETY: `r_o` is read-only after init.
    let ro = unsafe { &*TIME_SUP.r_o.get() };
    DebugTimeSupConfig {
        correction: ro.correction,
        warp_mode: ro.warp_mode,
        os_corrected_monotonic_time: ro.os_corrected_monotonic_time,
        adj_large_diff: ro.adj.large_diff,
        adj_small_diff: ro.adj.small_diff,
        drift_intervals: ro.drift_adj.intervals,
    }
}
