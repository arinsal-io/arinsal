//! The process signal in-queue (erts `ErtsSignalInQueue`) and the receiver-owned middle
//! queue with selective-receive save positions.
//! Port of erts/emulator/beam/erl_proc_sig_queue.c and erl_message.h, OTP-29.1.1.

use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::proc_ref::raw::{ProcLock, ProcLockGuard};
use crate::process_lock::ERTS_PROC_LOCK_MSGQ;
use crate::process_lock::flags::ErtsProcLock;
use crate::ptab_slot::{Progress, ProgressSlot};
use crate::sig_queue::{MessageQueueList, OwnedSignal, SigCont, SignalHost, SignalQueue};
use crate::thr_progress::{self, raw as thr_progress_raw};

mod msgq_lock;
mod raw;
mod state;

const SIGNAL_BUFFER_COUNT: usize = 64;
const BUFFER_CONTENTION_INSTALL_LIMIT: usize = 50;
const BUFFER_FLUSH_ROUNDS: usize = 8192;
const BUFFER_ENQUEUES_TO_KEEP: usize = BUFFER_FLUSH_ROUNDS + BUFFER_FLUSH_ROUNDS / 2;

/// The erts process state word bits (`ERTS_PSFLG_*`).
// Port of erts/emulator/beam/erl_process.h:1231-1340, OTP-29.1.1.
pub mod psflg {
    /// `ERTS_PSFLGS_ZERO_BIT_OFFSET`: three two-bit priority fields precede the flags.
    const ZERO_BIT_OFFSET: u32 = 3 * 2;
    const fn bit(n: u32) -> u32 {
        1 << (ZERO_BIT_OFFSET + n)
    }
    /// `ERTS_PSFLG_IN_PRQ_MAX`/`HIGH`/`NORMAL`/`LOW`: the process has an entry in that priority
    /// queue (its own struct or a proxy).
    pub const IN_PRQ_MAX: u32 = bit(0);
    /// See [`IN_PRQ_MAX`].
    pub const IN_PRQ_HIGH: u32 = bit(1);
    /// See [`IN_PRQ_MAX`].
    pub const IN_PRQ_NORMAL: u32 = bit(2);
    /// See [`IN_PRQ_MAX`].
    pub const IN_PRQ_LOW: u32 = bit(3);
    /// The `IN_PRQ_*` bit of queue 0 (max priority); queue `q` is this shifted left by `q`.
    pub const IN_PRQ_OFFSET_BIT: u32 = IN_PRQ_MAX;
    /// `ERTS_PSFLGS_PRIO_MASK`: one two-bit priority field.
    pub const PRIO_MASK: u32 = 3;
    /// `ERTS_PSFLGS_ACT_PRIO_OFFSET`: the actual priority, the user priority possibly elevated
    /// by pending system tasks.
    pub const ACT_PRIO_OFFSET: u32 = 0;
    /// `ERTS_PSFLGS_ACT_PRIO_MASK`.
    pub const ACT_PRIO_MASK: u32 = PRIO_MASK << ACT_PRIO_OFFSET;
    /// `ERTS_PSFLGS_USR_PRIO_OFFSET`: the priority `process_flag(priority, _)` set.
    pub const USR_PRIO_OFFSET: u32 = 2;
    /// `ERTS_PSFLGS_USR_PRIO_MASK`.
    pub const USR_PRIO_MASK: u32 = PRIO_MASK << USR_PRIO_OFFSET;
    /// `ERTS_PSFLGS_GET_ACT_PRIO`.
    pub const fn act_prio(state: u32) -> u32 {
        (state >> ACT_PRIO_OFFSET) & PRIO_MASK
    }
    /// `ERTS_PSFLGS_GET_USR_PRIO`.
    pub const fn usr_prio(state: u32) -> u32 {
        (state >> USR_PRIO_OFFSET) & PRIO_MASK
    }
    /// `ERTS_PSFLGS_GET_PRQ_PRIO`.
    pub const fn prq_prio(state: u32) -> u32 {
        (state >> PRQ_PRIO_OFFSET) & PRIO_MASK
    }
    /// `ERTS_PSFLGS_IN_PRQ_MASK`.
    pub const IN_PRQ_MASK: u32 = IN_PRQ_MAX | IN_PRQ_HIGH | IN_PRQ_NORMAL | IN_PRQ_LOW;
    /// `ERTS_PSFLGS_IN_PRQ_MASK_OFFSET`: the first `IN_PRQ_*` bit.
    pub const IN_PRQ_OFFSET: u32 = ZERO_BIT_OFFSET;
    /// `ERTS_PSFLGS_PRQ_PRIO_OFFSET`: the priority queue the process struct itself is in.
    pub const PRQ_PRIO_OFFSET: u32 = 4;
    /// `ERTS_PSFLGS_PRQ_PRIO_MASK`.
    pub const PRQ_PRIO_MASK: u32 = 3 << PRQ_PRIO_OFFSET;
    /// `ERTS_PSFLG_FREE`.
    pub const FREE: u32 = bit(4);
    /// `ERTS_PSFLG_EXITING`.
    pub const EXITING: u32 = bit(5);
    /// `ERTS_PSFLG_MSG_SIG_IN_Q`: message signals in the outer signal queue.
    pub const MSG_SIG_IN_Q: u32 = bit(6);
    /// `ERTS_PSFLG_ACTIVE`.
    pub const ACTIVE: u32 = bit(7);
    /// `ERTS_PSFLG_IN_RUNQ`.
    pub const IN_RUNQ: u32 = bit(8);
    /// `ERTS_PSFLG_RUNNING`.
    pub const RUNNING: u32 = bit(9);
    /// `ERTS_PSFLG_SUSPENDED`.
    pub const SUSPENDED: u32 = bit(10);
    /// `ERTS_PSFLG_GC`: the process is being garbage collected (read by
    /// `erts_process_state2status`).
    pub const GC: u32 = bit(11);
    /// `ERTS_PSFLG_SYS_TASKS`: system tasks are queued on the process.
    pub const SYS_TASKS: u32 = bit(12);
    /// `ERTS_PSFLG_NMSG_SIG_IN_Q`: non-message signals in the outer signal queue.
    pub const NMSG_SIG_IN_Q: u32 = bit(13);
    /// `ERTS_PSFLG_ACTIVE_SYS`.
    pub const ACTIVE_SYS: u32 = bit(14);
    /// `ERTS_PSFLG_RUNNING_SYS`.
    pub const RUNNING_SYS: u32 = bit(15);
    /// `ERTS_PSFLG_PROXY`: the struct is a proxy entry, never set on a process struct.
    pub const PROXY: u32 = bit(16);
    /// `ERTS_PSFLG_DELAYED_SYS`: delayed (GC) system tasks while GC is disabled.
    pub const DELAYED_SYS: u32 = bit(17);
    /// `ERTS_PSFLG_OFF_HEAP_MSGQ`: the message queue is off heap, so a sender builds each
    /// message in a combined node instead of trying the receiver's heap
    /// (erl_message.c erts_alloc_message_heap_state).
    pub const OFF_HEAP_MSGQ: u32 = bit(18);
    /// `ERTS_PSFLG_SIG_Q`: unhandled signals in the middle signal queue.
    pub const SIG_Q: u32 = bit(19);
    /// `ERTS_PSFLG_SIG_IN_Q`: either kind of signal in the outer signal queue.
    pub const SIG_IN_Q: u32 = MSG_SIG_IN_Q | NMSG_SIG_IN_Q;
    /// `ERTS_PSFLG_DIRTY_CPU_PROC`: the process has work for a dirty CPU scheduler.
    pub const DIRTY_CPU_PROC: u32 = bit(20);
    /// `ERTS_PSFLG_DIRTY_IO_PROC`: the process has work for a dirty I/O scheduler.
    pub const DIRTY_IO_PROC: u32 = bit(21);
    /// `ERTS_PSFLG_DIRTY_ACTIVE_SYS`: the process waits for a dirty scheduler to run a system
    /// task (the dirty GC).
    pub const DIRTY_ACTIVE_SYS: u32 = bit(22);
    /// `ERTS_PSFLG_DIRTY_RUNNING_SYS`: a dirty scheduler executes a system task of the process.
    pub const DIRTY_RUNNING_SYS: u32 = bit(24);
    /// `ERTS_PSFLGS_DIRTY_WORK`.
    pub const DIRTY_WORK: u32 = DIRTY_CPU_PROC | DIRTY_IO_PROC | DIRTY_ACTIVE_SYS;
    /// `ERTS_PSFLG_DIRTY_RUNNING`: the process executes on a dirty scheduler.
    pub const DIRTY_RUNNING: u32 = bit(23);
    /// `ERTS_PSFLGS_VOLATILE_HEAP`.
    pub const VOLATILE_HEAP: u32 = EXITING | DIRTY_RUNNING | DIRTY_RUNNING_SYS;

    /// The initial state of a new process at priority `prio`: user and actual priority.
    // Port of erts/emulator/beam/erl_process.c:12511 (erl_create_process), OTP-29.1.1.
    pub const fn initial(prio: u32) -> u32 {
        (prio << USR_PRIO_OFFSET) | (prio << ACT_PRIO_OFFSET)
    }
}

/// Extra process-state bits on `p->xstate` besides the dirty-run-queue `IN_PRQ` bits.
// Port of erts/emulator/beam/erl_process.h:1390-1415, OTP-29.1.1.
pub mod pxsflg {
    /// `ERTS_PXSFLG_MAYBE_SELF_SIGS`: outstanding signals from this process to itself.
    // Port of erts/emulator/beam/erl_process.h:1404-1406, OTP-29.1.1.
    pub const MAYBE_SELF_SIGS: u32 = 1 << 8;
}

