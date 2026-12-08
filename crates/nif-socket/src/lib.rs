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
// The erts functions the unit-tested helpers reach are the VM's.
#[cfg(test)]
use arinsal_vm as _;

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

#[cfg(test)]
mod tests {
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
            assert_eq!(arinsal_drv::errno_id(code), text);
        }
        assert_eq!(arinsal_drv::errno_id(9999), "errno_9999");
    }
}
