//! Value-only libc operations used by the time and calendar BIFs.
//!
//! Port of erts/emulator/beam/erl_time_sup.c and erts/emulator/sys/unix/sys_time.c, OTP-29.1.1.

use crate::Pid;
use crate::proc_create::{ProcessMonitor, TargetMonitorList};
use arinsal_alloc::ethread::ErtsMtx;
use arinsal_erts_process::ErtsSchedulerData;
use arinsal_erts_process::erl_time_sup::{ErtsMonotonicTime, lock_get_time_mtx};
use arinsal_term::Term;
use libc::{time_t, tm};
use std::cell::UnsafeCell;
use std::pin::Pin;

// Port of erts/emulator/beam/erl_time_sup.c:195-196 (`time_offset_monitors`,
// `no_time_offset_monitors`, protected by `erts_get_time_mtx`), OTP-29.1.1.
struct TimeOffsetMonitors {
    list: TargetMonitorList,
    count: usize,
}

struct TimeOffsetMonitorsCell(UnsafeCell<TimeOffsetMonitors>);

// SAFETY: every access to `TIME_OFFSET_MONITORS` holds `erts_get_time_mtx` (`lock_get_time_mtx`).
unsafe impl Sync for TimeOffsetMonitorsCell {}

static TIME_OFFSET_MONITORS: TimeOffsetMonitorsCell =
    TimeOffsetMonitorsCell(UnsafeCell::new(TimeOffsetMonitors {
        list: TargetMonitorList::new(),
        count: 0,
    }));

/// `ErtsTimeOffsetMonitorInfo` from `erl_time_sup.c:1993-1997`.
pub(super) struct TimeOffsetMonitorInfo {
    pub(super) pid: Pid,
    ref_words: [u64; 5],
    ref_len: usize,
}

impl TimeOffsetMonitorInfo {
    /// Borrow the inline copied internal reference term.
    pub(super) fn ref_term(&self) -> Term {
        // SAFETY: `ref_words[..ref_len]` holds an initialized, word-aligned internal
        // ordinary or pid reference thing living as long as `self`.
        unsafe { Term::from_raw_bits(self.ref_words.as_ptr() as u64 | 2) }
    }

    pub(super) fn ref_words_len(&self) -> usize {
        self.ref_len
    }
}

/// Insert a `time_offset` monitor's target half into `time_offset_monitors`.
// Port of erts/emulator/beam/erl_time_sup.c:1964-1970 (`erts_monitor_time_offset`), OTP-29.1.1.
pub(crate) fn erts_monitor_time_offset(target: ProcessMonitor) {
    debug_assert!(target.view().is_target());
    debug_assert_eq!(
        target.view().kind(),
        crate::monitor_link::node_type::MONITOR_TIME_OFFSET
    );
    let _guard = lock_get_time_mtx();
    // SAFETY: `erts_get_time_mtx` excludes every other access to `TIME_OFFSET_MONITORS`.
    let state = unsafe { &mut *TIME_OFFSET_MONITORS.0.get() };
    state.list.insert(target);
    state.count += 1;
}

/// Remove a `time_offset` monitor's target half from `time_offset_monitors` and release both halves.
// Port of erts/emulator/beam/erl_time_sup.c:1973-1991 (`erts_demonitor_time_offset`), OTP-29.1.1.
pub(crate) fn erts_demonitor_time_offset(origin: ProcessMonitor) {
    debug_assert!(!origin.view().is_target());
    debug_assert_eq!(
        origin.view().kind(),
        crate::monitor_link::node_type::MONITOR_TIME_OFFSET
    );
    let target = {
        let _guard = lock_get_time_mtx();
        // SAFETY: `erts_get_time_mtx` excludes every other access to `TIME_OFFSET_MONITORS`.
        let state = unsafe { &mut *TIME_OFFSET_MONITORS.0.get() };
        let target = state
            .list
            .remove_target_of(&origin)
            .expect("time_offset monitor target on list");
        debug_assert!(state.count > 0);
        state.count -= 1;
        target
    };
    ProcessMonitor::release_both(origin, target);
}

