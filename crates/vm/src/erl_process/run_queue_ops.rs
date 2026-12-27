// Port of erts/emulator/beam/erl_process.c, OTP-29.1.1.

use super::{
    CONTEXT_REDS_SYS, DIRTY_COUNT, DirtyKind, ERTS_PROC_LOCK_STATUS, ERTS_SSI_FLG_SUSPENDED,
    Enqueue, ErtsProcLocks, ErtsRunQueueHead, ErtsSchedulerData, Pid, ProcPtr, ProcRef, Process,
    PsFlg, PxsFlg, Scheduler, SchedulerType, StateChange, balance, dirty_run_queue,
    erts_get_scheduler_data, erts_no_schedulers, normal_run_queues, port_ref, psflg, run_queue,
    runq, ssi,
};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicI32, AtomicPtr, AtomicU8, AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

// Port of erts/emulator/beam/erl_process.c (erts_sched_compact_load, erts_sched_balance_util,
// erts_runq_supervision_interval), OTP-29.1.1: set by erl_start's `-scl`, `-sub` and `-sfwi`;
// `early_init` turns compact load on.
pub(crate) static ERTS_SCHED_COMPACT_LOAD: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);
pub(crate) static ERTS_SCHED_BALANCE_UTIL: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
pub(crate) static ERTS_RUNQ_SUPERVISION_INTERVAL: AtomicU64 = AtomicU64::new(0);

/// `ErtsSchedWakeupOtherThreshold`.
// Port of erts/emulator/beam/erl_process.c:5549 (ErtsSchedWakeupOtherThreshold), OTP-29.1.1.
#[derive(Clone, Copy)]
#[repr(u8)]
enum ErtsSchedWakeupOtherThreshold {
    VeryHigh,
    High,
    Medium,
    Low,
    VeryLow,
}

/// `ErtsSchedWakeupOtherType`.
// Port of erts/emulator/beam/erl_process.c:5557 (ErtsSchedWakeupOtherType), OTP-29.1.1.
#[derive(Clone, Copy)]
#[repr(u8)]
enum ErtsSchedWakeupOtherType {
    Default,
    Legacy,
}

/// `erts_sched_set_wakeup_other_threshold(type, str)`.
// Port of erts/emulator/beam/erl_process.c:5814 (erts_sched_set_wakeup_other_threshold),
// OTP-29.1.1.
pub(crate) fn erts_sched_set_wakeup_other_threshold(kind: SchedulerType, arg: &str) -> i32 {
    use ErtsSchedWakeupOtherThreshold as T;
    let threshold = match arg {
        "very_high" => T::VeryHigh,
        "high" => T::High,
        "medium" => T::Medium,
        "low" => T::Low,
        "very_low" => T::VeryLow,
        _ => return libc::EINVAL,
    };
    SCHED_WAKEUP_OTHER_PARAMS[kind as usize]
        .threshold
        .store(threshold as u8, Ordering::Relaxed);
    0
}

/// `erts_sched_set_wakeup_other_type(type, str)`: `default` or `legacy`.
// Port of erts/emulator/beam/erl_process.c:5838 (erts_sched_set_wakeup_other_type), OTP-29.1.1.
pub(crate) fn erts_sched_set_wakeup_other_type(kind: SchedulerType, arg: &str) -> i32 {
    let type_ = match arg {
        "default" => ErtsSchedWakeupOtherType::Default,
        "legacy" => ErtsSchedWakeupOtherType::Legacy,
        _ => return libc::EINVAL,
    };
    SCHED_WAKEUP_OTHER_PARAMS[kind as usize]
        .type_
        .store(type_ as u8, Ordering::Relaxed);
    0
}

/// `ERTS_RUNQ_BOUND_FLAG`: bit 0 of `p->run_queue`, set while the process is bound to the run
/// queue the rest of the word names.
// Port of erts/emulator/beam/erl_process.h:246 (ERTS_RUNQ_BOUND_FLAG), OTP-29.1.1.
const RUNQ_BOUND_FLAG: usize = 1;

/// `p->run_queue` of a process on run queue `rq`, bound to it when `bound`.
pub(super) fn runq_word(rq: &run_queue::ErtsRunQueue, bound: bool) -> *mut ErtsRunQueueHead {
    rq.head_ptr().map_addr(|addr| addr | bound as usize)
}

/// The run queue and the bound flag of a `p->run_queue` word.
fn runq_of(word: *mut ErtsRunQueueHead) -> (*mut run_queue::ErtsRunQueue, bool) {
    (
        run_queue::ErtsRunQueue::from_head_ptr(word.map_addr(|addr| addr & !RUNQ_BOUND_FLAG)),
        word.addr() & RUNQ_BOUND_FLAG != 0,
    )
}

// Port of erts/emulator/beam/erl_process.h:2711 (erts_try_change_runq_proc), OTP-29.1.1.
#[inline]
pub(super) fn try_change_runq_proc(
    run_queue: &AtomicPtr<ErtsRunQueueHead>,
    rq: &run_queue::ErtsRunQueue,
) -> bool {
    let new = runq_word(rq, false);
    let mut old = run_queue.load(Ordering::Relaxed);
    loop {
        if old.addr() & RUNQ_BOUND_FLAG != 0 {
            return false;
        }
        match run_queue.compare_exchange(old, new, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(actual) => old = actual,
        }
    }
}

/// Port of erts/emulator/beam/erl_process.c:3961 (enqueue_process), OTP-29.1.1: the low
/// priority level has no queue of its own.
pub(super) fn queue_index(priority: usize) -> usize {
    priority.min(balance::PRIORITY_NORMAL)
}

/// Result of `try_steal_task(rq, &p)` when work was stolen or arrived on `rq`.
pub(super) enum Stolen {
    /// A process to run now (`*result_proc` of `try_steal_task_from_victim`).
    Process(ProcPtr),
    /// Runnable work on `rq` (a stolen port or work enqueued on `rq` before `end_try_steal_task`).
    Work,
}

/// Stack-backed equivalent of ERTS DECLARE_EQUEUE for contended victim indices.
// Port of erts/emulator/beam/global.h (DECLARE_EQUEUE, EQUEUE_PUT, EQUEUE_GET) and
// erl_process.c (try_steal_task), OTP-29.1.1.
struct ContendedRunQueues {
    inline: [usize; 16],
    front: usize,
    len: usize,
    overflow: Option<VecDeque<usize>>,
}

