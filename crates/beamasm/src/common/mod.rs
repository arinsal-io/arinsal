//! Port of the architecture-neutral part of erts/emulator/beam/jit/ (beam_jit_args.hpp,
//! beam_jit_types.hpp, beam_jit_common.hpp, beam_jit_register_cache.hpp, beam_jit_bs.cpp),
//! shared by every target emitter.

pub mod args;
pub mod beam_asm_h;
pub mod beam_code;
pub mod beam_jit_common_hpp;
pub mod bs;
pub mod process;
pub mod process_offsets;
#[allow(unsafe_code)]
pub(crate) mod raw;
pub use raw::BeamFileRef;
pub mod register_cache;
pub mod tier2;
pub mod types;
