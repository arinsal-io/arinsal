// Port of erts/emulator/beam/erl_process.c, OTP-29.1.1.

use super::{
    ErtsProcSysTaskQs, ErtsSchedulerData, HIGH_BIT, MAX_BIT, Pid, Priority, ProcRef, Process,
    PsFlg, RawProc, SysTask, SysTaskQsRef, erts_proc, psflg,
};

/// A system task `schedule_process_sys_task` could not queue: `fail_state` is the `a & fail_state`
/// bits that refused it ([`psflg::FREE`] when the process does not exist), and the caller keeps
/// the task, as erts' callers do (`notify_sys_task_executed`, `dispatch_system_task`).
pub struct SysTaskRefused {
    /// The refusing bits of the state word.
    pub fail_state: PsFlg,
    /// The task, not queued.
    pub task: SysTask,
}

/// What `active_sys_enqueue` returns: the state word it ended with (`n`) and, when the process
/// refused the change, the failing bits and the task it did not link.
pub(crate) struct SysEnqueued {
    pub(crate) state: PsFlg,
    refused: Option<(PsFlg, Option<SysTask>)>,
}

/// Everything of a process the scheduler and a running task's context reach without the task
/// cell. Port of erts/emulator/beam/erl_process.h (`struct process`: the scheduling fields
/// next to the pointer the emulator passes around as `c_p`), OTP-29.1.1.
/// `p->sys_task_qs`: the queue set, allocated with the first task and freed with the last.
/// The task `fetch_sys_task` unlinked with its priority, and the mask of the queues left.
pub type FetchedSysTask = (Option<(Priority, SysTask)>, u32);

/// The system task queues, present while the process has tasks queued.
pub type ProcSysTaskQs = Option<SysTaskQsRef>;

impl Process {
    /// `fetch_sys_task(c_p, state, &qmask, &prio)`: unlink the next system task under
    /// `ERTS_PROC_LOCK_STATUS`, unless the process has exclusively higher priority user work,
    /// and recompute the actual priority and `ERTS_PSFLG_SYS_TASKS` from what is left.
    /// `state` is the caller's last read of the state word; `delayed_qmask` is the `qmask` of
    /// `ERTS_PSD_DELAYED_GC_TASK_QS`, which only the process itself (main lock) reads. Returns
    /// the task with its priority, and the mask of the queues that still hold tasks.
    // Port of erts/emulator/beam/erl_process.c:10646-10786 (fetch_sys_task), OTP-29.1.1.
    pub fn fetch_sys_task(&self, state: PsFlg, delayed_qmask: u32) -> FetchedSysTask {
        let mut slot = self.lock_status();
        let mut qmask = 0;
        let mut found = None;
        if let Some(queues) = self.sys_task_qs(&mut slot).as_mut() {
            qmask = queues.qmask();
            if state & (psflg::DIRTY_WORK | psflg::ACTIVE | psflg::EXITING | psflg::SUSPENDED)
                == psflg::ACTIVE
            {
                // No sys tasks if we got exclusively higher prio user work to do; ignoring
                // dirty work.
                let blocked = match psflg::usr_prio(state) {
                    0 => qmask & MAX_BIT == 0,
                    1 => qmask & (MAX_BIT | HIGH_BIT) == 0,
                    _ => false,
                };
                if blocked {
                    return (None, qmask);
                }
            }
            found = queues.fetch();
            let Some((prio, _)) = &found else {
                unreachable!("a queue set holds a task while its qmask is set");
            };
            qmask = queues.qmask();
            if qmask & (1 << prio) != 0 {
                // The queue still holds tasks: nothing to update.
                return (
                    found.map(|(prio, task)| (Priority::from_index(prio as u8), task)),
                    qmask,
                );
            }
        }
        // `update_state:` the actual priority follows the highest priority task left, queued or
        // delayed.
        let mut qmask2 = qmask;
        if state.intersects(psflg::DELAYED_SYS) {
            qmask2 |= delayed_qmask;
        }
        let st_prio = ErtsProcSysTaskQs::highest_priority(qmask2).unwrap_or(3) as u32;
        // `unused_qs`: the queue set is freed with its last task, once STATUS is released.
        let unused_qs = if qmask == 0 {
            self.sys_task_qs(&mut slot).take()
        } else {
            None
        };
        let mut a = state;
        loop {
            let prio = psflg::usr_prio(a).min(st_prio);
            let mut n = (a & !psflg::ACT_PRIO_MASK) | psflg::act_prio_bits(prio);
            if qmask == 0 {
                n &= !psflg::SYS_TASKS;
            }
            if a == n {
                break;
            }
            let e = a;
            a = self.proc_state().cmpxchg_nob(n, e);
            if a == e {
                break;
            }
        }
        drop(slot);
        drop(unused_qs);
        (
            found.map(|(prio, task)| (Priority::from_index(prio as u8), task)),
            qmask,
        )
    }

