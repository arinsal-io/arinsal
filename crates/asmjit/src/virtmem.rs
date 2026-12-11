//! Port of erts/emulator/asmjit/core/virtmem.cpp, OTP-29.1.1.

#[allow(unsafe_code)]
mod raw;
pub use raw::protect_jit_memory;
pub(crate) use raw::{DualMapping, alloc, alloc_dual_mapping, release};
