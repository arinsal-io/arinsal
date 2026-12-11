// Port of erts/emulator/beam/erl_process.c, OTP-29.1.1.

use super::{
    CP, ERTS_PROC_LOCK_MAIN, ERTS_PROC_LOCKS_ALL, ErtsPsState, ErtsSchedulerData, ErtsTracee,
    ProcPtr, ProcRef, Process, PsFlg, SchedulerType, TracerRefSnapshot,
    erts_schedule_thr_prgr_later_cleanup_op, proc_ref, process_lock, psflg,
};

pub(super) const QUEUED: u8 = 0;
pub(super) const RUNNING: u8 = 1;
pub(super) const WAITING: u8 = 2;
const EXITED: u8 = 3;

/// The `ERTS_PSFLG_*` bits that hold the scheduler's run state. `IN_RUNQ` and the `IN_PRQ_*` bits
/// are not part of it: they say which queue entries of the process exist, and outlive the
/// state (a process that ran from a proxy entry may wait while its own entry is still queued).
#[cfg(test)]
pub(super) const RUN_STATE_MASK: PsFlg = psflg::ACTIVE
    .union(psflg::RUNNING)
    .union(psflg::RUNNING_SYS)
    .union(psflg::FREE);

/// `ERTS_PSFLG_RUNNING | ERTS_PSFLG_RUNNING_SYS | ERTS_PSFLG_DIRTY_RUNNING |
/// ERTS_PSFLG_DIRTY_RUNNING_SYS`: executing on some scheduler (erl_process.c `is_running`).
const ANY_RUNNING: PsFlg = psflg::RUNNING
    .union(psflg::RUNNING_SYS)
    .union(psflg::DIRTY_RUNNING)
    .union(psflg::DIRTY_RUNNING_SYS);

/// `ERTS_PSFLG_ACTIVE | ERTS_PSFLG_ACTIVE_SYS`: has Erlang work or system work (signals,
/// system tasks) to do on a normal scheduler (erl_process.c `is_active`).
const ANY_ACTIVE: PsFlg = psflg::ACTIVE.union(psflg::ACTIVE_SYS);

// `ERTS_PSFLG_RUNNING_SYS` is running and `ERTS_PSFLG_ACTIVE_SYS` active, as erts_schedule's
// `is_running` / `is_active` tests read them (erl_process.c:10070-10090), OTP-29.1.1.
pub(super) const fn run_state_of(word: PsFlg) -> u8 {
    if word.bits() & psflg::ACTIVE.union(psflg::FREE).bits() == psflg::FREE.bits() {
        EXITED
    } else if word.intersects(ANY_RUNNING) {
        RUNNING
    } else if word.intersects(ANY_ACTIVE) {
        QUEUED
    } else {
        WAITING
    }
}

/// What `check_enqueue_in_prio_queue` decides for a process that becomes runnable.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Enqueue {
    /// Already queued at the same or a higher priority: no new entry.
    Not,
    /// Enqueue the process struct itself (`IN_RUNQ` was clear).
    Real,
    /// The struct is already queued (at a lower priority): enqueue a proxy entry.
    Proxy,
}

