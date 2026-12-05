//! Clock and calendar BIFs.
//!
//! Port of erts/emulator/beam/erl_time_sup.c, bif.c, and erl_bif_os.c, OTP-29.1.1.

use crate::Process;
use crate::bif_table::bif_args;
use crate::natives::bif::{
    bif_badarg, bif_system_limit, erts_bif_prep_error, erts_bif_prep_trap_ret,
};

static CONVERT_TIME_UNIT_EXPORT: std::sync::OnceLock<&'static arinsal_term::ExportEntry> =
    std::sync::OnceLock::new();

/// Cache the export used when the C time conversion helper delegates to `erlang.erl`.
// Port of erts/emulator/beam/erl_time_sup.c (init_time), OTP-29.1.1.
pub(crate) fn init_trap_exports() {
    crate::bif_traps::init_export_ref(&CONVERT_TIME_UNIT_EXPORT, "erlang", "convert_time_unit", 3);
}

fn convert_time_unit_export() -> &'static arinsal_term::ExportEntry {
    CONVERT_TIME_UNIT_EXPORT
        .get()
        .expect("convert_time_unit export initialized by erl_init")
}
use arinsal_beamasm::ProcessHeader;
use arinsal_erts_process::erl_time_sup;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::{Term, TermBuilder, global_atoms, tuple2_at, tuple3_at};
use libc::{time_t, tm};
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[path = "erl_time_sup/raw.rs"]
mod raw;

// Port of erts/emulator/beam/erl_time_sup.c (runtime_prev, wall_clock_prev), OTP-29.1.1.
#[repr(align(64))]
struct WallClockPrev(AtomicI64);
static WALL_CLOCK_PREV: WallClockPrev = WallClockPrev(AtomicI64::new(0));

/// User CPU time in milliseconds and the change since the preceding sample.
// Port of erts/emulator/beam/erl_time_sup.c (erts_runtime_elapsed_both), OTP-29.1.1.
pub(super) fn erts_runtime_elapsed_both() -> (i64, i64) {
    let sample = raw::process_runtime_ms();
    let previous = raw::replace_runtime_sample(sample);
    (sample.0, sample.0 - previous.0)
}

/// Monotonic time since boot and the change since the preceding wall clock sample.
// Port of erts/emulator/beam/erl_time_sup.c (erts_wall_clock_elapsed_both), OTP-29.1.1.
pub(super) fn erts_wall_clock_elapsed_both(
    esdp: Option<&arinsal_erts_process::ErtsSchedulerData>,
) -> (i64, i64) {
    let now = erl_time_sup::monotonic_time_raw_nanos();
    if let Some(esdp) = esdp {
        erl_time_sup::update_last_mtime(esdp, now as u64);
    }
    let elapsed = now / 1_000_000;
    let previous = WALL_CLOCK_PREV.0.swap(elapsed, Ordering::SeqCst);
    (elapsed, elapsed - previous)
}

const NATIVE: i128 = 1_000_000_000;

fn integer(process: &mut Process, value: i128) -> Term {
    TermBuilder::new(&mut ProcessHeapHandle(&mut process.heap)).int_from_i128(value)
}

fn tuple3(process: &mut Process, a: Term, b: Term, c: Term) -> Term {
    TermBuilder::new(&mut ProcessHeapHandle(&mut process.heap)).tuple3(a, b, c)
}

fn tuple3_i64(process: &mut Process, a: i64, b: i64, c: i64) -> Term {
    let (Some(a), Some(b), Some(c)) = (Term::small(a), Term::small(b), Term::small(c)) else {
        return erts_bif_prep_error(process, arinsal_term::exc::EXC_SYSTEM_LIMIT);
    };
    tuple3(process, a, b, c)
}

// Port of erts/emulator/beam/bif.c (localtime_0, universaltime_0, localtime_to_universaltime_2,
// universaltime_to_localtime_1, posixtime_to_universaltime_1), OTP-29.1.1.
fn datetime(process: &mut Process, value: Calendar) -> Term {
    let (Some(year), Some(month), Some(day), Some(hour), Some(minute), Some(second)) = (
        Term::small(value.year),
        Term::small(value.month),
        Term::small(value.day),
        Term::small(value.hour),
        Term::small(value.minute),
        Term::small(value.second),
    ) else {
        return erts_bif_prep_error(process, arinsal_term::exc::EXC_SYSTEM_LIMIT);
    };
    // Keep the whole result in one HAlloc so it moves to a fragment together.
    let hp = process.heap.alloc_halloc(4 + 4 + 3);
    let date = tuple3_at(hp, year, month, day);
    let time = tuple3_at(hp.wrapping_add(4), hour, minute, second);
    tuple2_at(hp.wrapping_add(8), date, time)
}

