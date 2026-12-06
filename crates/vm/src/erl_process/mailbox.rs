//! The process signal in-queue (erts `ErtsSignalInQueue`) and the receiver-owned middle
//! queue with selective-receive save positions.
//! Port of erts/emulator/beam/erl_proc_sig_queue.c and erl_message.h, OTP-29.1.1.

use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use crate::Event;
use crate::proc_ref::raw::MsgqLock;
use crate::process_lock::ERTS_PROC_LOCK_MSGQ;
use crate::process_lock::flags::ErtsProcLock;
use crate::sig_queue::{OwnedSignal, SignalQueue};
use crate::thr_progress::raw as thr_progress_raw;

mod msgq_lock;
mod raw;

use raw::{BufferArraySlot, SignalBuffers};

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
    /// A code modification permission was handed off to this process.
    pub const HANDOVER_CODE_MOD_PERM: u32 = 1 << 9;
    /// A code staging permission was handed off to this process.
    pub const HANDOVER_CODE_STAGE_PERM: u32 = 1 << 10;
    /// The process is collecting garbage.
    pub const GC: u32 = 1 << 11;
}

/// A queued value: its node's tag word decides how it sets the in-queue state bits.
pub trait InSignal: arinsal_term::message::SignalHost {
    /// The tag word of the node that carries this value (`ErtsSignalCommon.tag`,
    /// `arinsal_term::message::sigtag`): a message tag is a message (`ERTS_PSFLG_MSG_SIG_IN_Q`),
    /// a signal tag a non-message signal (`ERTS_PSFLG_NMSG_SIG_IN_Q`).
    fn tag(&self) -> usize;
    /// Allocate the queue node of this value.
    fn into_node(self) -> crate::sig_queue::OwnedSignal<Self> {
        crate::sig_queue::OwnedSignal::new(self.tag(), self)
    }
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

/// A later buffer release and a scheduler notification from taking outer signals.
#[derive(Default)]
pub(crate) struct Fetched {
    pub(crate) later_op: Option<thr_progress_raw::LaterOpArgs>,
    pub(crate) notify: SigNotify,
}

/// The receiver exited and closed its in-queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueClosed;

/// One parallel sender buffer (erts `ErtsSignalInQueueBuffer`).
// Port of erts/emulator/beam/erl_message.h (ErtsSignalInQueueBuffer), OTP-29.1.1.
#[repr(C)]
struct SignalBuffer {
    /// Cleared when the buffers are uninstalled; a sender then enqueues directly.
    alive: i32,
    enqueues: usize,
    queue: SignalQueue<Event>,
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
#[repr(C)]
pub struct Incoming {
    /// `p->sig_inq_contention_counter`, updated by contending MSGQ users.
    contention_count: AtomicUsize,
    /// `p->sig_inq`: the queue `ERTS_PROC_LOCK_MSGQ` protects, a plain field reached through
    /// [`Self::msgq`] given a [`MsgqLock`].
    msgq: std::cell::UnsafeCell<SignalQueue<Event>>,
    /// `p->sig_inq_buffers`: null while the buffers are not installed.
    buffers: BufferArraySlot,
    /// `p->trace_msg_q`: the tracee's nullable message-chain pointer, a plain field under TRACE
    /// ([`crate::Process::trace_msg_q`] given a [`crate::TraceLock`]).
    pub(super) trace_msg_q: std::cell::UnsafeCell<std::mem::MaybeUninit<usize>>,
    /// `p->lock`: every lock bit, waiter bit and waiter queue of the process.
    // Port of erts/emulator/beam/erl_process.h (`erts_proc_lock_t lock` in `struct process`),
    // OTP-29.1.1.
    lock: ErtsProcLock,
}

// SAFETY: `trace_msg_q` is a plain word reached only through `Process::trace_msg_q`, which
// requires the TRACE bit of `lock`, and `msgq` only through `Incoming::msgq`, which requires
// its MSGQ bit (a mutex's contract, `Sync` for a `Send` queue); every other field is `Sync` on
// its own (the bound).
unsafe impl Sync for Incoming {}

impl Default for Incoming {
    /// The in-queue of a process no table entry holds, with its locks released as
    /// `erts_init_empty_process` releases them after `erts_proc_lock_init`.
    // Port of erts/emulator/beam/erl_process.c:13314-13315 (erts_init_empty_process),
    // OTP-29.1.1.
    fn default() -> Self {
        let input = Self::new(0);
        crate::process_lock::flags::erts_proc_unlock(
            &input.lock,
            crate::process_lock::ERTS_PROC_LOCKS_ALL,
        );
        input
    }
}

impl Incoming {
    pub(super) const NATIVE_SIZE: usize = {
        assert!(std::mem::offset_of!(Self, contention_count) == 0);
        assert!(std::mem::offset_of!(Self, msgq) == 8);
        assert!(std::mem::offset_of!(Self, buffers) == 48);
        assert!(std::mem::offset_of!(Self, trace_msg_q) == 56);
        assert!(std::mem::offset_of!(Self, lock) == 64);
        std::mem::size_of::<Self>()
    };

    /// An empty in-queue of the process with pid data `pid_data`.
    pub fn new(pid_data: u64) -> Self {
        Self {
            contention_count: AtomicUsize::new(0),
            msgq: std::cell::UnsafeCell::new(SignalQueue::new_unbound()),
            buffers: BufferArraySlot::new(),
            trace_msg_q: std::cell::UnsafeCell::new(std::mem::MaybeUninit::zeroed()),
            lock: ErtsProcLock::new(pid_data),
        }
    }
}

impl Incoming {
    /// Initialize `sig_inq.last` once the process block has its final address.
    pub(crate) fn init_queue(&mut self) {
        self.msgq.get_mut().init();
    }

    /// Set `ERTS_PSFLG_SIG_Q` while the receiver's middle signal queue holds unhandled
    /// signals, and clear it once that queue is empty.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1385, 1407 (erts_proc_sig_fetch__ sets
    // it) and 7017, 7110 (erts_proc_sig_handle_incoming clears it), OTP-29.1.1.
    pub fn set_sig_q(p_state: &AtomicU32, unhandled: bool) {
        let state = p_state.load(Ordering::Relaxed);
        if unhandled && state & psflg::SIG_Q == 0 {
            p_state.fetch_or(psflg::SIG_Q, Ordering::Relaxed);
        } else if !unhandled && state & psflg::SIG_Q != 0 {
            p_state.fetch_and(!psflg::SIG_Q, Ordering::Relaxed);
        }
    }
}

impl Incoming {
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
    fn enqueued_locked(p_state: &AtomicU32, count: usize, nmsgs: usize) -> u32 {
        Self::enqueued_set_locked(p_state, Self::in_queue_flags(count, nmsgs))
    }

    /// [`Self::enqueued_locked`] with the in-queue bits `set` of the enqueued chain.
    fn enqueued_set_locked(p_state: &AtomicU32, set: u32) -> u32 {
        Self::set_enqueued_flags(p_state, p_state.load(Ordering::Relaxed), set)
    }

    // Port of erl_proc_sig_queue.c:936-937 (enqueue_signals).
    #[inline]
    fn set_enqueued_flags(p_state: &AtomicU32, state: u32, set: u32) -> u32 {
        if state & set == set {
            return state;
        }
        p_state.fetch_or(set, Ordering::Relaxed)
    }