/// Port of erts/emulator/beam/erl_process.c:6569 (normal check_enqueue_in_prio_queue), OTP-29.1.1:
/// update `word` for an entry at its actual priority (`aprio`, `ERTS_PSFLGS_GET_ACT_PRIO` of
/// the new word, 0..=3; the entry's priority is that of the returned word) unless the process
/// is already queued at the same or a higher priority. The `IN_PRQ_*` bit and `PRQ_PRIO` are
/// indexed by the priority itself, so low and normal have bits of their own although they
/// share the normal run queue (enqueue_process).
///
/// A suspended process without system work gets no entry (erl_process.c:6582-6590): it keeps
/// `ERTS_PSFLG_ACTIVE` outside every run queue until a resume, which comes as a signal and
/// so queues it with `ERTS_PSFLG_ACTIVE_SYS`.
pub(super) fn check_enqueue(word: &mut PsFlg) -> Enqueue {
    let prio = psflg::act_prio(*word);
    if *word & (psflg::SUSPENDED | psflg::ACTIVE_SYS | psflg::DIRTY_ACTIVE_SYS) == psflg::SUSPENDED
    {
        return Enqueue::Not;
    }
    let qbit = 1_u32 << prio;
    // The highest priority queue the process is in; a bit out of range when in none.
    let in_prq = ((*word & psflg::IN_PRQ_MASK).bits() >> psflg::IN_PRQ_OFFSET) | (1 << 4);
    let max_qbit = in_prq.isolate_lowest_one();
    if qbit >= max_qbit {
        return Enqueue::Not;
    }
    *word |= psflg::in_prq(prio);
    if *word & (psflg::IN_RUNQ | psflg::USR_PRIO_MASK) != psflg::usr_prio_bits(prio) {
        return Enqueue::Proxy;
    }
    *word = (*word & !psflg::PRQ_PRIO_MASK) | psflg::IN_RUNQ | psflg::prq_prio_bits(prio);
    Enqueue::Real
}

/// Port of erts/emulator/beam/erl_process.c:6570 (check_enqueue_in_prio_queue), OTP-29.1.1: a
/// process with dirty work and no system tasks goes to the dirty run queue of its kind
/// ([`check_dirty_enqueue`]), unless it is exiting, which a normal scheduler does; any other
/// goes to a normal run queue ([`check_enqueue`]). `actual` is the word the change replaces.
fn check_enqueue_in_prio_queue(word: &mut PsFlg, actual: PsFlg) -> (Enqueue, Option<DirtyKind>) {
    if *word & (psflg::SUSPENDED | psflg::ACTIVE_SYS | psflg::DIRTY_ACTIVE_SYS) == psflg::SUSPENDED
    {
        return (Enqueue::Not, None);
    }
    if !(*word).intersects(psflg::SYS_TASKS) && (*word).intersects(psflg::DIRTY_WORK) {
        if (*word).intersects(psflg::EXITING) {
            // Termination should be done on an ordinary scheduler.
            *word &= !psflg::DIRTY_WORK;
        } else {
            let (enqueue, kind) = check_dirty_enqueue(word, actual);
            return (enqueue, Some(kind));
        }
    }
    (check_enqueue(word), None)
}

// Port of erts/emulator/beam/erl_process.c:6489 (check_dirty_enqueue_in_prio_queue),
// OTP-29.1.1. The dirty priority-queue bit is reserved in xstate after the state CAS.
fn check_dirty_enqueue(word: &mut PsFlg, actual: PsFlg) -> (Enqueue, DirtyKind) {
    let kind = if (*word).intersects(psflg::DIRTY_ACTIVE_SYS | psflg::DIRTY_CPU_PROC) {
        DirtyKind::Cpu
    } else {
        DirtyKind::Io
    };
    let prio = psflg::act_prio(*word);
    if actual & (psflg::IN_RUNQ | psflg::USR_PRIO_MASK) != psflg::usr_prio_bits(prio) {
        return (Enqueue::Proxy, kind);
    }
    *word = (*word & !psflg::PRQ_PRIO_MASK) | psflg::IN_RUNQ | psflg::prq_prio_bits(prio);
    (Enqueue::Real, kind)
}

/// What a change of `p->state` decided: the run queue entry (`enqueue`, `None` for
/// `ERTS_ENQUEUE_NOT`), the state word the change replaced (erts `a`) and the one it stored
/// (`*statep = n`). The runnable-process profile reads both.
// Port of erts/emulator/beam/erl_process.c:6899-7158 (change_proc_schedule_state,
// active_sys_enqueue: the `enqueue` result, `a` and `*statep`), OTP-29.1.1.
#[derive(Clone, Copy)]
pub(super) struct StateChange {
    pub(super) enqueue: Option<Enqueue>,
    /// The dirty run queue of the entry (`ERTS_ENQUEUE_DIRTY_*_QUEUE`), `None` for a normal one.
    pub(super) dirty: Option<DirtyKind>,
    pub(super) before: PsFlg,
    pub(super) after: PsFlg,
    /// `a & fail_state` when `active_sys_enqueue` refused the change, else zero.
    pub(super) failed: PsFlg,
}

