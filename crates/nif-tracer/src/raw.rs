//! Raw NIF ABI arguments and `priv_data` pointers.
// Port of the C ABI boundary of erts/emulator/nifs/common/erl_tracer_nif.c, OTP-29.1.1.

use std::ffi::{c_int, c_void};

use arinsal_nif::ErlNifEnv;
use arinsal_term::Term;

// ErlNifEnv is opaque to C; only its address crosses the ABI.
#[allow(improper_ctypes)]
unsafe extern "C" {
    #[link_name = "enif_is_process_alive"]
    safe fn c_enif_is_process_alive(env: *mut ErlNifEnv, pid: *const Term) -> c_int;
    #[link_name = "enif_is_port_alive"]
    safe fn c_enif_is_port_alive(env: *mut ErlNifEnv, port: *const Term) -> c_int;
    #[link_name = "enif_port_command"]
    safe fn c_enif_port_command(
        env: *mut ErlNifEnv,
        port: *const Term,
        msg_env: *mut ErlNifEnv,
        msg: Term,
    ) -> c_int;
    #[link_name = "enif_send"]
    safe fn c_enif_send(
        env: *mut ErlNifEnv,
        pid: *const Term,
        msg_env: *mut ErlNifEnv,
        msg: Term,
    ) -> c_int;
}
const _: arinsal_nif::erl_nif_api_funcs::EnifIsProcessAliveFn = c_enif_is_process_alive;
const _: arinsal_nif::erl_nif_api_funcs::EnifIsPortAliveFn = c_enif_is_port_alive;
const _: arinsal_nif::erl_nif_api_funcs::EnifPortCommandFn = c_enif_port_command;
const _: arinsal_nif::erl_nif_api_funcs::EnifSendFn = c_enif_send;

/// Query a process through the emulator's `enif_is_process_alive` export.
pub(crate) fn is_process_alive(env: *mut ErlNifEnv, pid: *const Term) -> c_int {
    c_enif_is_process_alive(env, pid)
}

/// Query a port through the emulator's `enif_is_port_alive` export.
pub(crate) fn is_port_alive(env: *mut ErlNifEnv, port: *const Term) -> c_int {
    c_enif_is_port_alive(env, port)
}

/// Send data through the emulator's `enif_port_command` export.
pub(crate) fn port_command(
    env: *mut ErlNifEnv,
    port: *const Term,
    msg_env: *mut ErlNifEnv,
    msg: Term,
) -> c_int {
    c_enif_port_command(env, port, msg_env, msg)
}

/// Send a message through the emulator's `enif_send` export.
pub(crate) fn send(
    env: *mut ErlNifEnv,
    pid: *const Term,
    msg_env: *mut ErlNifEnv,
    msg: Term,
) -> c_int {
    c_enif_send(env, pid, msg_env, msg)
}

/// The arguments supplied to one NIF entry point.
pub(crate) fn args<'a>(argc: c_int, argv: *const Term) -> &'a [Term] {
    let Ok(len) = usize::try_from(argc) else {
        return &[];
    };
    if argv.is_null() || len == 0 {
        return &[];
    }
    // SAFETY: the emulator passes `argc` live argument registers at `argv` for the NIF call.
    unsafe { std::slice::from_raw_parts(argv, len) }
}

/// `*priv_data = value` in a load callback.
pub(crate) fn put_priv(priv_data: *mut *mut c_void, value: *mut c_void) {
    if !priv_data.is_null() {
        // SAFETY: the emulator passes a writable `void **priv_data` to the callback.
        unsafe { priv_data.write(value) }
    }
}

/// Read `*priv_data` in an upgrade callback.
pub(crate) fn get_priv(priv_data: *mut *mut c_void) -> *mut c_void {
    if priv_data.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: the emulator passes a readable `void **priv_data` to the callback.
    unsafe { priv_data.read() }
}
