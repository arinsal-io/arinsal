//! Shared descriptor readiness service.
//!
//! The descriptor-indexed state and one-shot scheduling follow
//! `erts/emulator/sys/common/erl_check_io.c` (OTP-29.1.1). `erl_poll` owns only
//! the epoll/kqueue syscall adapter; registrations are changed by their caller thread.

use crate::drv::port_task::erts_port_task_dec_outstanding_io_tasks;
use crate::drv::select::{self, SelSlot};
use crate::{ErtsSchedulerData, erts_get_scheduler_data};
use arinsal_alloc::ethread::{ErtsTid, EthrThrOpts, ethr_thr_create};
use arinsal_erts_process::MsaccState;
#[cfg(test)]
use arinsal_erts_process::erl_poll::ERTS_POLL_EV_OUT;
use arinsal_erts_process::erl_poll::{
    ERTS_POLL_EV_ERR, ERTS_POLL_EV_IN, ERTS_POLL_EV_NONE, ERTS_POLL_EV_NVAL, ERTS_POLL_INF_TIMEOUT,
    ErtsPollEvent, ErtsPollOp, ErtsPollSet, ErtsPollThread, PollThreadBuffers,
    erts_create_pollset_thread, erts_poll_control, erts_poll_control_flbk,
    erts_poll_create_pollset, erts_poll_info, erts_poll_info_flbk, erts_poll_init,
    erts_poll_init_flbk, erts_poll_max_fds, erts_poll_wait, erts_poll_wait_flbk, init_poll_threads,
};
use arinsal_erts_process::msacc::{erts_msacc_push_and_set_state, erts_msacc_set_state};
use arinsal_term::Term;
use arinsal_thr_progress::erts_thr_progress_active;
use std::io;
use std::os::fd::RawFd;
use std::ptr;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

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
    #[cfg(test)]
    watch_registered: bool,
    /// The `driver_select` / `enif_select` state of the descriptor (`ErtsDrvEventState`).
    pub(crate) sel: SelSlot,
    /// `EventStateFlags` (`erl_check_io.c:84-105`).
    pub(crate) flags: u8,
    /// `ErtsDrvEventState.count`: read interests registered, to decide the migration.
    pub(crate) count: u32,
    /// `ErtsDrvEventState.last_select_pid`.
    pub(crate) last_select_pid: Term,
}

// Port of erts/emulator/sys/common/erl_check_io.c:84-105 (EventStateFlags), OTP-29.1.1.
pub(crate) const ERTS_EV_FLAG_USED: u8 = 0x01;
pub(crate) const ERTS_EV_FLAG_SCHEDULER: u8 = 0x02;
pub(crate) const ERTS_EV_FLAG_IN_SCHEDULER: u8 = 0x04;
pub(crate) const ERTS_EV_FLAG_NIF_SELECT: u8 = 0x08;
pub(crate) const ERTS_EV_FLAG_FALLBACK: u8 = 0x10;
pub(crate) const ERTS_EV_FLAG_WANT_ERROR: u8 = 0x20;
const ERTS_SYS_FD_INVALID: RawFd = -1;

#[cfg(not(test))]
const _: () = assert!(std::mem::size_of::<FdState>() == 64);

impl Default for FdState {
    fn default() -> Self {
        Self {
            #[cfg(test)]
            watches: Vec::new(),
            #[cfg(test)]
            watch_registered: false,
            sel: SelSlot::default(),
            flags: 0,
            count: 0,
            last_select_pid: Term::NIL,
        }
    }
}

impl FdState {
    #[inline]
    pub(crate) fn is_used(&self) -> bool {
        self.flags & ERTS_EV_FLAG_USED != 0
    }

    #[inline]
    pub(crate) fn set_used(&mut self) {
        self.flags |= ERTS_EV_FLAG_USED;
    }

    #[inline]
    pub(crate) fn in_scheduler(&self) -> bool {
        self.flags & ERTS_EV_FLAG_SCHEDULER != 0
    }