impl StateChange {
    fn new((enqueue, dirty): (Enqueue, Option<DirtyKind>), before: PsFlg, after: PsFlg) -> Self {
        Self {
            enqueue: (enqueue != Enqueue::Not).then_some(enqueue),
            dirty,
            before,
            after,
            failed: PsFlg::EMPTY,
        }
    }

    /// The state `state` has a bit of `fail_state`: nothing was stored.
    fn refused(state: PsFlg, failed: PsFlg) -> Self {
        Self {
            failed,
            ..Self::unchanged(state)
        }
    }

    /// Nothing was stored: the word `state` was already as the change wants it.
    fn unchanged(state: PsFlg) -> Self {
        Self::new((Enqueue::Not, None), state, state)
    }

    /// `*enq_prio_p`: the priority of the entry, the actual priority of the stored word
    /// (check_enqueue_in_prio_queue).
    pub(super) fn enq_prio(&self) -> usize {
        psflg::act_prio(self.after) as usize
    }

    /// `change_proc_schedule_state`'s test for a process that became runnable: active and not
    /// suspended now, and it was neither active-and-unsuspended nor doing work before.
    pub(super) fn activated(&self) -> bool {
        (self.after & (psflg::SUSPENDED | psflg::ACTIVE)) == psflg::ACTIVE
            && (self.before & (psflg::SUSPENDED | psflg::ACTIVE)) != psflg::ACTIVE
            && !self.before.intersects(psflg::ACTIVE_SYS | ANY_RUNNING)
    }

    /// `active_sys_enqueue`'s test for a process it activated: a change was made, and the state
    /// replaced had no work in progress and was inactive or suspended.
    pub(super) fn sys_activated(&self) -> bool {
        self.before != self.after
            && !self.before.intersects(psflg::ACTIVE_SYS | ANY_RUNNING)
            && (!self.before.intersects(psflg::ACTIVE) || self.before.intersects(psflg::SUSPENDED))
    }
}

/// The run state view of the process state word. Every change is a read-modify-write of
/// the whole word, so the signal-queue bits set concurrently by senders are kept.
// Port of erts/emulator/beam/erl_process.c:6899 (change_proc_schedule_state: a cmpxchg
// loop over `p->state`), OTP-29.1.1.
pub(super) struct RunStateWord<'a>(pub(super) &'a ErtsPsState);

