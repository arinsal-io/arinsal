//! The process signal in-queue (erts `ErtsSignalInQueue`) and the receiver-owned middle
//! queue with selective-receive save positions.

use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::ptab_slot::{Progress, ProgressSlot};
use crate::sig_queue::{MessageQueueList, OwnedSignal, SignalHost, SignalQueue};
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

const LOCK_SPIN_UNTIL_YIELD: u32 = 25;
const LOCK_SPIN_COUNT_BASE: u32 = 1000;
const LOCK_SPIN_COUNT_SCHED_INC: u32 = 32;
const LOCK_SPIN_COUNT_MAX: u32 = 2000;

static LOCK_SPIN_COUNT: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(LOCK_SPIN_COUNT_BASE);

/// Set the message queue lock spin count for `schedulers` normal schedulers.
// Port of erts/emulator/beam/erl_process_lock.c (erts_init_proc_lock: proc_lock_spin_count),
// OTP-29.1.1; a machine with one cpu does not spin.
pub fn set_lock_spin_count(schedulers: usize) {
    let cpus = std::thread::available_parallelism().map_or(2, usize::from);
    let count = if cpus == 1 {
        0
    } else {
        (LOCK_SPIN_COUNT_BASE + LOCK_SPIN_COUNT_SCHED_INC * schedulers as u32)
            .min(LOCK_SPIN_COUNT_MAX)
    };
    LOCK_SPIN_COUNT.store(count, Ordering::Relaxed);
}

fn lock_spin_count() -> u32 {
    LOCK_SPIN_COUNT.load(Ordering::Relaxed)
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
    /// `ERTS_PROC_LOCK_MSGQ` together with the queue it protects.
    msgq: Mutex<SignalQueue<T>>,
    /// Signals in the sender buffers, counted under each buffer's lock. The signals in the
    /// msgq queue are counted by its length under the msgq lock, so an enqueue through the
    /// queue is one read-modify-write, the bor on `state`. A lock-free probe reads the
    /// `ERTS_PSFLG_SIG_IN_Q` bits of the state word, as erts reads `ERTS_PSFLG_MSG_SIG_IN_Q`.
    buffered: AtomicUsize,
    /// Set under the msgq lock once the receiver exited and took its last signals; later
    /// enqueues fail. Port of erts/emulator/beam/erl_proc_sig_queue.c:712-800
    /// (enqueue_signals checks the receiver's exiting state under the msgq lock), OTP-29.1.1.
    closed: AtomicBool,
    /// `p->state`: the erts process state word. It lives with the in-queue because every
    /// enqueuer, the receiver and its native probe reach the process through this shared
    /// structure.
    // Port of erts/emulator/beam/erl_process.h:1231-1340 (ERTS_PSFLG_*), OTP-29.1.1.
    state: AtomicU32,
    /// The process prefix's `state` once bound; null while this in-queue holds the word.
    state_live: std::sync::atomic::AtomicPtr<AtomicU32>,
    /// Non-message signals in the sender buffers, counted under each buffer's lock; those in
    /// the msgq queue are counted by the queue under the msgq lock (erts keeps `nmsigs` as
    /// plain fields under the lock). With both a fetch leaves exactly the
    /// MSG_SIG_IN_Q/NMSG_SIG_IN_Q bits of the signals still queued (erts re-sets them from
    /// `msgs_in_slots`/`nonmsgs_in_slots` after racing buffer inserts, erl_proc_sig_queue.c:1450).
    buffered_nmsgs: AtomicUsize,
    /// `p->sig_inq_buffers`: null while the buffers are not installed.
    buffers: ProgressSlot<SignalBuffers<T>>,
    contention_count: AtomicUsize,
    buffer_enqueues: AtomicUsize,
    enqueues_since_decision: AtomicUsize,
    flush_rounds_left: AtomicUsize,
}

impl<T: SignalHost + Send + 'static> Default for Incoming<T> {
    fn default() -> Self {
        Self::with_state(0)
    }
}

impl<T: SignalHost + Send + 'static> Incoming<T> {
    /// An empty in-queue of a process whose state word starts as `state`.
    pub fn with_state(state: u32) -> Self {
        Self {
            msgq: Mutex::new(SignalQueue::default()),
            buffered: AtomicUsize::new(0),
            state: AtomicU32::new(state),
            state_live: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()),
            buffered_nmsgs: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
            buffers: ProgressSlot::new(),
            contention_count: AtomicUsize::new(0),
            buffer_enqueues: AtomicUsize::new(0),
            enqueues_since_decision: AtomicUsize::new(0),
            flush_rounds_left: AtomicUsize::new(BUFFER_FLUSH_ROUNDS),
        }
    }
}

