//! The entry points of erl_process.c with their C signatures that generated code calls: the
//! scheduler call of process_main and the process exit of its `normal_exit`, `continue_exit`
//! and `handle_error` code.
// Port of erts/emulator/beam/erl_process.c (erts_schedule, erts_do_exit_process,
// erts_continue_exit_process), OTP-29.1.1.

use arinsal_beamasm::ProcessHeader;
use std::sync::atomic::AtomicU64;

/// `Process *erts_schedule(ErtsSchedulerData *esdp, Process *p, int calls)`: schedule out `p`
/// (its slice used `calls` reductions; NULL in the first call) and return the next process to
/// run, its main lock held. process_main passes `esdp = NULL` (a normal scheduler). Returns
/// NULL only when the scheduler is stopped.
// Port of erts/emulator/beam/erl_process.c:9607 (erts_schedule), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_schedule(
    esdp: *mut core::ffi::c_void,
    p: *mut ProcessHeader,
    calls: i32,
) -> *mut ProcessHeader {
    // jit/x86/process_main.cpp (schedule_next: `mov_imm(ARG1, 0)`): the generated loop runs on
    // normal schedulers only; dirty schedulers run erts_dirty_process_main.
    assert!(
        esdp.is_null(),
        "erts_schedule: process_main passes esdp = NULL"
    );
    // ProcessHeader is the first repr(C) field of the VM Process: the two addresses are one.
    arinsal_sched::erts_schedule_c_abi::<crate::proc_create::Process>(p.cast(), calls).cast()
}

/// `void *erts_psd_get(Process *p, int ix)`: the process-specific pointer at `ix`, or null.
// Port of erts/emulator/beam/erl_process.h:2307-2325 (`erts_psd_get`), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_psd_get(p: *mut ProcessHeader, ix: i32) -> *mut core::ffi::c_void {
    let Some(process) = crate::native_hooks::process_from_header(p) else {
        return core::ptr::null_mut();
    };
    debug_assert!(
        ix >= 0 && (ix as usize) < crate::proc_create::raw::ERTS_PSD_SIZE,
        "erts_psd_get: ix is ERTS_PSD_*"
    );
    crate::proc_create::raw::erts_psd_get_ptr(&process.psd, ix as usize)
}

/// `int arinsal_slice_step(Process *c_p)`: the Rust slice of the running `c_p` after its
/// schedule-in (`arinsal_sched::erts_slice_step_c_abi`); nonzero when process_main jumps to
/// `c_p->i`, zero when the slice ended in Rust and process_main schedules `c_p` out.
// Deviation (Step D of the generated_process_main plan, see crates/beamasm/src/x86/
// process_main.rs): erts process_main has no such call.
#[cfg(target_arch = "x86_64")]
#[unsafe(no_mangle)]
pub extern "C" fn arinsal_slice_step(c_p: *mut ProcessHeader) -> i32 {
    i32::from(arinsal_sched::erts_slice_step_c_abi::<
        crate::proc_create::Process,
    >(c_p.cast()))
}

/// `void erts_do_exit_process(Process *p, Eterm reason)`: terminate `c_p` with `reason`. On
/// return the process is FREE in `p->state`, or its exit yielded with `p->u.terminate` set;
/// process_main goes to `do_schedule` either way.
// Port of erts/emulator/beam/erl_process.c:14171 (erts_do_exit_process), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_do_exit_process(c_p: *mut ProcessHeader, reason: u64) {
    let process = crate::native_hooks::process_from_header(c_p)
        .expect("erts_do_exit_process: c_p is the running process");
    let reason = crate::native_hooks::from_raw(reason);
    arinsal_sched::erts_proc_sched_data(process, |process, esdp| {
        arinsal_sched::RunCtx::with_current(esdp, |ctx| {
            process.erts_do_exit_process(&mut crate::Vm {}, ctx, reason)
        })
    })
    .flatten()
    .expect("erts_do_exit_process: called from the process's native slice");
}

/// `void erts_continue_exit_process(Process *p)`: resume the exit yielded into
/// `p->u.terminate`.
// Port of erts/emulator/beam/erl_process.c:14270 (erts_continue_exit_process), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_continue_exit_process(c_p: *mut ProcessHeader) {
    let process = crate::native_hooks::process_from_header(c_p)
        .expect("erts_continue_exit_process: c_p is the running process");
    arinsal_sched::erts_proc_sched_data(process, |process, esdp| {
        arinsal_sched::RunCtx::with_current(esdp, |ctx| {
            process.erts_continue_exit_process(&mut crate::Vm {}, ctx)
        })
    })
    .flatten()
    .expect("erts_continue_exit_process: called from the process's native slice");
}

/// `Uint64 erts_timestamp_millis(void)`, called by the generated `schedule_next` to take the
/// long_schedule `start_time`.
// Port of erts/emulator/beam/utils.c:3372 (erts_timestamp_millis), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_timestamp_millis() -> u64 {
    crate::natives::erts_debug::erts_timestamp_millis()
}

/// `void check_monitor_long_schedule(Process *c_p, Uint64 start_time, ErtsCodePtr
/// start_time_i)`, called by the generated `schedule_next` before `erts_schedule` when the
/// slice took a `start_time`.
// Port of erts/emulator/beam/beam_common.c:347 (check_monitor_long_schedule), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn check_monitor_long_schedule(
    c_p: *mut ProcessHeader,
    start_time: u64,
    start_time_i: usize,
) {
    let process = crate::native_hooks::process_from_header(c_p)
        .expect("check_monitor_long_schedule: c_p is the process scheduled out");
    let i = process.native_header().i as usize;
    crate::natives::erts_debug::check_monitor_long_schedule(process, start_time, start_time_i, i);
}

/// `Uint erts_system_monitor_long_schedule`: the lowest `long_schedule` limit (ms) of the
/// system monitor sessions, 0 when none monitors it. The generated `schedule_next` reads it
/// by address to decide whether to take `start_time`.
// Port of erts/emulator/beam/erl_process.c:433 (erts_system_monitor_long_schedule),
// OTP-29.1.1.
#[allow(non_upper_case_globals)]
#[unsafe(no_mangle)]
pub static erts_system_monitor_long_schedule: AtomicU64 = AtomicU64::new(0);
