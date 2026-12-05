// Port of erts/emulator/beam/erl_nif.c and erts/emulator/sys/common/erl_check_io.c.
//! NIF entry points that call directly into emulator process, port, and poll structures.

use arinsal_term::{Term, size_object};
use std::ffi::{c_int, c_void};
use std::hint::black_box;

const SELECT_STOP: c_int = 1 << 2;
const SELECT_CANCEL: c_int = 1 << 3;

const SELECT_FAILED: c_int = 1 << 3;

/// Keep the VM's NIF entry points in the executable symbol table for `dlopen` resolution.
pub(crate) fn retain_exports() {
    let exports: &[usize] = &[
        enif_send as *const () as usize,
        enif_whereis_pid as *const () as usize,
        enif_whereis_port as *const () as usize,
        enif_is_process_alive as *const () as usize,
        enif_is_port_alive as *const () as usize,
        enif_is_current_process_alive as *const () as usize,
        enif_self as *const () as usize,
        enif_port_command as *const () as usize,
        enif_select as *const () as usize,
        enif_select_x as *const () as usize,
        enif_thread_type as *const () as usize,
        super::erts_proc_sig_send_monitor as *const () as usize,
        super::erts_proc_sig_send_demonitor as *const () as usize,
    ];
    black_box(exports);
}

/// Fetch the ID of the process in the callback environment.
// Port of erts/emulator/beam/erl_nif.c:1206-1212 (enif_self), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn enif_self(env: *mut arinsal_nif::ErlNifEnv, out: *mut Term) -> *mut Term {
    let Some(pid) = process_id(super::raw::env_process(env)) else {
        return std::ptr::null_mut();
    };
    crate::natives::raw::put_nif_term(out, pid);
    out
}

/// `enif_send`: resolve the caller and receiver, transfer `msg_env`'s heap fragments when
/// present, then enqueue the signal.
// Port of erts/emulator/beam/erl_nif.c:860-1093 (`enif_send`), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn enif_send(
    env: *mut arinsal_nif::ErlNifEnv,
    pid: *const Term,
    msg_env: *mut arinsal_nif::ErlNifEnv,
    msg: Term,
) -> c_int {
    let Some(target) = crate::natives::raw::nif_term(pid) else {
        return 0;
    };
    let proc = super::raw::env_process(env);
    if let Some(real) = crate::raw::dirty_shadow::shadow_process_link(proc) {
        if real.is_exiting() {
            return 0;
        }
        return crate::raw::dirty_shadow::with_main_lock(real, |c_p| {
            enif_send_locked(c_p, proc, env, target, msg_env, msg)
        });
    }
    enif_send_locked(proc, proc, env, target, msg_env, msg)
}

// Port of erts/emulator/beam/erl_nif.c:901-1093 (enif_send with caller MAIN held), OTP-29.1.1.
fn enif_send_locked(
    c_p: *mut crate::Process,
    proc: *mut crate::Process,
    env: *mut arinsal_nif::ErlNifEnv,
    target: Term,
    msg_env: *mut arinsal_nif::ErlNifEnv,
    msg: Term,
) -> c_int {
    let caller = process_id(c_p);
    let tracee = arinsal_nif::env_tracee(env);
    let sent = if tracee.is_null() {
        super::send_message(c_p, proc, caller, target, msg, env, msg_env)
    } else {
        let Some(target) = crate::Pid::from_term(target) else {
            return 0;
        };
        crate::natives::raw::with_nif_tracee(tracee, |tracee| {
            send_trace_message(
                c_p,
                tracee,
                caller.and_then(crate::Pid::from_term),
                target,
                msg,
                msg_env,
            )
        })
    };
    if !sent {
        return 0;
    }
    if !msg_env.is_null() {
        arinsal_nif::enif_clear_env(msg_env);
    } else if tracee.is_null() && !c_p.is_null() && proc == c_p {
        super::charge_send_copy(c_p, size_object(msg));
    }
    1
}

/// The tracee path of `enif_send`, also used by the built-in tracer.
// Port of erts/emulator/beam/erl_nif.c:969-1080 (enif_send), OTP-29.1.1.
pub(crate) fn send_trace_message(
    c_p: *mut crate::Process,
    tracee: &crate::erl_process::Process,
    caller: Option<crate::Pid>,
    target: crate::Pid,
    msg: Term,
    msg_env: *mut arinsal_nif::ErlNifEnv,
) -> bool {
    let Some(runtime) = crate::erl_init::erts_runtime() else {
        return false;
    };
    let Ok(scheduler) = runtime.scheduler() else {
        return false;
    };
    scheduler.enif_send_trace(tracee, caller, target, || {
        super::prepare_send_message(c_p, target, msg, msg_env).ok()
    })
}

