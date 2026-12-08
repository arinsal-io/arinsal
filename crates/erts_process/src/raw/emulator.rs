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

unsafe extern "Rust" {
    #[link_name = "erts_get_scheduler_id"]
    fn erts_get_scheduler_id_ffi() -> usize;
    #[link_name = "erts_current_scheduler_type"]
    fn current_scheduler_type_ffi() -> SchedulerType;
    #[link_name = "erts_sched_local_random"]
    fn erts_sched_local_random_ffi(additional_seed: u64) -> u32;
    #[link_name = "erts_make_ref_in_array"]
    fn erts_make_ref_in_array_ffi(ref_n: &mut [u32; 3]);
    #[link_name = "erts_unique_integer"]
    fn next_unique_integer_ffi(positive: bool) -> i128;
    #[link_name = "erts_alloc_notify_delayed_dealloc"]
    fn erts_alloc_notify_delayed_dealloc_ffi(ix: usize);
    #[link_name = "erts_alloc_ensure_handle_delayed_dealloc_call"]
    fn erts_alloc_ensure_handle_delayed_dealloc_call_ffi(ix: usize);
    #[link_name = "erts_setup_aux_work_timer"]
    fn erts_setup_aux_work_timer_ffi();
    #[link_name = "erts_get_monotonic_time_null"]
    fn erts_get_monotonic_time_null_ffi() -> i64;
    #[link_name = "erts_current_alloc_origin"]
    fn current_alloc_origin_ffi(code_atags: bool, default_id: u32) -> (u32, u64);
}

#[inline]
pub(crate) fn erts_get_scheduler_id() -> usize {
    // SAFETY: arinsal_vm defines the symbol with this Rust signature.
    unsafe { erts_get_scheduler_id_ffi() }
}

#[inline]
pub(crate) fn current_scheduler_type() -> SchedulerType {
    // SAFETY: arinsal_vm defines the symbol with this Rust signature.
    unsafe { current_scheduler_type_ffi() }
}

#[inline]
pub(crate) fn erts_sched_local_random(additional_seed: u64) -> u32 {
    // SAFETY: arinsal_vm defines the symbol with this Rust signature.
    unsafe { erts_sched_local_random_ffi(additional_seed) }
}

#[inline]
pub(crate) fn erts_make_ref_in_array(ref_n: &mut [u32; 3]) {
    // SAFETY: arinsal_vm defines the symbol with this Rust signature.
    unsafe { erts_make_ref_in_array_ffi(ref_n) }
}

#[inline]
pub(crate) fn next_unique_integer(positive: bool) -> i128 {
    // SAFETY: arinsal_vm defines the symbol with this Rust signature.
    unsafe { next_unique_integer_ffi(positive) }
}

#[inline]
pub(crate) fn erts_alloc_notify_delayed_dealloc(ix: usize) {
    // SAFETY: arinsal_vm defines the symbol with this Rust signature.
    unsafe { erts_alloc_notify_delayed_dealloc_ffi(ix) }
}

#[inline]
pub(crate) fn erts_alloc_ensure_handle_delayed_dealloc_call(ix: usize) {
    // SAFETY: arinsal_vm defines the symbol with this Rust signature.
    unsafe { erts_alloc_ensure_handle_delayed_dealloc_call_ffi(ix) }
}

#[inline]
pub(crate) fn erts_setup_aux_work_timer() {
    // SAFETY: arinsal_vm defines the symbol with this Rust signature.
    unsafe { erts_setup_aux_work_timer_ffi() }
}

#[inline]
pub(crate) fn current_alloc_origin(code_atags: bool, default_id: u32) -> (u32, u64) {
    // SAFETY: arinsal_vm defines the symbol with this Rust signature.
    unsafe { current_alloc_origin_ffi(code_atags, default_id) }
}

/// `erts_get_monotonic_time(NULL)`: Erlang monotonic time, refreshing the calling scheduler's
/// `last_monotonic_time` when the thread is a scheduler.
#[inline]
pub fn erts_get_monotonic_time() -> i64 {
    // SAFETY: arinsal_vm defines the symbol with this Rust signature.
    unsafe { erts_get_monotonic_time_null_ffi() }
}

/// Defines, in a test binary that links the crates below the VM without `arinsal_vm`, the
/// symbols declared above as each erts function behaves on a thread without scheduler data
/// (`erts_get_scheduler_data() == NULL`), which every thread of such a binary is. Invoke once
/// at the root of the binary.
#[macro_export]
macro_rules! vm_less_scheduler_symbols {
    () => {
        const _: () = {
            #[unsafe(no_mangle)]
            extern "Rust" fn erts_get_scheduler_id() -> usize {
                0
            }

            #[unsafe(no_mangle)]
            extern "Rust" fn erts_current_scheduler_type() -> $crate::SchedulerType {
                $crate::SchedulerType::Normal
            }

            #[unsafe(no_mangle)]
            extern "Rust" fn erts_sched_local_random(additional_seed: u64) -> u32 {
                $crate::sched_random::erts_sched_local_random_no_scheduler(additional_seed)
            }

            #[unsafe(no_mangle)]
            extern "Rust" fn erts_make_ref_in_array(ref_n: &mut [u32; 3]) {
                $crate::unique::global_make_ref_in_array(0, ref_n);
            }

            #[unsafe(no_mangle)]
            extern "Rust" fn erts_unique_integer(positive: bool) -> i128 {
                $crate::unique::global_unique_integer(positive)
            }

            #[unsafe(no_mangle)]
            extern "Rust" fn erts_alloc_notify_delayed_dealloc(ix: usize) {
                $crate::ssi::set_aux_work_flags_wakeup_relb(
                    &$crate::ssi::aligned_sched_sleep_info()[ix],
                    $crate::ERTS_SSI_AUX_WORK_DD,
                );
            }

            #[unsafe(no_mangle)]
            extern "Rust" fn erts_alloc_ensure_handle_delayed_dealloc_call(ix: usize) {
                $crate::ssi::set_aux_work_flags_wakeup_nob(
                    &$crate::ssi::aligned_sched_sleep_info()[ix],
                    $crate::ERTS_SSI_AUX_WORK_DD,
                );
            }

            #[unsafe(no_mangle)]
            extern "Rust" fn erts_setup_aux_work_timer() {
                $crate::ssi::set_aux_work_flags_wakeup_nob(
                    &$crate::ssi::aligned_sched_sleep_info()[1],
                    $crate::aux_work_tmo::ERTS_SSI_AUX_WORK_SET_TMO,
                );
            }

            #[unsafe(no_mangle)]
            extern "Rust" fn erts_current_alloc_origin(
                _code_atags: bool,
                default_id: u32,
            ) -> (u32, u64) {
                (default_id, 0)
            }

            // No `time_sup` exists without the VM: erl_poll's timed waits read the OS monotonic
            // clock that `erts_get_monotonic_time` corrects.
            #[unsafe(no_mangle)]
            extern "Rust" fn erts_get_monotonic_time_null() -> i64 {
                $crate::raw::sys_time::erts_os_monotonic_time()
            }
        };
    };
}

#[cfg(test)]
crate::vm_less_scheduler_symbols!();