    /// Keep an exiting process at the priority of its signal-management task.
    // Port of erts/emulator/beam/erl_process.c (exit_permanent_prio_elevation), OTP-29.1.1.
    fn exit_permanent_sys_task_prio(&self, state: PsFlg, priority: Priority) {
        let task_priority = priority.index() as u32;
        let mut a = state;
        loop {
            debug_assert!(a.intersects(psflg::EXITING));
            if task_priority >= psflg::usr_prio(a) {
                return;
            }
            let n = (a & !(psflg::USR_PRIO_MASK | psflg::ACT_PRIO_MASK))
                | psflg::usr_prio_bits(task_priority)
                | psflg::act_prio_bits(task_priority);
            let e = a;
            a = self.proc_state().cmpxchg_mb(n, e);
            if a == e {
                return;
            }
        }
    }

    /// Set the user priority; the actual priority follows it unless system tasks keep it
    /// elevated. It takes effect when the process is next queued. `delayed_qmask` is the `qmask`
    /// of `ERTS_PSD_DELAYED_GC_TASK_QS`, which the process itself (main lock) reads.
    // Port of erts/emulator/beam/erl_process.c:9456-9545 (erts_set_process_priority),
    // OTP-29.1.1.
    pub fn set_user_priority(&self, nprio: Priority, delayed_qmask: u32) -> Priority {
        let nprio = nprio.index() as u32;
        let mut a = self.proc_state().read_nob();
        if psflg::usr_prio(a) == nprio {
            return Priority::from_index(nprio as u8);
        }
        let mut status = (a.intersects(psflg::ACTIVE_SYS)).then(|| self.lock_status());
        loop {
            let aprio = if !a.intersects(psflg::ACTIVE_SYS | psflg::DELAYED_SYS) {
                nprio
            } else {
                let status = status.get_or_insert_with(|| self.lock_status());
                let mut qmask = 0;
                if a.intersects(psflg::SYS_TASKS) {
                    qmask |= self
                        .sys_task_qs(status)
                        .as_ref()
                        .map_or(0, |queues| queues.qmask());
                }
                if a.intersects(psflg::DELAYED_SYS) {
                    qmask |= delayed_qmask;
                }
                ErtsProcSysTaskQs::highest_priority(qmask)
                    .map_or(nprio, |prio| nprio.min(prio as u32))
            };
            let n = (a & !(psflg::USR_PRIO_MASK | psflg::ACT_PRIO_MASK))
                | psflg::usr_prio_bits(nprio)
                | psflg::act_prio_bits(aprio);
            let e = a;
            a = self.proc_state().cmpxchg_mb(n, e);
            if a == e {
                return Priority::from_index(psflg::usr_prio(a) as u8);
            }
        }
    }
}

impl ProcRef {
    /// `active_sys_enqueue(p, sys_task, task_prio, enable_flags, state, &fail_state)`: mark the
    /// process as having system work, link `sys_task` into its `sys_task_qs` under
    /// `ERTS_PROC_LOCK_STATUS` and hand the run queue entry the change decided to `add2runq`.
    /// `sys_task` is the task with its priority; the actual priority is elevated to it.
    // Port of erts/emulator/beam/erl_process.c:7028-7158 (active_sys_enqueue), OTP-29.1.1.
    pub(crate) fn active_sys_enqueue(
        &self,
        sys_task: Option<(Priority, SysTask)>,
        enable_flags: PsFlg,
        state: PsFlg,
        fail_state: PsFlg,
    ) -> SysEnqueued {
        let runnable_procs = crate::natives::misc::profile_runnable_procs();
        // When runnable_procs is enabled, we need to take the status lock to prevent trace
        // messages from being sent in the wrong order. The lock must be held over the call to
        // add2runq. Otherwise, we only need to take it when we're enqueuing a task and can
        // safely release it before add2runq.
        let mut status = (sys_task.is_some() || runnable_procs).then(|| self.lock_status());
        let task_prio = sys_task.as_ref().map(|(prio, _)| prio.index() as u32);
        let change = self
            .run_state()
            .sys_schedule(state, enable_flags, fail_state, task_prio);
        if !change.failed.is_empty() {
            return SysEnqueued {
                state: change.after,
                refused: Some((change.failed, sys_task.map(|(_, task)| task))),
            };
        }
        if runnable_procs && change.sys_activated() {
            // We activated a previously inactive process.
            self.profile_runnable_proc(true);
        }
        if let Some((prio, task)) = sys_task {
            let stqs = self.sys_task_qs(
                status
                    .as_mut()
                    .expect("the status lock is held to link a task"),
            );
            match stqs {
                Some(stqs) => stqs.enqueue(prio.index(), task),
                None => *stqs = Some(SysTaskQsRef::alloc(prio.index(), task)),
            }
        }
        if !runnable_procs {
            status = None;
        }
        self.add2runq(&change);
        drop(status);
        SysEnqueued {
            state: change.after,
            refused: None,
        }
    }

