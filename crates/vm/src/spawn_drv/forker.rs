// Port of erts/emulator/sys/unix/sys_drivers.c (the forker driver: erl_sys_late_init,
// forker_start, forker_stop, forker_deq, forker_sigchld, forker_ready_input,
// forker_ready_output, forker_control), OTP-29.1.1.
//
//! The `spawn_forker` driver: port zero of the node, owning the unix domain socket to
//! `erl_child_setup`. Start requests reach it as asynchronous controls from spawn ports and
//! wait in its driver queue until the socket takes them; the forker's SigChld replies are its
//! input, handed to the spawn port they name as an asynchronous control.

use std::os::fd::{IntoRawFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use crate::drv::{NativeDriver, Port, SELECT_READ, SELECT_USE, SELECT_WRITE};

use super::sys;
use crate::VmError;
use crate::child_setup::{FORKER_FRAME_LEN, SigChld};

// Port of erts/emulator/sys/unix/sys_drivers.c (forker_port), OTP-29.1.1.
static FORKER_PORT: OnceLock<arinsal_term::Term> = OnceLock::new();

/// `ERTS_FORKER_DRV_CONTROL_MAGIC_NUMBER` (sys.h).
const FORKER_DRV_CONTROL_MAGIC_NUMBER: u32 = 0x050a_7800;

/// `forker_driver_entry`, set up as `forker_driver` by `erts_init_io`.
// Port of erts/emulator/sys/unix/sys_drivers.c:284-309 (forker_driver_entry), OTP-29.1.1.
pub(crate) static FORKER_DRIVER_ENTRY: crate::drv::NativeEntry = crate::drv::NativeEntry {
    name: "spawn_forker",
    flags: 0,
    init: None,
    driver: &Forker,
};

/// The forker port's driver data: `forker_fd` and the `first_call` of forker_control.
struct ForkerData {
    fd: RawFd,
    first_call: AtomicBool,
}

/// Port of sys_drivers.c:170 (erl_sys_late_init): open the forker port, `forker_start`
/// starting `erl_child_setup`. The node's first port, so its id is zero.
pub(crate) fn open_forker() -> Result<(), VmError> {
    let id =
        crate::port::open_sys_driver_port(crate::drv::io::forker_driver(), "forker", |port| {
            // Port of sys_drivers.c:1589 (forker_start).
            // erts never waits for erl_child_setup: it exits on end of file of its socket when
            // the node's OS process ends.
            let fd = crate::child_setup::start()
                .map_err(|error| VmError::Load(format!("cannot start erl_child_setup: {error}")))?
                .into_raw_fd();
            sys::set_nonblocking(fd);
            port.start_native(Arc::new(ForkerData {
                fd,
                first_call: AtomicBool::new(true),
            }));
            Ok(())
        })?;
    FORKER_PORT
        .set(id)
        .map_err(|_| VmError::Unsupported("forker port already open".into()))
}

/// `erl_drv_port_control(forker_port, ERTS_FORKER_DRV_CONTROL_MAGIC_NUMBER, proto)` of
/// spawn_start: hand a Start request to the forker port. `false` when the forker port is
/// gone; the caller then closes the child's ends of the pipes.
pub(crate) fn request_start(proto: [u8; FORKER_FRAME_LEN]) -> bool {
    FORKER_PORT.get().is_some_and(|&id| {
        crate::port::erts_port()
            .lookup_with_unmanaged_refc(id, |handle| {
                handle.port_control_async(FORKER_DRV_CONTROL_MAGIC_NUMBER, proto.to_vec())
            })
            .unwrap_or(false)
    })
}

/// Port of sys_drivers.c:1703 (forker_deq): close the descriptors the request handed over,
/// then drop it from the queue; the bytes left.
fn forker_deq(port: &Port, proto: &[u8; FORKER_FRAME_LEN]) -> usize {
    let fds = crate::child_setup::start_fds(proto);
    sys::close(fds[0]);
    sys::close(fds[1]);
    if fds[1] != fds[2] {
        sys::close(fds[2]);
    }
    port.deq(FORKER_FRAME_LEN).unwrap_or(0)
}

/// Port of sys_drivers.c:1713 (forker_sigchld): an asynchronous control of the spawn port
/// `port_id`, as `command` is already the spawn driver's output.
fn forker_sigchld(port_id: Option<arinsal_term::Term>, error: i32) {
    // erl_drv_port_control of THE_NON_VALUE finds no port.
    let Some(port_id) = port_id else {
        return;
    };
    crate::port::erts_port().lookup_with_unmanaged_refc(port_id, |handle| {
        handle.port_control_async(
            super::SPAWN_DRV_CONTROL_MAGIC_NUMBER,
            crate::child_setup::sigchld_frame(port_id, error).to_vec(),
        );
    });
}

struct Forker;

impl NativeDriver for Forker {
    // Port of sys_drivers.c:1697 (forker_stop): nothing; the port was closed by the user.
    fn stop(&self, _port: &Port) {}

    // Port of sys_drivers.c:1728 (forker_ready_input), without FORKER_PROTO_START_ACK.
    fn ready_input(&self, port: &Port, fd: i32) {
        if port.native_data::<ForkerData>().is_none() {
            return;
        }
        let mut proto = [0u8; FORKER_FRAME_LEN];
        match sys::read(fd, &mut proto) {
            Err(errno) if errno == libc::EAGAIN || errno == libc::EINTR => {}
            Err(errno) => crate::natives::node::erts_exit_dump(&format!(
                "Failed to read from erl_child_setup: {errno}"
            )),
            Ok(0) => crate::natives::node::erts_exit_dump("erl_child_setup closed"),
            Ok(_) => {
                if let Some(SigChld { port_id, status }) = crate::child_setup::parse_sigchld(&proto)
                {
                    forker_sigchld(port_id, status);
                }
            }
        }
    }

    // Port of sys_drivers.c:1768 (forker_ready_output), without FORKER_PROTO_START_ACK.
    fn ready_output(&self, port: &Port, fd: i32) {
        if port.native_data::<ForkerData>().is_none() {
            return;
        }
        let mut loops = 10;
        while port.sizeq() > 0 && {
            loops -= 1;
            loops > 0
        } {
            let mut proto = [0u8; FORKER_FRAME_LEN];
            port.peek_head(&mut proto);
            if let Err(errno) = sys::uds_write(fd, &proto, &crate::child_setup::start_fds(&proto)) {
                if errno == libc::EAGAIN || errno == libc::EINTR {
                    return;
                } else if errno == libc::EMFILE {
                    forker_sigchld(crate::child_setup::start_port_id(&proto), errno);
                    if forker_deq(port, &proto) == 0 {
                        port.select(fd, SELECT_WRITE, false);
                    }
                    return;
                }
                crate::natives::node::erts_exit_dump(&format!(
                    "Failed to write to erl_child_setup: {errno}"
                ));
            }
            if forker_deq(port, &proto) == 0 {
                port.select(fd, SELECT_WRITE, false);
            }
        }
    }

    // Port of sys_drivers.c:1802 (forker_control).
    fn control(&self, port: &Port, command: u32, buf: &[u8]) -> Option<crate::drv::ControlReply> {
        if command != FORKER_DRV_CONTROL_MAGIC_NUMBER {
            return None;
        }
        let data = port.native_data::<ForkerData>()?;
        let proto: [u8; FORKER_FRAME_LEN] = buf.try_into().ok()?;
        let done = Some(crate::drv::ControlReply::List(Vec::new().into()));
        if data.first_call.swap(false, Ordering::AcqRel) {
            // Do driver_select here when schedulers and their pollsets have started.
            port.select(data.fd, SELECT_READ | SELECT_USE, true);
        }
        port.enq(&proto);
        if port.sizeq() > FORKER_FRAME_LEN {
            return done;
        }
        if let Err(errno) = sys::uds_write(data.fd, &proto, &crate::child_setup::start_fds(&proto))
        {
            if errno == libc::EAGAIN || errno == libc::EINTR {
                port.select(data.fd, SELECT_WRITE | SELECT_USE, true);
                return done;
            } else if errno == libc::EMFILE {
                forker_sigchld(crate::child_setup::start_port_id(&proto), errno);
                forker_deq(port, &proto);
                return done;
            }
            crate::natives::node::erts_exit_dump(&format!(
                "Failed to write to erl_child_setup: {errno}"
            ));
        }
        forker_deq(port, &proto);
        done
    }
}
