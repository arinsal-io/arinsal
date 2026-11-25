//! Shared descriptor readiness service.
//!
//! The descriptor-indexed state and one-shot scheduling follow
//! `erts/emulator/sys/common/erl_check_io.c` (OTP-29.1.1). `erl_poll` owns only
//! the epoll/kqueue syscall adapter; registrations are changed by their caller thread.

use crate::erl_poll::{
    ERTS_POLL_EV_ERR, ERTS_POLL_EV_IN, ERTS_POLL_EV_NONE, ERTS_POLL_EV_NVAL, ERTS_POLL_EV_OUT,
    ErtsPollEvent, ErtsPollOp, ErtsPollSet, PollWaitBuffer, erts_poll_control,
    erts_poll_control_flbk, erts_poll_init, erts_poll_init_flbk, erts_poll_interrupt,
    erts_poll_max_fds, erts_poll_wait,
};
use std::io;
use std::os::fd::RawFd;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

mod raw;

const EVENT_CAPACITY: usize = 512;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[cfg(test)]
pub(crate) struct Ready {
    pub readable: bool,
    pub writable: bool,
    pub closed: bool,
    pub error: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct InterestSet {
    pub readable: bool,
    pub writable: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg(test)]
pub(crate) struct Registration {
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

#[derive(Default)]
struct FdState {
    #[cfg(test)]
    watches: Vec<Watch>,
    /// The `driver_select` / `enif_select` state of the descriptor (`ErtsDrvEventState`).
    sel: arinsal_drv::SelSlot,
    /// What the poll thread's set holds for this descriptor.
    main: SetState,
    /// What the scheduler pollset holds (the read interest once `scheduler` is set).
    sched: SetState,
    /// `ERTS_EV_FLAG_SCHEDULER`: the read interest has moved to the scheduler pollset.
    scheduler: bool,
    /// The descriptor lives in the `select(2)` fallback set (`ERTS_EV_FLAG_FALLBACK`).
    fallback: bool,
    /// `ErtsDrvEventState.count`: read interests registered, to decide the migration.
    count: u32,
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
    #[cfg(test)]
    next_registration: AtomicUsize,
    states: Arc<FdStateTable>,
    /// `pollsetv`, selected by hashing the descriptor.
    pollsetv: Vec<Arc<ErtsPollSet>>,
    /// `psiv`, the poll-thread records holding sets and result buffers.
    psiv: Vec<Arc<ErtsPollThread>>,
    /// `sched_pollset`, present only when scheduler polling is enabled.
    sched_pollset: Option<Arc<ErtsPollSet>>,
    /// Parsed from `+IOs` during initialization.
    scheduler_polling: bool,
}

/// Which pollset an event or control operation addresses.
// Port of erts/emulator/sys/common/erl_check_io.c (get_pollset, get_scheduler_pollset), OTP-29.1.1.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PollSetKind {
    Main,
    Scheduler,
    Fallback,
}

/// Per-thread wait state corresponding to `ErtsPollThread`.
// Port of `ErtsPollThread` in erts/emulator/sys/common/erl_check_io.c, OTP-29.1.1.
struct ErtsPollThread {
    pollset: Arc<ErtsPollSet>,
    buffers: Mutex<Option<PollThreadBuffers>>,
}

impl ErtsPollThread {
    /// Interrupt or reset the pollset's wake state.
    // Port of erts/emulator/sys/common/erl_check_io.c (erts_check_io_interrupt), OTP-29.1.1.
    fn erts_check_io_interrupt(&self, set: bool) {
        let _ = erts_poll_interrupt(&self.pollset, set);
    }
}

// Port of erl_process.c (ErtsBlockPollThreadData), OTP-29.1.1.
struct PollThread {
    id: usize,
    blocked: Mutex<bool>,
    blocked_event: Condvar,
}

// Port of erl_process.c:3304-3335 (pt_wake, pt_prep_wait, pt_wait, pt_fin_wait), OTP-29.1.1.
impl arinsal_sched::ManagedThreadCallbacks for PollThread {
    fn wakeup(&self) {
        let mut blocked = self.blocked.lock().unwrap();
        *blocked = false;
        self.blocked_event.notify_one();
    }

