// Port of erts/emulator/sys/unix/sys_drivers.c (the spawn driver: spawn_start's driver data,
// stop, output, ready_input, ready_output, port_inp_failure, spawn_control, stop_select),
// OTP-29.1.1.
//
//! The `spawn` driver of erts on the generic port machinery: the pipes to the child are
//! selected with `driver_select`, readiness comes back as port tasks on the port's run queue,
//! and every read, write and end of input runs in a driver callback under the port lock.

use std::os::fd::RawFd;

use crate::drv::{DrvData, DrvPortPtr, ErlDrvEntry, Port, SELECT_READ, SELECT_USE, SELECT_WRITE};
use raw::FdData;
pub(crate) use raw::SysDriverData;
use std::ffi::{c_char, c_uint, c_void};

/// `MAX_VSIZE` of sys_drivers.c: entries handed to one `writev`.
const MAX_VSIZE: usize = 16;
/// `ERTS_SYS_READ_BUF_SZ`.
const READ_BUF_SZ: usize = 64 * 1024;
/// `ERL_DRV_FLAG_USE_PORT_LOCKING | ERL_DRV_FLAG_USE_INIT_ACK`.
const DRIVER_FLAGS: i32 = (1 << 0) | (1 << 3);

/// `spawn_driver_entry`, set up as `spawn_driver` by `erts_init_io`.
// Port of erts/emulator/sys/unix/sys_drivers.c:231-255 (spawn_driver_entry), OTP-29.1.1.
pub(crate) static SPAWN_DRIVER_ENTRY: ErlDrvEntry = ErlDrvEntry {
    start: Some(spawn_entry::spawn_start),
    stop: Some(spawn_entry::stop),
    output: Some(spawn_entry::output),
    ready_input: Some(spawn_entry::ready_input),
    ready_output: Some(spawn_entry::ready_output),
    driver_name: c"spawn".as_ptr(),
    control: Some(spawn_entry::spawn_control),
    driver_flags: DRIVER_FLAGS,
    stop_select: Some(spawn_entry::stop_select),
    ..ErlDrvEntry::EMPTY
};

/// `ERTS_SPAWN_DRIVER` (erl_sys_driver.h): `{spawn_driver, Command}`.
pub(crate) const ERTS_SPAWN_DRIVER: u32 = 1;
/// `ERTS_SPAWN_EXECUTABLE`: `{spawn_executable, FileName}`.
pub(crate) const ERTS_SPAWN_EXECUTABLE: u32 = 2;
/// `ERTS_SPAWN_ANY`: `{spawn, Command}`.
pub(crate) const ERTS_SPAWN_ANY: u32 = ERTS_SPAWN_DRIVER | ERTS_SPAWN_EXECUTABLE;
/// `DO_READ` / `DO_WRITE` of `opts->read_write`.
pub(crate) const DO_READ: u8 = 1;
pub(crate) const DO_WRITE: u8 = 2;

/// `SysDriverOpts`: what `open_port` hands `erts_open_driver` and the driver's `start`.
// Port of erts/emulator/beam/erl_sys_driver.h:47 (struct _SysDriverOpts), OTP-29.1.1.
pub(crate) struct SysDriverOpts {
    /// Input and output descriptors of an fd port.
    pub(crate) ifd: RawFd,
    pub(crate) ofd: RawFd,
    pub(crate) packet_bytes: usize,
    /// `DO_READ | DO_WRITE`.
    pub(crate) read_write: u8,
    pub(crate) use_stdio: bool,
    pub(crate) redir_stderr: bool,
    pub(crate) exit_status: bool,
    /// `hide` (Windows only).
    pub(crate) hide_window: bool,
    /// `overlapped_io` (Windows only).
    pub(crate) overlapped_io: bool,
    /// The environment of the port program: the global one merged with `{env, Env}`.
    pub(crate) envir: crate::erl_osenv::ErlOsEnv,
    /// `{args, Args}` / `{arg0, Arg0}`; a `None` entry is `erts_default_arg0` (the command).
    pub(crate) argv: Option<Vec<Option<Vec<u8>>>>,
    /// `{cd, Dir}`.
    pub(crate) wd: Option<Vec<u8>>,
    /// `ERTS_SPAWN_DRIVER` / `ERTS_SPAWN_EXECUTABLE` / `ERTS_SPAWN_ANY`.
    pub(crate) spawn_type: u32,
    /// `{parallelism, Bool}`, default `erts_port_parallelism`.
    pub(crate) parallelism: bool,
    /// `{busy_limits_port, ...}`: the output queue limits of the sys drivers.
    pub(crate) high_watermark: usize,
    pub(crate) low_watermark: usize,
    /// `{busy_limits_msgq, ...}`, applied by `erts_open_driver` when `msgq_watermarks_set`.
    pub(crate) high_msgq_watermark: usize,
    pub(crate) low_msgq_watermark: usize,
    pub(crate) port_watermarks_set: bool,
    pub(crate) msgq_watermarks_set: bool,
}

