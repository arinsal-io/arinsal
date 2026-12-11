// Port of erts/emulator/sys/unix/erl_child_setup.c and the forker protocol of
// erts/emulator/sys/unix/sys_drivers.c (forker_start, spawn_start), OTP-29.1.1.
//
//! `erl_child_setup`: the process that forks every OS port child, and the frames the forker
//! port and the spawn ports exchange with it.

use arinsal_term::{ExitMode, erts_exit};
use rustix::fd::{AsRawFd, OwnedFd, RawFd};
use std::ffi::CString;
use std::io;

const START: u32 = 0;
const GO: u32 = 2;
const SIGCHLD: u32 = 3;
const ACK: u32 = 4;
const FRAME_LEN: usize = 32;
/// `THE_NON_VALUE` in a Start `port_id` when the spawn port does not want exit status. No
/// port id word is zero.
const NO_PORT_ID: u64 = 0;

/// `proto->u.start` of spawn_start: a Start request carrying `ofd[0]`, `ifd[1]` and
/// `stderrfd` and, when the exit status is wanted, the port id the forker's SigChld names.
/// The descriptors belong to the request from now on.
pub(crate) fn start_frame(fds: [RawFd; 3], port_id: Option<arinsal_term::Term>) -> [u8; FRAME_LEN] {
    let mut frame = [0u8; FRAME_LEN];
    frame[0..4].copy_from_slice(&START.to_ne_bytes());
    frame[8..16].copy_from_slice(
        &port_id
            .map_or(NO_PORT_ID, arinsal_term::Term::tagged_word)
            .to_ne_bytes(),
    );
    for (index, fd) in fds.into_iter().enumerate() {
        let offset = 16 + index * std::mem::size_of::<i32>();
        frame[offset..offset + 4].copy_from_slice(&fd.to_ne_bytes());
    }
    frame
}

/// `proto->u.start.fds` of a Start request.
pub(crate) fn start_fds(frame: &[u8; FRAME_LEN]) -> [RawFd; 3] {
    std::array::from_fn(|index| {
        let offset = 16 + index * std::mem::size_of::<i32>();
        i32::from_ne_bytes(frame[offset..offset + 4].try_into().unwrap())
    })
}

/// `proto->u.start.port_id` of a Start request: `None` for `THE_NON_VALUE`.
pub(crate) fn start_port_id(frame: &[u8; FRAME_LEN]) -> Option<arinsal_term::Term> {
    port_id_of(u64::from_ne_bytes(frame[8..16].try_into().unwrap()))
}

/// The port id word a frame carries (`ErtsSysPortId`); `None` for `THE_NON_VALUE`.
fn port_id_of(word: u64) -> Option<arinsal_term::Term> {
    arinsal_term::Term::from_immed_word(word).filter(|term| term.is_port())
}

/// `proto->u.sigchld`: the port that wants the exit status and the raw wait status (or the
/// errno of a Start request the forker could not take).
pub(crate) struct SigChld {
    pub(crate) port_id: Option<arinsal_term::Term>,
    pub(crate) status: i32,
}

/// A SigChld frame (forker_sigchld).
pub(crate) fn sigchld_frame(port_id: arinsal_term::Term, error: i32) -> [u8; FRAME_LEN] {
    let mut frame = [0u8; FRAME_LEN];
    frame[0..4].copy_from_slice(&SIGCHLD.to_ne_bytes());
    frame[8..16].copy_from_slice(&port_id.tagged_word().to_ne_bytes());
    frame[16..20].copy_from_slice(&error.to_ne_bytes());
    frame
}

/// Decode a SigChld frame; `None` for any other frame.
pub(crate) fn parse_sigchld(frame: &[u8]) -> Option<SigChld> {
    let frame: &[u8; FRAME_LEN] = frame.try_into().ok()?;
    (u32::from_ne_bytes(frame[0..4].try_into().unwrap()) == SIGCHLD).then(|| SigChld {
        port_id: port_id_of(u64::from_ne_bytes(frame[8..16].try_into().unwrap())),
        status: i32::from_ne_bytes(frame[16..20].try_into().unwrap()),
    })
}

/// Length of a forker protocol frame (`ErtsSysForkerProto`).
pub(crate) const FORKER_FRAME_LEN: usize = FRAME_LEN;

/// A parsed `Go` frame: the child's OS pid, or the errno of a failed fork.
pub(crate) enum Go {
    Pid(u32),
    Errno(i32),
}

/// Decode the forker's reply to a start request.
// Port of erts/emulator/sys/unix/sys_drivers.c (`ready_input`, `dd->pid == 0` branch), OTP-29.1.1.
pub(crate) fn parse_go(frame: &[u8; FRAME_LEN]) -> io::Result<Go> {
    if u32::from_ne_bytes(frame[0..4].try_into().unwrap()) != GO {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid forker response",
        ));
    }
    let os_pid = i32::from_ne_bytes(frame[8..12].try_into().unwrap());
    let errno = i32::from_ne_bytes(frame[12..16].try_into().unwrap());
    Ok(if os_pid < 0 {
        Go::Errno(errno.max(1))
    } else {
        Go::Pid(os_pid as u32)
    })
}

/// The acknowledgement frame the port sends after `Go` (`ErtsSysForkerProtoAction_Ack`).
pub(crate) fn ack_frame() -> [u8; FRAME_LEN] {
    let mut ack = [0u8; FRAME_LEN];
    ack[0..4].copy_from_slice(&ACK.to_ne_bytes());
    ack
}

/// Start `erl_child_setup` with a unix domain socket to it (forker_start): the parent's end
/// of the socket.
// Port of erts/emulator/sys/unix/sys_drivers.c (`forker_start`), OTP-29.1.1.
pub(crate) fn start() -> OwnedFd {
    let Some(mut bindir) = crate::erl_osenv::get(b"BINDIR") else {
        eprintln!("Environment variable BINDIR is not set\r");
        crate::erts_exit(1);
    };
    if bindir.len() >= libc::PATH_MAX as usize {
        eprintln!("Value of environment variable BINDIR is too large\r");
        crate::erts_exit(1);
    }
    if bindir.first() != Some(&b'/') {
        eprintln!("Environment variable BINDIR does not contain an absolute path\r");
        crate::erts_exit(1);
    }
    bindir.extend_from_slice(b"/erl_child_setup");
    let executable = CString::new(bindir).expect("OS environment values have no embedded NUL");
    let max_files = CString::new(crate::erl_poll::erts_poll_max_fds().to_string())
        .expect("a decimal descriptor limit has no NUL");
    // forker_start: socketpair(AF_UNIX, SOCK_STREAM, 0, fds) — no cloexec before fork.
    let (parent_fd, helper_fd) = crate::port::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0)
        .unwrap_or_else(|error| {
            let errno = error.raw_os_error().expect("socketpair returns errno");
            erts_exit(
                ExitMode::Abort,
                &format!("Could not open unix domain socket in spawn_init: {errno}"),
            )
        });
    crate::port::forker_fork_exec(&executable, helper_fd.as_raw_fd(), &max_files);
    // Parent: close(fds[1]).
    drop(helper_fd);
    if crate::port::stdio_is_tty()
        && let Err(error) = crate::port::write_tty_mode(parent_fd.as_raw_fd())
    {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            eprintln!("erl_child_setup closed\r");
            crate::erts_exit(0);
        }
        let errno = error.raw_os_error().expect("tty mode write returns errno");
        erts_exit(
            ExitMode::Abort,
            &format!("Could not write tty mode to domain socket in spawn_init: {errno}"),
        );
    }
    parent_fd
}
