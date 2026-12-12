// Port of erts/emulator/sys/unix/sys_drivers.c (the forker driver: erl_sys_late_init,
// forker_start, forker_stop, forker_deq, forker_sigchld, forker_ready_input,
// forker_ready_output, forker_control), OTP-29.1.1.
//
//! The `spawn_forker` driver: port zero of the node, owning the unix domain socket to
//! `erl_child_setup`. Start requests reach it as asynchronous controls from spawn ports and
//! wait in its driver queue until the socket takes them; the forker's SigChld replies are its
//! input, handed to the spawn port they name as an asynchronous control.

use arinsal_thr_progress::InitOnceStatic;
use std::os::fd::IntoRawFd;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use crate::drv::{DrvData, DrvPortPtr, ErlDrvEntry, Port, SELECT_READ, SELECT_USE, SELECT_WRITE};
use std::ffi::{c_char, c_uint, c_void};

use super::sys;
use crate::child_setup::{FORKER_FRAME_LEN, SigChld};

// Port of erts/emulator/sys/unix/sys_drivers.c (forker_port), OTP-29.1.1.
static FORKER_PORT: InitOnceStatic<arinsal_term::Term> =
    InitOnceStatic::with_value(arinsal_term::Term::NON_VALUE);

/// `ERTS_FORKER_DRV_CONTROL_MAGIC_NUMBER` (sys.h).
const FORKER_DRV_CONTROL_MAGIC_NUMBER: u32 = 0x050a_7800;

/// `forker_driver_entry`, set up as `forker_driver` by `erts_init_io`.
// Port of erts/emulator/sys/unix/sys_drivers.c:284-309 (forker_driver_entry), OTP-29.1.1.
pub(crate) static FORKER_DRIVER_ENTRY: ErlDrvEntry = ErlDrvEntry {
    start: Some(forker_start),
    stop: Some(forker_stop),
    ready_input: Some(forker_ready_input),
    ready_output: Some(forker_ready_output),
    driver_name: c"spawn_forker".as_ptr(),
    control: Some(forker_control),
    stop_select: Some(forker_stop_select),
    ..ErlDrvEntry::EMPTY
};

// Port of erts/emulator/sys/unix/sys_drivers.c (static int forker_fd), OTP-29.1.1.
static FORKER_FD: AtomicI32 = AtomicI32::new(-1);
// Port of erts/emulator/sys/unix/sys_drivers.c:1805 (forker_control: static int first_call),
// OTP-29.1.1.
static FIRST_CALL: AtomicBool = AtomicBool::new(true);

/// Port of sys_drivers.c:170 (erl_sys_late_init): open the forker port, `forker_start`
/// starting `erl_child_setup`. The node's first port, so its id is zero.
pub(crate) fn erl_sys_late_init() {
    // Ignore - we'll handle the write failure.
    crate::sys_signals::erl_sys_late_init_sigpipe();
    let mut opts = super::SysDriverOpts {
        ifd: 0,
        ofd: 0,
        packet_bytes: 0,
        use_stdio: true,
        redir_stderr: false,
        read_write: 0,
        exit_status: false,
        hide_window: false,
        overlapped_io: false,
        envir: crate::erl_osenv::ErlOsEnv::new(),
        argv: None,
        wd: None,
        spawn_type: super::ERTS_SPAWN_ANY,
        parallelism: crate::port::ERTS_PORT_PARALLELISM.load(Ordering::Relaxed),
        high_watermark: 8192,
        low_watermark: 8192 / 2,
        high_msgq_watermark: 0,
        low_msgq_watermark: 0,
        port_watermarks_set: false,
        msgq_watermarks_set: false,
    };
    let port = crate::port::io::erts_open_driver(
        crate::drv::io::forker_driver(),
        crate::Pid::from_data(0),
        b"forker".to_vec(),
        &mut opts,
    )
    .expect("the built-in forker port opens during startup");
    // erts_mtx_unlock(port->lock).
    drop(port);
    // Need to be called after forker has been started.
    crate::sys_signals::erts_sys_unix_later_init();
}

/// `erl_drv_port_control(forker_port, ERTS_FORKER_DRV_CONTROL_MAGIC_NUMBER, proto)` of
/// spawn_start: hand a Start request to the forker port. `false` when the forker port is
/// gone; the caller then closes the child's ends of the pipes.
pub(crate) fn request_start(proto: [u8; FORKER_FRAME_LEN]) -> bool {
    crate::port::port_tab_lookup_with_unmanaged_refc(*FORKER_PORT.get(), |handle| {
        handle.port_control_async(FORKER_DRV_CONTROL_MAGIC_NUMBER, proto.to_vec())
    })
    .unwrap_or(false)
}

/// Port of sys_drivers.c:1703 (forker_deq): close the descriptors the request handed over,
/// then drop it from the queue; the bytes left.
fn forker_deq(port: Port, proto: &[u8; FORKER_FRAME_LEN]) -> usize {
    let fds = crate::child_setup::start_fds(proto);
    sys::close(fds[0]);
    sys::close(fds[1]);
    if fds[1] != fds[2] {
        sys::close(fds[2]);
    }
    port.driver_deq(FORKER_FRAME_LEN)
}

