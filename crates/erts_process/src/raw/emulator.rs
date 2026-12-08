//! erts functions that read `ErtsSchedulerData`, declared for the code below the VM.
//!
//! erts compiles these functions with erl_process.h and links them into the one beam.smp image
//! with their callers in erl_alloc_util.c, erl_bif_unique.c, erl_nif.c and friends. Here the
//! one concrete `ErtsSchedulerData` (erl_process.h) is defined in `arinsal_vm`, so these are
//! its functions, defined there under the same names and bound at link time, as the C
//! declarations in erl_process.h / erl_bif_unique.h are.
// Port of erts/emulator/beam/erl_process.h, erl_bif_unique.h and erl_alloc_util.c
// (declarations of erts_get_scheduler_id, erts_sched_local_random, erts_make_ref_in_array,
// erts_alloc_notify_delayed_dealloc, erts_alloc_ensure_handle_delayed_dealloc_call,
// setup_aux_work_timer, set_alloc_tag) and erl_time_sup.c (erts_get_monotonic_time), OTP-29.1.1.

use crate::SchedulerType;

// `safe`: a call's only precondition is that the definition has this signature, which the
// `const _` checks below and at each definition make the compiler enforce.
unsafe extern "Rust" {
    #[link_name = "erts_get_scheduler_id"]
    safe fn erts_get_scheduler_id_ffi() -> usize;
    #[link_name = "erts_current_scheduler_type"]
    safe fn current_scheduler_type_ffi() -> SchedulerType;
    #[link_name = "erts_sched_local_random"]
    safe fn erts_sched_local_random_ffi(additional_seed: u64) -> u32;
    #[link_name = "erts_make_ref_in_array"]
    safe fn erts_make_ref_in_array_ffi(ref_n: &mut [u32; 3]);
    #[link_name = "erts_unique_integer"]
    safe fn next_unique_integer_ffi(positive: bool) -> i128;
    #[link_name = "erts_alloc_notify_delayed_dealloc"]
    safe fn erts_alloc_notify_delayed_dealloc_ffi(ix: usize);
    #[link_name = "erts_alloc_ensure_handle_delayed_dealloc_call"]
    safe fn erts_alloc_ensure_handle_delayed_dealloc_call_ffi(ix: usize);
    #[link_name = "erts_setup_aux_work_timer"]
    safe fn erts_setup_aux_work_timer_ffi();
    #[link_name = "erts_get_monotonic_time_null"]
    safe fn erts_get_monotonic_time_null_ffi() -> i64;
    #[link_name = "erts_current_alloc_origin"]
    safe fn current_alloc_origin_ffi(code_atags: bool, default_id: u32) -> (u32, u64);
}

// Signatures of the declarations above. arinsal_vm checks each definition against the same
// alias, so a mismatch on either side fails the build instead of linking a wrong Rust ABI.
/// Signature of `erts_get_scheduler_id`.
pub type ErtsGetSchedulerIdFn = fn() -> usize;
/// Signature of `erts_current_scheduler_type`.
pub type ErtsCurrentSchedulerTypeFn = fn() -> SchedulerType;
/// Signature of `erts_sched_local_random`.
pub type ErtsSchedLocalRandomFn = fn(u64) -> u32;
/// Signature of `erts_make_ref_in_array`.
pub type ErtsMakeRefInArrayFn = fn(&mut [u32; 3]);
/// Signature of `erts_unique_integer`.
pub type ErtsUniqueIntegerFn = fn(bool) -> i128;
/// Signature of `erts_alloc_notify_delayed_dealloc`.
pub type ErtsAllocNotifyDelayedDeallocFn = fn(usize);
/// Signature of `erts_alloc_ensure_handle_delayed_dealloc_call`.
pub type ErtsAllocEnsureHandleDelayedDeallocCallFn = fn(usize);
/// Signature of `erts_setup_aux_work_timer`.
pub type ErtsSetupAuxWorkTimerFn = fn();
/// Signature of `erts_get_monotonic_time_null`.
pub type ErtsGetMonotonicTimeNullFn = fn() -> i64;
/// Signature of `erts_current_alloc_origin`.
pub type ErtsCurrentAllocOriginFn = fn(bool, u32) -> (u32, u64);

const _: ErtsGetSchedulerIdFn = erts_get_scheduler_id_ffi;
const _: ErtsCurrentSchedulerTypeFn = current_scheduler_type_ffi;
const _: ErtsSchedLocalRandomFn = erts_sched_local_random_ffi;
const _: ErtsMakeRefInArrayFn = erts_make_ref_in_array_ffi;
const _: ErtsUniqueIntegerFn = next_unique_integer_ffi;
const _: ErtsAllocNotifyDelayedDeallocFn = erts_alloc_notify_delayed_dealloc_ffi;
const _: ErtsAllocEnsureHandleDelayedDeallocCallFn =
    erts_alloc_ensure_handle_delayed_dealloc_call_ffi;
const _: ErtsSetupAuxWorkTimerFn = erts_setup_aux_work_timer_ffi;
const _: ErtsGetMonotonicTimeNullFn = erts_get_monotonic_time_null_ffi;
const _: ErtsCurrentAllocOriginFn = current_alloc_origin_ffi;

#[inline]
pub(crate) fn erts_get_scheduler_id() -> usize {
    erts_get_scheduler_id_ffi()
}

#[inline]
pub(crate) fn current_scheduler_type() -> SchedulerType {
    current_scheduler_type_ffi()
}

#[inline]
pub(crate) fn erts_sched_local_random(additional_seed: u64) -> u32 {
    erts_sched_local_random_ffi(additional_seed)
}

#[inline]
pub(crate) fn erts_make_ref_in_array(ref_n: &mut [u32; 3]) {
    erts_make_ref_in_array_ffi(ref_n)
}

#[inline]
pub(crate) fn next_unique_integer(positive: bool) -> i128 {
    next_unique_integer_ffi(positive)
}

#[inline]
pub(crate) fn erts_alloc_notify_delayed_dealloc(ix: usize) {
    erts_alloc_notify_delayed_dealloc_ffi(ix)
}

#[inline]
pub(crate) fn erts_alloc_ensure_handle_delayed_dealloc_call(ix: usize) {
    erts_alloc_ensure_handle_delayed_dealloc_call_ffi(ix)
}

#[inline]
pub(crate) fn erts_setup_aux_work_timer() {
    erts_setup_aux_work_timer_ffi()
}

#[inline]
pub(crate) fn current_alloc_origin(code_atags: bool, default_id: u32) -> (u32, u64) {
    current_alloc_origin_ffi(code_atags, default_id)
}

/// `erts_get_monotonic_time(NULL)`: Erlang monotonic time, refreshing the calling scheduler's
/// `last_monotonic_time` when the thread is a scheduler.
#[inline]
pub fn erts_get_monotonic_time() -> i64 {
    erts_get_monotonic_time_null_ffi()
}
