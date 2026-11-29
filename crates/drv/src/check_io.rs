//! Shared descriptor readiness service.
//!
//! The descriptor-indexed state and one-shot scheduling follow
//! `erts/emulator/sys/common/erl_check_io.c` (OTP-29.1.1). `erl_poll` owns only
//! the epoll/kqueue syscall adapter; registrations are changed by their caller thread.

use crate::port_task::{
    erts_port_task_dec_outstanding_io_tasks, erts_port_task_inc_outstanding_io_tasks,
};
use crate::select::{self, SelSlot};
use arinsal_erts_process::erl_poll::{
    ERTS_POLL_EV_ERR, ERTS_POLL_EV_IN, ERTS_POLL_EV_NONE, ERTS_POLL_EV_NVAL, ERTS_POLL_EV_OUT,
    ErtsPollEvent, ErtsPollOp, ErtsPollSet, ErtsPollThread, PollThreadBuffers,
    erts_create_pollset_thread, erts_poll_control, erts_poll_control_flbk, erts_poll_init,
    erts_poll_init_flbk, erts_poll_max_fds, erts_poll_wait, erts_poll_wait_flbk, init_poll_threads,
};
use arinsal_erts_process::msacc::{erts_msacc_push_and_set_state, erts_msacc_set_state};
use arinsal_erts_process::{ErtsSchedulerData, MsaccState, with_head};
use arinsal_term::Term;
use arinsal_thr_progress::erts_thr_progress_active;
use std::io;
use std::os::fd::RawFd;
#[cfg(feature = "check-io-tests")]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

mod raw;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[cfg(feature = "check-io-tests")]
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
#[cfg(feature = "check-io-tests")]
/// A pending one-shot test registration.
pub struct Registration {
    fd: RawFd,
    id: usize,
}

#[cfg(feature = "check-io-tests")]
type OneShotCallback = Box<dyn FnOnce(RawFd, Ready) + Send>;

#[cfg(feature = "check-io-tests")]
struct Watch {
    id: usize,
    interests: InterestSet,
    callback: Option<OneShotCallback>,
}

pub(crate) struct FdState {
    #[cfg(feature = "check-io-tests")]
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
const ERTS_SYS_FD_INVALID: RawFd = -1;

impl Default for FdState {
    fn default() -> Self {
        Self {
            #[cfg(feature = "check-io-tests")]
            watches: Vec::new(),
            sel: None,
            main: SetState::default(),
            sched: SetState::default(),
            flags: 0,
            count: 0,
            last_select_pid: Term::NIL,
        }
    }
}

impl FdState {
    fn in_scheduler(&self) -> bool {
        self.flags & ERTS_EV_FLAG_SCHEDULER != 0
    }