    /// `schedule_process_sys_task(p, prio, st, &fail_state)`: queue `task` on `process` unless its
    /// state has a bit of `fail_state`.
    // Port of erts/emulator/beam/erl_process.c:7221 (schedule_process_sys_task), OTP-29.1.1.
    pub fn schedule_process_sys_task(
        &self,
        prio: Priority,
        task: SysTask,
        fail_state: PsFlg,
    ) -> Result<(), SysTaskRefused> {
        let state = self.proc_state().read_acqb();
        if state.intersects(fail_state) {
            return Err(SysTaskRefused {
                fail_state: state & fail_state,
                task,
            });
        }
        let queued =
            self.active_sys_enqueue(Some((prio, task)), psflg::SYS_TASKS, state, fail_state);
        match queued.refused {
            None => Ok(()),
            Some((fail_state, task)) => Err(SysTaskRefused {
                fail_state,
                task: task.expect("a refused system task is handed back"),
            }),
        }
    }
}

// Port of erts/emulator/beam/erl_process.c:11634 (schedule_generic_sys_task), OTP-29.1.1.
pub(crate) fn schedule_generic_sys_task_inner(
    pid: Pid,
    priority: Option<Priority>,
    new: impl FnOnce() -> SysTask,
) -> bool {
    let queue = |rp: &ProcRef| {
        let task = new();
        let (prio, fail_state) = match priority {
            Some(prio) => (prio, psflg::FREE),
            None => (rp.user_priority(), psflg::EXITING),
        };
        rp.schedule_process_sys_task(prio, task, fail_state).is_ok()
    };
    // `rp = erts_proc_lookup_raw(pid)`: the caller is a managed thread or holds an
    // `erts_thr_progress_unmanaged_delay()` (erts_schedule_flush_trace_messages).
    erts_proc()
        .erts_proc_lookup_raw(pid, queue)
        .unwrap_or(false)
}

impl Process {
    /// Preserve the signal task's priority after that task makes the process exit.
    // Port of erts/emulator/beam/erl_process.c (exit_permanent_prio_elevation), OTP-29.1.1.
    pub fn exit_permanent_sys_task_priority(&self, priority: Priority) {
        self.exit_permanent_sys_task_prio(self.proc_state().read_acqb(), priority);
    }

    /// A task of priority `prio` joined the delayed GC queues: `ERTS_PSFLG_DELAYED_SYS` is set
    /// and the actual priority is elevated to the task's.
    // Port of erts/emulator/beam/erl_process.c:11780-11800 (save_gc_task, the state update at the
    // end), OTP-29.1.1.
    pub fn save_gc_task_state(&self, prio: Priority) {
        let prio = prio.index() as u32;
        let state = self.proc_state();
        let mut a = state.read_nob();
        while !a.intersects(psflg::DELAYED_SYS) || prio < psflg::act_prio(a) {
            let mut n = a | psflg::DELAYED_SYS;
            if prio < psflg::act_prio(a) {
                n = (n & !psflg::ACT_PRIO_MASK) | psflg::act_prio_bits(prio);
            }
            let e = a;
            a = state.cmpxchg_relb(n, e);
            if a == e {
                break;
            }
        }
    }

    /// Move the delayed GC task queues in front of `p->sys_task_qs` and set
    /// `ERTS_PSFLG_ACTIVE_SYS | ERTS_PSFLG_SYS_TASKS`, clearing `ERTS_PSFLG_DELAYED_SYS`.
    // Port of erts/emulator/beam/erl_process.c:11843-11938 (erts_set_gc_state, "Move delayed gc
    // tasks into sys tasks queues"), OTP-29.1.1.
    pub fn move_delayed_gc_tasks(&self, mut delayed: SysTaskQsRef) {
        let mut slot = self.lock_status();
        // `proc_sys_task_queues_free(dgc_tsk_qs)` once STATUS is released.
        let stqs = self.sys_task_qs(&mut slot);
        let unused_qs = match stqs.as_mut() {
            None => {
                *stqs = Some(delayed);
                None
            }
            Some(queues) => {
                queues.push_delayed_front(&mut delayed);
                Some(delayed)
            }
        };
        let state = self.proc_state();
        state.read_bset_nob(
            psflg::DELAYED_SYS | psflg::ACTIVE_SYS | psflg::SYS_TASKS,
            psflg::ACTIVE_SYS | psflg::SYS_TASKS,
        );
        drop(slot);
        drop(unused_qs);
    }
}

/// Schedule a literal-area GC task at the recipient's user priority.
// Port of erts/emulator/beam/erl_process.c:11590 (erts_schedule_cla_gc), OTP-29.1.1.
pub fn erts_schedule_cla_gc(rp: &RawProc<'_>, task: SysTask) -> Result<(), SysTaskRefused> {
    rp.process
        .schedule_process_sys_task(rp.process.user_priority(), task, psflg::FREE)
}

/// Queue a generic system task. An omitted priority uses the target's user priority.
// Port of erts/emulator/beam/erl_process.c:11634 (schedule_generic_sys_task), OTP-29.1.1.
pub fn schedule_generic_sys_task(
    _esdp: &ErtsSchedulerData,
    pid: Pid,
    priority: Option<Priority>,
    new: impl FnOnce() -> SysTask,
) -> bool {
    schedule_generic_sys_task_inner(pid, priority, new)
}
