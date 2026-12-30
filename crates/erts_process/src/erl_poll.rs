//! ERTS kernel and fallback pollsets.
//!
//! The event state and one-shot policy live in `check_io`; Linux poll uses epoll,
//! macOS poll uses kqueue, and the fallback set is the nkp `ErtsPollSet` from `erl_poll.c`.
// Port of erts/emulator/sys/common/erl_poll.c, OTP-29.1.1.

mod raw;

use arinsal_thr_progress::erl_init::{ExitMode, erts_exit, erts_someone_is_crash_dumping};
use arinsal_thr_progress::{ErtsThrPrgrData, InitOnceStatic};
pub use raw::{FallbackSet, PollWaitBuffer};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use rustix::event::Timespec;
#[cfg(target_os = "linux")]
use rustix::event::epoll;
#[cfg(target_os = "macos")]
use rustix::event::kqueue;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use rustix::fd::{AsFd, BorrowedFd, OwnedFd};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use rustix::io::{Errno, read as read_fd, write as write_fd};
use std::io;
use std::mem::MaybeUninit;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::fd::AsRawFd;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicI32, AtomicIsize, Ordering};

// Port of erts/emulator/sys/common/erl_poll.h (ERTS_POLL_EV_*, ERTS_POLL_EV_E2N/N2E),
// OTP-29.1.1. macOS kqueue uses the select fallback masks.
/// A poll result for a removed descriptor or a consumed internal event.
#[cfg(target_os = "linux")]
pub const ERTS_POLL_EV_NONE: u32 =
    erts_poll_ev_n2e(!(ERTS_POLL_EV_IN | ERTS_POLL_EV_OUT | ERTS_POLL_EV_NVAL | ERTS_POLL_EV_ERR));
/// A poll result for a removed descriptor or a consumed internal event.
#[cfg(not(target_os = "linux"))]
pub const ERTS_POLL_EV_NONE: u32 =
    !(ERTS_POLL_EV_IN | ERTS_POLL_EV_OUT | ERTS_POLL_EV_NVAL | ERTS_POLL_EV_ERR);
/// Read readiness (`EPOLLIN`).
#[cfg(target_os = "linux")]
pub const ERTS_POLL_EV_IN: u32 = erts_poll_ev_n2e(libc::EPOLLIN as u32);
/// Write readiness (`EPOLLOUT`).
#[cfg(target_os = "linux")]
pub const ERTS_POLL_EV_OUT: u32 = erts_poll_ev_n2e(libc::EPOLLOUT as u32);
/// Invalid descriptor (`EPOLLET`).
#[cfg(target_os = "linux")]
pub const ERTS_POLL_EV_NVAL: u32 = erts_poll_ev_n2e(libc::EPOLLET as u32);
/// Poller error or hangup (`EPOLLERR|EPOLLHUP`).
#[cfg(target_os = "linux")]
pub const ERTS_POLL_EV_ERR: u32 = erts_poll_ev_n2e((libc::EPOLLERR | libc::EPOLLHUP) as u32);
/// Read readiness (`ERTS_POLL_EV_NKP_IN` of select).
#[cfg(not(target_os = "linux"))]
pub const ERTS_POLL_EV_IN: u32 = 1 << 0;
/// Write readiness (`ERTS_POLL_EV_NKP_OUT` of select).
#[cfg(not(target_os = "linux"))]
pub const ERTS_POLL_EV_OUT: u32 = 1 << 1;
/// Invalid descriptor (`ERTS_POLL_EV_NKP_NVAL`).
#[cfg(not(target_os = "linux"))]
pub const ERTS_POLL_EV_NVAL: u32 = 1 << 2;
/// Poller error or hangup (`ERTS_POLL_EV_NKP_ERR`).
#[cfg(not(target_os = "linux"))]
pub const ERTS_POLL_EV_ERR: u32 = 1 << 3;

#[cfg(target_os = "linux")]
#[inline]
const fn erts_poll_ev_n2e(ev: u32) -> u32 {
    ev & !(libc::EPOLLONESHOT as u32)
}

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

/// Result slot occupied by a consumed internal descriptor.
pub const ERTS_SYS_FD_INVALID: RawFd = -1;

/// One kernel pollset (`struct erts_pollset`): the poll threads of `pollsetv[j]` and the
/// schedulers (for the scheduler pollset) wait in it concurrently.
// Port of erts/emulator/sys/common/erl_poll.c (struct erts_pollset, kernel poll with
// ERTS_POLL_USE_CONCURRENT_UPDATE), OTP-29.1.1: the same fields in the same order, so
// `erts_poll_info` reports the same `memory_size`.
#[repr(C)]
pub struct ErtsPollSet {
    /// `ps->id`: the index in `pollsetv`, -1 for the scheduler pollset.
    id: i32,
    /// `ps->internal_fd_limit`: every internal descriptor is below it.
    internal_fd_limit: i32,
    /// `ps->no_of_user_fds`: descriptors added by `erts_poll_control`.
    no_of_user_fds: AtomicIsize,
    control: PollControl,
}

const _: () = assert!(std::mem::size_of::<ErtsPollSet>() == 56);

/// What `erts_poll_info` reports about one pollset.
// Port of erts/emulator/sys/common/erl_poll.h (ErtsPollInfo), OTP-29.1.1.
#[derive(Clone, Copy, Debug)]
pub struct ErtsPollInfo {
    /// `primary`: the polling mechanism.
    pub primary: &'static str,
    /// `kernel_poll`: the kernel poll mechanism, `None` for the fallback.
    pub kernel_poll: Option<&'static str>,
    /// `memory_size`: bytes held by the pollset.
    pub memory_size: u64,
    /// `poll_set_size`: user descriptors plus the wakeup pipe.
    pub poll_set_size: u64,
    /// `lazy_updates`.
    pub lazy_updates: bool,
    /// `pending_updates`.
    pub pending_updates: u64,
    /// `batch_updates`.
    pub batch_updates: bool,
    /// `concurrent_updates`.
    pub concurrent_updates: bool,
    /// `is_fallback`.
    pub is_fallback: bool,
    /// `max_fds`.
    pub max_fds: u64,
    /// `active_fds`, filled in by `erts_check_io_info`.
    pub active_fds: u64,
    /// `poll_threads`, filled in by `erts_check_io_info`.
    pub poll_threads: u64,
}

/// `ErtsPollResFd`: the native result record shared by kernel and fallback pollsets.
#[cfg(target_os = "linux")]
pub type ErtsPollResFd = epoll::Event;
/// `ErtsPollResFd`: the native result record shared by kernel and fallback pollsets.
#[cfg(target_os = "macos")]
pub type ErtsPollResFd = libc::kevent64_s;

/// The poll thread record addressed by `ssi->psi`.
// Port of erts/emulator/sys/common/erl_check_io.c (ErtsPollThread), OTP-29.1.1.
pub struct ErtsPollThread {
    ps: raw::PollSetPtr,
    /// `psi->tpd`: the managed tpd of the thread that waits on this record, set by
    /// `erts_create_pollset_thread`; null for scheduler polling (erl_process.c:8767).
    tpd: raw::PsiTpd,
    /// `psi->pollres`: the poll results and reusable wait storage of the thread that waits
    /// on this record.
    pollres: raw::PsiPollres,
}

impl ErtsPollThread {
    /// Create the poll thread record for a kernel pollset, with its own result array
    /// (`psiv[j].pollres`).
    // Port of erts/emulator/sys/common/erl_check_io.c (erts_init_check_io: psiv), OTP-29.1.1.
    pub fn new(pollset: &'static ErtsPollSet) -> Self {
        Self {
            ps: raw::PollSetPtr::kernel(pollset),
            tpd: raw::PsiTpd::new(),
            pollres: raw::PsiPollres::new(ERTS_CHECK_IO_POLL_RES_LEN),
        }
    }

    /// Create the standard auxiliary thread's record for the fallback pollset.
    pub fn fallback() -> Self {
        Self {
            ps: raw::PollSetPtr::fallback(fallback::set()),
            tpd: raw::PsiTpd::new(),
            // erl_check_io.c:2575-2577 (erts_init_check_io: psiv[0].pollres).
            pollres: raw::PsiPollres::new(ERTS_CHECK_IO_POLL_RES_LEN),
        }
    }

    /// The native pollset used by the kernel poll loop.
    pub fn kernel_pollset(&self) -> Option<&'static ErtsPollSet> {
        self.ps.kernel_pollset(fallback::set())
    }

    /// `psi->pollres`, used only by the thread that waits on this record.
    #[inline]
    pub fn with_pollres<R>(&self, f: impl FnOnce(&mut PollWaitBuffer) -> R) -> R {
        self.pollres.with(f)
    }

    // Port of erts/emulator/sys/common/erl_check_io.c (erts_check_io pollset selection).
    fn wait(
        &self,
        results: &mut [MaybeUninit<ErtsPollResFd>],
        timeout_time: i64,
    ) -> Result<usize, Errno> {
        let fallback = fallback::set();
        match self.ps.kernel_pollset(fallback) {
            Some(ps) => erts_poll_wait(ps, results, self.tpd(), timeout_time),
            None => fallback::erts_poll_wait_flbk(fallback, results, self.tpd(), timeout_time),
        }
    }

    /// `psi->tpd`, read by the thread that waits on this record.
    #[inline]
    pub fn tpd(&self) -> Option<&'static ErtsThrPrgrData> {
        self.tpd.get()
    }

    /// Set or reset the interrupt on this poll thread's pollset.
    // Port of erts/emulator/sys/common/erl_check_io.c (erts_check_io_interrupt), OTP-29.1.1.
    pub fn erts_check_io_interrupt(&self, set: bool) {
        let fallback = fallback::set();
        match self.ps.kernel_pollset(fallback) {
            Some(ps) => erts_poll_interrupt(ps, set),
            None => fallback::interrupt(fallback, set),
        }
    }
}

// Port of erts/emulator/sys/common/erl_check_io.c (psiv), OTP-29.1.1.
static PSIV: InitOnceStatic<&'static [ErtsPollThread]> = InitOnceStatic::new();

