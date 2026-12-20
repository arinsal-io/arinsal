//! Port of erts/emulator/beam/jit/beam_jit_main.cpp, OTP-29.1.1.
//! AArch64 code spans and publication over AsmJit's process allocator.

pub use arinsal_asmjit::ExecError;
use arinsal_asmjit::{Span, allocator, protect_jit_memory};

#[allow(unsafe_code)]
mod raw;
pub use raw::{beamasm_flush_icache, init_cache_info, write_code};

/// One executable allocation and its writable alias.
pub struct CodeMemory(Span<'static>);

impl CodeMemory {
    /// Allocates a span of at least `capacity` bytes.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp (BeamAssemblerCommon::codegen).
    pub fn new(capacity: usize) -> Result<Self, ExecError> {
        allocator().alloc(capacity).map(Self)
    }

    /// Beyond erts: allocates a span of at least `capacity` bytes inside `window`, for tier-2
    /// region code that must lie within branch reach of its module
    /// ([`arinsal_asmjit::JitAllocator::alloc_within`]).
    pub fn new_within(capacity: usize, window: core::ops::Range<usize>) -> Result<Self, ExecError> {
        allocator().alloc_within(capacity, window).map(Self)
    }

    /// Returns the allocator-rounded capacity in bytes.
    pub fn capacity(&self) -> usize {
        self.0.size()
    }

    /// Returns the executable alias.
    pub fn as_ptr(&self) -> *const u8 {
        self.0.rx()
    }

    /// Returns the writable alias.
    pub fn as_rw_ptr(&self) -> *const u8 {
        self.0.rw()
    }

    /// Returns the executable address at an offset within this span.
    pub fn ptr_at(&self, offset: usize) -> *const u8 {
        assert!(offset < self.capacity(), "offset exceeds executable span");
        self.as_ptr().wrapping_add(offset)
    }

    /// Copies bytes into the writable alias and invalidates the instruction cache.
    pub fn write_bytes(&mut self, offset: usize, bytes: &[u8]) -> Result<(), ExecError> {
        self.write(offset, bytes.len(), |destination| {
            destination.copy_from_slice(bytes)
        })
    }

    /// Returns a typed entry handle borrowing the live executable span.
    pub fn entry<F>(&self, offset: usize) -> Entry<'_, F> {
        assert!(
            offset < self.capacity(),
            "entry offset exceeds executable span"
        );
        assert_eq!(offset % 4, 0, "entry must be instruction-aligned");
        assert_eq!(core::mem::size_of::<F>(), core::mem::size_of::<*const ()>());
        Entry {
            memory: self,
            offset,
            signature: core::marker::PhantomData,
        }
    }

    /// Transfers ownership to the executable address for later release or query.
    pub fn into_raw(self) -> (*const u8, *mut u8) {
        self.0.into_raw()
    }
}

/// A typed generated entry borrowing its executable span.
pub struct Entry<'a, F> {
    memory: &'a CodeMemory,
    offset: usize,
    signature: core::marker::PhantomData<F>,
}

/// Enables write access to MAP_JIT on the current thread where applicable.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp (beamasm_unseal_module), OTP-29.1.1.
pub fn beamasm_unseal_module(
    _executable_region: *const u8,
    _writable_region: *mut u8,
    _size: usize,
) {
    protect_jit_memory(false);
}

/// Restores execute access to MAP_JIT on the current thread where applicable.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp (beamasm_seal_module), OTP-29.1.1.
pub fn beamasm_seal_module(_executable_region: *const u8, _writable_region: *mut u8, _size: usize) {
    protect_jit_memory(true);
}
