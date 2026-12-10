//! Raw operations for the non-concurrent fallback `ErtsPollSet`.
// Port of erts/emulator/sys/common/erl_poll.c (`erts_pollset` nkp layout: poll(2) on Linux,
// select(2) with `_DARWIN_UNLIMITED_SELECT` on Darwin; `erts_mtx_t`), OTP-29.1.1.

use arinsal_thr_progress::ethread::{ErtsMtx, erts_mtx_lock, erts_mtx_unlock};
#[cfg(target_os = "macos")]
use rustix::buffer::spare_capacity;
#[cfg(target_os = "macos")]
use rustix::event::FdSetElement;
#[cfg(target_os = "macos")]
use rustix::event::Timespec;
#[cfg(target_os = "macos")]
use rustix::event::kqueue;
#[cfg(target_os = "macos")]
use rustix::fd::AsFd;
use rustix::io::Errno;
#[cfg(target_os = "macos")]
use rustix::io::Errno as KqueueErrno;
use std::cell::UnsafeCell;
use std::io;
#[cfg(target_os = "linux")]
use std::os::fd::{AsFd, OwnedFd};
use std::os::fd::{BorrowedFd, RawFd};
use std::pin::Pin;
use std::ptr;
use std::sync::atomic::{AtomicI32, AtomicI64};

// SAFETY: the Linux epoll event buffer only carries opaque numeric descriptor tokens; no event
// contains a pointer that is dereferenced after the buffer moves to its dedicated poll thread.
#[cfg(target_os = "linux")]
unsafe impl Send for super::PollWaitBuffer {}

// SAFETY: the kqueue event buffer stores copied event records. Its `udata` values are integer
// ERTS event masks cast to pointers and are never dereferenced after the buffer moves.
#[cfg(target_os = "macos")]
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

/// Apply the two filters used by ERTS for one kqueue descriptor.
// Port of erts/emulator/sys/common/erl_poll.c (`concurrent_update_pollset`), OTP-29.1.1.
#[cfg(target_os = "macos")]
pub(super) fn kqueue_update(
    queue: &rustix::fd::OwnedFd,
    fd: RawFd,
    op: super::ErtsPollOp,
    events: u32,
    oneshot: bool,
) -> io::Result<()> {
    use super::{ERTS_POLL_EV_IN, ERTS_POLL_EV_OUT};
    use kqueue::{Event, EventFilter, EventFlags};

    if op == super::ErtsPollOp::Add
        && matches!(
            fd,
            libc::STDIN_FILENO | libc::STDOUT_FILENO | libc::STDERR_FILENO
        )
    {
        // ERTS routes standard descriptors through its fallback because macOS kqueue does not
        // report the close state needed by `noshell`.
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "standard descriptors use the poll fallback",
        ));
    }

    let dispatch = if oneshot {
        EventFlags::from_bits_retain(libc::EV_DISPATCH)
    } else {
        EventFlags::empty()
    };
    let (read_flags, write_flags) = match op {
        super::ErtsPollOp::Add => (
            EventFlags::ADD
                | dispatch
                | if events & ERTS_POLL_EV_IN == 0 {
                    EventFlags::DISABLE
                } else {
                    EventFlags::empty()
                },
            EventFlags::ADD
                | dispatch
                | if events & ERTS_POLL_EV_OUT == 0 {
                    EventFlags::DISABLE
                } else {
                    EventFlags::empty()
                },
        ),
        super::ErtsPollOp::Mod => (
            dispatch
                | if events & ERTS_POLL_EV_IN != 0 {
                    EventFlags::ENABLE
                } else {
                    EventFlags::DISABLE
                },
            dispatch
                | if events & ERTS_POLL_EV_OUT != 0 {
                    EventFlags::ENABLE
                } else {
                    EventFlags::DISABLE
                },
        ),
        super::ErtsPollOp::Del => (EventFlags::DELETE, EventFlags::DELETE),
    };
    let user_data = if op == super::ErtsPollOp::Del {
        ptr::null_mut()
    } else {
        ERTS_POLL_EV_IN as usize as *mut libc::c_void
    };
    let write_user_data = if op == super::ErtsPollOp::Del {
        ptr::null_mut()
    } else {
        ERTS_POLL_EV_OUT as usize as *mut libc::c_void
    };
    let changes = [
        Event::new(EventFilter::Read(fd), read_flags, user_data),
        Event::new(EventFilter::Write(fd), write_flags, write_user_data),
    ];

    match kqueue_apply(queue, &changes, 0) {
        Ok(()) => Ok(()),
        Err(_) if op == super::ErtsPollOp::Del => Ok(()),
        Err(error) => {
            kqueue_remove_after_error(queue, fd);
            Err(error)
        }
    }
}