/// A queued value: its node's tag word decides how it sets the in-queue state bits.
pub trait InSignal: arinsal_term::message::SignalHost {
    /// The tag word of the node that carries this value (`ErtsSignalCommon.tag`,
    /// `arinsal_term::message::sigtag`): a message tag is a message (`ERTS_PSFLG_MSG_SIG_IN_Q`),
    /// a signal tag a non-message signal (`ERTS_PSFLG_NMSG_SIG_IN_Q`).
    fn tag(&self) -> usize;
}

/// Whether a node is a non-message signal (`ERTS_SIG_IS_NON_MSG`), read from its tag word
/// without touching its value.
pub(crate) fn non_message_signal<T: arinsal_term::message::SignalHost>(
    signal: &crate::sig_queue::OwnedSignal<T>,
) -> bool {
    arinsal_term::message::sigtag::is_signal(signal.tag())
}

/// The `ErtsSchedSignalNotify` flags a fetch hands to `sched_sig_notify`: after a lost race
/// with a buffer insert it set an in-queue bit on a process missing the matching active flag.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1484-1509 (ErtsSchedSignalNotify), OTP-29.1.1.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SigNotify {
    /// `ERTS_PSFLG_MSG_SIG_IN_Q` set without `ERTS_PSFLG_ACTIVE`.
    pub msig: bool,
    /// `ERTS_PSFLG_NMSG_SIG_IN_Q` set without `ERTS_PSFLG_ACTIVE_SYS`.
    pub nmsig: bool,
}

impl SigNotify {
    /// Whether `sched_sig_notify` is to be scheduled.
    pub fn any(self) -> bool {
        self.msig | self.nmsig
    }
}

/// What a fetch leaves its caller (erts does these inside `erts_proc_sig_fetch__`): the later
/// op that frees a removed buffer array, whether the in-queue went onto the message queue
/// (`erts_chk_sys_mon_long_msgq_on` follows), and the `sched_sig_notify` request.
#[derive(Default)]
pub(crate) struct Fetched {
    pub(crate) later_op: Option<thr_progress_raw::LaterOpArgs>,
    pub(crate) spliced: bool,
    pub(crate) notify: SigNotify,
}

/// The receiver exited and closed its in-queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueClosed;

/// One parallel sender buffer (erts `ErtsSignalInQueueBuffer`).
struct SignalBuffer<T: SignalHost> {
    /// Cleared when the buffers are uninstalled; a sender then enqueues directly.
    alive: bool,
    queue: SignalQueue<T>,
}

/// One buffer on its own cache lines, as erts aligns `ErtsSignalInQueueBuffer`.
#[repr(align(128))]
struct PaddedBuffer<T: SignalHost>(Mutex<SignalBuffer<T>>);

/// The sender buffer array (erts `ErtsSignalInQueueBufferArray`). It is reached through an
/// atomic pointer in the process, installed and removed under the msgq lock, and freed after
/// thread progress; a managed thread reads it with a bare load, any other thread holds a
/// reference (erts `dirty_refc`) taken while it delays thread progress.
// Port of erts/emulator/beam/erl_proc_sig_queue.h (ErtsSignalInQueueBufferArray) and
// erl_proc_sig_queue.c:10600-10718, OTP-29.1.1.
struct SignalBuffers<T: SignalHost> {
    /// Bit `i` is set while buffer `i` may hold signals (`nonempty_slots`).
    nonempty_slots: AtomicU64,
    /// Set by an enqueuer of a message while a buffer may hold one (`msgs_in_slots`); a
    /// flush clears it before it empties the buffers.
    msgs_in_slots: AtomicBool,
    /// As `msgs_in_slots`, for non-message signals (`nonmsgs_in_slots`).
    nonmsgs_in_slots: AtomicBool,
    /// A boxed slice: the array is 8 KiB and would otherwise be built on a small thread stack.
    slots: Box<[PaddedBuffer<T>]>,
}

/// The outer signal queue of a process.
///
/// Port of erts/emulator/beam/erl_proc_sig_queue.h (`ErtsSignalInQueue`, `sig_inq` in
/// `Process`) and erl_proc_sig_queue.c:712-800 (enqueue_signals), OTP-29.1.1: senders
/// append at the tail under the msgq lock; the receiver splices the whole queue into its
/// inner queue under the same lock (erts_proc_sig_fetch).
///
/// Producers for one logical sender must serialize their calls to preserve
/// sender order, just as execution of one Erlang process serializes sends.
pub struct Incoming<T: SignalHost + Send + 'static> {
    /// The queue `ERTS_PROC_LOCK_MSGQ` protects.
    msgq: ProcLock<SignalQueue<T>>,
    /// `p->lock`: the process lock word (every lock bit, waiter bit and waiter queue of the
    /// process). It lives with the in-queue and `p->state` because every enqueuer, the
    /// receiver and the lock sites of the other locks reach the process through this part.
    // Port of erts/emulator/beam/erl_process.h (`erts_proc_lock_t lock` in `struct process`),
    // OTP-29.1.1.
    lock: ErtsProcLock,
    /// `p->state`: the erts process state word. It lives with the in-queue because every
    /// enqueuer, the receiver and its native probe reach the process through this shared
    /// structure.
    // Port of erts/emulator/beam/erl_process.h:1231-1340 (ERTS_PSFLG_*), OTP-29.1.1.
    state: AtomicU32,
    /// `p->sig_inq_buffers`: null while the buffers are not installed.
    buffers: ProgressSlot<SignalBuffers<T>>,
    contention_count: AtomicUsize,
    buffer_enqueues: AtomicUsize,
    enqueues_since_decision: AtomicUsize,
    flush_rounds_left: AtomicUsize,
}

impl<T: SignalHost + Send + 'static> Default for Incoming<T> {
    fn default() -> Self {
        Self::with_state(0, 0)
    }
}

impl<T: SignalHost + Send + 'static> Incoming<T> {
    /// An empty in-queue of the process with pid data `pid_data` whose state word starts as
    /// `state`.
    pub fn with_state(state: u32, pid_data: u64) -> Self {
        Self {
            msgq: ProcLock::new(SignalQueue::new_unbound()),
            lock: ErtsProcLock::new(pid_data),
            state: AtomicU32::new(state),
            buffers: ProgressSlot::new(),
            contention_count: AtomicUsize::new(0),
            buffer_enqueues: AtomicUsize::new(0),
            enqueues_since_decision: AtomicUsize::new(0),
            flush_rounds_left: AtomicUsize::new(BUFFER_FLUSH_ROUNDS),
        }
    }
}

impl<T: SignalHost + Send + 'static> Incoming<T> {
    /// Initialize `sig_inq.last` once the process block has its final address.
    pub(crate) fn init_queue(&mut self) {
        self.msgq.get_mut().init();
    }

    /// Offset of the state word within the in-queue.
    pub(crate) const STATE_OFFSET: usize = std::mem::offset_of!(Incoming<T>, state);

    /// Store the initial state word in the process prefix (`NativeAbi.state` at offset 624)
    /// once the task sits in the process struct.
    pub fn publish_initial_state(&self) {
        state::publish_initial(self);
    }

    /// The erts process state word (`p->state`).
    #[inline(always)]
    pub fn state(&self) -> &AtomicU32 {
        state::word(self)
    }

    /// Set `ERTS_PSFLG_SIG_Q` while the receiver's middle signal queue holds unhandled
    /// signals, and clear it once that queue is empty.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1385, 1407 (erts_proc_sig_fetch__ sets
    // it) and 7017, 7110 (erts_proc_sig_handle_incoming clears it), OTP-29.1.1.
    pub fn set_sig_q(&self, unhandled: bool) {
        let state = self.state().load(Ordering::Relaxed);
        if unhandled && state & psflg::SIG_Q == 0 {
            self.state().fetch_or(psflg::SIG_Q, Ordering::Relaxed);
        } else if !unhandled && state & psflg::SIG_Q != 0 {
            self.state().fetch_and(!psflg::SIG_Q, Ordering::Relaxed);
        }
    }
}

