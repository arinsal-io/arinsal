//! Clock state and time-correction support shared by the VM and native APIs.
//!
//! Port of erts/emulator/beam/erl_time_sup.c and erts/emulator/beam/erl_time.h, OTP-29.1.1.

use crate::ErtsSchedulerData;
use crate::twheel::TWheelTimer;
use std::pin::Pin;
use std::sync::MutexGuard;

/// `ErtsMonotonicTime`: signed 64-bit monotonic timestamp in native units (nanoseconds).
// Port of erts/emulator/sys/unix/erl_unix_sys.h (`ErtsMonotonicTime`), OTP-29.1.1.
pub type ErtsMonotonicTime = i64;

/// `ErtsSystemTime`: signed 64-bit system timestamp in native units (nanoseconds).
// Port of erts/emulator/sys/unix/erl_unix_sys.h (`ErtsSystemTime`), OTP-29.1.1.
pub type ErtsSystemTime = i64;

/// `ERTS_COMPILE_TIME_MONOTONIC_TIME_UNIT` / `ERTS_MONOTONIC_TIME_UNIT` (nanoseconds).
// Port of erts/emulator/sys/unix/erl_unix_sys.h and erl_time.h, OTP-29.1.1.
pub const ERTS_MONOTONIC_TIME_UNIT: ErtsMonotonicTime = 1_000_000_000;

/// `ERTS_MONOTONIC_TIME_MIN`.
pub const ERTS_MONOTONIC_TIME_MIN: ErtsMonotonicTime = i64::MIN;

/// `ERTS_MONOTONIC_TIME_MAX`.
pub const ERTS_MONOTONIC_TIME_MAX: ErtsMonotonicTime = i64::MAX;

/// `ERTS_MONOTONIC_BEGIN = ERTS_MONOTONIC_TIME_UNIT` (1 second = 1_000_000_000 ns).
// Port of erts/emulator/beam/erl_time.h (`ERTS_MONOTONIC_BEGIN`), OTP-29.1.1.
pub const ERTS_MONOTONIC_BEGIN: ErtsMonotonicTime = ERTS_MONOTONIC_TIME_UNIT;

/// `ERTS_MONOTONIC_END = (ERTS_MONOTONIC_TIME_MAX / ERTS_MONOTONIC_TIME_UNIT) * ERTS_MONOTONIC_TIME_UNIT`.
// Port of erts/emulator/beam/erl_time.h (`ERTS_MONOTONIC_END`), OTP-29.1.1.
pub const ERTS_MONOTONIC_END: ErtsMonotonicTime =
    (ERTS_MONOTONIC_TIME_MAX / ERTS_MONOTONIC_TIME_UNIT) * ERTS_MONOTONIC_TIME_UNIT;

/// `ERTS_MONOTONIC_TIME_START_EXTERNAL` on the 64-bit nanosecond clock.
// Port of erts/emulator/beam/erl_time.h (`ERTS_MONOTONIC_TIME_START_EXTERNAL`), OTP-29.1.1.
pub const MONOTONIC_TIME_START_EXTERNAL: ErtsMonotonicTime =
    ((-(1_i64 << 59)) / ERTS_MONOTONIC_TIME_UNIT) * ERTS_MONOTONIC_TIME_UNIT;

/// The last external monotonic time before the signed 64-bit range ends.
// Port of erts/emulator/beam/erl_time.h (`ERTS_MONOTONIC_TIME_END_EXTERNAL`), OTP-29.1.1.
pub const MONOTONIC_TIME_END_EXTERNAL: ErtsMonotonicTime =
    MONOTONIC_TIME_START_EXTERNAL + (ERTS_MONOTONIC_END - ERTS_MONOTONIC_BEGIN);

/// `ERTS_MONOTONIC_OFFSET_NATIVE = ERTS_MONOTONIC_TIME_START_EXTERNAL - ERTS_MONOTONIC_BEGIN`.
// Port of erts/emulator/beam/erl_time.h (`ERTS_MONOTONIC_OFFSET_NATIVE`), OTP-29.1.1.
pub const ERTS_MONOTONIC_OFFSET_NATIVE: ErtsMonotonicTime =
    MONOTONIC_TIME_START_EXTERNAL - ERTS_MONOTONIC_BEGIN;

/// `ERTS_MONOTONIC_OFFSET_NSEC`.
pub const ERTS_MONOTONIC_OFFSET_NSEC: ErtsMonotonicTime = ERTS_MONOTONIC_OFFSET_NATIVE;

/// `ERTS_MONOTONIC_OFFSET_USEC`.
pub const ERTS_MONOTONIC_OFFSET_USEC: ErtsMonotonicTime = ERTS_MONOTONIC_OFFSET_NATIVE / 1_000;

