//! Tests of `arinsal_term` on the runtime of the one VM image.

// The erts functions the tested code calls are the VM's.
use arinsal_vm as _;

mod atom_hash_differential;
mod atom_intern_all;
mod atom_random;
mod binref_chain;
mod bytes_to_list;
mod compare_differential;
mod eq_shapes_perf;
mod gc;
mod hamt;
mod heap_factory;
#[path = "../common/interrupt.rs"]
mod interrupt;
mod literal_copy;
mod magic_bin_safe_api;
mod magic_ref_identity;
mod pid_order_local_external;
mod ptab_random;
mod record_canonical;
mod shared_copy;
mod term_core;
mod term_ops;
mod term_ops_perf;
mod unit_atom;
mod unit_bignum;
mod unit_bits_private_append_checked;
mod unit_erl_bits;
mod unit_erl_term;
mod unit_gc;
mod unit_global_literals;
mod unit_heap;
mod unit_index_table;
mod unit_literal;
mod unit_message;
mod unit_monitor_link;
mod unit_node_table;
mod unit_ops;
mod unit_ops_hashmap_cmp;
mod unit_process_lock;
mod unit_ptab;
mod unit_raw_bin_bytes_to_list_tests;
mod unit_raw_copy_ets_element_tests;
mod unit_raw_copy_flat_tuple_tests;
mod unit_raw_copy_shallow;
mod unit_raw_estack;
mod unit_raw_heap_frag;
mod unit_raw_magic_bin;
mod unit_raw_pstack;
mod unit_raw_word_stack_tests;
mod unit_stack;
mod unit_validate;