impl<T: InSignal + Send + 'static> Incoming<T> {
    /// The in-queue state bits for `count` signals, `nmsgs` of them non-message.
    fn in_queue_flags(count: usize, nmsgs: usize) -> u32 {
        let mut set = 0;
        if count > nmsgs {
            set |= psflg::MSG_SIG_IN_Q;
        }
        if nmsgs != 0 {
            set |= psflg::NMSG_SIG_IN_Q;
        }
        set
    }

    /// Set the in-queue bits for `count` signals appended to the msgq queue, `nmsgs` of them
    /// non-message; the caller holds the msgq lock. Returns the state word with the bits set.
    ///
    /// Like erts, the sender writes the state word only when a bit is missing: `state` is
    /// read under the msgq lock and the bor runs only `if ((state & set_flags) != set_flags)`.
    /// The in-queue bits are cleared only by a fetch under the msgq lock, so bits seen set here
    /// belong to signals that fetch has not taken yet, and it takes this signal too. The
    /// receiver clears ERTS_PSFLG_ACTIVE to wait under the same lock, after a fetch that found
    /// nothing (beam_jit_wait_locked), and the sender notifies from the word it reads after
    /// releasing the lock (erts_proc_notify_new_message): either the fetch takes this signal or
    /// the sender sees the receiver inactive and schedules it.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:936-937 (enqueue_signals: conditional
    // erts_atomic32_read_bor_nob) and erl_proc_sig_queue.h:2080 (erts_proc_notify_new_message
    // works from the state read), OTP-29.1.1.
    fn enqueued_locked(&self, count: usize, nmsgs: usize) -> u32 {
        self.enqueued_set_locked(Self::in_queue_flags(count, nmsgs))
    }

    /// [`Self::enqueued_locked`] with the in-queue bits `set` of the enqueued chain.
    fn enqueued_set_locked(&self, set: u32) -> u32 {
        self.set_enqueued_flags(self.state().load(Ordering::Relaxed), set)
    }

    // Port of erl_proc_sig_queue.c:936-937 (enqueue_signals).
    #[inline]
    fn set_enqueued_flags(&self, state: u32, set: u32) -> u32 {
        if state & set == set {
            return state;
        }
        self.state().fetch_or(set, Ordering::Relaxed)
    }

    /// Clear the in-queue bits of the signals a fetch took, setting `set` (`ERTS_PSFLG_SIG_Q`)
    /// in the same transition; with buffers installed, set again the bits of signals that
    /// raced into a buffer after its flush. The caller holds the msgq lock. Returns what erts
    /// hands `sched_sig_notify` when that re-set raised a bit on a process without
    /// `ERTS_PSFLG_ACTIVE` / `ERTS_PSFLG_ACTIVE_SYS`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1434-1514 (erts_proc_sig_fetch__: clear
    // `clear_flags` and set `set_flags` in one RMW; with buffers re-check `nonempty_slots` and
    // re-set from `nonmsgs_in_slots` / `msgs_in_slots`), OTP-29.1.1.
    fn dequeued(&self, queue: &SignalQueue<T>, set: u32) -> SigNotify {
        // erts takes the whole in-queue; only `fetch_first_if` leaves signals in it, whose
        // bits stay.
        let clear = psflg::SIG_IN_Q & !Self::queue_bits(queue);
        if set == 0 {
            // `erts_atomic32_read_band_acqb`.
            self.state().fetch_and(!clear, Ordering::SeqCst);
        } else {
            // `erts_atomic32_read_bset_acqb`: `SIG_Q` becomes visible in the same transition
            // that clears the signals moved out of the in-queue.
            let _ = self
                .state()
                .fetch_update(Ordering::SeqCst, Ordering::Relaxed, |word| {
                    Some(word & !clear | set)
                });
        }
        // Only the msgq lock holder installs or removes the array.
        self.buffers
            .with_managed(|buffers| self.lost_buffer_race(buffers))
            .unwrap_or_default()
    }

    /// The buffer branch after the clear: a signal inserted into a buffer after the flush
    /// may have had its bit cleared; set the bits its enqueuer announced again.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1453-1513 (erts_proc_sig_fetch__),
    // OTP-29.1.1.
    fn lost_buffer_race(&self, buffers: &SignalBuffers<T>) -> SigNotify {
        if buffers.nonempty_slots.load(Ordering::SeqCst) == 0 {
            return SigNotify::default();
        }
        // 'nonmsgs_in_slots' or 'msgs_in_slots' may be set even though no such signal is in
        // the buffers; a later fetch sorts that out.
        let mut set = 0;
        if buffers.nonmsgs_in_slots.load(Ordering::Relaxed) {
            set |= psflg::NMSG_SIG_IN_Q;
        }
        if buffers.msgs_in_slots.load(Ordering::Relaxed) {
            set |= psflg::MSG_SIG_IN_Q;
        }
        if set == 0 {
            // Another thread is operating on a buffer and sets them soon.
            return SigNotify::default();
        }
        // `erts_atomic32_read_bor_relb`.
        let old = self.state().fetch_or(set, Ordering::SeqCst);
        if old & psflg::SIG_IN_Q == set {
            return SigNotify::default();
        }
        // A bit set here on a process missing the matching active flag: the locks held are
        // unknown here, so erts schedules the notification.
        SigNotify {
            nmsig: set & psflg::NMSG_SIG_IN_Q != 0
                && old & (psflg::NMSG_SIG_IN_Q | psflg::ACTIVE_SYS) == 0,
            msig: set & psflg::MSG_SIG_IN_Q != 0
                && old & (psflg::MSG_SIG_IN_Q | psflg::ACTIVE) == 0,
        }
    }

    /// The in-queue state bits for the signals in the msgq queue.
    fn queue_bits(queue: &SignalQueue<T>) -> u32 {
        let mut set = 0;
        if queue.has_messages() {
            set |= psflg::MSG_SIG_IN_Q;
        }
        if queue.has_non_messages() {
            set |= psflg::NMSG_SIG_IN_Q;
        }
        set
    }

    /// `p->lock`: the process lock word.
    #[inline(always)]
    pub(crate) fn proc_lock(&self) -> &ErtsProcLock {
        &self.lock
    }

    /// `erts_proc_sig_queue_lock`: take the msgq lock; a busy lock counts as contention, a
    /// free one cancels one. The contention counter lives under the lock.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10240 (erts_proc_sig_queue_lock), OTP-29.1.1.
    #[inline(always)]
    fn lock_msgq(&self) -> ProcLockGuard<'_, SignalQueue<T>> {
        if let Some(queue) = self.msgq.try_lock(&self.lock, ERTS_PROC_LOCK_MSGQ) {
            let contention = self.contention_count.load(Ordering::Relaxed);
            if contention > 0 {
                self.contention_count
                    .store(contention - 1, Ordering::Relaxed);
            }
            return queue;
        }
        let queue = self.erts_proc_lock_msgq();
        let contention = self.contention_count.load(Ordering::Relaxed);
        self.contention_count
            .store(contention.wrapping_add(1), Ordering::Relaxed);
        queue
    }

    /// `erts_proc_lock(p, ERTS_PROC_LOCK_MSGQ)`.
    // Port of erts/emulator/beam/erl_process_lock.h (erts_proc_lock with ERTS_PROC_LOCK_MSGQ),
    // OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn erts_proc_lock_msgq(&self) -> ProcLockGuard<'_, SignalQueue<T>> {
        self.msgq.lock(&self.lock, ERTS_PROC_LOCK_MSGQ)
    }

    /// `erts_proc_trylock(p, ERTS_PROC_LOCK_MSGQ)` in `enif_send`.
    pub(crate) fn try_lock_msgq(&self) -> Option<ProcLockGuard<'_, SignalQueue<T>>> {
        self.msgq.try_lock(&self.lock, ERTS_PROC_LOCK_MSGQ)
    }

    /// The guard of ERTS_PROC_LOCK_MSGQ, which the caller took with other locks of the
    /// process in one `erts_proc_lock(p, locks)`.
    pub(crate) fn msgq_guard_locked(&self) -> ProcLockGuard<'_, SignalQueue<T>> {
        self.msgq.guard_locked(&self.lock, ERTS_PROC_LOCK_MSGQ)
    }

    /// Append an event, flushing the sender buffers first so it cannot overtake them.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:712 (signal enqueue), OTP-29.1.1.
    #[cfg(test)]
    pub(crate) fn push(&self, value: T) -> Option<thr_progress_raw::LaterOpArgs> {
        let signal = OwnedSignal::new(value.tag(), value);
        let nmsg = usize::from(non_message_signal(&signal));
        let mut queue = self.lock_msgq();
        let later_op = self
            .buffers
            .is_occupied()
            .then(|| self.flush_buffers_locked(&mut queue, true))
            .flatten();
        queue.push_back_node(signal);
        self.enqueued_locked(1, nmsg);
        later_op
    }

    /// Append a signal after flushing every sender buffer (`force_flush_buffers`).
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1215-1224 (proc_queue_signal with
    // `force_flush`), OTP-29.1.1.
    pub(crate) fn push_after_flush_node(
        &self,
        signal: OwnedSignal<T>,
    ) -> Result<u32, OwnedSignal<T>> {
        let mut queue = self.lock_msgq();
        if self.buffers.is_occupied() {
            self.flush_buffers_locked(&mut queue, true);
        }
        if self.state().load(Ordering::Relaxed) & psflg::FREE != 0 {
            return Err(signal);
        }
        let nmsg = usize::from(non_message_signal(&signal));
        queue.push_back_node(signal);
        let state = self.enqueued_locked(1, nmsg);
        drop(queue);
        Ok(state)
    }

    /// Publish a distribution message in its sender's buffer or directly after flushing.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_dist_message), OTP-29.1.1.
    pub(crate) fn push_dist_message(
        &self,
        progress: &Progress,
        from: arinsal_term::Term,
        signal: OwnedSignal<T>,
    ) -> Option<(u32, Option<thr_progress_raw::LaterOpArgs>)> {
        let signal = if !from.is_pid() && from.classify() == arinsal_term::TermKind::Pid {
            match self.try_push_buffer(
                progress,
                || crate::signal_buffer_slot(from),
                signal,
                None,
                std::ptr::null_mut(),
                1,
            ) {
                Ok(state) => return Some((state, None)),
                Err((signal, None)) => signal,
                Err((_, Some(_))) => unreachable!("one distribution message"),
            }
        } else {
            signal
        };
        let mut queue = self.lock_msgq();
        let state = self.state().load(Ordering::Acquire);
        if state & (psflg::EXITING | psflg::FREE) != 0 {
            return None;
        }
        let later_op = if state & psflg::OFF_HEAP_MSGQ != 0 {
            self.maybe_install_buffers_locked(state);
            self.flush_buffers_locked(&mut queue, true)
        } else {
            None
        };
        queue.push_back_node(signal);
        let state = self.enqueued_locked(1, 0);
        Some((state, later_op))
    }

    /// Publish a signal through its sender's parallel buffer when buffering is enabled.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10261 (erts_proc_sig_queue_try_enqueue_to_buffer)
    // and :712 (enqueue_signals), OTP-29.1.1. The sender's buffer slot is hashed only when
    // buffers are installed (erl_proc_sig_queue.c:10271-10288).
    /// Fails, giving the signal back, once the receiver closed its queue.
    #[cfg(test)]
    pub(crate) fn push_routed(
        &self,
        progress: &Progress,
        slot: impl FnOnce() -> usize,
        value: T,
    ) -> Result<u32, T> {
        self.push_routed_node(progress, slot, OwnedSignal::new(value.tag(), value))
            .map_err(OwnedSignal::into_value)
    }

    /// [`Incoming::push_routed`] of a signal node the sender allocated (erts enqueues the
    /// `ErtsMessage` the sender built). Gives the node back once the receiver closed its queue.
    pub(crate) fn push_routed_node(
        &self,
        progress: &Progress,
        slot: impl FnOnce() -> usize,
        signal: OwnedSignal<T>,
    ) -> Result<u32, OwnedSignal<T>> {
        let num_msgs = usize::from(!non_message_signal(&signal));
        self.push_routed_chain(progress, slot, signal, None, num_msgs)
            .map_err(|(signal, _)| signal)
    }

    /// Enqueue the run `first`, `last` of one sender: into its sender buffer when the buffers
    /// are installed, else into the msgq queue under its lock. `proc_queue_signal` makes the run
    /// of the signal it held for the receiver (`pending_signal`) and the new one, which one
    /// enqueue keeps together. Gives the run back, in order, once the receiver closed its queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (proc_queue_signal: `first..last`,
    // erts_proc_sig_queue_try_enqueue_to_buffer, erts_proc_sig_queue_lock,
    // erts_proc_sig_queue_maybe_install_buffers, enqueue_signals), OTP-29.1.1.
    pub(crate) fn push_routed_chain(
        &self,
        progress: &Progress,
        slot: impl FnOnce() -> usize,
        mut first: OwnedSignal<T>,
        mut last: Option<OwnedSignal<T>>,
        num_msgs: usize,
    ) -> Result<u32, (OwnedSignal<T>, Option<OwnedSignal<T>>)> {
        let last_next = SignalQueue::prepare_signal_run(&mut first, last.as_mut(), num_msgs);
        let (first, last) =
            match self.try_push_buffer(progress, slot, first, last, last_next, num_msgs) {
                Ok(state) => return Ok(state),
                Err(chain) => chain,
            };
        let mut queue = self.lock_msgq();
        let state = self.state().load(Ordering::Relaxed);
        // erl_message.c:414 (queue_messages) drops ordinary message runs for an
        // exiting receiver. proc_queue_signal accepts control signals until FREE.
        if num_msgs != 0 && state & psflg::EXITING != 0 {
            return Err((first, last));
        }
        self.maybe_install_buffers_locked(state);
        if state & psflg::FREE != 0 {
            return Err((first, last));
        }
        // erl_proc_sig_queue.c:896 (enqueue_signals) and erl_message.c:439
        // (queue_messages): flush under MSGQ before appending to the main in-queue.
        let later_op = if state & psflg::OFF_HEAP_MSGQ != 0 {
            self.flush_buffers_locked(&mut queue, true)
        } else {
            None
        };
        let set = if num_msgs == 1 && last.is_none() {
            queue.link_message(first);
            psflg::MSG_SIG_IN_Q
        } else {
            queue.enqueue_signals(first, last, last_next, num_msgs)
        };
        let state = self.set_enqueued_flags(state, set);
        drop(queue);
        if let Some(args) = later_op {
            arinsal_drv::misc_aux_work::erts_schedule_thr_prgr_later_cleanup_op_from_thread(
                args.func,
                args.data,
                args.lop,
                args.size.expect("buffer deinstallation is a cleanup op"),
            );
        }
        Ok(state)
    }

    /// Run `f` on the installed buffer array, if any.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:1936 (erts_proc_sig_queue_get_buffers) and
    // :1957 (erts_proc_sig_queue_unget_buffers), OTP-29.1.1: a managed thread reads the pointer
    // and needs no reference; any other thread takes a reference while it delays thread progress.
    fn with_buffers<R>(
        &self,
        progress: &Progress,
        f: impl FnOnce(&SignalBuffers<T>) -> R,
    ) -> Option<R> {
        if thr_progress::is_managed_thread_of(&progress.0) {
            self.buffers.with_managed(f)
        } else {
            let buffers = self.buffers.load_arc(progress, false)?;
            Some(f(&buffers))
        }
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10261 (erts_proc_sig_queue_try_enqueue_to_buffer),
    // OTP-29.1.1.
    fn try_push_buffer(
        &self,
        progress: &Progress,
        slot: impl FnOnce() -> usize,
        first: OwnedSignal<T>,
        last: Option<OwnedSignal<T>>,
        last_next: crate::sig_queue::InqField<T>,
        num_msgs: usize,
    ) -> Result<u32, (OwnedSignal<T>, Option<OwnedSignal<T>>)> {
        if !self.buffers.is_occupied() {
            return Err((first, last));
        }
        let nonmsg = non_message_signal(&first);
        let mut chain = Some((first, last));
        self.try_enqueue_buffer(progress, slot, num_msgs != 0, nonmsg, |queue| {
            let (first, last) = chain.take().expect("chain is published once");
            queue.enqueue_signals(first, last, last_next, num_msgs)
        })
        .ok_or_else(|| chain.expect("an unqueued chain is still owned"))
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10261 (erts_proc_sig_queue_try_enqueue_to_buffer),
    // OTP-29.1.1. Callers with MSGQ held enqueue directly to the outer signal queue.
    fn try_enqueue_buffer(
        &self,
        progress: &Progress,
        slot: impl FnOnce() -> usize,
        msgs: bool,
        nonmsg: bool,
        append: impl FnOnce(&mut SignalQueue<T>) -> u32,
    ) -> Option<u32> {
        let enqueued = self.with_buffers(progress, |buffers| {
            let slot = slot() % SIGNAL_BUFFER_COUNT;
            let mut buffer = buffers.slots[slot].0.lock();
            if !buffer.alive {
                return None;
            }
            let bit = 1u64 << slot;
            let mut restarted = false;
            let mut nonempty_slots_before = 0;
            // Runs more than once only while another thread flushes the buffers: the restart
            // keeps the announcement in `msgs_in_slots` / `nonmsgs_in_slots` from being lost.
            loop {
                if msgs && !buffers.msgs_in_slots.load(Ordering::Relaxed) {
                    buffers.msgs_in_slots.store(true, Ordering::Relaxed);
                }
                if nonmsg && !buffers.nonmsgs_in_slots.load(Ordering::Relaxed) {
                    buffers.nonmsgs_in_slots.store(true, Ordering::Relaxed);
                }
                let slots_before = if buffer.queue.is_empty() {
                    // The slot becomes nonempty before the signal is in it, so a flush that
                    // clears the mask finds the signal or the slot is visited again.
                    buffers.nonempty_slots.fetch_or(bit, Ordering::SeqCst)
                } else {
                    let slots_before = buffers.nonempty_slots.load(Ordering::SeqCst);
                    if slots_before & bit == 0 {
                        // A flush has not yet reached this buffer and soon empties it.
                        break;
                    }
                    slots_before
                };
                if !restarted {
                    nonempty_slots_before = slots_before;
                }
                if (msgs && !buffers.msgs_in_slots.load(Ordering::Relaxed))
                    || (nonmsg && !buffers.nonmsgs_in_slots.load(Ordering::Relaxed))
                {
                    restarted = true;
                    continue;
                }
                break;
            }
            let state = self.state().load(Ordering::Relaxed);
            let set = append(&mut buffer.queue);
            let state = self.set_enqueued_flags(state, set);
            self.buffer_enqueues.fetch_add(1, Ordering::Relaxed);
            // proc_sig_queue_unlock_buffer.
            drop(buffer);
            Some((state, nonempty_slots_before == 0))
        });
        let (state, first_nonempty) = enqueued.flatten()?;
        // Port of erts/emulator/beam/erl_proc_sig_queue.c:10379-10409, OTP-29.1.1: the slot was
        // empty and no other slot was marked nonempty, so the receiver may hold
        // ERTS_PROC_LOCK_MSGQ after a fetch that found nothing, about to clear
        // ERTS_PSFLG_ACTIVE and sleep under it. Waiting until it releases the lock keeps the
        // notification that follows from being overwritten by that sleep request.
        if first_nonempty {
            crate::process_lock::flags::erts_proc_lock_wait_until_released(
                &self.lock,
                ERTS_PROC_LOCK_MSGQ,
            );
        }
        Some(state)
    }

    /// Publish an already linked message chain, with MSGQ optionally held by `enif_send`.
    // Port of erts/emulator/beam/erl_message.c:372 (queue_messages), OTP-29.1.1.
    pub(crate) fn queue_messages(
        &self,
        progress: &Progress,
        from: arinsal_term::Term,
        messages: &mut SignalQueue<T>,
        num_msgs: usize,
        msgq: Option<ProcLockGuard<'_, SignalQueue<T>>>,
    ) -> Option<u32> {
        let nonmsg = messages.has_non_messages();
        let nmsgs = usize::from(nonmsg);
        let set = Self::in_queue_flags(num_msgs + nmsgs, nmsgs);
        if msgq.is_none()
            && self.buffers.is_occupied()
            && let Some(state) = self.try_enqueue_buffer(
                progress,
                || crate::signal_buffer_slot(from),
                num_msgs != 0,
                nonmsg,
                |queue| {
                    queue.append(messages);
                    set
                },
            )
        {
            return Some(state);
        }
        let mut queue = msgq.unwrap_or_else(|| self.lock_msgq());
        let state = self.state().load(Ordering::Relaxed);
        if state & (psflg::EXITING | psflg::FREE) != 0 {
            return None;
        }
        self.maybe_install_buffers_locked(state);
        let later_op = if state & psflg::OFF_HEAP_MSGQ != 0 {
            self.flush_buffers_locked(&mut queue, true)
        } else {
            None
        };
        queue.append(messages);
        let state = self.set_enqueued_flags(state, set);
        drop(queue);
        if let Some(args) = later_op {
            arinsal_drv::misc_aux_work::erts_schedule_thr_prgr_later_cleanup_op_from_thread(
                args.func,
                args.data,
                args.lop,
                args.size.expect("buffer deinstallation is a cleanup op"),
            );
        }
        Some(state)
    }

    /// Flush the per sender buffers into the queue and remove them, as a process whose message
    /// queue goes on heap does; returns the later op that releases the buffer array.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10597 (erts_proc_sig_queue_flush_and_deinstall_buffers),
    // OTP-29.1.1.
    #[cfg(test)]
    pub(crate) fn flush_and_deinstall_buffers(&self) -> Option<thr_progress_raw::LaterOpArgs> {
        if !self.buffers.is_occupied() {
            return None;
        }
        let mut queue = self.erts_proc_lock_msgq();
        self.uninstall_buffers_locked(&mut queue)
    }

    /// Force installation for the test hook that enables OTP's adaptive optimization; a
    /// process without `ERTS_PSFLG_OFF_HEAP_MSGQ` gets none.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10700-10718, OTP-29.1.1.
    pub(crate) fn force_buffers_enabled(&self) -> bool {
        let _queue = self.erts_proc_lock_msgq();
        if self.state().load(Ordering::Acquire) & psflg::OFF_HEAP_MSGQ == 0 {
            return false;
        }
        self.install_buffers_locked();
        true
    }

    /// Install buffers once enough contention was counted; the caller holds the msgq lock.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10658 (erts_proc_sig_queue_maybe_install_buffers),
    // OTP-29.1.1: `state & ERTS_PSFLG_OFF_HEAP_MSGQ`; the counter limit is checked right after
    // the lock is taken, before the signal is enqueued.
    fn maybe_install_buffers_locked(&self, state: u32) {
        if state & psflg::OFF_HEAP_MSGQ != 0
            && !self.buffers.is_occupied()
            && self.contention_count.load(Ordering::Relaxed) > BUFFER_CONTENTION_INSTALL_LIMIT
        {
            self.install_buffers_locked();
        }
    }

    /// Install fresh buffers; the caller holds the msgq lock.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10661-10694
    // (erts_proc_sig_queue_maybe_install_buffers), OTP-29.1.1: the pointer is published with
    // release order after the array is initialized.
    fn install_buffers_locked(&self) {
        if self.state().load(Ordering::Relaxed) & psflg::FREE != 0 || self.buffers.is_occupied() {
            return;
        }
        self.contention_count.store(0, Ordering::Relaxed);
        self.flush_rounds_left
            .store(BUFFER_FLUSH_ROUNDS, Ordering::Relaxed);
        self.buffer_enqueues.store(0, Ordering::Relaxed);
        self.enqueues_since_decision.store(0, Ordering::Relaxed);
        let mut slots: Box<[_]> = (0..SIGNAL_BUFFER_COUNT)
            .map(|_| {
                PaddedBuffer(Mutex::new(SignalBuffer {
                    alive: true,
                    queue: SignalQueue::new_unbound(),
                }))
            })
            .collect();
        for slot in &mut slots {
            slot.0.get_mut().queue.init();
        }
        self.buffers.store(Arc::new(SignalBuffers {
            nonempty_slots: AtomicU64::new(0),
            msgs_in_slots: AtomicBool::new(false),
            nonmsgs_in_slots: AtomicBool::new(false),
            slots,
        }));
    }

    /// Flush, mark dead and remove the buffers; the caller holds the msgq lock.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10596-10655
    // (erts_proc_sig_queue_flush_and_deinstall_buffers), OTP-29.1.1: only the msgq lock holder
    // installs or removes the array, so it reads the pointer without a reference; the array is
    // freed by a later operation after thread progress (`take`).
    pub(crate) fn uninstall_buffers_locked(
        &self,
        queue: &mut SignalQueue<T>,
    ) -> Option<thr_progress_raw::LaterOpArgs> {
        self.buffers.with_managed(|buffers| {
            for buffer in &buffers.slots {
                let mut buffer = buffer.0.lock();
                buffer.alive = false;
                Self::take_buffered(&mut buffer, queue);
            }
            // Nothing can be enqueued to the buffer array beyond this point.
            buffers.nonmsgs_in_slots.store(false, Ordering::Relaxed);
            buffers.msgs_in_slots.store(false, Ordering::Relaxed);
            buffers.nonempty_slots.store(0, Ordering::SeqCst);
        })?;
        let (buffers, later_op) = self.buffers.take_deferred()?;
        drop(buffers);
        self.contention_count.store(0, Ordering::Relaxed);
        self.buffer_enqueues.store(0, Ordering::Relaxed);
        self.enqueues_since_decision.store(0, Ordering::Relaxed);
        self.flush_rounds_left
            .store(BUFFER_FLUSH_ROUNDS, Ordering::Relaxed);
        Some(later_op)
    }

    /// Move one buffer's signals to the queue tail; the caller holds the msgq lock and the
    /// buffer's lock.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (proc_sig_queue_flush_buffer), OTP-29.1.1.
    fn take_buffered(buffer: &mut SignalBuffer<T>, queue: &mut SignalQueue<T>) {
        if !buffer.queue.is_empty() {
            queue.append(&mut buffer.queue);
        }
    }

    /// Move buffered signals to the queue tail; the caller holds the msgq lock.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10532 (proc_sig_queue_flush_buffers),
    // OTP-29.1.1: the nonempty mask is exchanged to zero and only its buffers are visited.
    fn flush_buffers_locked(
        &self,
        queue: &mut SignalQueue<T>,
        adapt: bool,
    ) -> Option<thr_progress_raw::LaterOpArgs> {
        self.buffers.with_managed(|buffers| {
            buffers.msgs_in_slots.store(false, Ordering::Relaxed);
            buffers.nonmsgs_in_slots.store(false, Ordering::Relaxed);
            let mut nonempty = buffers.nonempty_slots.swap(0, Ordering::SeqCst);
            while nonempty != 0 {
                let slot = nonempty.trailing_zeros() as usize;
                nonempty &= nonempty - 1;
                Self::take_buffered(&mut buffers.slots[slot].0.lock(), queue);
            }
        })?;
        if adapt {
            let count = self.buffer_enqueues.swap(0, Ordering::AcqRel);
            let total = self
                .enqueues_since_decision
                .fetch_add(count, Ordering::AcqRel)
                + count;
            if self.flush_rounds_left.fetch_sub(1, Ordering::AcqRel) == 1 {
                if total < BUFFER_ENQUEUES_TO_KEEP {
                    return self.uninstall_buffers_locked(queue);
                }
                self.enqueues_since_decision.store(0, Ordering::Relaxed);
                self.flush_rounds_left
                    .store(BUFFER_FLUSH_ROUNDS, Ordering::Relaxed);
            }
        }
        None
    }

    /// Publish a sender-ordered block with one enqueue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1385 (signal block publication), OTP-29.1.1.
    #[cfg(test)]
    pub(crate) fn push_block(&self, values: Vec<T>) -> Option<thr_progress_raw::LaterOpArgs> {
        let mut values = values;
        self.push_block_reuse(&mut values)
    }

    /// Publish a block, leaving the producer's (now empty) vector for reuse.
    #[cfg(test)]
    pub(crate) fn push_block_reuse(
        &self,
        values: &mut Vec<T>,
    ) -> Option<thr_progress_raw::LaterOpArgs> {
        if values.is_empty() {
            return None;
        }
        let mut block = SignalQueue::new_unbound();
        block.init();
        for value in values.drain(..) {
            block.push_back(value);
        }
        let set = Self::queue_bits(&block);
        let mut queue = self.lock_msgq();
        let later_op = self
            .buffers
            .is_occupied()
            .then(|| self.flush_buffers_locked(&mut queue, true))
            .flatten();
        queue.append(&mut block);
        self.enqueued_set_locked(set);
        later_op
    }

    /// Publish a sender ordered block through the matching per sender buffers.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10261, OTP-29.1.1.
    /// Fails once the receiver closed its queue; the signals not enqueued stay in `values`.
    pub(crate) fn push_block_routed(
        &self,
        progress: &Progress,
        values: &mut Vec<OwnedSignal<T>>,
        sender_slot: impl Fn(&OwnedSignal<T>) -> usize,
    ) -> Result<(), QueueClosed> {
        if values.is_empty() {
            return Ok(());
        }
        if !self.buffers.is_occupied() {
            let mut block = SignalQueue::new_unbound();
            block.init();
            let mut queue = self.lock_msgq();
            self.maybe_install_buffers_locked(self.state().load(Ordering::Relaxed));
            if self.state().load(Ordering::Relaxed) & psflg::FREE != 0 {
                return Err(QueueClosed);
            }
            for signal in values.drain(..) {
                block.push_back_node(signal);
            }
            let set = Self::queue_bits(&block);
            queue.append(&mut block);
            self.enqueued_set_locked(set);
            drop(queue);
            return Ok(());
        }
        let mut pending = std::mem::take(values).into_iter();
        while let Some(mut signal) = pending.next() {
            let slot = sender_slot(&signal);
            let num_msgs = usize::from(!non_message_signal(&signal));
            SignalQueue::prepare_signal_run(&mut signal, None, num_msgs);
            if let Err((signal, _)) = self.try_push_buffer(
                progress,
                || slot,
                signal,
                None,
                std::ptr::null_mut(),
                num_msgs,
            ) {
                let mut queue = self.lock_msgq();
                if self.state().load(Ordering::Relaxed) & psflg::FREE != 0 {
                    values.push(signal);
                    values.extend(pending);
                    return Err(QueueClosed);
                }
                let nmsg = usize::from(non_message_signal(&signal));
                queue.push_back_node(signal);
                self.enqueued_locked(1, nmsg);
            }
        }
        Ok(())
    }

    /// Whether any signal waits in the in-queue or its buffers.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1547 (pending signal probe), OTP-29.1.1.
    pub fn has_pending(&self) -> bool {
        self.state().load(Ordering::SeqCst) & psflg::SIG_IN_Q != 0
    }

    /// Take the whole in-queue, in order, for the receiver's inner queue: the
    /// receiver handles the signals and moves the messages into its own message queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:1997 (erts_proc_sig_fetch: the outer
    // queue is spliced onto the end of the inner queue under the msgq lock), OTP-29.1.1.
    ///
    /// `into` is the middle queue (`sig_qs.cont`) and `msgq` the message queue. Only
    /// messages and nothing in the middle queue (and `!recv_traced()`: erts `ERTS_MSG_RECV_TRACED`)
    /// splice straight onto `msgq`; otherwise the fetch goes to the middle queue and
    /// `ERTS_PSFLG_SIG_Q` is set in the same read-modify-write that clears the in-queue bits.
    pub(crate) fn take_all(
        &self,
        into: &mut SigCont<'_, T>,
        msgq: &mut MessageQueueList<T>,
        recv_traced: impl FnOnce() -> bool,
    ) -> Fetched {
        let mut queue = self.lock_msgq();
        self.erts_proc_sig_fetch__(&mut queue, into, msgq, recv_traced)
    }

    /// The final fetch of `erts_proc_sig_receive_helper`: take the msgq lock, splice the
    /// in-queue onto `into` as [`Self::take_all`], and when nothing was queued keep the lock
    /// held (`ERTS_PROC_LOCKS_MSG_RECEIVE`) for the wait instruction the receive continues at,
    /// which clears `ERTS_PSFLG_ACTIVE` under it and releases it
    /// ([`Self::release_receive_lock`]). `recv_traced` is `ERTS_MSG_RECV_TRACED(c_p)`, read
    /// only when the in-queue could go straight onto the message queue. Returns the fetch
    /// result and whether the lock stays held.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:7767-7795 (erts_proc_sig_receive_helper:
    // erts_proc_sig_queue_lock, erts_proc_sig_fetch, "return with message queue locked"),
    // OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn take_all_or_keep_locked(
        &self,
        into: &mut SigCont<'_, T>,
        msgq: &mut MessageQueueList<T>,
        recv_traced: impl FnOnce() -> bool,
    ) -> (Fetched, bool) {
        debug_assert!(
            into.is_empty(),
            "the receive helper fetches with an empty middle queue"
        );
        let mut queue = self.lock_msgq();
        let fetched = self.erts_proc_sig_fetch__(&mut queue, into, msgq, recv_traced);
        // erts_msgq_peek_msg: a message the fetch moved directly onto the message queue is
        // returned with the lock released; nothing in either queue keeps it for the wait.
        if into.is_empty() && msgq.peek().is_none() {
            msgq_lock::keep_locked(queue);
            return (fetched, true);
        }
        (fetched, false)
    }

    /// `beam_jit_take_receive_lock`: take `ERTS_PROC_LOCKS_MSG_RECEIVE` for a wait not reached
    /// from the receive helper (`wait_unlocked`, `wait_timeout_unlocked`).
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:1188-1190 (beam_jit_take_receive_lock),
    // OTP-29.1.1.
    pub(crate) fn take_receive_lock(&self) {
        msgq_lock::keep_locked(self.lock_msgq());
    }

    /// Release the msgq lock the receive took (`erts_proc_unlock(c_p,
    /// ERTS_PROC_LOCKS_MSG_RECEIVE)` in beam_jit_wait_locked, beam_jit_wait_timeout and
    /// beam_jit_timeout_locked).
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:1192-1256, OTP-29.1.1.
    pub(crate) fn release_receive_lock(&self) {
        msgq_lock::release_kept(&self.msgq, &self.lock);
    }

    /// A wait outside a receive (erts_hibernate): under the msgq lock, clear
    /// `ERTS_PSFLG_ACTIVE` when no signal is queued. Returns whether it was cleared; when not,
    /// queued signals keep the process active and its next fetch takes them.
    // Port of erts/emulator/beam/beam_common.c:1584-1596 (erts_hibernate: `if
    // (!erts_proc_sig_fetch(c_p)) erts_atomic32_read_band_relb(&c_p->state,
    // ~ERTS_PSFLG_ACTIVE)` under ERTS_PROC_LOCK_MSGQ), OTP-29.1.1.
    pub(crate) fn clear_active_unless_queued(&self) -> bool {
        let queue = self.lock_msgq();
        // A buffered signal keeps its slot's `nonempty_slots` bit until a flush under this
        // lock takes it.
        let buffered = self
            .buffers
            .with_managed(|buffers| buffers.nonempty_slots.load(Ordering::SeqCst) != 0)
            .unwrap_or(false);
        if !queue.is_empty() || buffered {
            return false;
        }
        self.state().fetch_and(!psflg::ACTIVE, Ordering::Release);
        true
    }

    /// The fetch of the outer queue under the msgq lock.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1332 (erts_proc_sig_fetch__), OTP-29.1.1:
    // flush the buffers; with nothing queued return when no in-queue flag needs clearing; an
    // outer queue without non-message signals, with an empty middle queue and no receive
    // tracing is spliced onto the message queue (`*sig_qs.last = sig_inq.first`, `mq_len +=
    // sig_inq.mlenoffs`), otherwise onto the middle queue with `ERTS_PSFLG_SIG_Q`, its
    // non-message chain linked after `sig_qs.nmsigs.last` and the offsets carried over
    // (`SigCont::append`); then the in-queue flags are cleared.
    // `recv_traced` (`ERTS_MSG_RECV_TRACED`) is read only on that decision; the second result
    // is whether the in-queue went onto the message queue.
    #[inline(always)]
    pub(crate) fn erts_proc_sig_fetch__(
        &self,
        queue: &mut ProcLockGuard<'_, SignalQueue<T>>,
        cont: &mut SigCont<'_, T>,
        msgq: &mut MessageQueueList<T>,
        recv_traced: impl FnOnce() -> bool,
    ) -> Fetched {
        let buffers = self.buffers.is_occupied();
        // erts_proc_sig_fetch: `if (buffers || proc->sig_inq.first) erts_proc_sig_fetch__()`.
        // Without buffers every in-queue bit belongs to a signal in the in-queue: senders set
        // them under the msgq lock (`enqueued_locked`) and only this fetch clears them.
        if !buffers && queue.is_empty() {
            return Fetched::default();
        }
        let later_op = buffers
            .then(|| self.flush_buffers_locked(queue, true))
            .flatten();
        if queue.is_empty() {
            // 'clear_flags' may be set even though the in-queue is empty: only with buffers.
            if self.state().load(Ordering::Relaxed) & psflg::SIG_IN_Q == 0 {
                return Fetched {
                    later_op,
                    ..Fetched::default()
                };
            }
            let notify = self.dequeued(queue, 0);
            return Fetched {
                later_op,
                spliced: false,
                notify,
            };
        }
        let spliced = !queue.has_non_messages() && cont.is_empty() && !recv_traced();
        let set = if spliced {
            msgq.append(queue);
            0
        } else if cont.append(queue) {
            psflg::SIG_Q
        } else {
            0
        };
        let mut notify = SigNotify::default();
        if buffers {
            notify = self.dequeued(queue, set);
        } else if set == 0 {
            // `erts_atomic32_read_band_nob(&proc->state, ~clear_flags)`: the whole in-queue
            // was taken and no buffer can hold a signal.
            self.state().fetch_and(!psflg::SIG_IN_Q, Ordering::Relaxed);
        } else {
            // `erts_atomic32_read_bset_nob(&proc->state, set_flags | clear_flags, set_flags)`.
            let _ = self
                .state()
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |word| {
                    Some(word & !psflg::SIG_IN_Q | set)
                });
        }
        Fetched {
            later_op,
            spliced,
            notify,
        }
    }

    /// Take the whole in-queue when `accept` takes every queued signal; otherwise leave it.
    /// Returns the number of signals taken.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1332 (erts_proc_sig_fetch__: an outer
    // queue without non-message signals is spliced onto the message queue), OTP-29.1.1.
    pub(crate) fn take_all_if(
        &self,
        _accept: impl Fn(&T) -> bool,
        into: impl FnOnce(&mut SignalQueue<T>),
    ) -> (usize, Fetched) {
        if !self.has_pending() {
            return (0, Fetched::default());
        }
        let mut queue = self.lock_msgq();
        let later_op = self
            .buffers
            .is_occupied()
            .then(|| self.flush_buffers_locked(&mut queue, true))
            .flatten();
        if queue.has_non_messages() {
            return (
                0,
                Fetched {
                    later_op,
                    ..Fetched::default()
                },
            );
        }
        // Without non-message signals every queued signal is one of the trailing messages.
        let count = usize::try_from(queue.mlenoffs()).expect("mlenoffs is not negative");
        into(&mut queue);
        debug_assert!(queue.is_empty(), "the target took the whole queue");
        // `accept` took only messages.
        let notify = self.dequeued(&queue, 0);
        drop(queue);
        (
            count,
            Fetched {
                later_op,
                spliced: false,
                notify,
            },
        )
    }

    /// Fetch the oldest signal when `accept` takes it, for a receiver whose inner queue
    /// is empty. The receiver handles it in place, like erts' receive helper fetching
    /// the outer queue before matching.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:7730-7790 (erts_proc_sig_receive_helper),
    // OTP-29.1.1.
    pub(crate) fn fetch_first_if(
        &self,
        accept: impl FnOnce(&T) -> bool,
    ) -> (Option<OwnedSignal<T>>, Fetched) {
        let mut queue = self.lock_msgq();
        let mut fetched = Fetched {
            later_op: self
                .buffers
                .is_occupied()
                .then(|| self.flush_buffers_locked(&mut queue, true))
                .flatten(),
            ..Fetched::default()
        };
        let Some(front) = queue.front() else {
            return (None, fetched);
        };
        if !accept(front) {
            return (None, fetched);
        }
        let Some(signal) = queue.pop_front_signal() else {
            return (None, fetched);
        };
        fetched.notify = self.dequeued(&queue, 0);
        drop(queue);
        (Some(signal), fetched)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_later_op(args: Option<thr_progress_raw::LaterOpArgs>) {
        if let Some(args) = args {
            (args.func)(args.data);
        }
    }

    fn test_progress() -> Progress {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        Progress(thr_progress::init(0, 0, 0))
    }

    use crate::sig_queue::test_value::Val;

    /// A message queue and a middle queue placed where they stay, in the words of
    /// `c_p->sig_qs` they name.
    struct TestMsgq<T: SignalHost> {
        msgq: MessageQueueList<T>,
        qs: Box<arinsal_term::ErtsSignalPrivQueues>,
        token: crate::sig_queue::SigContToken,
    }

    impl<T: SignalHost> TestMsgq<T> {
        fn new() -> Self {
            let mut qs = Box::<arinsal_term::ErtsSignalPrivQueues>::default();
            let mut msgq = MessageQueueList::default();
            msgq.bind(&mut qs);
            msgq.init_in_place();
            let mut this = Self {
                msgq,
                qs,
                token: Default::default(),
            };
            this.cont().init_in_place();
            this
        }

        fn cont(&mut self) -> SigCont<'_, T> {
            SigCont::new(&mut self.qs, &mut self.token)
        }

        fn cont_len(&mut self) -> usize {
            self.cont().iter().count()
        }
    }

    impl<T: InSignal + SignalHost + Send + 'static> TestMsgq<T> {
        fn take_all(&mut self, input: &Incoming<T>, recv_traced: bool) -> Fetched {
            let mut cont = SigCont::new(&mut self.qs, &mut self.token);
            input.take_all(&mut cont, &mut self.msgq, || recv_traced)
        }

        fn take_all_or_keep_locked(
            &mut self,
            input: &Incoming<T>,
            recv_traced: bool,
        ) -> (Fetched, bool) {
            let mut cont = SigCont::new(&mut self.qs, &mut self.token);
            input.take_all_or_keep_locked(&mut cont, &mut self.msgq, || recv_traced)
        }
    }

    impl<T: SignalHost> Drop for TestMsgq<T> {
        fn drop(&mut self) {
            self.cont().clear();
        }
    }

    /// `erts_proc_sig_fetch` with receive tracing on, so every fetched signal lands in the
    /// middle queue; its signals are moved to `inner`, which the tests inspect in order.
    fn fetch_all<T: InSignal + SignalHost + Send + 'static>(
        input: &Incoming<T>,
        inner: &mut SignalQueue<T>,
    ) -> Option<thr_progress_raw::LaterOpArgs> {
        let mut qs = TestMsgq::new();
        let later_op = qs.take_all(input, true).later_op;
        while let Some(signal) = qs.cont().pop_front_signal() {
            inner.push_back_node(signal);
        }
        later_op
    }

    #[test]
    fn in_queue_state_bits_follow_enqueue_and_fetch() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut input = Incoming::default();
        input.init_queue();
        let mut inner = SignalQueue::new_unbound();
        inner.init();
        let bits =
            |input: &Incoming<Val<i32>>| input.state().load(Ordering::SeqCst) & psflg::SIG_IN_Q;
        assert_eq!(bits(&input), 0);
        let _ = input.push(Val(1));
        assert_eq!(bits(&input), psflg::MSG_SIG_IN_Q);
        let _ = input.push(Val(-1));
        assert_eq!(bits(&input), psflg::SIG_IN_Q);
        assert_eq!(
            input
                .fetch_first_if(|_| true)
                .0
                .map(OwnedSignal::into_value),
            Some(Val(1))
        );
        assert_eq!(bits(&input), psflg::NMSG_SIG_IN_Q);
        let _ = input.push(Val(2));
        run_later_op(fetch_all(&input, &mut inner));
        assert_eq!(bits(&input), 0);
        run_later_op(input.push_block(vec![Val(3), Val(4)]));
        assert_eq!(bits(&input), psflg::MSG_SIG_IN_Q);
        assert_eq!(
            input
                .take_all_if(|value| value.0 >= 0, |queue| inner.append(queue))
                .0,
            2
        );
        assert_eq!(bits(&input), 0);
        assert_eq!(inner.iter().map(|v| v.0).collect::<Vec<_>>(), [-1, 2, 3, 4]);
    }

    #[test]
    fn batch_order() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut input = Incoming::default();
        input.init_queue();
        let mut inner = SignalQueue::new_unbound();
        inner.init();
        for i in 0..10 {
            let _ = input.push(Val(i));
        }
        run_later_op(fetch_all(&input, &mut inner));
        let _ = input.push(Val(20));
        run_later_op(fetch_all(&input, &mut inner));
        assert_eq!(
            inner.iter().map(|v| v.0).collect::<Vec<_>>(),
            (0..10).chain([20]).collect::<Vec<_>>()
        );
    }

    #[test]
    fn fetch_of_messages_splices_onto_the_message_queue() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut input = Incoming::<Val<i32>>::default();
        input.init_queue();
        let mut qs = TestMsgq::new();
        for i in 0..3 {
            let _ = input.push(Val(i));
        }
        run_later_op(qs.take_all(&input, false).later_op);
        assert!(qs.cont().is_empty());
        assert_eq!(qs.msgq.len(), 3);
        let state = || input.state().load(Ordering::SeqCst);
        assert_eq!(state() & (psflg::SIG_Q | psflg::SIG_IN_Q), 0);
        // A non-message signal goes to the middle queue and raises `SIG_Q` with the clear.
        let _ = input.push(Val(-1));
        run_later_op(qs.take_all(&input, false).later_op);
        assert_eq!((qs.cont_len(), qs.msgq.len()), (1, 3));
        assert_eq!(state() & (psflg::SIG_Q | psflg::SIG_IN_Q), psflg::SIG_Q);
        // With the middle queue in use, messages follow it.
        let _ = input.push(Val(4));
        run_later_op(qs.take_all(&input, false).later_op);
        assert_eq!((qs.cont_len(), qs.msgq.len()), (2, 3));
    }

    /// The middle queue's non-message chain: each signal's value and `mlenoffs`, then
    /// `sig_qs.mlenoffs`; checks `nmsigs.last` names the chain's last signal.
    fn cont_chain(qs: &mut TestMsgq<Val<i32>>) -> (Vec<(i32, isize)>, isize) {
        let cont = qs.cont();
        let (nodes, last_ok) = cont.nm_chain();
        assert!(last_ok);
        let out = nodes
            .into_iter()
            .map(|node| {
                (
                    OwnedSignal::value_of(node).unwrap().0,
                    OwnedSignal::mlenoffs_of(node),
                )
            })
            .collect();
        (out, cont.mlenoffs())
    }

    #[test]
    fn fetch_chains_non_message_signals_into_the_middle_queue() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut input = Incoming::<Val<i32>>::default();
        input.init_queue();
        let mut qs = TestMsgq::new();
        for value in [1, -2, 3, -4] {
            let _ = input.push(Val(value));
        }
        run_later_op(qs.take_all(&input, false).later_op);
        assert_eq!(cont_chain(&mut qs), (vec![(-2, 1), (-4, 1)], 0));
        for value in [5, 6, -7, 8] {
            let _ = input.push(Val(value));
        }
        run_later_op(qs.take_all(&input, false).later_op);
        assert_eq!(cont_chain(&mut qs), (vec![(-2, 1), (-4, 1), (-7, 2)], 1));
        // Taken from the front: a message lowers the offset of the signal after it.
        assert_eq!(qs.cont().pop_front_signal().unwrap().into_value(), Val(1));
        assert_eq!(cont_chain(&mut qs), (vec![(-2, 0), (-4, 1), (-7, 2)], 1));
        let mut delayed = crate::SavedNMSignals::default();
        delayed.push(qs.cont().pop_front_signal().unwrap());
        assert_eq!(cont_chain(&mut qs), (vec![(-4, 1), (-7, 2)], 1));
        qs.cont().restore_delayed_nm_signals(&mut delayed);
        assert_eq!(cont_chain(&mut qs), (vec![(-2, 0), (-4, 1), (-7, 2)], 1));
        let mut taken = Vec::new();
        while let Some(signal) = qs.cont().pop_front_signal() {
            taken.push(signal.into_value().0);
        }
        assert_eq!(taken, [-2, 3, -4, 5, 6, -7, 8]);
        assert_eq!(cont_chain(&mut qs), (vec![], 0));
        // A signal restored into an empty middle queue is its only non-message signal.
        let _ = input.push(Val(-9));
        run_later_op(qs.take_all(&input, false).later_op);
        delayed.push(qs.cont().pop_front_signal().unwrap());
        qs.cont().restore_delayed_nm_signals(&mut delayed);
        assert_eq!(cont_chain(&mut qs), (vec![(-9, 0)], 0));
        let _ = input.push(Val(10));
        run_later_op(qs.take_all(&input, false).later_op);
        assert_eq!(cont_chain(&mut qs), (vec![(-9, 0)], 1));
    }

    #[test]
    fn receive_fetch_keeps_the_lock_only_when_nothing_is_queued() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut input = Incoming::<Val<i32>>::default();
        input.init_queue();
        let mut qs = TestMsgq::new();
        let (
            Fetched {
                later_op, spliced, ..
            },
            locked,
        ) = qs.take_all_or_keep_locked(&input, false);
        run_later_op(later_op);
        assert!(locked);
        assert!(!spliced);
        input.release_receive_lock();
        let _ = input.push(Val(1));
        let (
            Fetched {
                later_op, spliced, ..
            },
            locked,
        ) = qs.take_all_or_keep_locked(&input, false);
        run_later_op(later_op);
        assert!(!locked);
        assert!(spliced);
        assert_eq!(qs.msgq.len(), 1);
        // Receive tracing keeps the fetched messages in the middle queue: no splice.
        let _ = input.push(Val(2));
        let (
            Fetched {
                later_op, spliced, ..
            },
            locked,
        ) = qs.take_all_or_keep_locked(&input, true);
        run_later_op(later_op);
        assert!(!locked);
        assert!(!spliced);
        assert_eq!((qs.cont_len(), qs.msgq.len()), (1, 1));
    }

    #[test]
    fn concurrent_producers_keep_sender_order() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let mut input = Arc::new(Incoming::default());
        Arc::get_mut(&mut input).unwrap().init_queue();
        let done = Arc::new(AtomicUsize::new(0));
        let mut inner = SignalQueue::new_unbound();
        inner.init();
        std::thread::scope(|scope| {
            for sender in 0..4 {
                let input = input.clone();
                let done = done.clone();
                scope.spawn(move || {
                    for sequence in 0..32 {
                        let _ = input.push(Val((sender, sequence)));
                    }
                    done.fetch_add(1, Ordering::Release);
                });
            }
            while done.load(Ordering::Acquire) < 4 || input.has_pending() {
                run_later_op(fetch_all(&input, &mut inner));
                std::thread::yield_now();
            }
        });
        run_later_op(fetch_all(&input, &mut inner));
        let mut expected = [0; 4];
        while let Some(Val((sender, sequence))) = inner.pop_front() {
            assert_eq!(sequence, expected[sender]);
            expected[sender] += 1;
        }
        assert_eq!(expected, [32; 4]);
    }

    #[test]
    fn parallel_sender_buffer_flush_preserves_sender_order() {
        let mut input = Incoming::with_state(psflg::OFF_HEAP_MSGQ, 0);
        input.init_queue();
        let progress = test_progress();
        let mut inner = SignalQueue::new_unbound();
        inner.init();
        input.force_buffers_enabled();
        for sequence in 0..128 {
            input.push_routed(&progress, || 17, Val(sequence)).unwrap();
        }
        assert!(input.has_pending());
        run_later_op(fetch_all(&input, &mut inner));
        assert_eq!(
            std::iter::from_fn(|| inner.pop_front().map(|v| v.0)).collect::<Vec<_>>(),
            (0..128).collect::<Vec<_>>()
        );

        input.push_routed(&progress, || 17, Val(128)).unwrap();
        run_later_op(input.flush_and_deinstall_buffers());
        input.push_routed(&progress, || 17, Val(129)).unwrap();
        run_later_op(fetch_all(&input, &mut inner));
        assert_eq!(
            std::iter::from_fn(|| inner.pop_front().map(|v| v.0)).collect::<Vec<_>>(),
            [128, 129]
        );
    }

    /// Insert `value` into buffer `slot` from another thread while this thread holds the msgq
    /// lock in `queue`; run `locked` once the insert is in the buffer, then release the lock.
    /// The insert into an empty buffer array waits until the lock is released
    /// (erts_proc_lock_wait_until_released, erl_proc_sig_queue.c:10379-10409).
    fn insert_racing_locked_fetch<R>(
        input: &Incoming<Val<i32>>,
        progress: &Progress,
        slot: usize,
        value: i32,
        locked: impl FnOnce(&SignalQueue<Val<i32>>) -> R,
    ) -> R {
        use std::sync::atomic::AtomicBool;
        let returned = AtomicBool::new(false);
        let queue = input.lock_msgq();
        std::thread::scope(|scope| {
            let sender = scope.spawn(|| {
                input.push_routed(progress, || slot, Val(value)).unwrap();
                returned.store(true, Ordering::SeqCst);
            });
            let bit = 1u64 << slot;
            while input
                .buffers
                .with_managed(|b| b.nonempty_slots.load(Ordering::SeqCst) & bit == 0)
                != Some(false)
                || input.state().load(Ordering::SeqCst) & psflg::SIG_IN_Q == 0
            {
                std::hint::spin_loop();
            }
            let result = locked(&queue);
            std::thread::sleep(std::time::Duration::from_millis(20));
            assert!(
                !returned.load(Ordering::SeqCst),
                "the insert waits for the msgq lock its receiver holds"
            );
            drop(queue);
            sender.join().unwrap();
            assert!(returned.load(Ordering::SeqCst));
            result
        })
    }

    /// A buffer insert between the fetch's flush and its clear has its bit cleared; the fetch
    /// sets it again from `msgs_in_slots` and, the process not being active, asks for
    /// `sched_sig_notify` (erl_proc_sig_queue.c:1453-1509). The insert found the buffer array
    /// empty, so it returns only after the fetch released the msgq lock.
    #[test]
    fn fetch_sets_again_the_bits_of_a_racing_buffer_insert() {
        let mut input = Incoming::<Val<i32>>::with_state(psflg::OFF_HEAP_MSGQ, 0);
        input.init_queue();
        let progress = test_progress();
        assert!(input.force_buffers_enabled());
        let bits = || input.state().load(Ordering::SeqCst) & psflg::SIG_IN_Q;
        {
            let mut queue = input.lock_msgq();
            assert!(input.flush_buffers_locked(&mut queue, false).is_none());
        }
        let notify = insert_racing_locked_fetch(&input, &progress, 3, 1, |queue| {
            assert_eq!(bits(), psflg::MSG_SIG_IN_Q);
            let notify = input.dequeued(queue, 0);
            assert_eq!(bits(), psflg::MSG_SIG_IN_Q);
            notify
        });
        assert_eq!(
            notify,
            SigNotify {
                msig: true,
                nmsig: false
            }
        );
        // The next fetch takes the signal; nothing is buffered, so the bits stay clear.
        let mut inner = SignalQueue::new_unbound();
        inner.init();
        run_later_op(fetch_all(&input, &mut inner));
        assert_eq!(inner.iter().map(|v| v.0).collect::<Vec<_>>(), [1]);
        assert_eq!(bits(), 0);
        // A non-message signal on a process with system work scheduled needs none.
        input.state().fetch_or(psflg::ACTIVE_SYS, Ordering::SeqCst);
        let notify =
            insert_racing_locked_fetch(&input, &progress, 5, -1, |queue| input.dequeued(queue, 0));
        assert_eq!(notify, SigNotify::default());
        assert_eq!(bits(), psflg::NMSG_SIG_IN_Q);
    }

    /// An insert into a buffer while another slot is already nonempty does not wait for the
    /// msgq lock: the insert that made the first slot nonempty notified the receiver
    /// (erl_proc_sig_queue.c:10379-10383).
    #[test]
    fn buffer_insert_behind_a_nonempty_slot_does_not_wait() {
        let mut input = Incoming::<Val<i32>>::with_state(psflg::OFF_HEAP_MSGQ, 0);
        input.init_queue();
        let progress = test_progress();
        assert!(input.force_buffers_enabled());
        input.push_routed(&progress, || 7, Val(1)).unwrap();
        let _queue = input.lock_msgq();
        input.push_routed(&progress, || 9, Val(2)).unwrap();
        input.push_routed(&progress, || 7, Val(3)).unwrap();
    }

    /// Senders race with the receiver installing, flushing and removing the buffer array:
    /// nothing is lost or duplicated and each sender's order is kept.
    #[test]
    fn buffer_array_lifetime_under_install_and_removal() {
        use std::sync::atomic::AtomicUsize;
        const SENDERS: usize = 4;
        const PER_SENDER: usize = 20_000;
        let mut input = Arc::new(Incoming::<Val<(usize, usize)>>::with_state(
            psflg::OFF_HEAP_MSGQ,
            0,
        ));
        Arc::get_mut(&mut input).unwrap().init_queue();
        let progress = test_progress();
        let done = Arc::new(AtomicUsize::new(0));
        let mut inner = SignalQueue::new_unbound();
        inner.init();
        let mut round = 0usize;
        let mut later_ops = Vec::new();
        std::thread::scope(|scope| {
            for sender in 0..SENDERS {
                let (input, progress, done) = (input.clone(), progress.clone(), done.clone());
                scope.spawn(move || {
                    for sequence in 0..PER_SENDER {
                        // Same slot per sender, as the hash of the sender pid does.
                        input
                            .push_routed(&progress, || sender, Val((sender, sequence)))
                            .unwrap();
                    }
                    done.fetch_add(1, Ordering::Release);
                });
            }
            while done.load(Ordering::Acquire) < SENDERS || input.has_pending() {
                round += 1;
                match round % 4 {
                    0 => {
                        input.force_buffers_enabled();
                    }
                    1 => later_ops.extend(input.flush_and_deinstall_buffers()),
                    _ => {}
                }
                later_ops.extend(fetch_all(&input, &mut inner));
                std::thread::yield_now();
            }
        });
        later_ops.extend(fetch_all(&input, &mut inner));
        for later_op in later_ops {
            (later_op.func)(later_op.data);
        }
        let mut expected = [0; SENDERS];
        while let Some(Val((sender, sequence))) = inner.pop_front() {
            assert_eq!(sequence, expected[sender]);
            expected[sender] += 1;
        }
        assert_eq!(expected, [PER_SENDER; SENDERS]);
    }
}