/// `ERTS_MONOTONIC_OFFSET_MSEC`.
pub const ERTS_MONOTONIC_OFFSET_MSEC: ErtsMonotonicTime = ERTS_MONOTONIC_OFFSET_NATIVE / 1_000_000;

/// `ERTS_MONOTONIC_OFFSET_SEC`.
pub const ERTS_MONOTONIC_OFFSET_SEC: ErtsMonotonicTime =
    ERTS_MONOTONIC_OFFSET_NATIVE / ERTS_MONOTONIC_TIME_UNIT;

/// `ERTS_CLKTCK_RESOLUTION` (1000 ticks/second = 1 ms clock ticks).
// Port of erts/emulator/beam/erl_time.h (`ERTS_CLKTCK_RESOLUTION`), OTP-29.1.1.
pub const ERTS_CLKTCK_RESOLUTION: ErtsMonotonicTime = 1_000;

/// `ERTS_NAPI_TIME_ERROR__` (`ERL_NIF_TIME_ERROR` / `ERL_DRV_TIME_ERROR`).
pub const ERTS_NAPI_TIME_ERROR: i64 = i64::MIN;
/// `ERTS_NAPI_SEC__` (`ERL_NIF_SEC` / `ERL_DRV_SEC`).
pub const ERTS_NAPI_SEC: i32 = 0;
/// `ERTS_NAPI_MSEC__` (`ERL_NIF_MSEC` / `ERL_DRV_MSEC`).
pub const ERTS_NAPI_MSEC: i32 = 1;
/// `ERTS_NAPI_USEC__` (`ERL_NIF_USEC` / `ERL_DRV_USEC`).
pub const ERTS_NAPI_USEC: i32 = 2;
/// `ERTS_NAPI_NSEC__` (`ERL_NIF_NSEC` / `ERL_DRV_NSEC`).
pub const ERTS_NAPI_NSEC: i32 = 3;

/// `erts_time_sup__.r.o.start_offset` fields from `erl_time.h:162-168`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StartOffset {
    /// Offset in native units (`ERTS_MONOTONIC_OFFSET_NATIVE`).
    pub native: ErtsMonotonicTime,
    /// Offset in nanoseconds (`ERTS_MONOTONIC_OFFSET_NSEC`).
    pub nsec: ErtsMonotonicTime,
    /// Offset in microseconds (`ERTS_MONOTONIC_OFFSET_USEC`).
    pub usec: ErtsMonotonicTime,
    /// Offset in milliseconds (`ERTS_MONOTONIC_OFFSET_MSEC`).
    pub msec: ErtsMonotonicTime,
    /// Offset in seconds (`ERTS_MONOTONIC_OFFSET_SEC`).
    pub sec: ErtsMonotonicTime,
}

/// `ErtsTimeWarpMode` from `erl_time.h:74-78`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum ErtsTimeWarpMode {
    /// `ERTS_NO_TIME_WARP_MODE` (`no_time_warp`).
    NoTimeWarp = 0,
    /// `ERTS_SINGLE_TIME_WARP_MODE` (`single_time_warp`).
    SingleTimeWarp = 1,
    /// `ERTS_MULTI_TIME_WARP_MODE` (`multi_time_warp`).
    MultiTimeWarp = 2,
}

impl ErtsTimeWarpMode {
    /// Erlang atom name returned by `erlang:system_info(time_warp_mode)`.
    pub const fn as_atom_str(self) -> &'static str {
        match self {
            Self::NoTimeWarp => "no_time_warp",
            Self::SingleTimeWarp => "single_time_warp",
            Self::MultiTimeWarp => "multi_time_warp",
        }
    }
}

/// `ErtsTimeOffsetState` from `erl_time.h:126-130`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum ErtsTimeOffsetState {
    /// `ERTS_TIME_OFFSET_PRELIMINARY` (`preliminary`).
    Preliminary = 0,
    /// `ERTS_TIME_OFFSET_FINAL` (`final`).
    Final = 1,
    /// `ERTS_TIME_OFFSET_VOLATILE` (`volatile`).
    Volatile = 2,
}

impl ErtsTimeOffsetState {
    /// Erlang atom name returned by `erlang:system_info(time_offset)` and
    /// `erlang:system_flag(time_offset, finalize)`.
    pub const fn as_atom_str(self) -> &'static str {
        match self {
            Self::Preliminary => "preliminary",
            Self::Final => "final",
            Self::Volatile => "volatile",
        }
    }
}