/// Install the permanent poll records in fallback, scheduler, and dedicated-thread order.
// Port of erts/emulator/sys/common/erl_check_io.c (erts_init_check_io), OTP-29.1.1.
pub fn init_poll_threads(
    fallback: &'static FallbackSet,
    scheduler: Option<&'static ErtsPollSet>,
    no_poll_threads: usize,
    pollsetv: &[&'static ErtsPollSet],
) {
    fallback::FLBK_POLLSET.init(fallback);
    let len = 1 + usize::from(scheduler.is_some()) + no_poll_threads;
    let poll_threads = std::iter::once_with(ErtsPollThread::fallback)
        .chain(scheduler.into_iter().map(ErtsPollThread::new))
        .chain((0..no_poll_threads).map(|j| ErtsPollThread::new(pollsetv[j % pollsetv.len()])));
    PSIV.init(raw::alloc_poll_threads(len, poll_threads));
}

/// Get the poll thread record at its OTP index.
// Port of erts/emulator/sys/common/erl_check_io.c:1927 (erts_create_pollset_thread),
// OTP-29.1.1: `psiv[id].tpd = tpd`, by the thread that then waits on the record.
pub fn erts_create_pollset_thread(
    id: i32,
    scheduler_polling: bool,
    tpd: Option<&'static ErtsThrPrgrData>,
) -> &'static ErtsPollThread {
    let offset = 1 + i32::from(scheduler_polling);
    let psi = &PSIV.get()[(id + offset) as usize];
    psi.tpd.set(tpd);
    psi
}

pub use fallback::erts_poll_create_pollset_flbk;

/// Apply a control operation to the fallback pollset.
// Port of erts/emulator/sys/common/erl_poll.c (erts_poll_control_flbk), OTP-29.1.1.
pub fn erts_poll_control_flbk(fd: RawFd, op: ErtsPollOp, events: u32, do_wake: &mut bool) -> u32 {
    fallback::control(fd, op, events, do_wake)
}

/// The `struct erts_pollset` fields after `no_of_user_fds`.
#[repr(C)]
struct PollControl {
    /// `ps->kp_fd`.
    #[cfg(target_os = "linux")]
    epoll: OwnedFd,
    /// `ps->kp_fd`.
    #[cfg(target_os = "macos")]
    kqueue: OwnedFd,
    /// `ps->oneshot`: every pollset except the scheduler pollset.
    oneshot: bool,
    /// `ps->do_wakeup`: only written under ERTS_POLL_USE_CONCURRENT_UPDATE.
    do_wakeup: i32,
    /// `ps->timer_fd`: armed with the wait's timeout so `epoll_wait` blocks with -1 and the
    /// timeout keeps nanosecond accuracy (`ERTS_POLL_USE_TIMERFD`).
    #[cfg(target_os = "linux")]
    timer_fd: Option<OwnedFd>,
    /// `ps->timeout_time`: only written under ERTS_POLL_USE_CONCURRENT_UPDATE.
    timeout_time: i64,
    wakeup_state: AtomicI32,
    /// `ps->wake_fds[0]`.
    wake_read: Option<OwnedFd>,
    /// `ps->wake_fds[1]`.
    wake_write: Option<OwnedFd>,
}

/// `ERTS_POLL_NO_TIMEOUT`: poll without waiting.
// Port of erts/emulator/sys/common/erl_poll.h (ERTS_POLL_NO_TIMEOUT), OTP-29.1.1.
pub const ERTS_POLL_NO_TIMEOUT: i64 = i64::MIN;
/// `ERTS_POLL_INF_TIMEOUT`: wait until an event or a wake-up.
// Port of erts/emulator/sys/common/erl_poll.h (ERTS_POLL_INF_TIMEOUT), OTP-29.1.1.
pub const ERTS_POLL_INF_TIMEOUT: i64 = i64::MAX;

/// Timeout left until `timeout_time` (internal monotonic time) in units of `1/resolution`
/// seconds; 0 polls, -1 waits forever.
// Port of erts/emulator/sys/common/erl_poll.c (get_timeout), OTP-29.1.1.
fn get_timeout(resolution: i64, timeout_time: i64) -> i64 {
    if timeout_time == ERTS_POLL_NO_TIMEOUT {
        return 0;
    }
    if timeout_time == ERTS_POLL_INF_TIMEOUT {
        return -1;
    }
    let diff_time = timeout_time.saturating_sub(crate::raw::emulator::erts_get_monotonic_time());
    if diff_time <= 0 {
        return 0;
    }
    // Round up to the next unit of the resolution; the native time unit is nanoseconds.
    let mut timeout = (diff_time - 1) / (1_000_000_000 / resolution) + 1;
    if resolution == 1000 && timeout > i64::from(i32::MAX) {
        timeout = i64::from(i32::MAX);
    }
    timeout - erts_premature_timeout(timeout, resolution)
}

/// How much earlier than asked the OS may end a timed wait.
// Port of erts/include/internal/erl_misc_utils.h (ERTS_PREMATURE_TIMEOUT), OTP-29.1.1.
fn erts_premature_timeout(timeout: i64, unit: i64) -> i64 {
    if cfg!(target_os = "macos") {
        if timeout >= unit / 1000 {
            if timeout >= 20 * (unit / 1000) {
                15 * (unit / 1000)
            } else if timeout >= 5 * (unit / 1000) {
                3 * (unit / 1000)
            } else {
                5 * (unit / 10000)
            }
        } else {
            0
        }
    } else {
        0
    }
}

/// The timeout as a `timeval` in a `Timespec` (microsecond resolution): `None` waits forever.
// Port of erts/emulator/sys/common/erl_poll.c (get_timeout_timeval), OTP-29.1.1.
#[cfg(target_os = "macos")]
fn get_timeout_timeval(timeout_time: i64) -> Option<Timespec> {
    let timeout = get_timeout(1_000_000, timeout_time);
    (timeout >= 0).then_some(Timespec {
        tv_sec: timeout / 1_000_000,
        tv_nsec: ((timeout % 1_000_000) * 1000) as _,
    })
}

/// The timeout as a `timespec`: `None` waits forever, a zero value polls.
// Port of erts/emulator/sys/common/erl_poll.c (get_timeout_timespec), OTP-29.1.1.
fn get_timeout_timespec(timeout_time: i64) -> Option<Timespec> {
    let timeout = get_timeout(1_000_000_000, timeout_time);
    (timeout >= 0).then_some(Timespec {
        tv_sec: timeout / 1_000_000_000,
        tv_nsec: (timeout % 1_000_000_000) as _,
    })
}

const ERTS_CHECK_IO_POLL_RES_LEN: usize = 512;

const ERTS_POLL_NOT_WOKEN: i32 = 0;
const ERTS_POLL_WOKEN: i32 = -1;
const ERTS_POLL_WOKEN_INTR: i32 = 1;
const ERTS_POLL_WSTATE_UNUSED: i32 = !0;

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
        // An interrupt can win this transition and mark the poller woken first.
        let _previous = wakeup_state.compare_exchange(
            ERTS_POLL_NOT_WOKEN,
            ERTS_POLL_WOKEN,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }
    debug_assert_ne!(wakeup_state.load(Ordering::Relaxed), ERTS_POLL_NOT_WOKEN);
}

// Port of erts/emulator/sys/common/erl_poll.c (static int max_fds), OTP-29.1.1: set once by
// `erts_poll_init`.
static MAX_FDS: AtomicIsize = AtomicIsize::new(-1);

/// The descriptor limit `erts_poll_init` read (`max_fds`); sizes `drv_ev_state`.
// Port of erts/emulator/sys/common/erl_poll.c (erts_poll_max_fds), OTP-29.1.1.
#[inline]
pub fn erts_poll_max_fds() -> usize {
    let max_fds = MAX_FDS.load(Ordering::Relaxed);
    debug_assert!(max_fds > 0, "erts_poll_init has not run");
    max_fds as usize
}

/// Initialize the poll implementation; returns `concurrent_updates`: whether several threads
/// can wait in one pollset while others update it (epoll and kqueue can).
// Port of erts/emulator/sys/common/erl_poll.c (erts_poll_init), OTP-29.1.1.
pub fn erts_poll_init() -> bool {
    // sysconf(_SC_OPEN_MAX) reports the soft limit on Unix. ERTS uses 24576
    // when macOS reports an unlimited descriptor count.
    let max_fds = rustix::process::getrlimit(rustix::process::Resource::Nofile)
        .current
        .and_then(|limit| isize::try_from(limit).ok())
        .unwrap_or(24_576)
        .max(1);
    MAX_FDS.store(max_fds, Ordering::Relaxed);
    // ERTS_POLL_USE_CONCURRENT_UPDATE holds for epoll and kqueue.
    true
}

/// Create the kernel pollset `id` (`pollsetv[id]`, -1 for the scheduler pollset).
// Port of erts/emulator/sys/common/erl_poll.c (erts_poll_create_pollset), OTP-29.1.1.
pub fn erts_poll_create_pollset(id: i32) -> &'static ErtsPollSet {
    let ps = raw::alloc_kernel_pollset();
    #[cfg(target_os = "linux")]
    let (native, operation) = (raw::epoll_create(), "create epoll set");
    #[cfg(target_os = "macos")]
    let (native, operation) = (kqueue::kqueue(), "create kqueue");
    let native = native.unwrap_or_else(|error| {
        erts_exit(
            ExitMode::Abort,
            &format!(
                "erts_poll_create_pollset(): Failed to {operation}: {} ({})",
                raw::errno_id(error).to_string_lossy(),
                error.raw_os_error(),
            ),
        )
    });
    let ps = ps.write(ErtsPollSet {
        id,
        internal_fd_limit: native.as_raw_fd() + 1,
        no_of_user_fds: AtomicIsize::new(0),
        control: PollControl {
            #[cfg(target_os = "linux")]
            epoll: native,
            #[cfg(target_os = "macos")]
            kqueue: native,
            oneshot: id != -1,
            do_wakeup: 0,
            #[cfg(target_os = "linux")]
            timer_fd: None,
            timeout_time: 0,
            wakeup_state: AtomicI32::new(ERTS_POLL_WSTATE_UNUSED),
            wake_read: None,
            wake_write: None,
        },
    });
    if id < 0 {
        *ps.control.wakeup_state.get_mut() = ERTS_POLL_NOT_WOKEN;
        let (read, write) = create_wakeup_pipe();
        erts_poll_control(
            ps,
            read.as_raw_fd(),
            ErtsPollOp::Add,
            ERTS_POLL_EV_IN,
            &mut false,
        );
        ps.internal_fd_limit = ps
            .internal_fd_limit
            .max(write.as_raw_fd() + 1)
            .max(read.as_raw_fd() + 1);
        ps.control.wake_read = Some(read);
        ps.control.wake_write = Some(write);
    }
    #[cfg(target_os = "linux")]
    create_timerfd(ps);
    *ps.no_of_user_fds.get_mut() = 0;
    ps
}

