//! Unix implementations of the OTP 29.1.1 `prim_socket` and `prim_net` NIFs.
//!
//! `prim_socket` is a static NIF library (`ERL_NIF_INIT(prim_socket, ...)`):
//! [`prim_socket_nif_init`] is the `erts_static_nif_tab` entry. A socket is a resource:
//! a magic reference whose payload is the descriptor, and whose destructor runs when the
//! last reference to it is released. The NIFs call `enif_select_x`, `enif_send` and
//! `enif_monitor_process` of the emulator with their own environment, as
//! prim_socket_nif.c does. No socket call waits for readiness on a scheduler thread.
//!
//! `prim_net` still binds through the name-matched `lookup` path until its own static
//! library lands.
#[cfg(test)]
use arinsal_term_test_symbols as _;

use arinsal_etf::OwnedTerm as O;

mod net;
pub use net::{servbyname, servbyport};
mod socket;
pub use socket::prim_socket_nif_init;
mod net_nif;
pub use net_nif::prim_net_nif_init;
mod raw;

/// `ERL_NIF_SELECT_STOP_CALLED`: the stop callback ran directly.
pub const SELECT_STOP_CALLED: i32 = 1 << 0;
/// `ERL_NIF_SELECT_STOP_SCHEDULED`: the stop callback runs later.
pub const SELECT_STOP_SCHEDULED: i32 = 1 << 1;
/// `ERL_NIF_SELECT_INVALID_EVENT`.
pub const SELECT_INVALID_EVENT: i32 = 1 << 2;
/// `ERL_NIF_SELECT_FAILED`.
pub const SELECT_FAILED: i32 = 1 << 3;
/// `ERL_NIF_SELECT_READ_CANCELLED`: a pending read selection was cancelled.
pub const SELECT_READ_CANCELLED: i32 = 1 << 4;
/// `ERL_NIF_SELECT_WRITE_CANCELLED`: a pending write selection was cancelled.
pub const SELECT_WRITE_CANCELLED: i32 = 1 << 5;

/// Raise `error:Reason` from a `prim_socket` NIF, like `enif_raise_exception`.
pub(crate) fn raise(reason: O) -> socket::Fail {
    socket::Fail::Raise(reason)
}

pub(crate) fn atom(s: &str) -> O {
    O::atom(s)
}
pub(crate) fn pair(a: O, b: O) -> O {
    O::tuple(vec![a, b])
}
pub(crate) fn ok(v: O) -> O {
    pair(atom("ok"), v)
}
pub(crate) fn error(s: &str) -> O {
    pair(atom("error"), atom(s))
}
pub(crate) fn map(entries: &[(&str, O)]) -> O {
    O::Map(entries.iter().map(|(k, v)| (atom(k), v.clone())).collect())
}
pub(crate) fn field<'a>(map: &'a O, key: &str) -> Option<&'a O> {
    let O::Map(entries) = map else { return None };
    entries
        .iter()
        .find_map(|(k, v)| (k == &atom(key)).then_some(v))
}
pub(crate) fn name(value: &O) -> Option<&str> {
    if let O::Atom(s) = value {
        Some(s)
    } else {
        None
    }
}
pub(crate) fn number(value: &O) -> Option<i64> {
    if let O::Int(n) = value {
        Some(*n)
    } else {
        None
    }
}
pub(crate) fn list(value: &O) -> Option<&[O]> {
    match value {
        O::Nil => Some(&[]),
        O::List { elems, tail } if **tail == O::Nil => Some(elems),
        _ => None,
    }
}
pub(crate) fn errno(code: i32) -> O {
    error(&arinsal_drv::errno_id(code))
}
pub(crate) fn last_error() -> O {
    errno(
        std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EINVAL),
    )
}

pub(crate) fn notsup() -> socket::Fail {
    socket::Fail::Raise(atom("notsup"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errno_atoms_cover_the_erts_table() {
        for (code, text) in [
            (libc::ECONNABORTED, "econnaborted"),
            (libc::ENETDOWN, "enetdown"),
            (libc::EHOSTDOWN, "ehostdown"),
            // Where EOPNOTSUPP equals ENOTSUP (Linux) erl_errno_id names it by the first case.
            (
                libc::EOPNOTSUPP,
                if libc::EOPNOTSUPP == libc::ENOTSUP {
                    "enotsup"
                } else {
                    "eopnotsupp"
                },
            ),
            (libc::EMFILE, "emfile"),
            (libc::ENOENT, "enoent"),
            (libc::ECONNREFUSED, "econnrefused"),
        ] {
            assert_eq!(errno(code), error(text));
        }
        assert_eq!(errno(9999), error("errno_9999"));
    }
}
