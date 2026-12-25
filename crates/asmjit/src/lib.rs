//! The AsmJit executable-memory allocator used by BeamAsm.
#![deny(unsafe_code)]

mod jitallocator;
mod logger;
mod virtmem;

pub use jitallocator::{ExecError, JitAllocator, Span, allocator, init_allocator};
pub use logger::Logger;
pub use virtmem::{discard_writable_alias, map_file_executable, protect_jit_memory};
