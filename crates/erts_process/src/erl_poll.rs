//! ERTS kernel and fallback pollsets.
//!
//! The event state and one-shot policy live in `check_io`; Linux poll uses epoll,
//! macOS poll uses kqueue, and the fallback set is the nkp `ErtsPollSet` from `erl_poll.c`.
// Port of erts/emulator/sys/common/erl_poll.c, OTP-29.1.1.

mod raw;

#[cfg(target_os = "linux")]
use rustix::buffer::spare_capacity;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use rustix::event::Timespec;
#[cfg(target_os = "linux")]
use rustix::event::epoll;
#[cfg(target_os = "macos")]
use rustix::event::kqueue;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use rustix::fd::OwnedFd;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use rustix::io::{Errno, read as read_fd, write as write_fd};
use std::io;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::fd::AsRawFd;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// No poll events are enabled.
pub const ERTS_POLL_EV_NONE: u32 = 0;
/// Read readiness.
pub const ERTS_POLL_EV_IN: u32 = 1;
/// Write readiness.
pub const ERTS_POLL_EV_OUT: u32 = 2;
/// Poller error or hangup.
pub const ERTS_POLL_EV_ERR: u32 = 4;
/// Invalid descriptor, returned for failed control operations.
pub const ERTS_POLL_EV_NVAL: u32 = 8;

/// The operation used to modify a poll set.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErtsPollOp {
    /// Add a descriptor and its requested interests.
    Add,
    /// Change interests or re-enable a disabled descriptor.
    Mod,
    /// Remove a descriptor.
    Del,
}

/// One result from the poller. `fd` is `None` for the internal wake event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ErtsPollEvent {
    /// Descriptor for this result.
    pub fd: Option<RawFd>,
    /// ERTS poll event mask.
    pub events: u32,
    /// The descriptor has hung up.
    pub closed: bool,
    /// The native poller reported an error.
    pub error: bool,
}

/// Poll state owned by the single ERTS-style poll thread.
pub struct ErtsPollSet {
    control: PollControl,
}

/// Reusable event storage owned by the thread that calls `erts_poll_wait`.
pub struct PollWaitBuffer {
    #[cfg(target_os = "linux")]
    events: Vec<epoll::Event>,
    #[cfg(target_os = "macos")]
    events: Vec<kqueue::Event>,
}

/// The poll thread record addressed by `ssi->psi`.
// Port of erts/emulator/sys/common/erl_check_io.c (ErtsPollThread), OTP-29.1.1.
pub struct ErtsPollThread {
    ps: PollSet,
    /// The native poll results and reusable wait storage owned by this poll thread.
    pub buffers: Mutex<Option<PollThreadBuffers>>,
}

enum PollSet {
    Kernel(Arc<ErtsPollSet>),
    Fallback(&'static raw::FallbackSet),
}

/// Result storage for a native poll thread.
pub struct PollThreadBuffers {
    /// Native event storage.
    pub wait: PollWaitBuffer,
    /// Translated poll events.
    pub events: Vec<ErtsPollEvent>,
}

impl ErtsPollThread {
    /// Create the poll thread record for a kernel pollset.
    pub fn new(pollset: Arc<ErtsPollSet>, wait: PollWaitBuffer) -> Self {
        Self {
            ps: PollSet::Kernel(pollset),
            buffers: Mutex::new(Some(PollThreadBuffers {
                wait,
                events: Vec::with_capacity(EVENT_CAPACITY),
            })),
        }
    }

    /// Create the standard auxiliary thread's record for the fallback pollset.
    pub fn fallback() -> Self {
        Self {
            ps: PollSet::Fallback(fallback::set()),
            buffers: Mutex::new(None),
        }
    }

    /// The native pollset used by the kernel poll loop.
    pub fn kernel_pollset(&self) -> &ErtsPollSet {
        let PollSet::Kernel(pollset) = &self.ps else {
            unreachable!("native poll loop requires a kernel pollset")
        };
        pollset
    }

    /// Whether this thread waits in the fallback pollset.
    pub fn is_fallback(&self) -> bool {
        matches!(&self.ps, PollSet::Fallback(_))
    }

