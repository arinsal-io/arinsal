#[allow(dead_code)]
#[path = "../common/mod.rs"]
mod common;

#[cfg(target_arch = "aarch64")]
mod arm_codegen;
#[cfg(target_arch = "aarch64")]
mod asm_corpus;
#[cfg(target_arch = "x86_64")]
#[path = "asm_corpus_x86.rs"]
mod asm_corpus;
#[cfg(target_arch = "aarch64")]
mod beamasm_catch_table;
#[cfg(target_arch = "aarch64")]
mod beamasm_ctrl;
mod beamasm_kernels;
#[cfg(target_arch = "aarch64")]
mod beamjit_native;
mod boxed_compare;
mod jit_apply;
mod jit_bs_match_heap;
mod jit_catch;
mod jit_const_arith;
mod jit_gc_header;
#[cfg(target_arch = "aarch64")]
mod jit_register_roots;
mod jit_spawn;
mod jit_trap_args;
mod jit_update_record;
mod jit_xmem;
mod listing;
mod load_code_bench;
mod map_ownership_marks;
mod native_abi;
mod native_coverage_differential;
mod native_regress;
mod native_sig_fetch;
mod perf_map;
mod records_jit;
mod shift_reductions;
mod transform;
#[cfg(target_arch = "x86_64")]
mod x86_codegen;
#[cfg(target_arch = "x86_64")]
mod x86_codegen_load;
#[cfg(target_arch = "x86_64")]
mod x86_load_spans;
#[cfg(target_arch = "x86_64")]
mod x86_module_dump;
mod xreg_yield;
