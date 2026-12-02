// Port of erts/emulator/beam/erl_process.c (ErtsAuxWorkTmo, aux_work_timeout), OTP-29.1.1.

use crate::{ErtsSchedulerData, twheel::TWheelTimer};
use std::pin::Pin;

pub(crate) struct AuxWorkTimer(Pin<Box<TWheelTimer>>);

// SAFETY: The holder of the timer reference in aux_work_tmo.refc exclusively arms the
// timer, and only the wheel owning the timer accesses it until expiration.
unsafe impl Sync for AuxWorkTimer {}
// SAFETY: The timer stays pinned when ownership of the box is transferred.
unsafe impl Send for AuxWorkTimer {}

impl AuxWorkTimer {
    pub(crate) fn new() -> Self {
        Self(Box::pin(TWheelTimer::new()))
    }

    pub(crate) fn node(&self) -> Pin<&TWheelTimer> {
        self.0.as_ref()
    }
}

pub(crate) fn aux_work_timeout(arg: *mut ()) {
    // SAFETY: The callback runs on the wheel whose live scheduler data was stored in arg
    // by start_aux_work_timer. The owning scheduler outlives all its timers.
    let esdp = unsafe { &*arg.cast::<ErtsSchedulerData>() };
    crate::aux_work_tmo::expire(esdp);
}