fn atom_name(term: Term) -> Option<&'static str> {
    global_atoms().text(term.as_atom()?)
}

fn positive_integer(term: Term) -> Option<arinsal_etf::BigInt> {
    let value = crate::natives::raw::integer(term)?;
    (!value.is_negative() && !value.is_zero()).then_some(value)
}

fn known_unit(term: Term) -> Option<i128> {
    Some(match atom_name(term)? {
        "native" | "nanosecond" | "nano_seconds" => NATIVE,
        "microsecond" | "micro_seconds" => 1_000_000,
        "millisecond" | "milli_seconds" => 1_000,
        "second" | "seconds" => 1,
        _ => return None,
    })
}

/// `time_unit_conversion`: standard units stay in the BIF; the other cases trap to the
/// preloaded `erlang:convert_time_unit/3`, preserving its floor arithmetic and error info.
// Port of erts/emulator/beam/erl_time_sup.c (time_unit_conversion), OTP-29.1.1.
fn convert_native(process: &mut Process, value: i128, unit: Term, offset_multiplier: i8) -> Term {
    let external_value = value
        + i128::from(offset_multiplier) * i128::from(erl_time_sup::MONOTONIC_TIME_START_EXTERNAL);
    if value >= 0 && atom_name(unit) != Some("perf_counter") {
        let frequency = known_unit(unit).or_else(|| match unit.as_small() {
            Some(frequency @ (1 | 1_000 | 1_000_000 | 1_000_000_000)) => {
                Some(i128::from(frequency))
            }
            _ => None,
        });
        if let Some(frequency) = frequency {
            let result = value * frequency / NATIVE;
            let offset = i128::from(offset_multiplier)
                * i128::from(erl_time_sup::MONOTONIC_TIME_START_EXTERNAL)
                * frequency
                / NATIVE;
            return integer(process, result + offset);
        }
        if positive_integer(unit).is_none() {
            return erts_bif_prep_error(process, arinsal_term::exc::EXC_BADARG);
        }
    }
    // trap_to_erlang_code: `val + muloff*ERTS_MONOTONIC_OFFSET_NATIVE`.
    let native = Term::make_small(NATIVE as i64);
    let value = integer(process, external_value);
    erts_bif_prep_trap_ret(process, convert_time_unit_export(), &[value, native, unit])
}

fn raw_time_offset_nanos() -> Option<i128> {
    erl_time_sup::time_offset_raw_nanos()
}

// Port of erts/emulator/beam/erl_time_sup.c (get_sys_now), OTP-29.1.1.
fn system_nanos() -> i128 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos() as i128,
        Err(error) => -(error.duration().as_nanos() as i128),
    }
}

/// `erlang:monotonic_time/0`.
// Port of erts/emulator/beam/erl_time_sup.c (monotonic_time_0), OTP-29.1.1.
pub(crate) extern "C" fn monotonic_time_0(c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let value = crate::erts_proc_sched_data_ref(process, |esdp| {
        i128::from(erl_time_sup::erts_get_monotonic_time(esdp))
            + i128::from(erl_time_sup::MONOTONIC_TIME_START_EXTERNAL)
    })
    .expect("monotonic_time runs on a scheduler");
    if let Ok(value) = i64::try_from(value)
        && let Some(term) = Term::small(value)
    {
        return crate::native_hooks::raw(term);
    }
    integer(process, value).word()
}

/// `erlang:monotonic_time/1`.
// Port of erts/emulator/beam/erl_time_sup.c (monotonic_time_1), OTP-29.1.1.
pub(crate) extern "C" fn monotonic_time_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let [unit] = bif_args::<1>(reg);
    let raw = crate::erts_proc_sched_data_ref(process, |esdp| {
        erl_time_sup::erts_get_monotonic_time(esdp)
    })
    .expect("monotonic_time runs on a scheduler");
    convert_native(process, i128::from(raw), unit, 1).word()
}