    /// Set or reset the interrupt on this poll thread's pollset.
    // Port of erts/emulator/sys/common/erl_check_io.c (erts_check_io_interrupt), OTP-29.1.1.
    pub fn erts_check_io_interrupt(&self, set: bool) {
        match &self.ps {
            PollSet::Kernel(pollset) => {
                let _ = erts_poll_interrupt(pollset, set);
            }
            PollSet::Fallback(pollset) => fallback::interrupt(pollset, set),
        }
    }
}

// Port of erts/emulator/sys/common/erl_check_io.c (psiv), OTP-29.1.1.
static PSIV: OnceLock<Box<[ErtsPollThread]>> = OnceLock::new();

/// Install the permanent poll records in fallback, scheduler, and dedicated-thread order.
// Port of erts/emulator/sys/common/erl_check_io.c (erts_init_check_io), OTP-29.1.1.
pub fn init_poll_threads(
    scheduler: Option<ErtsPollThread>,
    dedicated: impl IntoIterator<Item = ErtsPollThread>,
) {
    let poll_threads = std::iter::once(ErtsPollThread::fallback())
        .chain(scheduler)
        .chain(dedicated)
        .collect();
    assert!(
        PSIV.set(poll_threads).is_ok(),
        "poll thread records are initialized once"
    );
}

/// Get the poll thread record at its OTP index. A runtime without I/O has no poll threads.
// Port of erts/emulator/sys/common/erl_check_io.c (erts_create_pollset_thread), OTP-29.1.1.
pub fn erts_create_pollset_thread(
    id: i32,
    scheduler_polling: bool,
) -> Option<&'static ErtsPollThread> {
    let offset = 1 + i32::from(scheduler_polling);
    PSIV.get().map(|threads| &threads[(id + offset) as usize])
}

/// Initialize the `select(2)` fallback pollset before the I/O threads start.
// Port of erts/emulator/sys/common/erl_check_io.c (erts_init_check_io), OTP-29.1.1.
pub fn erts_poll_init_flbk() {
    fallback::init();
}

/// Apply a control operation to the `select(2)` fallback pollset.
// Port of erts/emulator/sys/common/erl_poll.c (erts_poll_control_flbk), OTP-29.1.1.
pub fn erts_poll_control_flbk(fd: RawFd, op: ErtsPollOp, events: u32) -> u32 {
    match fallback::control(fd, op, events) {
        Ok(()) => ERTS_POLL_EV_NONE,
        Err(_) => ERTS_POLL_EV_NVAL,
    }
}

struct PollControl {
    #[cfg(target_os = "linux")]
    epoll: OwnedFd,
    #[cfg(target_os = "macos")]
    kqueue: OwnedFd,
    wake_read: Option<OwnedFd>,
    wake_write: Option<OwnedFd>,
    wakeup_state: AtomicI32,
    oneshot: bool,
}

const EVENT_CAPACITY: usize = 512;

const ERTS_POLL_NOT_WOKEN: i32 = 0;
const ERTS_POLL_WOKEN: i32 = -1;
const ERTS_POLL_WOKEN_INTR: i32 = 1;

// Port of erts/emulator/sys/common/erl_poll.c (wake_poller), OTP-29.1.1.
fn wake_poller(wakeup_state: &AtomicI32, interrupted: bool) -> bool {
    if interrupted {
        wakeup_state.swap(ERTS_POLL_WOKEN_INTR, Ordering::Release) == ERTS_POLL_NOT_WOKEN
    } else {
        wakeup_state
            .compare_exchange(
                ERTS_POLL_NOT_WOKEN,
                ERTS_POLL_WOKEN,
                Ordering::Release,
                Ordering::Relaxed,
            )
            .is_ok()
    }
}

