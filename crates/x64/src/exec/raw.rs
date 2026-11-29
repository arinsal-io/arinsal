//! Port of erts/emulator/beam/jit/beam_jit_common.cpp, OTP-29.1.1.

use super::{CodeMemory, ExecError};

impl CodeMemory {
    /// Borrows bytes of the owned span through its writable alias.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:126 (span.rw), OTP-29.1.1.
    pub fn writable(&mut self, offset: usize, len: usize) -> Result<&mut [u8], ExecError> {
        let end = offset.checked_add(len).ok_or(ExecError::InvalidSize)?;
        if end > self.capacity {
            return Err(ExecError::OutOfBounds {
                offset,
                len,
                capacity: self.capacity,
            });
        }
        // SAFETY: the mapping is initialized and writable for the lifetime of the live span.
        // The span is borrowed exclusively and the checked range is inside its mapping.
        Ok(unsafe { core::slice::from_raw_parts_mut(self.rw.add(offset), len) })
    }
}