impl RunStateWord<'_> {
    pub(super) fn read_acqb(&self) -> u8 {
        run_state_of(self.0.read_acqb())
    }

    /// The inactivation of ERTS_CONTINUE_EXIT_DONE: the process becomes `EXITED`. A real entry
    /// still queued (the process ran through a proxy) gets a reference of its own, which the
    /// dequeue that finds it free takes over ([`execute_process`]).
    // Port of erts/emulator/beam/erl_process.c:14715-14745 (erts_continue_exit_process:
    // erts_proc_inc_refc before the cmpxchg when ERTS_PSFLG_IN_RUNQ is set, erts_proc_dec_refc
    // when the entry left the run queue before the cmpxchg), OTP-29.1.1.
    fn exit_done(&self, process: ProcPtr) -> PsFlg {
        let mut refc_inced: Option<ProcRef> = None;
        let mut a = self.0.read_nob();
        let state = loop {
            debug_assert!(a.intersects(psflg::FREE));
            let n = a & !(ANY_ACTIVE | psflg::DIRTY_ACTIVE_SYS);
            if n.intersects(psflg::IN_RUNQ) && refc_inced.is_none() {
                refc_inced = Some(process.inc_refc());
            }
            let e = a;
            a = self.0.cmpxchg_mb(n, e);
            if a == e {
                if n.intersects(psflg::IN_RUNQ) {
                    // Held by the queued entry from here on.
                    std::mem::forget(refc_inced.take());
                }
                break n;
            }
        };
        // An entry dequeued between the first read and the cmpxchg: the reference goes.
        drop(refc_inced);
        state
    }

    /// Port of erts/emulator/beam/erl_process.c:6899 (change_proc_schedule_state), OTP-29.1.1:
    /// apply `clear` then `set` to `p->state` and decide the run-queue entry. `resume_process`
    /// calls this with `clear = ERTS_PSFLG_SUSPENDED` and `set = 0`: an already-active process
    /// that is not executing is enqueued once the suspend bit drops.
    fn change_proc_schedule_state(&self, clear: PsFlg, set: PsFlg) -> StateChange {
        // `*statep`: resume_process and the exit's state change read it with
        // `erts_atomic32_read_nob` (erl_process.c:7317, 13495) right before the call.
        let mut a = self.0.read_nob();
        loop {
            if a & (psflg::FREE | psflg::ACTIVE) == psflg::FREE {
                return StateChange::unchanged(a);
            }
            let mut n = (a & !clear) | set;
            let mut enqueue = (Enqueue::Not, None);
            if (n & (psflg::SUSPENDED | ANY_RUNNING | psflg::IN_RUNQ | psflg::ACTIVE))
                == psflg::ACTIVE
                || (n & (psflg::RUNNING | psflg::RUNNING_SYS | psflg::EXITING)) == psflg::EXITING
            {
                enqueue = check_enqueue_in_prio_queue(&mut n, a);
            }
            let e = a;
            a = self.0.cmpxchg_mb(n, e);
            if a == e || (enqueue.0 == Enqueue::Not && n == a) {
                return StateChange::new(enqueue, a, n);
            }
        }
    }

    /// Set `ERTS_PSFLG_ACTIVE` (a message, a timeout, a resume) and decide whether the process
    /// needs an entry at `prio`: only an active process that is neither executing nor in a run
    /// queue does. `None` when no entry is to be made: already active, free, executing (the
    /// schedule-out sees `ACTIVE` and queues it) or already queued. The first read of the word
    /// decides, and the swap retries only while other bits change.
    // Port of erts/emulator/beam/erl_process.c:6899-7005 (change_proc_schedule_state with
    // set_state_flags = ERTS_PSFLG_ACTIVE, as schedule_process calls it), OTP-29.1.1.
    // A suspended process gets ACTIVE and no entry: check_enqueue_in_prio_queue decides it.
    pub(super) fn wake(&self, in_state: PsFlg) -> StateChange {
        // The state word the caller read is the first guess; an active receiver then needs no
        // further access to the shared word.
        let mut a = in_state;
        loop {
            if a.intersects(psflg::FREE | psflg::ACTIVE) {
                // Free and not active is never scheduled; active needs nothing.
                return StateChange::unchanged(a);
            }
            let mut n = a | psflg::ACTIVE;
            let mut enqueue = (Enqueue::Not, None);
            if n & (ANY_RUNNING | psflg::IN_RUNQ | psflg::ACTIVE) == psflg::ACTIVE {
                enqueue = check_enqueue_in_prio_queue(&mut n, a);
            }
            let e = a;
            a = self.0.cmpxchg_mb(n, e);
            if a == e {
                return StateChange::new(enqueue, a, n);
            }
        }
    }

    /// Set `ERTS_PSFLG_ACTIVE_SYS` plus `enable` (`ERTS_PSFLG_ACTIVE` when messages came with
    /// the signals) for non-message signals to handle or a system task to run, elevate the
    /// actual priority to the task's `task_prio`, and decide whether the process needs an entry
    /// at `prio`: any process not executing does, unless already queued there. A state with a
    /// bit of `fail_state` is refused. A child its creator has not yet scheduled is enqueued
    /// like any other process; the scheduler that dequeues it waits for its main lock, which the
    /// creator holds until it calls `schedule_process`.
    // Port of erts/emulator/beam/erl_process.c:7028-7158 (active_sys_enqueue: the cmpxchg loop;
    // `erts_proc_sys_schedule` calls it with fail_state = ERTS_PSFLG_FREE and no task),
    // OTP-29.1.1.
    pub(super) fn sys_schedule(
        &self,
        state: PsFlg,
        enable: PsFlg,
        fail_state: PsFlg,
        task_prio: Option<u32>,
    ) -> StateChange {
        let enable = enable | psflg::ACTIVE_SYS;
        let mut a = state;
        loop {
            if a.intersects(fail_state) {
                return StateChange::refused(a, a & fail_state);
            }
            let mut n = a | enable;
            if let Some(task_prio) = task_prio
                && psflg::act_prio(a) > task_prio
            {
                // Elevate the priority for the system task.
                n = (n & !psflg::ACT_PRIO_MASK) | psflg::act_prio_bits(task_prio);
            }
            let mut enqueue = (Enqueue::Not, None);
            if !a.intersects(ANY_RUNNING) {
                // The entry goes to the actual priority of `n`.
                enqueue = check_enqueue_in_prio_queue(&mut n, a);
            }
            if n == a && enqueue.0 == Enqueue::Not {
                return StateChange::unchanged(a);
            }
            let e = a;
            a = self.0.cmpxchg_mb(n, e);
            if a == e {
                return StateChange::new(enqueue, a, n);
            }
        }
    }

    /// The schedule-out state transition: the scheduler's running bits are cleared,
    /// `ERTS_PSFLG_ACTIVE_SYS` is set while
    /// signals or system tasks are left (`SIG_Q`, `NMSG_SIG_IN_Q`, `SYS_TASKS`) and cleared
    /// once none are, and an entry at `prio` decided for a process still active
    /// (`ACTIVE` or `ACTIVE_SYS`). Returns the new state word and the entry; a process with
    /// neither bit waits.
    // Port of erts/emulator/beam/erl_process.c:6695-6800 (schedule_out_process:
    // set_psflags / unset_psflags, the one place ERTS_PSFLG_ACTIVE_SYS is cleared,
    // check_enqueue_in_prio_queue), OTP-29.1.1.
    ///
    /// `unset` is erts' `unset_psflags` ([`schedule_out_unset_psflags`]), applied in the same
    /// change, so a normal scheduler that takes the entry finds the process no longer running.
    /// `a` is the caller's read of the word (erts `a = *statep`).
    #[inline(always)]
    pub(super) fn schedule_out_process(
        &self,
        mut a: PsFlg,
        unset: PsFlg,
    ) -> (PsFlg, Enqueue, Option<DirtyKind>) {
        const SYS_WORK: PsFlg = psflg::SIG_Q
            .union(psflg::NMSG_SIG_IN_Q)
            .union(psflg::SYS_TASKS);
        let set = if a.intersects(SYS_WORK) && !a.intersects(psflg::ACTIVE_SYS | psflg::FREE) {
            psflg::ACTIVE_SYS
        } else {
            PsFlg::EMPTY
        };
        loop {
            let mut n = a;
            if a & (psflg::ACTIVE_SYS | SYS_WORK) == psflg::ACTIVE_SYS {
                n &= !psflg::ACTIVE_SYS;
            }
            n = (n | set) & !unset;
            let (enqueue, dirty) = if !n.intersects(ANY_ACTIVE | psflg::DIRTY_ACTIVE_SYS) {
                (Enqueue::Not, None)
            } else {
                check_enqueue_in_prio_queue(&mut n, a)
            };
            let e = a;
            a = self.0.cmpxchg_mb(n, e);
            if a == e {
                return (n, enqueue, dirty);
            }
        }
    }

    /// `ERTS_PSFLG_RUNNING_SYS` to `ERTS_PSFLG_RUNNING` once the schedule-in system work is
    /// done: `Ok` with the new word when the process has Erlang work (`ACTIVE`) or is exiting;
    /// `Err` with the word read when it has none and is to be scheduled out.
    // Port of erts/emulator/beam/erl_process.c:10377-10404 (erts_schedule: the cmpxchg loop
    // after execute_sys_tasks), OTP-29.1.1.
    fn running_sys_to_running(&self) -> Result<PsFlg, PsFlg> {
        // erts starts from its local `state`, a plain read of the word.
        let mut state = self.0.read_nob();
        loop {
            debug_assert!(state.intersects(psflg::RUNNING_SYS));
            if state & (psflg::SUSPENDED | psflg::ACTIVE) != psflg::ACTIVE
                && !state.intersects(psflg::EXITING)
            {
                return Err(state);
            }
            let n = (state & !psflg::RUNNING_SYS) | psflg::RUNNING;
            let e = state;
            state = self.0.cmpxchg_mb(n, e);
            if state == e {
                return Ok(n);
            }
        }
    }

    /// Attempt the schedule-in transition using the state already read by the caller.
    // Port of erts/emulator/beam/erl_process.c:10070-10137 (erts_schedule), OTP-29.1.1.
    pub(super) fn claim(
        &self,
        mut state: PsFlg,
        band_mask: PsFlg,
        dirty: Option<DirtyKind>,
    ) -> (bool, PsFlg) {
        loop {
            let suspended = state
                & (psflg::SUSPENDED | psflg::ACTIVE_SYS | psflg::DIRTY_ACTIVE_SYS)
                == psflg::SUSPENDED;
            // MAIN remains available while the dirty native call runs on its shadow process.
            let need_forced_exit = dirty.is_none()
                && state & (ANY_RUNNING | psflg::EXITING)
                    == (psflg::DIRTY_RUNNING | psflg::EXITING);
            let runs = state.intersects(ANY_ACTIVE | psflg::DIRTY_ACTIVE_SYS)
                && !suspended
                && (!state.intersects(ANY_RUNNING) || need_forced_exit);
            let mut new = state & band_mask;
            if runs {
                new |= match dirty {
                    Some(DirtyKind::Cpu) if state.intersects(psflg::DIRTY_ACTIVE_SYS) => {
                        psflg::DIRTY_RUNNING_SYS
                    }
                    Some(_) => psflg::DIRTY_RUNNING,
                    None if state.intersects(psflg::ACTIVE_SYS) => psflg::RUNNING_SYS,
                    None => psflg::RUNNING,
                };
            }
            let exp = state;
            state = self.0.cmpxchg_relb(new, exp);
            if state == exp {
                return (runs, if runs { new } else { state });
            }
        }
    }
}