/// `(SysDriverOpts *) opts` of a `start` callback.
fn opts_of<'a>(opts: *mut c_void) -> &'a SysDriverOpts {
    crate::drv::mem::deref(opts.cast_const().cast::<SysDriverOpts>())
        .expect("erts_open_driver passes the sys drivers their SysDriverOpts")
}

/// `close_pipes(ifd, ofd)`.
fn close_pipes(ifd: [RawFd; 2], ofd: [RawFd; 2]) {
    sys::close(ifd[0]);
    sys::close(ifd[1]);
    sys::close(ofd[0]);
    sys::close(ofd[1]);
}

/// `errno = err; return ERL_DRV_ERROR_ERRNO;`.
fn error_errno(err: i32) -> DrvData {
    crate::sys_unix::set_errno(err);
    crate::drv::ERL_DRV_ERROR_ERRNO
}

/// `pipe(fds)` as two raw descriptors (`[read, write]`).
fn pipe() -> Result<[RawFd; 2], i32> {
    use std::os::fd::IntoRawFd;
    crate::port::pipe()
        .map(|(read, write)| [read.into_raw_fd(), write.into_raw_fd()])
        .map_err(|error| error.raw_os_error().unwrap_or(libc::EMFILE))
}

/// `FORKER_FLAG_*` of the command payload (erl_child_setup.h).
const FORKER_FLAG_USE_STDIO: i32 = 1 << 0;
const FORKER_FLAG_EXIT_STATUS: i32 = 1 << 1;
const FORKER_FLAG_DO_READ: i32 = 1 << 2;
const FORKER_FLAG_DO_WRITE: i32 = 1 << 3;
/// `CMD_LINE_PREFIX_STR`: a `spawn` command runs as `sh -c "exec Command"`.
const CMD_LINE_PREFIX_STR: &[u8] = b"exec ";

/// Create the pipes to the child, write the command payload for `erl_child_setup` into its
/// input, create the driver data and send the Start request with the child's ends of the
/// pipes to the forker port. The forker's `Go` (read by `ready_input`) acks the open.
// Port of erts/emulator/sys/unix/sys_drivers.c:574 (spawn_start), OTP-29.1.1.
fn spawn_start(port: Port, name: &[u8], opts: &SysDriverOpts) -> DrvData {
    let max_files = crate::erl_poll::erts_poll_max_fds();
    let ifd = match pipe() {
        Ok(ifd) => ifd,
        Err(err) => return error_errno(err),
    };
    // errno = EMFILE: the default of the next three conditions.
    if ifd[0] as usize >= max_files {
        sys::close(ifd[0]);
        sys::close(ifd[1]);
        return error_errno(libc::EMFILE);
    }
    let ofd = match pipe() {
        Ok(ofd) => ofd,
        Err(err) => {
            sys::close(ifd[0]);
            sys::close(ifd[1]);
            return error_errno(err);
        }
    };
    if ofd[1] as usize >= max_files {
        close_pipes(ifd, ofd);
        return error_errno(libc::EMFILE);
    }
    sys::set_nonblocking(ifd[0]);
    sys::set_nonblocking(ofd[1]);
    let stderrfd = if opts.redir_stderr {
        Ok(ifd[1])
    } else {
        sys::dup(2)
    };
    let stderrfd = match stderrfd {
        Ok(fd) if (fd as usize) < max_files => fd,
        Ok(fd) => {
            close_pipes(ifd, ofd);
            sys::close(fd);
            return error_errno(libc::EMFILE);
        }
        Err(err) => {
            close_pipes(ifd, ofd);
            return error_errno(err);
        }
    };
    // `cmd_line` without its NUL; `len` counts the NUL.
    let cmd_line = if opts.spawn_type == ERTS_SPAWN_EXECUTABLE {
        // erts leaves `stderrfd` open on this and the next two failures.
        if let Err(err) = sys::access_exec(name) {
            close_pipes(ifd, ofd);
            return error_errno(err);
        }
        name.to_vec()
    } else {
        // make the string suitable for giving to "sh"
        [CMD_LINE_PREFIX_STR, name].concat()
    };
    let cwd = match sys::getcwd() {
        Ok(cwd) => cwd,
        Err(err) => {
            close_pipes(ifd, ofd);
            return error_errno(err);
        }
    };
    if let Err(err) = write_command_payload(port, opts, &cmd_line, &cwd, ofd[1]) {
        close_pipes(ifd, ofd);
        return error_errno(err);
    }
    let dd = SysDriverData::create_driver_data(
        port,
        ifd[0],
        ofd[1],
        DO_WRITE | DO_READ,
        opts.exit_status,
        0,
        false,
        opts,
    );
    // Send ofd[0] + ifd[1] + stderrfd to the forker port.
    let proto = crate::child_setup::start_frame(
        [ofd[0], ifd[1], stderrfd],
        opts.exit_status.then(|| port.id()),
    );
    if !request_start(proto) {
        // The forker port has been killed: closing both ends makes open_port fail with
        // epipe.
        sys::close(ofd[0]);
        sys::close(ifd[1]);
    }
    // Negative descriptors are closed after the handshake.
    if opts.read_write & DO_READ == 0 {
        dd.ifd().expect("input pipe for handshake").negate_fd();
    }
    if opts.read_write & DO_WRITE == 0 {
        dd.ofd().expect("output pipe for handshake").negate_fd();
    }
    dd.drv_data()
}

