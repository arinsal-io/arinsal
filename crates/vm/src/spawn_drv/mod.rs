// Port of erts/emulator/sys/unix/sys_drivers.c (the spawn driver: spawn_start's driver data,
// stop, output, ready_input, ready_output, port_inp_failure, spawn_control, stop_select),
// OTP-29.1.1.
//
//! The `spawn` driver of erts on the generic port machinery: the pipes to the child are
//! selected with `driver_select`, readiness comes back as port tasks on the port's run queue,
//! and every read, write and end of input runs in a driver callback under the port lock.

use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem};
use std::cell::UnsafeCell;
use std::os::fd::RawFd;

use crate::drv::ports::raw::{PortLocked, PortLockedMut};
use crate::drv::{DrvData, DrvPortPtr, ErlDrvEntry, Port, SELECT_READ, SELECT_USE, SELECT_WRITE};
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

/// `ErtsSysFdData`: one descriptor of the port and the packet being assembled from it. A
/// negative `fd` is closed after the forker handshake (`dd->ifd->fd *= -1` in spawn_start).
pub(crate) struct FdData {
    pub(crate) fd: RawFd,
    /// `buf`/`sz`: the packet whose body is still arriving.
    buf: Vec<u8>,
    /// `remain`: body bytes still missing from `buf`.
    remain: usize,
    /// `pbuf`/`psz`: the packet header read so far.
    pbuf: [u8; 4],
    psz: usize,
}

impl FdData {
    fn new(fd: RawFd) -> Self {
        Self {
            fd,
            buf: Vec::new(),
            remain: 0,
            pbuf: [0; 4],
            psz: 0,
        }
    }

    /// `clear_fd_data`.
    fn clear(&mut self) {
        self.buf = Vec::new();
        self.remain = 0;
        self.psz = 0;
    }
}

/// `ErtsSysDriverData` of a spawn port.
pub(crate) struct Dd {
    packet_bytes: usize,
    /// OS pid of the child: 0 until the forker's `Go`, -1 when the fork failed.
    pid: i32,
    /// 1: the exit status is wanted and the child runs; -1: it exited with `status`; 0: no
    /// exit status wanted.
    alive: i8,
    status: i64,
    /// The port ends once the queue drained: 1 after `fd_flush` (reason `normal`), 2 after
    /// end of input, `-errno` after a read error (blocking writes only).
    terminating: i32,
    ifd: Option<FdData>,
    ofd: Option<FdData>,
    /// `dd->ofd == dd->ifd`: an fd port reading and writing one descriptor.
    ofd_is_ifd: bool,
    busy: bool,
    high_watermark: usize,
    low_watermark: usize,
}

/// `ErtsSysBlocking`: the last async write result and its async queue key.
pub(crate) struct Blocking {
    pub(crate) res: isize,
    pub(crate) err: i32,
    pub(crate) pkey: u32,
}

impl Dd {
    /// `dd->ofd` as erts reads it: the shared descriptor when input and output are one fd.
    pub(crate) fn ofd(&self) -> Option<&FdData> {
        if self.ofd_is_ifd {
            self.ifd.as_ref()
        } else {
            self.ofd.as_ref()
        }
    }
}

/// The driver data of a spawn port (`prt->drv_data`).
pub(crate) struct SysDriverData {
    /// The `ErtsSysDriverData` fields; driver callbacks run with `prt->lock` held, which is
    /// all erts protects them with.
    pub(crate) dd: PortLocked<Dd>,
    /// `dd->blocking`, allocated once when blocking output is enabled.
    // Port of erts/emulator/sys/unix/sys_drivers.c:313 (`set_blocking_data`), OTP-29.1.1.
    pub(crate) blocking: Option<Box<UnsafeCell<Blocking>>>,
    /// `dd->blocking->pdl` (`driver_pdl_create` in set_blocking_data): it guards the driver
    /// queue the async writer reads.
    pub(crate) pdl: Option<crate::drv::PdlRef>,
    /// `dd->port_num`.
    pub(crate) port_num: DrvPortPtr,
}

