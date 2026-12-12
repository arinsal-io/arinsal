//! Port of erts/emulator/sys/unix/sys_drivers.c (ErtsSysDriverData, ErtsSysFdData,
//! create_driver_data, set_blocking_data, clear_fd_data, ready_input), OTP-29.1.1.

use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use std::mem::{MaybeUninit, size_of};
use std::os::fd::RawFd;
use std::ptr::{self, NonNull};
use std::sync::atomic::Ordering;

use crate::drv::{DrvData, DrvPortPtr, PdlRef, Port, SELECT_READ, SELECT_USE};
use crate::sys_unix::SYS_MISC_MEM_SZ;

use super::{DO_READ, DO_WRITE, READ_BUF_SZ, SysDriverOpts, sys};

#[repr(C)]
struct SysDriverDataBlock {
    port_num: DrvPortPtr,
    ofd: Option<FdData>,
    ifd: Option<FdData>,
    packet_bytes: i32,
    pid: i32,
    alive: i32,
    status: i32,
    terminating: i32,
    blocking: Option<Blocking>,
    busy: i32,
    high_watermark: usize,
    low_watermark: usize,
}

#[repr(C)]
struct FdDataBlock {
    fd: RawFd,
    pbuf: [u8; 4],
    psz: i32,
    buf: *mut u8,
    cpos: *mut u8,
    sz: i32,
    remain: i32,
}

#[repr(C)]
struct BlockingBlock {
    pdl: PdlRef,
    res: isize,
    err: i32,
    pkey: u32,
}

const _: () = {
    assert!(size_of::<SysDriverDataBlock>() == 80);
    assert!(size_of::<FdDataBlock>() == 40);
    assert!(size_of::<BlockingBlock>() == 24);
};

/// `ErtsSysDriverData *`: the DRV_TAB base in `prt->drv_data`.
#[repr(transparent)]
#[derive(Clone, Copy)]
pub(crate) struct SysDriverData(NonNull<SysDriverDataBlock>);

/// `ErtsSysFdData *`: an input or output record in the trailing DRV_TAB storage.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct FdData(NonNull<FdDataBlock>);

/// `ErtsSysBlocking *`: the PDL, async write result, and async port key.
#[repr(transparent)]
#[derive(Clone, Copy)]
pub(crate) struct Blocking(NonNull<BlockingBlock>);

// Each field is accessed through its own place. The async writer can read `ofd->fd`
// and write the result while the port is accessing other fields under its own lock.
macro_rules! reads {
    ($($vis:vis $field:ident: $ty:ty),* $(,)?) => {
        $(
            #[inline]
            $vis fn $field(self) -> $ty {
                // SAFETY: this is an initialized field of the live driver allocation.
                // The port lock serializes access, or the field is read by fd_async
                // while it is unchanged, or published by the async ready queue.
                unsafe { (&raw const (*self.0.as_ptr()).$field).read() }
            }
        )*
    };
}

macro_rules! writes {
    ($($vis:vis $set:ident => $field:ident: $ty:ty),* $(,)?) => {
        $(
            #[inline]
            $vis fn $set(self, value: $ty) {
                // SAFETY: the live driver allocation owns the field. Its port lock
                // serializes access, or the async worker owns the result until reply.
                unsafe { (&raw mut (*self.0.as_ptr()).$field).write(value) }
            }
        )*
    };
}

impl SysDriverData {
    reads! {
        port_num: DrvPortPtr,
        pub(super) ifd: Option<FdData>,
        pub(super) ofd: Option<FdData>,
        packet_bytes: i32,
        pub(super) pid: i32,
        pub(super) alive: i32,
        pub(super) status: i32,
        pub(super) terminating: i32,
        pub(crate) blocking: Option<Blocking>,
        busy: i32,
        pub(super) high_watermark: usize,
        pub(super) low_watermark: usize,
    }

    writes! {
        put_ifd => ifd: Option<FdData>,
        put_ofd => ofd: Option<FdData>,
        pub(super) set_pid => pid: i32,
        put_alive => alive: i32,
        put_status => status: i32,
        pub(super) set_termination => terminating: i32,
        put_blocking => blocking: Option<Blocking>,
        put_busy => busy: i32,
    }

