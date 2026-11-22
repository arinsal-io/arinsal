//! Safe syscall adapter for the ERTS poll API.
//!
//! The event state and one-shot policy live in `check_io`; Linux poll uses epoll,
//! other Unix targets use mio, and the fallback set is the nkp `ErtsPollSet` from `erl_poll.c`.

mod raw;

#[cfg(not(target_os = "linux"))]
use mio::unix::SourceFd;
#[cfg(not(target_os = "linux"))]
use mio::{Events, Interest, Poll, Registry, Token, Waker};
#[cfg(target_os = "linux")]
use rustix::buffer::spare_capacity;
#[cfg(target_os = "linux")]
use rustix::event::Timespec;
#[cfg(target_os = "linux")]
use rustix::event::epoll;
#[cfg(target_os = "linux")]
use rustix::fd::OwnedFd;
#[cfg(target_os = "linux")]
use rustix::io::{Errno, read as read_fd, write as write_fd};
#[cfg(target_os = "linux")]
use rustix::pipe::{PipeFlags, pipe_with};
use std::io;
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
use std::os::fd::RawFd;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

/// No poll events are enabled.
pub(crate) const ERTS_POLL_EV_NONE: u32 = 0;
/// Read readiness.
pub(crate) const ERTS_POLL_EV_IN: u32 = 1;
/// Write readiness.
pub(crate) const ERTS_POLL_EV_OUT: u32 = 2;
/// Poller error or hangup.
pub(crate) const ERTS_POLL_EV_ERR: u32 = 4;
/// Invalid descriptor, returned for failed control operations.
pub(crate) const ERTS_POLL_EV_NVAL: u32 = 8;

/// The operation used to modify a poll set.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ErtsPollOp {
    /// Add a descriptor and its requested interests.
    Add,
    /// Change interests or re-enable a disabled descriptor.
    Mod,
    /// Remove a descriptor.
    Del,
}

/// One result from the poller. `fd` is `None` for the internal wake event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ErtsPollEvent {
    pub fd: Option<RawFd>,
    pub events: u32,
    pub closed: bool,
    pub error: bool,
}

/// Poll state owned by the single ERTS-style poll thread.
pub(crate) struct ErtsPollSet {
    #[cfg(target_os = "linux")]
    control: Arc<PollControl>,
    #[cfg(not(target_os = "linux"))]
    poll: Poll,
    #[cfg(not(target_os = "linux"))]
    events: Events,
}

/// Reusable event storage owned by the thread that calls `erts_poll_wait`.
pub(crate) struct PollWaitBuffer {
    #[cfg(target_os = "linux")]
    events: Vec<epoll::Event>,
}

impl PollWaitBuffer {
    pub(crate) fn new() -> Self {
        Self {
            #[cfg(target_os = "linux")]
            events: Vec::with_capacity(EVENT_CAPACITY),
        }
    }
}

#[cfg(target_os = "linux")]
struct PollControl {
    epoll: OwnedFd,
    wake_read: OwnedFd,
    wake_write: OwnedFd,
}

#[cfg(not(target_os = "linux"))]
struct PollControl {
    registry: Registry,
    waker: Waker,
}

/// Which poll set an operation addresses: the one the poll thread waits on, or the scheduler
/// pollset the schedulers poll themselves.
// Port of erts/emulator/sys/common/erl_check_io.c (pollsetv, sched_pollset), OTP-29.1.1.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PollSetKind {
    Main,
    Scheduler,
    /// The `select(2)` fallback set (`ps->fallback`): descriptors the kernel poller cannot
    /// take, and fds 0-2.
    Fallback,
}

impl PollSetKind {
    fn index(self) -> usize {
        match self {
            Self::Main => 0,
            Self::Scheduler => 1,
            Self::Fallback => unreachable!("the fallback set has no kernel poller"),
        }
    }
}

static POLL_CONTROL: [OnceLock<Arc<PollControl>>; 2] = [OnceLock::new(), OnceLock::new()];
const EVENT_CAPACITY: usize = 512;

/// Return the descriptor limit used to size `drv_ev_state`.
// Port of erts/emulator/sys/common/erl_poll.c (erts_poll_init), OTP-29.1.1.
pub(crate) fn erts_poll_max_fds() -> usize {
    // sysconf(_SC_OPEN_MAX) reports the soft limit on Unix. ERTS uses 24576
    // when macOS reports an unlimited descriptor count.
    rustix::process::getrlimit(rustix::process::Resource::Nofile)
        .current
        .and_then(|limit| usize::try_from(limit).ok())
        .unwrap_or(24_576)
        .max(1)
}