/// `erlang:system_time/0`.
// Port of erts/emulator/beam/erl_time_sup.c (system_time_0), OTP-29.1.1.
pub(crate) extern "C" fn system_time_0(c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let Some(value) = get_system_time(process) else {
        return bif_system_limit(c_p);
    };
    integer(process, value).word()
}

/// `erlang:system_time/1`.
// Port of erts/emulator/beam/erl_time_sup.c (system_time_1), OTP-29.1.1.
pub(crate) extern "C" fn system_time_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let [unit] = bif_args::<1>(reg);
    let Some(value) = get_system_time(process) else {
        return bif_system_limit(c_p);
    };
    convert_native(process, value, unit, 0).word()
}

// Port of erts/emulator/beam/erl_time_sup.c (system_time_0, system_time_1, timestamp_0),
// OTP-29.1.1: get_time, get_time_offset, then update_last_mtime.
fn get_system_time(c_p: &Process) -> Option<i128> {
    crate::erts_proc_sched_data_ref(c_p, |esdp| {
        let mtime = erl_time_sup::monotonic_time_raw_nanos();
        let offset = raw_time_offset_nanos()?;
        erl_time_sup::update_last_mtime(esdp, mtime as u64);
        Some(i128::from(mtime) + offset)
    })
    .expect("system time runs on a scheduler")
}

/// `os:system_time/0`.
// Port of erts/emulator/beam/erl_time_sup.c (os_system_time_0), OTP-29.1.1.
pub(crate) extern "C" fn os_system_time_0(c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    integer(process, system_nanos()).word()
}

/// `os:system_time/1`.
// Port of erts/emulator/beam/erl_time_sup.c (os_system_time_1), OTP-29.1.1.
pub(crate) extern "C" fn os_system_time_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let [unit] = bif_args::<1>(reg);
    convert_native(process, system_nanos(), unit, 0).word()
}

/// `os:perf_counter/0`.
// Port of erts/emulator/beam/erl_time_sup.c (os_perf_counter_0), OTP-29.1.1.
pub(crate) extern "C" fn os_perf_counter_0(
    c_p: *mut ProcessHeader,
    _reg: *mut u64,
    _i: u64,
) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    integer(
        process,
        i128::from(crate::sys_time::erts_sys_perf_counter()),
    )
    .word()
}

/// `erts_internal:time_unit/0`.
// Port of erts/emulator/beam/erl_time_sup.c (erts_internal_time_unit_0), OTP-29.1.1.
pub(crate) extern "C" fn time_unit_0(_c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    Term::make_small(NATIVE as i64).word()
}

/// `erts_internal:perf_counter_unit/0`.
// Port of erts/emulator/beam/erl_time_sup.c (erts_internal_perf_counter_unit_0), OTP-29.1.1.
pub(crate) extern "C" fn perf_counter_unit_0(
    c_p: *mut ProcessHeader,
    _reg: *mut u64,
    _i: u64,
) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    integer(
        process,
        i128::from(crate::sys_time::erts_sys_perf_counter_unit()),
    )
    .word()
}

/// `erlang:time_offset/0`.
// Port of erts/emulator/beam/erl_time_sup.c (time_offset_0), OTP-29.1.1.
pub(crate) extern "C" fn time_offset_0(c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let Some(offset) = raw_time_offset_nanos() else {
        return bif_system_limit(c_p);
    };
    let offset = offset - i128::from(erl_time_sup::MONOTONIC_TIME_START_EXTERNAL);
    integer(process, offset).word()
}

/// `erlang:time_offset/1`.
// Port of erts/emulator/beam/erl_time_sup.c (time_offset_1), OTP-29.1.1.
pub(crate) extern "C" fn time_offset_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let [unit] = bif_args::<1>(reg);
    let Some(offset) = raw_time_offset_nanos() else {
        return bif_system_limit(c_p);
    };
    convert_native(process, offset, unit, -1).word()
}

