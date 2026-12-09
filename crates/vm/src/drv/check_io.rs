//! Shared descriptor readiness service.
//!
//! The descriptor-indexed state and one-shot scheduling follow
//! `erts/emulator/sys/common/erl_check_io.c` (OTP-29.1.1). `erl_poll` owns only
//! the epoll/kqueue syscall adapter; registrations are changed by their caller thread.

use crate::drv::port_task::{
    erts_port_task_dec_outstanding_io_tasks, erts_port_task_inc_outstanding_io_tasks,
};
use crate::drv::select::{self, SelSlot};
use arinsal_erts_process::erl_poll::{
    ERTS_POLL_EV_ERR, ERTS_POLL_EV_IN, ERTS_POLL_EV_NONE, ERTS_POLL_EV_NVAL, ERTS_POLL_EV_OUT,
    ERTS_POLL_INF_TIMEOUT, ErtsPollEvent, ErtsPollOp, ErtsPollSet, ErtsPollThread,
    PollThreadBuffers, erts_create_pollset_thread, erts_poll_control, erts_poll_control_flbk,
    erts_poll_init, erts_poll_init_flbk, erts_poll_max_fds, erts_poll_wait, erts_poll_wait_flbk,
    init_poll_threads,
};
use arinsal_erts_process::msacc::{erts_msacc_push_and_set_state, erts_msacc_set_state};
use arinsal_erts_process::{ErtsSchedulerData, MsaccState, with_head};
use arinsal_term::Term;
use arinsal_thr_progress::erts_thr_progress_active;
use std::io;
use std::os::fd::RawFd;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;

mod raw;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[cfg(test)]
/// Readiness observed by a one-shot test registration.
pub struct Ready {
    /// A read would not block.
    pub readable: bool,
    /// A write would not block.
    pub writable: bool,
    /// The other end closed the descriptor.
    pub closed: bool,
    /// Polling reported an error.
    pub error: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
/// The read and write directions registered in a pollset.
pub struct InterestSet {
    /// Poll for input.
    pub readable: bool,
    /// Poll for output.
    pub writable: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg(test)]
/// A pending one-shot test registration.
pub struct Registration {
    fd: RawFd,
    id: usize,
}

#[cfg(test)]
type OneShotCallback = Box<dyn FnOnce(RawFd, Ready) + Send>;

#[cfg(test)]
struct Watch {
    id: usize,
    interests: InterestSet,
    callback: Option<OneShotCallback>,
}

pub(crate) struct FdState {
    #[cfg(test)]
    watches: Vec<Watch>,
    /// The `driver_select` / `enif_select` state of the descriptor (`ErtsDrvEventState`).
    pub(crate) sel: SelSlot,
    /// What the poll thread's set holds for this descriptor.
    main: SetState,
    /// What the scheduler pollset holds (the read interest once `scheduler` is set).
    sched: SetState,
    flags: u8,
    /// `ErtsDrvEventState.count`: read interests registered, to decide the migration.
    count: u32,
    last_select_pid: Term,
}

// Port of erts/emulator/sys/common/erl_check_io.c:84-105 (EventStateFlags), OTP-29.1.1.
const ERTS_EV_FLAG_SCHEDULER: u8 = 0x02;
const ERTS_EV_FLAG_NIF_SELECT: u8 = 0x08;
const ERTS_EV_FLAG_FALLBACK: u8 = 0x10;
const ERTS_EV_FLAG_WANT_ERROR: u8 = 0x20;
const ERTS_SYS_FD_INVALID: RawFd = -1;

#[cfg(not(test))]
const _: () = assert!(std::mem::size_of::<FdState>() == 64);

impl Default for FdState {
    fn default() -> Self {
        Self {
            #[cfg(test)]
            watches: Vec::new(),
            sel: SelSlot::default(),
            main: SetState::default(),
            sched: SetState::default(),
            flags: 0,
            count: 0,
            last_select_pid: Term::NIL,
        }
    }
}

impl FdState {
    pub(crate) fn in_scheduler(&self) -> bool {
        self.flags & ERTS_EV_FLAG_SCHEDULER != 0
    }

    pub(crate) fn in_fallback(&self) -> bool {
        self.flags & ERTS_EV_FLAG_FALLBACK != 0
    }

    pub(crate) fn wants_error(&self) -> bool {
        self.flags & ERTS_EV_FLAG_WANT_ERROR != 0
    }

    pub(crate) fn set_want_error(&mut self) {
        self.flags |= ERTS_EV_FLAG_WANT_ERROR;
    }

