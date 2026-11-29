//! Port of erts/emulator/beam/erl_process.c:15228-15279 (erts_halt_progress), OTP-29.1.1.

use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};

type HaltReap = Arc<dyn Fn(HaltProgress) + Send + Sync + 'static>;
type HaltComplete = Box<dyn FnOnce(i32) + Send + 'static>;

struct HaltState {
    progress: AtomicI32,
    code: i32,
    reap: Mutex<Option<HaltReap>>,
    complete: Mutex<Option<HaltComplete>>,
}

/// Shared progress for an orderly runtime halt.
#[derive(Clone)]
pub struct HaltProgress(Arc<HaltState>);

impl HaltProgress {
    /// Initialize the countdown for the schedulers that must reach the halt.
    pub fn new(schedulers: usize, code: i32, reap: HaltReap, complete: HaltComplete) -> Self {
        Self(Arc::new(HaltState {
            progress: AtomicI32::new(schedulers as i32),
            code,
            reap: Mutex::new(Some(reap)),
            complete: Mutex::new(Some(complete)),
        }))
    }

    /// Account for a live port before sending its `killed` exit signal.
    pub fn port_started(&self) {
        self.0.progress.fetch_add(1, Ordering::AcqRel);
    }

    /// Account for a port that completed its exit callback and driver stop.
    pub fn port_finished(&self) {
        if self.0.progress.fetch_sub(1, Ordering::AcqRel) == 1 {
            let complete = self.0.complete.lock().unwrap().take();
            if let Some(complete) = complete {
                complete(self.0.code);
            }
        }
    }

    /// Once all schedulers reach the halt, reap the remaining ports.
    pub fn scheduler_reached_halt(&self) {
        if self.0.progress.fetch_sub(1, Ordering::AcqRel) == 1 {
            // The sentinel keeps the halt alive while the last scheduler enumerates ports.
            self.0.progress.store(1, Ordering::Release);
            if let Some(reap) = self.0.reap.lock().unwrap().take() {
                reap(self.clone());
            }
            self.port_finished();
        }
    }
}