    #[inline]
    pub(crate) fn is_in_scheduler(&self) -> bool {
        self.flags & ERTS_EV_FLAG_IN_SCHEDULER != 0
    }

    #[inline]
    pub(crate) fn in_fallback(&self) -> bool {
        self.flags & ERTS_EV_FLAG_FALLBACK != 0
    }

    #[inline]
    pub(crate) fn wants_error(&self) -> bool {
        self.flags & ERTS_EV_FLAG_WANT_ERROR != 0
    }

    #[inline]
    pub(crate) fn set_want_error(&mut self) {
        self.flags |= ERTS_EV_FLAG_WANT_ERROR;
    }

    #[inline]
    pub(crate) fn clear_want_error(&mut self) {
        self.flags &= !ERTS_EV_FLAG_WANT_ERROR;
    }

    #[inline]
    pub(crate) fn clear_fallback_if_unwatched(&mut self) {
        #[cfg(test)]
        if !self.watches.is_empty() {
            return;
        }
        self.flags &= !ERTS_EV_FLAG_FALLBACK;
    }

    // Port of erts/emulator/sys/common/erl_check_io.c:952 (check_fd_cleanup), OTP-29.1.1.
    pub(crate) fn check_fd_cleanup(&mut self) -> select::CleanupData {
        let (cleanup, empty) = self.sel.check_fd_cleanup();
        #[cfg(test)]
        let empty = empty && self.watches.is_empty();
        if empty {
            self.flags = 0;
        }
        cleanup
    }

    // Port of erl_check_io.c:582-591 (erts_io_notify_port_task_executed): `count++ > 10`.
    // Returns `Some(new_events)` when the descriptor moved to the scheduler pollset.
    pub(crate) fn maybe_migrate_driver_input(&mut self, fd: RawFd) -> Option<u32> {
        if erts_sched_poll_enabled() && !self.in_fallback() {
            let migrate = self.count > SCHEDULER_MIGRATION_COUNT;
            self.count += 1;
            if migrate {
                let mut wake_poller = false;
                let new_events = erts_poll_control(
                    SCHED_POLLSET.get().expect("scheduler pollset is disabled"),
                    fd,
                    ErtsPollOp::Add,
                    ERTS_POLL_EV_IN,
                    &mut wake_poller,
                );
                self.flags |= ERTS_EV_FLAG_SCHEDULER | ERTS_EV_FLAG_IN_SCHEDULER;
                return Some(new_events);
            }
        }
        None
    }

    // Port of erl_check_io.c:782 (erts_io_clear_nif_select with a locked state), OTP-29.1.1.
    pub(crate) fn clear_nif_select(&mut self) {
        if self.flags & ERTS_EV_FLAG_NIF_SELECT != 0 {
            self.flags &= !ERTS_EV_FLAG_NIF_SELECT;
            erts_port_task_dec_outstanding_io_tasks();
        }
    }

    // Port of erts/emulator/sys/common/erl_check_io.c:1354-1391 (enif_select_x), OTP-29.1.1.
    // Returns `Some(new_events)` when the descriptor moved to the scheduler pollset.
    pub(crate) fn nif_read_reselect(&mut self, fd: RawFd, recipient: Term) -> Option<u32> {
        let mut migrated = None;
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
                    let mut wake_poller = false;
                    let new_events = erts_poll_control(
                        SCHED_POLLSET.get().expect("scheduler pollset is disabled"),
                        fd,
                        ErtsPollOp::Add,
                        ERTS_POLL_EV_IN,
                        &mut wake_poller,
                    );
                    self.flags |= ERTS_EV_FLAG_SCHEDULER | ERTS_EV_FLAG_IN_SCHEDULER;
                    migrated = Some(new_events);
                }
            }
        }
        self.clear_nif_select();
        erts_get_scheduler_data(|esdp| {
            for slot in &esdp.nif_select_fds {
                if slot.get() == fd {
                    slot.set(ERTS_SYS_FD_INVALID);
                }
            }
        });
        migrated
    }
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
    /// `pollsetv`: `erts_no_pollsets` pollsets, selected by hashing the descriptor.
    pollsetv: Box<[Arc<ErtsPollSet>]>,
    /// `erts_no_poll_threads`.
    no_poll_threads: usize,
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
    // Port of erts/emulator/sys/common/erl_check_io.c (get_pollset_id), OTP-29.1.1.
    fn get_pollset_id(&self, fd: RawFd) -> usize {
        (fd_hash(fd) % self.pollsetv.len() as i32) as usize
    }

    // Port of erts/emulator/sys/common/erl_check_io.c (get_pollset), OTP-29.1.1.
    fn get_pollset(&self, fd: RawFd) -> &ErtsPollSet {
        &self.pollsetv[self.get_pollset_id(fd)]
    }
}