/// Initialize the sole poll set and its out-of-band interrupt.
// Port of erts/emulator/sys/common/erl_poll.c (erts_poll_init), OTP-29.1.1.
pub(crate) fn erts_poll_init(kind: PollSetKind) -> io::Result<ErtsPollSet> {
    #[cfg(target_os = "linux")]
    {
        // Port of erts/emulator/sys/common/erl_poll.c (erts_poll_create_pollset /
        // concurrent_update_pollset): the
        // Linux poll set uses level-triggered EPOLLONESHOT and explicitly re-arms each fd.
        let epoll = epoll::create(epoll::CreateFlags::CLOEXEC)?;
        let (wake_read, wake_write) = pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK)?;
        raw::epoll_add(
            &epoll,
            wake_read.as_raw_fd(),
            wake_read.as_raw_fd() as u64,
            epoll::EventFlags::IN | epoll::EventFlags::ONESHOT,
        )?;
        let control = Arc::new(PollControl {
            epoll,
            wake_read,
            wake_write,
        });
        POLL_CONTROL[kind.index()]
            .set(Arc::clone(&control))
            .map_err(|_| {
                io::Error::new(io::ErrorKind::AlreadyExists, "ERTS poll set initialized")
            })?;
        Ok(ErtsPollSet { control })
    }

    #[cfg(not(target_os = "linux"))]
    {
        let poll = Poll::new()?;
        let registry = poll.registry().try_clone()?;
        let waker = Waker::new(&registry, Token(WAKE_TOKEN))?;
        POLL_CONTROL[kind.index()]
            .set(Arc::new(PollControl { registry, waker }))
            .map_err(|_| {
                io::Error::new(io::ErrorKind::AlreadyExists, "ERTS poll set initialized")
            })?;
        Ok(ErtsPollSet {
            poll,
            events: Events::with_capacity(EVENT_CAPACITY),
        })
    }
}

/// Apply `op` directly to the shared native poll set from the calling thread.
///
/// Linux uses the same level-triggered `EPOLLONESHOT` operations as OTP, so a rearm reports
/// readiness that remained pending after the previous callback. Other Unix targets retain the
/// native Mio registration path. Successful control changes interrupt the poll thread, matching
/// the `wake_poller` path in ERTS.
// Port of erts/emulator/sys/common/erl_poll.c (erts_poll_control), OTP-29.1.1.
pub(crate) fn erts_poll_control(kind: PollSetKind, fd: RawFd, op: ErtsPollOp, events: u32) -> u32 {
    match erts_poll_control_inner(kind, fd, op, events) {
        Ok(()) => {
            // kqueue and epoll take changes while a thread waits (`concurrent_updates`), so
            // only the dedicated poll thread's set is interrupted, as before.
            if kind == PollSetKind::Main {
                let _ = erts_poll_interrupt(kind);
            }
            ERTS_POLL_EV_NONE
        }
        Err(_) => ERTS_POLL_EV_NVAL,
    }
}

fn erts_poll_control_inner(
    kind: PollSetKind,
    fd: RawFd,
    op: ErtsPollOp,
    events: u32,
) -> io::Result<()> {
    if kind == PollSetKind::Fallback {
        return fallback::control(fd, op, events);
    }
    if fd < 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "negative descriptor",
        ));
    }
    #[cfg(target_os = "linux")]
    {
        let control = POLL_CONTROL[kind.index()].get().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotConnected, "ERTS poll set not initialized")
        })?;
        let data = epoll::EventData::new_u64(fd as u64);
        let mut flags = epoll::EventFlags::ONESHOT;
        if events & ERTS_POLL_EV_IN != 0 {
            flags |= epoll::EventFlags::IN;
        }
        if events & ERTS_POLL_EV_OUT != 0 {
            flags |= epoll::EventFlags::OUT;
        }
        match op {
            ErtsPollOp::Add => raw::epoll_add(&control.epoll, fd, data.u64(), flags),
            ErtsPollOp::Mod => match raw::epoll_modify(&control.epoll, fd, data.u64(), flags) {
                Ok(()) => Ok(()),
                Err(error) => {
                    let _ = raw::epoll_delete(&control.epoll, fd);
                    Err(error)
                }
            },
            ErtsPollOp::Del => {
                let _ = raw::epoll_delete(&control.epoll, fd);
                Ok(())
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        let control = POLL_CONTROL[kind.index()].get().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotConnected, "ERTS poll set not initialized")
        })?;
        let token = fd_token(fd)?;
        let mut source = SourceFd(&fd);
        let interest = interest(events)?;
        match op {
            ErtsPollOp::Add => match interest {
                Some(interest) => match control.registry.register(&mut source, token, interest) {
                    Ok(()) => Ok(()),
                    // kqueue EV_ADD also modifies an existing filter; epoll ADD is
                    // only used for a new one. Preserve the common ERTS operation.
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        control.registry.reregister(&mut source, token, interest)
                    }
                    Err(error) => Err(error),
                },
                None => Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "cannot add a descriptor without interests",
                )),
            },
            ErtsPollOp::Mod => match interest {
                Some(interest) => match control.registry.reregister(&mut source, token, interest) {
                    Ok(()) => Ok(()),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        control.registry.register(&mut source, token, interest)
                    }
                    Err(error) => Err(error),
                },
                None => match control.registry.deregister(&mut source) {
                    Ok(()) => Ok(()),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                    Err(error) => Err(error),
                },
            },
            ErtsPollOp::Del => match control.registry.deregister(&mut source) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            },
        }
    }
}