impl SysDriverData {
    /// `dd->port_num`, from a callback of this port.
    pub(crate) fn port<'a>(&self) -> &'a Port {
        crate::drv::drvport2port(self.port_num)
    }
}

/// `(ErtsSysDriverData *) e`: the driver data behind `drv_data`.
fn dd_of<'a>(data: DrvData) -> &'a SysDriverData {
    crate::drv::drv_data_mut::<SysDriverData>(data)
}

/// `erts_alloc(ERTS_ALC_T_DRV_TAB, size)` of create_driver_data: the driver data as the
/// port's `drv_data`.
// Port of erts/emulator/sys/unix/sys_drivers.c:356 (create_driver_data), OTP-29.1.1.
fn create_driver_data(data: SysDriverData) -> DrvData {
    let dd = crate::drv::drv_data_alloc(ErtsAlcType::DRV_TAB, data);
    if dd.is_null() {
        erts_alloc_enomem(ErtsAlcType::DRV_TAB, size_of::<SysDriverData>());
    }
    dd
}

/// What `spawn_start` hands the driver once the forker request is on its way.
pub(crate) struct SpawnStart {
    /// Read end of the child's stdout pipe (`ifd[0]`).
    pub(crate) ifd: RawFd,
    /// Write end of the child's stdin pipe (`ofd[1]`).
    pub(crate) ofd: RawFd,
    /// `{packet, N}`; 0 for a stream.
    pub(crate) packet_bytes: usize,
    pub(crate) exit_status: bool,
    pub(crate) do_read: bool,
    pub(crate) do_write: bool,
    pub(crate) high_watermark: usize,
    pub(crate) low_watermark: usize,
    /// The part of the command payload the pipe did not take (`driver_enq` in spawn_start).
    pub(crate) setup_rest: Vec<u8>,
    /// The child's ends of the pipes, for the forker's Start request.
    pub(crate) child_fds: crate::child_setup::ChildFds,
}

/// The `start` of the spawn or the fd driver, split at the point the port is registered.
pub(crate) enum SysStart {
    Spawn(SpawnStart),
    Fd(FdStart),
}

/// `spawn_start(port, name, opts)` past what the opener prepared in `opts`: create the driver
/// data, select the pipes and send the Start request to the forker port.
// Port of erts/emulator/sys/unix/sys_drivers.c:574 (spawn_start), OTP-29.1.1.
fn spawn_start(port: &Port, start: SpawnStart) -> SysDriverData {
    // Port of sys_drivers.c:356 (create_driver_data); the sign of each descriptor carries
    // DO_READ / DO_WRITE (spawn_start:712-717).
    let dd = Dd {
        packet_bytes: start.packet_bytes,
        pid: 0,
        alive: if start.exit_status { 1 } else { 0 },
        status: 0,
        terminating: 0,
        ofd_is_ifd: false,
        ifd: Some(FdData::new(if start.do_read {
            start.ifd
        } else {
            -start.ifd
        })),
        ofd: Some(FdData::new(if start.do_write {
            start.ofd
        } else {
            -start.ofd
        })),
        busy: false,
        high_watermark: start.high_watermark,
        low_watermark: start.low_watermark,
    };
    let data = SysDriverData {
        dd: PortLocked::new(dd),
        blocking: None,
        pdl: None,
        port_num: port.handle(),
    };
    begin(port, start);
    data
}

/// The selections `spawn_start` makes: the input pipe for the forker's `Go`, and the output
/// pipe when the command payload did not fit into it; then the Start request goes to the
/// forker port.
fn begin(port: &Port, start: SpawnStart) {
    // Port of sys_drivers.c:678-686 (spawn_start: enqueue the rest of the payload).
    if !start.setup_rest.is_empty() {
        port.enq(&start.setup_rest);
        port.select(start.ofd, SELECT_WRITE | SELECT_USE, true);
    }
    // Port of sys_drivers.c:378 (create_driver_data: DO_READ selects ifd).
    port.select(start.ifd, SELECT_READ | SELECT_USE, true);
    // Port of sys_drivers.c:697-714 (spawn_start: send ofd[0] + ifd[1] + stderrfd to the
    // forker port).
    let proto = start
        .child_fds
        .into_start(start.exit_status.then(|| port.id()));
    if !request_start(proto) {
        // The forker port has been killed: closing both ends makes open_port fail with
        // epipe.
        let fds = crate::child_setup::start_fds(&proto);
        sys::close(fds[0]);
        sys::close(fds[1]);
    }
}