// Port of erts/emulator/beam/erl_time_sup.c (make_timestamp_value), OTP-29.1.1.
fn timestamp_tuple(process: &mut Process, micros: i128) -> Term {
    let mega = micros / 1_000_000_000_000;
    let seconds = micros / 1_000_000 % 1_000_000;
    let micro = micros % 1_000_000;
    let (Ok(mega), Ok(seconds), Ok(micro)) = (
        i64::try_from(mega),
        i64::try_from(seconds),
        i64::try_from(micro),
    ) else {
        return erts_bif_prep_error(process, arinsal_term::exc::EXC_SYSTEM_LIMIT);
    };
    tuple3_i64(process, mega, seconds, micro)
}

/// `erlang:timestamp/0`.
// Port of erts/emulator/beam/erl_time_sup.c (timestamp_0, make_timestamp_value), OTP-29.1.1.
pub(crate) extern "C" fn timestamp_0(c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let Some(value) = get_system_time(process) else {
        return bif_system_limit(c_p);
    };
    timestamp_tuple(process, value / 1_000).word()
}

/// `os:timestamp/0`.
// Port of erts/emulator/beam/erl_bif_os.c (os_timestamp_0) and erl_time_sup.c (get_sys_now), OTP-29.1.1.
pub(crate) extern "C" fn os_timestamp_0(c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    timestamp_tuple(process, system_nanos() / 1_000).word()
}

pub(crate) fn now_tuple(process: &mut Process) -> Term {
    let Some(micros) = erl_time_sup::next_now_micros() else {
        return erts_bif_prep_error(process, arinsal_term::exc::EXC_SYSTEM_LIMIT);
    };
    timestamp_tuple(process, i128::from(micros))
}

/// `erlang:now/0`.
// Port of erts/emulator/beam/bif.c (now_0) and erl_time_sup.c (get_now), OTP-29.1.1.
pub(crate) extern "C" fn now_0(c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    now_tuple(process).word()
}

// Port of erts/emulator/beam/erl_time_sup.c (get_time), OTP-29.1.1.
fn now_seconds() -> i64 {
    raw::time() as i64
}

#[derive(Clone, Copy)]
struct Calendar {
    year: i64,
    month: i64,
    day: i64,
    hour: i64,
    minute: i64,
    second: i64,
}

// Port of erts/emulator/beam/erl_time_sup.c (get_localtime, get_universaltime), OTP-29.1.1.
fn calendar_from_tm(value: tm) -> Calendar {
    Calendar {
        year: i64::from(value.tm_year) + 1900,
        month: i64::from(value.tm_mon) + 1,
        day: i64::from(value.tm_mday),
        hour: i64::from(value.tm_hour),
        minute: i64::from(value.tm_min),
        second: i64::from(value.tm_sec),
    }
}

// Port of erts/emulator/beam/erl_time_sup.c (seconds_to_univ), OTP-29.1.1.
fn calendar_from_unix(seconds: i64) -> Calendar {
    let days = seconds.div_euclid(86_400);
    let day_seconds = seconds.rem_euclid(86_400);
    let days = days + 719_468;
    let mut year = (10_000 * days + 14_780) / 3_652_425;
    let mut day_of_year = days - (365 * year + year / 4 - year / 100 + year / 400);
    if day_of_year < 0 {
        year -= 1;
        day_of_year = days - (365 * year + year / 4 - year / 100 + year / 400);
    }
    let month_index = (100 * day_of_year + 52) / 3_060;
    Calendar {
        year: year + (month_index + 2) / 12,
        month: (month_index + 2) % 12 + 1,
        day: day_of_year - (month_index * 306 + 5) / 10 + 1,
        hour: day_seconds / 3_600,
        minute: day_seconds % 3_600 / 60,
        second: day_seconds % 60,
    }
}

// Port of erts/emulator/beam/erl_time_sup.c (get_localtime), OTP-29.1.1.
fn local_calendar(seconds: i64) -> Option<Calendar> {
    let seconds: time_t = seconds as time_t;
    raw::localtime(seconds).map(calendar_from_tm)
}

// Port of erts/emulator/beam/erl_time_sup.c (get_universaltime), OTP-29.1.1.
fn universal_calendar(seconds: i64) -> Option<Calendar> {
    let seconds: time_t = seconds as time_t;
    raw::gmtime(seconds).map(calendar_from_tm)
}

/// `erlang:time/0`.
// Port of erts/emulator/beam/bif.c (time_0) and erl_time_sup.c (get_time), OTP-29.1.1.
pub(crate) extern "C" fn time_0(c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let Some(value) = local_calendar(now_seconds()) else {
        return bif_badarg(c_p);
    };
    tuple3_i64(process, value.hour, value.minute, value.second).word()
}

