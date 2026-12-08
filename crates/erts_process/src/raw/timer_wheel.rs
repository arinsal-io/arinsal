// Port of erts/emulator/beam/erl_process.c (ErtsAuxWorkTmo, aux_work_timeout), OTP-29.1.1.

use crate::twheel::TWheelTimer;
use std::pin::Pin;

/// `aux_work_tmo->timer`: a pinned timer-wheel node.
pub struct AuxWorkTimer(Pin<Box<TWheelTimer>>);

// SAFETY: The holder of the timer reference in aux_work_tmo.refc exclusively arms the
// timer, and only the wheel owning the timer accesses it until expiration.
unsafe impl Sync for AuxWorkTimer {}
// SAFETY: The timer stays pinned when ownership of the box is transferred.
unsafe impl Send for AuxWorkTimer {}

impl AuxWorkTimer {
    pub(crate) fn new() -> Self {
        Self(Box::pin(TWheelTimer::new()))
    }

    /// The pinned wheel node.
    pub fn node(&self) -> Pin<&TWheelTimer> {
        self.0.as_ref()
    }
}