/// Port of sys_drivers.c:1713 (forker_sigchld): an asynchronous control of the spawn port
/// `port_id`, as `command` is already the spawn driver's output.
fn forker_sigchld(port_id: Option<arinsal_term::Term>, error: i32) {
    // erl_drv_port_control of THE_NON_VALUE finds no port.
    let Some(port_id) = port_id else {
        return;
    };
    crate::port::port_tab_lookup_with_unmanaged_refc(port_id, |handle| {
        handle.port_control_async(
            super::SPAWN_DRV_CONTROL_MAGIC_NUMBER,
            crate::child_setup::sigchld_frame(port_id, error).to_vec(),
        );
    });
}

// Port of sys_drivers.c:1589 (forker_start). erts never waits for erl_child_setup: it exits
// on end of file of its socket when the node's OS process ends.
// The driver data is the port itself (`return (ErlDrvData)port_num`).
extern "C" fn forker_start(port: DrvPortPtr, _name: *mut c_char, _opts: *mut c_void) -> DrvData {
    FORKER_PORT.init(crate::drv::drvport2port(port).id());
    let fd = crate::child_setup::start().into_raw_fd();
    FORKER_FD.store(fd, Ordering::Relaxed);
    sys::set_nonblocking(fd);
    port
}

// Port of sys_drivers.c:1697 (forker_stop): the port was closed by the user; nothing to free.
extern "C" fn forker_stop(_data: DrvData) {}

// Port of sys_drivers.c:1728 (forker_ready_input), without FORKER_PROTO_START_ACK.
extern "C" fn forker_ready_input(_data: DrvData, event: *mut c_void) {
    let fd = crate::drv::event_fd(event);
    let mut proto = [0u8; FORKER_FRAME_LEN];
    match sys::read(fd, &mut proto) {
        Err(errno) if errno == libc::EAGAIN || errno == libc::EINTR => {}
        Err(errno) => crate::natives::node::erts_exit_dump(&format!(
            "Failed to read from erl_child_setup: {errno}"
        )),
        Ok(0) => crate::natives::node::erts_exit_dump("erl_child_setup closed"),
        Ok(_) => {
            if let Some(SigChld { port_id, status }) = crate::child_setup::parse_sigchld(&proto) {
                forker_sigchld(port_id, status);
            }
        }
    }
}

// Port of sys_drivers.c:1768 (forker_ready_output), without FORKER_PROTO_START_ACK.
extern "C" fn forker_ready_output(data: DrvData, event: *mut c_void) {
    let port = crate::drv::drvport2port(data);
    let fd = crate::drv::event_fd(event);
    let mut loops = 10;
    while port.driver_sizeq() > 0 && {
        loops -= 1;
        loops > 0
    } {
        let (iov, _) = port.driver_peekq();
        let proto = crate::drv::mem::deref(iov)
            .expect("forker queue holds a complete request")
            .iov_base
            .cast::<[u8; FORKER_FRAME_LEN]>();
        let proto = crate::drv::mem::deref(proto).expect("forker request is queued");
        if let Err(errno) = sys::uds_write(fd, proto, &crate::child_setup::start_fds(proto)) {
            if errno == libc::EAGAIN || errno == libc::EINTR {
                return;
            } else if errno == libc::EMFILE {
                forker_sigchld(crate::child_setup::start_port_id(proto), errno);
                if forker_deq(port, proto) == 0 {
                    crate::drv::driver_select(port, fd, SELECT_WRITE, false);
                }
                return;
            }
            crate::natives::node::erts_exit_dump(&format!(
                "Failed to write to erl_child_setup: {errno}"
            ));
        }
        if forker_deq(port, proto) == 0 {
            crate::drv::driver_select(port, fd, SELECT_WRITE, false);
        }
    }
}

// Port of sys_drivers.c:1802 (forker_control).
extern "C" fn forker_control(
    data: DrvData,
    command: c_uint,
    buf: *mut c_char,
    len: usize,
    _rbuf: *mut *mut c_char,
    _rsize: usize,
) -> isize {
    if command != FORKER_DRV_CONTROL_MAGIC_NUMBER {
        return -1;
    }
    let port = crate::drv::drvport2port(data);
    let forker_fd = FORKER_FD.load(Ordering::Relaxed);
    let Ok(proto) = <[u8; FORKER_FRAME_LEN]>::try_from(crate::drv::control_bytes(buf, len)) else {
        return -1;
    };
    if FIRST_CALL.swap(false, Ordering::Relaxed) {
        // Do driver_select here when schedulers and their pollsets have started.
        crate::drv::driver_select(port, forker_fd, SELECT_READ | SELECT_USE, true);
    }
    port.driver_enq(&proto);
    if port.driver_sizeq() > FORKER_FRAME_LEN {
        return 0;
    }
    if let Err(errno) = sys::uds_write(forker_fd, &proto, &crate::child_setup::start_fds(&proto)) {
        if errno == libc::EAGAIN || errno == libc::EINTR {
            crate::drv::driver_select(port, forker_fd, SELECT_WRITE | SELECT_USE, true);
            return 0;
        } else if errno == libc::EMFILE {
            forker_sigchld(crate::child_setup::start_port_id(&proto), errno);
            forker_deq(port, &proto);
            return 0;
        }
        crate::natives::node::erts_exit_dump(&format!(
            "Failed to write to erl_child_setup: {errno}"
        ));
    }
    forker_deq(port, &proto);
    0
}

// Port of sys_drivers.c:1495 (stop_select).
extern "C" fn forker_stop_select(event: *mut c_void, _reserved: *mut c_void) {
    sys::close(crate::drv::event_fd(event));
}