    /// Clear the in-queue bits of the signals a fetch took, setting `set` (`ERTS_PSFLG_SIG_Q`)
    /// in the same transition; with buffers installed, set again the bits of signals that
    /// raced into a buffer after its flush. The caller holds the msgq lock. Returns what erts
    /// hands `sched_sig_notify` when that re-set raised a bit on a process without
    /// `ERTS_PSFLG_ACTIVE` / `ERTS_PSFLG_ACTIVE_SYS`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1434-1514 (erts_proc_sig_fetch__: clear
    // `clear_flags` and set `set_flags` in one RMW; with buffers re-check `nonempty_slots` and
    // re-set from `nonmsgs_in_slots` / `msgs_in_slots`), OTP-29.1.1.
    fn dequeued(&self, p_state: &AtomicU32, queue: &SignalQueue<Event>, set: u32) -> SigNotify {
        // erts takes the whole in-queue; only `fetch_first_if` leaves signals in it, whose
        // bits stay.
        let clear = psflg::SIG_IN_Q & !Self::queue_bits(queue);
        if set == 0 {
            // `erts_atomic32_read_band_acqb`.
            p_state.fetch_and(!clear, Ordering::SeqCst);
        } else {
            // `erts_atomic32_read_bset_acqb`: `SIG_Q` becomes visible in the same transition
            // that clears the signals moved out of the in-queue.
            let _ = p_state.fetch_update(Ordering::SeqCst, Ordering::Relaxed, |word| {
                Some(word & !clear | set)
            });
        }
        // Only the msgq lock holder installs or removes the array.
        self.buffers
            .with_locked(|buffers| Self::lost_buffer_race(p_state, buffers))
            .unwrap_or_default()
    }

