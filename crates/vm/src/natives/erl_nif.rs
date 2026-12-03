// Port of erts/emulator/beam/erl_nif.c and erts/emulator/sys/common/erl_check_io.c.
//! NIF entry points that call directly into emulator process, port, and poll structures.

use arinsal_term::{Term, TermBuilder, VecHeap, copy_term, size_object};
use std::ffi::{c_int, c_void};
use std::hint::black_box;
use std::sync::Arc;

const ERL_NIF_THR_UNDEFINED: c_int = 0;
const ERL_NIF_THR_NORMAL_SCHEDULER: c_int = 1;
pub(super) const SELECT_READ: c_int = 1;
pub(super) const SELECT_WRITE: c_int = 1 << 1;
pub(super) const SELECT_STOP: c_int = 1 << 2;
pub(super) const SELECT_CANCEL: c_int = 1 << 3;
const SELECT_CUSTOM_MSG: c_int = 1 << 4;

// Port of nifs/unix/unix_socket_syncio.c (esock_select_read/esock_select_write), OTP-29.1.1.
pub(super) fn socket_select(
    fd: c_int,
    flags: c_int,
    handle: &arinsal_etf::OwnedTerm,
    ready: Option<(&arinsal_etf::OwnedTerm, &arinsal_etf::OwnedTerm)>,
) -> c_int {
    let Some(owner) = arinsal_nif_socket::resource(handle) else {
        return i32::MIN | SELECT_FAILED;
    };
    let data = arinsal_nif_socket::resource_data(&owner).expect("a socket resource");
    if let Some((pid, reference)) = ready {
        let mut heap = VecHeap::new();
        let message = arinsal_nif_socket::select_message(handle, reference);
        let (Ok(pid), Ok(message)) = (
            arinsal_term::from_owned(pid, &mut heap),
            arinsal_term::from_owned(&message, &mut heap),
        ) else {
            return i32::MIN | SELECT_FAILED;
        };
        enif_select_x(
            std::ptr::null_mut(),
            fd,
            flags | SELECT_CUSTOM_MSG,
            data,
            &pid,
            message,
            std::ptr::null_mut(),
        )
    } else {
        enif_select_x(
            std::ptr::null_mut(),
            fd,
            flags,
            data,
            std::ptr::null(),
            Term::NIL,
            std::ptr::null_mut(),
        )
    }
}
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
        enif_port_command as *const () as usize,
        enif_select as *const () as usize,
        enif_select_x as *const () as usize,
        enif_thread_type as *const () as usize,
        super::nif::erts_proc_sig_send_monitor as *const () as usize,
        super::nif::erts_proc_sig_send_demonitor as *const () as usize,
    ];
    black_box(exports);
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
    let current = if arinsal_nif::env_is_process_bound(env) {
        super::nif::current_nif()
    } else {
        None
    };
    let proc = current.map_or(std::ptr::null_mut(), super::nif::CurrentNif::proc);
    if let Some(real) = current.and_then(super::nif::CurrentNif::shadow_next) {
        if real.is_exiting() {
            return 0;
        }
        return crate::raw::dirty_shadow::with_main_lock(real, |c_p| {
            enif_send_locked(c_p, proc, env, target, msg_env, msg)
        });
    }
    let c_p = current.map_or(
        std::ptr::null_mut(),
        super::nif::CurrentNif::execution_state,
    );
    enif_send_locked(c_p, proc, env, target, msg_env, msg)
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
    let caller = if c_p.is_null() {
        arinsal_nif::env_pid(env)
    } else {
        Some(crate::natives::raw::nif_process_id(c_p))
    };
    let tracee = arinsal_nif::env_tracee(env);
    let sent = if tracee.is_null() {
        super::nif::send_message(c_p, proc, caller, target, msg, env, msg_env)
    } else {
        let Some(target) = arinsal_sched::Pid::from_term(target) else {
            return 0;
        };
        crate::natives::raw::with_nif_tracee(tracee, |tracee| {
            send_trace_message(
                c_p,
                tracee,
                caller.and_then(arinsal_sched::Pid::from_term),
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
    } else if tracee.is_null()
        && !c_p.is_null()
        && enif_thread_type() == ERL_NIF_THR_NORMAL_SCHEDULER
    {
        super::nif::charge_send_copy(c_p, size_object(msg));
    }
    1
}

/// The tracee path of `enif_send`, also used by the built-in tracer.
// Port of erts/emulator/beam/erl_nif.c:969-1080 (enif_send), OTP-29.1.1.
pub(crate) fn send_trace_message(
    c_p: *mut crate::Process,
    tracee: &crate::erl_process::Process<crate::Process>,
    caller: Option<arinsal_sched::Pid>,
    target: arinsal_sched::Pid,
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
        super::nif::prepare_send_message(c_p, target, msg, msg_env).ok()
    })
}

/// Resolve a registered process name in the calling runtime.
// Port of erts/emulator/beam/erl_nif.c (call_whereis, enif_whereis_pid), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn enif_whereis_pid(
    _env: *mut arinsal_nif::ErlNifEnv,
    name: Term,
    out: *mut Term,
) -> c_int {
    let Some(pid) = super::nif::whereis_pid(name) else {
        return 0;
    };
    crate::natives::raw::put_nif_term(out, pid);
    1
}

/// Resolve a registered port name in the calling runtime.
// Port of erts/emulator/beam/erl_nif.c (call_whereis, enif_whereis_port), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn enif_whereis_port(
    _env: *mut arinsal_nif::ErlNifEnv,
    name: Term,
    out: *mut Term,
) -> c_int {
    let Some(port) = super::nif::whereis_port(name) else {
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
    c_int::from(super::nif::is_process_alive(target))
}

/// Test whether a local port is present in the caller's runtime.
// Port of erts/emulator/beam/erl_nif.c (enif_is_port_alive), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn enif_is_port_alive(
    _env: *mut arinsal_nif::ErlNifEnv,
    port: *const Term,
) -> c_int {
    crate::natives::raw::nif_term(port).map_or(0, |port| c_int::from(super::nif::port_alive(port)))
}