/// The command payload of spawn_start: `buffsz`, the flags, the command line, the current
/// and the wanted directory, the environment and, for `spawn_executable`, the argument
/// vector, written to the child's input with one `writev`; what the pipe does not take is
/// queued for `ready_output`. `Err(errno)` when the write fails.
// Port of erts/emulator/sys/unix/sys_drivers.c:657-772 (spawn_start), OTP-29.1.1.
fn write_command_payload(
    port: Port,
    opts: &SysDriverOpts,
    cmd_line: &[u8],
    cwd: &[u8],
    ofd: RawFd,
) -> Result<(), i32> {
    let flags = (if opts.use_stdio {
        FORKER_FLAG_USE_STDIO
    } else {
        0
    }) | (if opts.exit_status {
        FORKER_FLAG_EXIT_STATUS
    } else {
        0
    }) | (if opts.read_write & DO_READ != 0 {
        FORKER_FLAG_DO_READ
    } else {
        0
    }) | (if opts.read_write & DO_WRITE != 0 {
        FORKER_FLAG_DO_WRITE
    } else {
        0
    });
    let nul: &[u8] = b"\0";
    let flags = flags.to_be_bytes();
    let cmd_line = [cmd_line, nul].concat();
    let cwd = [cwd, nul].concat();
    let wd = opts.wd.as_ref().map(|wd| [wd.as_slice(), nul].concat());
    let env_len = (opts.envir.len() as i32).to_be_bytes();
    // add_spawn_env_block: one `Key=Value\0` entry per variable in one block.
    let mut env_block = Vec::with_capacity(opts.envir.spawn_block_size());
    let mut env_ends = Vec::with_capacity(opts.envir.len());
    for (key, value) in opts.envir.iter() {
        env_block.extend_from_slice(key);
        env_block.push(b'=');
        env_block.extend_from_slice(value);
        env_block.push(0);
        env_ends.push(env_block.len());
    }
    // Only a spawn_executable carries its arguments; `erts_default_arg0` is the command.
    let argv = (opts.spawn_type == ERTS_SPAWN_EXECUTABLE).then(|| match &opts.argv {
        Some(argv) => argv
            .iter()
            .map(|arg| arg.as_ref().map(|arg| [arg.as_slice(), nul].concat()))
            .collect::<Vec<_>>(),
        None => vec![None],
    });
    let argv_len = argv.as_ref().map(|argv| (argv.len() as i32).to_be_bytes());
    let mut segments: Vec<&[u8]> = Vec::with_capacity(8 + env_ends.len());
    segments.extend([&flags[..], &cmd_line, &cwd]);
    if let Some(wd) = &wd {
        segments.push(wd);
    }
    segments.extend([nul, &env_len[..]]);
    let mut start = 0;
    for end in env_ends {
        segments.push(&env_block[start..end]);
        start = end;
    }
    if let (Some(argv), Some(argv_len)) = (&argv, &argv_len) {
        segments.push(argv_len);
        for arg in argv {
            segments.push(arg.as_deref().unwrap_or(&cmd_line));
        }
    }
    let buffsz = (segments.iter().map(|seg| seg.len()).sum::<usize>() as i32).to_ne_bytes();
    let iov = std::iter::once(&buffsz[..])
        .chain(segments)
        .map(std::io::IoSlice::new)
        .collect::<Vec<_>>();
    // We send the request to do the fork.
    let mut res = match sys::writev(ofd, &iov[..iov.len().min(MAXIOV)]) {
        Ok(n) => n,
        Err(err) if err == libc::EAGAIN || err == libc::EINTR => 0,
        Err(err) => return Err(err),
    };
    let total: usize = iov.iter().map(|seg| seg.len()).sum();
    if res < total {
        // We only wrote part of the command payload: enqueue the rest.
        for seg in &iov {
            if res >= seg.len() {
                res -= seg.len();
            } else {
                port.driver_enq(&seg[res..]);
                res = 0;
            }
        }
        crate::drv::driver_select(port, ofd, SELECT_WRITE | SELECT_USE, true);
    }
    Ok(())
}

/// `ERTS_SPAWN_DRV_CONTROL_MAGIC_NUMBER` (sys.h): the forker's SigChld for a spawn port.
pub(crate) const SPAWN_DRV_CONTROL_MAGIC_NUMBER: u32 = 0x04c7_6a00;

