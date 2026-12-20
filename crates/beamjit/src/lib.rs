#![deny(unsafe_code)]
//! The loader side of BeamAsm. As erts builds erts/emulator/beam/jit/ with exactly one of
//! jit/arm or jit/x86, the target-independent part (asm_load.c's operand massaging, the
//! literals the load adds, beam_jit_main.cpp's shared types) is `beam_asm`, and the module
//! assembler driver of the target is `arm` or `x86`, re-exported here as one facade.
mod beam_asm;
pub use beam_asm::*;
mod beam_load;
pub use beam_load::{Replay, load_code, replay_code};

#[allow(unsafe_code)]
mod raw;
pub use raw::{beamasm_ba, beamasm_ba_mut, beamasm_delete_assembler};

#[cfg(target_arch = "aarch64")]
mod arm;
#[cfg(target_arch = "aarch64")]
pub use arm::*;

#[cfg(target_arch = "x86_64")]
mod x86;
#[cfg(target_arch = "x86_64")]
pub use x86::*;

/// The global assembler state `beam_load_prepare_emit` resolves a module's fragment calls
/// against (`bga` of beam_jit_main.cpp).
#[cfg(target_arch = "x86_64")]
pub type BeamJit = BeamAsm;
/// The global assembler state `beam_load_prepare_emit` resolves a module's fragment calls
/// against (`bga` of beam_jit_main.cpp).
#[cfg(target_arch = "aarch64")]
pub type BeamJit = arinsal_beamasm::beam_asm_global::BeamGlobalAssembler;