/// Snapshot of `erlang:system_info(os_monotonic_time_source)` fields from `time_sup.r.o`.
// Port of erts/emulator/beam/erl_time_sup.c (`bld_monotonic_time_source`), OTP-29.1.1.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OsMonotonicTimeSource {
    /// OS function name (e.g. `"clock_gettime"`).
    pub function: &'static str,
    /// Optional clock identifier (e.g. `Some("CLOCK_MONOTONIC")`).
    pub clock_id: Option<&'static str>,
    /// Reported OS monotonic clock resolution in ticks/second.
    pub resolution: u64,
    /// Effective resolution used by ERTS.
    pub used_resolution: u64,
    /// Whether the OS monotonic counter is extended from a narrower width.
    pub extended: bool,
    /// Whether the clock can be read in parallel without locking.
    pub parallel: bool,
    /// Current raw OS monotonic clock reading (`os_monotonic_time()`).
    pub time: ErtsMonotonicTime,
}

/// Snapshot of `erlang:system_info(os_system_time_source)` fields from `time_sup.r.o`.
// Port of erts/emulator/beam/erl_time_sup.c (`bld_system_time_source`), OTP-29.1.1.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OsSystemTimeSource {
    /// OS function name (e.g. `"clock_gettime"`).
    pub function: &'static str,
    /// Optional clock identifier (e.g. `Some("CLOCK_REALTIME")`).
    pub clock_id: Option<&'static str>,
    /// Reported OS system clock resolution in ticks/second.
    pub resolution: u64,
    /// Whether the clock can be read in parallel without locking.
    pub parallel: bool,
    /// Current OS system time reading (`erts_os_system_time()`).
    pub time: ErtsSystemTime,
}

/// Which timer callback `late_init_time_correction` installs on scheduler 1's timer wheel.
// Port of erts/emulator/beam/erl_time_sup.c (`late_init_time_correction`), OTP-29.1.1.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LateInitCheckKind {
    /// Uncorrected OS monotonic clock: first fire runs `init_check_time_correction`.
    InitCheckTimeCorrection,
    /// OS-corrected monotonic clock in `multi_time_warp`: runs `check_time_offset`.
    CheckTimeOffset,
    /// OS-corrected monotonic clock in `no_time_warp` / `single_time_warp`: runs `check_time_correction`.
    CheckTimeCorrection,
}

/// Plan returned by [`late_init_time_correction_plan`] for scheduler 1's timer wheel setup.
// Port of erts/emulator/beam/erl_time_sup.c (`late_init_time_correction`), OTP-29.1.1.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LateInitTimeCorrectionPlan {
    /// Callback mode for scheduler 1's timer.
    pub kind: LateInitCheckKind,
    /// Pass null argument on the first tick so `check_time_correction` runs `init_drift_adj`.
    pub quick_init_drift_adj: bool,
    /// Initial wheel timeout position in millisecond ticks.
    pub timeout_pos: ErtsMonotonicTime,
}

/// Probe OS clock capabilities and initialize `erts_sys_time_data__` and `time_sup.r.o.os_*`.
// Port of erts/emulator/beam/erl_time_sup.c (`erts_init_sys_time_sup`), OTP-29.1.1.
pub fn erts_init_sys_time_sup() {
    crate::raw::erl_time_sup::erts_init_sys_time_sup();
}

/// Check whether the requested `(time_correction, time_warp_mode)` combination is supported.
// Port of erts/emulator/beam/erl_time_sup.c (`erts_check_time_adj_support`), OTP-29.1.1.
pub fn erts_check_time_adj_support(
    time_correction: bool,
    time_warp_mode: ErtsTimeWarpMode,
) -> bool {
    crate::raw::erl_time_sup::erts_check_time_adj_support(time_correction, time_warp_mode)
}

/// Initialize `time_sup` and `erts_time_sup__` with the boot time-correction and warp settings.
// Port of erts/emulator/beam/erl_time_sup.c (`erts_init_time_sup`), OTP-29.1.1.
pub fn erts_init_time_sup(
    time_correction: bool,
    time_warp_mode: ErtsTimeWarpMode,
) -> ErtsMonotonicTime {
    crate::raw::erl_time_sup::erts_init_time_sup(time_correction, time_warp_mode)
}

/// Late time-support initialization after `erts_init_scheduling`.
// Port of erts/emulator/beam/erl_time_sup.c (`erts_late_init_time_sup`), OTP-29.1.1.
pub fn erts_late_init_time_sup() {
    crate::raw::erl_time_sup::erts_late_init_time_sup();
}

/// Compute scheduler 1's initial time-correction / time-offset timer plan.
// Port of erts/emulator/beam/erl_time_sup.c (`erts_sched_init_time_sup`,
// `late_init_time_correction`), OTP-29.1.1.
pub fn late_init_time_correction_plan(
    esdp: &ErtsSchedulerData,
) -> Option<LateInitTimeCorrectionPlan> {
    crate::raw::erl_time_sup::late_init_time_correction_plan(esdp)
}