/// Port of sys_drivers.c:731 (spawn_control, ERTS_SPAWN_DRV_CONTROL_MAGIC_NUMBER).
fn spawn_control(port: Port, dd: SysDriverData, command: u32, buf: &[u8]) -> isize {
    if command != SPAWN_DRV_CONTROL_MAGIC_NUMBER {
        return -1;
    }
    let Some(status) = crate::child_setup::parse_sigchld(buf).map(|sigchld| sigchld.status) else {
        return -1;
    };
    dd.set_exit_status(status);
    if let Some(ofd) = dd.ofd() {
        crate::drv::driver_select(port, ofd.fd().abs(), SELECT_WRITE | SELECT_USE, true);
    }
    // erts calls ready_input directly: not every poll set reports an input event again on a
    // descriptor that already reported EOF.
    if let Some(ifd) = dd.ifd() {
        ready_input(port, dd, ifd.fd().abs());
    }
    0
}

/// The `ErlDrvEntry` callbacks of `spawn_driver_entry`; each runs with the port lock held.
// Port of erts/emulator/sys/unix/sys_drivers.c (spawn_start, stop, output, ready_input,
// ready_output, spawn_control, stop_select), OTP-29.1.1.
mod spawn_entry {
    use super::*;

    // Port of sys_drivers.c:574 (spawn_start).
    pub(super) extern "C" fn spawn_start(
        port: DrvPortPtr,
        name: *mut c_char,
        opts: *mut c_void,
    ) -> DrvData {
        let name = crate::drv::mem::cstr(name).map_or(&[][..], std::ffi::CStr::to_bytes);
        super::spawn_start(crate::drv::drvport2port(port), name, opts_of(opts))
    }

    // Port of sys_drivers.c:1039 (stop).
    pub(super) extern "C" fn stop(e: DrvData) {
        let dd = SysDriverData::from_drv_data(e);
        let port = dd.port();
        if let Some(ifd) = dd.ifd() {
            nbio_stop_fd(ifd);
            crate::drv::driver_select(port, ifd.fd().abs(), SELECT_USE, false);
        }
        if let Some(ofd) = dd.ofd().filter(|&ofd| Some(ofd) != dd.ifd()) {
            nbio_stop_fd(ofd);
            crate::drv::driver_select(port, ofd.fd().abs(), SELECT_USE, false);
        }
        dd.free();
    }

    // Port of sys_drivers.c:1140 (output).
    pub(super) extern "C" fn output(data: DrvData, buf: *mut c_char, len: usize) {
        let data = SysDriverData::from_drv_data(data);
        super::output(data.port(), data, crate::drv::output_bytes(buf, len));
    }

    // Port of sys_drivers.c:1267 (ready_input).
    pub(super) extern "C" fn ready_input(data: DrvData, event: *mut c_void) {
        let data = SysDriverData::from_drv_data(data);
        super::ready_input(data.port(), data, crate::drv::event_fd(event));
    }

    // Port of sys_drivers.c:1448 (ready_output).
    pub(super) extern "C" fn ready_output(data: DrvData, event: *mut c_void) {
        let data = SysDriverData::from_drv_data(data);
        super::ready_output(data.port(), data, crate::drv::event_fd(event));
    }

    // Port of sys_drivers.c:731 (spawn_control).
    pub(super) extern "C" fn spawn_control(
        data: DrvData,
        command: c_uint,
        buf: *mut c_char,
        len: usize,
        _rbuf: *mut *mut c_char,
        _rsize: usize,
    ) -> isize {
        let data = SysDriverData::from_drv_data(data);
        super::spawn_control(
            data.port(),
            data,
            command,
            crate::drv::control_bytes(buf, len),
        )
    }

    // Port of sys_drivers.c:1495 (stop_select).
    pub(super) extern "C" fn stop_select(event: *mut c_void, _reserved: *mut c_void) {
        sys::close(crate::drv::event_fd(event));
    }
}

/// Port of sys_drivers.c:1448 (ready_output).
fn ready_output(port: Port, dd: SysDriverData, fd: i32) {
    let (iov, vsize) = port.driver_peekq();
    if iov.is_null() {
        if dd.is_busy() {
            dd.set_busy(false);
            port.set_busy_port(false);
        }
        crate::drv::driver_select(port, fd, SELECT_WRITE, false);
        if dd.pid() > 0 && dd.ofd().is_some_and(|ofd| ofd.fd() < 0) {
            // Opened with `in`: the output pipe closes once the command was sent.
            crate::drv::driver_select(port, fd, SELECT_WRITE | SELECT_USE, false);
            dd.detach_output();
        }
        if dd.terminating() != 0 {
            port.driver_failure_atom(b"normal");
        }
        return;
    }
    let iov = crate::drv::mem::slice(iov, (vsize as usize).min(MAX_VSIZE));
    let n = crate::drv::mem::writev(fd, iov);
    if n > 0 {
        let left = port.driver_deq(n as usize);
        if left == usize::MAX {
            port.driver_failure_posix(libc::EINVAL);
            return;
        }
        if dd.is_busy() && left < dd.low_watermark() {
            dd.set_busy(false);
            port.set_busy_port(false);
        }
    } else if n < 0 {
        let errno = std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO);
        if errno != libc::EAGAIN && errno != libc::EINTR {
            crate::drv::driver_select(port, fd, SELECT_WRITE, false);
            port.driver_failure_posix(errno);
        }
    }
}