impl ContendedRunQueues {
    fn new() -> Self {
        Self {
            inline: [0; 16],
            front: 0,
            len: 0,
            overflow: None,
        }
    }

    fn push_back(&mut self, run_queue: usize) {
        if let Some(overflow) = &mut self.overflow {
            overflow.push_back(run_queue);
        } else if self.len < self.inline.len() {
            let tail = (self.front + self.len) % self.inline.len();
            self.inline[tail] = run_queue;
            self.len += 1;
        } else {
            let mut overflow = VecDeque::with_capacity(self.inline.len() * 2);
            for offset in 0..self.len {
                overflow.push_back(self.inline[(self.front + offset) % self.inline.len()]);
            }
            overflow.push_back(run_queue);
            self.len = 0;
            self.overflow = Some(overflow);
        }
    }

    fn is_empty(&self) -> bool {
        self.len == 0 && self.overflow.as_ref().is_none_or(VecDeque::is_empty)
    }

    fn pop_front(&mut self) -> Option<usize> {
        if let Some(overflow) = &mut self.overflow {
            return overflow.pop_front();
        }
        if self.len == 0 {
            return None;
        }
        let run_queue = self.inline[self.front];
        self.front = (self.front + 1) % self.inline.len();
        self.len -= 1;
        Some(run_queue)
    }
}

impl Process {
    /// `erts_get_runq_proc(p, &bound)`: the process's run queue and whether it is bound.
    // Port of erts/emulator/beam/erl_process.h (erts_get_runq_proc), OTP-29.1.1.
    #[inline]
    pub(super) fn get_runq_proc(&self) -> (*mut run_queue::ErtsRunQueue, bool) {
        runq_of(self.run_queue_word().load(Ordering::Relaxed))
    }

    /// `erts_set_runq_proc(p, rq, &bound)`: move the process to `rq`, bound to it when `bound`;
    /// the previous run queue and whether the process was bound to it.
    // Port of erts/emulator/beam/erl_process.h (erts_set_runq_proc), OTP-29.1.1.
    fn set_runq_proc(
        &self,
        rq: &run_queue::ErtsRunQueue,
        bound: bool,
    ) -> (*mut run_queue::ErtsRunQueue, bool) {
        runq_of(
            self.run_queue_word()
                .swap(runq_word(rq, bound), Ordering::Relaxed),
        )
    }

    /// `erts_try_change_runq_proc(p, rq)`: move an unbound process to `rq`; `false` when the
    /// process is bound.
    // Port of erts/emulator/beam/erl_process.h (erts_try_change_runq_proc), OTP-29.1.1.
    #[inline]
    fn try_change_runq_proc(&self, rq: &run_queue::ErtsRunQueue) -> bool {
        try_change_runq_proc(self.run_queue_word(), rq)
    }

    /// `erts_bind_runq_proc(p, bind)`: bind the process to, or unbind it from, the run queue it
    /// is on; the run queue it was bound to, if any.
    // Port of erts/emulator/beam/erl_process.h (erts_bind_runq_proc), OTP-29.1.1.
    fn bind_runq_proc(&self, bind: bool) -> Option<*mut run_queue::ErtsRunQueue> {
        let old = if bind {
            self.run_queue_word()
                .fetch_or(RUNQ_BOUND_FLAG, Ordering::Relaxed)
        } else {
            self.run_queue_word()
                .fetch_and(!RUNQ_BOUND_FLAG, Ordering::Relaxed)
        };
        let (rq, bound) = runq_of(old);
        bound.then_some(rq)
    }

    /// `process_flag(scheduler, Id)` on the process itself: bind it to the one-based scheduler
    /// `scheduler_id` (`erts_set_runq_proc`), or unbind it when zero (`erts_bind_runq_proc(p,
    /// 0)`). Returns the one-based scheduler it was bound to (zero when none) and whether to
    /// yield: bound to another run queue than `curr`, the one it runs on.
    // Port of erts/emulator/beam/bif.c:2068-2100 (process_flag_2, am_scheduler), OTP-29.1.1.
    pub fn bind_scheduler(&self, esdp: &ErtsSchedulerData, scheduler_id: usize) -> (usize, bool) {
        let (old, new) = match scheduler_id.checked_sub(1) {
            None => (self.bind_runq_proc(false), None),
            Some(new) => {
                let (old, bound) = self.set_runq_proc(&normal_run_queues()[new], true);
                (bound.then_some(old), Some(new))
            }
        };
        let old_value = old.map_or(0, |rq| run_queue::raw::runq_from_ptr(rq).ix + 1);
        (old_value, new.is_some_and(|new| new + 1 != esdp.no))
    }

    /// Claim priority queue `queue` of the dirty run queue of `kind` for a new entry; `false`
    /// when the process already has one there. A process struct reserved for the entry
    /// (`IN_RUNQ` set by the caller's state change) is released again then.
    // Port of erts/emulator/beam/erl_process.c:6532-6565 (fin_dirty_enq_s_change),
    // OTP-29.1.1. The reference count erts drops for a free process belongs to its own
    // refcounting of queued structs; a `ProcRef` entry holds its own reference.
    pub(super) fn fin_dirty_enq_s_change(
        &self,
        pstruct_reserved: bool,
        prio: usize,
        kind: DirtyKind,
    ) -> bool {
        let qbit = PxsFlg::from_bits(1 << (prio as u32 + kind.xstate_prq_offset()));
        if self.proc_xstate().read_bor_mb(qbit).intersects(qbit) {
            if pstruct_reserved {
                let state = self.proc_state().read_band_nob(!psflg::IN_RUNQ);
                debug_assert!(state.intersects(psflg::IN_RUNQ));
            }
            return false;
        }
        true
    }

    /// The entry enqueued at priority `prio` left the dirty run queue of `kind`.
    // Port of erts/emulator/beam/erl_process.c:4288 (clear_proc_dirty_queue_bit), OTP-29.1.1.
    pub(super) fn clear_dirty_queue_bit(&self, prio: usize, kind: DirtyKind) {
        let qbit = PxsFlg::from_bits(1 << (prio as u32 + kind.xstate_prq_offset()));
        let old = self.proc_xstate().read_band_mb(!qbit);
        debug_assert!(old.intersects(qbit));
    }
}

