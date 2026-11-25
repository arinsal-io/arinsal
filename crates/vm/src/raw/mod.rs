//! Raw-memory access of the vm crate: the one place where code reached from JIT-generated
//! native code touches addresses it was handed as integers or pointers.

pub(crate) mod beam_common_ffi;
pub(crate) mod bif_regs;
pub(crate) mod dirty_shadow;
pub(crate) mod erl_bits;
#[cfg(test)]
mod erl_bits_tests;
pub(crate) mod erl_process_ffi;
pub(crate) mod ets;
pub(crate) mod gc_ffi;
pub(crate) mod jit_ffi;
pub(crate) mod line_breakpoint;
pub(crate) mod nfunc_schedule;
pub(crate) mod runtime_ffi;
pub(crate) mod spawn_drv_async;
pub(crate) mod stacktrace;
pub(crate) mod tmp;