// Port of erts/emulator/sys/common/erl_check_io.c (fd_hash), OTP-29.1.1.
#[inline]
fn fd_hash(fd: RawFd) -> i32 {
    let mut hash = fd;
    hash ^= hash >> 9;
    hash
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
        let recorded = erts_get_scheduler_data(|esdp| {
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
    check_io().no_poll_threads
}

/// `get_arg` of erl_check_io.c: the value glued to the switch, else the next argument; both
/// are marked handled.
// Port of erts/emulator/sys/common/erl_check_io.c (get_arg), OTP-29.1.1.
fn get_arg<'a>(rest: &'a str, argv: &'a [String], handled: &mut [bool], ip: &mut usize) -> &'a str {
    let mut i = *ip;
    let mut value = rest;
    if rest.is_empty() {
        if i + 1 >= argv.len() {
            arinsal_alloc::usage::erts_fprintf_stderr_line("too few arguments");
            arinsal_alloc::usage::erts_usage();
        }
        handled[i] = true;
        i += 1;
        value = &argv[i];
    }
    handled[i] = true;
    *ip = i;
    value
}

/// What `parse_args` sets: `use_sched_poll`, `erts_no_pollsets` and `erts_no_poll_threads`.
struct CheckIoArgs {
    use_sched_poll: bool,
    no_pollsets: usize,
    no_poll_threads: usize,
}

/// `parse_args(argc, argv, concurrent_waiters, &use_sched_poll)`: the `-IO` and `-K` switches,
/// removed from `argv`.
// Port of erts/emulator/sys/common/erl_check_io.c:2412 (parse_args), OTP-29.1.1.
fn parse_args(argv: &mut Vec<String>, concurrent_waiters: bool) -> CheckIoArgs {
    use crate::erl_init::c_scan::sscanf_d;
    const ERTS_MAX_NO_OF_POLL_THREADS: i32 = 1024;
    let usage = |text: String| -> ! {
        arinsal_alloc::usage::erts_fprintf_stderr_line(&text);
        arinsal_alloc::usage::erts_usage()
    };
    let mut use_sched_poll = true;
    let (mut no_pollsets, mut no_poll_threads) = (0, 0);
    let (mut no_pollsets_percentage, mut no_poll_threads_percentage) = (0, 0);
    let mut handled = vec![false; argv.len()];
    let mut i = 0;
    while i < argv.len() {
        let arg = argv[i].as_str();
        if let Some(rest) = arg.strip_prefix('-') {
            if rest == "-" || rest.starts_with("--") {
                break;
            }
            if let Some(io) = rest.strip_prefix("I") {
                if let Some(value) = io.strip_prefix("Ot") {
                    let value = get_arg(value, argv, &mut handled, &mut i);
                    match sscanf_d(value) {
                        Some((n, _)) if (1..=ERTS_MAX_NO_OF_POLL_THREADS).contains(&n) => {
                            no_poll_threads = n;
                        }
                        _ => usage(format!("bad I/O poll threads number: {value}")),
                    }
                } else if let Some(value) = io.strip_prefix("Op") {
                    let value = get_arg(value, argv, &mut handled, &mut i);
                    match sscanf_d(value) {
                        Some((n, _)) if n >= 1 => no_pollsets = n,
                        _ => usage(format!("bad I/O pollset number: {value}")),
                    }
                } else if let Some(value) = io.strip_prefix("OPt") {
                    let value = get_arg(value, argv, &mut handled, &mut i);
                    match sscanf_d(value) {
                        Some((n, _)) if (0..=100).contains(&n) => no_poll_threads_percentage = n,
                        _ => usage(format!("bad I/O poll thread percentage number: {value}")),
                    }
                } else if let Some(value) = io.strip_prefix("OPp") {
                    let value = get_arg(value, argv, &mut handled, &mut i);
                    match sscanf_d(value) {
                        Some((n, _)) if (0..=100).contains(&n) => no_pollsets_percentage = n,
                        _ => usage(format!("bad I/O pollset percentage number: {value}")),
                    }
                } else if io == "Os" {
                    let value = get_arg("", argv, &mut handled, &mut i);
                    use_sched_poll = match value {
                        "true" => true,
                        "false" => false,
                        _ => usage(format!("bad +IOs boolean argument: {value}")),
                    };
                }
            } else if let Some(value) = rest.strip_prefix('K') {
                let _ = get_arg(value, argv, &mut handled, &mut i);
            }
        }
        i += 1;
    }
    // `args_parsed:`. Without concurrent waiters every poll thread needs its own pollset.
    if !concurrent_waiters {
        no_pollsets = no_poll_threads;
        no_pollsets_percentage = 100;
    }
    if no_poll_threads == 0 {
        no_poll_threads = if no_poll_threads_percentage == 0 {
            1
        } else {
            let schedulers =
                crate::erl_init::NO_SCHEDULERS.load(std::sync::atomic::Ordering::Relaxed) as i32;
            (schedulers * no_poll_threads_percentage / 100).max(1)
        };
    }
    if no_pollsets == 0 {
        no_pollsets = if no_pollsets_percentage == 0 {
            1
        } else {
            (no_poll_threads * no_pollsets_percentage / 100).max(1)
        };
    }
    if no_poll_threads < no_pollsets {
        usage(format!(
            "number of IO poll threads has to be greater or equal to the number of \nIO \
             pollsets. Current values are set to: \n  -IOt {no_poll_threads} -IOp {no_pollsets}"
        ));
    }
    let mut ix = 0;
    argv.retain(|_| {
        ix += 1;
        !handled[ix - 1]
    });
    CheckIoArgs {
        use_sched_poll,
        no_pollsets: no_pollsets as usize,
        no_poll_threads: no_poll_threads as usize,
    }
}

/// Create the pollsets before scheduler threads start; handles (and removes) the `-IO` and
/// `-K` switches of `argv`.
// Port of erts/emulator/sys/common/erl_check_io.c (erts_init_check_io), OTP-29.1.1.
pub fn erts_init_check_io(argv: &mut Vec<String>) {
    let concurrent_waiters = erts_poll_init();
    erts_poll_init_flbk();
    let CheckIoArgs {
        use_sched_poll,
        no_pollsets,
        no_poll_threads,
    } = parse_args(argv, concurrent_waiters);

    // Create the actual pollsets.
    let pollsetv: Box<[Arc<ErtsPollSet>]> = (0..no_pollsets)
        .map(|j| Arc::new(erts_poll_create_pollset(j as i32).expect("create ERTS poll set")))
        .collect();
    let scheduler_thread = if use_sched_poll {
        let sched = Arc::new(erts_poll_create_pollset(-1).expect("create scheduler poll set"));
        let psi = ErtsPollThread::new(Arc::clone(&sched));
        assert!(
            SCHED_POLLSET.set(sched).is_ok(),
            "scheduler pollset initialized twice"
        );
        Some(psi)
    } else {
        None
    };
    // psiv: the fallback, the scheduler pollset, then poll thread j on pollsetv[j % no_pollsets].
    init_poll_threads(
        scheduler_thread,
        (0..no_poll_threads).map(|j| ErtsPollThread::new(Arc::clone(&pollsetv[j % no_pollsets]))),
    );
    assert!(
        CHECK_IO
            .set(CheckIoState {
                #[cfg(test)]
                next_registration: AtomicUsize::new(1),
                states: FdStateTable::default(),
                pollsetv,
                no_poll_threads,
            })
            .is_ok(),
        "erts_init_check_io called twice"
    );
}

/// Start the managed I/O poll threads with the thread options `erts_start_schedulers` used
/// last.
// Port of erts/emulator/beam/erl_process.c (erts_start_schedulers: the poll threads),
// OTP-29.1.1.
pub fn erts_start_poll_threads(opts: &EthrThrOpts<'_>) {
    // erl_process.c (erts_start_schedulers): permanent block_poll_thread_data array.
    let block_poll_thread_data: &'static [_] =
        Box::leak((0..erts_no_poll_threads()).map(PollThread::new).collect());
    let mut tid: ErtsTid = 0;
    for bpt in block_poll_thread_data {
        let name = crate::erl_process::thr_name(format!("erts_poll_{}", bpt.id()));
        let res = ethr_thr_create(
            &mut tid,
            raw::poll_thread,
            ptr::from_ref(bpt).cast_mut().cast(),
            Some(&EthrThrOpts {
                name: Some(&name),
                ..*opts
            }),
        );
        if res != 0 {
            arinsal_term::erts_exit(
                arinsal_term::ExitMode::Abort,
                "Failed to create poll thread",
            );
        }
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

/// Place a descriptor in its pollset, updating the scheduler pollset and falling back to
/// the non-kernel-poll set on `ERTS_POLL_OP_ADD` + `ERTS_POLL_EV_NVAL`.
// Port of erts/emulator/sys/common/erl_check_io.c:480 (erts_io_control_wakeup), OTP-29.1.1.
pub(crate) fn erts_io_control_wakeup(
    fd: RawFd,
    state: &mut FdState,
    op: ErtsPollOp,
    mut pe: u32,
    wake_poller: &mut bool,
) -> u32 {
    let mut res = 0u32;
    let flags = state.flags;

    if flags & ERTS_EV_FLAG_FALLBACK == 0 {
        if flags & ERTS_EV_FLAG_SCHEDULER != 0 {
            debug_assert!(op != ErtsPollOp::Add);
            let in_sched = flags & ERTS_EV_FLAG_IN_SCHEDULER != 0;
            if op == ErtsPollOp::Mod && in_sched && (pe & ERTS_POLL_EV_IN != 0) {
                res |= ERTS_POLL_EV_IN;
            } else if op == ErtsPollOp::Mod && !in_sched && (pe & ERTS_POLL_EV_IN == 0) {
                res |= 0;
            } else {
                res |= erts_poll_control(
                    SCHED_POLLSET.get().expect("scheduler pollset is disabled"),
                    fd,
                    op,
                    pe & ERTS_POLL_EV_IN,
                    wake_poller,
                );
                if op == ErtsPollOp::Del {
                    state.flags &= !(ERTS_EV_FLAG_SCHEDULER | ERTS_EV_FLAG_IN_SCHEDULER);
                } else if pe & ERTS_POLL_EV_IN != 0 {
                    state.flags |= ERTS_EV_FLAG_IN_SCHEDULER;
                } else {
                    state.flags &= !ERTS_EV_FLAG_IN_SCHEDULER;
                }
            }
            pe &= !ERTS_POLL_EV_IN;
            if state.flags & ERTS_EV_FLAG_IN_SCHEDULER != 0 {
                debug_assert!(state.sel.active_events() & ERTS_POLL_EV_IN != 0);
            } else {
                debug_assert!(state.sel.active_events() & ERTS_POLL_EV_IN == 0);
            }
        }

        res |= erts_poll_control(check_io().get_pollset(fd), fd, op, pe, wake_poller);

        if op == ErtsPollOp::Add && res == ERTS_POLL_EV_NVAL {
            // When an add fails with NVAL, the poll/kevent operation could not
            // put that fd in the pollset, so we instead put it into the fallback pollset.
            state.flags |= ERTS_EV_FLAG_FALLBACK;
            res = erts_poll_control_flbk(fd, op, pe, wake_poller);
        }
    } else {
        debug_assert!(op != ErtsPollOp::Add);
        res = erts_poll_control_flbk(fd, op, pe, wake_poller);
    }

    res
}

/// Apply `op` to the descriptor's pollset(s) without returning `wake_poller`.
// Port of erts/emulator/sys/common/erl_check_io.c:538 (erts_io_control), OTP-29.1.1.
pub(crate) fn erts_io_control(fd: RawFd, state: &mut FdState, op: ErtsPollOp, pe: u32) -> u32 {
    let mut wake_poller = false;
    erts_io_control_wakeup(fd, state, op, pe, &mut wake_poller)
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
    let op = if state.watch_registered {
        ErtsPollOp::Mod
    } else {
        ErtsPollOp::Add
    };
    if state.watches.capacity() == 0 {
        state.watches.reserve_exact(1);
    }
    state.watches.push(Watch {
        id,
        interests,
        callback: Some(Box::new(ready)),
    });
    let mask = u32::from(watch_mask(&state.watches)) | state.sel.active_events();
    let res = erts_io_control(fd, &mut state, op, mask);
    if res & ERTS_POLL_EV_NVAL != 0 {
        state.watches.retain(|watch| watch.id != id);
        if state.watches.is_empty() && state.sel.is_unknown() {
            state.flags = 0;
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "ERTS poll control returned ERTS_POLL_EV_NVAL",
        ))
    } else {
        state.watch_registered = true;
        Ok(registration)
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
    if state.watch_registered {
        let mask = u32::from(watch_mask(&state.watches)) | state.sel.active_events();
        if state.watches.is_empty() && state.sel.is_unknown() {
            let _ = erts_io_control(registration.fd, &mut state, ErtsPollOp::Del, 0);
            state.watch_registered = false;
            state.flags &= !ERTS_EV_FLAG_FALLBACK;
        } else {
            let _ = erts_io_control(registration.fd, &mut state, ErtsPollOp::Mod, mask);
        }
    }
}

// Port of erl_process.c (poll_thread), OTP-29.1.1.
fn poll_thread_main(thread_data: &'static PollThread) {
    let id = thread_data.id();
    crate::drv::erts_msacc_init_thread("poll", id, false);
    let tpd = raw::register_poll_thread(thread_data);
    // erl_check_io.c:erts_create_pollset_thread. Each dedicated thread owns its result array.
    let psi = erts_create_pollset_thread(id as i32, erts_sched_poll_enabled(), Some(tpd))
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
            psi,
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
        // erl_check_io.c:1950-1966 (erts_check_io): the same `erts_thr_progress_active(psi->tpd,
        // 0/1)` pair as around `erts_poll_wait`, here around `erts_poll_wait_flbk`.
        if needs_thread_progress {
            erts_thr_progress_active(psi.tpd().expect("psi->tpd of a poll thread"), false);
        }
        let ready = erts_poll_wait_flbk(psi.tpd(), timeout_time);
        if needs_thread_progress {
            erts_thr_progress_active(psi.tpd().expect("psi->tpd of a poll thread"), true);
        }
        for (fd, events) in ready {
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
        psi,
        &io.states,
        buffers.as_mut().expect("poll result array"),
        timeout_time,
        needs_thread_progress,
        from,
    );
}

fn check_kernel_io(
    psi: &ErtsPollThread,
    states: &'static FdStateTable,
    buffers: &mut PollThreadBuffers,
    timeout_time: i64,
    needs_thread_progress: bool,
    from: PollSetKind,
) {
    let PollThreadBuffers { wait, events } = buffers;
    // `restart:` of erts_check_io: EAGAIN polls again with the same absolute timeout.
    let pollset = psi.kernel_pollset();
    loop {
        // erl_check_io.c:1950-1966 (erts_check_io): `erts_thr_progress_active(psi->tpd, ...)`
        // around `erts_poll_wait(psi->ps, ..., psi->tpd, ...)`.
        if needs_thread_progress {
            erts_thr_progress_active(psi.tpd().expect("psi->tpd of a poll thread"), false);
        }
        let result = erts_poll_wait(pollset, wait, psi.tpd(), timeout_time, events);
        if needs_thread_progress {
            erts_thr_progress_active(psi.tpd().expect("psi->tpd of a poll thread"), true);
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
                crate::utils::erts_send_error_to_logger_nogl(&format!(
                    "erts_poll_wait() failed: {reason} ({errno})\n"
                ));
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

    // Port of erts/emulator/sys/common/erl_check_io.c:2018-2094 (erts_check_io), OTP-29.1.1.
    let mut revents = if event.events & ERTS_POLL_EV_ERR != 0 && !state.wants_error() {
        let revents = state.sel.active_events();
        state.sel.set_active_events(0);
        if state.in_scheduler() {
            if from == PollSetKind::Scheduler {
                let mut wake_poller = false;
                erts_poll_control(
                    SCHED_POLLSET.get().expect("scheduler pollset is disabled"),
                    fd,
                    ErtsPollOp::Del,
                    ERTS_POLL_EV_NONE,
                    &mut wake_poller,
                );
                state.flags &= !(ERTS_EV_FLAG_SCHEDULER | ERTS_EV_FLAG_IN_SCHEDULER);
                state.count = 0;
                state.last_select_pid = Term::NIL;
            } else {
                state.sel.set_active_events(revents & ERTS_POLL_EV_IN);
            }
        }
        revents
    } else {
        let mut revents = event.events & (state.sel.active_events() | ERTS_POLL_EV_NVAL);
        if from == PollSetKind::Scheduler {
            if !select::wants_read_event(&state.sel) && state.in_scheduler() {
                let mut wake_poller = false;
                erts_poll_control(
                    SCHED_POLLSET.get().expect("scheduler pollset is disabled"),
                    fd,
                    ErtsPollOp::Del,
                    ERTS_POLL_EV_NONE,
                    &mut wake_poller,
                );
                state.flags &= !(ERTS_EV_FLAG_IN_SCHEDULER | ERTS_EV_FLAG_SCHEDULER);
                state.sel.clear_active_read();
                state.count = 0;
                state.last_select_pid = Term::NIL;
            }
        } else {
            if state.in_scheduler() {
                // Port of erl_check_io.c:2070-2074: "We are in a poll thread and the fd is
                // managed by a scheduler, we ignore any IN events".
                revents &= !ERTS_POLL_EV_IN;
            }
            state.sel.clear_active_events(revents);
            let reactive_events = state.sel.active_events();
            if reactive_events != 0 {
                let new_events = erts_io_control(fd, &mut state, ErtsPollOp::Mod, reactive_events);
                if new_events & ERTS_POLL_EV_NVAL != 0 {
                    revents |= reactive_events;
                    state.sel.clear_active_events(reactive_events);
                }
            }
        }
        revents
    };

    #[cfg(test)]
    let mut callbacks = Vec::new();
    #[cfg(test)]
    if !state.watches.is_empty() {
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
        let remaining_watch = u32::from(watch_mask(&state.watches));
        if remaining_watch != 0 {
            let mask = remaining_watch | state.sel.active_events();
            let _ = erts_io_control(fd, &mut state, ErtsPollOp::Mod, mask);
        }
    }

    // Port of erts/emulator/sys/common/erl_check_io.c:2096-2248 (erts_check_io), OTP-29.1.1.
    let outcome = select::dispatch_check_event(
        &mut state,
        fd,
        &mut revents,
        from == PollSetKind::Scheduler,
        from == PollSetKind::Fallback,
    );
    drop(state);

    #[cfg(test)]
    for (callback, watch_ready) in callbacks {
        callback(fd, watch_ready);
    }
    outcome.finish(fd);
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

/// `erlang:system_info(check_io)`: the `ErtsPollInfo` of every pollset, in order: the fallback,
/// the scheduler pollset (with `+IOs true`), then `pollsetv`.
// Port of erts/emulator/sys/common/erl_check_io.c (erts_check_io_info), OTP-29.1.1.
pub(crate) fn erts_check_io_info(p: &mut crate::CP<'_>) -> Term {
    let io = check_io();
    let mut piv = Vec::with_capacity(io.pollsetv.len() + 2);
    let mut info = erts_poll_info_flbk();
    info.poll_threads = 0;
    info.active_fds = 0;
    piv.push(info);
    if let Some(sched) = SCHED_POLLSET.get() {
        let mut info = erts_poll_info(sched);
        info.poll_threads = 0;
        info.active_fds = 0;
        piv.push(info);
    }
    // `piv` is advanced past the fallback and scheduler entries.
    let base = piv.len();
    let no_pollsets = io.pollsetv.len();
    for (j, ps) in io.pollsetv.iter().enumerate() {
        let mut info = erts_poll_info(ps);
        info.active_fds = 0;
        info.poll_threads = (io.no_poll_threads / no_pollsets) as u64;
        if io.no_poll_threads % no_pollsets > j {
            info.poll_threads += 1;
        }
        piv.push(info);
    }
    let len = io.states.with_all_states(|slots| {
        for (fd, state) in slots.iter().enumerate() {
            // A fallback descriptor is counted at `piv[-1]`, as erts does.
            let pollsetid = if state.in_fallback() {
                -1
            } else {
                io.get_pollset_id(fd as RawFd) as isize
            };
            if select::drv_select_iotask_active(&state.sel) {
                piv[(base as isize + pollsetid) as usize].active_fds += 1;
            }
        }
        slots.len()
    });
    piv[base].memory_size += (std::mem::size_of::<FdState>() * len) as u64;
    use crate::utils::{cons_list, non_neg, tuple};
    let mut sets = Vec::with_capacity(piv.len());
    let bool_atom = |b: bool| crate::atom_cache::put(if b { "true" } else { "false" });
    for info in piv {
        let properties = [
            ("name", crate::atom_cache::put("erts_poll")),
            ("primary", crate::atom_cache::put(info.primary)),
            (
                "kernel_poll",
                crate::atom_cache::put(info.kernel_poll.unwrap_or("false")),
            ),
            ("memory_size", non_neg(p, info.memory_size)),
            ("total_poll_set_size", non_neg(p, info.poll_set_size)),
            ("lazy_updates", bool_atom(info.lazy_updates)),
            ("pending_updates", non_neg(p, info.pending_updates)),
            ("batch_updates", bool_atom(info.batch_updates)),
            ("concurrent_updates", bool_atom(info.concurrent_updates)),
            ("fallback", bool_atom(info.is_fallback)),
            ("max_fds", non_neg(p, info.max_fds)),
            ("active_fds", non_neg(p, info.active_fds)),
            ("poll_threads", non_neg(p, info.poll_threads)),
        ];
        let properties = properties
            .iter()
            .map(|(key, value)| tuple(p, &[crate::atom_cache::put(key), *value]))
            .collect::<Vec<_>>();
        sets.push(cons_list(p, &properties));
    }
    cons_list(p, &sets)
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
        erts_init_check_io(&mut vec!["beam".into()]);
        let mut wake = true;
        assert_eq!(
            erts_poll_control(
                &check_io().pollsetv[0],
                -1,
                ErtsPollOp::Add,
                ERTS_POLL_EV_IN,
                &mut wake,
            ) & ERTS_POLL_EV_NVAL,
            ERTS_POLL_EV_NVAL
        );
    }

    #[test]
    fn check_io_rejects_descriptors_outside_the_table_before_selection() {
        erts_init_check_io(&mut vec!["beam".into()]);
        let fd = RawFd::try_from(erts_poll_max_fds()).unwrap();
        let result = lock_fd(fd).expect("check_io initialized");
        assert_eq!(result.err().unwrap().kind(), io::ErrorKind::InvalidInput);
    }
}
