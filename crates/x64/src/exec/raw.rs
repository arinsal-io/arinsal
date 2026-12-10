//! Port of erts/emulator/beam/jit/beam_jit_common.cpp, OTP-29.1.1.

use super::{CodeMemory, ExecError, JitAllocator};
use std::ptr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicPtr, Ordering};

// Port of erts/emulator/beam/jit/beam_jit_main.cpp:77,313 (jit_allocator), OTP-29.1.1.
static ALLOCATOR: AtomicPtr<Mutex<JitAllocator>> = AtomicPtr::new(ptr::null_mut());

pub(super) fn init_allocator(allocator: JitAllocator) {
    let allocator = Box::into_raw(Box::new(Mutex::new(allocator)));
    if ALLOCATOR
        .compare_exchange(
            ptr::null_mut(),
            allocator,
            Ordering::Release,
            Ordering::Relaxed,
        )
        .is_err()
    {
        // SAFETY: the failed exchange left the new allocation owned by this call.
        drop(unsafe { Box::from_raw(allocator) });
        panic!("beamasm_init initializes jit_allocator once");
    }
}

pub(super) fn allocator() -> &'static Mutex<JitAllocator> {
    let allocator = ALLOCATOR.load(Ordering::Acquire);
    // SAFETY: a published allocator stays allocated for the life of the runtime.
    unsafe { allocator.as_ref() }.expect("beamasm_init must initialize jit_allocator")
}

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
