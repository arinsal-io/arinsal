//! Port of erts/emulator/beam/erl_io_queue.c (erts_ioq_iolist_to_vec, handle_binary)
//! and erts/emulator/beam/io.c (erts_port_output), OTP-29.1.1.

use arinsal_alloc::raw::OwnedBinaryRef;

use crate::drv::{SysIOVec, binary};

/// A referenced `ErlIOVec` element. The `binv` entry owns its Binary while the port
/// command is pending, and the `iov` entry names the term's actual byte span.
pub struct RefcSegment {
    pub(in crate::drv) iov: SysIOVec,
    pub(in crate::drv) bin: *mut binary::ErlDrvBinary,
}

// SAFETY: ERTS_PIN_BITSTRING makes these bytes immutable before capture. The retained
// Binary owns their lifetime, and the Binary refcount can be released on any thread.
unsafe impl Send for RefcSegment {}

impl RefcSegment {
    /// Capture the pinned term's span and transfer its Binary count to `binv`.
    pub(crate) fn new(owner: OwnedBinaryRef, base: *const u8, len: usize) -> Self {
        Self {
            iov: SysIOVec {
                iov_base: base.cast_mut().cast(),
                iov_len: len,
            },
            bin: binary::driver_binary(owner.into_raw()),
        }
    }

    /// The bytes named by the captured `iov` entry.
    pub fn bytes(&self) -> &[u8] {
        super::slice(self.iov.iov_base.cast(), self.iov.iov_len)
    }
}

impl Drop for RefcSegment {
    fn drop(&mut self) {
        binary::free_binary(self.bin);
    }
}