fn wake_waiting(pid: Pid) -> bool {
    let Some(process) = crate::erl_process::erts_proc_lookup_raw_inc_refc(pid) else {
        return false;
    };
    process.schedule_process(process.proc_state().read_nob(), 0)
}

impl ProcRef {
    /// `schedule_process(p, in_state, locks)`: `change_proc_schedule_state(p, 0,
    /// ERTS_PSFLG_ACTIVE, ...)` starting from `in_state` (the word the caller read), then
    /// `add2runq` of the entry it decided at the priority it decided.
    /// Whether an entry was made.
    // Port of erts/emulator/beam/erl_process.c:7006-7024 (schedule_process,
    // erts_schedule_process), OTP-29.1.1. Out of line as erts_schedule_process is; the
    // state change and add2runq are inline in it.
    #[inline(never)]
    pub(crate) fn schedule_process(&self, in_state: PsFlg, locks: ErtsProcLocks) -> bool {
        let profiled = crate::natives::misc::profile_runnable_procs();
        let status = (profiled && locks & ERTS_PROC_LOCK_STATUS == 0).then(|| self.lock_status());
        let change = self.run_state().wake(in_state);
        if profiled && change.activated() {
            self.profile_runnable_proc(true);
        }
        drop(status);
        let queued = change.enqueue.is_some();
        self.add2runq(&change);
        queued
    }
}

impl Process {
    /// Run queue a process with a normal-queue entry joins. A bound process joins its own
    /// (`p->run_queue`). An unbound one starts from [`wake_affinity::wake_run_queue`]: its own or
    /// the one of the scheduler that makes it runnable; then the migration paths of that run queue
    /// may send it on (emigration, and the evacuation of offline run queues and of the run queues
    /// a multi-scheduling block suspends, change_no_used_runqs).
    // Port of erts/emulator/beam/erl_process.c:6631-6684 (select_enqueue_run_queue, the
    // ERTS_ENQUEUE_NORMAL_QUEUE case: erts_get_runq_proc, erts_check_emigration_need,
    // erts_try_change_runq_proc), OTP-29.1.1. erts always starts from `p->run_queue`; the
    // starting queue is beyond erts (docs/runtime/wake-affinity.md).
    #[inline]
    pub(super) fn select_enqueue_run_queue(
        &self,
        enq_prio: usize,
    ) -> &'static run_queue::ErtsRunQueue {
        let (home, bound) = self.get_runq_proc();
        let home = run_queue::raw::runq_from_ptr(home);
        if bound {
            return home;
        }
        let runq = super::wake_affinity::wake_run_queue(self, home);
        // Beyond erts: the balancing of `+sub true` does not separate two processes that take
        // turns. The forced moves (evacuation, an inactive queue) are not asked.
        let target = balance::erts_check_emigration_need_unless(runq, enq_prio, || {
            super::wake_affinity::takes_turns_with_waker(self, runq)
        });
        match target {
            Some(target) if self.try_change_runq_proc(target) => target,
            None if std::ptr::eq(runq, home) || self.try_change_runq_proc(runq) => runq,
            _ => run_queue::raw::runq_from_ptr(self.get_runq_proc().0),
        }
    }
}

/// Transfer one entry per flagged priority using the scheduler's published path.
/// The destination is locked on entry and return. Beyond erts, which releases it before the
/// first check: it is released only to take the lock of a queue that has something to give.
// Port of erts/emulator/beam/erl_process.c:4115 (immigrate), OTP-29.1.1.
// Out of line, as immigrate is in erts: erts_schedule's loop keeps only its own state live.
#[inline(never)]
pub(super) fn immigrate(rq: &mut run_queue::RqHold<'_>, path: &balance::MigrationPath) {
    let mut priorities = (path.flags & balance::IMMIGRATE_QMASK) >> balance::IMMIGRATE_SHFT;
    while priorities != 0 {
        let prio = priorities.trailing_zeros() as usize;
        priorities &= priorities - 1;
        let Some(from) = balance::check_immigration_need(rq.run_queue(), path, prio) else {
            continue;
        };
        rq.unlock();
        let mut source = from.lock();
        if prio == balance::PORT_PRIO_LEVEL {
            let Some(port) = source.pop_port() else {
                drop(source);
                rq.lock();
                continue;
            };
            let pp = port_ref(&port);
            pp.run_queue().set(rq.run_queue());
            drop(source);
            let destination = run_queue::erts_port_runq(&pp);
            rq.set_locked(destination);
            rq.locked().enqueue_port(port);
        } else {
            // Low and normal share a list; move the first eligible entry of this priority.
            let Some(process) = source.immigrate(prio, rq.run_queue()) else {
                drop(source);
                rq.lock();
                continue;
            };
            drop(source);
            rq.lock();
            rq.locked().enqueue_process(prio, process);
        }
    }
}

/// Queue a one-shot operation on the current run queue, redirected during evacuation.
// Port of erts/emulator/beam/erl_process.c:12018-12052 (erts_schedule_misc_op), OTP-29.1.1.
fn schedule_misc_op_global(callback: run_queue::raw::MiscCallback, arg: usize) {
    let rq = erts_get_scheduler_data(|esdp| esdp.run_queue).unwrap_or_else(|| runq(0));
    let op = run_queue::raw::MiscOp::new(callback, arg);
    let rq = balance::misc_op_run_queue(rq);
    rq.schedule_misc_op(op);
    rq.erts_notify_inc_runq();
}

