//! Port of erts/emulator/beam/erl_trace.c (system message dispatcher callbacks), OTP-29.1.1.

use std::ffi::c_void;
use std::ptr;

use arinsal_sched::{ErtsThrPrgrCallbacks, erts_thr_progress_register_managed_thread};

use super::SysMessageQueue;

// Port of erl_trace.c (sys_msg_dispatcher_func), OTP-29.1.1.
pub(super) fn register_dispatcher(smq: &'static SysMessageQueue) {
    let callbacks = ErtsThrPrgrCallbacks {
        arg: ptr::from_ref(smq).cast_mut().cast(),
        wakeup: Some(sys_msg_dispatcher_wakeup),
        prepare_wait: Some(sys_msg_dispatcher_prep_wait),
        wait: Some(sys_msg_dispatcher_wait),
        finalize_wait: Some(sys_msg_dispatcher_fin_wait),
    };
    // SAFETY: The process has one dispatcher and the queue has a static lifetime. Managed
    // threads wait for registration before running work that can wake the dispatcher.
    unsafe { erts_thr_progress_register_managed_thread(callbacks, false, false) };
}

// Port of erl_trace.c (sys_msg_dispatcher_wakeup), OTP-29.1.1.
unsafe fn sys_msg_dispatcher_wakeup(arg: *mut c_void) {
    // SAFETY: The registration supplies the process-wide system message queue.
    let smq = unsafe { &*arg.cast::<SysMessageQueue>() };
    let mut state = smq.state.lock().unwrap();
    state.wait = false;
    smq.cnd.notify_one();
}

// Port of erl_trace.c (sys_msg_dispatcher_prep_wait), OTP-29.1.1.
unsafe fn sys_msg_dispatcher_prep_wait(arg: *mut c_void) {
    // SAFETY: The registration supplies the process-wide system message queue.
    let smq = unsafe { &*arg.cast::<SysMessageQueue>() };
    smq.state.lock().unwrap().wait = true;
}

// Port of erl_trace.c (sys_msg_dispatcher_wait), OTP-29.1.1.
unsafe fn sys_msg_dispatcher_wait(arg: *mut c_void) {
    // SAFETY: The registration supplies the process-wide system message queue.
    let smq = unsafe { &*arg.cast::<SysMessageQueue>() };
    let mut state = smq.state.lock().unwrap();
    while state.wait {
        state = smq.cnd.wait(state).unwrap();
    }
}

// Port of erl_trace.c (sys_msg_dispatcher_fin_wait), OTP-29.1.1.
unsafe fn sys_msg_dispatcher_fin_wait(arg: *mut c_void) {
    // SAFETY: The registration supplies the process-wide system message queue.
    let smq = unsafe { &*arg.cast::<SysMessageQueue>() };
    smq.state.lock().unwrap().wait = false;
}
