//! Unix `ErtsSysTimeData__` storage, `sys_init_time`, and OS clock callbacks.
//!
//! Port of erts/emulator/sys/unix/sys_time.c (`sys_init_time`, `erts_os_monotonic_time`,
//! `erts_os_system_time`, `erts_os_times`, `init_perf_counter`) and
//! erts/emulator/sys/unix/erl_unix_sys.h (`ErtsSysTimeData__`), OTP-29.1.1.

#[cfg(target_arch = "x86_64")]
use arinsal_thr_progress::InitOnceStatic;
#[cfg(target_os = "linux")]
use arinsal_thr_progress::erts_cache_aligned;
#[cfg(target_os = "linux")]
use std::sync::Mutex;

/// `ErtsSysTimeInfo` returned by `sys_init_time` for monotonic and system clocks.
// Port of erts/emulator/beam/sys.h (`ErtsSysTimeInfo`), OTP-29.1.1.
#[derive(Clone, Copy, Debug)]
pub struct ErtsSysTimeInfo {
    pub func: &'static str,
    pub clock_id: Option<&'static str>,
    pub locked_use: bool,
    pub resolution: u64,
    pub used_resolution: u64,
    pub extended: u64,
}

/// `ErtsSysInitTimeResult` populated by `sys_init_time`.
// Port of erts/emulator/beam/sys.h (`ErtsSysInitTimeResult`), OTP-29.1.1.
#[derive(Clone, Copy, Debug)]
pub struct ErtsSysInitTimeResult {
    pub have_os_monotonic_time: bool,
    pub have_corrected_os_monotonic_time: bool,
    pub os_monotonic_time_unit: i64,
    pub sys_clock_resolution: i64,
    pub os_monotonic_time_info: ErtsSysTimeInfo,
    pub os_system_time_info: ErtsSysTimeInfo,
}

#[cfg(target_os = "macos")]
const MONOTONIC_CLOCK_ID: libc::clockid_t = libc::CLOCK_UPTIME_RAW;
#[cfg(target_os = "macos")]
const MONOTONIC_CLOCK_ID_STR: &str = "CLOCK_UPTIME_RAW";

#[cfg(not(target_os = "macos"))]
const MONOTONIC_CLOCK_ID: libc::clockid_t = libc::CLOCK_MONOTONIC;
#[cfg(not(target_os = "macos"))]
const MONOTONIC_CLOCK_ID_STR: &str = "CLOCK_MONOTONIC";

const WALL_CLOCK_ID: libc::clockid_t = libc::CLOCK_REALTIME;
const WALL_CLOCK_ID_STR: &str = "CLOCK_REALTIME";