/// Borrow the permanently pinned `time_sup.inf.c.parmon.timer` wheel node.
// Port of erts/emulator/beam/erl_time_sup.c (`time_sup.inf.c.parmon.timer`), OTP-29.1.1.
pub fn parmon_timer() -> Pin<&'static TWheelTimer> {
    crate::raw::erl_time_sup::parmon_timer()
}

/// Acquire `erts_get_time_mtx` (protects `time_offset_monitors` and non-corrected clock state).
// Port of erts/emulator/beam/erl_time_sup.c (`erts_get_time_mtx`), OTP-29.1.1.
pub fn lock_get_time_mtx() -> MutexGuard<'static, ()> {
    crate::raw::erl_time_sup::lock_get_time_mtx()
}

/// Execute one `check_time_offset` tick, returning `(next_timeout_pos, changed_internal_offset)`.
// Port of erts/emulator/beam/erl_time_sup.c (`check_time_offset`), OTP-29.1.1.
pub fn check_time_offset_step(
    esdp: &ErtsSchedulerData,
) -> (ErtsMonotonicTime, Option<ErtsMonotonicTime>) {
    crate::raw::erl_time_sup::check_time_offset_step(esdp)
}

/// Initialize the drift measurement ring buffer on the first uncorrected time-correction tick.
// Port of erts/emulator/beam/erl_time_sup.c (`init_check_time_correction`), OTP-29.1.1.
pub fn init_check_time_correction_step(esdp: Option<&ErtsSchedulerData>) {
    crate::raw::erl_time_sup::init_check_time_correction_step(esdp);
}

/// Execute one `check_time_correction` tick, returning `(next_timeout_pos, changed_internal_offset)`.
// Port of erts/emulator/beam/erl_time_sup.c (`check_time_correction`), OTP-29.1.1.
pub fn check_time_correction_step(
    esdp: Option<&ErtsSchedulerData>,
    init_drift_adj: bool,
) -> (ErtsMonotonicTime, Option<ErtsMonotonicTime>) {
    crate::raw::erl_time_sup::check_time_correction_step(esdp, init_drift_adj)
}

/// Read the raw OS monotonic clock in native nanosecond units (`erts_os_monotonic_time`).
// Port of erts/emulator/sys/unix/erl_unix_sys.h (`erts_os_monotonic_time`), OTP-29.1.1.
#[inline]
pub fn erts_os_monotonic_time() -> ErtsMonotonicTime {
    crate::raw::sys_time::erts_os_monotonic_time()
}

/// Read the raw OS system wall clock in native nanosecond units (`erts_os_system_time`).
// Port of erts/emulator/sys/unix/sys_time.c (`erts_os_system_time`), OTP-29.1.1.
#[inline]
pub fn erts_os_system_time() -> ErtsSystemTime {
    crate::raw::sys_time::erts_os_system_time()
}

/// Read OS monotonic time and OS system time together (`erts_os_times`).
// Port of erts/emulator/sys/unix/erl_unix_sys.h (`erts_os_times`), OTP-29.1.1.
#[inline]
pub fn erts_os_times() -> (ErtsMonotonicTime, ErtsSystemTime) {
    crate::raw::sys_time::erts_os_times()
}

/// Read internal Erlang monotonic time and refresh the calling scheduler's clock state.
// Port of erts/emulator/beam/erl_time_sup.c (`erts_get_monotonic_time`, `update_last_mtime`),
// OTP-29.1.1.
#[inline]
pub fn erts_get_monotonic_time(esdp: &ErtsSchedulerData) -> u64 {
    let mtime = crate::raw::erl_time_sup::get_time(Some(esdp));
    update_last_mtime(esdp, mtime as u64);
    mtime as u64
}

/// Read internal Erlang monotonic time, resolving `erts_get_scheduler_data()` if `esdp` is `None`.
// Port of erts/emulator/beam/erl_time_sup.c (`erts_get_monotonic_time`), OTP-29.1.1.
#[inline]
pub fn erts_get_monotonic_time_opt(esdp: Option<&ErtsSchedulerData>) -> ErtsMonotonicTime {
    if let Some(esdp) = esdp {
        let mtime = crate::raw::erl_time_sup::get_time(Some(esdp));
        update_last_mtime(esdp, mtime as u64);
        mtime
    } else {
        crate::with_head(|esdp| {
            let mtime = crate::raw::erl_time_sup::get_time(Some(esdp));
            update_last_mtime(esdp, mtime as u64);
            mtime
        })
        .unwrap_or_else(|| crate::raw::erl_time_sup::get_time(None))
    }
}