    pub(crate) fn clear_want_error(&mut self) {
        self.flags &= !ERTS_EV_FLAG_WANT_ERROR;
    }

    pub(crate) fn lazy_delete(&self) -> bool {
        self.in_fallback() && self.main.registered
    }

    // Port of erl_check_io.c:582-591 (erts_io_notify_port_task_executed): `count++ > 10`.
    pub(crate) fn maybe_migrate_driver_input(&mut self) {
        if !self.in_scheduler() && !self.in_fallback() && erts_sched_poll_enabled() {
            let migrate = self.count > SCHEDULER_MIGRATION_COUNT;
            self.count += 1;
            if migrate {
                self.flags |= ERTS_EV_FLAG_SCHEDULER;
            }
        }
    }

    // Port of erl_check_io.c:782 (erts_io_clear_nif_select with a locked state), OTP-29.1.1.
    pub(crate) fn clear_nif_select(&mut self) {
        if self.flags & ERTS_EV_FLAG_NIF_SELECT != 0 {
            self.flags &= !ERTS_EV_FLAG_NIF_SELECT;
            erts_port_task_dec_outstanding_io_tasks();
        }
    }

    // Port of erts/emulator/sys/common/erl_check_io.c:1349-1391 (enif_select_x), OTP-29.1.1.
    pub(crate) fn nif_read_reselect(&mut self, fd: RawFd, recipient: Term) -> io::Result<bool> {
        let mut migrated = Ok(false);
        if self.flags & (ERTS_EV_FLAG_SCHEDULER | ERTS_EV_FLAG_FALLBACK | ERTS_EV_FLAG_NIF_SELECT)
            == ERTS_EV_FLAG_NIF_SELECT
            && erts_sched_poll_enabled()
        {
            if self.last_select_pid != recipient {
                self.count = 0;
                self.last_select_pid = recipient;
            } else {
                self.count += 1;
                if self.count > SCHEDULER_MIGRATION_COUNT {
                    migrated =
                        poll_control(PollSetKind::Scheduler, fd, ErtsPollOp::Add, ERTS_POLL_EV_IN)
                            .map(|()| {
                                self.flags |= ERTS_EV_FLAG_SCHEDULER;
                                self.sched.registered = true;
                                self.sched.events = ERTS_POLL_EV_IN as u8;
                                true
                            });
                }
            }
        }
        self.clear_nif_select();
        with_head(|esdp| {
            for slot in &esdp.nif_select_fds {
                if slot.get() == fd {
                    slot.set(ERTS_SYS_FD_INVALID);
                }
            }
        });
        migrated
    }

    // Port of erl_check_io.c:2030-2064 (erts_check_io removes expired scheduler interest),
    // OTP-29.1.1. The main pollset owns any remaining output interest.
    pub(crate) fn remove_scheduler_interest(&mut self, fd: RawFd) {
        if self.in_scheduler() {
            let _ = poll_control(
                PollSetKind::Scheduler,
                fd,
                ErtsPollOp::Del,
                ERTS_POLL_EV_NONE,
            );
            self.sched = SetState::default();
            self.flags &= !ERTS_EV_FLAG_SCHEDULER;
        }
        self.count = 0;
        self.last_select_pid = Term::NIL;
    }
}

#[derive(Default)]
struct SetState {
    /// Bitmask of `ERTS_POLL_EV_IN | ERTS_POLL_EV_OUT | ERTS_POLL_EV_ERR` currently armed.
    events: u8,
    registered: bool,
}

/// Port of erts/emulator/sys/common/erl_check_io.c (erts_io_notify_port_task_executed):
/// a read descriptor re-enabled more than this many times moves to the scheduler pollset.
const SCHEDULER_MIGRATION_COUNT: u32 = 10;

type FdStateTable = raw::FdStateTable<FdState>;

/// Process-wide I/O state initialized before scheduler threads start.
// Port of the pollset globals in erts/emulator/sys/common/erl_check_io.c (erts_init_check_io).
struct CheckIoState {
    #[cfg(test)]
    next_registration: AtomicUsize,
    states: FdStateTable,
    /// `pollsetv`, selected by hashing the descriptor.
    pollsetv: Vec<Arc<ErtsPollSet>>,
}

/// Which pollset an event or control operation addresses.
// Port of erts/emulator/sys/common/erl_check_io.c (get_pollset, get_scheduler_pollset), OTP-29.1.1.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PollSetKind {
    Main,
    Scheduler,
    Fallback,
}