#[repr(C)]
#[derive(Clone, Copy)]
struct ErtsSysTimeReadOnlyData {
    #[cfg(target_os = "linux")]
    os_monotonic_time: extern "C" fn() -> i64,
    #[cfg(target_os = "linux")]
    os_times: extern "C" fn(*mut i64, *mut i64),
    perf_counter: extern "C" fn() -> i64,
    perf_counter_unit: i64,
    ticks_per_sec: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
union ErtsSysTimeDataReadOnly {
    o: ErtsSysTimeReadOnlyData,
    align: [u8; 64],
}

#[repr(C, align(64))]
struct CacheAlignedSysTimeData {
    r: ErtsSysTimeDataReadOnly,
}

#[inline]
fn posix_clock_gettime(clock: libc::clockid_t) -> i64 {
    let mut value = core::mem::MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: `value` is writable storage for one `timespec`, as required by clock_gettime.
    if unsafe { libc::clock_gettime(clock, value.as_mut_ptr()) } != 0 {
        std::process::abort();
    }
    // SAFETY: clock_gettime returned success and initialized the timespec.
    let value = unsafe { value.assume_init() };
    value
        .tv_sec
        .wrapping_mul(1_000_000_000)
        .wrapping_add(value.tv_nsec)
}

fn posix_clock_getres(clock: libc::clockid_t) -> u64 {
    let mut resolution = 1_000_000_000_u64;
    let mut ts = core::mem::MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: `ts` points to writable storage for `clock_getres`.
    if unsafe { libc::clock_getres(clock, ts.as_mut_ptr()) } == 0 {
        // SAFETY: `clock_getres` returned 0 and initialized `ts`.
        let ts = unsafe { ts.assume_init() };
        if ts.tv_sec == 0 && ts.tv_nsec > 0 {
            resolution /= ts.tv_nsec as u64;
        } else if ts.tv_sec >= 1 {
            resolution = 1;
        }
    }
    resolution
}

#[inline]
fn posix_clock_gettime_times(
    monotonic_clock: libc::clockid_t,
    wall_clock: libc::clockid_t,
) -> (i64, i64) {
    let mut mts = core::mem::MaybeUninit::<libc::timespec>::uninit();
    let mut sts = core::mem::MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: `mts` and `sts` point to writable storage for `clock_gettime`.
    let mres = unsafe { libc::clock_gettime(monotonic_clock, mts.as_mut_ptr()) };
    // SAFETY: `sts` points to writable storage for `clock_gettime`.
    let sres = unsafe { libc::clock_gettime(wall_clock, sts.as_mut_ptr()) };
    if mres != 0 || sres != 0 {
        std::process::abort();
    }
    // SAFETY: both `clock_gettime` calls succeeded and initialized their outputs.
    let (mts, sts) = unsafe { (mts.assume_init(), sts.assume_init()) };
    let mtime = mts
        .tv_sec
        .wrapping_mul(1_000_000_000)
        .wrapping_add(mts.tv_nsec);
    let stime = sts
        .tv_sec
        .wrapping_mul(1_000_000_000)
        .wrapping_add(sts.tv_nsec);
    (mtime, stime)
}

#[cfg(target_os = "linux")]
erts_cache_aligned! {
    static VERIFIED_LAST_DELIVERED: Mutex<i64> = Mutex::new(0);
}

#[cfg(target_os = "linux")]
extern "C" fn clock_gettime_monotonic() -> i64 {
    posix_clock_gettime(MONOTONIC_CLOCK_ID)
}

#[cfg(target_os = "linux")]
extern "C" fn clock_gettime_monotonic_raw() -> i64 {
    posix_clock_gettime(libc::CLOCK_MONOTONIC_RAW)
}

#[cfg(target_os = "linux")]
extern "C" fn clock_gettime_monotonic_verified() -> i64 {
    let mut mtime = posix_clock_gettime(MONOTONIC_CLOCK_ID);
    let mut last = VERIFIED_LAST_DELIVERED
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if mtime < *last {
        mtime = *last;
    } else {
        *last = mtime;
    }
    mtime
}

#[cfg(target_os = "linux")]
extern "C" fn clock_gettime_times(monotonic: *mut i64, system: *mut i64) {
    let (mtime, stime) = posix_clock_gettime_times(MONOTONIC_CLOCK_ID, WALL_CLOCK_ID);
    // SAFETY: erts calls this callback with two writable time outputs.
    unsafe {
        monotonic.write(mtime);
        system.write(stime);
    }
}

#[cfg(target_os = "linux")]
extern "C" fn clock_gettime_times_raw(monotonic: *mut i64, system: *mut i64) {
    let (mtime, stime) = posix_clock_gettime_times(libc::CLOCK_MONOTONIC_RAW, WALL_CLOCK_ID);
    // SAFETY: erts calls this callback with two writable time outputs.
    unsafe {
        monotonic.write(mtime);
        system.write(stime);
    }
}

#[cfg(target_os = "linux")]
extern "C" fn clock_gettime_times_verified(monotonic: *mut i64, system: *mut i64) {
    let (mut mtime, stime) = posix_clock_gettime_times(MONOTONIC_CLOCK_ID, WALL_CLOCK_ID);
    let mut last = VERIFIED_LAST_DELIVERED
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if mtime < *last {
        mtime = *last;
    } else {
        *last = mtime;
    }
    drop(last);
    // SAFETY: erts calls this callback with two writable time outputs.
    unsafe {
        monotonic.write(mtime);
        system.write(stime);
    }
}

extern "C" fn sys_hrtime() -> i64 {
    posix_clock_gettime(MONOTONIC_CLOCK_ID)
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
extern "C" fn rdtsc() -> i64 {
    let low: u32;
    let high: u32;
    // SAFETY: this is the `rdtsc` instruction used by OTP's x86 perf callback.
    unsafe {
        core::arch::asm!(
            "rdtsc",
            lateout("eax") low,
            lateout("edx") high,
            options(nomem, nostack, preserves_flags)
        );
    }
    ((u64::from(high) << 32) | u64::from(low)) as i64
}

#[cfg(target_os = "linux")]
fn linux_kernel_version() -> (u32, u32, u32) {
    let mut uts = core::mem::MaybeUninit::<libc::utsname>::uninit();
    // SAFETY: `uts` points to writable storage for the uname result.
    if unsafe { libc::uname(uts.as_mut_ptr()) } != 0 {
        std::process::abort();
    }
    // SAFETY: uname succeeded and initialized the result.
    let uts = unsafe { uts.assume_init() };
    // SAFETY: uname initializes its fixed-size NUL-terminated release array.
    let release = unsafe { std::ffi::CStr::from_ptr(uts.release.as_ptr()) }.to_bytes();
    let mut parts = release.split(|byte| *byte == b'.');
    let major = component(parts.next());
    let minor = component(parts.next());
    let patch = parts.next().map_or(0, |part| {
        component(Some(
            part.split(|byte| !byte.is_ascii_digit())
                .next()
                .unwrap_or_default(),
        ))
    });
    (major, minor, patch)
}

#[cfg(target_os = "linux")]
fn component(value: Option<&[u8]>) -> u32 {
    value
        .and_then(|value| std::str::from_utf8(value).ok())
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

/// `ethr_runtime__.conf` fields `x86_init` publishes for TSC and `system_info(ethread_info)`.
// Port of erts/lib_src/common/ethr_aux.c (`ethr_runtime__.conf` after `x86_init`), OTP-29.1.1.
#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy)]
pub struct EthrX86Conf {
    pub have_sse2: bool,
    pub have_dw_cmpxchg: bool,
    pub have_constant_tsc: bool,
    pub have_tsc_reliable: bool,
}

#[cfg(target_arch = "x86_64")]
fn x86_init() -> EthrX86Conf {
    // Port of erts/lib_src/common/ethr_aux.c (`x86_init`), OTP-29.1.1.
    // Feature bits are trusted only for vendors whose meanings erts verified.
    let vendor = core::arch::x86_64::__cpuid(0);
    let mut vendor_bytes = [0; 12];
    vendor_bytes[0..4].copy_from_slice(&vendor.ebx.to_le_bytes());
    vendor_bytes[4..8].copy_from_slice(&vendor.edx.to_le_bytes());
    vendor_bytes[8..12].copy_from_slice(&vendor.ecx.to_le_bytes());
    let known_vendor = matches!(
        &vendor_bytes,
        b"GenuineIntel" | b"AuthenticAMD" | b"HygonGenuine"
    );
    let (ecx, edx) = if vendor.eax > 0 && known_vendor {
        let features = core::arch::x86_64::__cpuid(1);
        (features.ecx, features.edx)
    } else {
        (0, 0)
    };
    let mut conf = EthrX86Conf {
        // edx bit 26: SSE2. ecx bit 13: CMPXCHG16B on 64-bit.
        have_sse2: edx & (1 << 26) != 0,
        have_dw_cmpxchg: ecx & (1 << 13) != 0,
        have_constant_tsc: false,
        have_tsc_reliable: false,
    };
    let max = core::arch::x86_64::__cpuid(0x8000_0000);
    if max.eax >= 0x8000_0007 {
        let power = core::arch::x86_64::__cpuid(0x8000_0007);
        conf.have_constant_tsc = power.edx & (1 << 8) != 0;
        conf.have_tsc_reliable = power.edx & (1 << 23) != 0;
    }
    conf
}

/// `ethr_runtime__.conf`, zero until `x86_init` ran.
#[cfg(target_arch = "x86_64")]
static CONF: InitOnceStatic<EthrX86Conf> = InitOnceStatic::with_value(EthrX86Conf {
    have_sse2: false,
    have_dw_cmpxchg: false,
    have_constant_tsc: false,
    have_tsc_reliable: false,
});

/// `x86_init`, run by `ethr_init_common__`: store the CPUID-derived `ethr_runtime__.conf`.
// Port of erts/lib_src/common/ethr_aux.c (ethr_init_common__ -> x86_init), OTP-29.1.1.
#[cfg(target_arch = "x86_64")]
pub fn ethr_x86_init() {
    CONF.init(x86_init());
}

#[cfg(target_arch = "x86_64")]
pub fn ethr_x86_conf() -> EthrX86Conf {
    *CONF.get()
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn have_reliable_tsc() -> bool {
    let conf = ethr_x86_conf();
    conf.have_constant_tsc && conf.have_tsc_reliable
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn wall_clock_usec() -> i64 {
    posix_clock_gettime(WALL_CLOCK_ID) / 1_000
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn calculate_perf_counter_unit() -> i64 {
    // Port of erts/emulator/sys/unix/sys_time.c (calculate_perf_counter_unit), OTP-29.1.1.
    const RESOLUTION: i64 = 100;
    let before_boundary = wall_clock_usec() / RESOLUTION;
    let mut after_boundary = before_boundary;
    while after_boundary == before_boundary {
        after_boundary = wall_clock_usec() / RESOLUTION;
    }
    let before = rdtsc();
    let start = wall_clock_usec() / RESOLUTION;
    let mut end = start;
    while end == start {
        end = wall_clock_usec() / RESOLUTION;
    }
    let elapsed = rdtsc().wrapping_sub(before) as f64;
    let ticks_per_usec = elapsed / RESOLUTION as f64;
    let round_factor = 10_f64.powf(3.0 - ticks_per_usec.log10().ceil());
    let rounded = ((ticks_per_usec * round_factor + 0.5) as i64) as f64 / round_factor;
    (rounded as i64).wrapping_mul(1_000_000)
}

/// Initialize `erts_sys_time_data__` and report platform clock capabilities to `erl_time_sup`.
// Port of erts/emulator/sys/unix/sys_time.c (sys_init_time, init_perf_counter), OTP-29.1.1.
pub fn sys_init_time() -> ErtsSysInitTimeResult {
    let monotonic_resolution = posix_clock_getres(MONOTONIC_CLOCK_ID);
    let wall_resolution = posix_clock_getres(WALL_CLOCK_ID);

    #[cfg(target_os = "linux")]
    let (
        have_corrected_os_monotonic_time,
        monotonic_clock_id,
        monotonic_locked,
        os_monotonic_time,
        os_times,
    ) = {
        let version = linux_kernel_version();
        if version >= (2, 6, 33) {
            (
                true,
                Some(MONOTONIC_CLOCK_ID_STR),
                false,
                clock_gettime_monotonic as extern "C" fn() -> i64,
                clock_gettime_times as extern "C" fn(*mut i64, *mut i64),
            )
        } else if version >= (2, 6, 28) {
            (
                false,
                Some("CLOCK_MONOTONIC_RAW"),
                false,
                clock_gettime_monotonic_raw as extern "C" fn() -> i64,
                clock_gettime_times_raw as extern "C" fn(*mut i64, *mut i64),
            )
        } else {
            *VERIFIED_LAST_DELIVERED
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = clock_gettime_monotonic();
            (
                false,
                Some(MONOTONIC_CLOCK_ID_STR),
                true,
                clock_gettime_monotonic_verified as extern "C" fn() -> i64,
                clock_gettime_times_verified as extern "C" fn(*mut i64, *mut i64),
            )
        }
    };

    #[cfg(not(target_os = "linux"))]
    let (have_corrected_os_monotonic_time, monotonic_clock_id, monotonic_locked) =
        (false, Some(MONOTONIC_CLOCK_ID_STR), false);

    // SAFETY: `sys_init_time` runs once during single-threaded boot before scheduler threads
    // start; `erts_sys_time_data__` is read-only thereafter.
    unsafe {
        let ticks = libc::sysconf(libc::_SC_CLK_TCK);
        if ticks < 0 || ticks > i32::MAX as libc::c_long {
            std::process::abort();
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let (perf_counter, perf_counter_unit): (extern "C" fn() -> i64, i64) =
            if have_reliable_tsc() {
                (rdtsc, calculate_perf_counter_unit())
            } else {
                (sys_hrtime, 1_000_000_000)
            };
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        let (perf_counter, perf_counter_unit): (extern "C" fn() -> i64, i64) =
            (sys_hrtime, 1_000_000_000);
        let data = core::ptr::addr_of_mut!(erts_sys_time_data__).cast::<ErtsSysTimeReadOnlyData>();
        data.write(ErtsSysTimeReadOnlyData {
            #[cfg(target_os = "linux")]
            os_monotonic_time,
            #[cfg(target_os = "linux")]
            os_times,
            perf_counter,
            perf_counter_unit,
            ticks_per_sec: ticks as i32,
        });
    }

    ErtsSysInitTimeResult {
        have_os_monotonic_time: true,
        have_corrected_os_monotonic_time,
        os_monotonic_time_unit: 1_000_000_000,
        sys_clock_resolution: 1,
        os_monotonic_time_info: ErtsSysTimeInfo {
            func: "clock_gettime",
            clock_id: monotonic_clock_id,
            locked_use: monotonic_locked,
            resolution: monotonic_resolution,
            used_resolution: 0,
            extended: 0,
        },
        os_system_time_info: ErtsSysTimeInfo {
            func: "clock_gettime",
            clock_id: Some(WALL_CLOCK_ID_STR),
            locked_use: false,
            resolution: wall_resolution,
            used_resolution: 0,
            extended: 0,
        },
    }
}

/// Late OS time initialization after scheduling is initialized.
// Port of erts/emulator/sys/unix/sys_time.c:434 (erts_late_sys_init_time), OTP-29.1.1.
pub fn erts_late_sys_init_time() {
    // Only `OS_MONOTONIC_TIME_USING_TIMES` needs late extender initialization.
}

/// Read the OS monotonic clock in native nanosecond units (`erts_os_monotonic_time`).
// Port of erts/emulator/sys/unix/erl_unix_sys.h (erts_os_monotonic_time) and
// erts/emulator/sys/unix/sys_time.c, OTP-29.1.1.
#[inline]
pub fn erts_os_monotonic_time() -> i64 {
    #[cfg(target_os = "linux")]
    // SAFETY: `erts_sys_time_data__` is statically initialized and only written during boot.
    unsafe {
        let data = core::ptr::addr_of!(erts_sys_time_data__).cast::<ErtsSysTimeReadOnlyData>();
        ((*data).os_monotonic_time)()
    }
    #[cfg(not(target_os = "linux"))]
    {
        posix_clock_gettime(MONOTONIC_CLOCK_ID)
    }
}

/// Read the OS system wall clock in native nanosecond units (`erts_os_system_time`).
// Port of erts/emulator/sys/unix/sys_time.c (erts_os_system_time), OTP-29.1.1.
#[inline]
pub fn erts_os_system_time() -> i64 {
    posix_clock_gettime(WALL_CLOCK_ID)
}

/// Read OS monotonic time and OS system time together (`erts_os_times`).
// Port of erts/emulator/sys/unix/erl_unix_sys.h (erts_os_times) and
// erts/emulator/sys/unix/sys_time.c, OTP-29.1.1.
#[inline]
pub fn erts_os_times() -> (i64, i64) {
    #[cfg(target_os = "linux")]
    // SAFETY: `erts_sys_time_data__` is statically initialized and only written during boot.
    unsafe {
        let mut mtime = 0_i64;
        let mut stime = 0_i64;
        let data = core::ptr::addr_of!(erts_sys_time_data__).cast::<ErtsSysTimeReadOnlyData>();
        ((*data).os_times)(&mut mtime, &mut stime);
        (mtime, stime)
    }
    #[cfg(not(target_os = "linux"))]
    {
        posix_clock_gettime_times(MONOTONIC_CLOCK_ID, WALL_CLOCK_ID)
    }
}

/// Read the configured `erts_sys_perf_counter` callback.
// Port of erts/emulator/sys/unix/erl_unix_sys.h (erts_sys_perf_counter), OTP-29.1.1.
#[inline]
pub fn perf_counter() -> u64 {
    // SAFETY: the table is initialized before worker threads start and remains immutable after.
    unsafe {
        let data = core::ptr::addr_of!(erts_sys_time_data__).cast::<ErtsSysTimeReadOnlyData>();
        ((*data).perf_counter)() as u64
    }
}

/// Return the configured `erts_sys_perf_counter_unit` value.
// Port of erts/emulator/sys/unix/erl_unix_sys.h (erts_sys_perf_counter_unit), OTP-29.1.1.
pub fn perf_counter_unit() -> u64 {
    // SAFETY: the table is initialized before worker threads start and remains immutable after.
    unsafe {
        let data = core::ptr::addr_of!(erts_sys_time_data__).cast::<ErtsSysTimeReadOnlyData>();
        (*data).perf_counter_unit as u64
    }
}

/// Read the configured `erts_sys_time_data__.r.o.perf_counter` callback, whose address x86
/// BeamAsm's `i_perf_counter` embeds.
// Port of erts/emulator/beam/jit/x86/instr_common.cpp (emit_i_perf_counter), OTP-29.1.1.
pub fn perf_counter_callback() -> extern "C" fn() -> i64 {
    // SAFETY: the table is initialized before worker threads start and remains immutable after.
    unsafe {
        let data = core::ptr::addr_of!(erts_sys_time_data__).cast::<ErtsSysTimeReadOnlyData>();
        (*data).perf_counter
    }
}

/// `ErtsSysTimeData__ erts_sys_time_data__` (sys_time.c), cache-line aligned.
#[allow(non_upper_case_globals)]
static mut erts_sys_time_data__: CacheAlignedSysTimeData = CacheAlignedSysTimeData {
    r: ErtsSysTimeDataReadOnly {
        o: ErtsSysTimeReadOnlyData {
            #[cfg(target_os = "linux")]
            os_monotonic_time: clock_gettime_monotonic,
            #[cfg(target_os = "linux")]
            os_times: clock_gettime_times,
            perf_counter: sys_hrtime,
            perf_counter_unit: 1_000_000_000,
            ticks_per_sec: 100,
        },
    },
};
