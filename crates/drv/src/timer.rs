//! Port timers: `driver_set_timer`, `driver_cancel_timer`, `driver_read_timer`.
//!
//! Port of erts/emulator/beam/erl_hl_timer.c:3031 (erts_set_port_timer,
//! erts_cancel_port_timer, erts_read_port_timer) and :669 (get_timeout_pos,
//! get_time_left), with the timeout task of erl_port_task.c:1760, OTP-29.1.1. Time
//! is counted in 1 ms clock ticks like erts; scheduler timers queue a timeout port task.

use std::sync::OnceLock;
use std::sync::atomic::Ordering;
use std::time::Instant;

use crate::task::call1;
use crate::{DriverPort, REDS_TIMEOUT};

mod raw;

/// `c_p->common.timer` of a port (`ERTS_PTMR_NONE`, a timer, `ERTS_PTMR_TIMEDOUT`).
#[derive(Clone, Copy, Default)]
pub(crate) enum PortTimer {
    #[default]
    None,
    /// Armed for tick `pos` since the monotonic origin.
    Armed {
        epoch: u64,
        // Ticks of 1 ms fit an i64; a 128-bit field would align the whole enum to 16 bytes.
        pos: i64,
        /// `Port.common.timer`: the host scheduler's timer handle.
        handle: u64,
    },
    /// Expired; the timeout task is queued.
    TimedOut { epoch: u64 },
}

fn origin() -> Instant {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    *ORIGIN.get_or_init(Instant::now)
}

fn now_ns() -> i128 {
    i128::try_from(origin().elapsed().as_nanos()).unwrap_or(i128::MAX)
}

/// `ERTS_MONOTONIC_TO_CLKTCKS(ns - 1)` with 1 ms ticks.
fn ticks_before(ns: i128) -> i128 {
    (ns - 1).div_euclid(1_000_000)
}

impl DriverPort {
    /// Port of erl_hl_timer.c:3031 (erts_set_port_timer). `tmo` in ms.
    pub fn set_timer(&self, tmo: i64) {
        let mut timer = self.timer.lock();
        if let PortTimer::Armed { handle, .. } = *timer {
            self.host.cancel_port_timer(handle);
        }
        let epoch = self.timer_epoch.fetch_add(1, Ordering::Relaxed) + 1;
        if tmo == 0 {
            *timer = PortTimer::TimedOut { epoch };
            drop(timer);
            self.schedule_timeout(epoch);
            return;
        }
        // get_timeout_pos: one tick beyond the requested time.
        let pos = if tmo < 0 {
            now_ns().div_euclid(1_000_000)
        } else {
            ticks_before(now_ns()) + i128::from(tmo) + 1
        };
        let pos = i64::try_from(pos).unwrap_or(i64::MAX);
        // erl_hl_timer.c:3031: the timer lives on a scheduler's timer wheel.
        let port = std::ptr::from_ref(self).cast_mut().cast::<()>();
        let owner = self
            .me
            .upgrade()
            .expect("a live driver port owns its scheduler timer");
        let request = crate::PortTimerRequest::new(port, epoch, owner);
        let handle = self.host.start_port_timer(tmo.max(1) as u64, request);
        *timer = PortTimer::Armed { epoch, pos, handle };
    }

    /// Port of erl_hl_timer.c:3063 (erts_cancel_port_timer): an expired timer whose task
    /// is still queued is aborted too.
    pub fn cancel_timer(&self) {
        let previous = std::mem::replace(&mut *self.timer.lock(), PortTimer::None);
        if let PortTimer::Armed { handle, .. } = previous {
            self.host.cancel_port_timer(handle);
        }
    }

    /// Port of erl_hl_timer.c:3082 (erts_read_port_timer) and io.c:6930
    /// (driver_read_timer): ms left, 0 without a timer.
    pub fn read_timer(&self) -> i64 {
        match *self.timer.lock() {
            PortTimer::None | PortTimer::TimedOut { .. } => 0,
            PortTimer::Armed { pos, .. } => {
                // get_time_left
                let now = ticks_before(now_ns()) + 1;
                i64::try_from((i128::from(pos) - now).max(0)).unwrap_or(i64::MAX)
            }
        }
    }

    /// The scheduler timer saw timer `epoch` expire (`port_timeout_common`): `true` when it
    /// was still armed, so the expiry took the timer word with the scheduler timer's handle.
    pub(crate) fn timer_expired(&self, epoch: u64) -> bool {
        let mut timer = self.timer.lock();
        if matches!(*timer, PortTimer::Armed { epoch: g, .. } if g == epoch) {
            *timer = PortTimer::TimedOut { epoch };
            drop(timer);
            self.schedule_timeout(epoch);
            true
        } else {
            false
        }
    }

    /// Port of erl_port_task.c:1760 (ERTS_PORT_TASK_TIMEOUT) with the default callback of
    /// io.c:7535 (no_timeout_callback), run by the executing scheduler with the port locked.
    /// Returns the reductions of the task.
    pub(crate) fn run_timeout_task(&self, epoch: u64) -> i32 {
        {
            let mut timer = self.timer.lock();
            if !matches!(*timer, PortTimer::TimedOut { epoch: g } if g == epoch) {
                return 0; // cancelled or replaced while queued
            }
            *timer = PortTimer::None;
        }
        if !self.live() {
            return REDS_TIMEOUT;
        }
        if let Some(native) = &self.driver.native {
            self.host.trace_timeout(self);
            native.timeout(self);
        } else if let Some(callback) = self.driver.callbacks.timeout {
            self.host.trace_timeout(self);
            call1(callback, self.data());
        }
        REDS_TIMEOUT
    }
}