use raw::PollThread;

impl CheckIoState {
    // Port of erts/emulator/sys/common/erl_check_io.c (get_pollset), OTP-29.1.1.
    fn get_pollset(&self, fd: RawFd) -> &ErtsPollSet {
        // Port of erts/emulator/sys/common/erl_check_io.c (fd_hash), OTP-29.1.1.
        let mut hash = fd;
        hash ^= hash >> 9;
        let index = (hash % self.pollsetv.len() as i32) as usize;
        &self.pollsetv[index]
    }
}

// The erts pollset globals are initialized before scheduler threads start.
static CHECK_IO: OnceLock<CheckIoState> = OnceLock::new();
// Port of erts/emulator/sys/common/erl_check_io.c:167 (sched_pollset), OTP-29.1.1.
static SCHED_POLLSET: OnceLock<Arc<ErtsPollSet>> = OnceLock::new();

fn check_io() -> &'static CheckIoState {
    CHECK_IO
        .get()
        .expect("erts_init_check_io must run before I/O operations")
}

/// Clear an in-flight NIF select before disposing of its undelivered signal.
// Port of erts/emulator/sys/common/erl_check_io.c:782 (erts_io_clear_nif_select), OTP-29.1.1.
pub fn erts_io_clear_nif_select(fd: RawFd) {
    check_io()
        .states
        .lock_slots(fd)
        .expect("a NIF select signal names an initialized descriptor")
        .clear_nif_select();
}

/// Clear the NIF select signals handled by this scheduler before it waits.
// Port of erts/emulator/sys/common/erl_check_io.c:801 (erts_io_clear_nif_select_handles),
// OTP-29.1.1.
pub fn erts_io_clear_nif_select_handles(esdp: &ErtsSchedulerData) {
    for slot in &esdp.nif_select_fds {
        let fd = slot.get();
        if fd != ERTS_SYS_FD_INVALID {
            erts_io_clear_nif_select(fd);
            slot.set(ERTS_SYS_FD_INVALID);
        }
    }
}

/// Account for a signal's descriptor when its receiver converts the signal to a message.
// Port of erts/emulator/sys/common/erl_check_io.c:813 (erts_io_handle_nif_select), OTP-29.1.1.
pub fn erts_io_handle_nif_select(fd: RawFd) {
    if erts_sched_poll_enabled() {
        let recorded = with_head(|esdp| {
            let Some(slot) = esdp
                .nif_select_fds
                .iter()
                .find(|slot| slot.get() == ERTS_SYS_FD_INVALID)
            else {
                return false;
            };
            slot.set(fd);
            true
        })
        .expect("NIF select signals are handled on a scheduler");
        if !recorded {
            erts_io_clear_nif_select(fd);
        }
    }
}

/// `+IOs`: schedulers poll the descriptors that are re-enabled often (the default).
// Port of erts/emulator/sys/common/erl_check_io.c (erts_sched_poll_enabled), OTP-29.1.1.
#[inline]
pub fn erts_sched_poll_enabled() -> bool {
    SCHED_POLLSET.get().is_some()
}

/// Number of dedicated I/O threads counted by `erts_thr_progress_init`.
// Port of erl_check_io.c (erts_init_check_io: erts_no_poll_threads), OTP-29.1.1.
pub fn erts_no_poll_threads() -> usize {
    check_io().pollsetv.len()
}

/// Create the pollsets before scheduler threads start.
// Port of erts/emulator/sys/common/erl_check_io.c (erts_init_check_io), OTP-29.1.1.
pub fn erts_init_check_io(scheduler_polling: bool) {
    erts_poll_init_flbk();

    let (main, main_wait) = erts_poll_init(0).expect("create ERTS poll set");
    let main = Arc::new(main);
    let pollsetv = vec![Arc::clone(&main)];
    let scheduler_thread = if scheduler_polling {
        let (sched, wait) = erts_poll_init(-1).expect("create scheduler poll set");
        let sched = Arc::new(sched);
        let psi = ErtsPollThread::new(Arc::clone(&sched), wait);
        assert!(
            SCHED_POLLSET.set(sched).is_ok(),
            "scheduler pollset initialized twice"
        );
        Some(psi)
    } else {
        None
    };
    init_poll_threads(scheduler_thread, [ErtsPollThread::new(main, main_wait)]);
    assert!(
        CHECK_IO
            .set(CheckIoState {
                #[cfg(test)]
                next_registration: AtomicUsize::new(1),
                states: FdStateTable::default(),
                pollsetv,
            })
            .is_ok(),
        "erts_init_check_io called twice"
    );
}

