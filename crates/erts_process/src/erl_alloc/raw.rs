//! Port of erts/emulator/beam/erl_alloc.h (ErtsThrAllocData), OTP-29.1.1.

use std::cell::Cell;
use std::ffi::c_int;

/// Highest erts allocator number.
pub const ERTS_ALC_A_MAX: usize = 12;

/// The allocator registration embedded in each scheduler or auxiliary thread's aux work data.
#[repr(C)]
pub struct ErtsThrAllocData {
    deallctr: [Cell<usize>; ERTS_ALC_A_MAX + 1],
    delayed_dealloc_handler: Cell<c_int>,
    alc_ix: Cell<c_int>,
}

impl ErtsThrAllocData {
    /// Unregistered allocator data with no allocator instances attached.
    pub const fn new() -> Self {
        Self {
            deallctr: [const { Cell::new(0) }; ERTS_ALC_A_MAX + 1],
            delayed_dealloc_handler: Cell::new(0),
            alc_ix: Cell::new(0),
        }
    }

    /// Allocator instance selected at thread registration.
    #[inline]
    pub fn alc_ix(&self) -> usize {
        self.alc_ix.get() as usize
    }

    /// Whether this thread drains delayed deallocations.
    #[inline]
    pub fn is_delayed_dealloc_handler(&self) -> bool {
        self.delayed_dealloc_handler.get() != 0
    }

    /// Begin the allocator registration with the owner thread's index and handler flag.
    ///
    /// # Safety
    /// Only the thread that owns this record may initialize it, before publishing it.
    pub unsafe fn set_registration(&self, ix: usize, delayed_dealloc_handler: bool) {
        self.delayed_dealloc_handler
            .set(c_int::from(delayed_dealloc_handler));
        self.alc_ix.set(ix as c_int);
    }

    /// Write `deallctr[aix]` during allocator registration.
    ///
    /// # Safety
    /// The caller owns the unpublished record. `allctr` must be zero or the permanent
    /// allocator instance for `aix` and the registered index.
    pub unsafe fn set_deallctr(&self, aix: usize, allctr: usize) {
        self.deallctr[aix].set(allctr);
    }

    /// The allocator instances registered with this thread's delayed deallocation handler.
    pub fn deallctr(&self) -> impl Iterator<Item = usize> {
        self.deallctr.iter().map(Cell::get)
    }
}

impl Default for ErtsThrAllocData {
    fn default() -> Self {
        Self::new()
    }
}
