//! The system task queues of one process: `ErtsProcSysTaskQs`.
//!
//! Port of erts/emulator/beam/erl_process.h (`ErtsProcSysTaskQs`, `ERTS_PSTT_*` queues,
//! `RESCHEDULE_LOW`) and the queue operations of erl_process.c (`active_sys_enqueue` linking a
//! task, `fetch_sys_task` choosing a queue, `save_gc_task`, `erts_set_gc_state` splicing the
//! delayed queues in front), OTP-29.1.1.
//!
//! Each priority is a circular list of `ErtsProcSysTask` blocks ([`raw`]). `p->sys_task_qs` is
//! guarded by `ERTS_PROC_LOCK_STATUS`; `ERTS_PSD_DELAYED_GC_TASK_QS` holds a second set of
//! the same type, guarded by the main lock.

#[allow(unsafe_code)]
mod raw;

use raw::TaskLists;
pub use raw::{
    DirtySysTasks, ERTS_MAX_PROC_SYS_TASK_ARGS, ErtsProcSysTask, SysTask, SysTaskQsRef,
    init_proc_sys_task_queues_alloc,
};

/// `ErtsProcSysTaskType`: what a queued system task does.
// Port of erts/emulator/beam/erl_process.c:456-467 (ErtsProcSysTaskType), OTP-29.1.1.
#[repr(u32)]
#[derive(Clone, Copy)]
pub enum ErtsProcSysTaskType {
    /// Fullsweep collection.
    CollectMajor,
    /// Generational collection.
    CollectMinor,
    /// Check whether the target still has a direct reference to old module code.
    CheckProcessCode,
    /// `ERTS_PSTT_CLA`: the collection phase after `ERTS_SIG_Q_OP_CLA` scanned the queue.
    CopyLiteralArea,
    /// `ERTS_PSTT_FTMQ`: deliver pending tracer NIF messages without a reply.
    FlushTraceMessages,
    /// `ERTS_PSTT_ETS_FREE_FIXATION`: remove a detached `DbFixation` from the target PSD list.
    FreeEtsFixation,
    /// `ERTS_PSTT_PRIO_SIG`: elevate priority until the target handles its signals.
    PrioSig,
    /// `erts_internal:request_system_task/3,4` `system_task_test` (erts `ERTS_PSTT_TEST`).
    SystemTaskTest,
    /// Beyond erts: the resume scan of unlinked tier-2 regions, on the code purger.
    Tier2ResumeScan,
    /// Beyond erts: a process the resume scan asked moves its own `c_p->i` out of the unlinked
    /// tier-2 regions (as `ERTS_PSTT_CPC` checks the process's own code).
    Tier2ResumeCheck,
}

/// `MAX_BIT`, `HIGH_BIT`, `NORMAL_BIT`, `LOW_BIT`: bit `1 << prio` of a `qmask`.
pub const MAX_BIT: u32 = 1 << 0;
/// See [`MAX_BIT`].
pub const HIGH_BIT: u32 = 1 << 1;
/// See [`MAX_BIT`].
pub const NORMAL_BIT: u32 = 1 << 2;
/// See [`MAX_BIT`].
pub const LOW_BIT: u32 = 1 << 3;

/// `RESCHEDULE_LOW`: normal-priority tasks fetched before a waiting low-priority one.
const RESCHEDULE_LOW: u32 = 8;
const PRIORITY_NORMAL: usize = 2;
const PRIORITY_LOW: usize = 3;

/// `ErtsProcSysTaskQs`: one queue per priority, the mask of the non-empty ones and the count of
/// normal-priority tasks fetched since the last low-priority one. It lives in a
/// `PROC_SYS_TSK_QS` block owned by a [`SysTaskQsRef`].
#[repr(C)]
pub struct ErtsProcSysTaskQs {
    qmask: u32,
    ncount: u32,
    q: TaskLists,
}

impl ErtsProcSysTaskQs {
    fn empty() -> Self {
        Self {
            qmask: 0,
            ncount: 0,
            q: TaskLists::default(),
        }
    }

    /// `qs->qmask`: bit `1 << prio` set for each non-empty queue.
    pub fn qmask(&self) -> u32 {
        self.qmask
    }

    /// Whether no task is queued.
    pub fn is_empty(&self) -> bool {
        self.qmask == 0
    }

    /// The task queue `prio`'s tasks, front first.
    pub fn queue(&self, prio: usize) -> impl Iterator<Item = &ErtsProcSysTask> {
        self.q.iter(prio)
    }

    /// Link `task` last in the queue of `prio` (`active_sys_enqueue`, `save_gc_task`).
    pub fn enqueue(&mut self, prio: usize, task: SysTask) {
        self.q.link_last(prio, task);
        self.qmask |= 1 << prio;
    }

    /// The priority of the lowest bit of `qmask`, as `fetch_sys_task` and `erts_set_process_priority`
    /// derive it; `None` for an empty mask.
    pub fn highest_priority(qmask: u32) -> Option<usize> {
        (qmask != 0).then(|| qmask.trailing_zeros() as usize)
    }

    /// The queue `fetch_sys_task` takes the next task from: the lowest set bit, except that a
    /// waiting low-priority queue is served after [`RESCHEDULE_LOW`] normal-priority tasks.
    // Port of erts/emulator/beam/erl_process.c:10646 (fetch_sys_task, the `qbit` switch).
    fn fetch_queue(&mut self) -> Option<usize> {
        let prio = Self::highest_priority(self.qmask)?;
        if prio == PRIORITY_NORMAL && self.qmask & LOW_BIT != 0 {
            self.ncount += 1;
            if self.ncount > RESCHEDULE_LOW {
                self.ncount = 0;
                return Some(PRIORITY_LOW);
            }
        }
        Some(prio)
    }

    /// Unlink the first task of the queue `fetch_sys_task` serves next. Returns its priority
    /// and the task; the mask loses the queue's bit when the queue empties.
    pub fn fetch(&mut self) -> Option<(usize, SysTask)> {
        let prio = self.fetch_queue()?;
        let task = self.q.unlink_first(prio)?;
        if self.q.is_empty(prio) {
            self.qmask &= !(1 << prio);
        }
        Some((prio, task))
    }

    /// Move the delayed tasks `delayed` in front of the queued ones, priority by priority.
    // Port of erts/emulator/beam/erl_process.c:11843-11925 (erts_set_gc_state, "We push delayed
    // tasks to the front of the queue since they have already made it to the front once").
    pub fn push_delayed_front(&mut self, delayed: &mut Self) {
        for prio in 0..4 {
            if delayed.q.is_empty(prio) {
                continue;
            }
            self.q.splice_front(prio, &mut delayed.q);
            self.qmask |= 1 << prio;
        }
        delayed.qmask = 0;
    }
}