/// Start the managed I/O poll threads.
// Port of erts/emulator/beam/erl_process.c (erts_start_schedulers), OTP-29.1.1.
pub fn erts_start_poll_threads() {
    // erl_process.c (erts_start_schedulers): permanent block_poll_thread_data array.
    let block_poll_thread_data: &'static [_] =
        Box::leak((0..erts_no_poll_threads()).map(PollThread::new).collect());
    for thread_data in block_poll_thread_data {
        let id = thread_data.id();
        thread::Builder::new()
            .name(format!("erts_poll_{id}"))
            .spawn(move || poll_thread(thread_data))
            .expect("start ERTS poll thread");
    }
}

/// Add an asynchronous one-shot selection to the shared poll set.
#[cfg(test)]
pub fn register(
    fd: RawFd,
    interests: InterestSet,
    ready: impl FnOnce(RawFd, Ready) + Send + 'static,
) -> io::Result<Registration> {
    register_watch(fd, interests, ready)
}

/// Lock the descriptor state slot for `fd` (`erts_mtx_lock(fd_mtx(fd))`), or `None` when
/// check-I/O has not been initialized (standalone driver tests).
// Port of erts/emulator/sys/common/erl_check_io.c (grow_drv_ev_state, fd_mtx), OTP-29.1.1.
#[inline]
pub(crate) fn lock_fd(fd: RawFd) -> Option<io::Result<raw::FdStateGuard<'static, FdState>>> {
    let poller = CHECK_IO.get()?;
    Some(poller.states.lock_slots(fd))
}

/// Bring the kernel/fallback/scheduler pollsets in line with `state.sel` (`erts_io_control_wakeup`).
// Port of erts/emulator/sys/common/erl_check_io.c:480 (erts_io_control_wakeup), OTP-29.1.1.
pub(crate) fn sync_fd_pollset(
    fd: RawFd,
    state: &mut FdState,
    keep_nif_read: bool,
) -> io::Result<()> {
    let wanted = select::wanted(&state.sel);
    // Port of erts/emulator/sys/common/erl_poll.c (concurrent_update_pollset: ADD of fds
    // 0-2 returns NVAL, so they live in the fallback set), OTP-29.1.1.
    if wanted != 0 && fd <= 2 {
        state.flags |= ERTS_EV_FLAG_FALLBACK;
    }
    let mut result = sync_pollset(fd, state, keep_nif_read);
    if result.is_err() && !state.in_fallback() {
        // Port of erl_poll.c (a kernel poller `ERTS_POLL_EV_NVAL` moves the descriptor to the
        // fallback set), OTP-29.1.1.
        state.flags |= ERTS_EV_FLAG_FALLBACK;
        state.main = SetState::default();
        result = sync_pollset(fd, state, keep_nif_read);
    }
    result
}

/// Remove `fd` from both the main and scheduler pollsets after a failed re-arm (`ERTS_POLL_EV_NVAL`).
// Port of erts/emulator/sys/common/erl_check_io.c:634 (erts_io_notify_port_task_executed), OTP-29.1.1.
pub(crate) fn delete_fd_from_pollsets(fd: RawFd, state: &mut FdState) {
    state.main = SetState::default();
    state.sched = SetState::default();
    let poller = check_io();
    let _ = erts_poll_control(
        poller.get_pollset(fd),
        fd,
        ErtsPollOp::Del,
        ERTS_POLL_EV_NONE,
        false,
    );
    if let Some(sched_pollset) = SCHED_POLLSET.get() {
        let _ = erts_poll_control(sched_pollset, fd, ErtsPollOp::Del, ERTS_POLL_EV_NONE, false);
    }
}