    /// The buffer branch after the clear: a signal inserted into a buffer after the flush
    /// may have had its bit cleared; set the bits its enqueuer announced again.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1453-1513 (erts_proc_sig_fetch__),
    // OTP-29.1.1.
    fn lost_buffer_race(p_state: &AtomicU32, buffers: &SignalBuffers) -> SigNotify {
        if buffers.nonempty_slots().load(Ordering::SeqCst) == 0 {
            return SigNotify::default();
        }
        // 'nonmsgs_in_slots' or 'msgs_in_slots' may be set even though no such signal is in
        // the buffers; a later fetch sorts that out.
        let mut set = 0;
        if buffers.nonmsgs_in_slots().load(Ordering::Relaxed) != 0 {
            set |= psflg::NMSG_SIG_IN_Q;
        }
        if buffers.msgs_in_slots().load(Ordering::Relaxed) != 0 {
            set |= psflg::MSG_SIG_IN_Q;
        }
        if set == 0 {
            // Another thread is operating on a buffer and sets them soon.
            return SigNotify::default();
        }
        // `erts_atomic32_read_bor_relb`.
        let old = p_state.fetch_or(set, Ordering::SeqCst);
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
    fn queue_bits(queue: &SignalQueue<Event>) -> u32 {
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

    /// `p->sig_inq`, under MSGQ.
    // Port of erts/emulator/beam/erl_process.h (`Process.sig_inq`, ERTS_PROC_LOCK_MSGQ),
    // OTP-29.1.1.
    #[inline(always)]
    pub fn msgq<'s>(&self, msgq: &'s mut MsgqLock<'_>) -> &'s mut SignalQueue<Event> {
        debug_assert!(msgq.is_of(&self.lock));
        // SAFETY: `msgq` holds the MSGQ bit of this in-queue's lock word, which protects the
        // queue; the guard is mutably borrowed for `'s` and borrows the lock word (and so this
        // in-queue) for longer.
        unsafe { &mut *self.msgq.get() }
    }

    /// `erts_proc_sig_queue_lock`: take the msgq lock; a busy lock counts as contention, a
    /// free one cancels one. The contention counter lives under the lock.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10240 (erts_proc_sig_queue_lock), OTP-29.1.1.
    #[inline(always)]
    pub fn lock_msgq(&self) -> MsgqLock<'_> {
        if let Some(queue) = MsgqLock::try_lock(&self.lock) {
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
    pub fn erts_proc_lock_msgq(&self) -> MsgqLock<'_> {
        MsgqLock::lock(&self.lock)
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_clear_seq_trace_tokens),
    // OTP-29.1.1. The caller holds MAIN and has blocked thread progress.
    pub(crate) fn erts_proc_sig_clear_seq_trace_tokens(
        &self,
        clear_private: impl FnOnce(),
        mut clear_token: impl FnMut(std::ptr::NonNull<arinsal_term::message::SignalNode<Event>>),
    ) {
        let mut msgq = self.erts_proc_lock_msgq();
        let queue = self.msgq(&mut msgq);
        clear_private();
        for node in queue.nodes() {
            clear_token(node);
        }
        self.buffers.with_locked(|buffers| {
            for slot in &buffers.slots {
                let mut buffer = slot.mutex.lock();
                if buffer.alive != 0 {
                    for node in buffer.queue.nodes() {
                        clear_token(node);
                    }
                }
            }
        });
    }

    /// `erts_proc_trylock(p, ERTS_PROC_LOCK_MSGQ)` in `enif_send`.
    pub(crate) fn try_lock_msgq(&self) -> Option<MsgqLock<'_>> {
        MsgqLock::try_lock(&self.lock)
    }

    /// Append an event, flushing the sender buffers first so it cannot overtake them.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:712 (signal enqueue), OTP-29.1.1.
    #[cfg(test)]
    pub(crate) fn push(
        &self,
        p_state: &AtomicU32,
        signal: OwnedSignal<Event>,
    ) -> Option<thr_progress_raw::LaterOpArgs> {
        let nmsg = usize::from(non_message_signal(&signal));
        let mut msgq = self.lock_msgq();
        let queue = self.msgq(&mut msgq);
        let later_op = self
            .buffers
            .is_occupied()
            .then(|| self.flush_buffers_locked(queue))
            .flatten();
        queue.push_back_node(signal);
        Self::enqueued_locked(p_state, 1, nmsg);
        later_op
    }

    /// Append a signal after flushing every sender buffer (`force_flush_buffers`).
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1215-1224 (proc_queue_signal with
    // `force_flush`), OTP-29.1.1.
    pub(crate) fn push_after_flush_node(
        &self,
        p_state: &AtomicU32,
        signal: OwnedSignal<Event>,
    ) -> Result<u32, OwnedSignal<Event>> {
        let mut msgq = self.lock_msgq();
        let queue = self.msgq(&mut msgq);
        if let Some(args) = self.flush_buffers_locked(queue) {
            arinsal_drv::misc_aux_work::erts_schedule_thr_prgr_later_cleanup_op_from_thread(
                args.func,
                args.data,
                args.lop,
                args.size.expect("buffer deinstallation is a cleanup op"),
            );
        }
        if p_state.load(Ordering::Relaxed) & psflg::FREE != 0 {
            return Err(signal);
        }
        let nmsg = usize::from(non_message_signal(&signal));
        queue.push_back_node(signal);
        let state = Self::enqueued_locked(p_state, 1, nmsg);
        drop(msgq);
        Ok(state)
    }

    /// Publish a distribution message in its sender's buffer or directly after flushing.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_dist_message), OTP-29.1.1.
    pub(crate) fn push_dist_message(
        &self,
        p_state: &AtomicU32,
        from: arinsal_term::Term,
        signal: OwnedSignal<Event>,
    ) -> Option<(u32, Option<thr_progress_raw::LaterOpArgs>)> {
        let signal = if !from.is_pid() && from.classify() == arinsal_term::TermKind::Pid {
            match self.try_push_buffer(
                p_state,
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
        let mut msgq = self.lock_msgq();
        let queue = self.msgq(&mut msgq);
        let state = p_state.load(Ordering::Acquire);
        if state & (psflg::EXITING | psflg::FREE) != 0 {
            return None;
        }
        let later_op = if state & psflg::OFF_HEAP_MSGQ != 0 {
            self.maybe_install_buffers_locked(state);
            self.flush_buffers_locked(queue)
        } else {
            None
        };
        queue.push_back_node(signal);
        let state = Self::enqueued_locked(p_state, 1, 0);
        Some((state, later_op))
    }

    /// Publish a signal node the sender allocated through its sender's parallel buffer when
    /// buffering is enabled (erts enqueues the `ErtsMessage` the sender built). Gives the node
    /// back once the receiver closed its queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10261 (erts_proc_sig_queue_try_enqueue_to_buffer)
    // and :712 (enqueue_signals), OTP-29.1.1. The sender's buffer slot is hashed only when
    // buffers are installed (erl_proc_sig_queue.c:10271-10288).
    pub(crate) fn push_routed_node(
        &self,
        p_state: &AtomicU32,
        slot: impl FnOnce() -> usize,
        signal: OwnedSignal<Event>,
    ) -> Result<u32, OwnedSignal<Event>> {
        let num_msgs = usize::from(!non_message_signal(&signal));
        self.push_routed_chain(p_state, slot, signal, None, num_msgs, false)
            .map_err(|(signal, _)| signal)
    }

    /// Enqueue the run `first`, `last` of one sender: into its sender buffer when the buffers
    /// are installed, else into the msgq queue under its lock. `proc_queue_signal` makes the run
    /// of the signal it held for the receiver (`pending_signal`) and the new one, which one
    /// enqueue keeps together. Gives the run back, in order, once the receiver closed its queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (proc_queue_signal: `first..last`,
    // erts_proc_sig_queue_try_enqueue_to_buffer, erts_proc_sig_queue_lock,
    // erts_proc_sig_queue_maybe_install_buffers, enqueue_signals), OTP-29.1.1.
    #[allow(clippy::too_many_arguments)] // The process state and the Erlang signal run stay separate.
    pub(crate) fn push_routed_chain(
        &self,
        p_state: &AtomicU32,
        slot: impl FnOnce() -> usize,
        mut first: OwnedSignal<Event>,
        mut last: Option<OwnedSignal<Event>>,
        num_msgs: usize,
        force_flush: bool,
    ) -> Result<u32, (OwnedSignal<Event>, Option<OwnedSignal<Event>>)> {
        let last_next = SignalQueue::prepare_signal_run(&mut first, last.as_mut(), num_msgs);
        let (first, last) = if force_flush {
            (first, last)
        } else {
            match self.try_push_buffer(p_state, slot, first, last, last_next, num_msgs) {
                Ok(state) => return Ok(state),
                Err(chain) => chain,
            }
        };
        let mut msgq = self.lock_msgq();
        let queue = self.msgq(&mut msgq);
        let state = p_state.load(Ordering::Relaxed);
        // erl_message.c:414 (queue_messages) drops ordinary message runs for an
        // exiting receiver. proc_queue_signal accepts control signals until FREE.
        if num_msgs != 0 && state & psflg::EXITING != 0 {
            return Err((first, last));
        }
        if !force_flush {
            self.maybe_install_buffers_locked(state);
        }
        // erl_proc_sig_queue.c:896 (enqueue_signals) and erl_message.c:439
        // (queue_messages): flush under MSGQ before appending to the main in-queue.
        let free = state & psflg::FREE != 0;
        let later_op = if force_flush || (!free && state & psflg::OFF_HEAP_MSGQ != 0) {
            self.flush_buffers_locked(queue)
        } else {
            None
        };
        let result = if free {
            Err((first, last))
        } else {
            let set = if num_msgs == 1 && last.is_none() {
                queue.link_message(first);
                psflg::MSG_SIG_IN_Q
            } else {
                queue.enqueue_signals(first, last, last_next, num_msgs)
            };
            Ok(Self::set_enqueued_flags(p_state, state, set))
        };
        drop(msgq);
        if let Some(args) = later_op {
            arinsal_drv::misc_aux_work::erts_schedule_thr_prgr_later_cleanup_op_from_thread(
                args.func,
                args.data,
                args.lop,
                args.size.expect("buffer deinstallation is a cleanup op"),
            );
        }
        result
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10261 (erts_proc_sig_queue_try_enqueue_to_buffer),
    // OTP-29.1.1.
    #[allow(clippy::too_many_arguments)] // The buffered enqueue takes the same signal run as MSGQ.
    fn try_push_buffer(
        &self,
        p_state: &AtomicU32,
        slot: impl FnOnce() -> usize,
        first: OwnedSignal<Event>,
        last: Option<OwnedSignal<Event>>,
        last_next: crate::sig_queue::InqField,
        num_msgs: usize,
    ) -> Result<u32, (OwnedSignal<Event>, Option<OwnedSignal<Event>>)> {
        let nonmsg = non_message_signal(&first);
        let mut chain = Some((first, last));
        self.try_enqueue_buffer(p_state, slot, num_msgs != 0, nonmsg, |queue| {
            let (first, last) = chain.take().expect("chain is published once");
            queue.enqueue_signals(first, last, last_next, num_msgs)
        })
        .ok_or_else(|| chain.expect("an unqueued chain is still owned"))
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10261 (erts_proc_sig_queue_try_enqueue_to_buffer),
    // OTP-29.1.1. Callers with MSGQ held enqueue directly to the outer signal queue.
    fn try_enqueue_buffer(
        &self,
        p_state: &AtomicU32,
        slot: impl FnOnce() -> usize,
        msgs: bool,
        nonmsg: bool,
        append: impl FnOnce(&mut SignalQueue<Event>) -> u32,
    ) -> Option<u32> {
        self.buffers
            .with_reader(|buffers| {
                let slot = slot() % SIGNAL_BUFFER_COUNT;
                let mut buffer = buffers.slots[slot].mutex.lock();
                if buffer.alive == 0 {
                    return None;
                }
                let bit = 1u64 << slot;
                let mut restarted = false;
                let mut nonempty_slots_before = 0;
                // Runs more than once only while another thread flushes the buffers: the restart
                // keeps the announcement in `msgs_in_slots` / `nonmsgs_in_slots` from being lost.
                loop {
                    if msgs && buffers.msgs_in_slots().load(Ordering::Relaxed) == 0 {
                        buffers.msgs_in_slots().store(1, Ordering::Relaxed);
                    }
                    if nonmsg && buffers.nonmsgs_in_slots().load(Ordering::Relaxed) == 0 {
                        buffers.nonmsgs_in_slots().store(1, Ordering::Relaxed);
                    }
                    let slots_before = if buffer.queue.is_empty() {
                        // The slot becomes nonempty before the signal is in it, so a flush that
                        // clears the mask finds the signal or the slot is visited again.
                        buffers.nonempty_slots().fetch_or(bit, Ordering::SeqCst)
                    } else {
                        let slots_before = buffers.nonempty_slots().load(Ordering::SeqCst);
                        if slots_before & bit == 0 {
                            // A flush has not yet reached this buffer and soon empties it.
                            break;
                        }
                        slots_before
                    };
                    if !restarted {
                        nonempty_slots_before = slots_before;
                    }
                    if (msgs && buffers.msgs_in_slots().load(Ordering::Relaxed) == 0)
                        || (nonmsg && buffers.nonmsgs_in_slots().load(Ordering::Relaxed) == 0)
                    {
                        restarted = true;
                        continue;
                    }
                    break;
                }
                let state = p_state.load(Ordering::Relaxed);
                let set = append(&mut buffer.queue);
                let state = Self::set_enqueued_flags(p_state, state, set);
                buffer.enqueues += 1;
                // proc_sig_queue_unlock_buffer.
                drop(buffer);
                // The receiver may still hold MSGQ while it prepares to sleep after an empty
                // fetch. Wait for it to release MSGQ so it cannot overwrite the notification.
                if nonempty_slots_before == 0 {
                    crate::process_lock::flags::erts_proc_lock_wait_until_released(
                        &self.lock,
                        ERTS_PROC_LOCK_MSGQ,
                    );
                }
                Some(state)
            })
            .flatten()
    }

    /// Publish an already linked run, with MSGQ optionally held by `enif_send`.
    // Port of erts/emulator/beam/erl_message.c:372 (queue_messages) and
    // erl_proc_sig_queue.c:1192-1240 (proc_queue_signal), OTP-29.1.1.
    pub(crate) fn queue_messages(
        &self,
        p_state: &AtomicU32,
        from: arinsal_term::Term,
        messages: &mut SignalQueue<Event>,
        num_msgs: usize,
        msgq: Option<MsgqLock<'_>>,
    ) -> Option<u32> {
        let nonmsg = messages.has_non_messages();
        let nmsgs = usize::from(nonmsg);
        let set = Self::in_queue_flags(num_msgs + nmsgs, nmsgs);
        if msgq.is_none()
            && let Some(state) = self.try_enqueue_buffer(
                p_state,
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
        let mut msgq = msgq.unwrap_or_else(|| self.lock_msgq());
        let queue = self.msgq(&mut msgq);
        let state = p_state.load(Ordering::Relaxed);
        if state & psflg::FREE != 0 || (num_msgs != 0 && state & psflg::EXITING != 0) {
            return None;
        }
        self.maybe_install_buffers_locked(state);
        let later_op = if state & psflg::OFF_HEAP_MSGQ != 0 {
            self.flush_buffers_locked(queue)
        } else {
            None
        };
        queue.append(messages);
        let state = Self::set_enqueued_flags(p_state, state, set);
        drop(msgq);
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
        let mut msgq = self.erts_proc_lock_msgq();
        let queue = self.msgq(&mut msgq);
        self.uninstall_buffers_locked(queue)
    }

    /// Force installation for the test hook that enables OTP's adaptive optimization; a
    /// process without `ERTS_PSFLG_OFF_HEAP_MSGQ` gets none.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10700-10718, OTP-29.1.1.
    pub(crate) fn force_buffers_enabled(&self, p_state: &AtomicU32) -> bool {
        let _queue = self.erts_proc_lock_msgq();
        let state = p_state.load(Ordering::Relaxed);
        self.contention_count
            .store(BUFFER_CONTENTION_INSTALL_LIMIT + 1, Ordering::Relaxed);
        self.maybe_install_buffers_locked(state);
        self.buffers
            .with_locked(SignalBuffers::force_locked)
            .is_some()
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
            self.contention_count.store(0, Ordering::Relaxed);
            self.buffers.install_locked();
        }
    }

    /// Flush, mark dead and remove the buffers; the caller holds the msgq lock.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10596-10655
    // (erts_proc_sig_queue_flush_and_deinstall_buffers), OTP-29.1.1: only the msgq lock holder
    // installs or removes the array, so it reads the pointer without a reference; the array is
    // freed by a later operation after thread progress (`take`).
    pub fn uninstall_buffers_locked(
        &self,
        queue: &mut SignalQueue<Event>,
    ) -> Option<thr_progress_raw::LaterOpArgs> {
        self.buffers.deinstall_locked(|buffers| {
            self.contention_count.store(0, Ordering::Relaxed);
            for buffer in &buffers.slots {
                let mut buffer = buffer.mutex.lock();
                if !buffer.queue.is_empty() {
                    queue.append(&mut buffer.queue);
                }
                buffer.alive = 0;
            }
            // Nothing can be enqueued to the buffer array beyond this point.
            buffers.nonmsgs_in_slots().store(0, Ordering::Relaxed);
            buffers.msgs_in_slots().store(0, Ordering::Relaxed);
            buffers.nonempty_slots().store(0, Ordering::Relaxed);
        })
    }

    /// Move one buffer's signals to the queue tail; the caller holds the msgq lock and the
    /// buffer's lock.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (proc_sig_queue_flush_buffer), OTP-29.1.1.
    fn take_buffered(buffer: &mut SignalBuffer, queue: &mut SignalQueue<Event>) -> usize {
        if buffer.queue.is_empty() {
            debug_assert_eq!(buffer.enqueues, 0);
            return 0;
        }
        let enqueues = std::mem::take(&mut buffer.enqueues);
        debug_assert_ne!(enqueues, 0);
        if buffer.alive != 0 {
            queue.append(&mut buffer.queue);
        }
        enqueues
    }

    /// Move buffered signals to the queue tail; the caller holds the msgq lock.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10532 (proc_sig_queue_flush_buffers),
    // OTP-29.1.1: the nonempty mask is exchanged to zero and only its buffers are visited.
    pub fn flush_buffers_locked(
        &self,
        queue: &mut SignalQueue<Event>,
    ) -> Option<thr_progress_raw::LaterOpArgs> {
        let deinstall = self.buffers.with_locked(|buffers| {
            buffers.msgs_in_slots().store(0, Ordering::Relaxed);
            buffers.nonmsgs_in_slots().store(0, Ordering::Relaxed);
            let nonempty = buffers.nonempty_slots().swap(0, Ordering::SeqCst);
            let mut enqueues = 0;
            if nonempty != 0 {
                for (slot, buffer) in buffers.slots.iter().enumerate() {
                    if nonempty & (1 << slot) != 0 {
                        enqueues += Self::take_buffered(&mut buffer.mutex.lock(), queue);
                    }
                }
            }
            buffers.record_flush_locked(enqueues)
        })?;
        deinstall
            .then(|| self.uninstall_buffers_locked(queue))
            .flatten()
    }

    /// Publish a sender-ordered block with one enqueue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1385 (signal block publication), OTP-29.1.1.
    #[cfg(test)]
    pub(crate) fn push_block(
        &self,
        p_state: &AtomicU32,
        values: Vec<OwnedSignal<Event>>,
    ) -> Option<thr_progress_raw::LaterOpArgs> {
        let mut values = values;
        self.push_block_reuse(p_state, &mut values)
    }

    /// Publish a block, leaving the producer's (now empty) vector for reuse.
    #[cfg(test)]
    pub(crate) fn push_block_reuse(
        &self,
        p_state: &AtomicU32,
        values: &mut Vec<OwnedSignal<Event>>,
    ) -> Option<thr_progress_raw::LaterOpArgs> {
        if values.is_empty() {
            return None;
        }
        let mut block = SignalQueue::new_unbound();
        block.init();
        for signal in values.drain(..) {
            block.push_back_node(signal);
        }
        let set = Self::queue_bits(&block);
        let mut msgq = self.lock_msgq();
        let queue = self.msgq(&mut msgq);
        let later_op = self
            .buffers
            .is_occupied()
            .then(|| self.flush_buffers_locked(queue))
            .flatten();
        queue.append(&mut block);
        Self::enqueued_set_locked(p_state, set);
        later_op
    }

    /// Publish a sender ordered block through the matching per sender buffers.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10261, OTP-29.1.1.
    /// Fails once the receiver closed its queue; the signals not enqueued stay in `values`.
    pub(crate) fn push_block_routed(
        &self,
        p_state: &AtomicU32,
        values: &mut Vec<OwnedSignal<Event>>,
        sender_slot: impl Fn(&OwnedSignal<Event>) -> usize,
    ) -> Result<(), QueueClosed> {
        if values.is_empty() {
            return Ok(());
        }
        if !self.buffers.is_occupied() {
            let mut block = SignalQueue::new_unbound();
            block.init();
            let mut msgq = self.lock_msgq();
            let queue = self.msgq(&mut msgq);
            self.maybe_install_buffers_locked(p_state.load(Ordering::Relaxed));
            if p_state.load(Ordering::Relaxed) & psflg::FREE != 0 {
                return Err(QueueClosed);
            }
            for signal in values.drain(..) {
                block.push_back_node(signal);
            }
            let set = Self::queue_bits(&block);
            queue.append(&mut block);
            Self::enqueued_set_locked(p_state, set);
            drop(msgq);
            return Ok(());
        }
        let mut pending = std::mem::take(values).into_iter();
        while let Some(mut signal) = pending.next() {
            let slot = sender_slot(&signal);
            let num_msgs = usize::from(!non_message_signal(&signal));
            SignalQueue::prepare_signal_run(&mut signal, None, num_msgs);
            if let Err((signal, _)) = self.try_push_buffer(
                p_state,
                || slot,
                signal,
                None,
                std::ptr::null_mut(),
                num_msgs,
            ) {
                let mut msgq = self.lock_msgq();
                let queue = self.msgq(&mut msgq);
                if p_state.load(Ordering::Relaxed) & psflg::FREE != 0 {
                    values.push(signal);
                    values.extend(pending);
                    return Err(QueueClosed);
                }
                let nmsg = usize::from(non_message_signal(&signal));
                queue.push_back_node(signal);
                Self::enqueued_locked(p_state, 1, nmsg);
            }
        }
        Ok(())
    }

    /// Keep MSGQ held for the BEAM wait instruction after a receive finds no work.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:7794 (erts_proc_sig_receive_helper),
    // OTP-29.1.1.
    pub fn keep_receive_lock(&self, queue: MsgqLock<'_>) {
        debug_assert!(queue.is_of(&self.lock));
        msgq_lock::keep_locked(queue);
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
        msgq_lock::release_kept(&self.lock);
    }

    /// A wait outside a receive (erts_hibernate): under the msgq lock, clear
    /// `ERTS_PSFLG_ACTIVE` when no signal is queued. Returns whether it was cleared; when not,
    /// queued signals keep the process active and its next fetch takes them.
    // Port of erts/emulator/beam/beam_common.c:1584-1596 (erts_hibernate: `if
    // (!erts_proc_sig_fetch(c_p)) erts_atomic32_read_band_relb(&c_p->state,
    // ~ERTS_PSFLG_ACTIVE)` under ERTS_PROC_LOCK_MSGQ), OTP-29.1.1.
    pub(crate) fn clear_active_unless_queued(&self, p_state: &AtomicU32) -> bool {
        let mut msgq = self.lock_msgq();
        let queue = self.msgq(&mut msgq);
        // A buffered signal keeps its slot's `nonempty_slots` bit until a flush under this
        // lock takes it.
        let buffered = self
            .buffers
            .with_locked(|buffers| buffers.nonempty_slots().load(Ordering::SeqCst) != 0)
            .unwrap_or(false);
        if !queue.is_empty() || buffered {
            return false;
        }
        p_state.fetch_and(!psflg::ACTIVE, Ordering::Release);
        true
    }

    /// Whether this process had a buffer array when the fetch began under MSGQ.
    #[inline(always)]
    pub fn has_buffers(&self) -> bool {
        self.buffers.is_occupied()
    }

    /// Publish the queue state after fetching the outer queue under MSGQ.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1434-1514 (erts_proc_sig_fetch__),
    // OTP-29.1.1.
    #[inline(always)]
    pub fn publish_fetch(
        &self,
        p_state: &AtomicU32,
        queue: &SignalQueue<Event>,
        buffers: bool,
        set: u32,
    ) -> SigNotify {
        debug_assert!(queue.is_empty());
        if buffers {
            return self.dequeued(p_state, queue, set);
        }
        if set == 0 {
            // `erts_atomic32_read_band_nob(&proc->state, ~clear_flags)`: the whole in-queue
            // was taken and no buffer can hold a signal.
            p_state.fetch_and(!psflg::SIG_IN_Q, Ordering::Relaxed);
        } else {
            // `erts_atomic32_read_bset_nob(&proc->state, set_flags | clear_flags, set_flags)`.
            let _ = p_state.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |word| {
                Some(word & !psflg::SIG_IN_Q | set)
            });
        }
        SigNotify::default()
    }

    /// Fetch the oldest signal, for a receiver whose inner queue is empty. The receiver
    /// handles it in place, like erts' receive helper fetching the outer queue before
    /// matching.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:7730-7790 (erts_proc_sig_receive_helper),
    // OTP-29.1.1.
    pub(crate) fn fetch_first(&self, p_state: &AtomicU32) -> (Option<OwnedSignal<Event>>, Fetched) {
        let mut msgq = self.lock_msgq();
        let queue = self.msgq(&mut msgq);
        let mut fetched = Fetched {
            later_op: self
                .buffers
                .is_occupied()
                .then(|| self.flush_buffers_locked(queue))
                .flatten(),
            ..Fetched::default()
        };
        let Some(signal) = queue.pop_front_signal() else {
            return (None, fetched);
        };
        fetched.notify = self.dequeued(p_state, queue, 0);
        drop(msgq);
        (Some(signal), fetched)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thr_progress;
    use crate::{MessageQueueList, SigCont};
    use similar_asserts::assert_eq;
    use std::sync::Arc;

    fn run_later_op(args: Option<thr_progress_raw::LaterOpArgs>) {
        if let Some(args) = args {
            (args.func)(args.data);
        }
    }

    fn test_progress() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        thr_progress::init(0, 0, 0);
    }

    use crate::sig_queue::test_value::{Val, ev_val, node_ev};

    /// A message queue and a middle queue placed where they stay, in the words of
    /// `c_p->sig_qs` they name.
    struct TestMsgq {
        qs: Box<arinsal_term::ErtsSignalPrivQueues>,
    }

    impl TestMsgq {
        fn new() -> Self {
            let mut this = Self { qs: Box::default() };
            this.msgq().init_in_place();
            this.cont().init_in_place();
            this
        }

        fn msgq(&mut self) -> MessageQueueList<'_, Event> {
            MessageQueueList::new(&mut self.qs)
        }

        fn cont(&mut self) -> SigCont<'_, Event> {
            SigCont::new(&mut self.qs)
        }

        fn msgq_len(&mut self) -> usize {
            self.msgq().len()
        }

        fn cont_len(&mut self) -> usize {
            self.cont().nodes().count()
        }
    }

    impl TestMsgq {
        fn take_all(&mut self, input: &Incoming, state: &AtomicU32, recv_traced: bool) -> Fetched {
            let mut msgq = input.lock_msgq();
            let queue = input.msgq(&mut msgq);
            self.fetch_locked(input, state, queue, recv_traced).0
        }

        fn take_all_or_keep_locked(
            &mut self,
            input: &Incoming,
            state: &AtomicU32,
            recv_traced: bool,
        ) -> (Fetched, bool, bool) {
            let mut msgq = input.lock_msgq();
            let queue = input.msgq(&mut msgq);
            let (fetched, spliced) = self.fetch_locked(input, state, queue, recv_traced);
            let locked = self.cont().is_empty() && self.msgq().peek().is_none();
            if locked {
                input.keep_receive_lock(msgq);
            }
            (fetched, spliced, locked)
        }

        fn fetch_locked(
            &mut self,
            input: &Incoming,
            state: &AtomicU32,
            queue: &mut SignalQueue<Event>,
            recv_traced: bool,
        ) -> (Fetched, bool) {
            let buffers = input.has_buffers();
            let later_op = buffers.then(|| input.flush_buffers_locked(queue)).flatten();
            let (spliced, set) = if queue.is_empty() {
                (false, 0)
            } else {
                let flags = AtomicU32::new(if recv_traced {
                    crate::erl_process::erl_trace::F_TRACE_RECEIVE
                } else {
                    0
                });
                self.msgq().splice_fetched(queue, &flags)
            };
            let notify = input.publish_fetch(state, queue, buffers, set);
            (Fetched { later_op, notify }, spliced)
        }
    }

    impl Drop for TestMsgq {
        fn drop(&mut self) {
            self.msgq().clear();
            self.cont().clear();
        }
    }

    /// `erts_proc_sig_fetch` with receive tracing on, so every fetched signal lands in the
    /// middle queue; its signals are moved to `inner`, which the tests inspect in order.
    fn fetch_all(
        input: &Incoming,
        state: &AtomicU32,
        inner: &mut SignalQueue<Event>,
    ) -> Option<thr_progress_raw::LaterOpArgs> {
        let mut qs = TestMsgq::new();
        let later_op = qs.take_all(input, state, true).later_op;
        while let Some(signal) = qs.cont().pop_front_signal() {
            inner.push_back_node(signal);
        }
        later_op
    }

    #[test]
    fn in_queue_state_bits_follow_enqueue_and_fetch() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut input = Incoming::default();
        let state = AtomicU32::new(0);
        input.init_queue();
        let mut inner = SignalQueue::new_unbound();
        inner.init();
        let bits = || state.load(Ordering::SeqCst) & psflg::SIG_IN_Q;
        assert_eq!(bits(), 0);
        let _ = input.push(&state, Val(1).ev());
        assert_eq!(bits(), psflg::MSG_SIG_IN_Q);
        let _ = input.push(&state, Val(-1).ev());
        assert_eq!(bits(), psflg::SIG_IN_Q);
        assert_eq!(input.fetch_first(&state).0.map(ev_val), Some(Val(1)));
        assert_eq!(bits(), psflg::NMSG_SIG_IN_Q);
        let _ = input.push(&state, Val(2).ev());
        run_later_op(fetch_all(&input, &state, &mut inner));
        assert_eq!(bits(), 0);
        run_later_op(input.push_block(&state, vec![Val(3).ev(), Val(4).ev()]));
        assert_eq!(bits(), psflg::MSG_SIG_IN_Q);
        run_later_op(fetch_all(&input, &state, &mut inner));
        assert_eq!(bits(), 0);
        assert_eq!(
            inner
                .nodes()
                .map(|n| node_ev::<i32>(n).0)
                .collect::<Vec<_>>(),
            [-1, 2, 3, 4]
        );
    }

    #[test]
    fn batch_order() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut input = Incoming::default();
        let state = AtomicU32::new(0);
        input.init_queue();
        let mut inner = SignalQueue::new_unbound();
        inner.init();
        for i in 0..10 {
            let _ = input.push(&state, Val(i).ev());
        }
        run_later_op(fetch_all(&input, &state, &mut inner));
        let _ = input.push(&state, Val(20).ev());
        run_later_op(fetch_all(&input, &state, &mut inner));
        assert_eq!(
            inner
                .nodes()
                .map(|n| node_ev::<i32>(n).0)
                .collect::<Vec<_>>(),
            (0..10).chain([20]).collect::<Vec<_>>()
        );
    }

    #[test]
    fn fetch_of_messages_splices_onto_the_message_queue() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut input = Incoming::default();
        let state = AtomicU32::new(0);
        input.init_queue();
        let mut qs = TestMsgq::new();
        for i in 0..3 {
            let _ = input.push(&state, Val(i).ev());
        }
        run_later_op(qs.take_all(&input, &state, false).later_op);
        assert!(qs.cont().is_empty());
        assert_eq!(qs.msgq_len(), 3);
        let flags = || state.load(Ordering::SeqCst);
        assert_eq!(flags() & (psflg::SIG_Q | psflg::SIG_IN_Q), 0);
        // A non-message signal goes to the middle queue and raises `SIG_Q` with the clear.
        let _ = input.push(&state, Val(-1).ev());
        run_later_op(qs.take_all(&input, &state, false).later_op);
        assert_eq!((qs.cont_len(), qs.msgq_len()), (1, 3));
        assert_eq!(flags() & (psflg::SIG_Q | psflg::SIG_IN_Q), psflg::SIG_Q);
        // With the middle queue in use, messages follow it.
        let _ = input.push(&state, Val(4).ev());
        run_later_op(qs.take_all(&input, &state, false).later_op);
        assert_eq!((qs.cont_len(), qs.msgq_len()), (2, 3));
    }