/// Scheduler-facing priority; interpretation of Erlang process flags belongs to the VM.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Priority {
    Max,
    High,
    #[default]
    Normal,
    Low,
}

impl Priority {
    pub(super) fn index(self) -> usize {
        match self {
            Self::Max => 0,
            Self::High => 1,
            Self::Normal => 2,
            Self::Low => 3,
        }
    }

    /// Decode the priority index in an `ERTS_PSFLGS_*_PRIO` field.
    pub fn from_index(index: u8) -> Self {
        match index {
            0 => Self::Max,
            1 => Self::High,
            2 => Self::Normal,
            _ => Self::Low,
        }
    }
}

/// The `ErtsTracerRef` list of a process (`p->common.tracee`).
pub type ErtsTracerRefs = ErtsTracee<crate::trace::ErtsTracer, crate::TraceSessionPointer>;

/// An owning snapshot of a task's `ErtsTracerRef` list.
pub type ErtsTracerRefOwners =
    Vec<TracerRefSnapshot<crate::trace::ErtsTracer, crate::TraceSessionRef>>;

/// Dirty scheduler class a process is scheduled out to (`ERTS_PSFLG_DIRTY_CPU_PROC` /
/// `ERTS_PSFLG_DIRTY_IO_PROC` in `p->state`).
///
/// Port of erts/emulator/beam/erl_process.h (`ERTS_SCHED_DIRTY_CPU`, `ERTS_SCHED_DIRTY_IO`), OTP-29.1.1.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DirtyKind {
    /// Dirty CPU scheduler pool.
    Cpu,
    /// Dirty I/O scheduler pool.
    Io,
}