/// `ERTS_SPAWN_DRV_CONTROL_MAGIC_NUMBER` (sys.h): the forker's SigChld for a spawn port.
pub(crate) const SPAWN_DRV_CONTROL_MAGIC_NUMBER: u32 = 0x04c7_6a00;

/// Port of sys_drivers.c:731 (spawn_control, ERTS_SPAWN_DRV_CONTROL_MAGIC_NUMBER).
fn spawn_control(port: &Port, data: &SysDriverData, command: u32, buf: &[u8]) -> isize {
    if command != SPAWN_DRV_CONTROL_MAGIC_NUMBER {
        return -1;
    }
    let Some(status) = crate::child_setup::parse_sigchld(buf).map(|sigchld| sigchld.status) else {
        return -1;
    };
    let ifd = {
        let mut dd = data.dd.borrow_mut(port);
        dd.status = i64::from(status);
        dd.alive = -1;
        if let Some(ofd) = &dd.ofd {
            port.select(ofd.fd.abs(), SELECT_WRITE | SELECT_USE, true);
        }
        dd.ifd.as_ref().map(|ifd| ifd.fd.abs())
    };
    // erts calls ready_input directly: not every poll set reports an input event again on a
    // descriptor that already reported EOF.
    if let Some(fd) = ifd {
        ready_input(port, data, fd);
    }
    0
}

/// The `SysDriverOpts*` the opener hands `start` (`erts_open_driver(..., opts, ...)`): the
/// `Option<SysStart>` it prepared, taken by the driver.
fn take_opts(opts: *mut c_void) -> Option<SysStart> {
    crate::drv::mem::deref_mut(opts.cast::<Option<SysStart>>()).and_then(Option::take)
}

/// The `ErlDrvEntry` callbacks of `spawn_driver_entry`; each runs with the port lock held.
// Port of erts/emulator/sys/unix/sys_drivers.c (spawn_start, stop, output, ready_input,
// ready_output, spawn_control, stop_select), OTP-29.1.1.
mod spawn_entry {
    use super::*;

    // Port of sys_drivers.c:574 (spawn_start): `opts` carries what the opener prepared.
    pub(super) extern "C" fn spawn_start(
        port: DrvPortPtr,
        _name: *mut c_char,
        opts: *mut c_void,
    ) -> DrvData {
        let Some(SysStart::Spawn(start)) = take_opts(opts) else {
            unreachable!("open_port passes spawn_start a spawn SysStart");
        };
        create_driver_data(super::spawn_start(crate::drv::drvport2port(port), start))
    }

    // Port of sys_drivers.c:1039 (stop).
    pub(super) extern "C" fn stop(e: DrvData) {
        let data = dd_of(e);
        let port = data.port();
        let (ifd, ofd) = {
            let mut dd = data.dd.borrow_mut(port);
            (dd.ifd.take(), dd.ofd.take())
        };
        if let Some(mut ifd) = ifd {
            nbio_stop_fd(&mut ifd);
            port.select(ifd.fd.abs(), SELECT_USE, false);
        }
        if let Some(mut ofd) = ofd {
            nbio_stop_fd(&mut ofd);
            port.select(ofd.fd.abs(), SELECT_USE, false);
        }
        crate::drv::drv_data_free::<SysDriverData>(ErtsAlcType::DRV_TAB, e);
    }

    // Port of sys_drivers.c:1140 (output).
    pub(super) extern "C" fn output(data: DrvData, buf: *mut c_char, len: usize) {
        let data = dd_of(data);
        super::output(data.port(), data, crate::drv::output_bytes(buf, len));
    }

    // Port of sys_drivers.c:1267 (ready_input).
    pub(super) extern "C" fn ready_input(data: DrvData, event: *mut c_void) {
        let data = dd_of(data);
        super::ready_input(data.port(), data, crate::drv::event_fd(event));
    }

