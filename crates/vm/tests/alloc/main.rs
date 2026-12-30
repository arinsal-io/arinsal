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
mod mseg_at_once;
#[cfg(target_os = "linux")]
mod os_faults;
mod registry;
mod sspa;
mod typed;
mod types;

/// The bytes of a block or segment that the calling test holds.
fn bytes_in_use(address: usize, size: usize) -> &'static mut [u8] {
    // SAFETY: the test got these bytes from an allocator, has not given them back, and looks at
    // them in one place at a time.
    unsafe { std::slice::from_raw_parts_mut(address as *mut u8, size) }
}