    /// The middle queue's non-message chain: each signal's value and `mlenoffs`, then
    /// `sig_qs.mlenoffs`; checks `nmsigs.last` names the chain's last signal.
    fn cont_chain(qs: &mut TestMsgq) -> (Vec<(i32, isize)>, isize) {
        let cont = qs.cont();
        let (nodes, last_ok) = cont.nm_chain();
        assert!(last_ok);
        let out = nodes
            .into_iter()
            .map(|node| {
                (
                    node_ev::<i32>(node.cast()).0,
                    arinsal_term::message::ErtsMessageRef::mlenoffs(node),
                )
            })
            .collect();
        (out, cont.mlenoffs())
    }

    #[test]
    fn fetch_chains_non_message_signals_into_the_middle_queue() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut input = Incoming::default();
        let state = AtomicU32::new(0);
        input.init_queue();
        let mut qs = TestMsgq::new();
        for value in [1, -2, 3, -4] {
            let _ = input.push(&state, Val(value).ev());
        }
        run_later_op(qs.take_all(&input, &state, false).later_op);
        assert_eq!(cont_chain(&mut qs), (vec![(-2, 1), (-4, 1)], 0));
        for value in [5, 6, -7, 8] {
            let _ = input.push(&state, Val(value).ev());
        }
        run_later_op(qs.take_all(&input, &state, false).later_op);
        assert_eq!(cont_chain(&mut qs), (vec![(-2, 1), (-4, 1), (-7, 2)], 1));
        // Taken from the front: a message lowers the offset of the signal after it.
        assert_eq!(ev_val(qs.cont().pop_front_signal().unwrap()), Val(1));
        assert_eq!(cont_chain(&mut qs), (vec![(-2, 0), (-4, 1), (-7, 2)], 1));
        let mut delayed = crate::SavedNMSignals::default();
        delayed.push(qs.cont().pop_front_signal().unwrap());
        assert_eq!(cont_chain(&mut qs), (vec![(-4, 1), (-7, 2)], 1));
        qs.cont().restore_delayed_nm_signals(&mut delayed);
        assert_eq!(cont_chain(&mut qs), (vec![(-2, 0), (-4, 1), (-7, 2)], 1));
        let mut taken = Vec::new();
        while let Some(signal) = qs.cont().pop_front_signal() {
            taken.push(ev_val::<i32>(signal).0);
        }
        assert_eq!(taken, [-2, 3, -4, 5, 6, -7, 8]);
        assert_eq!(cont_chain(&mut qs), (vec![], 0));
        // A signal restored into an empty middle queue is its only non-message signal.
        let _ = input.push(&state, Val(-9).ev());
        run_later_op(qs.take_all(&input, &state, false).later_op);
        delayed.push(qs.cont().pop_front_signal().unwrap());
        qs.cont().restore_delayed_nm_signals(&mut delayed);
        assert_eq!(cont_chain(&mut qs), (vec![(-9, 0)], 0));
        let _ = input.push(&state, Val(10).ev());
        run_later_op(qs.take_all(&input, &state, false).later_op);
        assert_eq!(cont_chain(&mut qs), (vec![(-9, 0)], 1));
    }

