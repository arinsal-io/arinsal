//! Static `prim_socket` NIF library: `ERL_NIF_INIT` entry, C-ABI bodies and `on_load`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (`esock_funcs`, `on_load`,
// `ERL_NIF_INIT`), OTP-29.1.1.

use super::mmsg::{nif_recvmmsg, nif_sendmmsg};
use std::ffi::{c_int, c_void};
use std::sync::atomic::{AtomicPtr, Ordering};

use arinsal_nif::{
    ERL_NIF_DIRTY_JOB_IO_BOUND, ERL_NIF_RT_CREATE, ErlNifEntry, ErlNifEnv, ErlNifFunc,
    ErlNifResourceTypeInit,
};
use arinsal_term::Term;

use super::raw;

const IO: u32 = ERL_NIF_DIRTY_JOB_IO_BOUND;

/// `esocks`: the `sockets` resource type `on_load` opens.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (`esocks`), OTP-29.1.1.
pub(super) static SOCKET_RESOURCE_TYPE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

/// `esock_funcs`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c:18696-18748 (esock_funcs), OTP-29.1.1.
static NIF_FUNCS: [ErlNifFunc; 40] = [
    ErlNifFunc::new(c"nif_info", 0, nif_info, 0),
    ErlNifFunc::new(c"nif_info", 1, nif_info, 0),
    ErlNifFunc::new(c"nif_supports", 0, nif_supports, 0),
    ErlNifFunc::new(c"nif_supports", 1, nif_supports, 0),
    ErlNifFunc::new(c"nif_command", 1, nif_command, 0),
    ErlNifFunc::new(c"nif_open", 2, nif_open, 0),
    ErlNifFunc::new(c"nif_open", 4, nif_open, 0),
    ErlNifFunc::new(c"nif_bind", 2, nif_bind, 0),
    ErlNifFunc::new(c"nif_bind", 3, nif_bind, 0),
    ErlNifFunc::new(c"nif_connect", 1, nif_connect, 0),
    ErlNifFunc::new(c"nif_connect", 3, nif_connect, 0),
    ErlNifFunc::new(c"nif_listen", 2, nif_listen, 0),
    ErlNifFunc::new(c"nif_accept", 2, nif_accept, 0),
    ErlNifFunc::new(c"nif_peeloff", 2, nif_peeloff, 0),
    ErlNifFunc::new(c"nif_send", 4, nif_send, 0),
    ErlNifFunc::new(c"nif_sendto", 5, nif_sendto, 0),
    ErlNifFunc::new(c"nif_sendmsg", 5, nif_sendmsg, 0),
    ErlNifFunc::new(c"nif_sendmmsg", 4, nif_sendmmsg, 0),
    ErlNifFunc::new(c"nif_sendv", 3, nif_sendv, 0),
    ErlNifFunc::new(c"nif_sendfile", 5, nif_sendfile, IO),
    ErlNifFunc::new(c"nif_sendfile", 4, nif_sendfile, IO),
    ErlNifFunc::new(c"nif_sendfile", 1, nif_sendfile, IO),
    ErlNifFunc::new(c"nif_recv", 4, nif_recv, 0),
    ErlNifFunc::new(c"nif_recvfrom", 4, nif_recvfrom, 0),
    ErlNifFunc::new(c"nif_recvmsg", 5, nif_recvmsg, 0),
    ErlNifFunc::new(c"nif_recvmmsg", 6, nif_recvmmsg, 0),
    ErlNifFunc::new(c"nif_close", 1, nif_close, 0),
    ErlNifFunc::new(c"nif_shutdown", 2, nif_shutdown, 0),
    ErlNifFunc::new(c"nif_setopt", 5, nif_setopt, 0),
    ErlNifFunc::new(c"nif_getopt", 3, nif_getopt, 0),
    ErlNifFunc::new(c"nif_getopt", 5, nif_getopt, 0),
    ErlNifFunc::new(c"nif_sockname", 1, nif_sockname, 0),
    ErlNifFunc::new(c"nif_socknames", 2, nif_socknames, 0),
    ErlNifFunc::new(c"nif_peername", 1, nif_peername, 0),
    ErlNifFunc::new(c"nif_peernames", 2, nif_peernames, 0),
    ErlNifFunc::new(c"nif_ioctl", 2, nif_ioctl, IO),
    ErlNifFunc::new(c"nif_ioctl", 3, nif_ioctl, IO),
    ErlNifFunc::new(c"nif_ioctl", 4, nif_ioctl, IO),
    ErlNifFunc::new(c"nif_cancel", 3, nif_cancel, 0),
    ErlNifFunc::new(c"nif_finalize_close", 1, nif_finalize_close, IO),
];

// Port of erts/emulator/nifs/common/prim_socket_nif.c:19212
// (`ERL_NIF_INIT(prim_socket, esock_funcs, on_load, NULL, NULL, NULL)`), OTP-29.1.1.
static ENTRY: ErlNifEntry = ErlNifEntry::new(c"prim_socket", &NIF_FUNCS, Some(on_load), None, None);