#[cfg(test)]
fn register_watch(
    fd: RawFd,
    interests: InterestSet,
    ready: impl FnOnce(RawFd, Ready) + Send + 'static,
) -> io::Result<Registration> {
    if !interests.readable && !interests.writable {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty poll interest",
        ));
    }
    let poller = check_io();
    let id = poller.next_registration.fetch_add(1, Ordering::Relaxed);
    let registration = Registration { fd, id };
    let mut state = poller.states.lock_slots(fd)?;
    // Port of erts/emulator/sys/common/erl_poll.c (concurrent_update_pollset: ADD of fds 0-2
    // returns NVAL, so they live in the fallback set), OTP-29.1.1.
    if fd <= 2 {
        state.flags |= ERTS_EV_FLAG_FALLBACK;
    }
    // A descriptor has one watch most of the time; Vec's first growth step is four.
    if state.watches.capacity() == 0 {
        state.watches.reserve_exact(1);
    }
    state.watches.push(Watch {
        id,
        interests,
        callback: Some(Box::new(ready)),
    });
    let mut result = sync_pollset(fd, &mut state, true);
    if result.is_err() && !state.in_fallback() {
        // Port of erl_poll.c (a kernel poller `ERTS_POLL_EV_NVAL` moves the descriptor to the
        // fallback set), OTP-29.1.1.
        state.flags |= ERTS_EV_FLAG_FALLBACK;
        state.main = SetState::default();
        result = sync_pollset(fd, &mut state, true);
    }
    match result {
        Ok(()) => Ok(registration),
        Err(error) => {
            state.watches.retain(|watch| watch.id != id);
            Err(error)
        }
    }
}

/// Remove a pending one-shot selection.
#[cfg(test)]
pub fn deregister(registration: Registration) {
    let poller = check_io();
    let Ok(mut state) = poller.states.lock_slots(registration.fd) else {
        return;
    };
    state.watches.retain(|watch| watch.id != registration.id);
    let _ = sync_pollset(registration.fd, &mut state, true);
}

// Port of erl_process.c (poll_thread), OTP-29.1.1.
fn poll_thread(thread_data: &'static PollThread) {
    let id = thread_data.id();
    crate::drv::erts_msacc_init_thread("poll", id, false);
    raw::register_poll_thread(thread_data);
    // erl_check_io.c:erts_create_pollset_thread. Each dedicated thread owns its result array.
    let psi = erts_create_pollset_thread(id as i32, erts_sched_poll_enabled())
        .expect("dedicated poll thread");
    let io = check_io();
    let mut buffers = psi
        .buffers
        .lock()
        .unwrap()
        .take()
        .expect("poll result array");
    erts_msacc_set_state(MsaccState::Other);
    loop {
        psi.erts_check_io_interrupt(false);
        let _msacc = erts_msacc_push_and_set_state(MsaccState::CheckIo);
        check_kernel_io(
            psi.kernel_pollset(),
            &io.states,
            &mut buffers,
            ERTS_POLL_INF_TIMEOUT,
            true,
            PollSetKind::Main,
        );
    }
}

/// Wait for readiness on `psi` until `timeout_time` (internal monotonic nanoseconds,
/// `ERTS_POLL_NO_TIMEOUT` or `ERTS_POLL_INF_TIMEOUT`) and process the ready descriptors.
// Port of erts/emulator/sys/common/erl_check_io.c (erts_check_io), OTP-29.1.1.
pub fn erts_check_io(psi: &ErtsPollThread, timeout_time: i64, needs_thread_progress: bool) {
    let _msacc = erts_msacc_push_and_set_state(MsaccState::CheckIo);
    let io = check_io();
    if psi.is_fallback() {
        for (fd, events) in erts_poll_wait_flbk(timeout_time) {
            check_event(
                &io.states,
                fd,
                ErtsPollEvent {
                    fd: Some(fd),
                    events,
                    closed: false,
                    error: false,
                },
                PollSetKind::Fallback,
            );
        }
        return;
    }
    let pollset = psi.kernel_pollset();
    let from = if SCHED_POLLSET
        .get()
        .is_some_and(|set| std::ptr::eq(Arc::as_ref(set), pollset))
    {
        PollSetKind::Scheduler
    } else {
        PollSetKind::Main
    };
    let mut buffers = psi.buffers.lock().unwrap();
    check_kernel_io(
        pollset,
        &io.states,
        buffers.as_mut().expect("poll result array"),
        timeout_time,
        needs_thread_progress,
        from,
    );
}

fn check_kernel_io(
    pollset: &ErtsPollSet,
    states: &'static FdStateTable,
    buffers: &mut PollThreadBuffers,
    timeout_time: i64,
    needs_thread_progress: bool,
    from: PollSetKind,
) {
    let PollThreadBuffers { wait, events } = buffers;
    // `restart:` of erts_check_io: EAGAIN polls again with the same absolute timeout.
    loop {
        if needs_thread_progress {
            erts_thr_progress_active(false);
        }
        let result = erts_poll_wait(pollset, wait, timeout_time, events);
        if needs_thread_progress {
            erts_thr_progress_active(true);
        }
        match result {
            Ok(()) => break,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::TimedOut
                ) =>
            {
                return;
            }
            Err(error) => {
                let errno = error.raw_os_error().expect("poll errno");
                let reason = crate::drv::errno_id(errno);
                crate::drv::utils::send_error_to_logger_nogl(
                    None,
                    &format!("erts_poll_wait() failed: {reason} ({errno})\n"),
                );
                return;
            }
        }
    }
    for event in events.drain(..) {
        if let Some(fd) = event.fd {
            check_event(states, fd, event, from);
        }
    }
}

