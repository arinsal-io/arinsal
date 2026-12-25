//! Tests of `arinsal_alloc` on the runtime of the one VM image.

// The erts functions the tested code calls are the VM's.
use arinsal_vm as _;

mod alc_test;
mod alloc_util;
mod alloc_util_carriers;
mod allocator;
mod ddq;
mod ethr;
mod ethread_raw;
mod hash;
mod instances;
#[path = "../common/interrupt.rs"]
mod interrupt;
mod layer_bench;
mod magic_ref;
mod mmap;
mod mseg;
mod registry;
mod sspa;
mod typed;
mod types;