// Port of erts/emulator/sys/common/erl_poll.c (woke_up), OTP-29.1.1.
fn woke_up(wakeup_state: &AtomicI32) {
    if wakeup_state.load(Ordering::Acquire) == ERTS_POLL_NOT_WOKEN {
        let _ = wakeup_state.compare_exchange(
            ERTS_POLL_NOT_WOKEN,
            ERTS_POLL_WOKEN,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }
}

/// Return the descriptor limit used to size `drv_ev_state`.
// Port of erts/emulator/sys/common/erl_poll.c (erts_poll_init), OTP-29.1.1.
pub fn erts_poll_max_fds() -> usize {
    // sysconf(_SC_OPEN_MAX) reports the soft limit on Unix. ERTS uses 24576
    // when macOS reports an unlimited descriptor count.
    rustix::process::getrlimit(rustix::process::Resource::Nofile)
        .current
        .and_then(|limit| usize::try_from(limit).ok())
        .unwrap_or(24_576)
        .max(1)
}

/// Initialize a poll set and its thread-owned result buffer.
// Port of erts/emulator/sys/common/erl_poll.c (erts_poll_init), OTP-29.1.1.
pub fn erts_poll_init(id: i32) -> io::Result<(ErtsPollSet, PollWaitBuffer)> {
    // erts_poll_create_pollset / create_wakeup_pipe: concurrent kernel pollsets
    // use a wakeup pipe only on the scheduler set.
    #[cfg(target_os = "linux")]
    let epoll = epoll::create(epoll::CreateFlags::CLOEXEC)?;
    #[cfg(target_os = "macos")]
    let kqueue = kqueue::kqueue()?;
    let (wake_read, wake_write, wakeup_state) = if id < 0 {
        // Port of erl_poll.c create_wakeup_pipe: pipe() then SET_NONBLOCKING on both ends.
        let (read, write) = rustix::pipe::pipe()?;
        raw::set_nonblocking(read.as_raw_fd())?;
        raw::set_nonblocking(write.as_raw_fd())?;
        (Some(read), Some(write), ERTS_POLL_NOT_WOKEN)
    } else {
        (None, None, ERTS_POLL_WOKEN)
    };
    let pollset = ErtsPollSet {
        control: PollControl {
            #[cfg(target_os = "linux")]
            epoll,
            #[cfg(target_os = "macos")]
            kqueue,
            wake_read,
            wake_write,
            wakeup_state: AtomicI32::new(wakeup_state),
            oneshot: id != -1,
        },
    };
    if let Some(wake_read) = &pollset.control.wake_read {
        erts_poll_control_inner(
            &pollset,
            wake_read.as_raw_fd(),
            ErtsPollOp::Add,
            ERTS_POLL_EV_IN,
        )?;
    }
    Ok((
        pollset,
        PollWaitBuffer {
            events: Vec::with_capacity(EVENT_CAPACITY),
        },
    ))
}

/// Apply `op` directly to the shared native poll set from the calling thread.
///
/// Linux uses the same level-triggered `EPOLLONESHOT` operations as OTP. macOS uses paired
/// kqueue read/write filters and `EV_DISPATCH` for normal pollsets.
// Port of erts/emulator/sys/common/erl_poll.c (erts_poll_control), OTP-29.1.1.
pub fn erts_poll_control(
    pollset: &ErtsPollSet,
    fd: RawFd,
    op: ErtsPollOp,
    events: u32,
    wake_poller: bool,
) -> u32 {
    match erts_poll_control_inner(pollset, fd, op, events) {
        Ok(()) => {
            if wake_poller {
                let _ = pollset.control.wake_poller(false);
            }
            ERTS_POLL_EV_NONE
        }
        Err(_) => ERTS_POLL_EV_NVAL,
    }
}

fn erts_poll_control_inner(
    pollset: &ErtsPollSet,
    fd: RawFd,
    op: ErtsPollOp,
    events: u32,
) -> io::Result<()> {
    if fd < 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "negative descriptor",
        ));
    }
    #[cfg(target_os = "linux")]
    {
        let control = &pollset.control;
        let data = epoll::EventData::new_u64(fd as u64);
        let mut flags = epoll::EventFlags::empty();
        if control.oneshot {
            flags |= epoll::EventFlags::ONESHOT;
        }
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

    #[cfg(target_os = "macos")]
    {
        let control = &pollset.control;
        raw::kqueue_update(&control.kqueue, fd, op, events, control.oneshot)
    }
}

