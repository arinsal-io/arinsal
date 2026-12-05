//! Port of erts/emulator/beam/erl_trace.c (system message dispatcher callbacks), OTP-29.1.1.

use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::pin::Pin;
use std::ptr;
use std::sync::OnceLock;

use crate::{ErtsThrPrgrCallbacks, erts_thr_progress_register_managed_thread};
use arinsal_alloc::ethread::{ErtsRwMtx, EthrRwMutexLived, EthrRwMutexOptions, EthrRwMutexType};

use super::SystemTraceGlobals;

#[path = "queue/raw.rs"]
mod queue;

pub(super) use queue::{SYS_MESSAGE_QUEUE, SysMessageQueue};

struct SystemTraceLock {
    lock: ErtsRwMtx,
    globals: UnsafeCell<SystemTraceGlobals>,
}

// SAFETY: sys_trace_rwmtx serializes the mutable globals and concurrent readers.
unsafe impl Sync for SystemTraceLock {}

static SYS_TRACE_RWMTX: OnceLock<SystemTraceLock> = OnceLock::new();

// Port of erl_trace.c (erts_init_trace), OTP-29.1.1.
pub(super) fn init_system_trace_lock() {
    SYS_TRACE_RWMTX.get_or_init(|| SystemTraceLock {
        lock: ErtsRwMtx::with_options(EthrRwMutexOptions {
            kind: EthrRwMutexType::ExtremelyFrequentRead,
            lived: EthrRwMutexLived::Long,
            ..Default::default()
        }),
        globals: UnsafeCell::new(SystemTraceGlobals {
            system_seq_tracer: None,
            system_profile: None,
        }),
    });
}

fn system_trace_lock() -> (&'static SystemTraceLock, Pin<&'static ErtsRwMtx>) {
    let enclosing = SYS_TRACE_RWMTX.get().expect("erts_init_trace has run");
    // SAFETY: the lock lives at this address for the runtime's lifetime after init.
    let lock = unsafe { Pin::new_unchecked(&enclosing.lock) };
    (enclosing, lock)
}

pub(super) fn with_system_trace_read<R>(f: impl FnOnce(&SystemTraceGlobals) -> R) -> R {
    let (enclosing, lock) = system_trace_lock();
    let _locked = lock.read();
    // SAFETY: the read lock excludes mutable access.
    f(unsafe { &*enclosing.globals.get() })
}

pub(super) fn with_system_trace_write<R>(f: impl FnOnce(&mut SystemTraceGlobals) -> R) -> R {
    let (enclosing, lock) = system_trace_lock();
    let _locked = lock.write();
    // SAFETY: the write lock excludes all other access.
    f(unsafe { &mut *enclosing.globals.get() })
}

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