impl DirtyKind {
    /// `ERTS_PXSFLGS_IN_CPU_PRQ_MASK_OFFSET` / `ERTS_PXSFLGS_IN_IO_PRQ_MASK_OFFSET`
    /// (erl_process.h:1418-1419).
    pub(super) fn xstate_prq_offset(self) -> u32 {
        match self {
            Self::Cpu => 0,
            Self::Io => 4,
        }
    }

    pub(super) fn index(self) -> usize {
        match self {
            Self::Cpu => 0,
            Self::Io => 1,
        }
    }
}

impl From<DirtyKind> for SchedulerType {
    fn from(kind: DirtyKind) -> Self {
        match kind {
            DirtyKind::Cpu => Self::DirtyCpu,
            DirtyKind::Io => Self::DirtyIo,
        }
    }
}

/// Port of erts/emulator/beam/erl_process.h:1367 (`ERTS_PROC_IN_DIRTY_STATE`), OTP-29.1.1:
/// queued on or executing on a dirty scheduler, and not running a system task or on a
/// normal scheduler.
pub(super) fn in_dirty_state(process: &Process) -> bool {
    // erts_check_process_code (beam_bif_load.c:659) reads the word with read_nob.
    in_dirty_state_word(process.proc_state().read_nob())
}

/// `ERTS_PROC_IN_DIRTY_STATE(state)` of a state word the caller already read.
pub(crate) fn in_dirty_state_word(state: PsFlg) -> bool {
    state.intersects(psflg::DIRTY_WORK | psflg::DIRTY_RUNNING)
        && !state.intersects(psflg::DIRTY_RUNNING_SYS | psflg::RUNNING_SYS | psflg::RUNNING)
}