    /// A handling pass over the middle queue: each message run before a non-message signal
    /// is counted into `mq_len` from that signal's `mlenoffs` and spliced into the message
    /// queue up to the signal; the run after the last signal comes from `sig_qs.mlenoffs`.
    /// `last` ends at the spliced run and a save pointer at the end names the next run.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:6320-6334, 6980-7112
    // (erts_proc_sig_handle_incoming), OTP-29.1.1.
    #[test]
    fn handling_pass_splices_message_runs_up_to_each_non_message_signal() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut input = Incoming::default();
        let state = AtomicU32::new(0);
        input.init_queue();
        let mut qs = TestMsgq::new();
        for value in [1, -2, 3, 4, -5, 6] {
            let _ = input.push(&state, Val(value).ev());
        }
        run_later_op(qs.take_all(&input, &state, false).later_op);
        assert_eq!(cont_chain(&mut qs), (vec![(-2, 1), (-5, 2)], 1));
        assert_eq!(qs.msgq_len(), 0);
        let pass = |qs: &mut TestMsgq| {
            let (_, sig, tag) = qs.cont().account_next_nm_sig()?;
            assert!(arinsal_term::message::sigtag::is_signal(tag));
            qs.cont().splice_to_inner(None);
            Some(ev_val(qs.cont().remove_nm_sig(sig, None)).0)
        };
        assert_eq!(pass(&mut qs), Some(-2));
        assert_eq!((qs.msgq_len(), msgq_values(&mut qs)), (1, vec![1]));
        assert_eq!(cont_chain(&mut qs), (vec![(-5, 2)], 1));
        qs.msgq().set_save_end();
        assert!(qs.msgq().peek().is_none());
        assert_eq!(pass(&mut qs), Some(-5));
        assert_eq!((qs.msgq_len(), msgq_values(&mut qs)), (3, vec![1, 3, 4]));
        assert_eq!(qs.msgq().peek().map(Val::of), Some(Val(3)));
        // `nmsigs.last` is cleared only when the pass stops with no next signal.
        assert_eq!(pass(&mut qs), None);
        assert!(qs.cont().finish_non_messages());
        assert_eq!(cont_chain(&mut qs), (vec![], 1));
        qs.cont().account_message_run();
        qs.cont().splice_to_inner(None);
        assert!(qs.cont().is_empty());
        assert_eq!((qs.msgq_len(), msgq_values(&mut qs)), (4, vec![1, 3, 4, 6]));
        assert_eq!(cont_chain(&mut qs), (vec![], 0));
        // `last` names the end of the joined run.
        qs.msgq().push_back(Val(7).ev());
        assert_eq!(msgq_values(&mut qs), [1, 3, 4, 6, 7]);
        qs.msgq().set_save_first();
        while qs.msgq().unlink_at_save().is_some() {}
        assert_eq!((qs.msgq_len(), qs.msgq().is_empty()), (0, true));
    }

