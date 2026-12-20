//! Port of erts/emulator/beam/jit/beam_jit_main.cpp, OTP-29.1.1.
//! x86-64 code spans and publication over AsmJit's process allocator.

pub use arinsal_asmjit::ExecError;
use arinsal_asmjit::{Span, allocator};

#[allow(unsafe_code)]
mod raw;
pub use raw::write_code;

/// An owned executable code span with separate RX and RW aliases unless single-mapped.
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

    /// Returns the allocator-rounded span capacity.
    pub fn capacity(&self) -> usize {
        self.0.size()
    }

    /// Copies bytes through the writable alias.
    pub fn write(&mut self, offset: usize, bytes: &[u8]) -> Result<(), ExecError> {
        self.writable(offset, bytes.len())?.copy_from_slice(bytes);
        Ok(())
    }

    /// Returns the executable alias.
    pub fn as_ptr(&self) -> *const u8 {
        self.0.rx()
    }

    /// Returns the writable alias.
    pub fn as_rw_ptr(&self) -> *const u8 {
        self.0.rw()
    }

    /// Transfers ownership to the executable address for later release or query.
    pub fn into_raw(self) -> (*const u8, *mut u8) {
        self.0.into_raw()
    }
}

/// Unseals loaded code. The x86-64 writable alias is already writable.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp (beamasm_unseal_module), OTP-29.1.1.
pub fn beamasm_unseal_module(
    _executable_region: *const u8,
    _writable_region: *mut u8,
    _size: usize,
) {
}

/// Seals loaded code. The x86-64 executable alias is already executable.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp (beamasm_seal_module), OTP-29.1.1.
pub fn beamasm_seal_module(_executable_region: *const u8, _writable_region: *mut u8, _size: usize) {
}

/// Completes code publication. The x86-64 instruction cache is coherent.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp (beamasm_flush_icache), OTP-29.1.1.
pub fn beamasm_flush_icache(_address: *const u8, _size: usize) {}

#[cfg(test)]
mod tests;
