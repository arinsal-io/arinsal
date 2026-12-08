//! Tests of `arinsal_term` on the runtime of the one VM image.

// The erts functions the tested code calls are the VM's.
use arinsal_vm as _;

mod atom_hash_differential;
mod atom_intern_all;
mod binref_chain;
mod bytes_to_list;
mod compare_differential;
mod eq_shapes_perf;
mod gc;
mod hamt;
mod heap_factory;
mod literal_copy;
mod magic_bin_safe_api;
mod pid_order_local_external;
mod record_canonical;
mod shared_copy;
mod term_core;
mod term_ops;
mod term_ops_perf;
