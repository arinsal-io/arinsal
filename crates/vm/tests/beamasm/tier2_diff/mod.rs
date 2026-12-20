//! Differential tests of everything a tier-2 region must keep identical to erts: term tests,
//! arithmetic, preemption, hot code loading, tracing, garbage collection, exceptions and deep
//! recursion.
//!
//! Each case runs `fixtures/tier2/<module>.erl` in a one-shot `erl` and a one-shot `arinsal`
//! and compares the results as external term bytes. On Arinsal `tier2_sync` first makes every
//! function of the fixture hot, and the compiler thread installs the regions the install rule
//! admits: each case asserts that exact list.

mod harness;

use harness::diff;

/// The functions of each fixture the compiler thread installs a region for, in
/// `module_info(functions)` order.
/// The rule weighs each backend's own instructions: on aarch64 one of `guards_l/2`'s hot paths
/// adds more than it removes.
const TERMS: &[&str] = &[
    "tests_l/2",
    #[cfg(target_arch = "x86_64")]
    "guards_l/2",
    "clauses_l/2",
    "sel_atom/2",
    "sel_dense/2",
    "sel_sparse/2",
    "sel_big/2",
    "sel_arity/2",
    "sel_tag/2",
    "cmp_l/2",
    "cmp_const_l/2",
    "-compare/0-lbc$^3/2-3-/2",
    "-compare/0-lbc$^2/2-2-/2",
];

const ARITH: &[&str] = &[
    "l_add/2",
    "l_sub/2",
    "l_mul/2",
    "l_div/2",
    "l_rem/2",
    "l_band/2",
    "l_bor/2",
    "l_bxor/2",
    "l_bsl/2",
    "l_bsr/2",
    "u_neg/2",
    "u_plus/2",
    "u_bnot/2",
    "u_abs/2",
    "u_trunc/2",
    "u_round/2",
    "u_ceil/2",
    "u_floor/2",
    "u_float/2",
    "u_inc/2",
    "u_dec/2",
    "u_dbl/2",
    "count/3",
    "count_down/3",
    "grow/2",
    "fail_at/3",
];

const YIELD: &[&str] = &["count/1", "walk/3", "body/1", "spin/1", "sum_to/2"];

/// `t2_reload` itself runs in no region; its `load/1` asserts that each version of the reloaded
/// module installs exactly `spin/2`.
const RELOAD: &[&str] = &[];

/// On aarch64 `norm/2`'s list comprehension, a loop that builds a list, removes 3 instructions
/// per element; on x86-64 its path removes none.
const TRACE: &[&str] = &[
    "spin/2",
    "work/2",
    "body/1",
    #[cfg(target_arch = "aarch64")]
    "-norm/2-lc$^0/1-0-/2",
];

const GC: &[&str] = &[
    "cons_forever/1",
    "tuple_forever/2",
    "deep/1",
    "bin_forever/2",
    "churn/4",
    "verify/3",
    "x_regs/9",
    "y_regs/2",
    "grow_binary/2",
    "update_record/2",
];

const EXC: &[&str] = &[
    "a_throw/2",
    "b_throw/2",
    "a_error/2",
    "b_error/2",
    "a_exit/2",
    "b_exit/2",
    "a_badmatch/2",
    "b_badmatch/2",
    "a_case_clause/2",
    "b_case_clause/2",
    "a_if_clause/2",
    "b_if_clause/2",
    "a_badarg/2",
    "b_badarg/2",
    "a_badarith/2",
    "b_badarith/2",
    "a_undef/2",
    "b_undef/2",
    "a_badfun/2",
    "b_badfun/2",
    "a_badarity/2",
    "b_badarity/2",
    "a_badkey/2",
    "b_badkey/2",
    "a_badmap/2",
    "b_badmap/2",
    "a_function_clause/2",
    "b_function_clause/2",
    "-frames/1-lc$^1/1-1-/1",
];

const RECUR: &[&str] = &[
    "down/1",
    "count/2",
    "sum/2",
    "measure/2",
    "frames/1",
    "with_heap/1",
    "pairs/2",
    "build/2",
    "map/1",
    "filter/1",
    "nested/2",
    "zip/2",
    "throw_at/1",
    "fail_at/1",
    "park/2",
];

#[test]
fn terms_type_tests_and_guard_bifs() {
    diff("t2_terms", "types", TERMS);
}

#[test]
fn terms_select() {
    diff("t2_terms", "select", TERMS);
}

#[test]
fn terms_comparisons() {
    diff("t2_terms", "compare", TERMS);
}

#[test]
fn arith_binary_ops_at_overflow_edges() {
    diff("t2_arith", "binary_ops", ARITH);
}

#[test]
fn arith_unary_ops_at_overflow_edges() {
    diff("t2_arith", "unary_ops", ARITH);
}

#[test]
fn arith_exception_stack_traces() {
    diff("t2_arith", "traces", ARITH);
}

#[test]
fn arith_loops_across_small_boundary() {
    diff("t2_arith", "loops", ARITH);
}

#[test]
fn yield_loops_observed_mid_run() {
    diff("t2_yield", "observe", YIELD);
}

#[test]
fn yield_loop_reductions() {
    diff("t2_yield", "reductions", YIELD);
}

#[test]
fn reload_under_running_loops() {
    diff("t2_reload", "reload", RELOAD);
}

#[test]
fn reload_soft_purge() {
    diff("t2_reload", "soft_purge", RELOAD);
}

#[test]
fn reload_hard_purge() {
    diff("t2_reload", "hard_purge", RELOAD);
}

#[test]
fn reload_repeatedly() {
    diff("t2_reload", "many", RELOAD);
}

#[test]
fn trace_call_count() {
    diff("t2_trace", "call_count", TRACE);
}

#[test]
fn trace_call_time() {
    diff("t2_trace", "call_time", TRACE);
}

#[test]
fn trace_return_trace() {
    diff("t2_trace", "return_trace", TRACE);
}

#[test]
fn trace_match_specs() {
    diff("t2_trace", "call_trace", TRACE);
}

#[test]
fn trace_patterns_toggled_under_loops() {
    diff("t2_trace", "toggle", TRACE);
}

#[test]
fn trace_return_trace_toggled_under_a_loop() {
    diff("t2_trace", "toggle_return_trace", TRACE);
}

#[test]
fn gc_max_heap_size_kill_mid_loop() {
    diff("t2_gc", "max_heap", GC);
}

#[test]
fn gc_forced_by_another_process() {
    diff("t2_gc", "forced", GC);
}

#[test]
fn gc_live_registers() {
    diff("t2_gc", "registers", GC);
}

#[test]
fn exceptions_from_depth() {
    diff("t2_exc", "depth", EXC);
}

#[test]
fn exceptions_through_nested_try_catch() {
    diff("t2_exc", "nested", EXC);
}

#[test]
fn exceptions_raise_3() {
    diff("t2_exc", "raise", EXC);
}

#[test]
fn exceptions_in_a_loop() {
    diff("t2_exc", "loop", EXC);
}

#[test]
fn recursion_body_million_deep() {
    diff("t2_recur", "body", RECUR);
}

#[test]
fn recursion_deep_cons_building() {
    diff("t2_recur", "cons", RECUR);
}

#[test]
fn recursion_unwind_and_stack_trace() {
    diff("t2_recur", "unwind", RECUR);
}