/// Port of sys_drivers.c:996 (nbio_stop_fd).
fn nbio_stop_fd(fdd: FdData) {
    fdd.clear();
    sys::set_blocking(fdd.fd().abs());
}

/// The packet header of `len` bytes: `put_int32(len, lb); lbp = lb + (4 - pb)`.
fn packet_header(len: usize, pb: usize) -> Vec<u8> {
    (len as u32).to_be_bytes()[4 - pb..].to_vec()
}

/// Port of sys_drivers.c:1140 (output).
fn output(port: Port, dd: SysDriverData, buf: &[u8]) {
    let pb = dd.packet_size();
    let len = buf.len();
    if (pb == 2 && len > 0xffff) || (pb == 1 && len > 0xff) || dd.pid() == 0 {
        port.driver_failure_posix(libc::EINVAL);
        return;
    }
    let header = packet_header(len, pb);
    let ofd = dd.ofd().map_or(-1, FdData::fd);
    let qsz = port.driver_sizeq();
    let qsz = if qsz != 0 {
        port.driver_enq(&header);
        port.driver_enq(buf);
        qsz + len + pb
    } else {
        let n = match sys::writev(
            ofd,
            &[std::io::IoSlice::new(&header), std::io::IoSlice::new(buf)],
        ) {
            Ok(n) if n == pb + len => return,
            Ok(n) => n,
            Err(errno) if errno == libc::EINTR || errno == libc::EAGAIN => 0,
            Err(errno) => {
                port.driver_failure_posix(errno);
                return;
            }
        };
        if n < pb {
            port.driver_enq(&header[n..]);
            port.driver_enq(buf);
        } else {
            port.driver_enq(&buf[n - pb..]);
        }
        crate::drv::driver_select(port, ofd, SELECT_WRITE | SELECT_USE, true);
        pb + len - n
    };
    if !dd.is_busy() && qsz >= dd.high_watermark() {
        dd.set_busy(true);
        port.set_busy_port(true);
    }
}

/// Port of sys_drivers.c:1205 (port_inp_failure): `res` is 0 for end of input, -1 for an
/// error `err`. A failure can run `stop` and free the driver data before returning.
fn port_inp_failure(port: Port, dd: SysDriverData, res: i32, err: i32) {
    if let Some(ifd) = dd.ifd() {
        crate::drv::driver_select(port, ifd.fd(), SELECT_READ | SELECT_WRITE, false);
        ifd.clear();
    }
    // sys_drivers.c:1217: the queue size under dd->blocking->pdl.
    if dd.blocking().is_some_and(|blocking| {
        let _pdl = blocking.pdl().lock();
        port.driver_sizeq() > 0
    }) {
        // Output is still being written by the async thread: fd_ready_async ends the port.
        dd.set_termination(if res == 0 { 2 } else { -err });
        return;
    }
    if res == 0 {
        // EOF before the child exited waits: spawn_control brings us back here.
        if dd.alive() != 1 {
            let exited = (dd.alive() == -1).then(|| dd.status());
            if let Some(status) = exited {
                // We need not be prepared for stopped/continued processes.
                let status = if libc::WIFSIGNALED(status) {
                    128 + libc::WTERMSIG(status)
                } else {
                    libc::WEXITSTATUS(status)
                };
                report_exit(port, i64::from(status));
            }
            port.driver_failure_eof();
        }
    } else if dd.ifd().is_some() {
        // `errno` is still `err` from the failed read unless the child's status replaces it.
        crate::sys_unix::set_errno(if dd.alive() == -1 { dd.status() } else { err });
        port.erl_drv_init_ack(crate::drv::ERL_DRV_ERROR_ERRNO);
    } else {
        port.driver_failure_posix(err);
    }
}

/// `driver_report_exit(port, status)` (io.c:5181).
fn report_exit(port: Port, status: i64) {
    crate::port::io::driver_report_exit(port, port.id(), status);
}