/// Test whether the process executing this NIF is exiting.
// Port of erts/emulator/beam/erl_nif.c (enif_is_current_process_alive), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn enif_is_current_process_alive(env: *mut arinsal_nif::ErlNifEnv) -> c_int {
    if env.is_null()
        || !arinsal_nif::env_is_process_bound(env)
        || enif_thread_type() == ERL_NIF_THR_UNDEFINED
    {
        return 0;
    }
    c_int::from(!crate::dirty::current_process_exiting())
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
    c_int::from(super::nif::port_command(
        arinsal_nif::env_pid(env),
        port,
        msg,
    ))
}

/// Build the event message owned by one check-io selection.
// Port of erts/emulator/sys/common/erl_check_io.c (prepare_select_msg), OTP-29.1.1.
fn prepare_select_msg(
    fd: c_int,
    flags: c_int,
    resource: *mut c_void,
    msg: Term,
    event: &str,
) -> Option<crate::process::MessageNode> {
    let custom = flags & SELECT_CUSTOM_MSG != 0;
    let words = size_object(msg) + if custom { 0 } else { 3 + 5 };
    let select_fd = (flags & SELECT_READ != 0).then_some(fd);
    crate::process::Message::nif_select_node(select_fd, words, |heap| {
        if custom {
            return copy_term(msg, heap).ok();
        }
        let resource = arinsal_nif::resource_term(resource, heap)?;
        let reference = copy_term(msg, heap).ok()?;
        let atoms = arinsal_term::global_atoms();
        let tag = Term::atom(atoms.intern("select").ok()?);
        let event = Term::atom(atoms.intern(event).ok()?);
        TermBuilder::new(heap)
            .tuple(&[tag, resource, reference, event])
            .ok()
    })
}

/// A resource retained by the shared descriptor table for an `enif_select_x` registration.
struct SelectedResource {
    data: usize,
    runtime: &'static crate::process::Runtime,
}

impl arinsal_drv::NifSelectResource for SelectedResource {
    fn id(&self) -> usize {
        self.data
    }

    fn type_name(&self) -> String {
        arinsal_nif::resource_type_name(self.data)
    }

    fn keep(&self) {
        arinsal_nif::enif_keep_resource(self.data as *mut c_void);
    }

    fn release(&self) {
        arinsal_nif::enif_release_resource(self.data as *mut c_void);
    }

    fn stop(&self, fd: i32, direct: bool) {
        arinsal_nif::resource_stop_data(self.data, fd, direct);
    }

    fn log_error(&self, text: &str) {
        crate::port::log_error_for(self.runtime, text);
    }
}

/// Deliver a selected event through the target process's message queue.
struct SelectEvent {
    recipient: arinsal_sched::Pid,
    message: crate::process::MessageNode,
}

// Port of erts/emulator/sys/common/erl_check_io.c:835 (send_select_msg), OTP-29.1.1.
impl arinsal_drv::NifSelectMessage for SelectEvent {
    fn deliver(self: Box<Self>) {
        let scheduler = crate::erl_init::erts_runtime()
            .and_then(crate::process::Runtime::scheduler_if_started)
            .expect("readiness delivery follows scheduler initialization");
        let SelectEvent { recipient, message } = *self;
        // erl_check_io.c (send_select_msg): `ERL_MESSAGE_TERM(e->mp) == THE_NON_VALUE`, word
        // 2 of the node, tells a select signal from a message.
        if !message.is_message() {
            if let Err(undelivered) = scheduler.erts_proc_sig_send_nif_select(recipient, message) {
                let (_, fd) = crate::process::nif_select_signal_data(&undelivered);
                crate::check_io::erts_io_clear_nif_select(fd);
                drop(undelivered);
            }
        } else {
            let _ = scheduler.send_node(recipient, message);
        }
    }

    fn pid(&self) -> Term {
        self.recipient.into()
    }

    fn recipient(&self) -> String {
        format!("{:?}", self.recipient)
    }
}

/// Select an event in the shared check-io table.
// Port of erts/emulator/sys/common/erl_check_io.c (enif_select_x), OTP-29.1.1.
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
    let Some(runtime) = crate::erl_init::erts_runtime() else {
        return i32::MIN | 8;
    };
    let mut messages: [Option<Box<dyn arinsal_drv::NifSelectMessage>>; 2] = [None, None];
    if flags & (SELECT_STOP | SELECT_CANCEL) == 0 {
        let recipient = if pid.is_null() {
            arinsal_nif::env_pid(env)
        } else {
            crate::natives::raw::nif_term(pid)
        };
        let Some(recipient) = recipient.and_then(arinsal_sched::Pid::from_term) else {
            return i32::MIN | SELECT_FAILED;
        };
        for (slot, (bit, name)) in messages
            .iter_mut()
            .zip([(SELECT_READ, "ready_input"), (SELECT_WRITE, "ready_output")])
        {
            if flags & bit != 0 {
                let Some(message) = prepare_select_msg(event, flags, obj, msg, name) else {
                    return i32::MIN | SELECT_FAILED;
                };
                *slot = Some(Box::new(SelectEvent { recipient, message }));
            }
        }
    }
    let resource = Arc::new(SelectedResource {
        data: obj as usize,
        runtime,
    });
    arinsal_drv::nif_select(resource, event, flags, messages)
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
    super::nif::thread_type()
}