/// Wait for native readiness and copy the batch into a reusable result buffer.
// Port of erts/emulator/sys/common/erl_poll.c (erts_poll_wait), OTP-29.1.1.
pub(crate) fn erts_poll_wait(
    pollset: &mut ErtsPollSet,
    wait_buffer: &mut PollWaitBuffer,
    timeout: Option<Duration>,
    results: &mut Vec<ErtsPollEvent>,
) -> io::Result<()> {
    results.clear();
    #[cfg(target_os = "linux")]
    {
        let timeout = timeout
            .map(Timespec::try_from)
            .transpose()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "poll timeout overflow"))?;
        epoll::wait(
            &pollset.control.epoll,
            spare_capacity(&mut wait_buffer.events),
            timeout.as_ref(),
        )?;
        for event in wait_buffer.events.drain(..) {
            let fd = event.data.u64();
            if fd == pollset.control.wake_read.as_raw_fd() as u64 {
                drain_wake(&pollset.control.wake_read)?;
                raw::epoll_modify(
                    &pollset.control.epoll,
                    pollset.control.wake_read.as_raw_fd(),
                    pollset.control.wake_read.as_raw_fd() as u64,
                    epoll::EventFlags::IN | epoll::EventFlags::ONESHOT,
                )?;
                results.push(ErtsPollEvent {
                    fd: None,
                    events: ERTS_POLL_EV_NONE,
                    closed: false,
                    error: false,
                });
                continue;
            }
            let fd = i32::try_from(fd)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid epoll fd"))?;
            let event_flags = event.flags;
            let readable = event_flags.contains(epoll::EventFlags::IN);
            let writable = event_flags.contains(epoll::EventFlags::OUT);
            let error = event_flags.contains(epoll::EventFlags::ERR);
            let closed = event_flags.intersects(epoll::EventFlags::HUP | epoll::EventFlags::RDHUP);
            let mut flags = ERTS_POLL_EV_NONE;
            if readable {
                flags |= ERTS_POLL_EV_IN;
            }
            if writable {
                flags |= ERTS_POLL_EV_OUT;
            }
            if error || closed {
                flags |= ERTS_POLL_EV_ERR;
            }
            results.push(ErtsPollEvent {
                fd: Some(fd),
                events: flags,
                closed,
                error,
            });
        }
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = wait_buffer;
        pollset.poll.poll(&mut pollset.events, timeout)?;
        for event in &pollset.events {
            let token = event.token();
            if token == Token(WAKE_TOKEN) {
                results.push(ErtsPollEvent {
                    fd: None,
                    events: ERTS_POLL_EV_NONE,
                    closed: false,
                    error: false,
                });
                continue;
            }
            let fd = token_fd(token)?;
            let mut flags = ERTS_POLL_EV_NONE;
            if event.is_readable() {
                flags |= ERTS_POLL_EV_IN;
            }
            if event.is_writable() {
                flags |= ERTS_POLL_EV_OUT;
            }
            if event.is_error() || event.is_read_closed() || event.is_write_closed() {
                flags |= ERTS_POLL_EV_ERR;
            }
            results.push(ErtsPollEvent {
                fd: Some(fd),
                events: flags,
                closed: event.is_read_closed() || event.is_write_closed(),
                error: event.is_error(),
            });
        }
        Ok(())
    }
}