/// Port of sys_drivers.c:1267 (ready_input).
fn ready_input(port: Port, dd: SysDriverData, ready_fd: RawFd) {
    let packet_bytes = dd.packet_size();
    let Some(ifd) = dd.ifd() else {
        return;
    };
    if dd.pid() == 0 {
        // The OS pid comes from erl_child_setup first; spawn driver only.
        let mut frame = [0u8; crate::child_setup::FORKER_FRAME_LEN];
        match sys::read(ready_fd, &mut frame) {
            Err(errno) if errno == libc::EAGAIN || errno == libc::EINTR => return,
            Err(errno) => {
                port_inp_failure(port, dd, -1, errno);
                return;
            }
            Ok(0) => {
                // Child setup closed the pipe too early.
                port_inp_failure(port, dd, -1, libc::EPIPE);
                return;
            }
            Ok(n) if n < frame.len() => {
                port_inp_failure(port, dd, -1, libc::EPROTO);
                return;
            }
            Ok(_) => {}
        }
        match crate::child_setup::parse_go(&frame) {
            Ok(crate::child_setup::Go::Pid(pid)) => dd.set_pid(pid as i32),
            Ok(crate::child_setup::Go::Errno(errno)) => {
                dd.set_pid(-1);
                port_inp_failure(port, dd, -1, errno);
                return;
            }
            Err(error) => {
                dd.set_pid(-1);
                port_inp_failure(port, dd, -1, error.raw_os_error().unwrap_or(libc::EPROTO));
                return;
            }
        }
        let ack = crate::child_setup::ack_frame();
        let ofd = dd.ofd().expect("output pipe for handshake").fd();
        if port.driver_sizeq() > 0 {
            port.driver_enq(&ack);
        } else if let Err(errno) = sys::write(ofd.abs(), &ack)
            && (errno == libc::EAGAIN || errno == libc::EINTR)
        {
            port.driver_enq(&ack);
        }
        if ifd.fd() < 0 {
            crate::drv::driver_select(port, ready_fd, SELECT_READ | SELECT_USE, false);
            dd.detach_input();
        }
        if ofd < 0 || port.driver_sizeq() > 0 {
            // Select to close the descriptor, or to write the queue.
            crate::drv::driver_select(port, ofd.abs(), SELECT_WRITE | SELECT_USE, true);
        }
        port.erl_drv_set_os_pid(i64::from(dd.pid()));
        // erl_drv_init_ack(port_num, (ErlDrvData)dd).
        port.erl_drv_init_ack(dd.drv_data());
        return;
    }
    let remain = ifd.remain();
    if packet_bytes == 0 {
        raw::with_read_buffer(ready_fd, |result| match result {
            Err(errno) if errno == libc::EAGAIN || errno == libc::EINTR => {}
            Err(errno) => port_inp_failure(port, dd, -1, errno),
            Ok([]) => port_inp_failure(port, dd, 0, 0),
            Ok(bytes) => {
                port.driver_output(Some(bytes));
            }
        });
    } else if remain > 0 {
        // Read the rest of a split packet.
        match ifd.read_remaining(ready_fd) {
            Err(errno) if errno == libc::EAGAIN || errno == libc::EINTR => {}
            Err(errno) => port_inp_failure(port, dd, -1, errno),
            Ok(0) => port_inp_failure(port, dd, 0, 0),
            Ok(n) if n == remain as usize => ifd.output_packet(port),
            Ok(n) => ifd.advance(n),
        }
    } else if remain == 0 {
        raw::with_read_buffer(ready_fd, |result| match result {
            Err(errno) if errno == libc::EAGAIN || errno == libc::EINTR => {}
            Err(errno) => port_inp_failure(port, dd, -1, errno),
            Ok([]) => port_inp_failure(port, dd, 0, 0),
            Ok(bytes) => ready_input_packets(port, dd, ifd, packet_bytes, bytes),
        });
    }
}

// Port of erts/emulator/sys/unix/sys_drivers.c (ready_input, packet parsing), OTP-29.1.1.
fn ready_input_packets(
    port: Port,
    dd: SysDriverData,
    ifd: FdData,
    packet_bytes: usize,
    mut bytes: &[u8],
) {
    let psz = ifd.header_size();
    if bytes.len() < packet_bytes - psz {
        ifd.with_header(|header| header[psz..psz + bytes.len()].copy_from_slice(bytes));
        ifd.set_header_size(psz + bytes.len());
        return;
    }

    loop {
        let mut psz = ifd.header_size();
        let header = ifd.with_header(|header| {
            while !bytes.is_empty() && psz < packet_bytes {
                header[psz] = bytes[0];
                bytes = &bytes[1..];
                psz += 1;
            }
            *header
        });
        if psz < packet_bytes {
            ifd.set_header_size(psz);
            break;
        }
        ifd.set_header_size(0);
        let len = match packet_bytes {
            1 => usize::from(header[0]),
            2 => usize::from(u16::from_be_bytes([header[0], header[1]])),
            _ => u32::from_be_bytes(header) as usize,
        };
        if len <= bytes.len() {
            port.driver_output(Some(&bytes[..len]));
            bytes = &bytes[len..];
        } else {
            if !ifd.start_packet(len, bytes) {
                port_inp_failure(port, dd, -1, libc::ENOMEM);
            }
            break;
        }
    }
}

/// `fd_driver_entry`, set up as `fd_driver` by `erts_init_io`.
// Port of erts/emulator/sys/unix/sys_drivers.c:257-282 (fd_driver_entry), OTP-29.1.1.
pub(crate) static FD_DRIVER_ENTRY: ErlDrvEntry = ErlDrvEntry {
    start: Some(fd_entry::fd_start),
    stop: Some(fd_entry::fd_stop),
    output: Some(spawn_entry::output),
    ready_input: Some(fd_entry::ready_input),
    ready_output: Some(fd_entry::ready_output),
    driver_name: c"fd".as_ptr(),
    control: Some(fd_entry::fd_control),
    outputv: Some(fd_entry::outputv),
    ready_async: Some(fd_entry::fd_ready_async),
    flush: Some(fd_entry::fd_flush),
    stop_select: Some(spawn_entry::stop_select),
    ..ErlDrvEntry::EMPTY
};