/// Read internal Erlang monotonic time without updating `last_monotonic_time`.
/// Used by BIFs that read `time_offset` between `get_time` and `update_last_mtime`.
// Port of erts/emulator/beam/erl_time_sup.c (`time_sup.r.o.get_time`), OTP-29.1.1.
#[inline]
pub fn get_monotonic_time_raw(esdp: Option<&ErtsSchedulerData>) -> ErtsMonotonicTime {
    crate::raw::erl_time_sup::get_time(esdp)
}

/// Record the scheduler's latest monotonic reading and reset its clock-check reduction count.
// Port of erts/emulator/beam/erl_time_sup.c (`update_last_mtime`), OTP-29.1.1.
#[inline]
pub fn update_last_mtime(esdp: &ErtsSchedulerData, mtime: u64) {
    let prev = esdp.last_monotonic_time.get();
    if prev > mtime {
        eprintln!(
            "Erlang monotonic time stepped backwards!\nPrevious time: {prev}\nCurrent time:  {mtime}"
        );
        std::process::abort();
    }
    esdp.last_monotonic_time.set(mtime);
    esdp.check_time_reds.set(0);
}

/// Verify per-scheduler monotonicity of raw OS monotonic clock readings.
// Port of erts/emulator/beam/erl_time_sup.c (`check_os_monotonic_time`), OTP-29.1.1.
#[inline]
pub fn check_os_monotonic_time(esdp: Option<&ErtsSchedulerData>, mtime: ErtsMonotonicTime) {
    if let Some(esdp) = esdp {
        let prev = esdp.last_os_monotonic_time.get();
        if prev > mtime {
            eprintln!(
                "OS monotonic time stepped backwards!\nPrevious time: {prev}\nCurrent time:  {mtime}"
            );
            std::process::abort();
        }
        esdp.last_os_monotonic_time.set(mtime);
    }
}

/// Read the internal time offset (`erlang:system_time/0 - internal_monotonic_time`).
// Port of erts/emulator/beam/erl_time_sup.c (`erts_get_time_offset`), OTP-29.1.1.
#[inline]
pub fn erts_get_time_offset() -> ErtsMonotonicTime {
    crate::raw::erl_time_sup::get_time_offset()
}

/// Whether time correction is enabled (`erlang:system_info(time_correction)`).
// Port of erts/emulator/beam/erl_time_sup.c (`erts_has_time_correction`), OTP-29.1.1.
pub fn erts_has_time_correction() -> bool {
    crate::raw::erl_time_sup::erts_has_time_correction()
}

/// Active time warp mode (`erlang:system_info(time_warp_mode)`).
// Port of erts/emulator/beam/erl_time_sup.c (`erts_time_warp_mode`), OTP-29.1.1.
pub fn erts_time_warp_mode() -> ErtsTimeWarpMode {
    crate::raw::erl_time_sup::erts_time_warp_mode()
}

/// Current time offset state (`erlang:system_info(time_offset)`).
// Port of erts/emulator/beam/erl_time_sup.c (`erts_time_offset_state`), OTP-29.1.1.
pub fn erts_time_offset_state() -> ErtsTimeOffsetState {
    crate::raw::erl_time_sup::erts_time_offset_state()
}

/// Finalize the time offset in `single_time_warp` mode, returning
/// `(previous_state, new_internal_offset_if_finalized)`.
// Port of erts/emulator/beam/erl_time_sup.c (`erts_finalize_time_offset`), OTP-29.1.1.
pub fn finalize_time_offset_step() -> (ErtsTimeOffsetState, Option<ErtsMonotonicTime>) {
    crate::raw::erl_time_sup::finalize_time_offset_step()
}

/// `erlang:system_info(start_time)` from `erts_time_sup__.r.o.start`.
// Port of erts/emulator/beam/erl_time_sup.c (`erts_get_monotonic_start_time`), OTP-29.1.1.
pub fn erts_get_monotonic_start_time() -> ErtsMonotonicTime {
    crate::raw::erl_time_sup::erts_get_monotonic_start_time()
}

/// `erlang:system_info(end_time)`.
// Port of erts/emulator/beam/erl_time_sup.c (`erts_get_monotonic_end_time`), OTP-29.1.1.
pub fn erts_get_monotonic_end_time() -> ErtsMonotonicTime {
    crate::raw::erl_time_sup::erts_get_monotonic_end_time()
}

/// `erlang:system_info(os_monotonic_time_source)` fields from `time_sup.r.o`.
// Port of erts/emulator/beam/erl_time_sup.c (`erts_monotonic_time_source`), OTP-29.1.1.
pub fn erts_monotonic_time_source() -> Option<OsMonotonicTimeSource> {
    crate::raw::erl_time_sup::erts_monotonic_time_source()
}

