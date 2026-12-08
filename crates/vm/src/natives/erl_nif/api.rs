// Port of erts/emulator/beam/erl_nif.c and erts/emulator/sys/common/erl_check_io.c.
//! NIF entry points that call directly into emulator process, port, and poll structures.

use arinsal_term::Term;
use std::ffi::{c_int, c_void};
use std::hint::black_box;
use std::sync::atomic::Ordering;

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
const _: arinsal_nif::erl_nif_api_funcs::EnifSelfFn = enif_self;

/// `enif_send`: look the receiver up once, build the message (the heap of `msg_env` becomes
/// the message, or the term is sized once and copied) and queue it on that receiver.
// Port of erts/emulator/beam/erl_nif.c:860-1093 (`enif_send`) and :815-840
// (`erts_create_message_from_nif_env`), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn enif_send(
    env: *mut arinsal_nif::ErlNifEnv,
    pid: *const Term,
    msg_env: *mut arinsal_nif::ErlNifEnv,
    msg: Term,
) -> c_int {
    let Some(receiver) = crate::natives::raw::nif_term(pid) else {
        return 0;
    };
    let proc = super::raw::env_process(env);
    // The body runs with the caller's MAIN held; a dirty NIF takes it first (erts_proc_lock).
    let send = |c_p: *mut crate::Process| -> c_int {
        let Some(to) = crate::Pid::from_term(receiver) else {
            return 0;
        };
        let Some(scheduler) = crate::erl_process::erts_scheduler_if_started() else {
            return 0;
        };
        let tracee = arinsal_nif::env_tracee(env);
        let undefined = Term::atom(arinsal_term::atoms::UNDEFINED);
        let sent = scheduler.with_proc_lookup_raw(to, |rp| {
            if rp.proc_state().load(Ordering::Acquire) & crate::psflg::EXITING != 0 {
                return false;
            }
            let sender_ptr = (!c_p.is_null()).then(|| crate::CP::bif_p(c_p.cast()).proc_ptr());
            let sender: Option<&crate::Process> = sender_ptr.as_ref().map(|p| p.process());
            let self_send = sender.is_some_and(|sender| std::ptr::eq(sender, &**rp));
            let traced = sender
                .is_some_and(|sender| crate::trace::is_c_p_traced_fl(sender, crate::trace::SEND));
            let full_flush_env = || {
                arinsal_nif::flush_env(env);
                if proc != c_p {
                    crate::raw::dirty_shadow::flush_shadow_heap(c_p, proc);
                }
            };
            let full_cache_env = || {
                if proc != c_p {
                    crate::raw::dirty_shadow::cache_shadow_heap(c_p, proc);
                }
                arinsal_nif::cache_env(env);
            };
            // `erts_queue_proc_message(c_p, rp, ...)` or `erts_queue_message(rp, ..., from)`.
            let queue = |mut mp: crate::MessageNode, main_held: bool| {
                let locks = if self_send || main_held {
                    crate::ERTS_PROC_LOCK_MAIN
                } else {
                    0
                };
                match sender {
                    Some(sender) => {
                        crate::erts_get_scheduler_data(|esdp| {
                            let _ = crate::erts_queue_proc_message(esdp, sender, rp, locks, mp);
                        });
                    }
                    None => {
                        mp.set_from(undefined);
                        let _ = scheduler.erts_queue_message(rp, locks, mp);
                    }
                }
            };
            let mut copy_sz = 0;
            if !msg_env.is_null() {
                let token = if let Some(sender) = sender {
                    // `SEQ_TRACE_TOKEN(c_p)`: NIL, or the token after its serial update,
                    // copied once into `msg_env` (`make_copy(msg_env, stoken, &copy_sz)`).
                    if crate::seq_trace::has_token(sender) {
                        let stoken = crate::seq_trace::on_send(c_p, receiver, msg);
                        arinsal_nif::make_copy_counted(msg_env, stoken, &mut copy_sz)
                    } else {
                        Term::NIL
                    }
                } else {
                    undefined
                };
                // `erts_create_message_from_nif_env`: the heap fragments of `msg_env` become
                // the message and the environment keeps none.
                let mut mp = crate::process::Message::from_nif_env(
                    msg,
                    arinsal_nif::take_message_heap(msg_env),
                );
                mp.message_words_mut().set_token(token);
                if tracee.is_null() {
                    if traced {
                        full_flush_env();
                        crate::trace::trace_send(c_p, receiver, msg);
                        full_cache_env();
                    }
                    queue(mp, false);
                } else {
                    let caller = process_id(c_p).and_then(crate::Pid::from_term);
                    crate::natives::raw::with_nif_tracee(tracee, |tracee| {
                        scheduler.enif_send_trace(tracee, caller, rp, mp)
                    });
                }
            } else if tracee.is_null() && !c_p.is_null() {
                full_flush_env();
                if traced {
                    crate::trace::trace_send(c_p, receiver, msg);
                }
                let current = self_send.then_some(c_p);
                copy_sz = crate::process::erts_enif_send_copy(rp, current, msg, true, queue);
                full_cache_env();
            } else if tracee.is_null() {
                crate::process::erts_enif_send_copy(rp, None, msg, false, queue);
            } else {
                let caller = process_id(c_p).and_then(crate::Pid::from_term);
                crate::process::erts_enif_send_copy(rp, None, msg, false, |mp, _| {
                    crate::natives::raw::with_nif_tracee(tracee, |tracee| {
                        scheduler.enif_send_trace(tracee, caller, rp, mp)
                    });
                });
            }
            // BUMP_REDS on a normal scheduler (`scheduler > 0`), outside a tracer NIF.
            if tracee.is_null() && !c_p.is_null() && proc == c_p && copy_sz > 64 {
                crate::natives::raw::enif_send_bump_reds(c_p, copy_sz);
            }
            true
        });
        c_int::from(sent == Some(true))
    };
    if let Some(real) = crate::raw::dirty_shadow::shadow_process_link(proc) {
        if real.is_exiting() {
            return 0;
        }
        return crate::raw::dirty_shadow::with_main_lock(real, send);
    }
    send(proc)
}
const _: arinsal_nif::erl_nif_api_funcs::EnifSendFn = enif_send;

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
const _: arinsal_nif::erl_nif_api_funcs::EnifIsProcessAliveFn = enif_is_process_alive;

