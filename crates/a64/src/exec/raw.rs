//! Port of erts/emulator/beam/jit/beam_jit_main.cpp (jit_allocator), OTP-29.1.1.

use super::JitAllocator;
use std::ptr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicPtr, Ordering};

// Port of erts/emulator/beam/jit/beam_jit_main.cpp:77,313 (jit_allocator), OTP-29.1.1.
static JIT_BLOCKS: AtomicPtr<Mutex<JitAllocator>> = AtomicPtr::new(ptr::null_mut());

pub(super) fn init_allocator(allocator: JitAllocator) {
    let allocator = Box::into_raw(Box::new(Mutex::new(allocator)));
    if JIT_BLOCKS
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
    let allocator = JIT_BLOCKS.load(Ordering::Acquire);
    // SAFETY: a published allocator stays allocated for the life of the runtime.
    unsafe { allocator.as_ref() }.expect("beamasm_init must initialize jit_allocator")
}
