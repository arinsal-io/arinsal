//! Scheduling, aborting and executing the input event in [`InputSlot`](super::raw::InputSlot).
//!
//! Beyond erts, see `docs/runtime/port-input-slot.md`: the ports of erl_port_task.c
//! (erts_port_task_schedule, erts_port_task_abort, begin_port_cleanup) for an event that needs
//! no `ErtsPortTask`.

use std::sync::atomic::Ordering;

use super::raw::{ErtsPortTaskHandle, InputEvent, io_task_done};
use super::{
    PTS_FLG_EXEC, PTS_FLG_EXIT, PTS_FLG_HAVE_BUSY_TASKS, PTS_FLG_HAVE_INPUT, PTS_FLG_HAVE_TASKS,
    PTS_FLG_IN_RUNQ, erts_port_task_dec_outstanding_io_tasks,
};
use crate::drv::Port;
use crate::drv::select::ErtsIoTask;

/// The port has, or may have, tasks that an event scheduled now comes after.
const NOT_IDLE: u32 = PTS_FLG_IN_RUNQ
    | PTS_FLG_EXEC
    | PTS_FLG_HAVE_TASKS
    | PTS_FLG_HAVE_BUSY_TASKS
    | PTS_FLG_HAVE_INPUT
    | PTS_FLG_EXIT;

impl Port {
    /// Schedule the input event of `task` in the port's slot. `false` leaves nothing behind: the
    /// port has other tasks, is exiting, or `runnable_ports` is profiled, and the event takes
    /// its place in the task queue. The caller holds `fd_mtx(fd)` and delays thread progress.
    pub(super) fn schedule_input(&self, task: &ErtsIoTask, is_scheduler_event: bool) -> bool {
        let mut act = self.f_sched_flags().load(Ordering::Acquire);
        if act & NOT_IDLE != 0 || crate::natives::misc::profile_ports_enabled() {
            return false;
        }
        let event = InputEvent::new(task, is_scheduler_event);
        // The handle comes first: from `put` on an executor may take the event and reset it.
        task.task.publish_input(*self);
        if !self.f_input().put(event) {
            task.task.reset();
            return false;
        }
        while let Err(current) = self.f_sched_flags().compare_exchange(
            act,
            act | PTS_FLG_IN_RUNQ | PTS_FLG_HAVE_INPUT,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            act = current;
            if act & NOT_IDLE != 0 {
                if self.f_input().take_task_of(&task.task).is_none() {
                    // An executor or the port's cleanup took the event over.
                    return true;
                }
                task.task.reset();
                return false;
            }
        }
        crate::port::erts_port_task_schedule(self);
        true
    }

    /// `erts_port_task_abort` for the event of `pthp` in the port's slot. The port stays in its
    /// run queue, as with an aborted task.
    pub(super) fn abort_input(&self, pthp: &ErtsPortTaskHandle) -> bool {
        let Some(event) = self.f_input().take_task_of(pthp) else {
            return false;
        };
        pthp.reset();
        if event.is_scheduler_event && crate::drv::check_io::erts_sched_poll_enabled() {
            erts_port_task_dec_outstanding_io_tasks();
        }
        true
    }

    /// `ERTS_PORT_TASK_INPUT` of erts_port_task_execute for an event taken out of the slot.
    pub(super) fn execute_input(&self, event: &InputEvent) {
        let task = event.io_task();
        self.run_io(0, task.fd);
        io_task_done(*self, 0, task, event.is_scheduler_event);
    }

    /// `begin_port_cleanup` for the event of a port that is gone.
    pub(super) fn cleanup_input(&self) {
        if self.f_input().is_empty() {
            return;
        }
        if let Some(event) = self.f_input().take() {
            let task = event.io_task();
            let fd = task.fd;
            task.task.reset();
            crate::drv::select::stale_io_task(*self, fd, 0);
        }
    }
}
