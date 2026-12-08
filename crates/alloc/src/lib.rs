#![deny(unsafe_code)]

pub mod alloc_util;
pub mod allocator;
pub mod cpuinfo;
#[allow(unsafe_code)]
pub(crate) mod ddq;
pub mod ethr;
/// Ethread mutexes and their erts wrappers.
pub mod ethread;
pub mod hash;
pub mod instances;
pub mod magic_ref;
pub mod mmap;
pub mod mseg;
#[allow(unsafe_code)]
pub mod raw;
#[allow(unsafe_code)]
pub mod sspa;
#[cfg(test)]
mod test_progress;
// Unit tests link without the VM.
#[cfg(test)]
arinsal_erts_process::vm_less_scheduler_symbols!();
pub mod typed;
pub mod types;

pub use alloc_util::{
    ALLOCATOR_COUNT, AM_SYSTEM_ATOM_INDEX, AlcuAtag, BLOCKSCAN_REDUCTIONS, BlockscanOp,
    CarrierInfoNode, erts_alcu_enable_code_atags,
};
pub use arinsal_erts_process::erts_alloc_notify_delayed_dealloc as notify_owner;
pub use ddq::DdStatus;
pub use instances::{
    ErtsThrAllocData, RegisterError, ThreadKind, erts_alloc_handle_delayed_dealloc,
    erts_alloc_register_delayed_dealloc_handler_thread, erts_alloc_register_scheduler,
    register_delayed_dealloc_handler_thread, register_thread, thread_alloc_ix,
};
pub use raw::{ErtsAllocatorInfo, SysAllocStat, apply_default_sys_alloc_opts, sys_alloc_stat};
pub use typed::ALLOCATOR_NAMES;