/// `erlang:date/0`.
// Port of erts/emulator/beam/bif.c (date_0) and erl_time_sup.c (get_date), OTP-29.1.1.
pub(crate) extern "C" fn date_0(c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let Some(value) = local_calendar(now_seconds()) else {
        return bif_badarg(c_p);
    };
    tuple3_i64(process, value.year, value.month, value.day).word()
}

/// `erlang:localtime/0`.
// Port of erts/emulator/beam/bif.c (localtime_0) and erl_time_sup.c (get_localtime), OTP-29.1.1.
pub(crate) extern "C" fn localtime_0(c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let Some(value) = local_calendar(now_seconds()) else {
        return bif_badarg(c_p);
    };
    datetime(process, value).word()
}

/// `erlang:universaltime/0`.
// Port of erts/emulator/beam/bif.c (universaltime_0) and erl_time_sup.c (get_universaltime), OTP-29.1.1.
pub(crate) extern "C" fn universaltime_0(c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let Some(value) = universal_calendar(now_seconds()) else {
        return bif_badarg(c_p);
    };
    datetime(process, value).word()
}

// Port of erts/emulator/beam/bif.c (calendar BIF argument decoding), OTP-29.1.1.
fn tuple3_terms(value: Term) -> Option<[i64; 3]> {
    if arinsal_term::erl_term::tuple_arity(value) != Some(3) {
        return None;
    }
    Some([
        arinsal_term::erl_term::tuple_element(value, 0)?.as_small()?,
        arinsal_term::erl_term::tuple_element(value, 1)?.as_small()?,
        arinsal_term::erl_term::tuple_element(value, 2)?.as_small()?,
    ])
}

// Port of erts/emulator/beam/bif.c (calendar BIF argument decoding), OTP-29.1.1.
fn parse_datetime(value: Term) -> Option<Calendar> {
    let (date, time) = arinsal_term::erl_term::tuple_pair(value)?;
    let [year, month, day] = tuple3_terms(date)?;
    let [hour, minute, second] = tuple3_terms(time)?;
    Some(Calendar {
        year,
        month,
        day,
        hour,
        minute,
        second,
    })
}