fn check_event(states: &'static FdStateTable, fd: RawFd, event: ErtsPollEvent, from: PollSetKind) {
    let mut state = match states.lock_slots(fd) {
        Ok(state) => state,
        Err(_) => return,
    };
    // erl_check_io.c:erts_check_io, ERTS_EV_TYPE_STOP_NIF. The fallback thread has
    // returned from poll and can no longer use this fd before applying its queued deletion.
    if select::nif_stop_pending(&state.sel) {
        if from == PollSetKind::Fallback {
            let (resource, cleanup) = select::finish_nif_stop(&mut state.sel);
            state.flags &= !(ERTS_EV_FLAG_FALLBACK | ERTS_EV_FLAG_WANT_ERROR);
            drop(state);
            drop(cleanup);
            if let Some(resource) = resource {
                resource.stop(fd, false);
                resource.release();
            }
        }
        return;
    }

    // Account for kernel one-shot disarming on the main pollset before any re-arm decision.
    if from == PollSetKind::Main {
        #[cfg(target_os = "linux")]
        {
            state.main.events = 0;
        }
        #[cfg(target_os = "macos")]
        {
            state.main.events &= !(event.events as u8 & (ERTS_POLL_EV_IN | ERTS_POLL_EV_OUT) as u8);
        }
    }

    // Port of erl_check_io.c (erts_check_io, ERTS_EV_TYPE_DRV_SEL / ERTS_EV_TYPE_NIF), OTP-29.1.1:
    // NVAL without IN, OUT or ERR calls no callback; the selection is reported and unmapped.
    if event.events & (ERTS_POLL_EV_IN | ERTS_POLL_EV_OUT | ERTS_POLL_EV_ERR) == 0
        && event.events & ERTS_POLL_EV_NVAL != 0
        && !state.sel.is_unknown()
    {
        if select::has_nif_selection(&state.sel) {
            state.clear_nif_select();
            state.remove_scheduler_interest(fd);
        }
        state.clear_want_error();
        let (released, cleanup) = select::bad_fd_in_pollset(&mut state.sel, fd);
        let _ = sync_pollset(fd, &mut state, false);
        drop(state);
        if let Some(resource) = released {
            resource.release();
        }
        drop(cleanup);
        return;
    }

    // Port of erts/emulator/sys/common/erl_check_io.c:2018-2077 (erts_check_io), OTP-29.1.1.
    let error_fanout = event.events & ERTS_POLL_EV_ERR != 0 && !state.wants_error();
    let revents = if error_fanout {
        let active = state.sel.active_events();
        if state.in_scheduler() {
            if from == PollSetKind::Scheduler {
                state.remove_scheduler_interest(fd);
                state.sel.set_active_events(0);
            } else {
                state.sel.set_active_events(active & ERTS_POLL_EV_IN);
            }
        } else {
            state.sel.set_active_events(0);
        }
        active
    } else {
        let mut revents = event.events & state.sel.active_events();
        if from == PollSetKind::Scheduler {
            if !select::wants_read_event(&state.sel) && state.in_scheduler() {
                state.remove_scheduler_interest(fd);
                state.sel.clear_active_read();
                revents &= !ERTS_POLL_EV_IN;
            }
            state.sel.clear_active_events(revents & !ERTS_POLL_EV_IN);
        } else {
            if state.in_scheduler() {
                // Port of erl_check_io.c:2070-2074: "We are in a poll thread and the fd is
                // managed by a scheduler, we ignore any IN events".
                revents &= !ERTS_POLL_EV_IN;
            }
            state.sel.clear_active_events(revents);
        }
        revents
    };

    #[cfg(test)]
    let mut callbacks = Vec::new();
    #[cfg(test)]
    {
        let watch_readable = event.events & ERTS_POLL_EV_IN != 0
            && !(from == PollSetKind::Main && state.in_scheduler());
        let watch_writable = event.events & ERTS_POLL_EV_OUT != 0;
        let watch_error = event.events & (ERTS_POLL_EV_ERR | ERTS_POLL_EV_NVAL) != 0;
        state.watches.retain_mut(|watch| {
            let fired = watch_error
                || (watch.interests.readable && watch_readable)
                || (watch.interests.writable && watch_writable);
            if fired {
                if let Some(callback) = watch.callback.take() {
                    callbacks.push((
                        callback,
                        Ready {
                            readable: watch.interests.readable && (watch_readable || watch_error),
                            writable: watch.interests.writable && (watch_writable || watch_error),
                            closed: event.closed,
                            error: event.error || watch_error,
                        },
                    ));
                }
                false
            } else {
                true
            }
        });
    }

    let in_scheduler = state.in_scheduler();
    let mut messages = select::poll_event(&mut state.sel, fd, revents, in_scheduler);

    if sync_pollset(fd, &mut state, true).is_err() {
        // A failed re-arm is reported as NVAL by erts_check_io (erl_check_io.c:2088-2091).
        // Trigger every remaining active selection after removing the descriptor from the pollset.
        let remaining = state.sel.active_events();
        state.sel.set_active_events(0);
        let in_scheduler = state.in_scheduler();
        let fired = select::poll_event(&mut state.sel, fd, remaining, in_scheduler);
        for (message, fired) in messages.iter_mut().zip(fired) {
            if fired.is_not_nil() {
                debug_assert!(!message.is_not_nil(), "a selected direction fires once");
                *message = fired;
            }
        }
        delete_fd_from_pollsets(fd, &mut state);
        #[cfg(test)]
        callbacks.extend(state.watches.drain(..).filter_map(|mut watch| {
            watch.callback.take().map(|callback| {
                (
                    callback,
                    Ready {
                        readable: watch.interests.readable,
                        writable: watch.interests.writable,
                        closed: false,
                        error: true,
                    },
                )
            })
        }));
    }
    let cleanup = if state.sel.active_events() == 0 {
        state.sel.check_fd_cleanup()
    } else {
        select::CleanupData::default()
    };
    // Port of erl_check_io.c:2158-2165 (erts_check_io), OTP-29.1.1.
    if messages[0].is_not_nil() && erts_sched_poll_enabled() {
        state.flags |= ERTS_EV_FLAG_NIF_SELECT;
        erts_port_task_inc_outstanding_io_tasks();
    }
    drop(state);
    drop(cleanup);
    #[cfg(test)]
    for (callback, watch_ready) in callbacks {
        callback(fd, watch_ready);
    }
    for message in messages {
        select::send_select_msg(message);
    }
}

