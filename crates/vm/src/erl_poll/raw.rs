//! Raw operations for the non-concurrent fallback `ErtsPollSet`.
// Port of erts/emulator/sys/common/erl_poll.c (`erts_pollset` nkp/poll layout,
// `erts_mtx_t`, `poll(2)`), OTP-29.1.1.

#[cfg(target_os = "linux")]
use rustix::io::Errno;
use std::cell::UnsafeCell;
use std::io;
#[cfg(target_os = "linux")]
use std::os::fd::{AsFd, OwnedFd};
use std::os::fd::{BorrowedFd, RawFd};
use std::ptr;
use std::sync::atomic::{AtomicI32, AtomicI64};

// SAFETY: the Linux epoll event buffer only carries opaque numeric descriptor tokens; no event
// contains a pointer that is dereferenced after the buffer moves to its dedicated poll thread.
#[cfg(target_os = "linux")]
unsafe impl Send for super::PollWaitBuffer {}

/// Add or rearm one descriptor in the Linux poll set.
// Port of erts/emulator/sys/common/erl_poll.c (`concurrent_update_pollset`), OTP-29.1.1.
#[cfg(target_os = "linux")]
pub(super) fn epoll_add(
    epoll: &OwnedFd,
    fd: RawFd,
    token: u64,
    flags: rustix::event::epoll::EventFlags,
) -> io::Result<()> {
    // SAFETY: callers keep the registered descriptor alive through the poll registration.
    let source = unsafe { BorrowedFd::borrow_raw(fd) };
    loop {
        match rustix::event::epoll::add(
            epoll.as_fd(),
            source,
            rustix::event::epoll::EventData::new_u64(token),
            flags,
        ) {
            Ok(()) => return Ok(()),
            Err(Errno::INTR) => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

/// Modify or rearm one descriptor in the Linux poll set.
// Port of erts/emulator/sys/common/erl_poll.c (`concurrent_update_pollset`), OTP-29.1.1.
#[cfg(target_os = "linux")]
pub(super) fn epoll_modify(
    epoll: &OwnedFd,
    fd: RawFd,
    token: u64,
    flags: rustix::event::epoll::EventFlags,
) -> io::Result<()> {
    // SAFETY: callers keep the registered descriptor alive through the poll registration.
    let source = unsafe { BorrowedFd::borrow_raw(fd) };
    loop {
        match rustix::event::epoll::modify(
            epoll.as_fd(),
            source,
            rustix::event::epoll::EventData::new_u64(token),
            flags,
        ) {
            Ok(()) => return Ok(()),
            Err(Errno::INTR) => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

/// Delete one descriptor from the Linux poll set.
// Port of erts/emulator/sys/common/erl_poll.c (`concurrent_update_pollset`), OTP-29.1.1.
#[cfg(target_os = "linux")]
pub(super) fn epoll_delete(epoll: &OwnedFd, fd: RawFd) -> io::Result<()> {
    // SAFETY: callers keep the registered descriptor alive through the poll registration.
    let source = unsafe { BorrowedFd::borrow_raw(fd) };
    loop {
        match rustix::event::epoll::delete(epoll.as_fd(), source) {
            Ok(()) => return Ok(()),
            Err(Errno::INTR) => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

/// One descriptor's lazy-update state in the poll fallback set.
// Port of `ErtsFdStatus` in erts/emulator/sys/common/erl_poll.c, OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct ErtsFdStatus {
    pub pix: i32,
    pub used_events: u32,
    pub events: u32,
    pub flags: u16,
}

pub(super) const ERTS_POLLSET_UPDATE_REQ_BLOCK_SIZE: usize = 128;

/// A block of fds waiting to be applied to `poll_fds`.
// Port of `ErtsPollSetUpdateRequestsBlock` in erts/emulator/sys/common/erl_poll.c, OTP-29.1.1.
#[repr(C)]
pub(super) struct ErtsPollSetUpdateRequestsBlock {
    pub next: *mut Self,
    pub len: i32,
    pub fds: [i32; ERTS_POLLSET_UPDATE_REQ_BLOCK_SIZE],
}

/// The nkp/poll `struct erts_pollset` (fallback compilation of `erl_poll.c`).
///
/// `erts_mtx_t` is `pthread_mutex_t`: 40 bytes on x86_64 glibc, 48 on aarch64, which is
/// why `memory_size` differs by 8 between those OTP builds.
// Port of `struct erts_pollset` (`ERTS_POLL_USE_POLL`, `!CONCURRENT_UPDATE`) in
// erts/emulator/sys/common/erl_poll.c, OTP-29.1.1.
#[repr(C)]
pub(super) struct ErtsPollSetFlbk {
    pub id: i32,
    pub internal_fd_limit: i32,
    pub no_of_user_fds: AtomicI64,
    pub next_poll_fds_ix: i32,
    pub no_poll_fds: i32,
    pub poll_fds_len: i32,
    pub poll_fds: *mut libc::pollfd,
    pub fds_status: *mut ErtsFdStatus,
    pub fds_status_len: i32,
    pub update_requests: ErtsPollSetUpdateRequestsBlock,
    pub curr_upd_req_block: *mut ErtsPollSetUpdateRequestsBlock,
    pub have_update_requests: AtomicI32,
    pub mtx: libc::pthread_mutex_t,
    pub timeout_time: i64,
    pub wakeup_state: AtomicI32,
    pub wake_fds: [i32; 2],
}

/// Owner of the C-layout pollset and of the arrays `poll_fds` / `fds_status` point into.
pub(super) struct FallbackSet {
    pub ps: UnsafeCell<ErtsPollSetFlbk>,
    pub poll_fds: UnsafeCell<Vec<libc::pollfd>>,
    pub fds_status: UnsafeCell<Vec<ErtsFdStatus>>,
}

// SAFETY: every field is accessed either as an atomic or under `ps.mtx`.
unsafe impl Send for FallbackSet {}
// SAFETY: the pthread mutex serializes mutation of the vectors and pollset pointers.
unsafe impl Sync for FallbackSet {}

impl FallbackSet {
    pub(super) fn new() -> Box<Self> {
        let set = Box::new(Self {
            ps: UnsafeCell::new(ErtsPollSetFlbk {
                id: -1,
                internal_fd_limit: 0,
                no_of_user_fds: AtomicI64::new(0),
                next_poll_fds_ix: 0,
                no_poll_fds: 0,
                poll_fds_len: 0,
                poll_fds: ptr::null_mut(),
                fds_status: ptr::null_mut(),
                fds_status_len: 0,
                update_requests: ErtsPollSetUpdateRequestsBlock {
                    next: ptr::null_mut(),
                    len: 0,
                    fds: [0; ERTS_POLLSET_UPDATE_REQ_BLOCK_SIZE],
                },
                curr_upd_req_block: ptr::null_mut(),
                have_update_requests: AtomicI32::new(0),
                // SAFETY: storage for `pthread_mutex_init`; not used until `mutex_init` below.
                mtx: unsafe { std::mem::zeroed() },
                timeout_time: 0,
                wakeup_state: AtomicI32::new(0),
                wake_fds: [-1, -1],
            }),
            poll_fds: UnsafeCell::new(Vec::new()),
            fds_status: UnsafeCell::new(Vec::new()),
        });
        // SAFETY: unique owner; mutex and self-pointer are written before the set is shared.
        unsafe {
            let ps = &mut *set.ps.get();
            ps.curr_upd_req_block = ptr::addr_of_mut!(ps.update_requests);
            mutex_init(&mut ps.mtx);
        }
        set
    }
}

pub(super) fn mutex_init(mtx: &mut libc::pthread_mutex_t) {
    // SAFETY: `mtx` is uninitialized storage for a pthread mutex; a null attr is default.
    let rc = unsafe { libc::pthread_mutex_init(mtx, ptr::null()) };
    assert_eq!(rc, 0, "pthread_mutex_init");
}

pub(super) fn mutex_lock(mtx: *mut libc::pthread_mutex_t) {
    // SAFETY: `mtx` is an initialized mutex owned by the fallback set.
    let rc = unsafe { libc::pthread_mutex_lock(mtx) };
    assert_eq!(rc, 0, "pthread_mutex_lock");
}

pub(super) fn mutex_unlock(mtx: *mut libc::pthread_mutex_t) {
    // SAFETY: the calling thread holds `mtx`.
    let rc = unsafe { libc::pthread_mutex_unlock(mtx) };
    assert_eq!(rc, 0, "pthread_mutex_unlock");
}

pub(super) fn poll(fds: *mut libc::pollfd, nfds: libc::nfds_t, timeout: i32) -> i32 {
    // SAFETY: `fds` is the live `poll_fds` array of length `nfds`, not mutated by other
    // threads while the waiter is in `poll` (updates only enqueue and write the wake pipe).
    unsafe { libc::poll(fds, nfds, timeout) }
}

pub(super) fn wake_write(fd: RawFd) {
    // SAFETY: `fd` is the write end of the fallback wakeup pipe.
    let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
    let _ = rustix::io::write(borrowed, &[1]);
}

pub(super) fn drain_wakeup(fd: RawFd) {
    let mut buf = [0u8; 32];
    loop {
        // SAFETY: `fd` is the non-blocking read end of the fallback wakeup pipe.
        let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
        match rustix::io::read(borrowed, &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

pub(super) fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: `fd` is a pipe end this pollset still owns.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: same live descriptor; O_NONBLOCK is a valid status flag.
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