/// `ERTS_TTYSL_DRV_CONTROL_MAGIC_NUMBER`.
const TTYSL_DRV_CONTROL_MAGIC_NUMBER: u32 = 0x018b_0900;
/// `FD_CTRL_OP_GET_WINSIZE`.
const FD_CTRL_OP_GET_WINSIZE: u32 = 100;
/// `MAXIOV` of the async write.
pub(crate) const MAXIOV: usize = 1024;

/// Check the descriptors against the poll set, decide whether output may be non-blocking,
/// then create the driver data with `pid = -1`.
// Port of erts/emulator/sys/unix/sys_drivers.c:817 (fd_start), OTP-29.1.1.
fn fd_start(port: Port, opts: &SysDriverOpts) -> DrvData {
    let max_files = crate::erl_poll::erts_poll_max_fds();
    let do_read = opts.read_write & DO_READ != 0;
    let do_write = opts.read_write & DO_WRITE != 0;
    if (do_read && opts.ifd as usize >= max_files) || (do_write && opts.ofd as usize >= max_files) {
        return crate::drv::ERL_DRV_ERROR_GENERAL;
    }
    let mut non_blocking = false;
    if do_write && do_read && sys::isatty(opts.ofd) {
        // When input is not the tty, the output tty is re-opened first so that non-blocking
        // mode does not reach whatever shares the original file description.
        if sys::isatty(opts.ifd) || sys::reopen_tty(opts.ofd) {
            non_blocking = true;
            sys::set_nonblocking(opts.ofd);
        }
    }
    SysDriverData::create_driver_data(
        port,
        opts.ifd,
        opts.ofd,
        opts.read_write,
        false,
        -1,
        !non_blocking,
        opts,
    )
    .drv_data()
}

/// The `ErlDrvEntry` callbacks of `fd_driver_entry`; each runs with the port lock held.
// Port of erts/emulator/sys/unix/sys_drivers.c (fd_start, fd_stop, output, outputv,
// ready_input, ready_output, fd_control, fd_ready_async, fd_flush), OTP-29.1.1.
mod fd_entry {
    use super::*;

    // Port of sys_drivers.c:817 (fd_start).
    pub(super) extern "C" fn fd_start(
        port: DrvPortPtr,
        _name: *mut c_char,
        opts: *mut c_void,
    ) -> DrvData {
        super::fd_start(crate::drv::drvport2port(port), opts_of(opts))
    }

    // Port of sys_drivers.c:1002 (fd_stop): the descriptors stay open.
    pub(super) extern "C" fn fd_stop(e: DrvData) {
        let dd = SysDriverData::from_drv_data(e);
        let port = dd.port();
        let blocking_size = dd.free_blocking();
        if let Some(ifd) = dd.ifd() {
            crate::drv::driver_select(
                port,
                ifd.fd().abs(),
                crate::drv::SELECT_USE_NO_CALLBACK | SELECT_READ | SELECT_WRITE,
                false,
            );
            nbio_stop_fd(ifd);
        }
        if let Some(ofd) = dd.ofd().filter(|&ofd| Some(ofd) != dd.ifd()) {
            crate::drv::driver_select(
                port,
                ofd.fd().abs(),
                crate::drv::SELECT_USE_NO_CALLBACK | SELECT_WRITE,
                false,
            );
            nbio_stop_fd(ofd);
        }
        dd.free_fd(blocking_size);
    }

    // Port of sys_drivers.c:1058 (outputv).
    pub(super) extern "C" fn outputv(data: DrvData, ev: *mut crate::drv::ErlIOVec) {
        let data = SysDriverData::from_drv_data(data);
        fd_outputv(data.port(), data, crate::drv::outputv_ev(ev));
    }

    // Port of sys_drivers.c:1267 (ready_input).
    pub(super) extern "C" fn ready_input(data: DrvData, event: *mut c_void) {
        let data = SysDriverData::from_drv_data(data);
        super::ready_input(data.port(), data, crate::drv::event_fd(event));
    }

    // Port of sys_drivers.c:1448 (ready_output).
    pub(super) extern "C" fn ready_output(data: DrvData, event: *mut c_void) {
        let data = SysDriverData::from_drv_data(data);
        super::ready_output(data.port(), data, crate::drv::event_fd(event));
    }

    // Port of sys_drivers.c:1029 (fd_flush).
    pub(super) extern "C" fn fd_flush(data: DrvData) {
        let dd = SysDriverData::from_drv_data(data);
        if dd.terminating() == 0 {
            dd.set_termination(1);
        }
    }