/// `prim_socket_nif_init`: the entry of the static `prim_socket` library.
// Port of erts/emulator/beam/erl_nif.h:403-404 (ERL_NIF_INIT_DECL with STATIC_ERLANG_NIF),
// OTP-29.1.1.
pub fn prim_socket_nif_init() -> &'static ErlNifEntry {
    &ENTRY
}

// Port of erts/emulator/nifs/common/prim_socket_nif.c:18785-19201 (on_load), OTP-29.1.1.
extern "C" fn on_load(env: *mut ErlNifEnv, priv_data: *mut *mut c_void, info: Term) -> c_int {
    super::atoms::init(env);
    let init = ErlNifResourceTypeInit::with_stop_and_down(
        Some(raw::esock_dtor),
        Some(raw::esock_stop),
        Some(raw::esock_down),
    );
    let kind = arinsal_nif::enif_open_resource_type_x(
        env,
        c"sockets".as_ptr(),
        &init,
        ERL_NIF_RT_CREATE,
        std::ptr::null_mut(),
    );
    SOCKET_RESOURCE_TYPE.store(kind, Ordering::Release);
    raw::put_priv(priv_data, std::ptr::null_mut());
    if !super::esock_load_info(env, info) {
        return 1; // Failure - no registry pid
    }
    i32::from(kind.is_null())
}

extern "C" fn nif_info(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    super::options::nif_info(env, raw::args(argc, argv))
}
extern "C" fn nif_supports(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    super::supports::nif_supports(env, raw::args(argc, argv))
}
extern "C" fn nif_command(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    super::options::nif_command(env, raw::args(argc, argv))
}
extern "C" fn nif_open(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    super::nif_open(env, raw::args(argc, argv))
}
extern "C" fn nif_bind(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    super::connection::nif_bind(env, raw::args(argc, argv))
}
extern "C" fn nif_connect(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    super::connection::nif_connect(env, raw::args(argc, argv))
}
extern "C" fn nif_listen(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    super::connection::nif_listen(env, raw::args(argc, argv))
}
extern "C" fn nif_accept(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    super::connection::nif_accept(env, raw::args(argc, argv))
}
extern "C" fn nif_peeloff(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    raise_notsup(env, raw::args(argc, argv))
}
extern "C" fn nif_send(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    super::syncio::nif_send(env, raw::args(argc, argv))
}
extern "C" fn nif_sendto(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    super::syncio::nif_sendto(env, raw::args(argc, argv))
}
extern "C" fn nif_sendmsg(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    super::syncio::nif_sendmsg(env, raw::args(argc, argv))
}
extern "C" fn nif_sendv(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    super::syncio::nif_sendv(env, raw::args(argc, argv))
}
extern "C" fn nif_sendfile(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    super::sendfile::nif_sendfile(env, raw::args(argc, argv))
}
extern "C" fn nif_recv(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    super::syncio::nif_recv(env, raw::args(argc, argv))
}
extern "C" fn nif_recvfrom(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    super::syncio::nif_recvfrom(env, raw::args(argc, argv))
}
extern "C" fn nif_recvmsg(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    super::syncio::nif_recvmsg(env, raw::args(argc, argv))
}
extern "C" fn nif_close(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    super::lifecycle::nif_close(env, raw::args(argc, argv))
}
extern "C" fn nif_shutdown(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    super::connection::nif_shutdown(env, raw::args(argc, argv))
}
extern "C" fn nif_setopt(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    super::options::nif_setopt(env, raw::args(argc, argv))
}
extern "C" fn nif_getopt(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    super::options::nif_getopt(env, raw::args(argc, argv))
}
extern "C" fn nif_sockname(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    super::connection::nif_sockname(env, raw::args(argc, argv))
}
extern "C" fn nif_socknames(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    raise_notsup(env, raw::args(argc, argv))
}
extern "C" fn nif_peername(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    super::connection::nif_peername(env, raw::args(argc, argv))
}
extern "C" fn nif_peernames(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    raise_notsup(env, raw::args(argc, argv))
}
extern "C" fn nif_ioctl(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    super::ioctl::nif_ioctl(env, raw::args(argc, argv))
}
extern "C" fn nif_cancel(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    super::lifecycle::nif_cancel(env, raw::args(argc, argv))
}
extern "C" fn nif_finalize_close(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    super::lifecycle::nif_finalize_close(env, raw::args(argc, argv))
}

/// `enif_raise_exception(env, MKA(env, "notsup"))`: the `#else` branch of the SCTP-only
/// NIFs (`HAVE_SCTP` undefined).
fn raise_notsup(env: *mut ErlNifEnv, _argv: &[Term]) -> Term {
    let reason = arinsal_nif::enif_make_atom_len(env, c"notsup".as_ptr(), 6);
    arinsal_nif::enif_raise_exception(env, reason)
}