/// Port of erts/emulator/beam/erl_process.h:1378 (`ERTS_PROC_NEED_DIRTY_SIG_HANDLING`),
/// OTP-29.1.1: unhandled signals and a dirty state.
pub(crate) fn need_dirty_sig_handling(state: PsFlg) -> bool {
    state.intersects(psflg::SIG_Q | psflg::SIG_IN_Q) && in_dirty_state_word(state)
}

impl Process {
    /// The scheduling bits of the process state word (`p->state`).
    pub(super) fn run_state(&self) -> RunStateWord<'_> {
        RunStateWord(self.proc_state())
    }
    /// User priority (`ERTS_PSFLGS_GET_USR_PRIO(state)`).
    pub(super) fn user_priority(&self) -> Priority {
        Priority::from_index(psflg::usr_prio(self.proc_state().read_acqb()) as u8)
    }
}

impl Process {
    /// `change_proc_schedule_state(p, clear, set, ...)`: the state change, with the runnable
    /// process profile of a process it made runnable sent under `ERTS_PROC_LOCK_STATUS`, which
    /// keeps the events of one process in order. `status_locked`: the caller holds it.
    // Port of erts/emulator/beam/erl_process.c:6899-7005 (change_proc_schedule_state:
    // `lock_status = prof_runnable_procs && !(locks & ERTS_PROC_LOCK_STATUS)`), OTP-29.1.1.
    #[inline]
    pub(super) fn change_proc_schedule_state(
        &self,
        clear: PsFlg,
        set: PsFlg,
        status_locked: bool,
    ) -> StateChange {
        let profiled = crate::natives::misc::profile_runnable_procs();
        let _status = (profiled && !status_locked).then(|| self.lock_status());
        let change = self.run_state().change_proc_schedule_state(clear, set);
        if profiled && change.activated() {
            self.profile_runnable_proc(true);
        }
        change
    }
}