impl<T: SignalHost + Send + 'static> Incoming<T> {
    /// Offset of the state word within the in-queue.
    pub(crate) const STATE_OFFSET: usize = std::mem::offset_of!(Incoming<T>, state);

    /// Point `p->state` at the process prefix word (`NativeAbi.state` at offset 624).
    pub fn bind_state(&self, live: &AtomicU32) {
        state::bind(self, live);
    }

    /// The erts process state word (`p->state`).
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
    /// belong to signals of the current queue and the fetch that clears them takes this
    /// signal too. Wake protocol, against the receiver `R` (lib.rs):
    /// 1. Bits missing: the bor is a read-modify-write of the one word `R`'s transition to
    ///    WAITING (`store_from_running`, an RMW as well) also modifies, so they are totally
    ///    ordered. Either the bor returns an inactive word and this sender wakes `R`, or `R`'s
    ///    transition returns the bit set here and its probe sees it.
    /// 2. Bits already set by an earlier signal `S1` (still unfetched, because the fetch that
    ///    clears them needs the lock this sender holds): this sender's load of the word
    ///    returns an active or inactive word. If `R` is inactive at that load, `R` already
    ///    probed (its transition returned, then it loads the bits `S1` set, which stay set)
    ///    and claims itself, or this sender's claim (`schedule_waiting`) wins the CAS: one of
    ///    the two schedules it. If `R` is active at the load, `R`'s later transition to
    ///    WAITING is followed by its probe, which sees `S1`'s bits still set, or a fetch
    ///    between has taken this signal along with `S1` (the fetch needs the lock, so it is
    ///    after this enqueue). erts relies on the same lock: `wait` clears ACTIVE under the
    ///    msgq lock after a failed fetch (emu/msg_instrs.tab, beam_common.c:1596), and
    ///    `enqueue_signals` reads the state under that lock.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:936-937 (enqueue_signals: conditional
    // erts_atomic32_read_bor_nob) and erl_proc_sig_queue.h:2080 (erts_proc_notify_new_message
    // works from the state read), OTP-29.1.1.
    fn enqueued_locked(&self, count: usize, nmsgs: usize) -> u32 {
        let set = Self::in_queue_flags(count, nmsgs);
        let state = self.state().load(Ordering::SeqCst);
        if state & set == set {
            return state;
        }
        // `erts_atomic32_read_bor_nob`. SeqCst on an RMW is the same instruction as AcqRel
        // and publishes what the sender wrote before the bor to a probe that reads the bit.
        self.state().fetch_or(set, Ordering::SeqCst) | set
    }

    /// Account `count` signals published into a sender buffer, `nmsgs` of them non-message; the
    /// caller holds the buffer's lock, not the msgq lock, so the bits are set with an RMW.
    /// A sender buffer insert counts itself first, so `dequeued` re-checks the counters after
    /// it clears.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10369 (enqueue_signals with
    // is_to_buffer), OTP-29.1.1.
    fn enqueued_buffered(&self, count: usize, nmsgs: usize) -> u32 {
        let set = Self::in_queue_flags(count, nmsgs);
        self.state().fetch_or(set, Ordering::SeqCst) | set
    }

    /// Account signals taken from the queue, move handled signals into `SIG_Q`, and leave the
    /// in-queue bits of signals racing into the buffers.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1336-1495 (erts_proc_sig_fetch__
    // clears `clear_flags` and sets `set_flags` in one RMW, then re-sets flags for racing buffer
    // inserts), OTP-29.1.1.
    fn dequeued(&self, queue: &SignalQueue<T>, set: u32) {
        let keep = self.in_queue_bits(queue);
        let clear = psflg::SIG_IN_Q & !keep;
        if set == 0 {
            // `erts_atomic32_read_band_nob`.
            if clear != 0 {
                self.state().fetch_and(!clear, Ordering::SeqCst);
            }
        } else {
            // `erts_atomic32_read_bset_nob`: `SIG_Q` becomes visible in the same transition
            // that clears the signals moved out of the in-queue.
            let _ = self
                .state()
                .fetch_update(Ordering::SeqCst, Ordering::Relaxed, |word| {
                    Some(word & !clear | set)
                });
        }
        if clear != 0 {
            // A sender buffer insert that counted itself after the counters were read above
            // sets its bits after the clear, so only one that counted before the read can
            // have lost them: set those again.
            let again = self.in_queue_bits(queue) & clear;
            if again != 0 {
                self.state().fetch_or(again, Ordering::SeqCst);
            }
        }
    }

    /// The in-queue state bits for the signals left in the msgq queue plus the buffered ones.
    fn in_queue_bits(&self, queue: &SignalQueue<T>) -> u32 {
        let left_nmsgs = queue.non_messages() + self.buffered_nmsgs.load(Ordering::SeqCst);
        let left = queue.len() + self.buffered.load(Ordering::SeqCst);
        let mut bits = 0;
        if left > left_nmsgs {
            bits |= psflg::MSG_SIG_IN_Q;
        }
        if left_nmsgs != 0 {
            bits |= psflg::NMSG_SIG_IN_Q;
        }
        bits
    }

    /// Take the msgq lock like `erts_proc_sig_queue_lock`: a busy lock counts as contention, a
    /// free one cancels one. The contention counter lives under the lock.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10240 (erts_proc_sig_queue_lock), OTP-29.1.1.
    fn lock_msgq(&self) -> parking_lot::MutexGuard<'_, SignalQueue<T>> {
        if let Some(queue) = self.msgq.try_lock() {
            if self.contention_count.load(Ordering::Relaxed) > 0 {
                self.contention_count.fetch_sub(1, Ordering::Relaxed);
            }
            return queue;
        }
        let queue = self.lock_msgq_failed();
        self.contention_count.fetch_add(1, Ordering::Relaxed);
        queue
    }

    /// `erts_proc_lock(p, ERTS_PROC_LOCK_MSGQ)` of a process lock set: the msgq lock as
    /// [`Self::lock_msgq`] takes it.
    // Port of erts/emulator/beam/erl_process_lock.h (erts_proc_lock with ERTS_PROC_LOCK_MSGQ),
    // OTP-29.1.1.
    pub(crate) fn erts_proc_lock_msgq(&self) -> parking_lot::MutexGuard<'_, SignalQueue<T>> {
        self.lock_msgq()
    }

    /// `erts_proc_raw_trylock__` of ERTS_PROC_LOCK_MSGQ.
    pub(crate) fn erts_proc_trylock_msgq(
        &self,
    ) -> Option<parking_lot::MutexGuard<'_, SignalQueue<T>>> {
        self.msgq.try_lock()
    }

    /// Spin on the lock word, yielding every `LOCK_SPIN_UNTIL_YIELD` rounds, and sleep for the
    /// lock when the spin count runs out.
    // Port of erts/emulator/beam/erl_process_lock.c (erts_proc_lock_failed), OTP-29.1.1: a normal
    // scheduler spins `ERTS_PROC_LOCK_SPIN_COUNT_BASE + 32 * schedulers` (at most 2000) rounds
    // of a pause, a thread yield every 25th, and takes the lock with a compare-exchange once the
    // word shows it free. `parking_lot` alone would yield after a handful of pauses.
    #[cold]
    fn lock_msgq_failed(&self) -> parking_lot::MutexGuard<'_, SignalQueue<T>> {
        let mut spin_count = lock_spin_count();
        let mut until_yield = LOCK_SPIN_UNTIL_YIELD;
        loop {
            if spin_count == 0 {
                return self.msgq.lock();
            }
            spin_count -= 1;
            std::hint::spin_loop();
            until_yield -= 1;
            if until_yield == 0 {
                until_yield = LOCK_SPIN_UNTIL_YIELD;
                std::thread::yield_now();
            }
            if !self.msgq.is_locked()
                && let Some(queue) = self.msgq.try_lock()
            {
                return queue;
            }
        }
    }

    /// Append an event, flushing the sender buffers first so it cannot overtake them.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:712 (signal enqueue), OTP-29.1.1.
    #[cfg(test)]
    pub(crate) fn push(&self, value: T) -> Option<thr_progress_raw::LaterOpArgs> {
        let signal = OwnedSignal::new(value.tag(), arinsal_term::Term::NIL, value);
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
        if self.closed.load(Ordering::Relaxed) {
            return Err(signal);
        }
        let nmsg = usize::from(non_message_signal(&signal));
        queue.push_back_node(signal);
        let state = self.enqueued_locked(1, nmsg);
        drop(queue);
        Ok(state)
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
        self.push_routed_node(
            progress,
            slot,
            OwnedSignal::new(value.tag(), arinsal_term::Term::NIL, value),
        )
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
        self.push_routed_chain(progress, slot, signal, None)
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
        first: OwnedSignal<T>,
        last: Option<OwnedSignal<T>>,
    ) -> Result<u32, (OwnedSignal<T>, Option<OwnedSignal<T>>)> {
        let (first, last) = match self.try_push_buffer(progress, slot, first, last) {
            Ok(state) => return Ok(state),
            Err(chain) => chain,
        };
        let mut queue = self.lock_msgq();
        self.maybe_install_buffers_locked();
        if self.closed.load(Ordering::Relaxed) {
            return Err((first, last));
        }
        let mut count = 1;
        let mut nmsgs = usize::from(non_message_signal(&first));
        queue.push_back_node(first);
        if let Some(last) = last {
            count += 1;
            nmsgs += usize::from(non_message_signal(&last));
            queue.push_back_node(last);
        }
        let state = self.enqueued_locked(count, nmsgs);
        drop(queue);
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
    ) -> Result<u32, (OwnedSignal<T>, Option<OwnedSignal<T>>)> {
        if !self.buffers.is_occupied() {
            return Err((first, last));
        }
        let mut chain = Some((first, last));
        let state = self.with_buffers(progress, |buffers| {
            let slot = slot() % SIGNAL_BUFFER_COUNT;
            let mut buffer = buffers.slots[slot].0.lock();
            if !buffer.alive {
                return None;
            }
            let (first, last) = chain.take()?;
            let mut count = 1;
            let mut nmsgs = usize::from(non_message_signal(&first));
            if let Some(last) = &last {
                count += 1;
                nmsgs += usize::from(non_message_signal(last));
            }
            if buffer.queue.is_empty() {
                // The slot becomes nonempty before the signal is in it, so a flush that
                // clears the mask finds the signal or the slot is visited again.
                buffers.nonempty_slots.fetch_or(1 << slot, Ordering::SeqCst);
            }
            buffer.queue.push_back_node(first);
            if let Some(last) = last {
                buffer.queue.push_back_node(last);
            }
            self.buffered.fetch_add(count, Ordering::SeqCst);
            if nmsgs != 0 {
                self.buffered_nmsgs.fetch_add(nmsgs, Ordering::SeqCst);
            }
            let state = self.enqueued_buffered(count, nmsgs);
            self.buffer_enqueues.fetch_add(1, Ordering::Relaxed);
            Some(state)
        });
        match state.flatten() {
            Some(state) => Ok(state),
            None => Err(chain.expect("a chain not buffered is still held")),
        }
    }

    /// Flush the per sender buffers into the queue and remove them, as a process whose message
    /// queue goes on heap does; returns the later op that releases the buffer array.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10597 (erts_proc_sig_queue_flush_and_deinstall_buffers),
    // OTP-29.1.1.
    pub(crate) fn flush_and_deinstall_buffers(&self) -> Option<thr_progress_raw::LaterOpArgs> {
        if !self.buffers.is_occupied() {
            return None;
        }
        let mut queue = self.msgq.lock();
        self.uninstall_buffers_locked(&mut queue)
    }

    /// Force installation for the test hook that enables OTP's adaptive optimization; a
    /// process without `ERTS_PSFLG_OFF_HEAP_MSGQ` gets none.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10700-10718, OTP-29.1.1.
    pub(crate) fn force_buffers_enabled(&self) -> bool {
        let _queue = self.msgq.lock();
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
    fn maybe_install_buffers_locked(&self) {
        if self.state().load(Ordering::Acquire) & psflg::OFF_HEAP_MSGQ != 0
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
        if self.closed.load(Ordering::Relaxed) || self.buffers.is_occupied() {
            return;
        }
        self.contention_count.store(0, Ordering::Relaxed);
        self.flush_rounds_left
            .store(BUFFER_FLUSH_ROUNDS, Ordering::Relaxed);
        self.buffer_enqueues.store(0, Ordering::Relaxed);
        self.enqueues_since_decision.store(0, Ordering::Relaxed);
        self.buffers.store(Arc::new(SignalBuffers {
            nonempty_slots: AtomicU64::new(0),
            slots: (0..SIGNAL_BUFFER_COUNT)
                .map(|_| {
                    PaddedBuffer(Mutex::new(SignalBuffer {
                        alive: true,
                        queue: SignalQueue::default(),
                    }))
                })
                .collect(),
        }));
    }

    /// Flush, mark dead and remove the buffers; the caller holds the msgq lock.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10596-10655
    // (erts_proc_sig_queue_flush_and_deinstall_buffers), OTP-29.1.1: only the msgq lock holder
    // installs or removes the array, so it reads the pointer without a reference; the array is
    // freed by a later operation after thread progress (`take`).
    fn uninstall_buffers_locked(
        &self,
        queue: &mut SignalQueue<T>,
    ) -> Option<thr_progress_raw::LaterOpArgs> {
        self.buffers.with_managed(|buffers| {
            for buffer in &buffers.slots {
                let mut buffer = buffer.0.lock();
                buffer.alive = false;
                self.take_buffered(&mut buffer, queue);
            }
            // Nothing can be enqueued to the buffer array beyond this point.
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
    /// buffer's lock, under which the count of buffered signals changes with the buffer.
    fn take_buffered(&self, buffer: &mut SignalBuffer<T>, queue: &mut SignalQueue<T>) {
        let count = buffer.queue.len();
        if count != 0 {
            let nmsgs = buffer.queue.non_messages();
            queue.append(&mut buffer.queue);
            self.buffered.fetch_sub(count, Ordering::Relaxed);
            if nmsgs != 0 {
                self.buffered_nmsgs.fetch_sub(nmsgs, Ordering::Relaxed);
            }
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
            let mut nonempty = buffers.nonempty_slots.swap(0, Ordering::SeqCst);
            while nonempty != 0 {
                let slot = nonempty.trailing_zeros() as usize;
                nonempty &= nonempty - 1;
                self.take_buffered(&mut buffers.slots[slot].0.lock(), queue);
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
        let mut block = SignalQueue::default();
        for value in values.drain(..) {
            block.push_back(value);
        }
        let (count, nmsgs) = (block.len(), block.non_messages());
        let mut queue = self.lock_msgq();
        let later_op = self
            .buffers
            .is_occupied()
            .then(|| self.flush_buffers_locked(&mut queue, true))
            .flatten();
        queue.append(&mut block);
        self.enqueued_locked(count, nmsgs);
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
            let mut block = SignalQueue::default();
            let mut queue = self.lock_msgq();
            self.maybe_install_buffers_locked();
            if self.closed.load(Ordering::Relaxed) {
                return Err(QueueClosed);
            }
            for signal in values.drain(..) {
                block.push_back_node(signal);
            }
            let (count, nmsgs) = (block.len(), block.non_messages());
            queue.append(&mut block);
            self.enqueued_locked(count, nmsgs);
            drop(queue);
            return Ok(());
        }
        let mut pending = std::mem::take(values).into_iter();
        while let Some(signal) = pending.next() {
            let slot = sender_slot(&signal);
            if let Err((signal, _)) = self.try_push_buffer(progress, || slot, signal, None) {
                let mut queue = self.lock_msgq();
                if self.closed.load(Ordering::Relaxed) {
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

    /// The enqueue side of `ERTS_PSFLG_FREE`: close the queue under the msgq lock so every
    /// later enqueue fails, as `proc_queue_signal` fails on a FREE receiver, and flush and
    /// remove the sender buffers so their signals join the queue the exit handling fetches.
    /// What is queued stays for that fetch.
    // Port of erts/emulator/beam/erl_process.c:14466 (ERTS_CONTINUE_EXIT_FREE:
    // `erts_atomic32_read_bor_relb(&p->state, ERTS_PSFLG_FREE)` with ERTS_PROC_LOCK_MSGQ held)
    // and :14532-14537 (ERTS_CONTINUE_EXIT_CLEAN_SYS_TASKS_AFTER:
    // erts_proc_sig_queue_flush_and_deinstall_buffers), erl_proc_sig_queue.c:1221
    // (proc_queue_signal: `if (ERTS_PSFLG_FREE & state) res = 0`), OTP-29.1.1.
    pub(crate) fn close_free(&self) -> Option<thr_progress_raw::LaterOpArgs> {
        let mut queue = self.msgq.lock();
        self.closed.store(true, Ordering::Relaxed);
        self.uninstall_buffers_locked(&mut queue)
    }

    /// Close the queue for an exited receiver and move every signal still queued, buffered
    /// ones included, to `into`; enqueues after this fail.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_handle_exit takes the
    // remaining signals of an exiting process under the msgq lock), OTP-29.1.1.
    pub(crate) fn close_into(
        &self,
        into: &mut SignalQueue<T>,
    ) -> (usize, Option<thr_progress_raw::LaterOpArgs>) {
        let mut queue = self.msgq.lock();
        self.closed.store(true, Ordering::Relaxed);
        let later_op = self.uninstall_buffers_locked(&mut queue);
        let count = queue.len();
        if count != 0 {
            into.append(&mut queue);
            self.dequeued(&queue, 0);
        }
        (count, later_op)
    }

    /// Whether any signal waits in the in-queue or its buffers.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1547 (pending signal probe), OTP-29.1.1.
    pub fn has_pending(&self) -> bool {
        self.state().load(Ordering::SeqCst) & psflg::SIG_IN_Q != 0
    }

    /// Whether a non-message signal waits in the in-queue or its buffers.
    // Port of erts/emulator/beam/erl_process.h (ERTS_PSFLG_NMSG_SIG_IN_Q), OTP-29.1.1.
    pub fn has_pending_nmsg(&self) -> bool {
        self.state().load(Ordering::SeqCst) & psflg::NMSG_SIG_IN_Q != 0
    }

    /// Take the whole in-queue, in order, for the receiver's inner queue: the
    /// receiver handles the signals and moves the messages into its own message queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:1997 (erts_proc_sig_fetch: the outer
    // queue is spliced onto the end of the inner queue under the msgq lock), OTP-29.1.1.
    ///
    /// `into` is the middle queue (`sig_qs.cont`) and `msgq` the message queue. Only
    /// messages and nothing in the middle queue (and `!keep_in_cont`: erts `ERTS_MSG_RECV_TRACED`)
    /// splice straight onto `msgq`; otherwise the fetch goes to the middle queue and
    /// `ERTS_PSFLG_SIG_Q` is set in the same read-modify-write that clears the in-queue bits.
    pub(crate) fn take_all(
        &self,
        into: &mut SignalQueue<T>,
        msgq: &mut MessageQueueList<T>,
        keep_in_cont: bool,
    ) -> Option<thr_progress_raw::LaterOpArgs> {
        if !self.has_pending() {
            return None;
        }
        let mut queue = self.lock_msgq();
        self.erts_proc_sig_fetch__(&mut queue, into, msgq, keep_in_cont)
    }

    /// The final fetch of `erts_proc_sig_receive_helper`: take the msgq lock, splice the
    /// in-queue onto `into` as [`Self::take_all`], and when nothing was queued keep the lock
    /// held (`ERTS_PROC_LOCKS_MSG_RECEIVE`) for the wait instruction the receive continues at,
    /// which clears `ERTS_PSFLG_ACTIVE` under it and releases it
    /// ([`Self::release_receive_lock`]). Returns whether the lock stays held.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:7767-7795 (erts_proc_sig_receive_helper:
    // erts_proc_sig_queue_lock, erts_proc_sig_fetch, "return with message queue locked"),
    // OTP-29.1.1.
    pub(crate) fn take_all_or_keep_locked(
        &self,
        into: &mut SignalQueue<T>,
        msgq: &mut MessageQueueList<T>,
        keep_in_cont: bool,
    ) -> (Option<thr_progress_raw::LaterOpArgs>, bool) {
        debug_assert!(
            into.is_empty(),
            "the receive helper fetches with an empty middle queue"
        );
        let mut queue = self.lock_msgq();
        let later_op = self.erts_proc_sig_fetch__(&mut queue, into, msgq, keep_in_cont);
        // erts_msgq_peek_msg: a message the fetch moved directly onto the message queue is
        // returned with the lock released; nothing in either queue keeps it for the wait.
        if into.is_empty() && msgq.peek().is_none() {
            msgq_lock::keep_locked(queue);
            return (later_op, true);
        }
        (later_op, false)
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
        msgq_lock::release_kept(&self.msgq);
    }

    /// A wait outside a receive (erts_hibernate): under the msgq lock, clear
    /// `ERTS_PSFLG_ACTIVE` when no signal is queued. Returns whether it was cleared; when not,
    /// queued signals keep the process active and its next fetch takes them.
    // Port of erts/emulator/beam/beam_common.c:1584-1596 (erts_hibernate: `if
    // (!erts_proc_sig_fetch(c_p)) erts_atomic32_read_band_relb(&c_p->state,
    // ~ERTS_PSFLG_ACTIVE)` under ERTS_PROC_LOCK_MSGQ), OTP-29.1.1.
    pub(crate) fn clear_active_unless_queued(&self) -> bool {
        let queue = self.lock_msgq();
        if !queue.is_empty() || self.buffered.load(Ordering::SeqCst) != 0 {
            return false;
        }
        self.state().fetch_and(!psflg::ACTIVE, Ordering::Release);
        true
    }

    /// The fetch of the outer queue under the msgq lock.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1332 (erts_proc_sig_fetch__), OTP-29.1.1:
    // flush the buffers; with nothing queued return when no in-queue flag needs clearing; an
    // outer queue without non-message signals, with an empty middle queue and no receive
    // tracing is spliced onto the message queue (`*sig_qs.last = sig_inq.first`), otherwise
    // onto the middle queue with `ERTS_PSFLG_SIG_Q`; then the in-queue flags are cleared.
    fn erts_proc_sig_fetch__(
        &self,
        queue: &mut parking_lot::MutexGuard<'_, SignalQueue<T>>,
        cont: &mut SignalQueue<T>,
        msgq: &mut MessageQueueList<T>,
        recv_traced: bool,
    ) -> Option<thr_progress_raw::LaterOpArgs> {
        let buffers = self.buffers.is_occupied();
        let later_op = buffers
            .then(|| self.flush_buffers_locked(queue, true))
            .flatten();
        if queue.is_empty() {
            // `clear_flags` may be set with an empty in-queue (only with buffers, or recently
            // uninstalled ones); without them there is nothing to clear.
            if !buffers && self.state().load(Ordering::Relaxed) & psflg::SIG_IN_Q == 0 {
                return later_op;
            }
            self.dequeued(queue, 0);
            return later_op;
        }
        let set = if queue.non_messages() == 0 && cont.is_empty() && !recv_traced {
            msgq.append(queue);
            0
        } else {
            cont.append(queue);
            psflg::SIG_Q
        };
        self.dequeued(queue, set);
        later_op
    }

    /// Take the whole in-queue when `accept` takes every queued signal; otherwise leave it.
    /// Returns the number of signals taken.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1332 (erts_proc_sig_fetch__: an outer
    // queue without non-message signals is spliced onto the message queue), OTP-29.1.1.
    pub(crate) fn take_all_if(
        &self,
        _accept: impl Fn(&T) -> bool,
        into: impl FnOnce(&mut SignalQueue<T>),
    ) -> (usize, Option<thr_progress_raw::LaterOpArgs>) {
        if !self.has_pending() {
            return (0, None);
        }
        let mut queue = self.lock_msgq();
        let later_op = self
            .buffers
            .is_occupied()
            .then(|| self.flush_buffers_locked(&mut queue, true))
            .flatten();
        if queue.non_messages() != 0 {
            return (0, later_op);
        }
        let count = queue.len();
        into(&mut queue);
        debug_assert!(queue.is_empty(), "the target took the whole queue");
        // `accept` took only messages.
        self.dequeued(&queue, 0);
        drop(queue);
        (count, later_op)
    }

    /// Fetch the oldest signal when `accept` takes it, for a receiver whose inner queue
    /// is empty. The receiver handles it in place, like erts' receive helper fetching
    /// the outer queue before matching.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:7730-7790 (erts_proc_sig_receive_helper),
    // OTP-29.1.1.
    pub(crate) fn fetch_first_if(
        &self,
        accept: impl FnOnce(&T) -> bool,
    ) -> (
        Option<OwnedSignal<T>>,
        Option<thr_progress_raw::LaterOpArgs>,
    ) {
        let mut queue = self.lock_msgq();
        let later_op = self
            .buffers
            .is_occupied()
            .then(|| self.flush_buffers_locked(&mut queue, true))
            .flatten();
        let Some(front) = queue.front() else {
            return (None, later_op);
        };
        if !accept(front) {
            return (None, later_op);
        }
        let Some(signal) = queue.pop_front_signal() else {
            return (None, later_op);
        };
        self.dequeued(&queue, 0);
        drop(queue);
        (Some(signal), later_op)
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
        Progress(Arc::new(thr_progress::ThrProgress::new(0)))
    }

    use crate::sig_queue::test_value::Val;

    /// A message queue placed where it stays, with the words of `c_p->sig_qs` it names.
    struct TestMsgq<T: SignalHost> {
        msgq: MessageQueueList<T>,
        _qs: Box<arinsal_term::ErtsSignalPrivQueues>,
    }

    impl<T: SignalHost> TestMsgq<T> {
        fn new() -> Self {
            let mut qs = Box::<arinsal_term::ErtsSignalPrivQueues>::default();
            let mut msgq = MessageQueueList::default();
            msgq.bind(&mut qs);
            msgq.init_in_place();
            Self { msgq, _qs: qs }
        }
    }

    /// `erts_proc_sig_fetch` with receive tracing on, so every fetched signal lands in the
    /// middle queue `inner` the tests inspect in order.
    fn fetch_all<T: InSignal + SignalHost + Send + 'static>(
        input: &Incoming<T>,
        inner: &mut SignalQueue<T>,
    ) -> Option<thr_progress_raw::LaterOpArgs> {
        let mut qs = TestMsgq::new();
        input.take_all(inner, &mut qs.msgq, true)
    }

    #[test]
    fn in_queue_state_bits_follow_enqueue_and_fetch() {
        let input = Incoming::default();
        let mut inner = SignalQueue::default();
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
        let input = Incoming::default();
        let mut inner = SignalQueue::default();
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
        let input = Incoming::<Val<i32>>::default();
        let mut cont = SignalQueue::default();
        let mut qs = TestMsgq::new();
        for i in 0..3 {
            let _ = input.push(Val(i));
        }
        run_later_op(input.take_all(&mut cont, &mut qs.msgq, false));
        assert!(cont.is_empty());
        assert_eq!(qs.msgq.len(), 3);
        let state = || input.state().load(Ordering::SeqCst);
        assert_eq!(state() & (psflg::SIG_Q | psflg::SIG_IN_Q), 0);
        // A non-message signal goes to the middle queue and raises `SIG_Q` with the clear.
        let _ = input.push(Val(-1));
        run_later_op(input.take_all(&mut cont, &mut qs.msgq, false));
        assert_eq!((cont.len(), qs.msgq.len()), (1, 3));
        assert_eq!(state() & (psflg::SIG_Q | psflg::SIG_IN_Q), psflg::SIG_Q);
        // With the middle queue in use, messages follow it.
        let _ = input.push(Val(4));
        run_later_op(input.take_all(&mut cont, &mut qs.msgq, false));
        assert_eq!((cont.len(), qs.msgq.len()), (2, 3));
    }

    #[test]
    fn receive_fetch_keeps_the_lock_only_when_nothing_is_queued() {
        let input = Incoming::<Val<i32>>::default();
        let mut cont = SignalQueue::default();
        let mut qs = TestMsgq::new();
        let (later_op, locked) = input.take_all_or_keep_locked(&mut cont, &mut qs.msgq, false);
        run_later_op(later_op);
        assert!(locked);
        input.release_receive_lock();
        let _ = input.push(Val(1));
        let (later_op, locked) = input.take_all_or_keep_locked(&mut cont, &mut qs.msgq, false);
        run_later_op(later_op);
        assert!(!locked);
        assert_eq!(qs.msgq.len(), 1);
    }

    #[test]
    fn concurrent_producers_keep_sender_order() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let input = Arc::new(Incoming::default());
        let done = Arc::new(AtomicUsize::new(0));
        let mut inner = SignalQueue::default();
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
        let input = Incoming::with_state(psflg::OFF_HEAP_MSGQ);
        let progress = test_progress();
        let mut inner = SignalQueue::default();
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

    /// Senders race with the receiver installing, flushing and removing the buffer array:
    /// nothing is lost or duplicated and each sender's order is kept.
    #[test]
    fn buffer_array_lifetime_under_install_and_removal() {
        use std::sync::atomic::AtomicUsize;
        const SENDERS: usize = 4;
        const PER_SENDER: usize = 20_000;
        let input = Arc::new(Incoming::<Val<(usize, usize)>>::with_state(
            psflg::OFF_HEAP_MSGQ,
        ));
        let progress = test_progress();
        let done = Arc::new(AtomicUsize::new(0));
        let mut inner = SignalQueue::default();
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
