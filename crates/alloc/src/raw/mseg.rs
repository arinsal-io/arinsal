//! Port of erts/emulator/sys/common/erl_mseg.c (aligned_mseg_allctr, ERTS_MSEG_LOCK),
//! OTP-29.1.1.

use crate::instances::thread_alloc_ix;
use crate::mseg::{ErtsMsegInit, MsegAllocator};
use std::cell::UnsafeCell;
use std::sync::OnceLock;

#[repr(align(128))]
struct AlignedMsegAllocator {
    allocator: UnsafeCell<MsegAllocator>,
    lock: parking_lot::Mutex<()>,
    thread_safe: bool,
}

// SAFETY: each normal scheduler index has a single registered owner.
// The global and dirty indexes all take their per-instance mutex.
unsafe impl Sync for AlignedMsegAllocator {}

static ALIGNED_MSEG_ALLCTR: OnceLock<Box<[AlignedMsegAllocator]>> = OnceLock::new();

// Port of erts/emulator/sys/common/erl_mseg.c (erts_mseg_init), OTP-29.1.1.
pub(crate) fn erts_mseg_init(schedulers: usize, dirty: usize, init: &ErtsMsegInit) {
    crate::mmap::erts_mmap_init(init.dflt_mmap, init.literal_mmap);
    let config = init.cache;
    let instances = (0..=schedulers + dirty)
        .map(|ix| AlignedMsegAllocator {
            allocator: UnsafeCell::new(MsegAllocator::new(ix, config)),
            lock: parking_lot::Mutex::new(()),
            thread_safe: ix == 0 || ix > schedulers,
        })
        .collect();
    assert!(
        ALIGNED_MSEG_ALLCTR.set(instances).is_ok(),
        "mseg already initialized"
    );
}

pub(crate) fn with_mseg_allocator<R>(ix: usize, f: impl FnOnce(&mut MsegAllocator) -> R) -> R {
    let instances = ALIGNED_MSEG_ALLCTR.get().expect("erts_mseg_init ran");
    let instance = &instances[ix];
    let _lock = instance.thread_safe.then(|| instance.lock.lock());
    assert!(instance.thread_safe || ix == thread_alloc_ix());
    // SAFETY: an unlocked slot is used only by its registered owner. Locked slots hold
    // their mutex for the call. Callers never reenter mseg from within the same slot.
    f(unsafe { &mut *instance.allocator.get() })
}
