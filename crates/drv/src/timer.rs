//! Port timers: `driver_set_timer`, `driver_cancel_timer`, `driver_read_timer`.
//!
//! Port of erts/emulator/beam/erl_hl_timer.c:3031 (erts_set_port_timer,
//! erts_cancel_port_timer, erts_read_port_timer) and :669 (get_timeout_pos,
//! get_time_left), with the timeout task of erl_port_task.c:1760, OTP-29.1.1. Time
//! is counted in 1 ms clock ticks like erts; scheduler timers queue a timeout port task.

use std::sync::atomic::Ordering;

use crate::task::call1;
use crate::{DriverPort, REDS_TIMEOUT};

mod raw;
pub use raw::PortTimerReceiver;

/// `ERTS_PTMR_NONE`.
pub(crate) const PTMR_NONE: u64 = 0;
const PTMR_TIMEDOUT: u64 = 1;

impl DriverPort {
    /// Port of erl_hl_timer.c:3031 (erts_set_port_timer). `tmo` in ms.
    pub fn set_timer(&self, tmo: i64) {
        if self.timer.load(Ordering::Relaxed) != PTMR_NONE {
            self.cancel_timer();
        }
        if tmo == 0 {
            self.timer.store(PTMR_TIMEDOUT, Ordering::Release);
            self.schedule_timeout();
            return;
        }
        let owner = self
            .me
            .upgrade()
            .expect("a live driver port owns its scheduler timer");
        let handle = self.host.start_port_timer(tmo, owner);
        self.timer.store(handle, Ordering::Release);
    }

    /// Port of erl_hl_timer.c:3063 (erts_cancel_port_timer): an expired timer whose task
    /// is still queued is aborted too.
    pub fn cancel_timer(&self) {
        match self.timer.swap(PTMR_NONE, Ordering::Acquire) {
            PTMR_NONE => {}
            PTMR_TIMEDOUT => {
                // Expiry won the timer word and is publishing the timeout task.
                let task = loop {
                    if let Some(task) = self.timeout_task.take() {
                        break task;
                    }
                    std::thread::yield_now();
                };
                task.abort_non_signal();
                self.timer.store(PTMR_NONE, Ordering::Relaxed);
            }
            timer => self.host.cancel_port_timer(timer),
        }
    }

    /// Port of erl_hl_timer.c:3082 (erts_read_port_timer) and io.c:6930
    /// (driver_read_timer): ms left, 0 without a timer.
    pub fn read_timer(&self) -> i64 {
        let _delay = arinsal_thr_progress::erts_thr_progress_unmanaged_delay();
        match self.timer.load(Ordering::Acquire) {
            PTMR_NONE | PTMR_TIMEDOUT => 0,
            timer => self.host.read_port_timer(timer),
        }
    }

    /// The expiry takes the reference in `common.timer` if it still names `timer`.
    // Port of erts/emulator/beam/erl_hl_timer.c (port_timeout_common), OTP-29.1.1.
    pub fn timer_expired(&self, timer: u64) -> bool {
        if self
            .timer
            .compare_exchange(timer, PTMR_TIMEDOUT, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            self.schedule_timeout();
            true
        } else {
            false
        }
    }

    /// Port of erl_port_task.c:1760 (ERTS_PORT_TASK_TIMEOUT) with the default callback of
    /// io.c:7535 (no_timeout_callback), run by the executing scheduler with the port locked.
    /// Returns the reductions of the task.
    pub(crate) fn run_timeout_task(&self) -> i32 {
        drop(self.timeout_task.take());
        if self.timer.load(Ordering::Relaxed) != PTMR_TIMEDOUT {
            return 0;
        }
        self.timer.store(PTMR_NONE, Ordering::Relaxed);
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
