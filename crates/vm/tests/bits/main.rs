//! Tests of `arinsal_bits` on the runtime of the one VM image.

// The erts functions the tested code calls are the VM's.
use arinsal_vm as _;

mod unaligned_append_regression;