    fn in_fallback(&self) -> bool {
        self.flags & ERTS_EV_FLAG_FALLBACK != 0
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
                                self.sched.events.readable = true;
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
    events: InterestSet,
    registered: bool,
}

/// Port of erts/emulator/sys/common/erl_check_io.c (erts_io_notify_port_task_executed):
/// a read descriptor re-enabled more than this many times moves to the scheduler pollset.
const SCHEDULER_MIGRATION_COUNT: u32 = 10;

type FdStateTable = raw::FdStateTable<FdState>;

/// Process-wide I/O state initialized before scheduler threads start.
// Port of the pollset globals in erts/emulator/sys/common/erl_check_io.c (erts_init_check_io).
struct CheckIoState {
    #[cfg(feature = "check-io-tests")]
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

// Port of erl_process.c (ErtsBlockPollThreadData), OTP-29.1.1.
struct PollThread {
    id: usize,
    blocked: Mutex<bool>,
    blocked_event: Condvar,
}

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
                #[cfg(feature = "check-io-tests")]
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
    let block_poll_thread_data: &'static [_] = Box::leak(
        (0..erts_no_poll_threads())
            .map(|id| PollThread {
                id,
                blocked: Mutex::new(false),
                blocked_event: Condvar::new(),
            })
            .collect(),
    );
    for thread_data in block_poll_thread_data {
        let id = thread_data.id;
        thread::Builder::new()
            .name(format!("erts_poll_{id}"))
            .spawn(move || poll_thread(thread_data))
            .expect("start ERTS poll thread");
    }
}

/// Add an asynchronous one-shot selection to the shared poll set.
#[cfg(feature = "check-io-tests")]
pub fn register(
    fd: RawFd,
    interests: InterestSet,
    ready: impl FnOnce(RawFd, Ready) + Send + 'static,
) -> io::Result<Registration> {
    register_watch(fd, interests, ready)
}

/// Run `f` on the `driver_select` state of `fd` under the descriptor lock, then bring the poll
/// set in line with the directions the drivers armed (`erts_io_control`). The result is the mask
/// of directions the poller rejected (`ERTS_POLL_EV_NVAL`).
pub(crate) fn with_sel<R>(
    fd: RawFd,
    input_task_executed: bool,
    f: impl FnOnce(&mut FdState, bool) -> R,
) -> io::Result<(R, i32)> {
    let Some(poller) = CHECK_IO.get() else {
        // A standalone driver has no runtime pollsets.
        let mut state = FdState::default();
        let outcome = f(&mut state, false);
        return Ok((outcome, select::rejected(&mut state.sel)));
    };
    // Port of erts/emulator/sys/common/erl_check_io.c:1007 (`driver_select`), OTP-29.1.1.
    let _msacc = erts_msacc_push_and_set_state(MsaccState::CheckIo);
    let mut state = poller.states.lock_slots(fd)?;
    // erl_poll.c:erts_poll_control queues a deletion only for the fallback pollset.
    let lazy_delete = state.in_fallback() && state.main.registered;
    let was_nif = select::has_nif_selection(&state.sel);
    let was_nif_read = was_nif && select::wanted(&state.sel).0;
    let outcome = f(&mut state, lazy_delete);
    let (read, write) = select::wanted(&state.sel);
    if was_nif && !select::has_nif_selection(&state.sel) {
        state.clear_nif_select();
        state.remove_scheduler_interest(fd);
    }
    if input_task_executed
        && read
        && select::is_driver_selection(&state.sel)
        && !state.in_scheduler()
        && !state.in_fallback()
        && erts_sched_poll_enabled()
    {
        // Port of erl_check_io.c:584-590 (erts_io_notify_port_task_executed): `count++ > 10`.
        let migrate = state.count > SCHEDULER_MIGRATION_COUNT;
        state.count += 1;
        if migrate {
            state.flags |= ERTS_EV_FLAG_SCHEDULER;
        }
    }
    if read || write {
        // Port of erts/emulator/sys/common/erl_poll.c (concurrent_update_pollset: ADD of fds
        // 0-2 returns NVAL, so they live in the fallback set), OTP-29.1.1.
        if fd <= 2 {
            state.flags |= ERTS_EV_FLAG_FALLBACK;
        }
    }
    // The scheduler pollset retains its active read interest after one-shot NIF delivery.
    // A cancellation of a still-selected read removes it (erl_check_io.c:1397-1414).
    let keep_nif_read = !was_nif_read || read;
    let mut result = sync_pollset(fd, &mut state, keep_nif_read);
    if result.is_err() && !state.in_fallback() {
        // Port of erl_poll.c (a kernel poller `ERTS_POLL_EV_NVAL` moves the descriptor to the
        // fallback set), OTP-29.1.1.
        state.flags |= ERTS_EV_FLAG_FALLBACK;
        state.main = SetState::default();
        result = sync_pollset(fd, &mut state, keep_nif_read);
    }
    if result.is_err() {
        let mask = select::rejected(&mut state.sel);
        let _ = sync_pollset(fd, &mut state, keep_nif_read);
        return Ok((outcome, mask));
    }
    Ok((outcome, 0))
}

#[cfg(feature = "check-io-tests")]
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
#[cfg(feature = "check-io-tests")]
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
    let id = thread_data.id;
    crate::erts_msacc_init_thread("poll", id, false);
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
            None,
            true,
            PollSetKind::Main,
        );
    }
}