/// Snapshot all active `time_offset` monitors under `erts_get_time_mtx`.
// Port of erts/emulator/beam/erl_time_sup.c:2005-2075 (`save_time_offset_monitor`,
// `send_time_offset_changed_notifications`), OTP-29.1.1.
pub(super) fn snapshot_time_offset_monitors() -> Vec<TimeOffsetMonitorInfo> {
    let _guard = lock_get_time_mtx();
    // SAFETY: `erts_get_time_mtx` excludes every other access to `TIME_OFFSET_MONITORS`.
    let state = unsafe { &*TIME_OFFSET_MONITORS.0.get() };
    if state.count == 0 {
        return Vec::new();
    }
    let mut infos = Vec::with_capacity(state.count);
    for mon in state.list.iter() {
        let pid = Pid::from_term(mon.other()).expect("internal pid monitoring time_offset");
        let ref_term = mon.reference_term();
        let mut ref_words = [0_u64; 5];
        // SAFETY: `mdp->ref` is a live internal ordinary ref (4 words) or internal pid ref
        // (5 words) owned by the monitor kept alive by `erts_get_time_mtx`.
        let ref_len = unsafe {
            let src = ref_term.raw_ptr();
            let sz = 1 + (*src >> 6) as usize;
            debug_assert!(sz <= ref_words.len());
            std::ptr::copy_nonoverlapping(src, ref_words.as_mut_ptr(), sz);
            sz
        };
        infos.push(TimeOffsetMonitorInfo {
            pid,
            ref_words,
            ref_len,
        });
    }
    debug_assert_eq!(infos.len(), state.count);
    infos
}

unsafe fn send_time_offset_changed_notifications_aux(arg: *mut libc::c_void) {
    let new_offset = arg.addr() as i64;
    super::send_time_offset_changed_notifications(new_offset);
}

/// Schedule delivery of `CHANGE` notifications to all `time_offset` monitors on scheduler 1.
// Port of erts/emulator/beam/erl_time_sup.c:2118-2131
// (`schedule_send_time_offset_changed_notifications`), OTP-29.1.1.
pub(super) fn schedule_send_time_offset_changed_notifications(new_offset: ErtsMonotonicTime) {
    // SAFETY: `new_offset` is passed as an integer-in-pointer (64-bit `ErtsMonotonicTime`
    // matches `sizeof(void *)`, as in `erl_time_sup.c:2121`) and decoded back in
    // `send_time_offset_changed_notifications_aux` on scheduler 1.
    unsafe {
        crate::erts_schedule_misc_aux_work(
            1,
            send_time_offset_changed_notifications_aux,
            std::ptr::without_provenance_mut(new_offset as usize),
        );
    }
}

pub(super) fn esdp_arg(esdp: &ErtsSchedulerData) -> *mut () {
    core::ptr::from_ref(esdp).cast_mut().cast()
}

pub(super) fn resolve_callback_esdp<'a>(vesdp: *mut ()) -> Option<&'a ErtsSchedulerData> {
    if !vesdp.is_null() {
        // SAFETY: non-null `vesdp` is scheduler 1's live static `ErtsSchedulerData`.
        return Some(unsafe { &*vesdp.cast::<ErtsSchedulerData>() });
    }
    let ptr = arinsal_erts_process::raw::sched_data_key::data();
    // SAFETY: non-null scheduler TSD points to the current scheduler's live `ErtsSchedulerData`.
    (!ptr.is_null()).then(|| unsafe { &*ptr })
}

// Port of erts/emulator/beam/erl_time_sup.c (runtime_prev, init_time), OTP-29.1.1.
#[repr(C, align(64))]
struct RuntimePrev {
    mtx: ErtsMtx,
    times: UnsafeCell<(i64, i64)>,
}