/// Port of erts/emulator/beam/erl_process.c:4640-4715 (try_steal_task), OTP-29.1.1:
/// entered and returned with `own_rq` locked. Marks `own_rq` empty, unlocks it, searches
/// inactive then active victims via [`check_possible_steal_victim`], retries contended
/// victims while non-empty queues exist, and at `end_try_steal_task` relocks `own_rq` and
/// checks whether work arrived in the meantime.
// Out of line, as try_steal_task is in erts: erts_schedule's loop keeps only its own state live.
#[inline(never)]
pub(super) fn try_steal_task(own_rq: &mut run_queue::RqHold<'_>) -> Option<Stolen> {
    let rq = own_rq.run_queue();
    let old = rq.empty_runq();
    if old & balance::FLG_SUSPENDED != 0 {
        return None;
    }
    own_rq.unlock();
    let id = rq.ix;
    let (active, used) = balance::no_runqs();
    let active = active.min(used);
    // Port of erts/emulator/beam/erl_process.c:4658-4662, OTP-29.1.1: no victim when every
    // run queue is out of work or this queue is inactive.
    if balance::no_empty_run_queues() >= used as i32 || id >= active {
        return end_try_steal_task(own_rq);
    }
    // Victims skipped because their scheduler was in schedule() (erts: trylock EBUSY).
    let mut contended = ContendedRunQueues::new();
    if active < used {
        let no = used - active;
        let stop = active + id % no;
        let mut vix = stop;
        loop {
            if let Some(found) = check_possible_steal_victim(own_rq, vix, &mut contended) {
                return Some(found);
            }
            vix += 1;
            if vix >= used {
                vix = active;
            }
            if vix == stop {
                break;
            }
        }
    }
    let mut vix = id;
    loop {
        vix += 1;
        if vix >= active {
            vix = 0;
        }
        if vix == id {
            break;
        }
        if let Some(found) = check_possible_steal_victim(own_rq, vix, &mut contended) {
            return Some(found);
        }
    }
    // Port of erts/emulator/beam/erl_process.c:4701-4709: check `!EQUEUE_ISEMPTY` before
    // loading `no_empty_run_queues` so empty steals avoid an extra global atomic load.
    while !contended.is_empty() && balance::no_empty_run_queues() < used as i32 {
        let vix = contended.pop_front().expect("contended victim");
        if let Some(found) = check_possible_steal_victim(own_rq, vix, &mut contended) {
            return Some(found);
        }
    }
    end_try_steal_task(own_rq)
}

/// `end_try_steal_task`: relock `rq` and return `runq_got_work_to_execute(rq)`.
///
/// Beyond erts, a queue without work is declared empty again. While its lock was released another
/// scheduler may have queued a process here, which marks the queue non-empty and wakes nobody
/// (this scheduler is awake), and a third one may have stolen it, which leaves the mark. erts then
/// sleeps with `ERTS_RUNQ_FLG_NONEMPTY` set: `chk_wake_sched` takes the scheduler for a working
/// one, and with `+sub true` so does `erts_check_emigration_need`, so it sleeps on beside full run
/// queues. Under the lock that `scheduler_wait` releases after it has published the sleep, the
/// mark cannot come back without a wakeup.
// Port of erts/emulator/beam/erl_process.c:4711-4714 (try_steal_task), OTP-29.1.1.
fn end_try_steal_task(own_rq: &mut run_queue::RqHold<'_>) -> Option<Stolen> {
    let rq = own_rq.run_queue();
    own_rq.lock();
    if rq.has_runnable_work() {
        return Some(Stolen::Work);
    }
    rq.empty_runq();
    None
}

/// Port of erts/emulator/beam/erl_process.c:4623-4637 (check_possible_steal_victim),
/// OTP-29.1.1: read `vrq->flags` once, skip idle victims, queue contended victims on
/// `trylock` failure, and pass `flags` directly to [`try_steal_task_from_victim`].
#[inline]
fn check_possible_steal_victim(
    own_rq: &mut run_queue::RqHold<'_>,
    vix: usize,
    contended: &mut ContendedRunQueues,
) -> Option<Stolen> {
    let vrq = runq(vix);
    let flags = vrq.flags.load(Ordering::Acquire);
    if !balance::runq_got_work_to_execute_flags(flags) {
        return None;
    }
    let Some(victim) = vrq.try_lock() else {
        contended.push_back(vix);
        return None;
    };
    try_steal_task_from_victim(own_rq, victim, flags)
}

/// Port of erts/emulator/beam/erl_process.c:4468-4618 (try_steal_task_from_victim),
/// OTP-29.1.1: steal half of the highest priority queue of the victim, at least one
/// and at most 100 processes, run the first and queue the rest here. A victim without
/// processes gives up its first runnable port instead.
fn try_steal_task_from_victim(
    own_rq: &mut run_queue::RqHold<'_>,
    mut victim: run_queue::LockedRunQueue<'_>,
    flags: u32,
) -> Option<Stolen> {
    let own = own_rq.run_queue();
    let vrq = victim.run_queue();
    let mut procs_qmask = if own.flags.load(Ordering::Relaxed) & balance::FLG_HALTING != 0 {
        0
    } else {
        flags & balance::PROC_QMASK
    };
    while let Some((queue, qbit)) = first_process_queue(procs_qmask) {
        procs_qmask &= !qbit;
        let mut len = vrq.len(queue);
        if queue == balance::PRIORITY_NORMAL {
            len += vrq.len(balance::PRIORITY_LOW);
        }
        if len == 0 {
            continue;
        }
        let max = (len as usize).div_ceil(2).min(100);
        // Bound processes stay (erts_try_change_runq_proc refuses them).
        let mut chain = victim.take_chain(queue, max, own);
        if chain.is_empty() {
            continue;
        }
        drop(victim);
        let first = chain.pop_first().expect("stolen run-queue process");
        own_rq.lock();
        if !chain.is_empty() {
            // One lock of the thief's queue for the whole chain (erts_runq_lock(rq) after the
            // victim is unlocked).
            own_rq.locked().append_chain(chain);
        }
        return Some(Stolen::Process(first));
    }
    // Port of erts/emulator/beam/erl_process.c:4603-4614 (check for a runnable port to
    // steal), OTP-29.1.1.
    if let Some(port) = victim.pop_port() {
        port_ref(&port).run_queue().set(own);
        drop(victim);
        own_rq.lock();
        own_rq.locked().enqueue_port(port);
        return Some(Stolen::Work);
    }
    drop(victim);
    None
}

/// Run queue for a child created without a local parent: the creating normal scheduler's
/// run queue, or `ERTS_RUNQ_IX(0)` from a non-scheduler thread.
// Port of erts/emulator/beam/erl_process.c:12525-12531 (erl_create_process) and
// erl_process.h:2803-2809 (erts_get_runq_current), OTP-29.1.1.
pub(super) fn creator_run_queue() -> &'static run_queue::ErtsRunQueue {
    erts_get_scheduler_data(|esdp| (!esdp.sched_type.is_dirty()).then_some(esdp.run_queue))
        .flatten()
        .unwrap_or_else(|| runq(0))
}