    // Port of erts/emulator/sys/unix/sys_drivers.c (create_driver_data), OTP-29.1.1.
    #[allow(clippy::too_many_arguments)] // The descriptors and setup flags are distinct C arguments.
    pub(super) fn create_driver_data(
        port: Port,
        ifd: RawFd,
        ofd: RawFd,
        read_write: u8,
        exit_status: bool,
        pid: i32,
        is_blocking: bool,
        opts: &SysDriverOpts,
    ) -> Self {
        let read = read_write & DO_READ != 0;
        let write = read_write & DO_WRITE != 0;
        let shared_output = read && ifd == ofd && ofd != -1;
        let size = size_of::<SysDriverDataBlock>()
            + (usize::from(read) + usize::from(write && !shared_output)) * size_of::<FdDataBlock>();
        let block = erts_alloc_fnf(ErtsAlcType::DRV_TAB, size)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::DRV_TAB, size));
        SYS_MISC_MEM_SZ.fetch_add(size, Ordering::Relaxed);
        let dd = Self(block.cast());
        port.erl_drv_set_os_pid(i64::from(pid));
        // SAFETY: DRV_TAB is a fresh word-aligned block with room for this header
        // followed by exactly the fd records selected above.
        let mut next = unsafe {
            dd.0.as_ptr().write(SysDriverDataBlock {
                port_num: port.handle(),
                ofd: None,
                ifd: None,
                packet_bytes: opts.packet_bytes as i32,
                pid,
                alive: i32::from(exit_status),
                status: 0,
                terminating: 0,
                blocking: None,
                busy: 0,
                high_watermark: opts.high_watermark,
                low_watermark: opts.low_watermark,
            });
            dd.0.as_ptr().add(1).cast::<FdDataBlock>()
        };
        if read {
            dd.put_ifd(Some(FdData::init(next, ifd)));
            next = next.wrapping_add(1);
            crate::drv::driver_select(port, ifd, SELECT_READ | SELECT_USE, true);
        }
        if write {
            dd.put_ofd(if shared_output {
                dd.ifd()
            } else {
                Some(FdData::init(next, ofd))
            });
            if is_blocking {
                dd.put_blocking(Some(Blocking::alloc(port)));
            }
        }
        dd
    }

    /// Cast a sys driver callback's `ErlDrvData` to its driver data.
    pub(crate) fn from_drv_data(data: DrvData) -> Self {
        Self(NonNull::new(data.cast()).expect("initialized sys driver data"))
    }

    /// The allocation address given to erts and to the async worker.
    pub(crate) fn drv_data(self) -> DrvData {
        self.0.as_ptr().cast()
    }

    /// `dd->port_num` is immutable throughout the life of the allocation.
    pub(crate) fn port(self) -> Port {
        crate::drv::drvport2port(self.port_num())
    }

    /// `dd->ofd->fd` for the worker. The port leaves these fields alone during the job.
    pub(crate) fn output_fd(self) -> RawFd {
        self.ofd()
            .expect("async write has an output descriptor")
            .fd()
    }

    pub(super) fn packet_size(self) -> usize {
        self.packet_bytes() as usize
    }

    pub(super) fn is_busy(self) -> bool {
        self.busy() != 0
    }

    pub(super) fn set_busy(self, busy: bool) {
        self.put_busy(i32::from(busy));
    }

    pub(super) fn set_exit_status(self, status: i32) {
        self.put_status(status);
        self.put_alive(-1);
    }

    // Port of erts/emulator/sys/unix/sys_drivers.c:1322 (ready_input), OTP-29.1.1.
    pub(super) fn detach_input(self) {
        SYS_MISC_MEM_SZ.fetch_sub(size_of::<FdDataBlock>(), Ordering::Relaxed);
        self.put_ifd(None);
    }

    // Port of erts/emulator/sys/unix/sys_drivers.c:1465 (ready_output), OTP-29.1.1.
    pub(super) fn detach_output(self) {
        SYS_MISC_MEM_SZ.fetch_sub(size_of::<FdDataBlock>(), Ordering::Relaxed);
        self.put_ofd(None);
    }

    // Port of erts/emulator/sys/unix/sys_drivers.c (fd_stop), OTP-29.1.1.
    pub(super) fn free_blocking(self) -> usize {
        if let Some(blocking) = self.blocking() {
            erts_free(ErtsAlcType::SYS_BLOCKING, blocking.0.cast());
            self.put_blocking(None);
            size_of::<BlockingBlock>()
        } else {
            0
        }
    }

    // Port of erts/emulator/sys/unix/sys_drivers.c (fd_stop), OTP-29.1.1.
    pub(super) fn free_fd(self, blocking_size: usize) {
        let ifd = self.ifd();
        let fds = usize::from(ifd.is_some())
            + usize::from(self.ofd().is_some_and(|ofd| Some(ofd) != ifd));
        let size = size_of::<SysDriverDataBlock>() + blocking_size + fds * size_of::<FdDataBlock>();
        self.free();
        SYS_MISC_MEM_SZ.fetch_sub(size, Ordering::Relaxed);
    }

    // Port of erts/emulator/sys/unix/sys_drivers.c (stop), OTP-29.1.1.
    // The spawn driver leaves the DRV_TAB charge in sys_misc_mem_sz at stop.
    pub(super) fn free(self) {
        erts_free(ErtsAlcType::DRV_TAB, self.0.cast());
    }
}