/// `erlang:system_info(os_system_time_source)` fields from `time_sup.r.o`.
// Port of erts/emulator/beam/erl_time_sup.c (`erts_system_time_source`), OTP-29.1.1.
pub fn erts_system_time_source() -> OsSystemTimeSource {
    crate::raw::erl_time_sup::erts_system_time_source()
}

/// Wall clock total elapsed milliseconds since boot and delta since the previous call.
// Port of erts/emulator/beam/erl_time_sup.c (`erts_wall_clock_elapsed_both`), OTP-29.1.1.
pub fn erts_wall_clock_elapsed_both(esdp: Option<&ErtsSchedulerData>) -> (i64, i64) {
    if esdp.is_some() {
        crate::raw::erl_time_sup::erts_wall_clock_elapsed_both(esdp)
    } else {
        crate::with_head(|esdp| crate::raw::erl_time_sup::erts_wall_clock_elapsed_both(Some(esdp)))
            .unwrap_or_else(|| crate::raw::erl_time_sup::erts_wall_clock_elapsed_both(None))
    }
}

/// Next strictly increasing microsecond timestamp (`erlang:now/0`, `enif_now_time`, `driver_get_now`).
// Port of erts/emulator/beam/erl_time_sup.c (`get_now`), OTP-29.1.1.
pub fn get_now_micros() -> i64 {
    crate::with_head(|esdp| crate::raw::erl_time_sup::get_now_micros(Some(esdp)))
        .unwrap_or_else(|| crate::raw::erl_time_sup::get_now_micros(None))
}

/// `sys_get_cputime`: the CPU time of the calling thread.
// Port of erts/emulator/sys/unix/erl_unix_sys.h (sys_get_cputime with
// HAVE_CLOCK_GETTIME_CPU_TIME), OTP-29.1.1.
pub fn sys_get_cputime() -> rustix::time::Timespec {
    rustix::time::clock_gettime(rustix::time::ClockId::ThreadCPUTime)
}

/// `erts_get_now_cpu(&megasec, &sec, &microsec)` (`enif_cpu_time`, CPU trace timestamps).
// Port of erts/emulator/beam/erl_time_sup.c (erts_get_now_cpu), OTP-29.1.1.
pub fn erts_get_now_cpu() -> (i64, i64, i64) {
    let tp = sys_get_cputime();
    let seconds = tp.tv_sec;
    (
        (seconds / 1_000_000) % 1_000_000,
        seconds % 1_000_000,
        tp.tv_nsec / 1000,
    )
}

/// Native API monotonic time (`enif_monotonic_time` / `erl_drv_monotonic_time`).
// Port of erts/emulator/beam/erl_time_sup.c (`erts_napi_monotonic_time`), OTP-29.1.1.
pub fn erts_napi_monotonic_time(time_unit: i32) -> i64 {
    crate::with_head(|esdp| {
        let mtime = crate::raw::erl_time_sup::get_time(Some(esdp));
        update_last_mtime(esdp, mtime as u64);
        match time_unit {
            ERTS_NAPI_SEC => (mtime / ERTS_MONOTONIC_TIME_UNIT) + ERTS_MONOTONIC_OFFSET_SEC,
            ERTS_NAPI_MSEC => (mtime / 1_000_000) + ERTS_MONOTONIC_OFFSET_MSEC,
            ERTS_NAPI_USEC => (mtime / 1_000) + ERTS_MONOTONIC_OFFSET_USEC,
            ERTS_NAPI_NSEC => mtime + ERTS_MONOTONIC_OFFSET_NSEC,
            _ => ERTS_NAPI_TIME_ERROR,
        }
    })
    .unwrap_or(ERTS_NAPI_TIME_ERROR)
}

/// Native API time offset (`enif_time_offset` / `erl_drv_time_offset`).
// Port of erts/emulator/beam/erl_time_sup.c (`erts_napi_time_offset`), OTP-29.1.1.
pub fn erts_napi_time_offset(time_unit: i32) -> i64 {
    crate::with_head(|_| {
        let offs = crate::raw::erl_time_sup::get_time_offset();
        match time_unit {
            ERTS_NAPI_SEC => (offs / ERTS_MONOTONIC_TIME_UNIT) - ERTS_MONOTONIC_OFFSET_SEC,
            ERTS_NAPI_MSEC => (offs / 1_000_000) - ERTS_MONOTONIC_OFFSET_MSEC,
            ERTS_NAPI_USEC => (offs / 1_000) - ERTS_MONOTONIC_OFFSET_USEC,
            ERTS_NAPI_NSEC => offs - ERTS_MONOTONIC_OFFSET_NSEC,
            _ => ERTS_NAPI_TIME_ERROR,
        }
    })
    .unwrap_or(ERTS_NAPI_TIME_ERROR)
}

