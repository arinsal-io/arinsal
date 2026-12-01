// Port of erts/emulator/beam/erl_process.c (ErtsAuxWorkTmo, aux_work_timeout), OTP-29.1.1.

use crate::{
    ErtsSchedulerData,
    twheel::{TWheelTimer, TimerWheel},
};
use std::{pin::Pin, ptr::NonNull};

/// `ErtsSchedulerData.timer_wheel`, valid for the owning scheduler's lifetime.
#[derive(Clone, Copy)]
pub struct SchedulerTimerWheel(Option<NonNull<TimerWheel>>);

impl SchedulerTimerWheel {
    /// The null wheel pointer of a dirty scheduler.
    pub const NONE: Self = Self(None);

    /// Installs the normal scheduler's wheel.
    ///
    /// # Safety
    ///
    /// The wheel must stay live at this address, and this pointer may only be
    /// accessed on the wheel's owner thread.
    pub unsafe fn new(wheel: Pin<&TimerWheel>) -> Self {
        Self(Some(NonNull::from(wheel.get_ref())))
    }

    pub(crate) fn as_ref(&self) -> Option<&TimerWheel> {
        // SAFETY: new binds the pointer to its live, thread-local scheduler wheel.
        self.0.map(|wheel| unsafe { wheel.as_ref() })
    }
}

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
