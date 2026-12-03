// Port of erts/emulator/beam/erl_port.h (erts_port_inc_refc, erts_port_dec_refc), OTP-29.1.1.

use std::mem::ManuallyDrop;
use std::ptr::NonNull;

use crate::drv::{Port, PortRef};

/// The single counted port pointer stored in `ErtsTmrHead.receiver.port`.
pub struct PortTimerReceiver(NonNull<Port>);

// SAFETY: the retained port allocation and its timer/task fields are shared across schedulers.
unsafe impl Send for PortTimerReceiver {}

impl PortTimerReceiver {
    /// Transfer a port reference to the timer receiver.
    pub fn new(port: PortRef) -> Self {
        Self(NonNull::new(port.into_raw().cast_mut()).expect("an Arc pointer is not null"))
    }

    /// Transfer the retained port reference to the timer head.
    pub fn into_raw(self) -> NonNull<Port> {
        ManuallyDrop::new(self).0
    }

    /// Take back the reference owned by the timer head.
    ///
    /// # Safety
    /// The pointer must come from `Self::into_raw` and its count may be taken back only once.
    pub unsafe fn from_raw(port: NonNull<Port>) -> Self {
        Self(port)
    }
}

impl Drop for PortTimerReceiver {
    fn drop(&mut self) {
        // SAFETY: this receiver owns the count transferred by PortRef::into_raw in new.
        drop(unsafe { PortRef::from_raw(self.0.as_ptr()) });
    }
}
