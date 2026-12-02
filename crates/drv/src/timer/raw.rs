// Port of erts/emulator/beam/erl_port.h (erts_port_inc_refc, erts_port_dec_refc), OTP-29.1.1.

use std::mem::ManuallyDrop;
use std::ptr::NonNull;
use std::sync::Arc;

use crate::{DriverPort, PortRef};

/// The single counted port pointer stored in `ErtsTmrHead.receiver.port`.
pub struct PortTimerReceiver(NonNull<DriverPort>);

// SAFETY: the retained port allocation and its timer/task fields are shared across schedulers.
unsafe impl Send for PortTimerReceiver {}

impl PortTimerReceiver {
    /// Transfer a port reference to the timer receiver.
    ///
    /// # Safety
    /// The driver state must be embedded in the port allocation that `owner` owns, and its
    /// self weak reference must name that same owner.
    pub unsafe fn new(owner: PortRef) -> Self {
        let driver = NonNull::from(&*owner);
        let _ = Arc::into_raw(owner.0);
        Self(driver)
    }

    /// Transfer the retained port reference to the timer head.
    pub fn into_raw(self) -> NonNull<DriverPort> {
        ManuallyDrop::new(self).0
    }

    /// Take back the reference owned by the timer head.
    ///
    /// # Safety
    /// The pointer must come from `Self::into_raw` and its count may be taken back only once.
    pub unsafe fn from_raw(port: NonNull<DriverPort>) -> Self {
        Self(port)
    }
}

impl Drop for PortTimerReceiver {
    fn drop(&mut self) {
        // SAFETY: the timer's strong count keeps the containing port and this field live.
        let owner = unsafe { self.0.as_ref() }.me.0.as_ptr();
        // SAFETY: the self weak reference supplies the same allocation pointer and trait
        // metadata as Arc::into_raw in new. This receiver owns that transferred count.
        unsafe { Arc::decrement_strong_count(owner) };
    }
}