/// Move the misc ops, ports and processes of the suspending scheduler's run queue to the run
/// queues its migration path names; bound processes it cannot move go to `sbpp`. Entered and
/// left with `rq` locked.
// Port of erts/emulator/beam/erl_process.c:4305 (evacuate_run_queue), OTP-29.1.1.
pub(super) fn evacuate_run_queue(
    rq: &mut run_queue::RqHold<'_>,
    sbpp: &mut run_queue::RunPrioQueue,
) {
    let own = rq.run_queue();
    debug_assert!(!balance::runq_ix_is_dirty(own.ix));
    let mp = balance::migration_path_managed(own.ix);
    let to_runq = |ptr: Option<std::ptr::NonNull<run_queue::ErtsRunQueue>>| {
        ptr.map(|rq| run_queue::raw::runq_from_ptr(rq.as_ptr()))
    };

    // Evacuate scheduled misc ops.
    if rq.locked().has_misc_ops() {
        let Some(to_rq) = to_runq(mp.misc_evac_runq) else {
            return;
        };
        let ops = rq
            .locked()
            .take_all_misc_ops()
            .expect("rq->misc.start is set");
        rq.unlock();
        to_rq.lock().append_misc_ops(ops);
        to_rq.erts_notify_inc_runq();
        rq.lock();
    }

    if rq.locked().has_ports() {
        let Some(to_rq) = to_runq(mp.prio[balance::PORT_PRIO_LEVEL].runq) else {
            return;
        };
        // Evacuate scheduled ports.
        while let Some(prt) = rq.locked().pop_port() {
            port_ref(&prt).run_queue().set(to_rq);
            rq.unlock();
            let mut prt_rq = run_queue::erts_port_runq(&port_ref(&prt));
            assert!(
                std::ptr::eq(prt_rq.run_queue(), to_rq),
                "Unexpected run-queue"
            );
            prt_rq.enqueue_port(prt);
            drop(prt_rq);
            rq.lock();
        }
        to_rq.erts_notify_inc_runq();
    }

    // Evacuate scheduled processes.
    for prio_q in 0..PROC_QUEUES {
        if mp.prio[prio_q].runq.is_none() {
            return;
        }
        if prio_q == balance::PRIORITY_NORMAL && mp.prio[balance::PRIORITY_LOW].runq.is_none() {
            return;
        }
        let mut state = PsFlg::EMPTY;
        while let Some(proc) = rq.locked().dequeue_process(prio_q, &mut state) {
            let prio = psflg::prq_prio(state) as usize;
            let qbit = 1 << prio;
            let max_qbit = ((state & psflg::IN_PRQ_MASK).bits() >> psflg::IN_PRQ_OFFSET)
                | (1 << balance::PROC_PRIO_LEVELS);
            if qbit > max_qbit.isolate_lowest_one() {
                // Process already queued with higher prio; drop it...
                let mut clr_bits = psflg::in_prq(prio as u32);
                let real_proc = if state.intersects(psflg::PROXY) {
                    let real = proc.proxy_real_proc();
                    run_queue::free_proxy_proc(proc);
                    real
                } else {
                    clr_bits |= psflg::IN_RUNQ;
                    proc
                };
                let old = real_proc.run_state().0.read_band_mb(!clr_bits);
                debug_assert!(old.contains(clr_bits));
                if (old & (psflg::ACTIVE | psflg::FREE)) | (clr_bits & psflg::IN_RUNQ)
                    == psflg::FREE | psflg::IN_RUNQ
                {
                    drop(real_proc.adopt_exit_refc());
                }
                continue;
            }
            let Some(to_rq) = to_runq(mp.prio[prio].runq) else {
                continue;
            };
            if !proc.try_change_runq_proc(to_rq) {
                // Bound processes get stuck here...
                sbpp.push_back(proc);
            } else {
                rq.unlock();
                to_rq.enqueue_process(prio, proc);
                to_rq.erts_notify_inc_runq();
                rq.lock();
            }
        }
    }
}

/// `rq->len` of each normal run queue: the process entries and ports it holds.
///
/// Port of erts/emulator/beam/erl_process.c:9240 (run_queues_len_aux), OTP-29.1.1.
pub(super) fn run_queue_lengths() -> Vec<u64> {
    normal_run_queue_counts(false)
}

/// Mark run queue `ix` suspended: `ERTS_SSI_FLG_SUSPENDED` on its scheduler, then
/// `ERTS_RUNQ_FLG_SUSPENDED`, then the wake that sends the scheduler to `suspend_scheduler`.
// Port of erts/emulator/beam/erl_process.c:4213 (suspend_run_queue), OTP-29.1.1.
pub(super) fn suspend_run_queue(ix: usize) {
    let rq = runq(ix);
    rq.scheduler()
        .ssi
        .flags
        .fetch_or(ERTS_SSI_FLG_SUSPENDED, Ordering::SeqCst);
    rq.flags.fetch_or(balance::FLG_SUSPENDED, Ordering::SeqCst);
    rq.wake_scheduler();
}

/// Clear `ERTS_RUNQ_FLG_SUSPENDED`/`ERTS_RUNQ_FLG_MSB_EXEC` (and the out-of-work flags) of run queue `ix` under its
/// lock, reset its balance statistics when it was suspended, then clear the scheduler's
/// `ERTS_SSI_FLG_SUSPENDED` and wake it (`nrml_sched_ix_resume_wake`).
// Port of erts/emulator/beam/erl_process.c:4224 (resume_run_queue) and :7348
// (nrml_sched_ix_resume_wake), OTP-29.1.1.
pub(super) fn resume_run_queue(ix: usize) {
    let rq = runq(ix);
    let locked = rq.lock();
    let oflgs = rq.read_bset_flags(
        balance::FLG_OUT_OF_WORK
            | balance::FLG_HALFTIME_OUT_OF_WORK
            | balance::FLG_SUSPENDED
            | balance::FLG_MSB_EXEC,
        balance::FLG_OUT_OF_WORK | balance::FLG_HALFTIME_OUT_OF_WORK,
    );
    if oflgs & (balance::FLG_SUSPENDED | balance::FLG_MSB_EXEC) != 0 {
        rq.reset_statistics();
    }
    drop(locked);
    ssi::sched_resume_wake(rq.scheduler().ssi);
}