impl Process {
    /// Change RUNNING_SYS to RUNNING after system work, or return the state for schedule-out.
    // Port of erts/emulator/beam/erl_process.c:10377-10404 (erts_schedule), OTP-29.1.1.
    pub fn running_sys_to_running(&self) -> Result<PsFlg, PsFlg> {
        self.run_state().running_sys_to_running()
    }

    /// Schedule dirty system execution for this running process unless it is exiting.
    // Port of erts/emulator/beam/erl_process.h (erts_schedule_dirty_sys_execution), OTP-29.1.1.
    pub fn set_dirty_active_sys(&self) {
        let state = self.proc_state();
        debug_assert!(
            state
                .read_acqb()
                .intersects(psflg::RUNNING | psflg::RUNNING_SYS)
        );
        // Don't set dirty-active-sys if we are about to exit.
        let mut a = state.read_nob();
        while !a.intersects(psflg::DIRTY_ACTIVE_SYS | psflg::EXITING) {
            let e = a;
            a = state.cmpxchg_mb(a | psflg::DIRTY_ACTIVE_SYS, e);
            if a == e {
                break;
            }
        }
    }
}

impl ProcRef {
    /// The end of the running process's exit, ERTS_CONTINUE_EXIT_DONE: FREE without ACTIVE in
    /// `p->state` (the inactivation), `esdp->free_process` instead of `esdp->current_process`,
    /// and the release of the process after thread progress. Marks in `p_flags` whether the
    /// dirty scheduler must defer deleting the process's resources.
    // Port of erts/emulator/beam/erl_process.c (erts_continue_exit_process,
    // ERTS_CONTINUE_EXIT_DONE), OTP-29.1.1.
    pub fn erts_proc_exit_done(
        &self,
        esdp: &ErtsSchedulerData,
        p_flags: &mut arinsal_term::PFlags,
    ) {
        debug_assert!(self.proc_state().read_nob().intersects(psflg::FREE));
        let process = self.ptr();
        let state = self.run_state().exit_done(process);
        esdp.current_to_free_process(process);
        if state.intersects(psflg::DIRTY_RUNNING | psflg::DIRTY_RUNNING_SYS) {
            *p_flags |= arinsal_term::pflags::F_DELAYED_DEL_PROC;
        }
        // `erts_schedule_thr_prgr_later_cleanup_op(erts_proc_dec_refc, &p->common, ...)`: the
        // reference the process table held until the ptab delete is released only after thread
        // progress, so a lookup that loaded the slot before the delete, a reader of
        // `esdp->free_process`, and this scheduler while it schedules the process out, may
        // still use the process.
        erts_schedule_thr_prgr_later_cleanup_op(
            proc_ref::raw::release_process,
            process.task_ptr().cast(),
            self.release_op(),
            Process::ALLOCATION_SIZE,
        );
    }
}

impl CP<'_> {
    /// Set EXITING under the minor locks, complete the caller's exit setup, and enqueue
    /// any entry chosen by `change_proc_schedule_state`. The caller holds MAIN.
    // Port of erts/emulator/beam/erl_process.c:13485-13547 (set_self_exiting), OTP-29.1.1.
    pub fn set_self_exiting(&mut self, reason: arinsal_term::Term, setup: impl FnOnce(&mut Self)) {
        use process_lock::flags::{erts_proc_lock, erts_proc_unlock};

        let p = self.proc_ptr();
        let lock = p.native_abi();
        let minor = ERTS_PROC_LOCKS_ALL & !ERTS_PROC_LOCK_MAIN;
        erts_proc_lock(lock, minor);
        p.set_exit_reason(reason);
        let change = p.change_proc_schedule_state(
            psflg::SUSPENDED | psflg::DIRTY_WORK,
            psflg::EXITING | psflg::ACTIVE,
            true,
        );
        setup(self);
        erts_proc_unlock(lock, minor);
        p.add2runq(&change);
    }
}