    // Port of sys_drivers.c:1448 (ready_output).
    pub(super) extern "C" fn ready_output(data: DrvData, event: *mut c_void) {
        let data = dd_of(data);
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
        let data = dd_of(data);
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
fn ready_output(port: &Port, data: &SysDriverData, fd: i32) {
    let mut dd = data.dd.borrow_mut(port);
    if port.sizeq() == 0 {
        if dd.busy {
            dd.busy = false;
            port.set_busy(false);
        }
        port.select(fd, SELECT_WRITE, false);
        if dd.pid > 0 && dd.ofd().is_some_and(|ofd| ofd.fd < 0) {
            // Opened with `in`: the output pipe closes once the command was sent.
            port.select(fd, SELECT_WRITE | SELECT_USE, false);
            dd.ofd = None;
        }
        if dd.terminating != 0 {
            drop(dd);
            port.failure_atom("normal");
        }
        return;
    }
    match port.writev_queue(fd, MAX_VSIZE) {
        Ok(n) if n > 0 => match port.deq(n) {
            Some(left) => {
                if dd.busy && left < dd.low_watermark {
                    dd.busy = false;
                    port.set_busy(false);
                }
            }
            None => {
                drop(dd);
                port.failure_posix(libc::EINVAL);
            }
        },
        Ok(_) => {}
        Err(error) => {
            let errno = error.raw_os_error().unwrap_or(libc::EIO);
            if errno != libc::EAGAIN && errno != libc::EINTR {
                port.select(fd, SELECT_WRITE, false);
                drop(dd);
                port.failure_posix(errno);
            }
        }
    }
}

/// Port of sys_drivers.c:996 (nbio_stop_fd).
fn nbio_stop_fd(fdd: &mut FdData) {
    fdd.clear();
    sys::set_blocking(fdd.fd.abs());
}

/// The packet header of `len` bytes: `put_int32(len, lb); lbp = lb + (4 - pb)`.
fn packet_header(len: usize, pb: usize) -> Vec<u8> {
    (len as u32).to_be_bytes()[4 - pb..].to_vec()
}

/// Port of sys_drivers.c:1140 (output).
fn output(port: &Port, data: &SysDriverData, buf: &[u8]) {
    let mut dd = data.dd.borrow_mut(port);
    let pb = dd.packet_bytes;
    let len = buf.len();
    if (pb == 2 && len > 0xffff) || (pb == 1 && len > 0xff) || dd.pid == 0 {
        drop(dd);
        port.failure_posix(libc::EINVAL);
        return;
    }
    let header = packet_header(len, pb);
    let ofd = dd.ofd.as_ref().map_or(-1, |ofd| ofd.fd);
    let qsz = port.sizeq();
    let qsz = if qsz != 0 {
        port.enq(&header);
        port.enq(buf);
        qsz + len + pb
    } else {
        let n = match sys::writev2(ofd, &header, buf) {
            Ok(n) if n == pb + len => return,
            Ok(n) => n,
            Err(errno) if errno == libc::EINTR || errno == libc::EAGAIN => 0,
            Err(errno) => {
                drop(dd);
                port.failure_posix(errno);
                return;
            }
        };
        if n < pb {
            port.enq(&header[n..]);
            port.enq(buf);
        } else {
            port.enq(&buf[n - pb..]);
        }
        port.select(ofd, SELECT_WRITE | SELECT_USE, true);
        pb + len - n
    };
    if !dd.busy && qsz >= dd.high_watermark {
        dd.busy = true;
        port.set_busy(true);
    }
}

/// Port of sys_drivers.c:1205 (port_inp_failure): `res` is 0 for end of input, -1 for an
/// error `err`. The driver data is released before a failure ends the port, because `stop`
/// runs inside it.
fn port_inp_failure(
    port: &Port,
    data: &SysDriverData,
    mut dd: PortLockedMut<'_, Dd>,
    res: i32,
    err: i32,
) {
    if let Some(ifd) = dd.ifd.as_mut() {
        port.select(ifd.fd.abs(), SELECT_READ | SELECT_WRITE, false);
        ifd.clear();
    }
    // sys_drivers.c:1217: the queue size under dd->blocking->pdl.
    if data.pdl.is_some_and(|pdl| {
        let _pdl = pdl.lock();
        port.sizeq() > 0
    }) {
        // Output is still being written by the async thread: fd_ready_async ends the port.
        dd.terminating = if res == 0 { 2 } else { -err };
        return;
    }
    if res == 0 {
        // EOF before the child exited waits: spawn_control brings us back here.
        if dd.alive != 1 {
            let exited = (dd.alive == -1).then_some(dd.status as i32);
            drop(dd);
            if let Some(status) = exited {
                // We need not be prepared for stopped/continued processes.
                let status = if libc::WIFSIGNALED(status) {
                    128 + libc::WTERMSIG(status)
                } else {
                    libc::WEXITSTATUS(status)
                };
                report_exit(port, i64::from(status));
            }
            port.failure_eof();
        }
    } else if dd.ifd.is_some() {
        let errno = if dd.alive == -1 {
            dd.status as i32
        } else {
            err
        };
        drop(dd);
        port.init_ack_errno(errno);
    } else {
        drop(dd);
        port.failure_posix(err);
    }
}

/// `driver_report_exit(port, status)` (io.c:5181).
fn report_exit(port: &Port, status: i64) {
    crate::port::driver_report_exit(port, port.id(), status);
}

/// Port of sys_drivers.c:1267 (ready_input).
fn ready_input(port: &Port, data: &SysDriverData, ready_fd: RawFd) {
    let mut dd = data.dd.borrow_mut(port);
    let packet_bytes = dd.packet_bytes;
    if dd.ifd.is_none() {
        return;
    }
    if dd.pid == 0 {
        // The OS pid comes from erl_child_setup first; spawn driver only.
        let mut frame = [0u8; crate::child_setup::FORKER_FRAME_LEN];
        match sys::read(ready_fd, &mut frame) {
            Err(errno) if errno == libc::EAGAIN || errno == libc::EINTR => return,
            Err(errno) => {
                port_inp_failure(port, data, dd, -1, errno);
                return;
            }
            Ok(0) => {
                // Child setup closed the pipe too early.
                port_inp_failure(port, data, dd, -1, libc::EPIPE);
                return;
            }
            Ok(n) if n < frame.len() => {
                port_inp_failure(port, data, dd, -1, libc::EPROTO);
                return;
            }
            Ok(_) => {}
        }
        match crate::child_setup::parse_go(&frame) {
            Ok(crate::child_setup::Go::Pid(pid)) => dd.pid = pid as i32,
            Ok(crate::child_setup::Go::Errno(errno)) => {
                dd.pid = -1;
                port_inp_failure(port, data, dd, -1, errno);
                return;
            }
            Err(error) => {
                dd.pid = -1;
                port_inp_failure(
                    port,
                    data,
                    dd,
                    -1,
                    error.raw_os_error().unwrap_or(libc::EPROTO),
                );
                return;
            }
        }
        let ack = crate::child_setup::ack_frame();
        let ofd = dd.ofd.as_ref().map_or(-1, |ofd| ofd.fd.abs());
        if port.sizeq() > 0 {
            port.enq(&ack);
        } else if let Err(errno) = sys::write(ofd, &ack)
            && (errno == libc::EAGAIN || errno == libc::EINTR)
        {
            port.enq(&ack);
        }
        if dd.ifd.as_ref().is_some_and(|ifd| ifd.fd < 0) {
            port.select(ready_fd, SELECT_READ | SELECT_USE, false);
            dd.ifd = None;
        }
        if dd.ofd.as_ref().is_some_and(|ofd| ofd.fd < 0) || port.sizeq() > 0 {
            // Select to close the descriptor, or to write the queue.
            port.select(ofd, SELECT_WRITE | SELECT_USE, true);
        }
        port.set_os_pid(i64::from(dd.pid));
        // erl_drv_init_ack(port_num, (ErlDrvData)dd).
        port.init_ack_opened(std::ptr::from_ref(data).cast_mut().cast());
        return;
    }
    let Some(ifd) = dd.ifd.as_mut() else {
        return;
    };
    if packet_bytes == 0 {
        let mut read_buf = vec![0u8; READ_BUF_SZ];
        match sys::read(ready_fd, &mut read_buf) {
            Err(errno) if errno == libc::EAGAIN || errno == libc::EINTR => {}
            Err(errno) => port_inp_failure(port, data, dd, -1, errno),
            Ok(0) => port_inp_failure(port, data, dd, 0, 0),
            Ok(n) => port.driver_output(&read_buf[..n]),
        }
    } else if ifd.remain > 0 {
        // Read the rest of a split packet.
        let at = ifd.buf.len() - ifd.remain;
        match sys::read(ready_fd, &mut ifd.buf[at..]) {
            Err(errno) if errno == libc::EAGAIN || errno == libc::EINTR => {}
            Err(errno) => port_inp_failure(port, data, dd, -1, errno),
            Ok(0) => port_inp_failure(port, data, dd, 0, 0),
            Ok(n) if n == ifd.remain => {
                let packet = std::mem::take(&mut ifd.buf);
                ifd.clear();
                port.driver_output(&packet);
            }
            Ok(n) => ifd.remain -= n,
        }
    } else {
        let mut read_buf = vec![0u8; READ_BUF_SZ];
        let res = match sys::read(ready_fd, &mut read_buf) {
            Err(errno) if errno == libc::EAGAIN || errno == libc::EINTR => return,
            Err(errno) => {
                port_inp_failure(port, data, dd, -1, errno);
                return;
            }
            Ok(0) => {
                port_inp_failure(port, data, dd, 0, 0);
                return;
            }
            Ok(n) => n,
        };
        if res < packet_bytes - ifd.psz {
            ifd.pbuf[ifd.psz..ifd.psz + res].copy_from_slice(&read_buf[..res]);
            ifd.psz += res;
            return;
        }
        let mut cpos = 0;
        loop {
            while cpos < res && ifd.psz < packet_bytes {
                ifd.pbuf[ifd.psz] = read_buf[cpos];
                ifd.psz += 1;
                cpos += 1;
            }
            if ifd.psz < packet_bytes {
                break;
            }
            ifd.psz = 0;
            let h = match packet_bytes {
                1 => usize::from(ifd.pbuf[0]),
                2 => usize::from(u16::from_be_bytes([ifd.pbuf[0], ifd.pbuf[1]])),
                _ => u32::from_be_bytes(ifd.pbuf) as usize,
            };
            let left = res - cpos;
            if h <= left {
                port.driver_output(&read_buf[cpos..cpos + h]);
                cpos += h;
                continue;
            }
            // The last packet is split.
            let mut buf = vec![0u8; h];
            buf[..left].copy_from_slice(&read_buf[cpos..res]);
            ifd.buf = buf;
            ifd.remain = h - left;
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

/// What `fd_start` is given.
pub(crate) struct FdStart {
    pub(crate) ifd: RawFd,
    pub(crate) ofd: RawFd,
    pub(crate) packet_bytes: usize,
    pub(crate) do_read: bool,
    pub(crate) do_write: bool,
    pub(crate) high_watermark: usize,
    pub(crate) low_watermark: usize,
}

/// Port of sys_drivers.c:817 (fd_start): decide whether output may be non-blocking, then
/// create the driver data (create_driver_data with `pid = -1`) and select the input.
fn fd_start(port: &Port, start: &FdStart) -> SysDriverData {
    let mut non_blocking = false;
    if start.do_write && start.do_read && sys::isatty(start.ofd) {
        // When input is not the tty, the output tty is re-opened first so that non-blocking
        // mode does not reach whatever shares the original file description.
        if sys::isatty(start.ifd) || sys::reopen_tty(start.ofd) {
            non_blocking = true;
            sys::set_nonblocking(start.ofd);
        }
    }
    let same = start.do_read && start.do_write && start.ifd == start.ofd;
    let dd = Dd {
        packet_bytes: start.packet_bytes,
        pid: -1,
        alive: 0,
        status: 0,
        terminating: 0,
        ifd: start.do_read.then(|| FdData::new(start.ifd)),
        ofd: (start.do_write && !same).then(|| FdData::new(start.ofd)),
        ofd_is_ifd: same,
        busy: false,
        high_watermark: start.high_watermark,
        low_watermark: start.low_watermark,
    };
    let blocking = start.do_write && !non_blocking;
    let data = SysDriverData {
        dd: PortLocked::new(dd),
        blocking: blocking.then(|| {
            Box::new(UnsafeCell::new(Blocking {
                res: 0,
                err: 0,
                pkey: port.async_port_key(),
            }))
        }),
        pdl: blocking.then(|| port.pdl_create().expect("a new fd port has no data lock")),
        port_num: port.handle(),
    };
    // Port of sys_drivers.c:378 (create_driver_data: DO_READ selects ifd).
    if start.do_read {
        port.select(start.ifd, SELECT_READ | SELECT_USE, true);
    }
    data
}

/// The `ErlDrvEntry` callbacks of `fd_driver_entry`; each runs with the port lock held.
// Port of erts/emulator/sys/unix/sys_drivers.c (fd_start, fd_stop, output, outputv,
// ready_input, ready_output, fd_control, fd_ready_async, fd_flush), OTP-29.1.1.
mod fd_entry {
    use super::*;

    // Port of sys_drivers.c:817 (fd_start): `opts` carries what the opener prepared.
    pub(super) extern "C" fn fd_start(
        port: DrvPortPtr,
        _name: *mut c_char,
        opts: *mut c_void,
    ) -> DrvData {
        let Some(SysStart::Fd(start)) = take_opts(opts) else {
            unreachable!("open_port passes fd_start an fd SysStart");
        };
        create_driver_data(super::fd_start(crate::drv::drvport2port(port), &start))
    }

    // Port of sys_drivers.c:1002 (fd_stop): the descriptors stay open.
    pub(super) extern "C" fn fd_stop(e: DrvData) {
        let data = dd_of(e);
        let port = data.port();
        let (ifd, ofd) = {
            let mut dd = data.dd.borrow_mut(port);
            let ofd = if dd.ofd_is_ifd { None } else { dd.ofd.take() };
            (dd.ifd.take(), ofd)
        };
        if let Some(mut ifd) = ifd {
            port.select(
                ifd.fd.abs(),
                crate::drv::SELECT_USE_NO_CALLBACK | SELECT_READ | SELECT_WRITE,
                false,
            );
            nbio_stop_fd(&mut ifd);
        }
        if let Some(mut ofd) = ofd {
            port.select(
                ofd.fd.abs(),
                crate::drv::SELECT_USE_NO_CALLBACK | SELECT_WRITE,
                false,
            );
            nbio_stop_fd(&mut ofd);
        }
        crate::drv::drv_data_free::<SysDriverData>(ErtsAlcType::DRV_TAB, e);
    }

    // Port of sys_drivers.c:1058 (outputv).
    pub(super) extern "C" fn outputv(data: DrvData, ev: *mut crate::drv::ErlIOVec) {
        let data = dd_of(data);
        fd_outputv(data.port(), data, crate::drv::outputv_ev(ev));
    }

    // Port of sys_drivers.c:1267 (ready_input).
    pub(super) extern "C" fn ready_input(data: DrvData, event: *mut c_void) {
        let data = dd_of(data);
        super::ready_input(data.port(), data, crate::drv::event_fd(event));
    }

    // Port of sys_drivers.c:1448 (ready_output).
    pub(super) extern "C" fn ready_output(data: DrvData, event: *mut c_void) {
        let data = dd_of(data);
        super::ready_output(data.port(), data, crate::drv::event_fd(event));
    }

    // Port of sys_drivers.c:1029 (fd_flush).
    pub(super) extern "C" fn fd_flush(data: DrvData) {
        let data = dd_of(data);
        let mut dd = data.dd.borrow_mut(data.port());
        if dd.terminating == 0 {
            dd.terminating = 1;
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
        let data = dd_of(data);
        let dd = data.dd.borrow_mut(data.port());
        let Some(size) = dd
            .ofd()
            .and_then(|ofd| sys::window_size(ofd.fd))
            .or_else(|| dd.ifd.as_ref().and_then(|ifd| sys::window_size(ifd.fd)))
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
        let data = dd_of(thread_data);
        let (res, err) = crate::raw::spawn_drv_async::ready_result(data);
        let port = data.port();
        let mut dd = data.dd.borrow_mut(port);
        match res {
            n if n > 0 => {
                // sys_drivers.c:1545-1554: driver_deq under dd->blocking->pdl.
                let pdl = data.pdl.map(crate::drv::PdlRef::lock);
                let Some(left) = port.deq(n as usize) else {
                    drop(pdl);
                    drop(dd);
                    port.failure_posix(libc::EINVAL);
                    return;
                };
                if dd.busy && left < dd.low_watermark {
                    dd.busy = false;
                    port.set_busy(false);
                }
                drop(pdl);
                if left == 0 {
                    let terminating = dd.terminating;
                    drop(dd);
                    match terminating {
                        // Ordered to terminate by fd_flush or port_inp_failure.
                        1 => port.failure_atom("normal"),
                        2 => port.failure_eof(),
                        errno if errno < 0 => port.failure_posix(-errno),
                        _ => {}
                    }
                } else {
                    // Data left to write.
                    drop(dd);
                    fd_async(port, data);
                }
            }
            0 => {}
            _ if err == libc::EAGAIN => {
                drop(dd);
                fd_async(port, data);
            }
            _ => {
                drop(dd);
                port.failure_posix(err);
            }
        }
    }
}

/// Queue `fd_async` (sys_drivers.c:1502): write the head of the driver queue on the async
/// thread of the port's key.
fn fd_async(port: &Port, data: &SysDriverData) {
    crate::raw::spawn_drv_async::submit(port, data);
}

/// The packet header goes into the reserved `ev->iov[0]`; the vector is written directly to
/// a non-blocking descriptor, queued behind pending output, or handed to `fd_async` when the
/// descriptor blocks.
// Port of erts/emulator/sys/unix/sys_drivers.c:1058 (outputv), OTP-29.1.1.
fn fd_outputv(port: &Port, data: &SysDriverData, ev: &mut crate::drv::ErlIOVec) {
    let mut dd = data.dd.borrow_mut(port);
    let pb = dd.packet_bytes;
    let len = ev.size;
    if (pb == 2 && len > 0xffff) || (pb == 1 && len > 0xff) {
        drop(dd);
        port.failure_posix(libc::EINVAL);
        return;
    }
    // Handles 0 <= pb <= 4 only.
    let header = packet_header(len, pb);
    let ofd = dd.ofd().map_or(-1, |ofd| ofd.fd);
    crate::drv::mem::iovec_with_header(ev, &header, move |ev| {
        let pdl = data.pdl.map(crate::drv::PdlRef::lock);
        let qsz = port.sizeq();
        if qsz != 0 {
            port.driver_enqv(ev, 0, false);
            let qsz = qsz + ev.size;
            if !dd.busy && qsz >= dd.high_watermark {
                dd.busy = true;
                port.set_busy(true);
            }
            drop(pdl);
        } else if data.blocking.is_none() {
            // We try to write directly if the fd is non-blocking.
            let n = match sys::writev_iov::<MAX_VSIZE>(
                ofd,
                crate::drv::mem::iovec_send_slice(ev, MAX_VSIZE),
            ) {
                Ok(n) if n == ev.size => return,
                Ok(n) => n,
                Err(errno) if errno == libc::EINTR || errno == libc::EAGAIN => 0,
                Err(errno) => {
                    drop(dd);
                    port.failure_posix(errno);
                    return;
                }
            };
            // n is the skip value.
            port.driver_enqv(ev, n, false);
            let qsz = ev.size - n;
            if !dd.busy && qsz >= dd.high_watermark {
                dd.busy = true;
                port.set_busy(true);
            }
            port.select(ofd, SELECT_WRITE | SELECT_USE, true);
        } else if ev.size != 0 {
            port.driver_enqv(ev, 0, false);
            if !dd.busy && ev.size >= dd.high_watermark {
                dd.busy = true;
                port.set_busy(true);
            }
            drop(pdl);
            drop(dd);
            fd_async(port, data);
        }
    });
}

pub(crate) mod forker;
mod sys;

pub(crate) use forker::{open_forker, request_start};