/// Wait for kqueue results into the reusable ERTS poll buffer.
// Port of erts/emulator/sys/common/erl_poll.c (`check_fd_events`), OTP-29.1.1.
#[cfg(target_os = "macos")]
pub(super) fn kqueue_wait(
    queue: &rustix::fd::OwnedFd,
    events: &mut Vec<kqueue::Event>,
    timeout: Option<&Timespec>,
) -> io::Result<()> {
    // SAFETY: kqueue removes filters when the registered descriptor closes; no Rust
    // reference is stored in the queue (`udata` is an integer event mask). `spare_capacity`
    // provides writable event slots for the kernel results.
    unsafe { kqueue::kevent_timespec(queue.as_fd(), &[], spare_capacity(events), timeout) }
        .map(|_| ())
        .map_err(Into::into)
}

// Port of the kevent syscall steps in erts/emulator/sys/common/erl_poll.c
// (`concurrent_update_pollset`, `check_fd_events`), OTP-29.1.1.
#[cfg(target_os = "macos")]
fn kqueue_apply(
    queue: &rustix::fd::OwnedFd,
    changes: &[kqueue::Event],
    result_capacity: usize,
) -> io::Result<()> {
    let mut results = Vec::with_capacity(result_capacity);
    let timeout = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    loop {
        // SAFETY: changes contain descriptor IDs managed by check_io, and the result buffer has
        // `result_capacity` writable slots. kqueue copies both lists during this nonblocking call.
        // With no result slots this is erl_poll.c's `kevent(kp_fd, evts, len, NULL, 0, &ts)`;
        // rustix's `spare_capacity` asserts a nonzero capacity, so pass the empty slice.
        match unsafe {
            kqueue::kevent_timespec(
                queue.as_fd(),
                changes,
                results.spare_capacity_mut(),
                Some(&timeout),
            )
        } {
            Ok(_) => return Ok(()),
            Err(KqueueErrno::INTR) => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

/// Remove both filters after an unsuccessful add or modify.
// Port of erts/emulator/sys/common/erl_poll.c (`concurrent_update_pollset` error cleanup), OTP-29.1.1.
#[cfg(target_os = "macos")]
fn kqueue_remove_after_error(queue: &rustix::fd::OwnedFd, fd: RawFd) {
    use kqueue::{Event, EventFilter, EventFlags};

    let changes = [
        Event::new(
            EventFilter::Write(fd),
            EventFlags::DELETE | EventFlags::RECEIPT,
            ptr::null_mut(),
        ),
        Event::new(
            EventFilter::Read(fd),
            EventFlags::DELETE | EventFlags::RECEIPT,
            ptr::null_mut(),
        ),
    ];
    let _ = kqueue_apply(queue, &changes, 2);
}

/// One descriptor's lazy-update state in the fallback set.
// Port of `ErtsFdStatus` in erts/emulator/sys/common/erl_poll.c, OTP-29.1.1: `pix` exists only
// with `ERTS_POLL_USE_POLL`.
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct ErtsFdStatus {
    #[cfg(not(target_os = "macos"))]
    pub pix: i32,
    pub used_events: u32,
    pub events: u32,
    pub flags: u16,
}

/// `ERTS_fd_set` of a `_DARWIN_UNLIMITED_SELECT` build: an `fd_set` of `sz` bytes at `ptr`.
// Port of `ERTS_fd_set` in erts/emulator/sys/common/erl_poll.c, OTP-29.1.1.
#[cfg(target_os = "macos")]
#[repr(C)]
pub(super) struct ErtsFdSet {
    pub sz: usize,
    pub ptr: *mut FdSetElement,
}

#[cfg(target_os = "macos")]
impl ErtsFdSet {
    const EMPTY: Self = Self {
        sz: 0,
        ptr: ptr::null_mut(),
    };
}

/// The storage the four `ERTS_fd_set`s of the select set point into (Darwin `fd_mask` words).
#[cfg(target_os = "macos")]
#[derive(Default)]
pub(super) struct SelectFds {
    pub input: Vec<FdSetElement>,
    pub res_input: Vec<FdSetElement>,
    pub output: Vec<FdSetElement>,
    pub res_output: Vec<FdSetElement>,
}

/// The arrays the pollset points into besides `fds_status`: the `pollfd` array with poll, the
/// four fd sets with select.
#[cfg(not(target_os = "macos"))]
pub(super) type PollArrays = Vec<libc::pollfd>;
/// The arrays the pollset points into besides `fds_status`: the `pollfd` array with poll, the
/// four fd sets with select.
#[cfg(target_os = "macos")]
pub(super) type PollArrays = SelectFds;

pub(super) const ERTS_POLLSET_UPDATE_REQ_BLOCK_SIZE: usize = 128;

/// A block of fds waiting to be applied to `poll_fds`.
// Port of `ErtsPollSetUpdateRequestsBlock` in erts/emulator/sys/common/erl_poll.c, OTP-29.1.1.
#[repr(C)]
pub(super) struct ErtsPollSetUpdateRequestsBlock {
    pub next: *mut Self,
    pub len: i32,
    pub fds: [i32; ERTS_POLLSET_UPDATE_REQ_BLOCK_SIZE],
}

/// The nkp `struct erts_pollset` (fallback compilation of `erl_poll.c`): poll on Linux,
/// select on Darwin.
///
/// `erts_mtx_t` is `pthread_mutex_t`: 40 bytes on x86_64 glibc, 48 on aarch64 and 64 on
/// Darwin, which is why `memory_size` differs between those OTP builds.
// Port of `struct erts_pollset` (`ERTS_POLL_USE_POLL` / `ERTS_POLL_USE_SELECT`,
// `!CONCURRENT_UPDATE`) in erts/emulator/sys/common/erl_poll.c, OTP-29.1.1.
#[repr(C)]
pub(super) struct ErtsPollSetFlbk {
    pub locked: UnsafeCell<PollSetLocked>,
    pub wakeup_state: AtomicI32,
    pub wake_fds: [i32; 2],
}

/// The prefix of the fallback pollset protected by its pthread mutex.
#[repr(C)]
pub(super) struct PollSetLocked {
    pub id: i32,
    pub internal_fd_limit: i32,
    pub no_of_user_fds: AtomicI64,
    #[cfg(not(target_os = "macos"))]
    pub next_poll_fds_ix: i32,
    #[cfg(not(target_os = "macos"))]
    pub no_poll_fds: i32,
    #[cfg(not(target_os = "macos"))]
    pub poll_fds_len: i32,
    #[cfg(not(target_os = "macos"))]
    pub poll_fds: *mut libc::pollfd,
    #[cfg(target_os = "macos")]
    pub next_sel_fd: i32,
    #[cfg(target_os = "macos")]
    pub max_fd: i32,
    #[cfg(target_os = "macos")]
    pub input_fds: ErtsFdSet,
    #[cfg(target_os = "macos")]
    pub res_input_fds: ErtsFdSet,
    #[cfg(target_os = "macos")]
    pub output_fds: ErtsFdSet,
    #[cfg(target_os = "macos")]
    pub res_output_fds: ErtsFdSet,
    pub fds_status: *mut ErtsFdStatus,
    pub fds_status_len: i32,
    pub update_requests: ErtsPollSetUpdateRequestsBlock,
    pub curr_upd_req_block: *mut ErtsPollSetUpdateRequestsBlock,
    pub have_update_requests: AtomicI32,
    pub mtx: ErtsMtx,
    pub timeout_time: i64,
}

/// Owner of the C-layout pollset and of the arrays its `poll_fds` (Linux) or fd sets (Darwin)
/// and `fds_status` point into.
pub(super) struct FallbackSet {
    pub ps: ErtsPollSetFlbk,
    pub arrays: UnsafeCell<PollArrays>,
    pub fds_status: UnsafeCell<Vec<ErtsFdStatus>>,
}

// SAFETY: mutable fields are accessed atomically or under the pollset mutex.
unsafe impl Send for FallbackSet {}
// SAFETY: the pthread mutex serializes mutation of the vectors and pollset pointers.
unsafe impl Sync for FallbackSet {}

impl FallbackSet {
    pub(super) fn new() -> Box<Self> {
        let set = Box::new(Self {
            ps: ErtsPollSetFlbk {
                locked: UnsafeCell::new(PollSetLocked {
                    id: -1,
                    internal_fd_limit: 0,
                    no_of_user_fds: AtomicI64::new(0),
                    #[cfg(not(target_os = "macos"))]
                    next_poll_fds_ix: 0,
                    #[cfg(not(target_os = "macos"))]
                    no_poll_fds: 0,
                    #[cfg(not(target_os = "macos"))]
                    poll_fds_len: 0,
                    #[cfg(not(target_os = "macos"))]
                    poll_fds: ptr::null_mut(),
                    #[cfg(target_os = "macos")]
                    next_sel_fd: 0,
                    #[cfg(target_os = "macos")]
                    max_fd: -1,
                    #[cfg(target_os = "macos")]
                    input_fds: ErtsFdSet::EMPTY,
                    #[cfg(target_os = "macos")]
                    res_input_fds: ErtsFdSet::EMPTY,
                    #[cfg(target_os = "macos")]
                    output_fds: ErtsFdSet::EMPTY,
                    #[cfg(target_os = "macos")]
                    res_output_fds: ErtsFdSet::EMPTY,
                    fds_status: ptr::null_mut(),
                    fds_status_len: 0,
                    update_requests: ErtsPollSetUpdateRequestsBlock {
                        next: ptr::null_mut(),
                        len: 0,
                        fds: [0; ERTS_POLLSET_UPDATE_REQ_BLOCK_SIZE],
                    },
                    curr_upd_req_block: ptr::null_mut(),
                    have_update_requests: AtomicI32::new(0),
                    mtx: ErtsMtx::new(),
                    timeout_time: 0,
                }),
                wakeup_state: AtomicI32::new(0),
                wake_fds: [-1, -1],
            },
            arrays: UnsafeCell::new(PollArrays::default()),
            fds_status: UnsafeCell::new(Vec::new()),
        });
        // SAFETY: unique owner; the self-pointer is written before the set is shared.
        unsafe {
            let ps = &mut *set.ps.locked.get();
            ps.curr_upd_req_block = ptr::addr_of_mut!(ps.update_requests);
        }
        set
    }
}

/// `ps->mtx`, in place in the boxed set, which never moves.
fn pollset_mtx(set: &FallbackSet) -> Pin<&ErtsMtx> {
    // SAFETY: `FallbackSet::new` boxes the set before sharing it, and the box is dropped only
    // with the set, so the mutex stays at this address until it is destroyed.
    unsafe { Pin::new_unchecked(&*ptr::addr_of!((*set.ps.locked.get()).mtx)) }
}

/// `erts_mtx_lock(&ps->mtx)`.
pub(super) fn lock(set: &FallbackSet) {
    erts_mtx_lock(pollset_mtx(set));
}

/// `erts_mtx_unlock(&ps->mtx)`.
pub(super) fn unlock(set: &FallbackSet) {
    // SAFETY: the calling thread holds the pollset mutex, taken by `lock` without a guard.
    unsafe { erts_mtx_unlock(pollset_mtx(set)) };
}

#[allow(clippy::mut_from_ref)]
pub(super) fn locked(set: &FallbackSet) -> &mut PollSetLocked {
    // SAFETY: the caller holds the mutex, or is initializing the unpublished pollset.
    unsafe { &mut *set.ps.locked.get() }
}

/// Wait on the fallback set's `pollfd` array with `ppoll(2)` (`ERTS_POLL_USE_POLL` with
/// `HAVE_PPOLL`, nanosecond timeout).
// Port of erts/emulator/sys/common/erl_poll.c (check_fd_events, ppoll), OTP-29.1.1.
#[cfg(not(target_os = "macos"))]
pub(super) fn ppoll(
    fds: *mut libc::pollfd,
    nfds: libc::nfds_t,
    timeout: Option<&rustix::event::Timespec>,
) -> i32 {
    let ts = timeout.map(|t| libc::timespec {
        tv_sec: t.tv_sec as _,
        tv_nsec: t.tv_nsec as _,
    });
    let tsp = ts.as_ref().map_or(std::ptr::null(), std::ptr::from_ref);
    // SAFETY: `fds` is the live `poll_fds` array of length `nfds`, not mutated by other
    // threads while the waiter is in `ppoll` (updates only enqueue and write the wake pipe);
    // `tsp` is null or points at `ts`, alive for the call; a null sigmask keeps the mask.
    unsafe { libc::ppoll(fds, nfds, tsp, std::ptr::null()) }
}

/// `ERTS_SELECT` of a `_DARWIN_UNLIMITED_SELECT` build: select(2) over `nfds` descriptors of
/// the given fd sets, without an except set. rustix calls `select$DARWIN_EXTSN`, which takes
/// sets longer than `FD_SETSIZE`.
// Port of erts/emulator/sys/common/erl_poll.c (ERTS_SELECT), OTP-29.1.1.
#[cfg(target_os = "macos")]
pub(super) fn erts_select(
    nfds: i32,
    readfds: Option<&mut [FdSetElement]>,
    writefds: Option<&mut [FdSetElement]>,
    timeout: Option<&Timespec>,
) -> Result<i32, Errno> {
    // SAFETY: the sets cover `nfds` descriptors (erl_poll.c sizes them with ERTS_FD_SIZE for
    // the highest registered descriptor). A descriptor closed under the set makes select fail
    // with EBADF, which the caller handles as erl_poll.c does.
    unsafe { rustix::event::select(nfds, readfds, writefds, None, timeout) }
}

pub(super) fn wake_write(fd: RawFd) {
    // SAFETY: `fd` is the write end of the fallback wakeup pipe.
    let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
    super::write_wakeup(borrowed).expect("write to fallback wakeup pipe");
}

pub(super) fn drain_wakeup(fd: RawFd, wakeup_state: &AtomicI32) {
    // SAFETY: `fd` is the non-blocking read end of the fallback wakeup pipe.
    let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
    super::cleanup_wakeup_pipe(borrowed, wakeup_state).expect("drain fallback wakeup pipe");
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

/// `psi->tpd` (erl_check_io.c `ErtsPollThread.tpd`): a pointer to a managed thread's tpd, which
/// lives for the process. It is written by `erts_create_pollset_thread` and read by
/// `erts_check_io`, both on the thread that owns that tpd.
pub(super) struct PsiTpd(std::sync::atomic::AtomicPtr<arinsal_thr_progress::ErtsThrPrgrData>);

impl PsiTpd {
    pub(super) const fn new() -> Self {
        Self(std::sync::atomic::AtomicPtr::new(ptr::null_mut()))
    }

    pub(super) fn set(&self, tpd: Option<&'static arinsal_thr_progress::ErtsThrPrgrData>) {
        let tpd = tpd.map_or(ptr::null_mut(), |tpd| ptr::from_ref(tpd).cast_mut());
        self.0.store(tpd, std::sync::atomic::Ordering::Relaxed);
    }

    #[inline]
    pub(super) fn get(&self) -> Option<&'static arinsal_thr_progress::ErtsThrPrgrData> {
        // SAFETY: null or a managed tpd, which is never freed; only its owning thread reads it
        // (`erts_check_io` on the record that thread created), as erts uses `psi->tpd`.
        unsafe { self.0.load(std::sync::atomic::Ordering::Relaxed).as_ref() }
    }
}

/// `psi->pollres`: the poll result array of one poll thread record. erts reads and writes it
/// without a lock: only the thread that waits on the record (`erts_check_io(psi, ...)`) uses it.
// Port of erts/emulator/sys/common/erl_check_io.c:151-156 (`ErtsPollThread.pollres`),
// OTP-29.1.1.
pub(super) struct PsiPollres(UnsafeCell<super::PollThreadBuffers>);

// SAFETY: only the thread that waits on the owning record touches the array (see `with`).
unsafe impl Sync for PsiPollres {}

impl PsiPollres {
    pub(super) fn new(buffers: super::PollThreadBuffers) -> Self {
        Self(UnsafeCell::new(buffers))
    }

    /// Run `f` on the array; called only by the thread that waits on the record.
    #[inline]
    pub(super) fn with<R>(&self, f: impl FnOnce(&mut super::PollThreadBuffers) -> R) -> R {
        // SAFETY: as erts' `psi->pollres`, only the one thread that waits on this record calls
        // `erts_check_io` on it, and `f` does not re-enter it, so this is the only reference.
        f(unsafe { &mut *self.0.get() })
    }
}
