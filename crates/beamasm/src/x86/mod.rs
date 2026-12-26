//! Port of erts/emulator/beam/jit/x86/: the x86-64 BeamAsm assemblers (`BeamAssembler`,
//! `BeamGlobalAssembler`, `BeamModuleAssembler`), ABI and native entry/return, selected at
//! build time like erts selects jit/x86 versus jit/arm.

pub mod beam_asm;
pub mod beam_asm_global;
pub mod beam_asm_module;
#[cfg(test)]
#[allow(unsafe_code)]
mod codegen_tests;
pub mod hashmap_lookup;
pub mod instr_arith;
pub mod instr_bif;
pub mod instr_bs;
pub mod instr_call;
pub mod instr_common;
pub mod instr_float;
pub mod instr_fun;
pub mod instr_guard_bifs;
pub mod instr_map;
pub mod instr_msg;
pub mod instr_records;
pub mod instr_select;
pub mod instr_trace;
/// Test support: erts' own x86 code (`erl +JDdump true`) and GNU `as`, also for the
/// `arinsal_vm` tests that compare modules loaded through the real `load_code`.
#[cfg(any(test, feature = "jdump"))]
#[doc(hidden)]
pub mod jdump;
pub mod process_main;
#[allow(unsafe_code)]
mod raw;
pub mod rt;
pub mod tier2_bif;
pub mod tier2_bs;
pub mod tier2_core;
pub mod tier2_exit;
pub mod tier2_opaque;
pub mod tier2_region;
pub mod tier2_trap;
pub use beam_asm::*;
pub use beam_asm_module::BeamModuleAssembler;