fn sync_pollset(fd: RawFd, state: &mut FdState, keep_nif_read: bool) -> io::Result<()> {
    let sel_mask = select::wanted(&state.sel) as u8;
    let nif = select::has_nif_selection(&state.sel);
    // Port of erl_check_io.c (driver_select: ERTS_POLL_OP_DEL only once `state->events` is
    // empty; erts_check_io: a fired event only clears `active_events`), OTP-29.1.1. Deleting
    // a fallback descriptor here would also clear ERTS_EV_FLAG_FALLBACK, and the descriptor
    // would then count towards the move to the scheduler pollset that epoll rejects.
    let selected =
        sel_mask != 0 || nif || state.sel.is_used() || select::has_selected_events(&state.sel);
    #[cfg(test)]
    let next_mask = watch_mask(&state.watches) | sel_mask;
    #[cfg(not(test))]
    let next_mask = sel_mask;
    #[cfg(test)]
    let selected = selected || !state.watches.is_empty();
    // Port of erts/emulator/sys/common/erl_check_io.c (erts_io_control_wakeup): a descriptor
    // that migrated keeps only its non-read interests in the poll thread's set; its read
    // interest lives in the scheduler pollset.
    let main_want = if state.in_scheduler() {
        next_mask & !(ERTS_POLL_EV_IN as u8)
    } else {
        next_mask
    };
    let main_kind = if state.in_fallback() {
        PollSetKind::Fallback
    } else {
        PollSetKind::Main
    };
    let sched_want = if state.in_scheduler()
        && ((next_mask & ERTS_POLL_EV_IN as u8 != 0)
            || (keep_nif_read && nif && state.sched.events & ERTS_POLL_EV_IN as u8 != 0))
    {
        ERTS_POLL_EV_IN as u8
    } else {
        0
    };
    if state.in_scheduler() {
        // Port of erts_io_notify_port_task_executed: add scheduler interest before the main
        // pollset MOD removes the read interest.
        sync_set(
            PollSetKind::Scheduler,
            fd,
            sched_want,
            selected,
            &mut state.sched,
        )?;
        sync_set(main_kind, fd, main_want, selected, &mut state.main)?;
    } else {
        sync_set(main_kind, fd, main_want, selected, &mut state.main)?;
        if state.sched.registered {
            sync_set(
                PollSetKind::Scheduler,
                fd,
                sched_want,
                selected,
                &mut state.sched,
            )?;
        }
    }
    if !selected && !state.main.registered && fd > 2 && !select::nif_stop_pending(&state.sel) {
        state.flags &= !ERTS_EV_FLAG_FALLBACK;
    }
    Ok(())
}

