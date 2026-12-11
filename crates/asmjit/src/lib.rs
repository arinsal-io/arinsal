//! The AsmJit executable-memory allocator used by BeamAsm.
#![deny(unsafe_code)]

mod jitallocator;
mod virtmem;

pub use jitallocator::{ExecError, JitAllocator, Span, allocator, init_allocator};
pub use virtmem::protect_jit_memory;