/// Resolve a registered process name in the calling runtime.
// Port of erts/emulator/beam/erl_nif.c (call_whereis, enif_whereis_pid), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn enif_whereis_pid(
    env: *mut arinsal_nif::ErlNifEnv,
    name: Term,
    out: *mut Term,
) -> c_int {
    let Some(crate::register::RegId::Proc(pid)) = super::call_whereis(env, name) else {
        return 0;
    };
    crate::natives::raw::put_nif_term(out, pid.into());
    1
}

/// Resolve a registered port name in the calling runtime.
// Port of erts/emulator/beam/erl_nif.c (call_whereis, enif_whereis_port), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn enif_whereis_port(
    env: *mut arinsal_nif::ErlNifEnv,
    name: Term,
    out: *mut Term,
) -> c_int {
    let Some(crate::register::RegId::Port(port)) = super::call_whereis(env, name) else {
        return 0;
    };
    crate::natives::raw::put_nif_term(out, port);
    1
}

/// Test whether a process is present in the caller's runtime.
// Port of erts/emulator/beam/erl_nif.c (enif_is_process_alive), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn enif_is_process_alive(
    _env: *mut arinsal_nif::ErlNifEnv,
    pid: *const Term,
) -> c_int {
    let Some(target) = crate::natives::raw::nif_term(pid) else {
        return 0;
    };
    c_int::from(super::is_process_alive(target))
}

/// Test whether a local port is present in the caller's runtime.
// Port of erts/emulator/beam/erl_nif.c (enif_is_port_alive), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn enif_is_port_alive(
    _env: *mut arinsal_nif::ErlNifEnv,
    port: *const Term,
) -> c_int {
    crate::natives::raw::nif_term(port).map_or(0, |port| c_int::from(super::port_alive(port)))
}

/// Test whether the process executing this NIF is exiting.
// Port of erts/emulator/beam/erl_nif.c (enif_is_current_process_alive), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn enif_is_current_process_alive(env: *mut arinsal_nif::ErlNifEnv) -> c_int {
    let c_p = super::execution_state(env);
    if c_p.is_null() {
        eprintln!("enif_is_current_process_alive: Invalid environment");
        std::process::abort();
    }
    if enif_thread_type() == 0 {
        eprintln!("enif_is_current_process_alive: called from non-scheduler thread");
        std::process::abort();
    }
    c_int::from(!crate::raw::dirty_shadow::process_is_exiting(c_p))
}

fn process_id(c_p: *const crate::Process) -> Option<Term> {
    (!c_p.is_null()).then(|| crate::natives::raw::nif_process_id(c_p))
}

/// Send data to a port through `erts_port_output_async`.
// Port of erts/emulator/beam/erl_nif.c (enif_port_command), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn enif_port_command(
    env: *mut arinsal_nif::ErlNifEnv,
    port: *const Term,
    _msg_env: *mut arinsal_nif::ErlNifEnv,
    msg: Term,
) -> c_int {
    let Some(port) = crate::natives::raw::nif_term(port) else {
        return 0;
    };
    c_int::from(super::port_command(
        process_id(super::execution_state(env)),
        port,
        msg,
    ))
}

/// Select an event in the descriptor's check-io state.
// Port of erts/emulator/sys/common/erl_check_io.c (enif_select_x), OTP-29.1.1:
// `recipient = pid ? pid->pid : env->proc->common.id`; the rest runs under the fd lock in
// `drv::nif_select`, which builds the messages in place.
#[unsafe(no_mangle)]
pub extern "C" fn enif_select_x(
    env: *mut arinsal_nif::ErlNifEnv,
    event: c_int,
    flags: c_int,
    obj: *mut c_void,
    pid: *const Term,
    msg: Term,
    _msg_env: *mut arinsal_nif::ErlNifEnv,
) -> c_int {
    let recipient = if pid.is_null() {
        process_id(super::raw::env_process(env))
    } else {
        crate::natives::raw::nif_term(pid)
    };
    let recipient = recipient.unwrap_or(Term::NIL);
    if flags & (SELECT_STOP | SELECT_CANCEL) == 0 && crate::Pid::from_term(recipient).is_none() {
        return i32::MIN | SELECT_FAILED;
    }
    crate::drv::nif_select(
        crate::drv::ErtsResource::from_data(obj),
        event,
        flags,
        recipient,
        msg,
    )
}

/// Select an event without an independent message environment.
// Port of erts/emulator/sys/common/erl_check_io.c:1231 (enif_select), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn enif_select(
    env: *mut arinsal_nif::ErlNifEnv,
    event: c_int,
    flags: c_int,
    obj: *mut c_void,
    pid: *const Term,
    msg: Term,
) -> c_int {
    enif_select_x(env, event, flags, obj, pid, msg, std::ptr::null_mut())
}

/// The scheduler type of the calling thread.
// Port of erts/emulator/beam/erl_nif.c (enif_thread_type), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn enif_thread_type() -> c_int {
    super::thread_type()
}