/// Wait for native readiness and copy the batch into a reusable result buffer.
// Port of erts/emulator/sys/common/erl_poll.c (erts_poll_wait), OTP-29.1.1.
pub fn erts_poll_wait(
    pollset: &ErtsPollSet,
    wait_buffer: &mut PollWaitBuffer,
    timeout: Option<Duration>,
    results: &mut Vec<ErtsPollEvent>,
) -> io::Result<()> {
    results.clear();
    let control = &pollset.control;
    let is_woken = control.wake_read.is_some()
        && control.wakeup_state.load(Ordering::Acquire) != ERTS_POLL_NOT_WOKEN;
    let do_wait = !is_woken && timeout != Some(Duration::ZERO);
    let timeout = if do_wait {
        timeout
    } else {
        Some(Duration::ZERO)
    };
    let mut kernel_timeout = timeout
        .map(Timespec::try_from)
        .transpose()
        .map_err(|_| Errno::INVAL)?;
    let deadline = timeout
        .filter(|_| do_wait)
        .and_then(|duration| Instant::now().checked_add(duration));
    if do_wait {
        arinsal_thr_progress::erts_thr_progress_prepare_wait();
        crate::msacc::erts_msacc_set_state(crate::MsaccState::Sleep);
    }
    let polled = loop {
        #[cfg(target_os = "linux")]
        let result = epoll::wait(
            &control.epoll,
            spare_capacity(&mut wait_buffer.events),
            kernel_timeout.as_ref(),
        );
        #[cfg(target_os = "macos")]
        let result = raw::kqueue_wait(
            &control.kqueue,
            &mut wait_buffer.events,
            kernel_timeout.as_ref(),
        );
        if result.is_err() || !wait_buffer.events.is_empty() || !do_wait {
            break result;
        }
        if let Some(end) = deadline {
            let remaining = end.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break result;
            }
            kernel_timeout = Some(Timespec::try_from(remaining).expect("shorter poll timeout"));
        }
    };
    if do_wait {
        arinsal_thr_progress::erts_thr_progress_finalize_wait();
        crate::msacc::erts_msacc_set_state(crate::MsaccState::CheckIo);
    }
    if control.wake_read.is_some() {
        woke_up(&control.wakeup_state);
    }
    polled?;
    if wait_buffer.events.is_empty() {
        return Err(io::Error::from(io::ErrorKind::TimedOut));
    }
    #[cfg(target_os = "linux")]
    {
        for event in wait_buffer.events.drain(..) {
            let fd = event.data.u64();
            if let Some(wake_read) = &control.wake_read
                && fd == wake_read.as_raw_fd() as u64
            {
                cleanup_wakeup_pipe(wake_read, &control.wakeup_state)?;
                continue;
            }
            let fd = i32::try_from(fd).map_err(|_| Errno::INVAL)?;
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
    }

    #[cfg(target_os = "macos")]
    {
        for event in wait_buffer.events.drain(..) {
            let fd = match event.filter() {
                kqueue::EventFilter::Read(fd) | kqueue::EventFilter::Write(fd) => fd,
                _ => continue,
            };
            if let Some(wake_read) = &control.wake_read
                && wake_read.as_raw_fd() == fd
            {
                cleanup_wakeup_pipe(wake_read, &control.wakeup_state)?;
                continue;
            }
            let event_flags = event.flags();
            results.push(ErtsPollEvent {
                fd: Some(fd),
                events: event.udata() as usize as u32,
                closed: event_flags.contains(kqueue::EventFlags::EOF),
                error: event_flags.contains(kqueue::EventFlags::ERROR),
            });
        }
    }
    if results.is_empty() {
        let interrupted = control.wake_read.is_some()
            && control
                .wakeup_state
                .swap(ERTS_POLL_NOT_WOKEN, Ordering::Acquire)
                == ERTS_POLL_WOKEN_INTR;
        return Err(io::Error::from(if interrupted {
            io::ErrorKind::Interrupted
        } else {
            io::ErrorKind::WouldBlock
        }));
    }
    Ok(())
}

/// Set or reset the interrupt for a wake-enabled pollset.
// Port of erts/emulator/sys/common/erl_poll.c (erts_poll_interrupt), OTP-29.1.1.
fn erts_poll_interrupt(pollset: &ErtsPollSet, set: bool) -> io::Result<()> {
    let control = &pollset.control;
    if set {
        control.wake_poller(true)?;
    } else if control.wake_write.is_some() {
        control
            .wakeup_state
            .store(ERTS_POLL_NOT_WOKEN, Ordering::SeqCst);
    }
    Ok(())
}