/// Wait for readiness on `psi` and process the ready descriptors.
// Port of erts/emulator/sys/common/erl_check_io.c (erts_check_io), OTP-29.1.1.
pub fn erts_check_io(psi: &ErtsPollThread, timeout: Option<Duration>, needs_thread_progress: bool) {
    let _msacc = erts_msacc_push_and_set_state(MsaccState::CheckIo);
    let io = check_io();
    if psi.is_fallback() {
        for (fd, events) in erts_poll_wait_flbk(timeout) {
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
        timeout,
        needs_thread_progress,
        from,
    );
}

fn check_kernel_io(
    pollset: &ErtsPollSet,
    states: &FdStateTable,
    buffers: &mut PollThreadBuffers,
    timeout: Option<Duration>,
    needs_thread_progress: bool,
    from: PollSetKind,
) {
    let deadline = timeout
        .filter(|duration| !duration.is_zero())
        .and_then(|duration| std::time::Instant::now().checked_add(duration));
    let PollThreadBuffers { wait, events } = buffers;
    let mut remaining = timeout;
    loop {
        if needs_thread_progress {
            erts_thr_progress_active(false);
        }
        let result = erts_poll_wait(pollset, wait, remaining, events);
        if needs_thread_progress {
            erts_thr_progress_active(true);
        }
        match result {
            Ok(()) => break,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if let Some(end) = deadline {
                    remaining = Some(end.saturating_duration_since(std::time::Instant::now()));
                }
            }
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
                let reason = crate::errno_id(errno);
                crate::utils::send_error_to_logger_nogl(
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

fn check_event(states: &FdStateTable, fd: RawFd, event: ErtsPollEvent, from: PollSetKind) {
    let mut state = match states.lock_slots(fd) {
        Ok(state) => state,
        Err(_) => return,
    };
    // erl_check_io.c:erts_check_io, ERTS_EV_TYPE_STOP_NIF. The fallback thread has
    // returned from poll and can no longer use this fd before applying its queued deletion.
    if select::nif_stop_pending(&state.sel) {
        if from == PollSetKind::Fallback {
            let resource = select::finish_nif_stop(&mut state.sel).expect("pending NIF STOP");
            state.flags &= !ERTS_EV_FLAG_FALLBACK;
            drop(state);
            resource.stop(fd, false);
            resource.release();
        }
        return;
    }
    let mut seen = InterestSet {
        readable: event.events & ERTS_POLL_EV_IN != 0,
        writable: event.events & ERTS_POLL_EV_OUT != 0,
    };
    if from == PollSetKind::Main && state.in_scheduler() {
        // Port of erl_check_io.c (erts_check_io): "We are in a poll thread and the fd is
        // managed by a scheduler, we ignore the any IN events".
        seen.readable = false;
    }
    if from == PollSetKind::Scheduler
        && state.in_scheduler()
        && select::has_nif_selection(&state.sel)
        && (event.events & ERTS_POLL_EV_ERR != 0 || !select::wanted(&state.sel).0)
    {
        state.remove_scheduler_interest(fd);
    }
    // Port of erl_check_io.c (erts_check_io, ERTS_EV_TYPE_DRV_SEL / ERTS_EV_TYPE_NIF), OTP-29.1.1:
    // NVAL without IN, OUT or ERR calls no callback; the selection is reported and unmapped.
    if event.events & (ERTS_POLL_EV_IN | ERTS_POLL_EV_OUT | ERTS_POLL_EV_ERR) == 0
        && event.events & ERTS_POLL_EV_NVAL != 0
        && state.sel.is_some()
    {
        if select::has_nif_selection(&state.sel) {
            state.clear_nif_select();
            state.remove_scheduler_interest(fd);
        }
        select::bad_fd_in_pollset(&mut state.sel, fd);
        let _ = sync_pollset(fd, &mut state, false);
        return;
    }
    let poll_error = event.events & (ERTS_POLL_EV_ERR | ERTS_POLL_EV_NVAL) != 0;
    #[cfg(feature = "check-io-tests")]
    let mut callbacks = Vec::new();
    #[cfg(feature = "check-io-tests")]
    state.watches.retain_mut(|watch| {
        let fired = poll_error
            || (watch.interests.readable && seen.readable)
            || (watch.interests.writable && seen.writable);
        if fired {
            if let Some(callback) = watch.callback.take() {
                callbacks.push((
                    callback,
                    Ready {
                        readable: watch.interests.readable && (seen.readable || poll_error),
                        writable: watch.interests.writable && (seen.writable || poll_error),
                        closed: event.closed,
                        error: event.error || poll_error,
                    },
                ));
            }
            false
        } else {
            true
        }
    });
    let mut messages =
        select::poll_event(&mut state.sel, fd, seen.readable, seen.writable, poll_error);

    if sync_pollset(fd, &mut state, true).is_err() {
        // A failed re-arm is reported as NVAL by erts_check_io. Trigger every
        // remaining watch after removing the descriptor from the poll set.
        state.main = SetState::default();
        state.sched = SetState::default();
        let fired = select::poll_event(&mut state.sel, fd, true, true, true);
        for (message, fired) in messages.iter_mut().zip(fired) {
            if fired.is_some() {
                debug_assert!(message.is_none(), "a selected direction fires once");
                *message = fired;
            }
        }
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
        #[cfg(feature = "check-io-tests")]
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
    // Port of erl_check_io.c:2158-2165 (erts_check_io), OTP-29.1.1.
    if messages[0].is_some() && erts_sched_poll_enabled() {
        state.flags |= ERTS_EV_FLAG_NIF_SELECT;
        erts_port_task_inc_outstanding_io_tasks();
    }
    drop(state);
    #[cfg(feature = "check-io-tests")]
    for (callback, watch_ready) in callbacks {
        callback(fd, watch_ready);
    }
    for message in messages.into_iter().flatten() {
        message.deliver();
    }
}

fn sync_pollset(fd: RawFd, state: &mut FdState, keep_nif_read: bool) -> io::Result<()> {
    let (sel_read, sel_write) = select::wanted(&state.sel);
    let next = InterestSet {
        readable: sel_read,
        writable: sel_write,
    };
    let nif = select::has_nif_selection(&state.sel);
    let selected = sel_read || sel_write || nif;
    #[cfg(feature = "check-io-tests")]
    let next = union(watch_interests(&state.watches), next);
    #[cfg(feature = "check-io-tests")]
    let selected = selected || !state.watches.is_empty();
    // Port of erts/emulator/sys/common/erl_check_io.c (erts_io_control_wakeup): a descriptor
    // that migrated keeps only its output interest in the poll thread's set; its read
    // interest lives in the scheduler pollset.
    let main_want = InterestSet {
        readable: next.readable && !state.in_scheduler(),
        writable: next.writable,
    };
    let main_kind = if state.in_fallback() {
        PollSetKind::Fallback
    } else {
        PollSetKind::Main
    };
    let sched_want = InterestSet {
        readable: state.in_scheduler()
            && (next.readable || (keep_nif_read && nif && state.sched.events.readable)),
        writable: false,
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
    next: InterestSet,
    selected: bool,
    set: &mut SetState,
) -> io::Result<()> {
    if next == set.events {
        if !next.readable && !next.writable && set.registered && !selected {
            poll_control(kind, fd, ErtsPollOp::Del, ERTS_POLL_EV_NONE)?;
            set.registered = false;
        }
        return Ok(());
    }
    let flags = (if next.readable { ERTS_POLL_EV_IN } else { 0 })
        | (if next.writable { ERTS_POLL_EV_OUT } else { 0 });
    let op = if next.readable || next.writable {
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
    poll_control(kind, fd, op, flags)?;
    set.events = next;
    set.registered = op != ErtsPollOp::Del;
    Ok(())
}

#[cfg(feature = "check-io-tests")]
fn watch_interests(watches: &[Watch]) -> InterestSet {
    watches
        .iter()
        .fold(InterestSet::default(), |events, watch| {
            union(events, watch.interests)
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

#[cfg(feature = "check-io-tests")]
fn union(left: InterestSet, right: InterestSet) -> InterestSet {
    InterestSet {
        readable: left.readable || right.readable,
        writable: left.writable || right.writable,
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
            #[cfg(feature = "check-io-tests")]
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
        let result = with_sel::<()>(fd, false, |_, _| panic!("descriptor has no table slot"));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }
}