/// Port of erts/emulator/beam/erl_process.c:3879 (wake_scheduler_on_empty_runq) and
/// erl_process.c:3859 (chk_wake_sched), OTP-29.1.1: wake one sleeping scheduler of an
/// online run queue other than `current`, searching downwards from `current`.
fn wake_scheduler_on_empty_runq(current: &run_queue::ErtsRunQueue) {
    let (active, used) = balance::no_runqs();
    let active = active.min(used) as isize;
    let mut index = current.ix as isize;
    let mut stop = index;
    if index >= active {
        index = active;
        stop = active;
    }
    // Try to wake a scheduler on an active run queue.
    loop {
        index -= 1;
        if index < 0 {
            if active == stop {
                break;
            }
            index = active - 1;
        }
        if index == stop {
            break;
        }
        if chk_wake_sched(current, index as usize, false) {
            return;
        }
    }
    if (active as usize) < used {
        // Try to activate a new run queue and wake its scheduler.
        chk_wake_sched(current, active as usize, true);
    }
}

/// Port of erts/emulator/beam/erl_process.c:3858 (chk_wake_sched), OTP-29.1.1.
fn chk_wake_sched(current: &run_queue::ErtsRunQueue, ix: usize, activate: bool) -> bool {
    if current.ix == ix {
        return false;
    }
    let rq = runq(ix);
    let flags = rq.flags.load(Ordering::Acquire);
    let suspended = flags & balance::FLG_SUSPENDED != 0;
    if activate && !suspended && balance::try_inc_no_active_runqs(ix + 1) {
        rq.flags.fetch_and(!balance::FLG_INACTIVE, Ordering::AcqRel);
    }
    // A run queue whose scheduler declared itself out of work counts as woken even when
    // that scheduler is still spinning: `ssi_wake` only acts on a sleeping one.
    if !suspended && flags & balance::FLG_NONEMPTY == 0 {
        rq.wake_scheduler();
        return true;
    }
    false
}

/// One pass of the run queue supervisor over `no_rqs` run queues: a forced wake-up of an
/// empty-run-queue scheduler for every run queue that still has work, so it steals; this
/// covers a scheduler stuck in a call that never yields.
// Port of erts/emulator/beam/erl_process.c:5782-5790 (runq_supervisor), OTP-29.1.1.
fn runq_supervise(no_rqs: usize) {
    for rq in &normal_run_queues()[..no_rqs] {
        if rq.flags.load(Ordering::Relaxed) & balance::FLG_NONEMPTY != 0 {
            let _locked = rq.lock();
            if rq.total_len() != 0 {
                wake_scheduler_on_empty_runq(rq);
            }
        }
    }
}

// Port of erts/emulator/beam/erl_process.c:3858 (wake_all_schedulers: ssi_wake of
// every scheduler), OTP-29.1.1.
fn wake_all_workers() {
    for rq in normal_run_queues() {
        rq.wake_scheduler();
    }
}

/// `erts_active_schedulers`: normal schedulers not currently in `scheduler_wait`.
// Port of erts/emulator/beam/erl_process.c:2923-2930 (erts_active_schedulers), OTP-29.1.1.
pub(crate) fn erts_active_schedulers() -> usize {
    run_queue::raw::atomic_foreach_runq(
        normal_run_queues().iter(),
        erts_no_schedulers(),
        |active, rq| active.saturating_sub(rq.waiting.load(Ordering::Relaxed) as usize),
        |active| active,
    )
}

