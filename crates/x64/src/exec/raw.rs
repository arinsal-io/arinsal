//! Port of erts/emulator/beam/jit/beam_jit_main.cpp, OTP-29.1.1.

use super::{CodeMemory, ExecError};

impl CodeMemory {
    /// Borrows bytes of the owned span through its writable alias.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp (BeamAssemblerCommon::codegen).
    pub fn writable(&mut self, offset: usize, len: usize) -> Result<&mut [u8], ExecError> {
        let end = offset.checked_add(len).ok_or(ExecError::InvalidSize)?;
        let capacity = self.capacity();
        if end > capacity {
            return Err(ExecError::OutOfBounds {
                offset,
                len,
                capacity,
            });
        }
        // SAFETY: this span exclusively owns the checked part of the live writable alias.
        Ok(unsafe { core::slice::from_raw_parts_mut(self.0.rw().add(offset), len) })
    }

    /// Copies bytes out through the writable alias.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp (BeamModuleAssembler::patchImport).
    pub fn read(&self, offset: usize, bytes: &mut [u8]) -> Result<(), ExecError> {
        let len = bytes.len();
        let end = offset.checked_add(len).ok_or(ExecError::InvalidSize)?;
        let capacity = self.capacity();
        if end > capacity {
            return Err(ExecError::OutOfBounds {
                offset,
                len,
                capacity,
            });
        }
        // SAFETY: this span owns the checked readable range and bytes is a separate buffer.
        unsafe { core::ptr::copy_nonoverlapping(self.0.rw().add(offset), bytes.as_mut_ptr(), len) };
        Ok(())
    }

    /// Returns the generated entry address as a function pointer.
    ///
    /// # Safety
    /// The caller must pass a valid entry offset and the function's ABI and signature.
    // Port of erts/emulator/beam/jit/beam_jit_main.cpp (process_main).
    pub unsafe fn entry<F: Copy>(&self, offset: usize) -> F {
        assert!(
            offset < self.capacity(),
            "entry offset exceeds executable span"
        );
        assert_eq!(core::mem::size_of::<F>(), core::mem::size_of::<*const ()>());
        let address = self.as_ptr().wrapping_add(offset);
        // SAFETY: the caller guarantees that the code at this address matches F.
        unsafe { core::mem::transmute_copy(&address) }
    }
}

/// Writes bytes through the writable alias of unsealed loaded code.
///
/// # Safety
/// Both pointers identify a live span covering `bytes`. The caller excludes other writers.
// Port of erts/emulator/beam/module.c (erts_writable_code_ptr), OTP-29.1.1.
pub unsafe fn write_code(_rx: *const u8, rw: *mut u8, bytes: &[u8]) {
    // SAFETY: the caller guarantees a live writable range and excludes concurrent writers.
    unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), rw, bytes.len()) };
}

#[cfg(all(test, target_arch = "x86_64"))]
pub(super) fn enter<F: Copy>(memory: &CodeMemory) -> F {
    // SAFETY: the tests emit valid SysV code for F at offset zero before entering.
    unsafe { memory.entry(0) }
}
