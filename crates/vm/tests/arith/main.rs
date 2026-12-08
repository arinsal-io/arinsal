//! Tests of `arinsal_arith` on the runtime of the one VM image.

// The erts functions the tested code calls are the VM's.
use arinsal_vm as _;

#[allow(dead_code)]
mod common;

mod big_c_port_fixtures;
mod bignum_mul_differential;
mod differential;
mod edges;
mod printf_term_diff;
mod printf_term_units;
mod reduction_charge;