/// Test whether a local port is present in the caller's runtime.
// Port of erts/emulator/beam/erl_nif.c (enif_is_port_alive), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn enif_is_port_alive(
    _env: *mut arinsal_nif::ErlNifEnv,
    port: *const Term,
) -> c_int {
    crate::natives::raw::nif_term(port).map_or(0, |port| c_int::from(super::port_alive(port)))
}
const _: arinsal_nif::erl_nif_api_funcs::EnifIsPortAliveFn = enif_is_port_alive;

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
    // `if (!c_p) c_p = env->proc;`: without a process (a tracer callback for a receive, process
    // or port event, a process independent environment) the sender is the phony process of
    // the environment, `ERTS_INVALID_PID`.
    let from = process_id(super::execution_state(env)).unwrap_or(arinsal_term::ptab::INVALID_PID);
    c_int::from(super::port_command(from, port, msg))
}
const _: arinsal_nif::erl_nif_api_funcs::EnifPortCommandFn = enif_port_command;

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
    msg_env: *mut arinsal_nif::ErlNifEnv,
) -> c_int {
    let Some(resource) = crate::drv::ErtsResource::from_data(obj) else {
        return i32::MIN | SELECT_FAILED;
    };
    let recipient = if pid.is_null() {
        process_id(super::raw::env_process(env))
    } else {
        crate::natives::raw::nif_term(pid)
    };
    let recipient = recipient.unwrap_or(Term::NIL);
    if flags & (SELECT_STOP | SELECT_CANCEL) == 0 && crate::Pid::from_term(recipient).is_none() {
        return i32::MIN | SELECT_FAILED;
    }
    crate::drv::nif_select(resource, event, flags, recipient, msg, msg_env)
}
const _: arinsal_nif::erl_nif_api_funcs::EnifSelectXFn = enif_select_x;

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
const _: arinsal_nif::erl_nif_api_funcs::EnifSelectFn = enif_select;

/// The scheduler type of the calling thread.
// Port of erts/emulator/beam/erl_nif.c (enif_thread_type), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn enif_thread_type() -> c_int {
    super::thread_type()
}
const _: arinsal_nif::erl_nif_api_funcs::EnifThreadTypeFn = enif_thread_type;
