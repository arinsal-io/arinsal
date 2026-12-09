//! The reaper fork: the crate's only unsafe code.
// Port of erts/emulator/sys/unix/erl_child_setup.c (main: closefrom, SIGTERM ignored;
// handle_sigchld/main loop: waitpid, then the pid and status sent to beam over its pipe),
// OTP-29.1.1.

use std::io;
use std::os::fd::RawFd;
use std::os::unix::process::CommandExt as _;
use std::process::Command;

/// Make the process `command` spawns the reaper of the program `command` runs: before the exec
/// it forks, the fork continues into the exec, and the spawned process waits for it and writes
/// the fork's pid and then its wait status, each a native-endian `i32`, to `status`.
pub(crate) fn reap_through_fork(command: &mut Command, status: RawFd) {
    // SAFETY: `reaper_fork` runs in the forked child of a possibly multi-threaded process before
    // its exec and calls only async-signal-safe functions (sigaction, fork, getppid, getsid, setsid,
    // getpgrp, setpgid, close_range or close, write, waitpid, _exit); it allocates nothing and takes no lock.
    unsafe { command.pre_exec(move || reaper_fork(status)) };
}

fn reaper_fork(status: RawFd) -> io::Result<()> {
    let errno = || io::Error::last_os_error().raw_os_error();
    // SAFETY: see `reap_through_fork`. `action` is a plain C struct, valid zeroed; every
    // descriptor and buffer passed to close/write/waitpid is this process's own.
    unsafe {
        // A test process that hosts the node ignores SIGCHLD (sys.c erts_sys_unix_later_init)
        // and the ignored disposition is inherited: the kernel would reap the program before the
        // reaper's waitpid. The program gets the default disposition too, as the children of
        // erl_child_setup do.
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = libc::SIG_DFL;
        if libc::sigaction(libc::SIGCHLD, &action, std::ptr::null_mut()) == -1 {
            return Err(io::Error::last_os_error());
        }
        let pid = libc::fork();
        if pid == -1 {
            return Err(io::Error::last_os_error());
        }
        if pid == 0 {
            // A session or process group the `Command` asked for (`setsid`, `process_group(0)`)
            // was made for the reaper; the program is the one it is for, as erl_child_setup's
            // children call setsid themselves.
            let reaper = libc::getppid();
            if libc::getsid(0) == reaper {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
            } else if libc::getpgrp() == reaper && libc::setpgid(0, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            return Ok(());
        }
        // erl_child_setup ignores SIGTERM: a signal sent to every process of a group or a
        // container must not take the program's status away with the reaper.
        action.sa_sigaction = libc::SIG_IGN;
        libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut());
        // erl_child_setup's closefrom: the exec-error pipe of the spawning `Command` and every
        // other descriptor inherited from the test process (other children's pipe ends, this
        // program's stdio) must close when the program execs or exits, not with the reaper.
        let keep = status as libc::c_uint;
        #[cfg(target_os = "linux")]
        {
            if keep > 0 {
                libc::close_range(0, keep - 1, 0);
            }
            libc::close_range(keep + 1, libc::c_uint::MAX, 0);
        }
        #[cfg(not(target_os = "linux"))]
        for fd in (0..libc::getdtablesize()).filter(|&fd| fd as libc::c_uint != keep) {
            libc::close(fd);
        }
        let write_all = |bytes: [u8; 4]| {
            let mut written = 0;
            while written < bytes.len() {
                let n = libc::write(
                    status,
                    bytes[written..].as_ptr().cast(),
                    bytes.len() - written,
                );
                if n > 0 {
                    written += n as usize;
                } else if n == 0 || errno() != Some(libc::EINTR) {
                    libc::_exit(1);
                }
            }
        };
        write_all(pid.to_ne_bytes());
        let mut wait_status: libc::c_int = 0;
        while libc::waitpid(pid, &mut wait_status, 0) != pid {
            if errno() != Some(libc::EINTR) {
                libc::_exit(1);
            }
        }
        write_all(wait_status.to_ne_bytes());
        libc::_exit(0);
    }
}

/// Ignore SIGCHLD in this test process, as the node does once it boots.
#[cfg(test)]
pub(crate) fn ignore_sigchld() {
    // SAFETY: `action` is a plain C struct, valid zeroed; SIG_IGN installs no handler.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = libc::SIG_IGN;
        assert_eq!(
            libc::sigaction(libc::SIGCHLD, &action, std::ptr::null_mut()),
            0
        );
    }
}