impl PollControl {
    // Port of erts/emulator/sys/common/erl_poll.c (wake_poller), OTP-29.1.1.
    fn wake_poller(&self, interrupted: bool) -> io::Result<()> {
        let Some(wake_write) = &self.wake_write else {
            return Ok(());
        };
        if wake_poller(&self.wakeup_state, interrupted) {
            write_wakeup(wake_write)?;
        }
        Ok(())
    }
}

fn write_wakeup(fd: impl std::os::fd::AsFd) -> io::Result<()> {
    loop {
        match write_fd(&fd, b"!") {
            Ok(_) | Err(Errno::AGAIN) => return Ok(()),
            Err(Errno::INTR) => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

// Port of erts/emulator/sys/common/erl_poll.c (cleanup_wakeup_pipe), OTP-29.1.1.
fn cleanup_wakeup_pipe(fd: impl std::os::fd::AsFd, wakeup_state: &AtomicI32) -> io::Result<()> {
    let mut bytes = [0u8; 32];
    let mut interrupted = false;
    loop {
        match read_fd(&fd, &mut bytes) {
            Ok(0) | Err(Errno::AGAIN) => break,
            Ok(_) => interrupted = true,
            Err(Errno::INTR) => continue,
            Err(error) => return Err(error.into()),
        }
    }
    if interrupted {
        wakeup_state.store(ERTS_POLL_WOKEN_INTR, Ordering::Relaxed);
    }
    Ok(())
}

#[cfg(test)]
mod wakeup_tests {
    use super::*;

    #[test]
    fn scheduler_poll_coalesces_and_consumes_interrupts() {
        let (pollset, mut wait) = erts_poll_init(-1).unwrap();
        let mut events = Vec::new();
        let read = pollset.control.wake_read.as_ref().unwrap();
        let mut bytes = [0u8; 4];

        erts_poll_interrupt(&pollset, true).unwrap();
        erts_poll_interrupt(&pollset, true).unwrap();
        assert_eq!(read_fd(read, &mut bytes).unwrap(), 1);

        erts_poll_interrupt(&pollset, false).unwrap();
        let error =
            erts_poll_wait(&pollset, &mut wait, Some(Duration::ZERO), &mut events).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(
            pollset.control.wakeup_state.load(Ordering::Relaxed),
            ERTS_POLL_WOKEN
        );

        erts_poll_interrupt(&pollset, false).unwrap();
        erts_poll_interrupt(&pollset, true).unwrap();
        let error =
            erts_poll_wait(&pollset, &mut wait, Some(Duration::ZERO), &mut events).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert!(events.is_empty());
        assert_eq!(
            pollset.control.wakeup_state.load(Ordering::Relaxed),
            ERTS_POLL_NOT_WOKEN
        );

        erts_poll_interrupt(&pollset, true).unwrap();
        assert_eq!(read_fd(read, &mut bytes).unwrap(), 1);
    }
}

/// `erts_poll_wait` on the fallback pollset: wait up to `timeout` (`None` waits for an event
/// or an interrupt) and return the ready descriptors with their events. Called by the
/// standard aux thread, which sleeps in it.
// Port of erts/emulator/sys/common/erl_poll.c (erts_poll_wait_flbk), OTP-29.1.1.
pub fn erts_poll_wait_flbk(timeout: Option<Duration>) -> Vec<(RawFd, u32)> {
    fallback::wait(timeout)
}

/// `erts_poll_info` `memory_size` of the nkp/poll fallback set.
// Port of erts/emulator/sys/common/erl_poll.c (`erts_poll_info` / `erts_poll_info_flbk`), OTP-29.1.1.
pub fn fallback_poll_memory_size() -> u64 {
    fallback::memory_size()
}

/// The poll(2) fallback poll set (`ERTS_POLL_USE_FALLBACK`, nkp `erl_poll.c`).
///
/// Port of erts/emulator/sys/common/erl_poll.c (`erts_poll_create_pollset`, `erts_poll_control`,
/// `grow_fds_status`, `grow_poll_fds`, `erts_poll_wait` / `save_result`), OTP-29.1.1.
mod fallback {
    use super::raw::{
        self, ERTS_POLLSET_UPDATE_REQ_BLOCK_SIZE, ErtsFdStatus, ErtsPollSetFlbk,
        ErtsPollSetUpdateRequestsBlock, FallbackSet, lock, locked as ps, unlock,
    };
    use super::{
        ERTS_POLL_EV_ERR, ERTS_POLL_EV_IN, ERTS_POLL_EV_NONE, ERTS_POLL_EV_NVAL, ERTS_POLL_EV_OUT,
        ERTS_POLL_NOT_WOKEN, ErtsPollOp, wake_poller, woke_up,
    };
    use std::io;
    use std::os::fd::{IntoRawFd, RawFd};
    use std::ptr;
    use std::sync::OnceLock;
    use std::sync::atomic::Ordering;

    static FLBK_POLLSET: OnceLock<Box<FallbackSet>> = OnceLock::new();

    const ERTS_POLL_FD_FLG_INURQ: u16 = 1;
    const ERTS_POLL_FD_FLG_RST: u16 = 2;
    const ERTS_FD_TABLE_MIN_LENGTH: i32 = 1024;
    const ERTS_FD_TABLE_EXP_THRESHOLD: i32 = 2048 * 1024;

    pub(super) fn set() -> &'static FallbackSet {
        FLBK_POLLSET
            .get()
            .expect("erts_init_check_io has not initialized flbk_pollset")
    }

    pub(super) fn init() {
        assert!(
            FLBK_POLLSET.set(create()).is_ok(),
            "flbk_pollset initialized twice"
        );
    }

    fn create() -> Box<FallbackSet> {
        // Port of erts_poll_create_pollset + create_wakeup_pipe: control the pipe
        // before publishing `wake_fds` / `internal_fd_limit`, otherwise poll_control
        // treats the pipe as an internal fd and returns NVAL.
        let mut set = FallbackSet::new();
        let (read, write) = rustix::pipe::pipe().expect("fallback wakeup pipe");
        let read = read.into_raw_fd();
        let write = write.into_raw_fd();
        raw::set_nonblocking(read).expect("wakeup pipe nonblocking");
        raw::set_nonblocking(write).expect("wakeup pipe nonblocking");
        let mut do_wake = false;
        lock(&set);
        poll_control(&set, read, ErtsPollOp::Add, ERTS_POLL_EV_IN, &mut do_wake);
        unlock(&set);
        if do_wake {
            // create_wakeup_pipe sets the state before publishing the pipe descriptors.
            wake_poller(&set.ps.wakeup_state, false);
        }
        set.ps.wake_fds = [read, write];
        {
            let ps = ps(&set);
            if ps.internal_fd_limit <= write {
                ps.internal_fd_limit = write + 1;
            }
            if ps.internal_fd_limit <= read {
                ps.internal_fd_limit = read + 1;
            }
        }
        handle_update_requests(&set, &mut Vec::new());
        ps(&set).no_of_user_fds.store(0, Ordering::Relaxed);
        raw::drain_wakeup(read, &set.ps.wakeup_state);
        set
    }

    fn max_fds() -> i32 {
        i32::try_from(super::erts_poll_max_fds()).unwrap_or(i32::MAX)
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
            if fd < ps.internal_fd_limit && set.ps.wake_fds.contains(&fd) {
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
        unlock(set);
        if do_wake && wake_poller(&set.ps.wakeup_state, false) {
            raw::wake_write(set.ps.wake_fds[1]);
        }
        if res == ERTS_POLL_EV_NVAL {
            Err(io::Error::from(io::ErrorKind::InvalidInput))
        } else {
            Ok(())
        }
    }

    // Port of save_result (poll) in erts/emulator/sys/common/erl_poll.c, OTP-29.1.1.
    fn save_result(set: &FallbackSet, ready: &mut Vec<(RawFd, u32)>) {
        let (no_poll_fds, first_ix) = {
            let ps = ps(set);
            let no_poll_fds = ps.no_poll_fds;
            let first_ix = if ps.next_poll_fds_ix < no_poll_fds {
                ps.next_poll_fds_ix
            } else {
                0
            };
            (no_poll_fds, first_ix)
        };
        let wake_fd = set.ps.wake_fds[0];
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
                        raw::drain_wakeup(wake_fd, &set.ps.wakeup_state);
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
        let pollset = ps(set);
        #[cfg(not(target_os = "macos"))]
        let fds = pollset.poll_fds;
        let nfds = pollset.no_poll_fds.max(0) as libc::nfds_t;
        // The used prefix of `poll_fds`, taken under the lock; as for poll(2) below, only this
        // waiter changes the array, in `handle_update_requests` under the lock.
        #[cfg(target_os = "macos")]
        let fds = &mut poll_fds(set)[..nfds as usize];
        unlock(set);
        // do_wait of erts_poll_wait: a zero timeout, or readiness already found while handling
        // the update requests, never sleeps.
        let do_wait = set.ps.wakeup_state.load(Ordering::Acquire) == ERTS_POLL_NOT_WOKEN
            && timeout != Some(std::time::Duration::ZERO)
            && ready.is_empty();
        let timeout = if do_wait {
            timeout.map_or(-1, |t| i32::try_from(t.as_millis()).unwrap_or(i32::MAX))
        } else {
            0
        };
        // erl_poll.c:1955,2001: only the blocking poll counts as a thread progress wait; the
        // aux thread handles the returned events with a confirmed progress value.
        if do_wait {
            arinsal_thr_progress::erts_thr_progress_prepare_wait();
            crate::msacc::erts_msacc_set_state(crate::MsaccState::Sleep);
        }
        #[cfg(not(target_os = "macos"))]
        let polled = raw::poll(fds, nfds, timeout);
        #[cfg(target_os = "macos")]
        let polled = raw::select_poll(fds, timeout);
        if do_wait {
            arinsal_thr_progress::erts_thr_progress_finalize_wait();
            crate::msacc::erts_msacc_set_state(crate::MsaccState::CheckIo);
        }
        woke_up(&set.ps.wakeup_state);
        if polled > 0 {
            lock(set);
            save_result(set, &mut ready);
            if ready.is_empty() {
                set.ps
                    .wakeup_state
                    .swap(ERTS_POLL_NOT_WOKEN, Ordering::Acquire);
            }
            unlock(set);
        }
        ready
    }

    // Port of erts_poll_interrupt (poll) in erts/emulator/sys/common/erl_poll.c, OTP-29.1.1.
    pub(super) fn interrupt(set: &FallbackSet, interrupt: bool) {
        if interrupt {
            if wake_poller(&set.ps.wakeup_state, true) {
                raw::wake_write(set.ps.wake_fds[1]);
            }
        } else {
            set.ps
                .wakeup_state
                .store(ERTS_POLL_NOT_WOKEN, Ordering::SeqCst);
        }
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
        use raw::{ErtsFdStatus, ErtsPollSetFlbk, ErtsPollSetUpdateRequestsBlock, PollSetLocked};
        similar_asserts::assert_eq!(size_of::<ErtsFdStatus>(), 16);
        similar_asserts::assert_eq!(size_of::<ErtsPollSetUpdateRequestsBlock>(), 528);
        similar_asserts::assert_eq!(offset_of!(ErtsPollSetFlbk, locked), 0);
        similar_asserts::assert_eq!(offset_of!(PollSetLocked, mtx), 600);
        similar_asserts::assert_eq!(
            offset_of!(ErtsPollSetFlbk, wakeup_state),
            600 + size_of::<libc::pthread_mutex_t>() + 8
        );
        similar_asserts::assert_eq!(
            size_of::<ErtsPollSetFlbk>(),
            600 + size_of::<libc::pthread_mutex_t>() + 24
        );
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        similar_asserts::assert_eq!(size_of::<ErtsPollSetFlbk>(), 664);
        #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
        similar_asserts::assert_eq!(size_of::<ErtsPollSetFlbk>(), 672);
        // Darwin's pthread_mutex_t is 64 bytes.
        #[cfg(target_os = "macos")]
        similar_asserts::assert_eq!(size_of::<ErtsPollSetFlbk>(), 688);
    }

    #[test]
    fn fallback_memory_size_is_erts_poll_info() {
        erts_poll_init_flbk();
        let size = fallback_poll_memory_size();
        let pollset = fallback::pollset_sizeof() as u64;
        let arrays =
            1024 * size_of::<raw::ErtsFdStatus>() as u64 + 1024 * size_of::<libc::pollfd>() as u64;
        similar_asserts::assert_eq!(size, pollset + arrays);
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        similar_asserts::assert_eq!(size, 25_240);
        #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
        similar_asserts::assert_eq!(size, 25_248);
        #[cfg(target_os = "macos")]
        similar_asserts::assert_eq!(size, 25_264);
    }
}
