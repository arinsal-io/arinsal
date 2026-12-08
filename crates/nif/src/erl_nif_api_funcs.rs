//! Port of the prototypes of erts/emulator/beam/erl_nif_api_funcs.h that Rust crates both
//! declare and define, OTP-29.1.1. The bundled NIF crates link these `enif_*` symbols by
//! name, as their C sources include erl_nif.h, and the VM (or this crate) defines them. As
//! with the shared header, each declaration and each definition checks itself against one
//! alias with `const _: XFn = x;`, so a signature drift fails the build.

use crate::{ErlNifEnv, NifFn};
use arinsal_term::Term;
use core::ffi::{c_char, c_int, c_void};

/// `int enif_send(ErlNifEnv *env, const ErlNifPid *to_pid, ErlNifEnv *msg_env,
/// ERL_NIF_TERM msg)`.
pub type EnifSendFn = extern "C" fn(*mut ErlNifEnv, *const Term, *mut ErlNifEnv, Term) -> c_int;
/// `ErlNifPid *enif_self(ErlNifEnv *caller_env, ErlNifPid *pid)`.
pub type EnifSelfFn = extern "C" fn(*mut ErlNifEnv, *mut Term) -> *mut Term;
/// `int enif_select(ErlNifEnv *env, ErlNifEvent e, enum ErlNifSelectFlags flags, void *obj,
/// const ErlNifPid *pid, ERL_NIF_TERM ref)`.
pub type EnifSelectFn =
    extern "C" fn(*mut ErlNifEnv, c_int, c_int, *mut c_void, *const Term, Term) -> c_int;
/// `int enif_select_x(ErlNifEnv *env, ErlNifEvent e, enum ErlNifSelectFlags flags,
/// void *obj, const ErlNifPid *pid, ERL_NIF_TERM msg, ErlNifEnv *msg_env)`.
pub type EnifSelectXFn = extern "C" fn(
    *mut ErlNifEnv,
    c_int,
    c_int,
    *mut c_void,
    *const Term,
    Term,
    *mut ErlNifEnv,
) -> c_int;
/// `int enif_is_process_alive(ErlNifEnv *env, ErlNifPid *pid)`.
pub type EnifIsProcessAliveFn = extern "C" fn(*mut ErlNifEnv, *const Term) -> c_int;
/// `int enif_is_port_alive(ErlNifEnv *env, ErlNifPort *port_id)`.
pub type EnifIsPortAliveFn = extern "C" fn(*mut ErlNifEnv, *const Term) -> c_int;
/// `int enif_port_command(ErlNifEnv *env, const ErlNifPort *to_port, ErlNifEnv *msg_env,
/// ERL_NIF_TERM msg)`.
pub type EnifPortCommandFn =
    extern "C" fn(*mut ErlNifEnv, *const Term, *mut ErlNifEnv, Term) -> c_int;
/// `int enif_thread_type(void)`.
pub type EnifThreadTypeFn = extern "C" fn() -> c_int;
/// `ERL_NIF_TERM enif_schedule_nif(ErlNifEnv *env, const char *fun_name, int flags,
/// ERL_NIF_TERM (*fp)(ErlNifEnv *, int, const ERL_NIF_TERM[]), int argc,
/// const ERL_NIF_TERM argv[])`.
pub type EnifScheduleNifFn =
    extern "C" fn(*mut ErlNifEnv, *const c_char, c_int, Option<NifFn>, c_int, *const Term) -> Term;
/// `int enif_dynamic_resource_call(ErlNifEnv *caller_env, ERL_NIF_TERM rt_module,
/// ERL_NIF_TERM rt_name, ERL_NIF_TERM resource, void *call_data)`.
pub type EnifDynamicResourceCallFn =
    extern "C" fn(*mut ErlNifEnv, Term, Term, Term, *mut c_void) -> c_int;