impl FdData {
    reads! {
        pub(super) fd: RawFd,
        psz: i32,
        buf: *mut u8,
        cpos: *mut u8,
        sz: i32,
        pub(super) remain: i32,
    }

    writes! {
        put_fd => fd: RawFd,
        put_psz => psz: i32,
        put_buf => buf: *mut u8,
        put_cpos => cpos: *mut u8,
        put_sz => sz: i32,
        put_remain => remain: i32,
    }

    // Port of erts/emulator/sys/unix/sys_drivers.c (init_fd_data), OTP-29.1.1.
    fn init(place: *mut FdDataBlock, fd: RawFd) -> Self {
        // SAFETY: create_driver_data reserved a distinct, aligned trailing record at place.
        unsafe {
            place.write(FdDataBlock {
                fd,
                pbuf: [0; 4],
                psz: 0,
                buf: ptr::null_mut(),
                cpos: ptr::null_mut(),
                sz: 0,
                remain: 0,
            });
        }
        Self(NonNull::new(place).expect("trailing fd record"))
    }

    pub(super) fn negate_fd(self) {
        self.put_fd(-self.fd());
    }

    pub(super) fn header_size(self) -> usize {
        self.psz() as usize
    }

    pub(super) fn set_header_size(self, size: usize) {
        self.put_psz(size as i32);
    }

    pub(super) fn with_header<R>(self, update: impl FnOnce(&mut [u8; 4]) -> R) -> R {
        // SAFETY: ready_input holds the port lock and only it accesses the packet header.
        update(unsafe { &mut (*self.0.as_ptr()).pbuf })
    }

    // Port of erts/emulator/sys/unix/sys_drivers.c (ready_input, split packet), OTP-29.1.1.
    pub(super) fn start_packet(self, len: usize, received: &[u8]) -> bool {
        let Ok(buffer) = erts_alloc_fnf(ErtsAlcType::FD_ENTRY_BUF, len) else {
            return false;
        };
        SYS_MISC_MEM_SZ.fetch_add(len, Ordering::Relaxed);
        // SAFETY: the fresh allocation has room for the packet and the received prefix.
        let cpos = unsafe {
            ptr::copy_nonoverlapping(received.as_ptr(), buffer.as_ptr(), received.len());
            buffer.as_ptr().add(received.len())
        };
        self.put_buf(buffer.as_ptr());
        self.put_sz(len as i32);
        self.put_remain((len - received.len()) as i32);
        self.put_cpos(cpos);
        true
    }

    pub(super) fn read_remaining(self, fd: RawFd) -> Result<usize, i32> {
        // SAFETY: cpos points at the unfilled suffix of the packet, of length remain.
        let unread = unsafe {
            std::slice::from_raw_parts_mut(
                self.cpos().cast::<MaybeUninit<u8>>(),
                self.remain() as usize,
            )
        };
        sys::read_uninit(fd, unread).map(|bytes| bytes.len())
    }