/// Native API floor unit conversion (`enif_convert_time_unit` / `erl_drv_convert_time_unit`).
// Port of erts/emulator/beam/erl_time_sup.c (`erts_napi_convert_time_unit`), OTP-29.1.1.
pub fn erts_napi_convert_time_unit(val: i64, from: i32, to: i32) -> i64 {
    let ffreq: i64 = match from {
        ERTS_NAPI_SEC => 1,
        ERTS_NAPI_MSEC => 1_000,
        ERTS_NAPI_USEC => 1_000_000,
        ERTS_NAPI_NSEC => 1_000_000_000,
        _ => return ERTS_NAPI_TIME_ERROR,
    };
    let tfreq: i64 = match to {
        ERTS_NAPI_SEC => 1,
        ERTS_NAPI_MSEC => 1_000,
        ERTS_NAPI_USEC => 1_000_000,
        ERTS_NAPI_NSEC => 1_000_000_000,
        _ => return ERTS_NAPI_TIME_ERROR,
    };
    if tfreq >= ffreq {
        return val.wrapping_mul(tfreq / ffreq);
    }
    let denom = ffreq / tfreq;
    if val >= 0 {
        val / denom
    } else {
        (val - (denom - 1)) / denom
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raw::erl_time_sup::{
        ErtsMonotonicCorrection, ErtsMonotonicCorrectionInstance, calc_corrected_erl_mtime,
        debug_config,
    };

    #[test]
    fn constants_match_otp29_64bit_nanosecond() {
        assert_eq!(ERTS_MONOTONIC_TIME_UNIT, 1_000_000_000);
        assert_eq!(ERTS_MONOTONIC_BEGIN, 1_000_000_000);
        assert_eq!(MONOTONIC_TIME_START_EXTERNAL, -576_460_752_000_000_000);
        assert_eq!(MONOTONIC_TIME_END_EXTERNAL, 8_646_911_283_000_000_000);
        assert_eq!(ERTS_MONOTONIC_OFFSET_NATIVE, -576_460_753_000_000_000);
        assert_eq!(
            ERTS_MONOTONIC_BEGIN + ERTS_MONOTONIC_OFFSET_NATIVE,
            MONOTONIC_TIME_START_EXTERNAL
        );
        assert_eq!(
            ERTS_MONOTONIC_END + ERTS_MONOTONIC_OFFSET_NATIVE,
            MONOTONIC_TIME_END_EXTERNAL
        );
    }

    #[test]
    fn default_init_and_sources() {
        erts_init_sys_time_sup();
        assert!(erts_check_time_adj_support(
            true,
            ErtsTimeWarpMode::MultiTimeWarp
        ));
        assert_eq!(erts_init_time_sup(true, ErtsTimeWarpMode::MultiTimeWarp), 1);
        erts_late_init_time_sup();

        let cfg = debug_config();
        assert!(cfg.correction);
        assert_eq!(cfg.warp_mode, ErtsTimeWarpMode::MultiTimeWarp);
        assert_eq!(cfg.adj_large_diff, 500_000);
        assert_eq!(cfg.adj_small_diff, 50_000);
        #[cfg(target_os = "linux")]
        assert!(cfg.os_corrected_monotonic_time);
        // erl_time_sup.c erts_init_time_sup: corrected OS monotonic time has no drift
        // intervals, otherwise 5..=ERTS_MAX_DRIFT_INTERVALS.
        if cfg.os_corrected_monotonic_time {
            assert_eq!(cfg.drift_intervals, 0);
        } else {
            assert!(cfg.drift_intervals >= 5);
        }

        assert!(erts_has_time_correction());
        assert_eq!(erts_time_warp_mode(), ErtsTimeWarpMode::MultiTimeWarp);
        assert_eq!(erts_time_offset_state(), ErtsTimeOffsetState::Volatile);
        assert_eq!(
            finalize_time_offset_step(),
            (ErtsTimeOffsetState::Volatile, None)
        );
        assert_eq!(
            erts_get_monotonic_start_time(),
            MONOTONIC_TIME_START_EXTERNAL
        );
        assert_eq!(erts_get_monotonic_end_time(), MONOTONIC_TIME_END_EXTERNAL);

        let mono = erts_monotonic_time_source().expect("OS monotonic source present");
        assert_eq!(mono.function, "clock_gettime");
        assert!(mono.resolution > 0);
        assert_eq!(mono.used_resolution, mono.resolution);
        assert!(!mono.extended);
        assert!(mono.parallel);
        assert!(mono.time > 0);

        let sys = erts_system_time_source();
        assert_eq!(sys.function, "clock_gettime");
        assert_eq!(sys.clock_id, Some("CLOCK_REALTIME"));
        assert!(sys.resolution > 0);
        assert!(sys.parallel);
        assert!(sys.time > 0);

        let m1 = erts_get_monotonic_time_opt(None);
        let m2 = erts_get_monotonic_time_opt(None);
        assert!(m1 >= ERTS_MONOTONIC_BEGIN);
        assert!(m2 >= m1);
        let offset = erts_get_time_offset();
        let sys_now = erts_os_system_time();
        assert!((m2 + offset - sys_now).abs() < 1_000_000_000);

        let n1 = get_now_micros();
        let n2 = get_now_micros();
        assert!(n2 > n1);
    }

    #[test]
    fn corrected_time_arithmetic_matches_erts() {
        let ci = ErtsMonotonicCorrectionInstance {
            erl_mtime: ERTS_MONOTONIC_BEGIN,
            os_mtime: 10_000_000_000,
            correction: ErtsMonotonicCorrection {
                drift: 500_000, // +0.05% drift
                error: 20,      // +20/2048 (~+1%) error correction
            },
        };
        let os_mtime = 11_000_000_000; // +1 second
        let (erl_drift_os, diff_os) = calc_corrected_erl_mtime(os_mtime, &ci, true);
        assert_eq!(diff_os, 1_000_000_000);
        assert_eq!(
            erl_drift_os,
            ERTS_MONOTONIC_BEGIN + 1_000_000_000 + (20 * 1_000_000_000) / 2048
        );

        let (erl_drift_erts, diff_erts) = calc_corrected_erl_mtime(os_mtime, &ci, false);
        assert_eq!(diff_erts, 1_000_500_000);
        assert_eq!(
            erl_drift_erts,
            ERTS_MONOTONIC_BEGIN + 1_000_500_000 + (20 * 1_000_500_000) / 2048
        );
    }

    #[test]
    fn napi_convert_time_unit_floors_negatives() {
        assert_eq!(
            erts_napi_convert_time_unit(-1500, ERTS_NAPI_MSEC, ERTS_NAPI_SEC),
            -2
        );
        assert_eq!(
            erts_napi_convert_time_unit(-1000, ERTS_NAPI_MSEC, ERTS_NAPI_SEC),
            -1
        );
        assert_eq!(
            erts_napi_convert_time_unit(1500, ERTS_NAPI_MSEC, ERTS_NAPI_SEC),
            1
        );
        assert_eq!(
            erts_napi_convert_time_unit(2, ERTS_NAPI_SEC, ERTS_NAPI_MSEC),
            2000
        );
        assert_eq!(
            erts_napi_convert_time_unit(0, 99, ERTS_NAPI_SEC),
            ERTS_NAPI_TIME_ERROR
        );
    }

    #[test]
    fn single_time_warp_mode_finalization() {
        erts_init_sys_time_sup();
        assert_eq!(
            erts_init_time_sup(true, ErtsTimeWarpMode::SingleTimeWarp),
            1
        );
        erts_late_init_time_sup();
        assert_eq!(erts_time_warp_mode(), ErtsTimeWarpMode::SingleTimeWarp);
        assert_eq!(erts_time_offset_state(), ErtsTimeOffsetState::Preliminary);
        let (prev, changed) = finalize_time_offset_step();
        assert_eq!(prev, ErtsTimeOffsetState::Preliminary);
        assert!(changed.is_some());
        assert_eq!(erts_time_offset_state(), ErtsTimeOffsetState::Final);
        assert_eq!(
            finalize_time_offset_step(),
            (ErtsTimeOffsetState::Final, None)
        );
        let m1 = erts_get_monotonic_time_opt(None);
        let m2 = erts_get_monotonic_time_opt(None);
        assert!(m1 >= ERTS_MONOTONIC_BEGIN);
        assert!(m2 >= m1);
    }

    #[test]
    fn no_time_correction_mode() {
        erts_init_sys_time_sup();
        assert_eq!(
            erts_init_time_sup(false, ErtsTimeWarpMode::MultiTimeWarp),
            1
        );
        erts_late_init_time_sup();
        assert!(!erts_has_time_correction());
        assert_eq!(erts_time_warp_mode(), ErtsTimeWarpMode::MultiTimeWarp);
        let m1 = erts_get_monotonic_time_opt(None);
        let m2 = erts_get_monotonic_time_opt(None);
        assert!(m1 >= ERTS_MONOTONIC_BEGIN);
        assert!(m2 >= m1);
    }
}
