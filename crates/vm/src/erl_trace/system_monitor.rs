//! Port of erts/emulator/beam/erl_trace.h (system_monitor_session) and erl_bif_trace.c
//! (update_sysmon_globals, erts_system_monitor_clear), OTP-29.1.1.

use super::{with_system_trace_read, with_system_trace_write};
use crate::raw::erl_process_ffi::{
    erts_system_monitor_long_msgq_off, erts_system_monitor_long_msgq_on,
};
use crate::trace::{ErtsTraceSession, walk_sessions};
use arinsal_erts_process::erts_system_monitor_long_schedule;
use arinsal_term::{Term, erts_system_monitor_long_gc};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering::Relaxed};

pub(crate) const LONG_GC: usize = 0;
pub(crate) const LONG_SCHEDULE: usize = 1;
pub(crate) const LARGE_HEAP: usize = 2;
pub(crate) const LONG_MSGQ: usize = 3;

/// A session's monitor settings. Thread progress serializes updates to the limits and flags.
/// Atomic storage also permits event readers on dirty schedulers to read these words.
pub(crate) struct SystemMonitor {
    receiver: AtomicU64,
    limits: [AtomicU64; 4],
    long_msgq_off: AtomicI64,
    busy_port: AtomicBool,
    busy_dist_port: AtomicBool,
}

/// The `prev` and `want` value copies in `system_monitor`.
#[derive(Clone, Copy)]
pub(crate) struct Settings {
    pub(crate) receiver: Term,
    pub(crate) limits: [u64; 4],
    pub(crate) long_msgq_off: i64,
    pub(crate) busy_port: bool,
    pub(crate) busy_dist_port: bool,
}

impl Settings {
    pub(crate) const EMPTY: Self = Self {
        receiver: Term::NIL,
        limits: [0; 4],
        long_msgq_off: -1,
        busy_port: false,
        busy_dist_port: false,
    };

    pub(crate) fn enabled(self) -> bool {
        self.limits != [0; 4] || self.busy_port || self.busy_dist_port
    }
}

impl SystemMonitor {
    pub(crate) const fn new() -> Self {
        Self {
            receiver: AtomicU64::new(Term::NIL.word()),
            limits: [const { AtomicU64::new(0) }; 4],
            long_msgq_off: AtomicI64::new(-1),
            busy_port: AtomicBool::new(false),
            busy_dist_port: AtomicBool::new(false),
        }
    }

    // Port of erl_trace.c (erts_get_system_monitor), OTP-29.1.1.
    pub(crate) fn receiver(&self) -> Term {
        with_system_trace_read(|_| self.receiver_unlocked())
    }

    pub(super) fn receiver_unlocked(&self) -> Term {
        Term::from_immed_word(self.receiver.load(Relaxed)).expect("local pid or NIL")
    }

    pub(super) fn reset_receiver_unlocked(&self) {
        self.receiver.store(Term::NIL.word(), Relaxed);
    }

    pub(crate) fn settings(&self) -> Settings {
        Settings {
            receiver: self.receiver_unlocked(),
            limits: std::array::from_fn(|index| self.limit(index)),
            long_msgq_off: self.long_msgq_off.load(Relaxed),
            busy_port: self.busy_port.load(Relaxed),
            busy_dist_port: self.busy_dist_port.load(Relaxed),
        }
    }

    pub(crate) fn limit(&self, index: usize) -> u64 {
        self.limits[index].load(Relaxed)
    }

    pub(crate) fn long_msgq_off(&self) -> i64 {
        self.long_msgq_off.load(Relaxed)
    }

    pub(crate) fn busy_port(&self) -> bool {
        self.busy_port.load(Relaxed)
    }

    pub(crate) fn busy_dist_port(&self) -> bool {
        self.busy_dist_port.load(Relaxed)
    }

