//! Beyond erts: tier-2 guards, comparisons, selects and phis, and the stdlib loops whose regions
//! the install rule admits, against erl 29.1.1.
//!
//! Every kernel of `fixtures/tier2/tier2_core.erl` runs inlined in a self tail-call loop of its
//! own, installed by the compiler thread, on every term kind one term per run (each failing
//! guard leaves the region with its exception) and in long runs over the terms that pass (the
//! region yields at its loop head many times). The stdlib entries of
//! `fixtures/tier2/tier2_core_stdlib.erl` run on arguments of every term kind and on valid long
//! inputs. Values and exceptions with stack traces are compared, along with deterministic
//! reduction counts (fewer allowed).

const KERNELS: &str = include_str!("../fixtures/tier2/tier2_core.erl");
const KERNELS_RUN: &str = include_str!("../fixtures/tier2/tier2_core_run.erl");
const STDLIB_RUN: &str = include_str!("../fixtures/tier2/tier2_core_stdlib.erl");
const CALL: &str = include_str!("../fixtures/tier2/tier2_call.erl");

/// The loops of `tier2_core` the compiler thread installs, in `module_info(functions)` order.
const KERNEL_LOOPS: &[&str] = &[
    "tier2_core:self_loop_swap/2",
    "tier2_core:hop/2",
    "tier2_core:ext_hop/2",
    "tier2_core:l_t_int/2",
    "tier2_core:l_t_float/2",
    "tier2_core:l_t_number/2",
    "tier2_core:l_t_atom/2",
    "tier2_core:l_t_bool/2",
    "tier2_core:l_t_pid/2",
    "tier2_core:l_t_ref/2",
    "tier2_core:l_t_nil/2",
    "tier2_core:l_t_bin/2",
    "tier2_core:l_t_bitstr/2",
    "tier2_core:l_t_list/2",
    "tier2_core:l_t_cons/2",
    "tier2_core:l_t_tuple/2",
    "tier2_core:l_t_tuple2/2",
    "tier2_core:l_t_tagged/2",
    "tier2_core:l_t_map/2",
    "tier2_core:l_t_fun1/2",
    "tier2_core:l_t_fun2_const/2",
    "tier2_core:l_t_range/2",
    "tier2_core:l_t_int_ge/2",
    "tier2_core:l_sel_atoms_lin/2",
    "tier2_core:l_sel_twoway/2",
    "tier2_core:l_sel_ints_bin/2",
    "tier2_core:l_sel_jump_table/2",
    "tier2_core:l_sel_arity/2",
    "tier2_core:l_t_fun2_dyn/2",
    "tier2_core:l_cmp_eq_exact/2",
    "tier2_core:l_cmp_ne_exact/2",
    "tier2_core:l_cmp_eq/2",
    "tier2_core:l_cmp_ne/2",
    "tier2_core:l_cmp_lt/2",
    "tier2_core:l_cmp_ge/2",
    "tier2_core:l_nested_classify/2",
    "tier2_core:l_nested_redundant/2",
    "tier2_core:l_phi_diamond/2",
    "tier2_core:l_guard_chain_exit/2",
];

/// Every guard kernel equals erl on every term kind, with its loop's region installed.
#[test]
fn tier2_core_guard_kernels_match_erl() {
    crate::tier2_erl::Tier2Diff {
        sources: &[
            ("tier2_core", KERNELS),
            ("tier2_core_run", KERNELS_RUN),
            ("tier2_call", CALL),
        ],
        flags: &[],
        hot: "[tier2_core]",
        expr: "tier2_core_run:run()",
    }
    .assert_matches_erl(KERNEL_LOOPS);
}

/// The stdlib entries of `tier2_core_stdlib` equal erl on every argument, with the regions the
/// install rule admits for them installed.
#[test]
fn tier2_core_stdlib_loops_match_erl() {
    crate::tier2_erl::Tier2Diff {
        sources: &[("tier2_core_stdlib", STDLIB_RUN), ("tier2_call", CALL)],
        flags: &[],
        hot: "[{lists, nth, 2}, {lists, nthtail, 2}, {lists, prefix, 2}, {lists, last, 1}, \
              {lists, duplicate, 2}, {lists, min, 1}, {lists, max, 1}, {lists, sublist, 2}, \
              {lists, delete, 2}, {lists, unzip, 1}, {lists, sum, 1}, {lists, seq, 2}, \
              {orddict, is_key, 2}, {orddict, find, 2}, {orddict, erase, 2}, \
              {ordsets, is_element, 2}, {ordsets, is_subset, 2}, {ordsets, intersection, 2}, \
              {ordsets, subtract, 2}, {ordsets, is_disjoint, 2}, \
              {string, chr, 2}, {string, rchr, 2}, {string, chars, 2}]",
        expr: "tier2_core_stdlib:run()",
    }
    .assert_matches_erl(&[
        "lists:prefix/2",
        "lists:delete/2",
        "orddict:is_key/2",
        "orddict:find/2",
        "orddict:erase/2",
        "ordsets:is_element/2",
        "ordsets:is_subset/2",
        "ordsets:intersection/2",
        "ordsets:subtract/2",
        "ordsets:is_disjoint/2",
    ]);
}