    fn prepare_wait(&self) {
        *self.blocked.lock().unwrap() = true;
    }

    fn wait(&self) {
        let mut blocked = self.blocked.lock().unwrap();
        while *blocked {
            blocked = self.blocked_event.wait(blocked).unwrap();
        }
    }

    fn finalize_wait(&self) {}
}

// Port of `ErtsPollThread.pollres` in erts/emulator/sys/common/erl_check_io.c (erts_init_check_io).
struct PollThreadBuffers {
    wait: PollWaitBuffer,
    events: Vec<ErtsPollEvent>,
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

fn check_io() -> &'static CheckIoState {
    CHECK_IO
        .get()
        .expect("erts_init_check_io must run before I/O operations")
}

/// The fallback pollset as the standard aux thread's `ssi->psi`.
struct FlbkPollHook;

impl arinsal_sched::SchedPoll for FlbkPollHook {
    // Port of erts/emulator/sys/common/erl_check_io.c (erts_check_io on the fallback pollset
    // thread data `erts_create_pollset_thread(-2, tpd)`), OTP-29.1.1: ready descriptors go
    // through the same event handling as the other pollsets.
    fn poll(&self, timeout: Option<Duration>) {
        // ERTS_MSACC_PUSH_AND_SET_STATE(CHECK_IO) of erts_check_io; erts_poll_wait_flbk
        // switches to sleep while it waits.
        let _msacc =
            arinsal_sched::erts_msacc_push_and_set_state(arinsal_sched::MsaccState::CheckIo);
        let ready = crate::erl_poll::erts_poll_wait_flbk(timeout);
        let poller = check_io();
        for (fd, events) in ready {
            let event = ErtsPollEvent {
                fd: Some(fd),
                events,
                #[cfg(test)]
                closed: false,
                #[cfg(test)]
                error: false,
            };
            check_event(&poller.states, fd, event, PollSetKind::Fallback);
        }
    }

