#![deny(unsafe_code)]

pub mod alloc_util;
pub mod allocator;
pub mod cpuinfo;
#[allow(unsafe_code)]
pub(crate) mod ddq;
pub mod ethr;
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
pub mod typed;
pub mod types;

pub use ddq::DdStatus;
pub use instances::{
    RegisterError, ThreadKind, notify_owner, register_delayed_dealloc_handler_thread,
    register_thread, set_aux_work_timeout_fn, set_owner_notifier, thread_alloc_ix,
};
pub use raw::{SysAllocStat, apply_default_sys_alloc_opts, sys_alloc_stat};