/// Interrupt a thread blocked in [`erts_poll_wait`].
// Port of erts/emulator/sys/common/erl_poll.c (erts_poll_interrupt), OTP-29.1.1.
pub(crate) fn erts_poll_interrupt(kind: PollSetKind) -> io::Result<()> {
    let control = POLL_CONTROL[kind.index()].get().ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotConnected, "ERTS poll set not initialized")
    })?;
    #[cfg(target_os = "linux")]
    {
        loop {
            match write_fd(&control.wake_write, &[1]) {
                Ok(_) => return Ok(()),
                Err(Errno::INTR) => continue,
                // A pending byte already interrupts the waiter.
                Err(Errno::AGAIN) => return Ok(()),
                Err(error) => return Err(error.into()),
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    control.waker.wake()
}

#[cfg(target_os = "linux")]
fn drain_wake(fd: &OwnedFd) -> io::Result<()> {
    let mut bytes = [0u8; 128];
    loop {
        match read_fd(fd, &mut bytes) {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(Errno::INTR) => continue,
            Err(Errno::AGAIN) => return Ok(()),
            Err(error) => return Err(error.into()),
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn fd_token(fd: RawFd) -> io::Result<Token> {
    let token = usize::try_from(fd)
        .ok()
        .and_then(|fd| fd.checked_add(1))
        .filter(|token| *token != WAKE_TOKEN)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "descriptor token overflow"))?;
    Ok(Token(token))
}

#[cfg(not(target_os = "linux"))]
fn token_fd(token: Token) -> io::Result<RawFd> {
    token
        .0
        .checked_sub(1)
        .and_then(|fd| i32::try_from(fd).ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid descriptor token"))
}

#[cfg(not(target_os = "linux"))]
fn interest(events: u32) -> io::Result<Option<Interest>> {
    let readable = events & ERTS_POLL_EV_IN != 0;
    let writable = events & ERTS_POLL_EV_OUT != 0;
    Ok(match (readable, writable) {
        (true, true) => Some(Interest::READABLE.add(Interest::WRITABLE)),
        (true, false) => Some(Interest::READABLE),
        (false, true) => Some(Interest::WRITABLE),
        (false, false) if events & !(ERTS_POLL_EV_ERR | ERTS_POLL_EV_NVAL) == 0 => None,
        (false, false) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsupported ERTS poll events",
            ));
        }
    })
}

/// `erts_poll_wait` on the fallback pollset: wait up to `timeout` (`None` waits for an event
/// or an interrupt) and return the ready descriptors with their events. Called by the
/// standard aux thread, which sleeps in it.
// Port of erts/emulator/sys/common/erl_poll.c (erts_poll_wait_flbk), OTP-29.1.1.
pub(crate) fn erts_poll_wait_flbk(timeout: Option<Duration>) -> Vec<(RawFd, u32)> {
    fallback::wait(timeout)
}

/// Interrupt the thread waiting in [`erts_poll_wait_flbk`].
// Port of erts/emulator/sys/common/erl_poll.c (erts_poll_interrupt_flbk), OTP-29.1.1.
pub(crate) fn erts_poll_interrupt_flbk() {
    fallback::interrupt();
}

/// `erts_poll_info` `memory_size` of the nkp/poll fallback set.
// Port of erts/emulator/sys/common/erl_poll.c (`erts_poll_info` / `erts_poll_info_flbk`), OTP-29.1.1.
pub(crate) fn fallback_poll_memory_size() -> u64 {
    fallback::memory_size()
}

/// The poll(2) fallback poll set (`ERTS_POLL_USE_FALLBACK`, nkp `erl_poll.c`).
///
/// Port of erts/emulator/sys/common/erl_poll.c (`erts_poll_create_pollset`, `erts_poll_control`,
/// `grow_fds_status`, `grow_poll_fds`, `erts_poll_wait` / `save_result`), OTP-29.1.1.
mod fallback {
    use super::raw::{
        self, ERTS_POLLSET_UPDATE_REQ_BLOCK_SIZE, ErtsFdStatus, ErtsPollSetFlbk,
        ErtsPollSetUpdateRequestsBlock, FallbackSet,
    };
    use super::{
        ERTS_POLL_EV_ERR, ERTS_POLL_EV_IN, ERTS_POLL_EV_NONE, ERTS_POLL_EV_NVAL, ERTS_POLL_EV_OUT,
        ErtsPollOp,
    };
    use std::io;
    use std::os::fd::{IntoRawFd, RawFd};
    use std::ptr;
    use std::sync::OnceLock;
    use std::sync::atomic::Ordering;

    static SET: OnceLock<Box<FallbackSet>> = OnceLock::new();

    const ERTS_POLL_FD_FLG_INURQ: u16 = 1;
    const ERTS_POLL_FD_FLG_RST: u16 = 2;
    const ERTS_FD_TABLE_MIN_LENGTH: i32 = 1024;
    const ERTS_FD_TABLE_EXP_THRESHOLD: i32 = 2048 * 1024;

    fn set() -> &'static FallbackSet {
        SET.get_or_init(create)
    }

    fn create() -> Box<FallbackSet> {
        // Port of erts_poll_create_pollset + create_wakeup_pipe: control the pipe
        // before publishing `wake_fds` / `internal_fd_limit`, otherwise poll_control
        // treats the pipe as an internal fd and returns NVAL.
        let set = FallbackSet::new();
        let (read, write) = crate::port::pipe_cloexec().expect("fallback wakeup pipe");
        let read = read.into_raw_fd();
        let write = write.into_raw_fd();
        raw::set_nonblocking(read).expect("wakeup pipe nonblocking");
        raw::set_nonblocking(write).expect("wakeup pipe nonblocking");
        let mut do_wake = false;
        lock(&set);
        poll_control(&set, read, ErtsPollOp::Add, ERTS_POLL_EV_IN, &mut do_wake);
        let mut ignored = Vec::new();
        handle_update_requests(&set, &mut ignored);
        raw::drain_wakeup(read);
        {
            let ps = ps(&set);
            ps.wake_fds = [read, write];
            if ps.internal_fd_limit <= write {
                ps.internal_fd_limit = write + 1;
            }
            if ps.internal_fd_limit <= read {
                ps.internal_fd_limit = read + 1;
            }
            ps.no_of_user_fds.store(0, Ordering::Relaxed);
        }
        unlock(&set);
        if do_wake {
            raw::wake_write(write);
        }
        set
    }

    fn max_fds() -> i32 {
        i32::try_from(super::erts_poll_max_fds()).unwrap_or(i32::MAX)
    }

    fn lock(set: &FallbackSet) {
        // SAFETY: `mtx` is initialized in `FallbackSet::new` and outlives `set`.
        raw::mutex_lock(unsafe { ptr::addr_of_mut!((*set.ps.get()).mtx) });
    }

    fn unlock(set: &FallbackSet) {
        // SAFETY: the calling thread holds `ps.mtx`.
        raw::mutex_unlock(unsafe { ptr::addr_of_mut!((*set.ps.get()).mtx) });
    }

    // The pthread mutex (`ps->mtx`) is the exclusive lock, as in erts.
    #[allow(clippy::mut_from_ref)]
    fn ps(set: &FallbackSet) -> &mut ErtsPollSetFlbk {
        // SAFETY: the caller holds `ps.mtx`, or is the unique owner in `create`.
        unsafe { &mut *set.ps.get() }
    }

    // Port of erts/emulator/sys/common/erl_poll.c (`erts_poll_new_table_len`), OTP-29.1.1.
    fn erts_poll_new_table_len(old_len: i32, need_len: i32) -> i32 {
        if need_len < ERTS_FD_TABLE_MIN_LENGTH {
            return ERTS_FD_TABLE_MIN_LENGTH;
        }
        let mut new_len = old_len.max(ERTS_FD_TABLE_MIN_LENGTH);
        while new_len < need_len {
            if new_len < ERTS_FD_TABLE_EXP_THRESHOLD {
                new_len = new_len.saturating_mul(2);
            } else {
                new_len = new_len.saturating_add(ERTS_FD_TABLE_EXP_THRESHOLD);
            }
        }
        new_len
    }

    // Port of erts/emulator/sys/common/erl_poll.c (`grow_poll_fds`), OTP-29.1.1.
    fn grow_poll_fds(set: &FallbackSet, min_ix: i32) {
        let ps = ps(set);
        let mut new_len = erts_poll_new_table_len(ps.poll_fds_len, min_ix + 1);
        if new_len > max_fds() {
            new_len = max_fds();
        }
        let old_len = ps.poll_fds_len as usize;
        // SAFETY: `ps.mtx` is held; this is the only live `&mut` of `poll_fds`.
        let fds = unsafe { &mut *set.poll_fds.get() };
        fds.resize(
            new_len as usize,
            libc::pollfd {
                fd: -1,
                events: 0,
                revents: 0,
            },
        );
        for slot in &mut fds[old_len..] {
            slot.fd = -1;
            slot.events = 0;
            slot.revents = 0;
        }
        ps.poll_fds = fds.as_mut_ptr();
        ps.poll_fds_len = new_len;
    }

    // Port of erts/emulator/sys/common/erl_poll.c (`grow_fds_status`), OTP-29.1.1.
    fn grow_fds_status(set: &FallbackSet, min_fd: i32) {
        let ps = ps(set);
        let mut new_len = erts_poll_new_table_len(ps.fds_status_len, min_fd + 1);
        if new_len > max_fds() {
            new_len = max_fds();
        }
        let old_len = ps.fds_status_len as usize;
        // SAFETY: `ps.mtx` is held; this is the only live `&mut` of `fds_status`.
        let status = unsafe { &mut *set.fds_status.get() };
        status.resize(
            new_len as usize,
            ErtsFdStatus {
                pix: -1,
                used_events: 0,
                events: 0,
                flags: 0,
            },
        );
        for slot in &mut status[old_len..] {
            slot.pix = -1;
            slot.used_events = 0;
            slot.events = 0;
            slot.flags = 0;
        }
        ps.fds_status = status.as_mut_ptr();
        ps.fds_status_len = new_len;
    }

    #[allow(clippy::mut_from_ref)]
    fn status_at(set: &FallbackSet, fd: i32) -> &mut ErtsFdStatus {
        // SAFETY: `ps.mtx` is held and `fd` is in `0..fds_status_len`.
        let status = unsafe { &mut *set.fds_status.get() };
        &mut status[fd as usize]
    }

    #[allow(clippy::mut_from_ref)]
    fn poll_fds(set: &FallbackSet) -> &mut [libc::pollfd] {
        let ps = ps(set);
        // SAFETY: `poll_fds` is the vector of length `poll_fds_len`, pinned by `ps.mtx`.
        unsafe { std::slice::from_raw_parts_mut(ps.poll_fds, ps.poll_fds_len as usize) }
    }

    // Port of ev2pollev (fallback) in erts/emulator/sys/common/erl_poll.c, OTP-29.1.1.
    fn ev2pollev(ev: u32) -> i16 {
        let mut res = 0i16;
        if ev & ERTS_POLL_EV_IN != 0 {
            res |= libc::POLLIN;
            res |= libc::POLLRDNORM;
        }
        if ev & ERTS_POLL_EV_OUT != 0 {
            res |= libc::POLLOUT;
        }
        res
    }

    // Port of pollev2ev (fallback) in erts/emulator/sys/common/erl_poll.c, OTP-29.1.1.
    fn pollev2ev(ev: i16) -> u32 {
        let mut res = 0u32;
        let ev = ev as u16;
        if ev & (libc::POLLIN as u16 | libc::POLLRDNORM as u16) != 0 {
            res |= ERTS_POLL_EV_IN;
        }
        if ev & libc::POLLOUT as u16 != 0 {
            res |= ERTS_POLL_EV_OUT;
        }
        if ev & (libc::POLLERR as u16 | libc::POLLHUP as u16) != 0 {
            res |= ERTS_POLL_EV_ERR;
        }
        if ev & libc::POLLNVAL as u16 != 0 {
            res |= ERTS_POLL_EV_NVAL;
        }
        res
    }

    // Port of enqueue_update_request in erts/emulator/sys/common/erl_poll.c, OTP-29.1.1.
    fn enqueue_update_request(set: &FallbackSet, fd: i32) {
        if status_at(set, fd).flags & ERTS_POLL_FD_FLG_INURQ != 0 {
            return;
        }
        let ps = ps(set);
        if ps.update_requests.len == 0 {
            ps.have_update_requests.store(1, Ordering::Relaxed);
        }
        let mut urqbp = ps.curr_upd_req_block;
        // SAFETY: `curr_upd_req_block` is either the embedded block or a heap block we own.
        unsafe {
            if (*urqbp).len as usize == ERTS_POLLSET_UPDATE_REQ_BLOCK_SIZE {
                let extra = Box::into_raw(Box::new(ErtsPollSetUpdateRequestsBlock {
                    next: urqbp,
                    len: 0,
                    fds: [0; ERTS_POLLSET_UPDATE_REQ_BLOCK_SIZE],
                }));
                ps.curr_upd_req_block = extra;
                urqbp = extra;
            }
            status_at(set, fd).flags |= ERTS_POLL_FD_FLG_INURQ;
            let len = (*urqbp).len as usize;
            (*urqbp).fds[len] = fd;
            (*urqbp).len += 1;
        }
    }

    fn free_update_requests_block(set: &FallbackSet, urqbp: *mut ErtsPollSetUpdateRequestsBlock) {
        let embedded = ptr::addr_of_mut!(ps(set).update_requests);
        if urqbp != embedded {
            // SAFETY: extra blocks are allocated with `Box::into_raw` in enqueue.
            unsafe { drop(Box::from_raw(urqbp)) };
        } else {
            // SAFETY: `urqbp` is the embedded `update_requests` field.
            unsafe { (*urqbp).len = 0 };
        }
    }

    // Port of update_pollset (poll) in erts/emulator/sys/common/erl_poll.c, OTP-29.1.1.
    fn update_pollset(set: &FallbackSet, ready: &mut Vec<(RawFd, u32)>, fd: i32) {
        let reset = {
            let st = status_at(set, fd);
            let reset = st.flags & ERTS_POLL_FD_FLG_RST != 0;
            st.flags &= !ERTS_POLL_FD_FLG_RST;
            reset
        };
        let events = status_at(set, fd).events;
        if !reset && status_at(set, fd).used_events == events {
            return;
        }
        if events == 0 {
            if reset {
                ready.push((fd, ERTS_POLL_EV_NONE));
            }
            let pix = status_at(set, fd).pix;
            if pix < 0 {
                return;
            }
            let ps = ps(set);
            ps.no_of_user_fds.fetch_sub(1, Ordering::Relaxed);
            ps.no_poll_fds -= 1;
            let last_pix = ps.no_poll_fds;
            if pix != last_pix {
                let fds = poll_fds(set);
                fds[pix as usize] = fds[last_pix as usize];
                let moved = fds[pix as usize].fd;
                status_at(set, moved).pix = pix;
            }
            let fds = poll_fds(set);
            fds[last_pix as usize] = libc::pollfd {
                fd: -1,
                events: 0,
                revents: 0,
            };
            let st = status_at(set, fd);
            st.pix = -1;
            st.used_events = 0;
        } else {
            let mut pix = status_at(set, fd).pix;
            if pix < 0 {
                let ps = ps(set);
                ps.no_of_user_fds.fetch_add(1, Ordering::Relaxed);
                pix = ps.no_poll_fds;
                ps.no_poll_fds += 1;
                status_at(set, fd).pix = pix;
                if pix >= ps.poll_fds_len {
                    grow_poll_fds(set, pix);
                }
                poll_fds(set)[pix as usize].fd = fd;
            }
            let fds = poll_fds(set);
            fds[pix as usize].events = ev2pollev(events);
            let st = status_at(set, fd);
            st.used_events = events;
        }
    }

    // Port of handle_update_requests in erts/emulator/sys/common/erl_poll.c, OTP-29.1.1.
    fn handle_update_requests(set: &FallbackSet, ready: &mut Vec<(RawFd, u32)>) {
        let mut urqbp = ps(set).curr_upd_req_block;
        while !urqbp.is_null() {
            // SAFETY: `urqbp` is the embedded block or a heap block still in the chain.
            let (len, fds_copy, next) = unsafe { ((*urqbp).len, (*urqbp).fds, (*urqbp).next) };
            for i in 0..len {
                let fd = fds_copy[i as usize];
                if status_at(set, fd).flags & ERTS_POLL_FD_FLG_INURQ != 0 {
                    status_at(set, fd).flags &= !ERTS_POLL_FD_FLG_INURQ;
                    update_pollset(set, ready, fd);
                }
            }
            free_update_requests_block(set, urqbp);
            urqbp = next;
        }
        let ps = ps(set);
        ps.curr_upd_req_block = ptr::addr_of_mut!(ps.update_requests);
        ps.have_update_requests.store(0, Ordering::Relaxed);
    }

    // Port of poll_control (!CONCURRENT_UPDATE) in erts/emulator/sys/common/erl_poll.c, OTP-29.1.1.
    fn poll_control(
        set: &FallbackSet,
        fd: RawFd,
        op: ErtsPollOp,
        events: u32,
        do_wake: &mut bool,
    ) -> u32 {
        let max = max_fds();
        if fd < 0 || fd >= max {
            return ERTS_POLL_EV_NVAL;
        }
        {
            let ps = ps(set);
            if fd < ps.internal_fd_limit && (fd == ps.wake_fds[0] || fd == ps.wake_fds[1]) {
                return ERTS_POLL_EV_NVAL;
            }
        }
        if fd >= ps(set).fds_status_len {
            grow_fds_status(set, fd);
        }
        let st = status_at(set, fd);
        match op {
            ErtsPollOp::Del => {
                st.flags |= ERTS_POLL_FD_FLG_RST;
                st.events = 0;
            }
            ErtsPollOp::Add | ErtsPollOp::Mod => {
                st.events = events & (ERTS_POLL_EV_IN | ERTS_POLL_EV_OUT);
            }
        }
        *do_wake = true;
        let new_events = status_at(set, fd).events;
        enqueue_update_request(set, fd);
        new_events
    }

    pub(super) fn control(fd: RawFd, op: ErtsPollOp, events: u32) -> io::Result<()> {
        if fd < 0 || (cfg!(target_os = "macos") && fd as usize >= libc::FD_SETSIZE) {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        let set = set();
        let mut do_wake = false;
        lock(set);
        let res = poll_control(set, fd, op, events, &mut do_wake);
        let wake = ps(set).wake_fds[1];
        unlock(set);
        if do_wake {
            raw::wake_write(wake);
        }
        if res == ERTS_POLL_EV_NVAL {
            Err(io::Error::from(io::ErrorKind::InvalidInput))
        } else {
            Ok(())
        }
    }

    // Port of save_result (poll) in erts/emulator/sys/common/erl_poll.c, OTP-29.1.1.
    fn save_result(set: &FallbackSet, ready: &mut Vec<(RawFd, u32)>) {
        let (wake_fd, no_poll_fds, first_ix) = {
            let ps = ps(set);
            let no_poll_fds = ps.no_poll_fds;
            let first_ix = if ps.next_poll_fds_ix < no_poll_fds {
                ps.next_poll_fds_ix
            } else {
                0
            };
            (ps.wake_fds[0], no_poll_fds, first_ix)
        };
        let mut i = first_ix;
        let mut end_ix = no_poll_fds;
        loop {
            while i < end_ix {
                let (fd, revents) = {
                    let fds = poll_fds(set);
                    (fds[i as usize].fd, fds[i as usize].revents)
                };
                if revents != 0 {
                    if fd == wake_fd {
                        raw::drain_wakeup(wake_fd);
                        i += 1;
                        continue;
                    }
                    ready.push((fd, pollev2ev(revents)));
                    status_at(set, fd).events = 0;
                    enqueue_update_request(set, fd);
                }
                i += 1;
            }
            if i == first_ix {
                break;
            }
            i = 0;
            end_ix = first_ix;
        }
        ps(set).next_poll_fds_ix = i;
    }

    // Port of erts_poll_wait (poll) in erts/emulator/sys/common/erl_poll.c, OTP-29.1.1:
    // apply queued updates, poll(2), then collect the results; an interrupted poll returns
    // no events and the caller (the aux thread loop) checks its work and polls again.
    pub(super) fn wait(timeout: Option<std::time::Duration>) -> Vec<(RawFd, u32)> {
        let set = set();
        let mut ready = Vec::new();
        lock(set);
        if ps(set).have_update_requests.load(Ordering::Relaxed) != 0 {
            handle_update_requests(set, &mut ready);
        }
        let fds = ps(set).poll_fds;
        let nfds = ps(set).no_poll_fds.max(0) as libc::nfds_t;
        unlock(set);
        let timeout = timeout.map_or(-1, |t| i32::try_from(t.as_millis()).unwrap_or(i32::MAX));
        if raw::poll(fds, nfds, timeout) > 0 {
            lock(set);
            save_result(set, &mut ready);
            unlock(set);
        }
        ready
    }

    // Port of erts_poll_interrupt (poll) in erts/emulator/sys/common/erl_poll.c, OTP-29.1.1:
    // write to the wakeup pipe.
    pub(super) fn interrupt() {
        let set = set();
        lock(set);
        let wake = ps(set).wake_fds[1];
        unlock(set);
        raw::wake_write(wake);
    }

    // Port of erts_poll_info in erts/emulator/sys/common/erl_poll.c, OTP-29.1.1.
    pub(super) fn memory_size() -> u64 {
        let set = set();
        lock(set);
        let size = {
            let ps = ps(set);
            let mut size = std::mem::size_of::<ErtsPollSetFlbk>();
            size += ps.fds_status_len as usize * std::mem::size_of::<ErtsFdStatus>();
            size += ps.poll_fds_len as usize * std::mem::size_of::<libc::pollfd>();
            let mut urqbp = ps.update_requests.next;
            while !urqbp.is_null() {
                size += std::mem::size_of::<ErtsPollSetUpdateRequestsBlock>();
                // SAFETY: extra blocks are allocated in enqueue and still linked.
                urqbp = unsafe { (*urqbp).next };
            }
            size
        };
        unlock(set);
        size as u64
    }

    #[cfg(test)]
    pub(super) fn pollset_sizeof() -> usize {
        std::mem::size_of::<ErtsPollSetFlbk>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    #[test]
    fn fallback_pollset_layout_matches_erts() {
        use raw::{ErtsFdStatus, ErtsPollSetFlbk, ErtsPollSetUpdateRequestsBlock};
        similar_asserts::assert_eq!(size_of::<ErtsFdStatus>(), 16);
        similar_asserts::assert_eq!(size_of::<ErtsPollSetUpdateRequestsBlock>(), 528);
        similar_asserts::assert_eq!(offset_of!(ErtsPollSetFlbk, mtx), 600);
        similar_asserts::assert_eq!(
            size_of::<ErtsPollSetFlbk>(),
            600 + size_of::<libc::pthread_mutex_t>() + 24
        );
        #[cfg(target_arch = "x86_64")]
        similar_asserts::assert_eq!(size_of::<ErtsPollSetFlbk>(), 664);
        #[cfg(target_arch = "aarch64")]
        similar_asserts::assert_eq!(size_of::<ErtsPollSetFlbk>(), 672);
    }

    #[test]
    fn fallback_memory_size_is_erts_poll_info() {
        let size = fallback_poll_memory_size();
        let pollset = fallback::pollset_sizeof() as u64;
        let arrays =
            1024 * size_of::<raw::ErtsFdStatus>() as u64 + 1024 * size_of::<libc::pollfd>() as u64;
        similar_asserts::assert_eq!(size, pollset + arrays);
        #[cfg(target_arch = "x86_64")]
        similar_asserts::assert_eq!(size, 25_240);
        #[cfg(target_arch = "aarch64")]
        similar_asserts::assert_eq!(size, 25_248);
    }
}