    // Port of erl_bif_trace.c (system_monitor, publish want), OTP-29.1.1.
    pub(crate) fn replace(&self, prev: Settings, want: Settings) {
        debug_assert!(arinsal_thr_progress::erts_thr_progress_is_blocking());
        self.receiver.store(want.receiver.word(), Relaxed);
        self.store_options(want);
        update_sysmon_globals(want, prev);
    }

    fn store_options(&self, want: Settings) {
        for (limit, value) in self.limits.iter().zip(want.limits) {
            limit.store(value, Relaxed);
        }
        self.long_msgq_off.store(want.long_msgq_off, Relaxed);
        self.busy_port.store(want.busy_port, Relaxed);
        self.busy_dist_port.store(want.busy_dist_port, Relaxed);
    }
}

/// `erts_system_monitor_large_heap`, the lowest enabled heap-size limit in words.
pub(crate) static ERTS_SYSTEM_MONITOR_LARGE_HEAP: AtomicU64 = AtomicU64::new(0);
/// `erts_system_monitor_busy_port_cnt`, the number of sessions watching busy ports.
pub(crate) static ERTS_SYSTEM_MONITOR_BUSY_PORT_CNT: AtomicI64 = AtomicI64::new(0);
/// `erts_system_monitor_busy_dist_port_cnt`, the number of sessions watching busy distribution.
pub(crate) static ERTS_SYSTEM_MONITOR_BUSY_DIST_PORT_CNT: AtomicI64 = AtomicI64::new(0);

fn set_global_limit(global: &AtomicU64, index: usize, new: u64) {
    let old = global.load(Relaxed);
    if new.wrapping_sub(1) < old.wrapping_sub(1) {
        global.store(new, Relaxed);
    } else if new != old {
        let mut min = 0u64;
        walk_sessions(|session| {
            let limit = session.system_monitor.limit(index);
            if limit.wrapping_sub(1) < min.wrapping_sub(1) {
                min = limit;
            }
            true
        });
        global.store(min, Relaxed);
    }
}

fn set_global_count(global: &AtomicI64, prev: bool, want: bool) {
    if prev != want {
        global.fetch_add(if want { 1 } else { -1 }, Relaxed);
    }
}

// Port of erl_bif_trace.c (update_sysmon_globals), OTP-29.1.1.
fn update_sysmon_globals(want: Settings, prev: Settings) {
    for (index, global) in [
        &erts_system_monitor_long_gc,
        &erts_system_monitor_long_schedule,
        &ERTS_SYSTEM_MONITOR_LARGE_HEAP,
        &erts_system_monitor_long_msgq_on,
    ]
    .into_iter()
    .enumerate()
    {
        set_global_limit(global, index, want.limits[index]);
    }

    let old_off = erts_system_monitor_long_msgq_off.load(Relaxed);
    if want.long_msgq_off > old_off {
        erts_system_monitor_long_msgq_off.store(want.long_msgq_off, Relaxed);
    } else if want.long_msgq_off != old_off {
        let mut max = -1;
        walk_sessions(|session| {
            max = max.max(session.system_monitor.long_msgq_off.load(Relaxed));
            true
        });
        erts_system_monitor_long_msgq_off.store(max, Relaxed);
    }

    set_global_count(
        &ERTS_SYSTEM_MONITOR_BUSY_PORT_CNT,
        prev.busy_port,
        want.busy_port,
    );
    set_global_count(
        &ERTS_SYSTEM_MONITOR_BUSY_DIST_PORT_CNT,
        prev.busy_dist_port,
        want.busy_dist_port,
    );
}

/// Clear the selected session after a system-monitor message cannot be delivered.
// Port of erl_bif_trace.c (erts_system_monitor_clear), OTP-29.1.1.
pub(super) fn clear(session: &ErtsTraceSession) {
    let monitor = &session.system_monitor;
    let prev = monitor.settings();
    with_system_trace_write(|_| monitor.reset_receiver_unlocked());
    monitor.store_options(Settings::EMPTY);
    update_sysmon_globals(Settings::EMPTY, prev);
}
