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
mod float_segments;
mod jit_apply;
mod jit_bs_match_heap;
mod jit_catch;
mod jit_const_arith;
mod jit_gc_header;
#[cfg(target_arch = "aarch64")]
mod jit_register_roots;
mod jit_slot_pairs;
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
#[cfg(target_os = "linux")]
mod perf_dump;
mod perf_map;
mod records_jit;
mod region_stacktrace;
mod shift_reductions;
mod tier2_arith;
mod tier2_bif;
mod tier2_bs;
mod tier2_bs_create;
mod tier2_cons_loop;
mod tier2_core;
mod tier2_diff;
mod tier2_elixir;
mod tier2_equal_words;
mod tier2_erl;
mod tier2_far_branch;
mod tier2_frame_init;
mod tier2_fuzz;
mod tier2_heap;
mod tier2_image;
mod tier2_install;
mod tier2_install_race;
mod tier2_int_range;
mod tier2_invalidation;
mod tier2_light_bif;
mod tier2_lists;
mod tier2_loop;
mod tier2_operands;
mod tier2_pc_resolve;
mod tier2_proof;
mod tier2_regfile;
mod tier2_region;
mod tier2_registers;
mod tier2_report_reload;
mod tier2_resume;
mod tier2_same_target;
mod tier2_storm;
mod tier2_trace;
mod tier2_type_ranges;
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