    // Port of erts/emulator/sys/common/erl_check_io.c (erts_check_io_interrupt), OTP-29.1.1.
    fn interrupt(&self, set: bool) {
        crate::erl_poll::erts_poll_interrupt_flbk(set);
    }
}

/// `+IOs`: schedulers poll the descriptors that are re-enabled often (the default).
// Port of erts/emulator/sys/common/erl_check_io.c (erts_sched_poll_enabled), OTP-29.1.1.
pub(crate) fn sched_poll_enabled() -> bool {
    check_io().scheduler_polling
}

/// Number of dedicated I/O threads counted by `erts_thr_progress_init`.
// Port of erl_check_io.c (erts_init_check_io: erts_no_poll_threads), OTP-29.1.1.
pub(crate) fn erts_no_poll_threads() -> usize {
    check_io().pollsetv.len()
}

/// Create the pollsets before scheduler threads start.
// Port of erts/emulator/sys/common/erl_check_io.c (erts_init_check_io), OTP-29.1.1.
pub(crate) fn erts_init_check_io() {
    let scheduler_polling = arinsal_args::active_emulator_flags()
        .scheduler_polling
        .unwrap_or(true);
    erts_poll_init_flbk();

    let (main, main_wait) = erts_poll_init(0).expect("create ERTS poll set");
    let main = Arc::new(main);
    let pollsetv = vec![Arc::clone(&main)];
    let mut psiv = vec![Arc::new(ErtsPollThread {
        pollset: Arc::clone(&main),
        buffers: Mutex::new(Some(PollThreadBuffers {
            wait: main_wait,
            events: Vec::with_capacity(EVENT_CAPACITY),
        })),
    })];
    let sched_pollset = if scheduler_polling {
        let (sched, wait) = erts_poll_init(-1).expect("create scheduler poll set");
        let sched = Arc::new(sched);
        psiv.push(Arc::new(ErtsPollThread {
            pollset: Arc::clone(&sched),
            buffers: Mutex::new(Some(PollThreadBuffers {
                wait,
                events: Vec::with_capacity(EVENT_CAPACITY),
            })),
        }));
        Some(sched)
    } else {
        None
    };
    assert!(
        CHECK_IO
            .set(CheckIoState {
                #[cfg(test)]
                next_registration: AtomicUsize::new(1),
                states: Arc::new(FdStateTable::default()),
                pollsetv,
                psiv,
                sched_pollset,
                scheduler_polling,
            })
            .is_ok(),
        "erts_init_check_io called twice"
    );

    let poller = check_io();
    arinsal_sched::set_aux_poll(Box::new(FlbkPollHook));
    if let Some(sched_psi) = poller.psiv.get(1) {
        arinsal_sched::set_sched_poll(
            Box::new(SchedPollHook {
                psi: Arc::clone(sched_psi),
                states: Arc::clone(&poller.states),
            }),
            arinsal_drv::port_task::erts_port_task_outstanding_io_tasks(),
        );
    }
}

// Port of erts/emulator/beam/erl_process.c (erts_start_schedulers), OTP-29.1.1.
pub(crate) fn erts_start_poll_threads() {
    for id in 0..erts_no_poll_threads() {
        let thread_data = Arc::new(PollThread {
            id,
            blocked: Mutex::new(false),
            blocked_event: Condvar::new(),
        });
        thread::Builder::new()
            .name(format!("erts_poll_{id}"))
            .spawn(move || poll_thread(thread_data))
            .expect("start ERTS poll thread");
    }
}

struct SchedPollHook {
    psi: Arc<ErtsPollThread>,
    states: Arc<FdStateTable>,
}

impl arinsal_sched::SchedPoll for SchedPollHook {
    // Port of erts/emulator/sys/common/erl_check_io.c (erts_check_io on the scheduler pollset),
    // OTP-29.1.1.
    fn poll(&self, timeout: Option<Duration>) {
        let mut buffers = self.psi.buffers.lock().unwrap();
        erts_check_io(
            &self.psi.pollset,
            &self.states,
            buffers.as_mut().expect("scheduler poll buffers"),
            timeout,
            false,
            PollSetKind::Scheduler,
        );
    }