    fn msgq_values(qs: &mut TestMsgq) -> Vec<i32> {
        values(&qs.msgq())
    }

    fn values(list: &MessageQueueList<'_, Event>) -> Vec<i32> {
        list.iter().map(|v| Val::<i32>::of(v).0).collect()
    }

    #[test]
    fn receive_fetch_keeps_the_lock_only_when_nothing_is_queued() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut input = Incoming::default();
        let state = AtomicU32::new(0);
        input.init_queue();
        let mut qs = TestMsgq::new();
        let (Fetched { later_op, .. }, spliced, locked) =
            qs.take_all_or_keep_locked(&input, &state, false);
        run_later_op(later_op);
        assert!(locked);
        assert!(!spliced);
        input.release_receive_lock();
        let _ = input.push(&state, Val(1).ev());
        let (Fetched { later_op, .. }, spliced, locked) =
            qs.take_all_or_keep_locked(&input, &state, false);
        run_later_op(later_op);
        assert!(!locked);
        assert!(spliced);
        assert_eq!(qs.msgq_len(), 1);
        // Receive tracing keeps the fetched messages in the middle queue: no splice.
        let _ = input.push(&state, Val(2).ev());
        let (Fetched { later_op, .. }, spliced, locked) =
            qs.take_all_or_keep_locked(&input, &state, true);
        run_later_op(later_op);
        assert!(!locked);
        assert!(!spliced);
        assert_eq!((qs.cont_len(), qs.msgq_len()), (1, 1));
    }

    #[test]
    fn concurrent_producers_keep_sender_order() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        use std::sync::atomic::{AtomicUsize, Ordering};
        let mut input = Arc::new(Incoming::default());
        let state = AtomicU32::new(0);
        Arc::get_mut(&mut input).unwrap().init_queue();
        let done = Arc::new(AtomicUsize::new(0));
        let mut inner = SignalQueue::new_unbound();
        inner.init();
        std::thread::scope(|scope| {
            for sender in 0..4 {
                let input = input.clone();
                let done = done.clone();
                let state = &state;
                scope.spawn(move || {
                    for sequence in 0..32 {
                        let _ = input.push(state, Val((sender, sequence)).ev());
                    }
                    done.fetch_add(1, Ordering::Release);
                });
            }
            while done.load(Ordering::Acquire) < 4
                || state.load(Ordering::SeqCst) & psflg::SIG_IN_Q != 0
            {
                run_later_op(fetch_all(&input, &state, &mut inner));
                std::thread::yield_now();
            }
        });
        run_later_op(fetch_all(&input, &state, &mut inner));
        let mut expected = [0; 4];
        while let Some(Val((sender, sequence))) = inner.pop_front_signal().map(ev_val) {
            assert_eq!(sequence, expected[sender]);
            expected[sender] += 1;
        }
        assert_eq!(expected, [32; 4]);
    }

    #[test]
    fn parallel_sender_buffer_flush_preserves_sender_order() {
        let mut input = Incoming::default();
        let state = AtomicU32::new(psflg::OFF_HEAP_MSGQ);
        input.init_queue();
        test_progress();
        let mut inner = SignalQueue::new_unbound();
        inner.init();
        input.force_buffers_enabled(&state);
        for sequence in 0..128 {
            assert!(
                input
                    .push_routed_node(&state, || 17, Val(sequence).ev())
                    .is_ok()
            );
        }
        assert!(state.load(Ordering::SeqCst) & psflg::SIG_IN_Q != 0);
        run_later_op(fetch_all(&input, &state, &mut inner));
        assert_eq!(
            std::iter::from_fn(|| inner.pop_front_signal().map(ev_val::<i32>).map(|v| v.0))
                .collect::<Vec<_>>(),
            (0..128).collect::<Vec<_>>()
        );

        assert!(input.push_routed_node(&state, || 17, Val(128).ev()).is_ok());
        run_later_op(input.flush_and_deinstall_buffers());
        assert!(input.push_routed_node(&state, || 17, Val(129).ev()).is_ok());
        run_later_op(fetch_all(&input, &state, &mut inner));
        assert_eq!(
            std::iter::from_fn(|| inner.pop_front_signal().map(ev_val::<i32>).map(|v| v.0))
                .collect::<Vec<_>>(),
            [128, 129]
        );
    }

    /// Insert `value` into buffer `slot` from another thread while this thread holds the msgq
    /// lock in `queue`; run `locked` once the insert is in the buffer, then release the lock.
    /// The insert into an empty buffer array waits until the lock is released
    /// (erts_proc_lock_wait_until_released, erl_proc_sig_queue.c:10379-10409).
    fn insert_racing_locked_fetch<R>(
        input: &Incoming,
        state: &AtomicU32,
        slot: usize,
        value: i32,
        locked: impl FnOnce(&SignalQueue<Event>) -> R,
    ) -> R {
        use std::sync::atomic::AtomicBool;
        let returned = AtomicBool::new(false);
        let mut msgq = input.lock_msgq();
        std::thread::scope(|scope| {
            let sender = scope.spawn(|| {
                assert!(
                    input
                        .push_routed_node(state, || slot, Val(value).ev())
                        .is_ok()
                );
                returned.store(true, Ordering::SeqCst);
            });
            let bit = 1u64 << slot;
            while input
                .buffers
                .with_locked(|b| b.nonempty_slots().load(Ordering::SeqCst) & bit == 0)
                != Some(false)
                || state.load(Ordering::SeqCst) & psflg::SIG_IN_Q == 0
            {
                std::hint::spin_loop();
            }
            let result = locked(input.msgq(&mut msgq));
            std::thread::sleep(std::time::Duration::from_millis(20));
            assert!(
                !returned.load(Ordering::SeqCst),
                "the insert waits for the msgq lock its receiver holds"
            );
            drop(msgq);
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
        let mut input = Incoming::default();
        let state = AtomicU32::new(psflg::OFF_HEAP_MSGQ);
        input.init_queue();
        test_progress();
        assert!(input.force_buffers_enabled(&state));
        let bits = || state.load(Ordering::SeqCst) & psflg::SIG_IN_Q;
        {
            let mut msgq = input.lock_msgq();
            let queue = input.msgq(&mut msgq);
            assert!(input.flush_buffers_locked(queue).is_none());
        }
        let notify = insert_racing_locked_fetch(&input, &state, 3, 1, |queue| {
            assert_eq!(bits(), psflg::MSG_SIG_IN_Q);
            let notify = input.dequeued(&state, queue, 0);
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
        run_later_op(fetch_all(&input, &state, &mut inner));
        assert_eq!(
            inner
                .nodes()
                .map(|n| node_ev::<i32>(n).0)
                .collect::<Vec<_>>(),
            [1]
        );
        assert_eq!(bits(), 0);
        // A non-message signal on a process with system work scheduled needs none.
        state.fetch_or(psflg::ACTIVE_SYS, Ordering::SeqCst);
        let notify = insert_racing_locked_fetch(&input, &state, 5, -1, |queue| {
            input.dequeued(&state, queue, 0)
        });
        assert_eq!(notify, SigNotify::default());
        assert_eq!(bits(), psflg::NMSG_SIG_IN_Q);
    }

    /// An insert into a buffer while another slot is already nonempty does not wait for the
    /// msgq lock: the insert that made the first slot nonempty notified the receiver
    /// (erl_proc_sig_queue.c:10379-10383).
    #[test]
    fn buffer_insert_behind_a_nonempty_slot_does_not_wait() {
        let mut input = Incoming::default();
        let state = AtomicU32::new(psflg::OFF_HEAP_MSGQ);
        input.init_queue();
        test_progress();
        assert!(input.force_buffers_enabled(&state));
        assert!(input.push_routed_node(&state, || 7, Val(1).ev()).is_ok());
        let _queue = input.lock_msgq();
        assert!(input.push_routed_node(&state, || 9, Val(2).ev()).is_ok());
        assert!(input.push_routed_node(&state, || 7, Val(3).ev()).is_ok());
    }

    /// Senders race with the receiver installing, flushing and removing the buffer array:
    /// nothing is lost or duplicated and each sender's order is kept.
    #[test]
    fn buffer_array_lifetime_under_install_and_removal() {
        use std::sync::atomic::AtomicUsize;
        const SENDERS: usize = 4;
        const PER_SENDER: usize = 20_000;
        let mut input = Arc::new(Incoming::default());
        let state = AtomicU32::new(psflg::OFF_HEAP_MSGQ);
        Arc::get_mut(&mut input).unwrap().init_queue();
        test_progress();
        let done = Arc::new(AtomicUsize::new(0));
        let mut inner = SignalQueue::new_unbound();
        inner.init();
        let mut round = 0usize;
        let mut later_ops = Vec::new();
        std::thread::scope(|scope| {
            for sender in 0..SENDERS {
                let (input, done) = (input.clone(), done.clone());
                let state = &state;
                scope.spawn(move || {
                    for sequence in 0..PER_SENDER {
                        // Same slot per sender, as the hash of the sender pid does.
                        assert!(
                            input
                                .push_routed_node(state, || sender, Val((sender, sequence)).ev())
                                .is_ok()
                        );
                    }
                    done.fetch_add(1, Ordering::Release);
                });
            }
            while done.load(Ordering::Acquire) < SENDERS
                || state.load(Ordering::SeqCst) & psflg::SIG_IN_Q != 0
            {
                round += 1;
                match round % 4 {
                    0 => {
                        input.force_buffers_enabled(&state);
                    }
                    1 => later_ops.extend(input.flush_and_deinstall_buffers()),
                    _ => {}
                }
                later_ops.extend(fetch_all(&input, &state, &mut inner));
                std::thread::yield_now();
            }
        });
        later_ops.extend(fetch_all(&input, &state, &mut inner));
        for later_op in later_ops {
            (later_op.func)(later_op.data);
        }
        let mut expected = [0; SENDERS];
        while let Some(Val((sender, sequence))) = inner.pop_front_signal().map(ev_val) {
            assert_eq!(sequence, expected[sender]);
            expected[sender] += 1;
        }
        assert_eq!(expected, [PER_SENDER; SENDERS]);
    }
}
