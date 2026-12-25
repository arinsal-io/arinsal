//! Port of erts/emulator/asmjit/core/virtmem.cpp, OTP-29.1.1.

#[allow(unsafe_code)]
mod raw;
pub(crate) use raw::{DualMapping, alloc, alloc_dual_mapping, release};
pub use raw::{discard_writable_alias, map_file_executable, protect_jit_memory};