    // Port of erts/emulator/sys/common/erl_check_io.c (erts_check_io_interrupt), OTP-29.1.1.
    fn interrupt(&self, set: bool) {
        self.psi.erts_check_io_interrupt(set);
    }
}

/// Add an asynchronous one-shot selection to the shared poll set.
#[cfg(test)]
pub(crate) fn register(
    fd: RawFd,
    interests: InterestSet,
    ready: impl FnOnce(RawFd, Ready) + Send + 'static,
) -> io::Result<Registration> {
    register_watch(fd, interests, ready)
}

/// Run `f` on the `driver_select` state of `fd` under the descriptor lock, then bring the poll
/// set in line with the directions the drivers armed (`erts_io_control`). The result is the mask
/// of directions the poller rejected (`ERTS_POLL_EV_NVAL`).
pub(crate) fn with_sel(
    fd: RawFd,
    f: &mut dyn FnMut(&mut arinsal_drv::SelSlot, bool),
) -> io::Result<i32> {
    update_selection(fd, f, false)
}

/// Re-arm a ready input task at `erts_io_notify_port_task_executed`.
pub(crate) fn input_task_executed(
    fd: RawFd,
    f: &mut dyn FnMut(&mut arinsal_drv::SelSlot, bool),
) -> io::Result<i32> {
    update_selection(fd, f, true)
}

fn update_selection(
    fd: RawFd,
    f: &mut dyn FnMut(&mut arinsal_drv::SelSlot, bool),
    input_task_executed: bool,
) -> io::Result<i32> {
    // Port of erts/emulator/sys/common/erl_check_io.c:1007 (`driver_select`), OTP-29.1.1.
    let _msacc = arinsal_sched::erts_msacc_push_and_set_state(arinsal_sched::MsaccState::CheckIo);
    let poller = check_io();
    let mut state = poller.states.lock_slots(fd)?;
    // erl_poll.c:erts_poll_control queues a deletion only for the fallback pollset.
    let lazy_delete = state.fallback && state.main.registered;
    f(&mut state.sel, lazy_delete);
    let (read, write) = arinsal_drv::wanted(&state.sel);
    if input_task_executed
        && read
        && arinsal_drv::is_driver_selection(&state.sel)
        && !state.scheduler
        && !state.fallback
        && poller.sched_pollset.is_some()
    {
        // Port of erl_check_io.c:584-590 (erts_io_notify_port_task_executed): `count++ > 10`.
        let migrate = state.count > SCHEDULER_MIGRATION_COUNT;
        state.count += 1;
        if migrate {
            state.scheduler = true;
        }
    }
    if read || write {
        // Port of erts/emulator/sys/common/erl_poll.c (concurrent_update_pollset: ADD of fds
        // 0-2 returns NVAL, so they live in the fallback set), OTP-29.1.1.
        if fd <= 2 {
            state.fallback = true;
        }
    }
    let mut result = sync_pollset(fd, &mut state);
    if result.is_err() && !state.fallback {
        // Port of erl_poll.c (a kernel poller `ERTS_POLL_EV_NVAL` moves the descriptor to the
        // fallback set), OTP-29.1.1.
        state.fallback = true;
        state.main = SetState::default();
        result = sync_pollset(fd, &mut state);
    }
    if result.is_err() {
        let mask = arinsal_drv::rejected(&mut state.sel);
        let _ = sync_pollset(fd, &mut state);
        return Ok(mask);
    }
    Ok(0)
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
        state.fallback = true;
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
    let mut result = sync_pollset(fd, &mut state);
    if result.is_err() && !state.fallback {
        // Port of erl_poll.c (a kernel poller `ERTS_POLL_EV_NVAL` moves the descriptor to the
        // fallback set), OTP-29.1.1.
        state.fallback = true;
        state.main = SetState::default();
        result = sync_pollset(fd, &mut state);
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
pub(crate) fn deregister(registration: Registration) {
    let poller = check_io();
    let Ok(mut state) = poller.states.lock_slots(registration.fd) else {
        return;
    };
    state.watches.retain(|watch| watch.id != registration.id);
    let _ = sync_pollset(registration.fd, &mut state);
}

// Port of erl_process.c (poll_thread), OTP-29.1.1.
fn poll_thread(thread_data: Arc<PollThread>) {
    let id = thread_data.id;
    arinsal_sched::erts_msacc_init_thread("poll", id, false);
    arinsal_sched::erts_thr_progress_register_managed_thread(true, thread_data);
    // erl_check_io.c:erts_create_pollset_thread. Each dedicated thread owns its result array.
    let poller = check_io();
    let psi = &poller.psiv[id];
    let mut buffers = psi
        .buffers
        .lock()
        .unwrap()
        .take()
        .expect("poll result array");
    arinsal_sched::erts_msacc_set_state(arinsal_sched::MsaccState::Other);
    loop {
        psi.erts_check_io_interrupt(false);
        erts_check_io(
            &psi.pollset,
            &poller.states,
            &mut buffers,
            None,
            true,
            PollSetKind::Main,
        );
    }
}

// Port of erts/emulator/sys/common/erl_check_io.c (erts_check_io), OTP-29.1.1.
fn erts_check_io(
    pollset: &ErtsPollSet,
    states: &FdStateTable,
    buffers: &mut PollThreadBuffers,
    timeout: Option<Duration>,
    needs_thread_progress: bool,
    from: PollSetKind,
) {
    let _msacc = arinsal_sched::erts_msacc_push_and_set_state(arinsal_sched::MsaccState::CheckIo);
    let deadline = timeout
        .filter(|duration| !duration.is_zero())
        .and_then(|duration| std::time::Instant::now().checked_add(duration));
    let PollThreadBuffers { wait, events } = buffers;
    let mut remaining = timeout;
    loop {
        if needs_thread_progress {
            arinsal_sched::erts_thr_progress_active(false);
        }
        let result = erts_poll_wait(pollset, wait, remaining, events);
        if needs_thread_progress {
            arinsal_sched::erts_thr_progress_active(true);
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
                let runtime = crate::erl_init::erts_runtime().expect("initialized runtime");
                let reason = arinsal_drv::errno_id(errno);
                crate::utils::send_error_to_logger_nogl(
                    runtime,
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
    if arinsal_drv::nif_stop_pending(&state.sel) {
        if from == PollSetKind::Fallback {
            let resource = arinsal_drv::finish_nif_stop(&mut state.sel).expect("pending NIF STOP");
            state.fallback = false;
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
    if from == PollSetKind::Main && state.scheduler {
        // Port of erl_check_io.c (erts_check_io): "We are in a poll thread and the fd is
        // managed by a scheduler, we ignore the any IN events".
        seen.readable = false;
    }
    // Port of erl_check_io.c (erts_check_io, ERTS_EV_TYPE_DRV_SEL / ERTS_EV_TYPE_NIF), OTP-29.1.1:
    // NVAL without IN, OUT or ERR calls no callback; the selection is reported and unmapped.
    if event.events & (ERTS_POLL_EV_IN | ERTS_POLL_EV_OUT | ERTS_POLL_EV_ERR) == 0
        && event.events & ERTS_POLL_EV_NVAL != 0
        && state.sel.is_some()
    {
        arinsal_drv::bad_fd_in_pollset(&mut state.sel, fd);
        let _ = sync_pollset(fd, &mut state);
        return;
    }
    let poll_error = event.events & (ERTS_POLL_EV_ERR | ERTS_POLL_EV_NVAL) != 0;
    #[cfg(test)]
    let mut callbacks = Vec::new();
    #[cfg(test)]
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
    let mut actions =
        arinsal_drv::poll_event(&mut state.sel, fd, seen.readable, seen.writable, poll_error);

    if sync_pollset(fd, &mut state).is_err() {
        // A failed re-arm is reported as NVAL by erts_check_io. Trigger every
        // remaining watch after removing the descriptor from the poll set.
        state.main = SetState::default();
        state.sched = SetState::default();
        actions.extend(arinsal_drv::poll_event(
            &mut state.sel,
            fd,
            true,
            true,
            true,
        ));
        let poller = check_io();
        let _ = erts_poll_control(
            poller.get_pollset(fd),
            fd,
            ErtsPollOp::Del,
            ERTS_POLL_EV_NONE,
            false,
        );
        if let Some(sched_pollset) = &poller.sched_pollset {
            let _ = erts_poll_control(sched_pollset, fd, ErtsPollOp::Del, ERTS_POLL_EV_NONE, false);
        }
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
    drop(state);
    #[cfg(test)]
    for (callback, watch_ready) in callbacks {
        callback(fd, watch_ready);
    }
    for action in actions {
        action();
    }
}

fn sync_pollset(fd: RawFd, state: &mut FdState) -> io::Result<()> {
    let (sel_read, sel_write) = arinsal_drv::wanted(&state.sel);
    let next = InterestSet {
        readable: sel_read,
        writable: sel_write,
    };
    let selected = sel_read || sel_write || arinsal_drv::has_nif_selection(&state.sel);
    #[cfg(test)]
    let next = union(watch_interests(&state.watches), next);
    #[cfg(test)]
    let selected = selected || !state.watches.is_empty();
    // Port of erts/emulator/sys/common/erl_check_io.c (erts_io_control_wakeup): a descriptor
    // that migrated keeps only its output interest in the poll thread's set; its read
    // interest lives in the scheduler pollset.
    let main_want = InterestSet {
        readable: next.readable && !state.scheduler,
        writable: next.writable,
    };
    let main_kind = if state.fallback {
        PollSetKind::Fallback
    } else {
        PollSetKind::Main
    };
    let sched_want = InterestSet {
        readable: next.readable && state.scheduler,
        writable: false,
    };
    if state.scheduler {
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
    if !selected && !state.main.registered && fd > 2 && !arinsal_drv::nif_stop_pending(&state.sel) {
        state.fallback = false;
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

#[cfg(test)]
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
            poller
                .sched_pollset
                .as_ref()
                .expect("scheduler pollset is disabled"),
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

#[cfg(test)]
fn union(left: InterestSet, right: InterestSet) -> InterestSet {
    InterestSet {
        readable: left.readable || right.readable,
        writable: left.writable || right.writable,
    }
}

pub(crate) struct DebugInfo {
    pub used_fds: usize,
    pub driver_selects: usize,
    pub nif_selects: usize,
}

/// Snapshot the active descriptors and selection counts exposed by check_io_debug.
pub(crate) fn debug_info() -> DebugInfo {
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
            let (driver_dirs, nif_dirs) = arinsal_drv::selection_counts(&state.sel);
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
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;

    #[test]
    fn erl_poll_control_reports_invalid_fds_as_nval() {
        let _node = crate::boot::test_node();
        assert_ne!(
            erts_poll_control(
                &check_io().pollsetv[0],
                -1,
                ErtsPollOp::Add,
                ERTS_POLL_EV_IN,
                true,
            ) & ERTS_POLL_EV_NVAL,
            0
        );
    }

    #[test]
    fn check_io_rejects_descriptors_outside_the_table_before_selection() {
        let _node = crate::boot::test_node();
        let fd = RawFd::try_from(erts_poll_max_fds()).unwrap();
        let result = super::with_sel(fd, &mut |_, _| panic!("descriptor has no table slot"));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn fallback_nif_stop_calls_back_before_releasing_the_selection() {
        use arinsal_drv::NifSelectResource;

        struct Resource {
            count: AtomicUsize,
            events: mpsc::Sender<(bool, usize)>,
        }

        impl NifSelectResource for Resource {
            fn id(&self) -> usize {
                std::ptr::from_ref(self) as usize
            }

            fn type_name(&self) -> String {
                "check_io_test:fallback".into()
            }

            fn keep(&self) {
                self.count.fetch_add(1, Ordering::Relaxed);
            }

            fn release(&self) {
                let count = self.count.fetch_sub(1, Ordering::Relaxed) - 1;
                self.events.send((false, count)).unwrap();
            }

            fn stop(&self, _fd: i32, direct: bool) {
                self.events
                    .send((direct, self.count.load(Ordering::Relaxed)))
                    .unwrap();
            }

            fn log_error(&self, text: &str) {
                panic!("unexpected select error: {text}");
            }
        }

        let _node = crate::boot::test_node();
        // epoll rejects regular files and check-I/O adds the fd to the fallback set.
        let file = std::fs::File::open("/dev/null").unwrap();
        let fd = file.as_raw_fd();
        let (events, received) = mpsc::channel();
        let resource: Arc<dyn NifSelectResource> = Arc::new(Resource {
            count: AtomicUsize::new(0),
            events,
        });
        similar_asserts::assert_eq!(
            arinsal_drv::nif_select(Arc::clone(&resource), fd, 1, [None, None]),
            0
        );
        similar_asserts::assert_eq!(
            arinsal_drv::nif_select(resource, fd, 1 << 2, [None, None]) & 3,
            2
        );
        similar_asserts::assert_eq!(
            received.recv_timeout(Duration::from_secs(5)).unwrap(),
            (false, 1)
        );
        similar_asserts::assert_eq!(
            received.recv_timeout(Duration::from_secs(5)).unwrap(),
            (false, 0)
        );
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn check_io_deselect_suppresses_delivery() {
        let _node = crate::boot::test_node();
        let used_fds = debug_info().used_fds;
        let (reader, mut writer) = UnixStream::pair().unwrap();
        let (tx, rx) = mpsc::channel();
        let registration = register(
            reader.as_raw_fd(),
            InterestSet {
                readable: true,
                writable: false,
            },
            move |_, event| {
                let _ = tx.send(event);
            },
        )
        .unwrap();
        deregister(registration);
        writer.write_all(b"x").unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(30)).is_err());
        assert_eq!(debug_info().used_fds, used_fds);
    }

    #[test]
    fn check_io_stop_is_delivered_once() {
        let _node = crate::boot::test_node();
        let (reader, writer) = UnixStream::pair().unwrap();
        let (tx, rx) = mpsc::channel();
        let _registration = register(
            reader.as_raw_fd(),
            InterestSet {
                readable: true,
                writable: false,
            },
            move |_, event| {
                let _ = tx.send(event);
            },
        )
        .unwrap();
        drop(writer);
        let event = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(event.readable || event.closed || event.error);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn check_io_deregister_after_ready_is_idempotent() {
        let _node = crate::boot::test_node();
        let used_fds = debug_info().used_fds;
        let (reader, mut writer) = UnixStream::pair().unwrap();
        writer.write_all(b"x").unwrap();
        let (tx, rx) = mpsc::channel();
        let registration = register(
            reader.as_raw_fd(),
            InterestSet {
                readable: true,
                writable: false,
            },
            move |_, event| {
                let _ = tx.send(event);
            },
        )
        .unwrap();
        assert!(rx.recv_timeout(Duration::from_secs(2)).unwrap().readable);
        deregister(registration);
        assert_eq!(debug_info().used_fds, used_fds);
    }

    #[test]
    fn check_io_read_and_write_share_one_socket_registration() {
        let _node = crate::boot::test_node();
        let used_fds = debug_info().used_fds;
        let (reader, mut writer) = UnixStream::pair().unwrap();
        let (read_tx, read_rx) = mpsc::channel();
        let (write_tx, write_rx) = mpsc::channel();
        let fd = reader.as_raw_fd();
        let read_registration = register(
            fd,
            InterestSet {
                readable: true,
                writable: false,
            },
            move |_, ready| {
                let _ = read_tx.send(ready.readable);
            },
        )
        .unwrap();
        let write_registration = register(
            fd,
            InterestSet {
                readable: false,
                writable: true,
            },
            move |_, ready| {
                let _ = write_tx.send(ready.writable);
            },
        )
        .unwrap();
        assert!(write_rx.recv_timeout(Duration::from_secs(2)).unwrap());
        writer.write_all(b"x").unwrap();
        assert!(read_rx.recv_timeout(Duration::from_secs(2)).unwrap());
        deregister(read_registration);
        deregister(write_registration);
        assert_eq!(debug_info().used_fds, used_fds);
    }

    #[test]
    fn check_io_one_shot_callback_runs_after_poll_set_update() {
        let _node = crate::boot::test_node();
        let (reader, mut writer) = UnixStream::pair().unwrap();
        writer.write_all(b"x").unwrap();
        let fd = reader.as_raw_fd();
        let readable = InterestSet {
            readable: true,
            writable: false,
        };
        let (tx, rx) = mpsc::channel();
        let _registration = register(fd, readable, move |_, _| {
            let tx = tx.clone();
            let _ = tx.send(());
        })
        .unwrap();
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok());
    }
}