    pub(super) fn advance(self, len: usize) {
        self.put_cpos(self.cpos().wrapping_add(len));
        self.put_remain(self.remain() - len as i32);
    }

    pub(super) fn output_packet(self, port: Port) {
        // SAFETY: ready_input only outputs the packet once the final read filled its buffer.
        let packet = unsafe { std::slice::from_raw_parts(self.buf(), self.sz() as usize) };
        port.driver_output(Some(packet));
        self.clear();
    }

    // Port of erts/emulator/sys/unix/sys_drivers.c (clear_fd_data), OTP-29.1.1.
    pub(super) fn clear(self) {
        let size = self.sz();
        if size > 0 {
            let buffer = NonNull::new(self.buf()).expect("pending packet has a buffer");
            erts_free(ErtsAlcType::FD_ENTRY_BUF, buffer);
            debug_assert!(SYS_MISC_MEM_SZ.load(Ordering::Relaxed) >= size as usize);
            SYS_MISC_MEM_SZ.fetch_sub(size as usize, Ordering::Relaxed);
        }
        self.put_buf(ptr::null_mut());
        self.put_sz(0);
        self.put_remain(0);
        self.put_cpos(ptr::null_mut());
        self.put_psz(0);
    }
}

impl Blocking {
    reads! {
        pub(crate) pdl: PdlRef,
        res: isize,
        err: i32,
    }

    writes! {
        put_res => res: isize,
        put_err => err: i32,
    }

    // Port of erts/emulator/sys/unix/sys_drivers.c (set_blocking_data), OTP-29.1.1.
    fn alloc(port: Port) -> Self {
        let size = size_of::<BlockingBlock>();
        let block = erts_alloc_fnf(ErtsAlcType::SYS_BLOCKING, size)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::SYS_BLOCKING, size));
        SYS_MISC_MEM_SZ.fetch_add(size, Ordering::Relaxed);
        let blocking = Self(block.cast());
        let pdl = port.pdl_create().expect("a new fd port has no data lock");
        // SAFETY: the blocking allocation is fresh and large enough for its only object.
        unsafe {
            blocking.0.as_ptr().write(BlockingBlock {
                pdl,
                res: 0,
                err: 0,
                pkey: crate::drv::driver_async_port_key(port),
            });
        }
        blocking
    }

    /// Supply `&dd->blocking->pkey` to driver_async while holding the port lock.
    pub(crate) fn with_key<R>(self, submit: impl FnOnce(&mut u32) -> R) -> R {
        // SAFETY: submissions are serialized by the port lock. The worker's result
        // uses different places, including when driver_async invokes it inline.
        submit(unsafe { &mut (*self.0.as_ptr()).pkey })
    }

    /// The worker publishes the result via the async ready queue.
    pub(crate) fn set_result(self, res: isize, err: i32) {
        self.put_res(res);
        self.put_err(err);
    }

    /// Read the result after the async ready queue hands the job back.
    pub(crate) fn result(self) -> (isize, i32) {
        (self.res(), self.err())
    }
}

// Port of erts/emulator/sys/unix/sys_drivers.c (ready_input, read_buf), OTP-29.1.1.
pub(super) fn with_read_buffer<R>(fd: RawFd, consume: impl FnOnce(Result<&[u8], i32>) -> R) -> R {
    let buffer = erts_alloc_fnf(ErtsAlcType::SYS_READ_BUF, READ_BUF_SZ)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::SYS_READ_BUF, READ_BUF_SZ));
    // SAFETY: the allocation owns READ_BUF_SZ bytes, and read initializes the returned prefix.
    let bytes = unsafe {
        std::slice::from_raw_parts_mut(buffer.as_ptr().cast::<MaybeUninit<u8>>(), READ_BUF_SZ)
    };
    let result = consume(sys::read_uninit(fd, bytes));
    erts_free(ErtsAlcType::SYS_READ_BUF, buffer);
    result
}
