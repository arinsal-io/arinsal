//! Beyond erts: the compile side of the optimizing JIT tier (tier-2). For a hot function of a
//! loaded module instance it builds the function image (the loader's front half replayed over the
//! module's beam binary), the IR of `arinsal_opt_ir`, runs the passes and generates a region
//! through the baseline assembler and emitters; `arinsal_tier2_rt` holds what the VM and the
//! generated code reach at run time.
// Anchors: erts/emulator/beam/jit/beam_jit_main.cpp (beamasm_emit_call_nif: an assembler
// without a module load) and erts/emulator/beam/beam_load.c (load_code), OTP-29.1.1.

#![forbid(unsafe_code)]

pub mod build;
pub mod codegen;
pub mod cons_loop;
pub mod emit;
pub mod facts;
pub mod image;
pub mod install_rule;
#[cfg(test)]
mod ir_exec;
pub(crate) mod liveness;
pub mod regalloc;
pub mod self_loop;