// Port of erts/emulator/beam/erl_process.c:2933-2943 (sched_waiting), OTP-29.1.1.
// The caller holds rq->mtx while publishing the flags and updating the queue count.
pub(super) fn sched_waiting(no: u32, rq: &run_queue::ErtsRunQueue) {
    rq.flags.fetch_or(
        balance::FLG_OUT_OF_WORK | balance::FLG_HALFTIME_OUT_OF_WORK,
        Ordering::AcqRel,
    );
    balance::inc_waiting_scheds();
    rq.waiting
        .store(rq.waiting.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
    rq.woken.store(0, Ordering::Relaxed);
    if !balance::runq_ix_is_dirty(rq.ix) && crate::natives::misc::profile_scheduler_enabled() {
        crate::natives::misc::profile_scheduler_event(no, false);
    }
}

// Port of erts/emulator/beam/erl_process.c:2946-2953 (sched_active), OTP-29.1.1.
pub(super) fn sched_active(no: u32, rq: &run_queue::ErtsRunQueue) {
    balance::dec_waiting_scheds();
    rq.waiting
        .store(rq.waiting.load(Ordering::Relaxed) - 1, Ordering::Relaxed);
    if !balance::runq_ix_is_dirty(rq.ix) && crate::natives::misc::profile_scheduler_enabled() {
        crate::natives::misc::profile_scheduler_event(no, true);
    }
}

impl ProcRef {
    /// `add2runq(enqueue, prio, proc, state)`: the entry a state change decided joins the run
    /// queue `select_enqueue_run_queue` picks, under that run queue's lock
    /// (`enqueue_process`), then `smp_notify_inc_runq` wakes its scheduler if it sleeps.
    // Port of erts/emulator/beam/erl_process.c:6868 (add2runq), OTP-29.1.1.
    #[inline]
    pub(super) fn add2runq(&self, change: &StateChange) {
        let Some(kind) = change.enqueue else {
            return;
        };
        let prio = change.enq_prio();
        // select_enqueue_run_queue: a dirty entry needs its priority-queue bit in xstate.
        let rq = match change.dirty {
            Some(dirty) => {
                if !self.fin_dirty_enq_s_change(kind == Enqueue::Real, prio, dirty) {
                    return;
                }
                dirty_run_queue(dirty)
            }
            None => self.select_enqueue_run_queue(prio),
        };
        // `enqueue > 0` the process itself, else `make_proxy_proc(NULL, proc, prio)`.
        let process = self.ptr();
        let sched_p = if kind == Enqueue::Proxy {
            run_queue::make_proxy_proc(None, process, prio)
        } else {
            process
        };
        if change.dirty.is_some() {
            // A dirty run queue entry holds a reference of its own.
            std::mem::forget(process.inc_refc());
        }
        rq.enqueue_process(prio, sched_p);
        rq.erts_notify_inc_runq();
    }
}

/// Process priority queues of a run queue: max, high and normal (shared with low).
pub(super) const PROC_QUEUES: usize = balance::PRIORITY_NORMAL + 1;

/// Select the least significant non-empty process-priority bit.
// Port of erts/emulator/beam/erl_process.c:9988-10020 (erts_schedule pick_next_process), OTP-29.1.1.
#[inline(always)]
pub(super) fn first_process_queue(queue_mask: u32) -> Option<(usize, u32)> {
    let queue_mask = queue_mask & balance::PROC_QMASK;
    if queue_mask == 0 {
        return None;
    }
    let queue_bit = queue_mask.isolate_lowest_one();
    Some((queue_index(queue_bit.trailing_zeros() as usize), queue_bit))
}

pub(super) fn normal_run_queue_counts(include_active: bool) -> Vec<u64> {
    normal_run_queues()
        .iter()
        .map(|rq| rq.total_len().max(0) as u64 + u64::from(include_active && rq.is_executing()))
        .collect()
}

/// Read queue lengths and, when requested, the executing schedulers.
// Port of erts/emulator/beam/erl_process.c:9240-9300 (run_queues_len_aux, erts_run_queues_len), OTP-29.1.1.
pub(crate) fn erts_run_queues_len(include_active: bool, include_dirty_io: bool) -> Vec<u64> {
    let mut lengths = normal_run_queue_counts(include_active);
    for kind in [DirtyKind::Cpu, DirtyKind::Io]
        .into_iter()
        .take(1 + usize::from(include_dirty_io))
    {
        let len = dirty_run_queue(kind).total_len().max(0) as u64;
        let active = if include_active {
            DIRTY_COUNT[kind.index()].active.load(Ordering::Relaxed) as u64
        } else {
            0
        };
        lengths.push(len + active);
    }
    lengths
}

/// `schedule_bound_processes(rq, &sbp)` with `rq->mtx` held: the bound processes evacuation
/// left on this scheduler rejoin its run queue.
// Port of erts/emulator/beam/erl_process.c:4258 (schedule_bound_processes), OTP-29.1.1.
pub(super) fn schedule_bound_processes(
    rq: &mut run_queue::RqHold<'_>,
    mut sbp: run_queue::RunPrioQueue,
) {
    let locked = rq.locked();
    while let Some(p) = sbp.pop_first() {
        let state = p.state_word().read_acqb();
        locked.enqueue_process(psflg::prq_prio(state) as usize, p);
    }
}

// Port of erts/emulator/beam/erl_process.c:5564-5577 (default wakeup-other thresholds), OTP-29.1.1.
const WAKEUP_OTHER_FIXED_INC: i32 = CONTEXT_REDS_SYS as i32 / 10;

/// `ErtsWakeupOtherParams`: the threshold and type the switches set, and the limit and
/// decrement `set_wakeup_other_data` derives from them.
// Port of erts/emulator/beam/erl_process.c:5591 (ErtsWakeupOtherParams), OTP-29.1.1.
struct ErtsWakeupOtherParams {
    threshold: AtomicU8,
    type_: AtomicU8,
    limit: AtomicI32,
    dec_shift: AtomicI32,
    dec_mask: AtomicI32,
}

impl ErtsWakeupOtherParams {
    /// Zero, as the C static: `erts_early_init_scheduling` sets `medium`, `default`.
    const fn new() -> Self {
        Self {
            threshold: AtomicU8::new(0),
            type_: AtomicU8::new(0),
            limit: AtomicI32::new(0),
            dec_shift: AtomicI32::new(0),
            dec_mask: AtomicI32::new(0),
        }
    }

    fn threshold(&self) -> ErtsSchedWakeupOtherThreshold {
        use ErtsSchedWakeupOtherThreshold as T;
        match self.threshold.load(Ordering::Relaxed) {
            0 => T::VeryHigh,
            1 => T::High,
            2 => T::Medium,
            3 => T::Low,
            _ => T::VeryLow,
        }
    }
}

/// `sched_wakeup_other_params[type]`.
// Port of erts/emulator/beam/erl_process.c:5600 (sched_wakeup_other_params), OTP-29.1.1.
static SCHED_WAKEUP_OTHER_PARAMS: [ErtsWakeupOtherParams; 3] =
    [const { ErtsWakeupOtherParams::new() }; 3];

// Port of erts/emulator/beam/erl_process.c:5645 (wakeup_other_set_limit), OTP-29.1.1.
fn wakeup_other_set_limit(params: &ErtsWakeupOtherParams) {
    use ErtsSchedWakeupOtherThreshold as T;
    let context_reds = CONTEXT_REDS_SYS as i32;
    let (limit, dec_shift) = match params.threshold() {
        T::VeryHigh => (200 * context_reds, 3),
        T::High => (50 * context_reds, 1),
        T::Medium => (10 * context_reds, 0),
        T::Low => (context_reds, -2),
        T::VeryLow => (context_reds / 10, -5),
    };
    let dec_mask = if dec_shift < 0 {
        (1 << (i32::BITS as i32 + dec_shift)) - 1
    } else {
        !0
    };
    params.limit.store(limit, Ordering::Relaxed);
    params.dec_shift.store(dec_shift, Ordering::Relaxed);
    params.dec_mask.store(dec_mask, Ordering::Relaxed);
}

// Port of erts/emulator/beam/erl_process.c:5705 (wakeup_other_set_limit_legacy), OTP-29.1.1.
fn wakeup_other_set_limit_legacy(params: &ErtsWakeupOtherParams) {
    use ErtsSchedWakeupOtherThreshold as T;
    let context_reds = CONTEXT_REDS_SYS as i32;
    let limit = match params.threshold() {
        T::VeryHigh => 200 * context_reds,
        T::High => 50 * context_reds,
        T::Medium => 10 * context_reds,
        T::Low => context_reds,
        T::VeryLow => context_reds / 10,
    };
    params.limit.store(limit, Ordering::Relaxed);
}

// Port of erts/emulator/beam/erl_process.c:5727 (set_wakeup_other_data), OTP-29.1.1.
pub(super) fn set_wakeup_other_data() {
    for params in &SCHED_WAKEUP_OTHER_PARAMS {
        if params.type_.load(Ordering::Relaxed) == ErtsSchedWakeupOtherType::Legacy as u8 {
            wakeup_other_set_limit_legacy(params);
        } else {
            wakeup_other_set_limit(params);
        }
    }
}

/// Body of the run queue supervisor thread.
// Port of erts/emulator/beam/erl_process.c:5761 (runq_supervisor), OTP-29.1.1.
pub(super) extern "C" fn runq_supervisor(_unused: *mut c_void) -> *mut c_void {
    let interval_ms = balance::runq_supervision_interval();
    loop {
        // erts_milli_sleep(erts_runq_supervision_interval)
        thread::sleep(Duration::from_millis(interval_ms));
        let mut no_rqs = balance::no_runqs_to_supervise();
        if no_rqs == 0 {
            no_rqs = balance::runq_supervisor_wait();
        }
        runq_supervise(no_rqs);
    }
}

// Port of erts/emulator/beam/erl_process.c:5600-5607 (runq_get_wakeup_other_params), OTP-29.1.1.
// `passes`: the passes of `erts_schedule` this check stands for (docs/runtime/scheduler-duties.md).
#[inline]
pub(super) fn runq_check_wakeup_other(rq: &'static run_queue::ErtsRunQueue, passes: i32) {
    let params = &SCHED_WAKEUP_OTHER_PARAMS[rq.scheduler().sched_type as usize];
    // `wo_params->check(rq, flags)`: the function `set_wakeup_other_data` chose for the type.
    if params.type_.load(Ordering::Relaxed) == ErtsSchedWakeupOtherType::Legacy as u8 {
        wakeup_other_check_legacy(rq, params, passes);
    } else {
        wakeup_other_check(rq, params, passes);
    }
}

// Port of erts/emulator/beam/erl_process.c:5610 (wakeup_other_check), OTP-29.1.1.
#[inline(never)]
fn wakeup_other_check(
    rq: &'static run_queue::ErtsRunQueue,
    params: &ErtsWakeupOtherParams,
    passes: i32,
) {
    let wo_reds = rq.wakeup_other_reds.load(Ordering::Relaxed);
    if wo_reds != 0 {
        let left_len = rq.total_len() - 1;
        let previous = rq.wakeup_other.load(Ordering::Relaxed);
        if left_len < 1 {
            let dec_shift = params.dec_shift.load(Ordering::Relaxed);
            let reduce =
                wo_reds.wrapping_shl(dec_shift as u32) & params.dec_mask.load(Ordering::Relaxed);
            rq.wakeup_other
                .store(previous.wrapping_sub(reduce).max(0), Ordering::Relaxed);
        } else {
            let wakeup_other = previous
                .wrapping_add(left_len.wrapping_mul(wo_reds))
                .wrapping_add(passes.wrapping_mul(WAKEUP_OTHER_FIXED_INC));
            rq.wakeup_other.store(wakeup_other, Ordering::Relaxed);
            if wakeup_other > params.limit.load(Ordering::Relaxed) {
                if rq.ix >= erts_no_schedulers() {
                    if rq.waiting.load(Ordering::Relaxed) != 0 {
                        rq.wake_dirty_scheduler();
                    }
                } else {
                    if balance::no_waiting_scheds() != 0 {
                        wake_scheduler_on_empty_runq(rq);
                    }
                    rq.wakeup_other.store(0, Ordering::Relaxed);
                }
            }
        }
        rq.wakeup_other_reds.store(0, Ordering::Relaxed);
    }
}

// Port of erts/emulator/beam/erl_process.c:5680 (wakeup_other_check_legacy), OTP-29.1.1.
fn wakeup_other_check_legacy(
    rq: &'static run_queue::ErtsRunQueue,
    params: &ErtsWakeupOtherParams,
    passes: i32,
) {
    let wo_reds = rq.wakeup_other_reds.load(Ordering::Relaxed);
    if wo_reds != 0 {
        let len = rq.total_len();
        let previous = rq.wakeup_other.load(Ordering::Relaxed);
        if len < 2 {
            let reduce = wo_reds.wrapping_mul(10);
            rq.wakeup_other
                .store(previous.wrapping_sub(reduce).max(0), Ordering::Relaxed);
        } else if previous < params.limit.load(Ordering::Relaxed) {
            let wakeup_other = previous
                .wrapping_add(len.wrapping_mul(wo_reds))
                .wrapping_add(passes.wrapping_mul(WAKEUP_OTHER_FIXED_INC));
            rq.wakeup_other.store(wakeup_other, Ordering::Relaxed);
        } else {
            if balance::no_empty_run_queues() != 0 {
                wake_scheduler_on_empty_runq(rq);
            }
            rq.wakeup_other.store(0, Ordering::Relaxed);
        }
    }
    rq.wakeup_other_reds.store(0, Ordering::Relaxed);
}

impl Scheduler {
    /// Queue a one-shot operation on the current run queue, or run queue 0 outside a scheduler.
    ///
    /// Port of erts/emulator/beam/erl_process.c (erts_schedule_misc_op), OTP-29.1.1.
    pub fn erts_schedule_misc_op(&self, callback: fn(usize), arg: usize) {
        schedule_misc_op_global(callback, arg);
    }
    /// Wake a task that is waiting without a mailbox event.
    pub fn wake(&self, pid: Pid) -> bool {
        wake_waiting(pid)
    }
}

impl Scheduler {
    /// Completed run queue balance checks (`erts_debug:get_internal_state(nbalance)`).
    pub fn balance_checks(&self) -> u64 {
        balance::checks()
    }
}

impl Scheduler {
    /// Wake every scheduler. A signal dispatcher is not a scheduler, so its enqueue
    /// can lose the sleeping-flag race; the unconditional wake is the permit that
    /// `Thread::park` still observes.
    ///
    /// Port of erts/emulator/beam/erl_process.c:1575 (`erts_sched_poke` from the
    /// signal dispatcher), OTP-29.1.1.
    pub fn poke_schedulers(&self) {
        wake_all_workers();
    }
}