    // Port of sys_drivers.c:776 (fd_control).
    pub(super) extern "C" fn fd_control(
        data: DrvData,
        command: c_uint,
        _buf: *mut c_char,
        _len: usize,
        rbuf: *mut *mut c_char,
        rsize: usize,
    ) -> isize {
        if command.wrapping_sub(TTYSL_DRV_CONTROL_MAGIC_NUMBER) != FD_CTRL_OP_GET_WINSIZE {
            return -1;
        }
        let dd = SysDriverData::from_drv_data(data);
        let Some(size) = dd
            .ofd()
            .and_then(|ofd| sys::window_size(ofd.fd()))
            .or_else(|| dd.ifd().and_then(|ifd| sys::window_size(ifd.fd())))
        else {
            return -1;
        };
        let mut reply = [0u8; 8];
        reply[..4].copy_from_slice(&size.0.to_ne_bytes());
        reply[4..].copy_from_slice(&size.1.to_ne_bytes());
        crate::drv::ctl_reply(&reply, rbuf, rsize)
    }

    // Port of sys_drivers.c:1536 (fd_ready_async): `thread_data` is the `dd` that `fd_async`
    // was handed.
    pub(super) extern "C" fn fd_ready_async(_drv_data: DrvData, thread_data: *mut c_void) {
        let dd = SysDriverData::from_drv_data(thread_data);
        let blocking = dd.blocking().expect("fd async has blocking state");
        let (res, err) = blocking.result();
        let port = dd.port();
        match res {
            n if n > 0 => {
                // sys_drivers.c:1545-1554: driver_deq under dd->blocking->pdl.
                let pdl = blocking.pdl().lock();
                let left = port.driver_deq(n as usize);
                if left == usize::MAX {
                    drop(pdl);
                    port.driver_failure_posix(libc::EINVAL);
                    return;
                }
                if dd.is_busy() && left < dd.low_watermark() {
                    dd.set_busy(false);
                    port.set_busy_port(false);
                }
                drop(pdl);
                if left == 0 {
                    let terminating = dd.terminating();
                    match terminating {
                        // Ordered to terminate by fd_flush or port_inp_failure.
                        1 => {
                            port.driver_failure_atom(b"normal");
                        }
                        2 => {
                            port.driver_failure_eof();
                        }
                        errno if errno < 0 => {
                            port.driver_failure_posix(-errno);
                        }
                        _ => {}
                    }
                } else {
                    // Data left to write.
                    crate::raw::spawn_drv_async::submit(port, dd);
                }
            }
            0 => {}
            _ if err == libc::EAGAIN => {
                crate::raw::spawn_drv_async::submit(port, dd);
            }
            _ => {
                port.driver_failure_posix(err);
            }
        }
    }
}

/// The packet header goes into the reserved `ev->iov[0]`; the vector is written directly to
/// a non-blocking descriptor, queued behind pending output, or handed to `fd_async` when the
/// descriptor blocks.
// Port of erts/emulator/sys/unix/sys_drivers.c:1058 (outputv), OTP-29.1.1.
fn fd_outputv(port: Port, dd: SysDriverData, ev: &mut crate::drv::ErlIOVec) {
    let pb = dd.packet_size();
    let len = ev.size;
    if (pb == 2 && len > 0xffff) || (pb == 1 && len > 0xff) {
        port.driver_failure_posix(libc::EINVAL);
        return;
    }
    // Handles 0 <= pb <= 4 only.
    let header = packet_header(len, pb);
    let ofd = dd.ofd().map_or(-1, FdData::fd);
    crate::drv::mem::iovec_with_header(ev, &header, move |ev| {
        let blocking = dd.blocking();
        let pdl = blocking.map(|blocking| blocking.pdl().lock());
        let qsz = port.driver_sizeq();
        if qsz != 0 {
            port.driver_enqv(ev, 0);
            let qsz = qsz + ev.size;
            if !dd.is_busy() && qsz >= dd.high_watermark() {
                dd.set_busy(true);
                port.set_busy_port(true);
            }
            drop(pdl);
        } else if blocking.is_none() {
            // We try to write directly if the fd is non-blocking.
            let n = match sys::writev_iov::<MAX_VSIZE>(
                ofd,
                crate::drv::mem::iovec_send_slice(ev, MAX_VSIZE),
            ) {
                Ok(n) if n == ev.size => return,
                Ok(n) => n,
                Err(errno) if errno == libc::EINTR || errno == libc::EAGAIN => 0,
                Err(errno) => {
                    port.driver_failure_posix(errno);
                    return;
                }
            };
            // n is the skip value.
            port.driver_enqv(ev, n);
            let qsz = ev.size - n;
            if !dd.is_busy() && qsz >= dd.high_watermark() {
                dd.set_busy(true);
                port.set_busy_port(true);
            }
            crate::drv::driver_select(port, ofd, SELECT_WRITE | SELECT_USE, true);
        } else if ev.size != 0 {
            port.driver_enqv(ev, 0);
            if !dd.is_busy() && ev.size >= dd.high_watermark() {
                dd.set_busy(true);
                port.set_busy_port(true);
            }
            drop(pdl);
            crate::raw::spawn_drv_async::submit(port, dd);
        }
    });
}

pub(crate) mod forker;
mod raw;
mod sys;

pub(crate) use forker::{erl_sys_late_init, request_start};
