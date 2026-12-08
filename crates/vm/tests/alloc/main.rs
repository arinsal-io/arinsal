//! Tests of `arinsal_alloc` on the runtime of the one VM image.

// The erts functions the tested code calls are the VM's.
use arinsal_vm as _;

mod layer_bench;
mod registry;