fn sync_set(
    kind: PollSetKind,
    fd: RawFd,
    next: u8,
    selected: bool,
    set: &mut SetState,
) -> io::Result<()> {
    if next == set.events {
        if next == 0 && set.registered && !selected {
            poll_control(kind, fd, ErtsPollOp::Del, ERTS_POLL_EV_NONE)?;
            set.registered = false;
        }
        return Ok(());
    }
    let op = if next != 0 {
        if set.registered {
            ErtsPollOp::Mod
        } else {
            ErtsPollOp::Add
        }
    } else if selected {
        ErtsPollOp::Mod
    } else if set.registered {
        ErtsPollOp::Del
    } else {
        set.events = next;
        return Ok(());
    };
    poll_control(kind, fd, op, u32::from(next))?;
    set.events = next;
    set.registered = op != ErtsPollOp::Del;
    Ok(())
}

#[cfg(test)]
fn watch_mask(watches: &[Watch]) -> u8 {
    watches.iter().fold(0u8, |mask, watch| {
        mask | if watch.interests.readable {
            ERTS_POLL_EV_IN as u8
        } else {
            0
        } | if watch.interests.writable {
            ERTS_POLL_EV_OUT as u8
        } else {
            0
        }
    })
}

fn poll_control(kind: PollSetKind, fd: RawFd, op: ErtsPollOp, events: u32) -> io::Result<()> {
    let poller = check_io();
    let result = match kind {
        PollSetKind::Main => erts_poll_control(poller.get_pollset(fd), fd, op, events, false),
        PollSetKind::Scheduler => erts_poll_control(
            SCHED_POLLSET.get().expect("scheduler pollset is disabled"),
            fd,
            op,
            events,
            false,
        ),
        PollSetKind::Fallback => erts_poll_control_flbk(fd, op, events),
    };
    if result & ERTS_POLL_EV_NVAL != 0 {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "ERTS poll control returned ERTS_POLL_EV_NVAL",
        ))
    } else {
        Ok(())
    }
}

/// Descriptor counts for `check_io_debug`.
pub struct DebugInfo {
    /// Number of selected descriptors.
    pub used_fds: usize,
    /// Number of selected driver directions.
    pub driver_selects: usize,
    /// Number of selected NIF directions.
    pub nif_selects: usize,
}

/// Snapshot the active descriptors and selection counts exposed by check_io_debug.
pub fn debug_info() -> DebugInfo {
    let states = &check_io().states;
    let mut info = DebugInfo {
        used_fds: 0,
        driver_selects: 0,
        nif_selects: 0,
    };
    states.with_all_states(|slots| {
        for state in slots {
            // Port of erts/emulator/sys/common/erl_check_io.c (doit_erts_check_io_debug), OTP-29.1.1:
            // internal wake registrations do not contribute to the used-fd counter.
            let (driver_dirs, nif_dirs) = select::selection_counts(&state.sel);
            #[cfg(test)]
            let nif_dirs = nif_dirs + state.watches.len();
            if driver_dirs + nif_dirs > 0 {
                info.used_fds += 1;
            }
            info.driver_selects += driver_dirs;
            info.nif_selects += nif_dirs;
        }
    });
    info
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;

    #[test]
    fn erl_poll_control_reports_invalid_fds_as_nval() {
        erts_init_check_io(true);
        assert_eq!(
            erts_poll_control(
                &check_io().pollsetv[0],
                -1,
                ErtsPollOp::Add,
                ERTS_POLL_EV_IN,
                true,
            ) & ERTS_POLL_EV_NVAL,
            ERTS_POLL_EV_NVAL
        );
    }

    #[test]
    fn check_io_rejects_descriptors_outside_the_table_before_selection() {
        erts_init_check_io(true);
        let fd = RawFd::try_from(erts_poll_max_fds()).unwrap();
        let result = lock_fd(fd).expect("check_io initialized");
        assert_eq!(result.err().unwrap().kind(), io::ErrorKind::InvalidInput);
    }
}