// SAFETY: all access to the samples holds the embedded mutex.
unsafe impl Sync for RuntimePrev {}

static RUNTIME_PREV: RuntimePrev = RuntimePrev {
    mtx: ErtsMtx::new(),
    times: UnsafeCell::new((0, 0)),
};

// Port of erts/emulator/beam/erl_time_sup.c (erts_runtime_elapsed_both), OTP-29.1.1.
pub(super) fn replace_runtime_sample(sample: (i64, i64)) -> (i64, i64) {
    // SAFETY: the initialized mutex has a static address.
    let _held = unsafe { Pin::new_unchecked(&RUNTIME_PREV.mtx) }.lock();
    // SAFETY: the mutex gives this thread exclusive access to both samples.
    unsafe { RUNTIME_PREV.times.get().replace(sample) }
}

// Port of erts/emulator/beam/erl_time_sup.c (erts_runtime_elapsed_both), OTP-29.1.1.
pub(super) fn process_runtime_ms() -> (i64, i64) {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: usage points to writable storage for the rusage returned by getrusage.
    let usage = unsafe {
        if libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) != 0 {
            eprintln!(
                "getrusage(RUSAGE_SELF) failed: {}",
                std::io::Error::last_os_error()
            );
            std::process::abort();
        }
        usage.assume_init()
    };
    let millis = |time: libc::timeval| {
        (i128::from(time.tv_sec) * 1_000 + i128::from(time.tv_usec) / 1_000) as i64
    };
    (millis(usage.ru_utime), millis(usage.ru_stime))
}

// Port of erts/emulator/beam/erl_time_sup.c (get_time, get_sys_now), OTP-29.1.1.
pub(super) fn time() -> time_t {
    // SAFETY: a null pointer requests the current wall clock and is permitted by POSIX.
    unsafe { libc::time(std::ptr::null_mut()) }
}

pub(super) fn zero_tm() -> tm {
    // SAFETY: `tm` is a C plain data structure and zero is a valid initialized buffer.
    unsafe { std::mem::zeroed() }
}

// Port of erts/emulator/sys/unix/sys_time.c (sys_localtime_r), OTP-29.1.1.
pub(super) fn localtime(seconds: time_t) -> Option<tm> {
    let mut out = zero_tm();
    // SAFETY: `seconds` and `out` are live, aligned C values for this call.
    (!unsafe { libc::localtime_r(&seconds, &mut out) }.is_null()).then_some(out)
}

// Port of erts/emulator/beam/erl_time_sup.c (univ_to_local, local_to_univ), OTP-29.1.1.
pub(super) fn gmtime(seconds: time_t) -> Option<tm> {
    let mut out = zero_tm();
    // SAFETY: `seconds` and `out` are live, aligned C values for this call.
    (!unsafe { libc::gmtime_r(&seconds, &mut out) }.is_null()).then_some(out)
}

// Port of erts/emulator/beam/erl_time_sup.c (local_to_univ), OTP-29.1.1.
pub(super) fn mktime(value: &mut tm) -> time_t {
    // SAFETY: `value` is initialized and writable; libc normalizes the supplied calendar fields.
    unsafe { libc::mktime(value) }
}

/// Determine whether the current timezone has a daylight transition this year.
// Port of erts/emulator/sys/unix/sys_time.c (sys_init_time, sys_daylight fallback), OTP-29.1.1.
pub(super) fn daylight() -> bool {
    let now = time();
    let Some(mut date) = localtime(now) else {
        return false;
    };
    date.tm_hour = 0;
    date.tm_min = 0;
    date.tm_sec = 0;
    date.tm_mday = 1;
    for month in 0..12 {
        date.tm_mon = month;
        let timestamp = mktime(&mut date);
        if localtime(timestamp).is_some_and(|value| value.tm_isdst != 0) {
            return true;
        }
    }
    false
}