// Port of erts/emulator/sys/common/erl_poll.c (create_wakeup_pipe), OTP-29.1.1.
fn create_wakeup_pipe() -> (OwnedFd, OwnedFd) {
    let (read, write) = rustix::pipe::pipe().unwrap_or_else(|error| {
        erts_exit(
            ExitMode::Abort,
            &format!(
                "erl_poll.c:create_wakeup_pipe(): Failed to create pipe: {} ({})",
                raw::errno_id(error).to_string_lossy(),
                error.raw_os_error(),
            ),
        )
    });
    raw::set_nonblocking(read.as_raw_fd());
    raw::set_nonblocking(write.as_raw_fd());
    (read, write)
}

// Port of erts/emulator/sys/common/erl_poll.c (create_timerfd), OTP-29.1.1.
#[cfg(target_os = "linux")]
fn create_timerfd(ps: &mut ErtsPollSet) {
    let timer_fd = rustix::time::timerfd_create(
        rustix::time::TimerfdClockId::Monotonic,
        rustix::time::TimerfdFlags::empty(),
    )
    .ok();
    let fd = timer_fd
        .as_ref()
        .map_or(ERTS_SYS_FD_INVALID, AsRawFd::as_raw_fd);
    erts_poll_control(ps, fd, ErtsPollOp::Add, ERTS_POLL_EV_IN, &mut false);
    ps.internal_fd_limit = ps.internal_fd_limit.max(fd + 1);
    ps.control.timer_fd = timer_fd;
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
    do_wake: &mut bool,
) -> u32 {
    // poll_control: the pollset's internal descriptors are never user descriptors.
    let max_fds = MAX_FDS.load(Ordering::Relaxed);
    // `internal_fd_limit` filters before the exact internal-descriptor checks.
    if (fd < pollset.internal_fd_limit || fd as isize >= max_fds)
        && (fd < 0 || fd as isize >= max_fds || pollset.control.is_internal_fd(fd))
    {
        return ERTS_POLL_EV_NVAL;
    }
    // concurrent_update_pollset: ADD counts the descriptor and DEL uncounts it before the
    // syscall; a failed ADD (and on epoll a failed MOD, which deletes) uncounts it again.
    match op {
        ErtsPollOp::Add => {
            pollset.no_of_user_fds.fetch_add(1, Ordering::Relaxed);
        }
        ErtsPollOp::Del => {
            pollset.no_of_user_fds.fetch_sub(1, Ordering::Relaxed);
        }
        ErtsPollOp::Mod => {}
    }
    let res = match erts_poll_control_inner(pollset, fd, op, events) {
        Ok(()) => {
            if op == ErtsPollOp::Del {
                0
            } else {
                events
            }
        }
        Err(_) => {
            if op == ErtsPollOp::Add || (cfg!(target_os = "linux") && op == ErtsPollOp::Mod) {
                pollset.no_of_user_fds.fetch_sub(1, Ordering::Relaxed);
            }
            ERTS_POLL_EV_NVAL
        }
    };
    if *do_wake {
        pollset.control.wake_poller(false);
    }
    res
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
        let mut flags = epoll::EventFlags::from_bits_retain(events);
        if control.oneshot {
            flags |= epoll::EventFlags::ONESHOT;
        }
        match op {
            ErtsPollOp::Add => raw::epoll_add(&control.epoll, fd, data.u64(), flags),
            ErtsPollOp::Mod => match raw::epoll_modify(&control.epoll, fd, data.u64(), flags) {
                Ok(()) => Ok(()),
                Err(error) => {
                    raw::epoll_delete(&control.epoll, fd);
                    Err(error)
                }
            },
            ErtsPollOp::Del => {
                raw::epoll_delete(&control.epoll, fd);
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

// Port of erts/emulator/sys/common/erl_poll.c (erts_poll_wait), OTP-29.1.1.
fn erts_poll_wait(
    pollset: &ErtsPollSet,
    results: &mut [MaybeUninit<ErtsPollResFd>],
    tpd: Option<&'static ErtsThrPrgrData>,
    timeout_time: i64,
) -> Result<usize, Errno> {
    let control = &pollset.control;
    let is_woken = control.wake_read.is_some()
        && control.wakeup_state.load(Ordering::Acquire) != ERTS_POLL_NOT_WOKEN;
    let do_wait = !is_woken && timeout_time != ERTS_POLL_NO_TIMEOUT;
    // erl_poll.c:1954: `tpd = tpd ? tpd : erts_thr_prgr_data(NULL)`.
    let tpd = do_wait.then(|| {
        tpd.or_else(arinsal_thr_progress::erts_thr_progress_data)
            .expect("erts_poll_wait on a managed thread")
    });
    let timeout_time = if let Some(tpd) = tpd {
        arinsal_thr_progress::erts_thr_progress_prepare_wait(tpd);
        crate::msacc::erts_msacc_set_state(crate::MsaccState::Sleep);
        timeout_time
    } else {
        ERTS_POLL_NO_TIMEOUT
    };
    let polled = loop {
        let res = control.check_fd_events(results, timeout_time);
        if !matches!(res, Ok(0))
            || timeout_time == ERTS_POLL_NO_TIMEOUT
            || crate::raw::emulator::erts_get_monotonic_time() >= timeout_time
        {
            break res;
        }
    };
    if let Some(tpd) = tpd {
        arinsal_thr_progress::erts_thr_progress_finalize_wait(tpd);
        crate::msacc::erts_msacc_set_state(crate::MsaccState::CheckIo);
    }
    if control.wake_read.is_some() {
        woke_up(&control.wakeup_state);
    }
    let polled = polled?;
    if polled == 0 {
        return Err(Errno::TIMEDOUT);
    }
    let count = raw::save_kernel_result(control, results, polled);
    if count == 0 {
        let interrupted = control.wake_read.is_some()
            && control
                .wakeup_state
                .swap(ERTS_POLL_NOT_WOKEN, Ordering::Acquire)
                == ERTS_POLL_WOKEN_INTR;
        return Err(if interrupted {
            Errno::INTR
        } else {
            Errno::AGAIN
        });
    }
    Ok(count)
}

// Port of erts/emulator/sys/common/erl_poll.h (ERTS_POLL_RES_SET_FD/EVTS), OTP-29.1.1.
#[cfg(target_os = "linux")]
fn erts_poll_res(fd: RawFd, events: u32) -> ErtsPollResFd {
    ErtsPollResFd {
        flags: epoll::EventFlags::from_bits_retain(events),
        data: epoll::EventData::new_u64(fd as u32 as u64),
    }
}

// Port of erts/emulator/sys/common/erl_poll.h (ERTS_POLL_RES_SET_FD/EVTS), OTP-29.1.1.
#[cfg(target_os = "macos")]
fn erts_poll_res(fd: RawFd, events: u32) -> ErtsPollResFd {
    raw::kqueue_event(fd, libc::EVFILT_READ, 0, events)
}

/// Extract the descriptor from a native result.
// Port of erts/emulator/sys/common/erl_poll.h (ERTS_POLL_RES_GET_FD), OTP-29.1.1.
#[cfg(target_os = "linux")]
#[inline]
pub fn erts_poll_res_get_fd(result: &ErtsPollResFd) -> RawFd {
    result.data.u64() as u32 as RawFd
}

/// Extract the descriptor from a native result.
// Port of erts/emulator/sys/common/erl_poll.h (ERTS_POLL_RES_GET_FD), OTP-29.1.1.
#[cfg(target_os = "macos")]
#[inline]
pub fn erts_poll_res_get_fd(result: &ErtsPollResFd) -> RawFd {
    match result.filter {
        libc::EVFILT_READ | libc::EVFILT_WRITE => result.ident as RawFd,
        _ => ERTS_SYS_FD_INVALID,
    }
}

/// Extract the ERTS event mask from a native poll result.
// Port of erts/emulator/sys/common/erl_poll.h (ERTS_POLL_RES_GET_EVTS), OTP-29.1.1.
#[inline]
pub fn erts_poll_res_get_evts(result: &ErtsPollResFd) -> u32 {
    #[cfg(target_os = "linux")]
    {
        // Read the flags of the packed epoll event by value.
        let flags = result.flags;
        erts_poll_ev_n2e(flags.bits())
    }
    #[cfg(target_os = "macos")]
    {
        result.udata as u32
    }
}

/// Set or reset the interrupt for a wake-enabled pollset.
// Port of erts/emulator/sys/common/erl_poll.c (erts_poll_interrupt), OTP-29.1.1.
fn erts_poll_interrupt(pollset: &ErtsPollSet, set: bool) {
    let control = &pollset.control;
    if set {
        control.wake_poller(true);
    } else if control.wake_write.is_some() {
        control
            .wakeup_state
            .store(ERTS_POLL_NOT_WOKEN, Ordering::SeqCst);
    }
}

impl PollControl {
    #[cfg(target_os = "linux")]
    fn timer_fd(&self) -> RawFd {
        self.timer_fd
            .as_ref()
            .map_or(ERTS_SYS_FD_INVALID, AsRawFd::as_raw_fd)
    }

    // Port of erts/emulator/sys/common/erl_poll.c (poll_control, the wake_fds and timer_fd
    // checks), OTP-29.1.1.
    fn is_internal_fd(&self, fd: RawFd) -> bool {
        let is = |owned: &Option<OwnedFd>| owned.as_ref().is_some_and(|o| o.as_raw_fd() == fd);
        #[cfg(target_os = "linux")]
        if self.epoll.as_raw_fd() == fd || self.timer_fd() == fd {
            return true;
        }
        #[cfg(target_os = "macos")]
        if self.kqueue.as_raw_fd() == fd {
            return true;
        }
        is(&self.wake_read) || is(&self.wake_write)
    }

    /// One wait on the native poller; returns the number of native results.
    // Port of erts/emulator/sys/common/erl_poll.c (check_fd_events, epoll with
    // ERTS_POLL_USE_TIMERFD, and kqueue), OTP-29.1.1.
    fn check_fd_events(
        &self,
        results: &mut [MaybeUninit<ErtsPollResFd>],
        timeout_time: i64,
    ) -> Result<usize, Errno> {
        let timeout = get_timeout_timespec(timeout_time);
        #[cfg(target_os = "linux")]
        {
            let positive = timeout.is_some_and(|t| t.tv_sec != 0 || t.tv_nsec != 0);
            if let Some(it_value) = timeout.filter(|_| positive) {
                raw::timerfd_settime(self.timer_fd(), it_value);
                let res = epoll::wait(&self.epoll, results, None);
                return self.timerfd_clear(res.map(|(events, _)| events));
            }
            epoll::wait(&self.epoll, results, timeout.as_ref()).map(|(events, _)| events.len())
        }
        #[cfg(target_os = "macos")]
        {
            raw::kqueue_call(&self.kqueue, &[], results, timeout.as_ref())
        }
    }

    /// Disarm the timer and drop a result that is only the timer firing.
    // Port of erts/emulator/sys/common/erl_poll.c (timerfd_clear), OTP-29.1.1.
    #[cfg(target_os = "linux")]
    fn timerfd_clear(&self, res: Result<&mut [ErtsPollResFd], Errno>) -> Result<usize, Errno> {
        raw::timerfd_settime(
            self.timer_fd(),
            Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
        );
        let results = res?;
        if results.len() == 1 && erts_poll_res_get_fd(&results[0]) == self.timer_fd() {
            return Ok(0);
        }
        Ok(results.len())
    }

    // Port of erts/emulator/sys/common/erl_poll.c (wake_poller), OTP-29.1.1.
    fn wake_poller(&self, interrupted: bool) {
        let Some(wake_write) = &self.wake_write else {
            return;
        };
        if wake_poller(&self.wakeup_state, interrupted) {
            write_wakeup(wake_write.as_fd());
        }
    }
}

fn write_wakeup(fd: BorrowedFd<'_>) {
    loop {
        match write_fd(fd, b"!") {
            Ok(_) | Err(Errno::AGAIN) => return,
            Err(Errno::INTR) => continue,
            Err(error) => {
                fatal_error(format_args!(
                    "erl_poll.c:wake_poller(): Failed to write to wakeup pipe fd={}: {} ({})",
                    fd.as_raw_fd(),
                    raw::errno_id(error).to_string_lossy(),
                    error.raw_os_error(),
                ));
                return;
            }
        }
    }
}

// Port of erts/emulator/sys/common/erl_poll.c (cleanup_wakeup_pipe), OTP-29.1.1.
fn cleanup_wakeup_pipe(fd: BorrowedFd<'_>, wakeup_state: &AtomicI32) {
    let mut bytes = [0u8; 32];
    let mut interrupted = false;
    loop {
        match read_fd(fd, &mut bytes) {
            Ok(0) | Err(Errno::AGAIN) => break,
            Ok(_) => interrupted = true,
            Err(Errno::INTR) => continue,
            Err(error) => {
                fatal_error(format_args!(
                    "erl_poll.c:cleanup_wakeup_pipe(): Failed to read on wakeup pipe fd={}: {} ({})",
                    fd.as_raw_fd(),
                    raw::errno_id(error).to_string_lossy(),
                    error.raw_os_error(),
                ));
                break;
            }
        }
    }
    if interrupted {
        wakeup_state.store(ERTS_POLL_WOKEN_INTR, Ordering::Relaxed);
    }
}

// Port of erts/emulator/sys/common/erl_poll.c (fatal_error), OTP-29.1.1.
#[cold]
fn fatal_error(message: std::fmt::Arguments<'_>) {
    if !erts_someone_is_crash_dumping() {
        erts_exit(ExitMode::Abort, &message.to_string());
    }
}

#[cfg(test)]
mod wakeup_tests {
    use super::*;

    #[test]
    fn scheduler_poll_coalesces_and_consumes_interrupts() {
        erts_poll_init();
        arinsal_alloc::typed::configure(1, 0);
        let pollset = erts_poll_create_pollset(-1);
        let mut wait = [MaybeUninit::uninit(); 1];
        let read = pollset.control.wake_read.as_ref().unwrap();
        let mut bytes = [0u8; 4];

        erts_poll_interrupt(pollset, true);
        erts_poll_interrupt(pollset, true);
        similar_asserts::assert_eq!(read_fd(read, &mut bytes).unwrap(), 1);

        erts_poll_interrupt(pollset, false);
        let error = erts_poll_wait(pollset, &mut wait, None, ERTS_POLL_NO_TIMEOUT).unwrap_err();
        similar_asserts::assert_eq!(error, Errno::TIMEDOUT);
        similar_asserts::assert_eq!(
            pollset.control.wakeup_state.load(Ordering::Relaxed),
            ERTS_POLL_WOKEN
        );

        erts_poll_interrupt(pollset, false);
        erts_poll_interrupt(pollset, true);
        let error = erts_poll_wait(pollset, &mut wait, None, ERTS_POLL_NO_TIMEOUT).unwrap_err();
        similar_asserts::assert_eq!(error, Errno::INTR);
        similar_asserts::assert_eq!(
            pollset.control.wakeup_state.load(Ordering::Relaxed),
            ERTS_POLL_NOT_WOKEN
        );

        erts_poll_interrupt(pollset, true);
        similar_asserts::assert_eq!(read_fd(read, &mut bytes).unwrap(), 1);
    }

    // erl_poll.c check_fd_events with ERTS_POLL_USE_TIMERFD: a timed wait sleeps in
    // epoll_wait(-1) until the armed timerfd fires, the timer-only result is dropped, and the
    // timer is disarmed again; the timer fd is not a user descriptor.
    #[cfg(target_os = "linux")]
    #[test]
    fn timed_wait_sleeps_on_the_timerfd() {
        // erts_get_monotonic_time reads the time_sup that erl_init sets up.
        arinsal_vm::nif_test_support::start_nif_test_scheduler();
        erts_poll_init();
        let pollset = erts_poll_create_pollset(-1);
        let mut wait = [MaybeUninit::uninit(); ERTS_CHECK_IO_POLL_RES_LEN];
        let start = crate::raw::emulator::erts_get_monotonic_time();
        let timeout_time = start + 3_000_000;
        let mut res = pollset.control.check_fd_events(&mut wait, timeout_time);
        while matches!(res, Ok(0)) && crate::raw::emulator::erts_get_monotonic_time() < timeout_time
        {
            res = pollset.control.check_fd_events(&mut wait, timeout_time);
        }
        similar_asserts::assert_eq!(res.unwrap(), 0);
        assert!(crate::raw::emulator::erts_get_monotonic_time() >= timeout_time);
        let armed =
            rustix::time::timerfd_gettime(pollset.control.timer_fd.as_ref().unwrap()).unwrap();
        similar_asserts::assert_eq!((armed.it_value.tv_sec, armed.it_value.tv_nsec), (0, 0));
        let timer_fd = pollset.control.timer_fd();
        let mut do_wake = false;
        similar_asserts::assert_eq!(
            erts_poll_control(
                pollset,
                timer_fd,
                ErtsPollOp::Add,
                ERTS_POLL_EV_IN,
                &mut do_wake,
            ),
            ERTS_POLL_EV_NVAL
        );
    }

    /// macOS lets the caller of `kevent` sleep for a timeout of zero if nothing is ready, and a scheduler
    /// looks at its pollset every few thousand reductions. The measure is the shortest wait on the same
    /// pollset in the same moment, so neither the machine nor its load counts: a look that sleeps takes
    /// as long.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_look_at_a_pollset_without_events_does_not_sleep() {
        erts_poll_init();
        arinsal_alloc::typed::configure(1, 0);
        let pollset = erts_poll_create_pollset(-1);
        let mut wait = [const { MaybeUninit::uninit() }; 4];
        let time = |call: &mut dyn FnMut()| {
            let start = std::time::Instant::now();
            call();
            start.elapsed()
        };
        let shortest = Timespec {
            tv_sec: 0,
            tv_nsec: 1_000,
        };
        let times: Vec<_> = (0..201)
            .map(|_| {
                let look = time(&mut || {
                    let looked = erts_poll_wait(pollset, &mut wait, None, ERTS_POLL_NO_TIMEOUT);
                    similar_asserts::assert_eq!(looked, Err(Errno::TIMEDOUT));
                });
                let sleep = time(&mut || {
                    let waited =
                        raw::kqueue_call(&pollset.control.kqueue, &[], &mut wait, Some(&shortest));
                    similar_asserts::assert_eq!(waited, Ok(0));
                });
                (look, sleep)
            })
            .collect();
        let awake = times.iter().filter(|(look, sleep)| *look * 2 < *sleep);
        assert!(awake.count() > times.len() / 2, "{times:?}");

        // The same look finds what is ready, once for each time that it is asked for.
        let (read, write) = create_wakeup_pipe();
        let fd = read.as_raw_fd();
        let control =
            |op, events| erts_poll_control(pollset, fd, op, events, &mut false) & ERTS_POLL_EV_NVAL;
        similar_asserts::assert_eq!(control(ErtsPollOp::Add, ERTS_POLL_EV_IN), 0);
        let mut look = || {
            erts_poll_wait(pollset, &mut wait, None, ERTS_POLL_NO_TIMEOUT).map(|count| {
                // SAFETY: the call has written `count` results.
                let results = unsafe { wait[..count].assume_init_ref() };
                results
                    .iter()
                    .map(|r| (erts_poll_res_get_fd(r), erts_poll_res_get_evts(r)))
                    .collect::<Vec<_>>()
            })
        };
        similar_asserts::assert_eq!(look(), Err(Errno::TIMEDOUT));
        write_fd(&write, b"x").unwrap();
        similar_asserts::assert_eq!(look(), Ok(vec![(fd, ERTS_POLL_EV_IN)]));
        similar_asserts::assert_eq!(control(ErtsPollOp::Mod, 0), 0);
        similar_asserts::assert_eq!(look(), Err(Errno::TIMEDOUT));
        similar_asserts::assert_eq!(control(ErtsPollOp::Mod, ERTS_POLL_EV_IN), 0);
        similar_asserts::assert_eq!(look(), Ok(vec![(fd, ERTS_POLL_EV_IN)]));
        similar_asserts::assert_eq!(control(ErtsPollOp::Del, 0), 0);
        similar_asserts::assert_eq!(look(), Err(Errno::TIMEDOUT));
    }
}

/// Describe a kernel pollset for `erlang:system_info(check_io)`.
// Port of erts/emulator/sys/common/erl_poll.c (erts_poll_info, concurrent-update kernel
// poll), OTP-29.1.1.
pub fn erts_poll_info(ps: &ErtsPollSet) -> ErtsPollInfo {
    #[cfg(target_os = "linux")]
    const KP: &str = "epoll";
    #[cfg(target_os = "macos")]
    const KP: &str = "kqueue";
    ErtsPollInfo {
        primary: KP,
        kernel_poll: Some(KP),
        memory_size: std::mem::size_of::<ErtsPollSet>() as u64,
        // `no_of_user_fds` + 1 for the wakeup pipe.
        poll_set_size: (ps.no_of_user_fds.load(Ordering::Relaxed) + 1) as u64,
        lazy_updates: false,
        pending_updates: 0,
        batch_updates: false,
        concurrent_updates: true,
        is_fallback: false,
        max_fds: erts_poll_max_fds() as u64,
        active_fds: 0,
        poll_threads: 0,
    }
}

impl ErtsPollSet {
    /// `ps->id`.
    pub fn id(&self) -> i32 {
        self.id
    }
}

/// Describe the nkp fallback pollset for `erlang:system_info(check_io)`.
// Port of erts/emulator/sys/common/erl_poll.c (erts_poll_info_flbk), OTP-29.1.1.
pub fn erts_poll_info_flbk() -> ErtsPollInfo {
    fallback::info()
}

/// The fallback poll set (`ERTS_POLL_USE_FALLBACK`, nkp `erl_poll.c`): poll(2) on Linux and
/// select(2) on Darwin, where erts builds it with `ERTS_POLL_USE_SELECT` and
/// `_DARWIN_UNLIMITED_SELECT`.
///
/// Port of erts/emulator/sys/common/erl_poll.c (`erts_poll_create_pollset`, `erts_poll_control`,
/// `grow_fds_status`, `grow_poll_fds`, `grow_select_fds`, `erts_poll_wait` / `save_result`),
/// OTP-29.1.1.
mod fallback {
    #[cfg(target_os = "macos")]
    use super::raw::SelectFds;
    use super::raw::{
        self, ERTS_POLLSET_UPDATE_REQ_BLOCK_SIZE, ErtsFdStatus, ErtsPollSetFlbk,
        ErtsPollSetUpdateRequestsBlock, FallbackSet, lock, locked as ps, unlock,
    };
    use super::{
        ERTS_POLL_EV_ERR, ERTS_POLL_EV_IN, ERTS_POLL_EV_NONE, ERTS_POLL_EV_NVAL, ERTS_POLL_EV_OUT,
        ERTS_POLL_NOT_WOKEN, ERTS_POLL_WOKEN_INTR, ErtsPollOp, ErtsPollResFd, create_wakeup_pipe,
        erts_poll_res, wake_poller, woke_up,
    };
    use arinsal_thr_progress::InitOnceStatic;
    #[cfg(target_os = "macos")]
    use rustix::event::{FdSetElement, FdSetIter, fd_set_insert, fd_set_remove};
    use rustix::io::Errno;
    use std::mem::MaybeUninit;
    use std::os::fd::{IntoRawFd, RawFd};
    use std::ptr;
    use std::sync::atomic::Ordering;

    /// `flbk_pollset`, created by `erts_init_check_io`.
    pub(super) static FLBK_POLLSET: InitOnceStatic<&'static FallbackSet> = InitOnceStatic::new();

    const ERTS_POLL_FD_FLG_INURQ: u16 = 1;
    const ERTS_POLL_FD_FLG_RST: u16 = 2;
    const ERTS_FD_TABLE_MIN_LENGTH: i32 = 1024;
    const ERTS_FD_TABLE_EXP_THRESHOLD: i32 = 2048 * 1024;

    pub(super) fn set() -> &'static FallbackSet {
        FLBK_POLLSET.get()
    }

    /// Create the nkp fallback pollset with its wakeup pipe before threads start.
    // Port of erts/emulator/sys/common/erl_poll.c (erts_poll_create_pollset), OTP-29.1.1.
    pub fn erts_poll_create_pollset_flbk(id: i32) -> &'static FallbackSet {
        // Port of erts_poll_create_pollset + create_wakeup_pipe: control the pipe
        // before publishing `wake_fds` / `internal_fd_limit`, otherwise poll_control
        // treats the pipe as an internal fd and returns NVAL.
        let set = FallbackSet::new(id);
        let (read, write) = create_wakeup_pipe();
        let read = read.into_raw_fd();
        let write = write.into_raw_fd();
        let mut do_wake = false;
        lock(set);
        poll_control(set, read, ErtsPollOp::Add, ERTS_POLL_EV_IN, &mut do_wake);
        unlock(set);
        if do_wake {
            // create_wakeup_pipe sets the state before publishing the pipe descriptors.
            wake_poller(&set.ps.wakeup_state, false);
        }
        set.ps.wake_fds = [read, write];
        {
            let ps = ps(set);
            if ps.internal_fd_limit <= write {
                ps.internal_fd_limit = write + 1;
            }
            if ps.internal_fd_limit <= read {
                ps.internal_fd_limit = read + 1;
            }
        }
        handle_update_requests(set, None);
        raw::drain_wakeup(read, &set.ps.wakeup_state);
        ps(set).no_of_user_fds.store(0, Ordering::Relaxed);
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
    #[cfg(not(target_os = "macos"))]
    fn grow_poll_fds(set: &FallbackSet, min_ix: i32) {
        let ps = ps(set);
        let mut new_len = erts_poll_new_table_len(ps.poll_fds_len, min_ix + 1);
        if new_len > max_fds() {
            new_len = max_fds();
        }
        let old_len = ps.poll_fds_len as usize;
        let fds = arrays(set);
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
                #[cfg(not(target_os = "macos"))]
                pix: -1,
                used_events: 0,
                events: 0,
                flags: 0,
            },
        );
        for slot in &mut status[old_len..] {
            #[cfg(not(target_os = "macos"))]
            {
                slot.pix = -1;
            }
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

    /// The `pollfd` array (poll) or the fd sets (select) of the set.
    #[allow(clippy::mut_from_ref)]
    fn arrays(set: &FallbackSet) -> &mut raw::PollArrays {
        // SAFETY: only `ps.mtx` holders change the arrays: callers of erts_poll_control enqueue
        // requests, and the waiter grows and changes the arrays under the lock. The waiter hands
        // the `pollfd` array or the result fd sets to poll(2)/select(2) between those, while
        // no other thread reads them.
        unsafe { &mut *set.arrays.get() }
    }

    #[cfg(not(target_os = "macos"))]
    fn poll_fds(set: &FallbackSet) -> &mut [libc::pollfd] {
        &mut arrays(set)[..]
    }

    // Port of ev2pollev (fallback) in erts/emulator/sys/common/erl_poll.c, OTP-29.1.1.
    #[cfg(not(target_os = "macos"))]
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
    #[cfg(not(target_os = "macos"))]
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

    /// Bytes of one Darwin `fd_mask` word.
    #[cfg(target_os = "macos")]
    const FD_MASK_SIZE: usize = std::mem::size_of::<FdSetElement>();

    /// `NFDBITS`: the descriptors in one Darwin `fd_mask` word.
    #[cfg(target_os = "macos")]
    const NFDBITS: usize = FD_MASK_SIZE * 8;

    /// `ERTS_FD_SIZE(n)`: the bytes of an fd set that holds descriptors below `n`.
    // Port of erts/emulator/sys/common/erl_poll.c (ERTS_FD_SIZE), OTP-29.1.1.
    #[cfg(target_os = "macos")]
    fn erts_fd_size(n: i32) -> usize {
        (n.max(0) as usize).div_ceil(NFDBITS) * FD_MASK_SIZE
    }

    #[cfg(target_os = "macos")]
    fn select_fds(set: &FallbackSet) -> &mut SelectFds {
        arrays(set)
    }

    /// Point the pollset's `ERTS_fd_set` headers at their storage; `ps.mtx` is held.
    #[cfg(target_os = "macos")]
    fn sync_fd_sets(set: &FallbackSet) {
        let fds = select_fds(set);
        let ps = ps(set);
        for (header, words) in [
            (&mut ps.input_fds, &mut fds.input),
            (&mut ps.res_input_fds, &mut fds.res_input),
            (&mut ps.output_fds, &mut fds.output),
            (&mut ps.res_output_fds, &mut fds.res_output),
        ] {
            header.sz = words.len() * FD_MASK_SIZE;
            header.ptr = if words.is_empty() {
                ptr::null_mut()
            } else {
                words.as_mut_ptr()
            };
        }
    }

    // Port of erts/emulator/sys/common/erl_poll.c (`grow_select_fds`), OTP-29.1.1: the set's
    // byte size is passed as the old table length, as erl_poll.c does.
    #[cfg(target_os = "macos")]
    fn grow_select_fds(fd: i32, words: &mut Vec<FdSetElement>) {
        let sz = i32::try_from(words.len() * FD_MASK_SIZE).unwrap_or(i32::MAX);
        let mut new_len = erts_poll_new_table_len(sz, fd + 1);
        if new_len > max_fds() {
            new_len = max_fds();
        }
        words.resize(
            erts_fd_size(new_len) / FD_MASK_SIZE,
            FdSetElement::default(),
        );
    }

    // Port of erts/emulator/sys/common/erl_poll.c (`ensure_select_fds`), OTP-29.1.1.
    #[cfg(target_os = "macos")]
    fn ensure_select_fds(set: &FallbackSet, fd: i32) {
        let fds = select_fds(set);
        if erts_fd_size(fd + 1) > fds.input.len() * FD_MASK_SIZE {
            grow_select_fds(fd, &mut fds.input);
            grow_select_fds(fd, &mut fds.output);
            sync_fd_sets(set);
        }
    }

    // Port of erts/emulator/sys/common/erl_poll.c (`check_select_fds`), OTP-29.1.1.
    #[cfg(target_os = "macos")]
    fn check_select_fds(set: &FallbackSet, fd: i32) -> bool {
        erts_fd_size(fd + 1) <= select_fds(set).input.len() * FD_MASK_SIZE
    }

    // `FD_SET`, `FD_CLR` and `FD_ISSET` on a Darwin fd set.
    #[cfg(target_os = "macos")]
    fn erts_fd_set(words: &mut [FdSetElement], fd: i32) {
        fd_set_insert(words, fd);
    }

    #[cfg(target_os = "macos")]
    fn erts_fd_clr(words: &mut [FdSetElement], fd: i32) {
        fd_set_remove(words, fd);
    }

    #[cfg(target_os = "macos")]
    fn erts_fd_isset(words: &[FdSetElement], fd: i32) -> bool {
        let word = fd as usize / NFDBITS;
        // The iterator of one word yields the set bits as offsets within it.
        words.get(word..=word).is_some_and(|word| {
            FdSetIter::new(word).any(|bit| bit as usize == fd as usize % NFDBITS)
        })
    }

    // Port of erts/emulator/sys/common/erl_poll.c (`ERTS_FD_COPY`), OTP-29.1.1.
    #[cfg(target_os = "macos")]
    fn erts_fd_copy(src: &[FdSetElement], dst: &mut Vec<FdSetElement>) {
        if dst.len() != src.len() {
            dst.resize(src.len(), FdSetElement::default());
        }
        dst.copy_from_slice(src);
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

    // Port of update_pollset (select) in erts/emulator/sys/common/erl_poll.c, OTP-29.1.1.
    #[cfg(target_os = "macos")]
    fn update_pollset(
        set: &FallbackSet,
        ready: Option<&mut MaybeUninit<ErtsPollResFd>>,
        fd: i32,
    ) -> usize {
        let reset = {
            let st = status_at(set, fd);
            let reset = st.flags & ERTS_POLL_FD_FLG_RST != 0;
            st.flags &= !ERTS_POLL_FD_FLG_RST;
            reset
        };
        let events = status_at(set, fd).events;
        if !reset && status_at(set, fd).used_events == events {
            return 0;
        }
        if events == 0 {
            if reset {
                ready
                    .expect("reset result slot")
                    .write(erts_poll_res(fd, ERTS_POLL_EV_NONE));
            }
            if check_select_fds(set, fd) {
                let fds = select_fds(set);
                erts_fd_clr(&mut fds.input, fd);
                erts_fd_clr(&mut fds.output, fd);
            }
            if status_at(set, fd).used_events != 0 {
                ps(set).no_of_user_fds.fetch_sub(1, Ordering::Relaxed);
                status_at(set, fd).used_events = 0;
            }
            if fd == ps(set).max_fd {
                let mut max = ps(set).max_fd;
                while max >= 0 {
                    if status_at(set, max).used_events != 0 {
                        break;
                    }
                    max -= 1;
                }
                ps(set).max_fd = max;
            }
        } else {
            ensure_select_fds(set, fd);
            if status_at(set, fd).used_events == 0 {
                ps(set).no_of_user_fds.fetch_add(1, Ordering::Relaxed);
            }
            let fds = select_fds(set);
            if events & ERTS_POLL_EV_IN != 0 {
                erts_fd_set(&mut fds.input, fd);
            } else {
                erts_fd_clr(&mut fds.input, fd);
            }
            if events & ERTS_POLL_EV_OUT != 0 {
                erts_fd_set(&mut fds.output, fd);
            } else {
                erts_fd_clr(&mut fds.output, fd);
            }
            status_at(set, fd).used_events = events;
            if fd > ps(set).max_fd {
                ps(set).max_fd = fd;
            }
        }
        usize::from(reset && events == 0)
    }

    // Port of update_pollset (poll) in erts/emulator/sys/common/erl_poll.c, OTP-29.1.1.
    #[cfg(not(target_os = "macos"))]
    fn update_pollset(
        set: &FallbackSet,
        ready: Option<&mut MaybeUninit<ErtsPollResFd>>,
        fd: i32,
    ) -> usize {
        let reset = {
            let st = status_at(set, fd);
            let reset = st.flags & ERTS_POLL_FD_FLG_RST != 0;
            st.flags &= !ERTS_POLL_FD_FLG_RST;
            reset
        };
        let events = status_at(set, fd).events;
        if !reset && status_at(set, fd).used_events == events {
            return 0;
        }
        if events == 0 {
            if reset {
                ready
                    .expect("reset result slot")
                    .write(erts_poll_res(fd, ERTS_POLL_EV_NONE));
            }
            let pix = status_at(set, fd).pix;
            if pix < 0 {
                return usize::from(reset);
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
            if fds[pix as usize].revents != 0 {
                fds[pix as usize].revents &= ev2pollev(!(!st.used_events & events));
            }
            st.used_events = events;
        }
        usize::from(reset && events == 0)
    }

    // Port of handle_update_requests in erts/emulator/sys/common/erl_poll.c, OTP-29.1.1.
    fn handle_update_requests(
        set: &FallbackSet,
        mut ready: Option<&mut [MaybeUninit<ErtsPollResFd>]>,
    ) -> usize {
        let mut res = 0;
        let mut urqbp = ps(set).curr_upd_req_block;
        while !urqbp.is_null() {
            let len = raw::update_request_block(set, urqbp).len as usize;
            for i in 0..len {
                let fd = raw::update_request_block(set, urqbp).fds[i];
                let slot = if let Some(ready) = ready.as_deref_mut() {
                    if res == ready.len() {
                        let block = raw::update_request_block(set, urqbp);
                        block.fds.copy_within(i..len, 0);
                        block.len -= i as i32;
                        ps(set).curr_upd_req_block = urqbp;
                        return res;
                    }
                    Some(&mut ready[res])
                } else {
                    None
                };
                if status_at(set, fd).flags & ERTS_POLL_FD_FLG_INURQ != 0 {
                    status_at(set, fd).flags &= !ERTS_POLL_FD_FLG_INURQ;
                    res += update_pollset(set, slot, fd);
                }
            }
            let next = raw::update_request_block(set, urqbp).next;
            free_update_requests_block(set, urqbp);
            urqbp = next;
        }
        let ps = ps(set);
        ps.curr_upd_req_block = ptr::addr_of_mut!(ps.update_requests);
        ps.have_update_requests.store(0, Ordering::Relaxed);
        res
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
                st.events = events & (ERTS_POLL_EV_IN | ERTS_POLL_EV_OUT | ERTS_POLL_EV_ERR);
            }
        }
        *do_wake = true;
        let new_events = status_at(set, fd).events;
        enqueue_update_request(set, fd);
        new_events
    }

    pub(super) fn control(fd: RawFd, op: ErtsPollOp, events: u32, do_wake: &mut bool) -> u32 {
        if fd < 0 {
            return ERTS_POLL_EV_NVAL;
        }
        let set = set();
        lock(set);
        let res = poll_control(set, fd, op, events, do_wake);
        unlock(set);
        if *do_wake && wake_poller(&set.ps.wakeup_state, false) {
            raw::wake_write(set.ps.wake_fds[1]);
        }
        res
    }

    // Port of save_result (select) in erts/emulator/sys/common/erl_poll.c, OTP-29.1.1: from
    // where the last call stopped; with `ebadf`, select each requested descriptor on its own
    // and report the ones that fail as NVAL.
    #[cfg(target_os = "macos")]
    fn save_result(
        set: &FallbackSet,
        ready: &mut [MaybeUninit<ErtsPollResFd>],
        ebadf: bool,
    ) -> usize {
        let mut res = 0;
        let wake_fd = set.ps.wake_fds[0];
        let max_fd = ps(set).max_fd;
        let first_fd = if ps(set).next_sel_fd <= max_fd {
            ps(set).next_sel_fd
        } else {
            0
        };
        let mut fd = first_fd;
        let mut end_fd = max_fd + 1;
        loop {
            while fd < end_fd && res < ready.len() {
                let fds = select_fds(set);
                if !ebadf {
                    let mut events = 0;
                    if erts_fd_isset(&fds.res_input, fd) {
                        if fd == wake_fd {
                            raw::drain_wakeup(wake_fd, &set.ps.wakeup_state);
                            fd += 1;
                            continue;
                        }
                        events |= ERTS_POLL_EV_IN;
                    }
                    if erts_fd_isset(&fds.res_output, fd) {
                        events |= ERTS_POLL_EV_OUT;
                    }
                    if events != 0 {
                        ready[res].write(erts_poll_res(fd, events));
                        res += 1;
                        status_at(set, fd).events = 0;
                        enqueue_update_request(set, fd);
                    }
                } else if status_at(set, fd).events != 0 {
                    let requested = status_at(set, fd).events;
                    let want_in = requested & ERTS_POLL_EV_IN != 0;
                    let want_out = requested & ERTS_POLL_EV_OUT != 0;
                    if want_in {
                        fds.res_input.fill(FdSetElement::default());
                        erts_fd_set(&mut fds.res_input, fd);
                    }
                    if want_out {
                        fds.res_output.fill(FdSetElement::default());
                        erts_fd_set(&mut fds.res_output, fd);
                    }
                    let polled = loop {
                        // select may modify the timeout, so it is set up for every call.
                        let zero = super::Timespec {
                            tv_sec: 0,
                            tv_nsec: 0,
                        };
                        match raw::erts_select(
                            max_fd + 1,
                            want_in.then_some(&mut fds.res_input[..]),
                            want_out.then_some(&mut fds.res_output[..]),
                            Some(&zero),
                        ) {
                            Err(super::Errno::INTR) => continue,
                            other => break other,
                        }
                    };
                    match polled {
                        Err(_) => {
                            if fd == wake_fd {
                                raw::drain_wakeup(wake_fd, &set.ps.wakeup_state);
                                fd += 1;
                                continue;
                            }
                            ready[res].write(erts_poll_res(fd, ERTS_POLL_EV_NVAL));
                            res += 1;
                        }
                        Ok(found) if found > 0 => {
                            let mut events = 0;
                            if want_in && erts_fd_isset(&fds.res_input, fd) {
                                if fd == wake_fd {
                                    raw::drain_wakeup(wake_fd, &set.ps.wakeup_state);
                                    fd += 1;
                                    continue;
                                }
                                events |= ERTS_POLL_EV_IN;
                            }
                            if want_out && erts_fd_isset(&fds.res_output, fd) {
                                events |= ERTS_POLL_EV_OUT;
                            }
                            ready[res].write(erts_poll_res(fd, events));
                            res += 1;
                        }
                        Ok(_) => {}
                    }
                }
                fd += 1;
            }
            if res == ready.len() || fd == first_fd {
                break;
            }
            fd = 0;
            end_fd = first_fd;
        }
        ps(set).next_sel_fd = fd;
        res
    }

    // Port of save_result (poll) in erts/emulator/sys/common/erl_poll.c, OTP-29.1.1.
    #[cfg(not(target_os = "macos"))]
    fn save_result(
        set: &FallbackSet,
        ready: &mut [MaybeUninit<ErtsPollResFd>],
        _ebadf: bool,
    ) -> usize {
        let mut res = 0;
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
            while i < end_ix && res < ready.len() {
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
                    ready[res].write(erts_poll_res(fd, pollev2ev(revents)));
                    res += 1;
                    status_at(set, fd).events = 0;
                    enqueue_update_request(set, fd);
                }
                i += 1;
            }
            if res == ready.len() || i == first_ix {
                break;
            }
            i = 0;
            end_ix = first_ix;
        }
        ps(set).next_poll_fds_ix = i;
        res
    }

    #[cfg(not(target_os = "macos"))]
    // Port of erts/emulator/sys/common/erl_poll.c (check_fd_events, ppoll), OTP-29.1.1.
    fn check_fd_events(set: &FallbackSet, timeout_time: i64, _locked: bool) -> Result<i32, Errno> {
        raw::ppoll(set, super::get_timeout_timespec(timeout_time).as_ref())
    }

    /// check_fd_events (select): select(2) over copies of the interest sets. The copies are
    /// taken under `ps.mtx` (`locked` says the caller holds it) so `erts_poll_info` reads
    /// consistent set sizes; only this waiter changes the interest sets, so that is the same
    /// copy erl_poll.c makes unlocked.
    // Port of check_fd_events (select) in erts/emulator/sys/common/erl_poll.c, OTP-29.1.1.
    #[cfg(target_os = "macos")]
    fn check_fd_events(
        set: &FallbackSet,
        timeout_time: i64,
        locked: bool,
    ) -> Result<i32, super::Errno> {
        if !locked {
            lock(set);
        }
        let fds = select_fds(set);
        erts_fd_copy(&fds.input, &mut fds.res_input);
        erts_fd_copy(&fds.output, &mut fds.res_output);
        sync_fd_sets(set);
        let nfds = ps(set).max_fd + 1;
        if !locked {
            unlock(set);
        }
        raw::erts_select(
            nfds,
            Some(&mut fds.res_input[..]),
            Some(&mut fds.res_output[..]),
            super::get_timeout_timeval(timeout_time).as_ref(),
        )
    }

    // Port of erts/emulator/sys/common/erl_poll.c (erts_poll_wait_flbk), OTP-29.1.1.
    pub(super) fn erts_poll_wait_flbk(
        set: &FallbackSet,
        ready: &mut [MaybeUninit<ErtsPollResFd>],
        tpd: Option<&'static super::ErtsThrPrgrData>,
        timeout_time: i64,
    ) -> Result<usize, Errno> {
        let mut used_fds = 0;
        if raw::have_update_requests(set) {
            lock(set);
            used_fds = handle_update_requests(set, Some(ready));
            unlock(set);
            if used_fds == ready.len() {
                return Ok(used_fds);
            }
        }
        let do_wait = set.ps.wakeup_state.load(Ordering::Acquire) == ERTS_POLL_NOT_WOKEN
            && timeout_time != super::ERTS_POLL_NO_TIMEOUT
            && used_fds == 0;
        let timeout_time = if do_wait {
            timeout_time
        } else {
            super::ERTS_POLL_NO_TIMEOUT
        };
        // erl_poll.c:1954: `tpd = tpd ? tpd : erts_thr_prgr_data(NULL)`.
        let tpd = do_wait.then(|| {
            tpd.or_else(arinsal_thr_progress::erts_thr_progress_data)
                .expect("erts_poll_wait on a managed thread")
        });
        if let Some(tpd) = tpd {
            arinsal_thr_progress::erts_thr_progress_prepare_wait(tpd);
            crate::msacc::erts_msacc_set_state(crate::MsaccState::Sleep);
        }
        let mut polled = loop {
            let res = check_fd_events(set, timeout_time, false);
            if res != Ok(0)
                || timeout_time == super::ERTS_POLL_NO_TIMEOUT
                || crate::raw::emulator::erts_get_monotonic_time() >= timeout_time
            {
                break res;
            }
        };
        if polled == Err(Errno::BADF) && raw::have_update_requests(set) {
            lock(set);
            used_fds += handle_update_requests(set, Some(&mut ready[used_fds..]));
            if used_fds == ready.len() {
                unlock(set);
                return Ok(used_fds);
            }
            // Keep the lock over the non-blocking poll, as erl_poll.c does.
            polled = check_fd_events(set, super::ERTS_POLL_NO_TIMEOUT, true);
            unlock(set);
            if polled == Ok(0) {
                polled = Err(Errno::AGAIN);
            }
        }
        if let Some(tpd) = tpd {
            arinsal_thr_progress::erts_thr_progress_finalize_wait(tpd);
            crate::msacc::erts_msacc_set_state(crate::MsaccState::CheckIo);
        }
        woke_up(&set.ps.wakeup_state);
        let ebadf = cfg!(target_os = "macos") && polled == Err(Errno::BADF);
        if !ebadf && polled? == 0 {
            return if used_fds == 0 {
                Err(Errno::TIMEDOUT)
            } else {
                Ok(used_fds)
            };
        }
        lock(set);
        used_fds += save_result(set, &mut ready[used_fds..], ebadf);
        let result = if used_fds != 0 {
            Ok(used_fds)
        } else if set
            .ps
            .wakeup_state
            .swap(ERTS_POLL_NOT_WOKEN, Ordering::Acquire)
            == ERTS_POLL_WOKEN_INTR
        {
            Err(Errno::INTR)
        } else {
            Err(Errno::AGAIN)
        };
        unlock(set);
        result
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

    // Port of erts/emulator/sys/common/erl_poll.c (erts_poll_info, nkp poll), OTP-29.1.1.
    pub(super) fn info() -> super::ErtsPollInfo {
        // erl_poll.c ERTS_POLL_USE_SELECT on Darwin, ERTS_POLL_USE_POLL elsewhere.
        #[cfg(target_os = "macos")]
        const PRIMARY: &str = "select";
        #[cfg(not(target_os = "macos"))]
        const PRIMARY: &str = "poll";
        let set = set();
        lock(set);
        let info = {
            let ps = ps(set);
            let mut size = std::mem::size_of::<ErtsPollSetFlbk>();
            size += ps.fds_status_len as usize * std::mem::size_of::<ErtsFdStatus>();
            #[cfg(not(target_os = "macos"))]
            {
                size += ps.poll_fds_len as usize * std::mem::size_of::<libc::pollfd>();
            }
            #[cfg(target_os = "macos")]
            {
                size +=
                    ps.input_fds.sz + ps.res_input_fds.sz + ps.output_fds.sz + ps.res_output_fds.sz;
            }
            let mut pending_updates = ps.update_requests.len as u64;
            let mut urqbp = ps.update_requests.next;
            while !urqbp.is_null() {
                size += std::mem::size_of::<ErtsPollSetUpdateRequestsBlock>();
                // SAFETY: extra blocks are allocated in enqueue and still linked.
                unsafe {
                    pending_updates += (*urqbp).len as u64;
                    urqbp = (*urqbp).next;
                }
            }
            super::ErtsPollInfo {
                primary: PRIMARY,
                kernel_poll: None,
                memory_size: size as u64,
                // `no_of_user_fds` + 1 for the wakeup pipe.
                poll_set_size: (ps.no_of_user_fds.load(Ordering::Relaxed) + 1) as u64,
                lazy_updates: true,
                pending_updates,
                batch_updates: false,
                concurrent_updates: false,
                is_fallback: true,
                max_fds: super::erts_poll_max_fds() as u64,
                active_fds: 0,
                poll_threads: 0,
            }
        };
        unlock(set);
        info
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
    #[cfg(not(target_os = "macos"))]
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
        #[cfg(target_arch = "x86_64")]
        similar_asserts::assert_eq!(size_of::<ErtsPollSetFlbk>(), 664);
        #[cfg(target_arch = "aarch64")]
        similar_asserts::assert_eq!(size_of::<ErtsPollSetFlbk>(), 672);
    }

    /// The select layout: `ErtsFdStatus` has no `pix`, and four 16-byte `ERTS_fd_set`s replace
    /// the poll array fields. Darwin's pthread_mutex_t is 64 bytes.
    #[test]
    #[cfg(target_os = "macos")]
    fn fallback_pollset_layout_matches_erts() {
        use raw::{ErtsFdStatus, ErtsPollSetFlbk, ErtsPollSetUpdateRequestsBlock, PollSetLocked};
        similar_asserts::assert_eq!(size_of::<ErtsFdStatus>(), 12);
        similar_asserts::assert_eq!(size_of::<raw::ErtsFdSet>(), 16);
        similar_asserts::assert_eq!(size_of::<ErtsPollSetUpdateRequestsBlock>(), 528);
        similar_asserts::assert_eq!(offset_of!(PollSetLocked, input_fds), 24);
        similar_asserts::assert_eq!(offset_of!(PollSetLocked, fds_status), 88);
        similar_asserts::assert_eq!(offset_of!(PollSetLocked, update_requests), 104);
        similar_asserts::assert_eq!(offset_of!(PollSetLocked, mtx), 648);
        similar_asserts::assert_eq!(offset_of!(ErtsPollSetFlbk, wakeup_state), 720);
        similar_asserts::assert_eq!(size_of::<ErtsPollSetFlbk>(), 736);
    }

    #[test]
    fn fallback_memory_size_is_erts_poll_info() {
        arinsal_alloc::typed::configure(1, 0);
        erts_poll_init();
        fallback::FLBK_POLLSET.init(erts_poll_create_pollset_flbk(-2));
        let info = erts_poll_info_flbk();
        let pollset = fallback::pollset_sizeof() as u64;
        // The wakeup pipe grows the status table to its 1024-entry minimum, and the poll array
        // (Linux) or the two interest fd sets (Darwin) to cover it.
        #[cfg(not(target_os = "macos"))]
        let arrays =
            1024 * size_of::<raw::ErtsFdStatus>() as u64 + 1024 * size_of::<libc::pollfd>() as u64;
        #[cfg(target_os = "macos")]
        let arrays = 1024 * size_of::<raw::ErtsFdStatus>() as u64 + 2 * 128;
        similar_asserts::assert_eq!(info.memory_size, pollset + arrays);
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        similar_asserts::assert_eq!(info.memory_size, 25_240);
        #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
        similar_asserts::assert_eq!(info.memory_size, 25_248);
        // erl reports 13_536 once its first select copied the two result sets as well.
        #[cfg(target_os = "macos")]
        similar_asserts::assert_eq!(info.memory_size, 13_536 - 2 * 128);
        similar_asserts::assert_eq!(info.poll_set_size, 1);
        similar_asserts::assert_eq!(info.pending_updates, 0);
    }

    /// Descriptors above `FD_SETSIZE` work in the fallback set: erts builds the Darwin select
    /// with `_DARWIN_UNLIMITED_SELECT`, and Linux uses poll.
    #[test]
    fn fallback_pollset_reports_descriptors_past_fd_setsize() {
        arinsal_alloc::typed::configure(1, 0);
        erts_poll_init();
        fallback::FLBK_POLLSET.init(erts_poll_create_pollset_flbk(-2));
        let psi = ErtsPollThread::fallback();
        psi.erts_check_io_interrupt(false);
        let (read, write) = rustix::pipe::pipe().unwrap();
        let Ok(high) = rustix::io::fcntl_dupfd_cloexec(&read, 1500) else {
            eprintln!("descriptor limit below 1500; skipping");
            return;
        };
        let fd = high.as_raw_fd();
        assert!(fd as usize >= libc::FD_SETSIZE);
        similar_asserts::assert_eq!(
            erts_poll_control_flbk(fd, ErtsPollOp::Add, ERTS_POLL_EV_IN, &mut false),
            ERTS_POLL_EV_IN
        );
        similar_asserts::assert_eq!(fallback_results(&psi), Err(io::ErrorKind::Interrupted));
        rustix::io::write(&write, b"x").unwrap();
        similar_asserts::assert_eq!(fallback_results(&psi), Ok(vec![(fd, ERTS_POLL_EV_IN)]));
        // The event disarmed the descriptor, and the next wait takes it out of the set until
        // it is enabled again.
        similar_asserts::assert_eq!(erts_poll_info_flbk().poll_set_size, 2);
        similar_asserts::assert_eq!(fallback_results(&psi), Err(io::ErrorKind::TimedOut));
        similar_asserts::assert_eq!(erts_poll_info_flbk().poll_set_size, 1);
        // poll_control returns the empty interest mask. update_pollset reports the reset.
        similar_asserts::assert_eq!(
            erts_poll_control_flbk(fd, ErtsPollOp::Del, 0, &mut false),
            0
        );
        similar_asserts::assert_eq!(fallback_results(&psi), Ok(vec![(fd, ERTS_POLL_EV_NONE)]));
        similar_asserts::assert_eq!(erts_poll_info_flbk().poll_set_size, 1);
    }

    fn fallback_results(psi: &ErtsPollThread) -> Result<Vec<(RawFd, u32)>, io::ErrorKind> {
        psi.with_pollres(|pollres| {
            pollres
                .wait(psi, ERTS_POLL_NO_TIMEOUT)
                .map(|batch| {
                    batch
                        .iter()
                        .map(|result| {
                            (erts_poll_res_get_fd(result), erts_poll_res_get_evts(result))
                        })
                        .collect()
                })
                .map_err(|error| io::Error::from(error).kind())
        })
    }

    #[test]
    fn full_fallback_results_preserve_queued_fd_resets() {
        arinsal_alloc::typed::configure(1, 0);
        erts_poll_init();
        fallback::FLBK_POLLSET.init(erts_poll_create_pollset_flbk(-2));
        let psi = ErtsPollThread::fallback();
        psi.erts_check_io_interrupt(false);
        let (read, write) = rustix::pipe::pipe().unwrap();
        let read = read.as_raw_fd();
        let write = write.as_raw_fd();
        let mut pollres = PollWaitBuffer::new(1);
        erts_poll_control_flbk(read, ErtsPollOp::Del, 0, &mut false);
        erts_poll_control_flbk(write, ErtsPollOp::Del, 0, &mut false);
        for fd in [read, write] {
            let batch = pollres.wait(&psi, ERTS_POLL_NO_TIMEOUT).unwrap();
            similar_asserts::assert_eq!(batch.len(), 1);
            similar_asserts::assert_eq!(erts_poll_res_get_fd(&batch[0]), fd);
            similar_asserts::assert_eq!(erts_poll_res_get_evts(&batch[0]), ERTS_POLL_EV_NONE);
        }
        let kind = pollres
            .wait(&psi, ERTS_POLL_NO_TIMEOUT)
            .err()
            .unwrap()
            .kind();
        similar_asserts::assert_eq!(kind, io::ErrorKind::Interrupted);
        psi.erts_check_io_interrupt(true);
        let kind = pollres
            .wait(&psi, ERTS_POLL_NO_TIMEOUT)
            .err()
            .unwrap()
            .kind();
        similar_asserts::assert_eq!(kind, io::ErrorKind::Interrupted);
    }

    #[test]
    fn full_fallback_ready_batch_continues_at_next_descriptor() {
        arinsal_alloc::typed::configure(1, 0);
        erts_poll_init();
        fallback::FLBK_POLLSET.init(erts_poll_create_pollset_flbk(-2));
        let psi = ErtsPollThread::fallback();
        psi.erts_check_io_interrupt(false);
        let (read, write) = rustix::pipe::pipe().unwrap();
        rustix::io::write(&write, b"x").unwrap();
        let read = read.as_raw_fd();
        let write = write.as_raw_fd();
        erts_poll_control_flbk(read, ErtsPollOp::Add, ERTS_POLL_EV_IN, &mut false);
        erts_poll_control_flbk(write, ErtsPollOp::Add, ERTS_POLL_EV_OUT, &mut false);

        let mut pollres = PollWaitBuffer::new(1);
        let mut ready = [(0, 0); 2];
        for result in &mut ready {
            let batch = pollres.wait(&psi, ERTS_POLL_NO_TIMEOUT).unwrap();
            similar_asserts::assert_eq!(batch.len(), 1);
            *result = (
                erts_poll_res_get_fd(&batch[0]),
                erts_poll_res_get_evts(&batch[0]),
            );
        }
        ready.sort_unstable();
        similar_asserts::assert_eq!(ready, [(read, ERTS_POLL_EV_IN), (write, ERTS_POLL_EV_OUT)]);

        pollres.grow(3);
        similar_asserts::assert_eq!(pollres.capacity(), 2);
        pollres.grow(3);
        similar_asserts::assert_eq!(pollres.capacity(), 3);
    }

    // erl_poll.c save_result (nkp) advances even when both descriptors have the same readiness.
    #[test]
    fn fallback_wait_fills_at_most_the_result_slots() {
        arinsal_alloc::typed::configure(1, 0);
        erts_poll_init();
        fallback::FLBK_POLLSET.init(erts_poll_create_pollset_flbk(-2));
        let psi = ErtsPollThread::fallback();
        let pipes: Vec<_> = (0..2).map(|_| rustix::pipe::pipe().unwrap()).collect();
        let mut expected = Vec::new();
        for (read, write) in &pipes {
            let fd = read.as_raw_fd();
            similar_asserts::assert_eq!(
                erts_poll_control_flbk(fd, ErtsPollOp::Add, ERTS_POLL_EV_IN, &mut false),
                ERTS_POLL_EV_IN
            );
            rustix::io::write(write, b"x").unwrap();
            expected.push((fd, ERTS_POLL_EV_IN));
        }

        let mut pollres = PollWaitBuffer::new(1);
        let mut seen = Vec::new();
        for _ in 0..4 {
            match pollres.wait(&psi, ERTS_POLL_NO_TIMEOUT) {
                Ok(ready) => {
                    assert!(ready.len() <= 1);
                    seen.extend(
                        ready.iter().map(|event| {
                            (erts_poll_res_get_fd(event), erts_poll_res_get_evts(event))
                        }),
                    );
                }
                Err(Errno::TIMEDOUT) => {}
                Err(error) => panic!("unexpected fallback poll error: {error}"),
            }
        }
        seen.sort_unstable();
        expected.sort_unstable();
        similar_asserts::assert_eq!(seen, expected);
    }
}