// Port of erts/emulator/beam/erl_time_sup.c (gregorian date validation), OTP-29.1.1.
fn leap_year(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

// Port of erts/emulator/beam/erl_time_sup.c (univ_to_seconds, local_to_univ, univ_to_local),
// OTP-29.1.1.
fn valid_datetime(value: Calendar, min_year: i64, max_year: i64) -> bool {
    (min_year..=max_year).contains(&value.year)
        && (1..=12).contains(&value.month)
        && (1..=days_in_month(value.year, value.month)).contains(&value.day)
        && (0..=23).contains(&value.hour)
        && (0..=59).contains(&value.minute)
        && (0..=59).contains(&value.second)
}

// Port of erts/emulator/beam/erl_time_sup.c (univ_to_seconds), OTP-29.1.1.
fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if leap_year(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

// Port of erts/emulator/beam/erl_time_sup.c (univ_to_seconds), OTP-29.1.1.
fn univ_to_seconds(value: Calendar) -> Option<i64> {
    if !valid_datetime(value, 1600, i64::from(i32::MAX) - 1) {
        return None;
    }
    let years = value.year - 1600;
    let prior = years - 1;
    let mut days = if years > 0 {
        prior / 4 - prior / 100 + prior / 400 + prior * 365 + 366
    } else {
        0
    };
    for month in 1..value.month {
        days += days_in_month(value.year, month);
    }
    if leap_year(value.year) && value.month > 2 {
        days += 1;
    }
    days += value.day - 1 - 135_140;
    days.checked_mul(86_400)
        .and_then(|v| v.checked_add(value.hour * 3_600 + value.minute * 60 + value.second))
}

// Port of erts/emulator/beam/erl_time_sup.c (seconds_to_univ), OTP-29.1.1.
fn seconds_to_univ(seconds: i64) -> Calendar {
    calendar_from_unix(seconds)
}

// Port of erts/emulator/beam/erl_time_sup.c (local_to_univ), OTP-29.1.1.
fn to_tm(value: Calendar, is_dst: i32) -> Option<tm> {
    if !valid_datetime(value, 1902, i64::from(i32::MAX) - 1) {
        return None;
    }
    let mut out = raw::zero_tm();
    out.tm_year = i32::try_from(value.year - 1900).ok()?;
    out.tm_mon = i32::try_from(value.month - 1).ok()?;
    out.tm_mday = i32::try_from(value.day).ok()?;
    out.tm_hour = i32::try_from(value.hour).ok()?;
    out.tm_min = i32::try_from(value.minute).ok()?;
    out.tm_sec = i32::try_from(value.second).ok()?;
    out.tm_isdst = is_dst;
    Some(out)
}

// Port of erts/emulator/sys/unix/sys_time.c (sys_init_time), OTP-29.1.1.
fn sys_daylight() -> bool {
    static DAYLIGHT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DAYLIGHT.get_or_init(raw::daylight)
}

// Port of erts/emulator/beam/erl_time_sup.c (local_to_univ), OTP-29.1.1.
fn local_to_universal(value: Calendar, is_dst: i32) -> Option<Calendar> {
    let mut local = to_tm(value, if sys_daylight() { is_dst } else { 0 })?;
    let seconds = match raw::mktime(&mut local) {
        -1 => {
            let mut retry = local;
            retry.tm_sec -= 1;
            let adjusted = raw::mktime(&mut retry);
            if adjusted != -2 {
                return None;
            }
            -1
        }
        seconds => seconds,
    };
    universal_calendar(seconds as i64)
}

// Port of erts/emulator/beam/erl_time_sup.c (univ_to_local), OTP-29.1.1.
fn universal_to_local(value: Calendar) -> Option<Calendar> {
    if !valid_datetime(value, 1902, i64::from(i32::MAX) - 1) {
        return None;
    }
    let seconds = univ_to_seconds(value)?;
    local_calendar(seconds)
}

/// `erlang:localtime_to_universaltime/2`.
// Port of erts/emulator/beam/bif.c (localtime_to_universaltime_2) and erl_time_sup.c (local_to_univ), OTP-29.1.1.
pub(crate) extern "C" fn localtime_to_universaltime_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let [localtime, dst] = bif_args::<2>(reg);
    let Some(value) = parse_datetime(localtime) else {
        return bif_badarg(c_p);
    };
    let is_dst = match atom_name(dst) {
        Some("true") => 1,
        Some("false") => 0,
        Some("undefined") => -1,
        _ => return bif_badarg(c_p),
    };
    let Some(universal) = local_to_universal(value, is_dst) else {
        return bif_badarg(c_p);
    };
    datetime(process, universal).word()
}

/// `erlang:universaltime_to_localtime/1`.
// Port of erts/emulator/beam/bif.c (universaltime_to_localtime_1) and erl_time_sup.c (univ_to_local), OTP-29.1.1.
pub(crate) extern "C" fn universaltime_to_localtime_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let [calendar] = bif_args::<1>(reg);
    let Some(local) = parse_datetime(calendar).and_then(universal_to_local) else {
        return bif_badarg(c_p);
    };
    datetime(process, local).word()
}

/// `erlang:universaltime_to_posixtime/1`.
// Port of erts/emulator/beam/bif.c (universaltime_to_posixtime_1) and erl_time_sup.c (univ_to_seconds), OTP-29.1.1.
pub(crate) extern "C" fn universaltime_to_posixtime_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let [calendar] = bif_args::<1>(reg);
    let Some(seconds) = parse_datetime(calendar).and_then(univ_to_seconds) else {
        return bif_badarg(c_p);
    };
    integer(process, i128::from(seconds)).word()
}

/// `erlang:posixtime_to_universaltime/1`.
// Port of erts/emulator/beam/bif.c (posixtime_to_universaltime_1) and erl_time_sup.c (seconds_to_univ), OTP-29.1.1.
pub(crate) extern "C" fn posixtime_to_universaltime_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let [seconds] = bif_args::<1>(reg);
    let Some(value) = seconds
        .as_small()
        .map(i128::from)
        .or_else(|| arinsal_arith::big::to_i128(seconds))
        .and_then(|v| i64::try_from(v).ok())
    else {
        return bif_badarg(c_p);
    };
    datetime(process, seconds_to_univ(value)).word()
}
