//! Port of erts/emulator/beam/erl_trace.c (system message dispatcher callbacks), OTP-29.1.1.

use arinsal_thr_progress::erts_cache_aligned;
use std::ffi::c_void;
use std::ptr;

use crate::trace::raw::StaticRwMtx;
use crate::{ErtsThrPrgrCallbacks, erts_thr_progress_register_managed_thread};

use super::SystemTraceGlobals;

#[path = "queue/raw.rs"]
mod queue;

pub(super) use queue::{SYS_MESSAGE_QUEUE, SysMessageQueue, erts_debug_foreach_sys_msg_in_q};

erts_cache_aligned! {
    /// `static erts_rwmtx_t sys_trace_rwmtx` and the globals it guards.
    // Port of erts/emulator/beam/erl_trace.c (sys_trace_rwmtx), OTP-29.1.1.
    static SYS_TRACE: StaticRwMtx<SystemTraceGlobals> = StaticRwMtx::new(SystemTraceGlobals {
        system_seq_tracer: crate::trace::ErtsTracer::nil(),
        system_profile: arinsal_term::Term::NIL,
    });
}

/// `erts_rwmtx_init_opt(&sys_trace_rwmtx, ...)`.
// Port of erl_trace.c (erts_init_trace), OTP-29.1.1.
pub(super) fn init_system_trace_lock() {
    // SAFETY: `erts_init_trace` calls this once, from `erl_init` before any thread can trace.
    unsafe { SYS_TRACE.init() };
}

pub(super) fn with_system_trace_read<R>(f: impl FnOnce(&SystemTraceGlobals) -> R) -> R {
    SYS_TRACE.with_read(f)
}

pub(super) fn with_system_trace_write<R>(f: impl FnOnce(&mut SystemTraceGlobals) -> R) -> R {
    SYS_TRACE.with_write(f)
}

// Port of erl_trace.c (sys_msg_dispatcher_func), OTP-29.1.1.
pub(super) fn register_dispatcher(
    smq: &'static SysMessageQueue,
) -> &'static crate::thr_progress::ErtsThrPrgrData {
    let callbacks = ErtsThrPrgrCallbacks {
        arg: ptr::from_ref(smq).cast_mut().cast(),
        wakeup: Some(sys_msg_dispatcher_wakeup),
        prepare_wait: Some(sys_msg_dispatcher_prep_wait),
        wait: Some(sys_msg_dispatcher_wait),
        finalize_wait: Some(sys_msg_dispatcher_fin_wait),
    };
    // SAFETY: The process has one dispatcher and the queue has a static lifetime. Managed
    // threads wait for registration before running work that can wake the dispatcher.
    unsafe { erts_thr_progress_register_managed_thread(None, callbacks, false, false) }
}

// Port of erl_trace.c (sys_msg_dispatcher_wakeup), OTP-29.1.1.
unsafe fn sys_msg_dispatcher_wakeup(arg: *mut c_void) {
    // SAFETY: The registration supplies the process-wide system message queue.
    let smq = unsafe { &*arg.cast::<SysMessageQueue>() };
    let mut state = smq.lock();
    state.set_waiting(false);
    state.signal();
}

// Port of erl_trace.c (sys_msg_dispatcher_prep_wait), OTP-29.1.1.
unsafe fn sys_msg_dispatcher_prep_wait(arg: *mut c_void) {
    // SAFETY: The registration supplies the process-wide system message queue.
    let smq = unsafe { &*arg.cast::<SysMessageQueue>() };
    smq.lock().set_waiting(true);
}

// Port of erl_trace.c (sys_msg_dispatcher_wait), OTP-29.1.1.
unsafe fn sys_msg_dispatcher_wait(arg: *mut c_void) {
    // SAFETY: The registration supplies the process-wide system message queue.
    let smq = unsafe { &*arg.cast::<SysMessageQueue>() };
    let mut state = smq.lock();
    while state.waiting() {
        state.wait();
    }
}

// Port of erl_trace.c (sys_msg_dispatcher_fin_wait), OTP-29.1.1.
unsafe fn sys_msg_dispatcher_fin_wait(arg: *mut c_void) {
    // SAFETY: The registration supplies the process-wide system message queue.
    let smq = unsafe { &*arg.cast::<SysMessageQueue>() };
    smq.lock().set_waiting(false);
}
