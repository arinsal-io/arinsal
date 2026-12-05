//! Runtime initialization and process operations ported from erl_init.c and erl_process.c.

use super::*;

/// Shared interpreter and scheduler handles for a set of local processes.
pub(crate) struct Runtime {
    // Set once when the scheduler starts; read without a lock like erts' scheduler data.
    /// Held for the VM lifetime (erts reads its scheduler data through globals / `esdp`, with no
    /// per-process runtime refcount).
    pub(super) scheduler: OnceLock<Arc<Scheduler>>,
}

/// Suspend-monitor pause of one process's receive timeout (erts `ErtsPausedProcTimer`): the
/// number of active suspends holding it and the time the timer had left when it was paused.
pub(crate) struct TimerPause {
    count: u32,
    /// `time_left_in_msec` when the running timer was paused.
    time_left_ms: u64,
}

/// Value and process info returned by a scheduler-backed entry process.
pub struct ScheduledResult {
    /// Owned result for differential tests and callers that need structure.
    pub term: arinsal_etf::OwnedTerm,
    /// `process_info(self(), total_heap_size)` after the call, in words.
    pub heap_words: usize,
    /// `process_info(self(), garbage_collection)`'s `minor_gcs` value, reset by a major GC.
    pub minor_gcs: u64,
}

impl ScheduledResult {
    /// The printed Erlang result, rendered when asked for: printing a bignum in decimal is
    /// quadratic in its size, as erts' `write_big` is, so no result is printed unread.
    pub fn text(&self) -> String {
        self.term.to_string()
    }
}

impl Runtime {
    #[inline]
    pub(crate) fn next_ref(&self) -> u64 {
        crate::unique::next_ref_id()
    }

    /// The scheduler once it exists; unlike [`Runtime::scheduler`] a missing one builds no error.
    #[inline]
    pub(crate) fn scheduler_if_started(&self) -> Option<&Arc<Scheduler>> {
        self.scheduler.get()
    }

    pub(crate) fn scheduler(&self) -> Result<&Arc<Scheduler>, VmError> {
        self.scheduler
            .get()
            .ok_or_else(|| VmError::Unsupported("scheduler has stopped".into()))
    }

    /// Owned handle for the few callers that store the scheduler (ports, deferred replies).
    pub(crate) fn scheduler_arc(&self) -> Result<Arc<Scheduler>, VmError> {
        self.scheduler().cloned()
    }

    /// Read a suspended process while its scheduler task cell is locked.
    /// Port of erts/emulator/beam/erl_debugger.c:570-600, OTP-29.1.1.
    pub(crate) fn inspect_suspended<R>(
        &self,
        pid: Pid,
        inspect: impl FnOnce(&Process) -> R,
    ) -> Option<R> {
        if self.suspend_total_of(pid) == 0 {
            return None;
        }
        let scheduler = self.scheduler().ok()?;
        scheduler.inspect_waiting(pid, |target| {
            if self.suspend_total_of(pid) == 0 {
                return None;
            }
            Some(inspect(target))
        })?
    }

    /// `erts_pause_proc_timer`: one more active suspend holds `process`' receive timeout and the
    /// BIF timers aimed at it. The first pause cancels a set receive timer that has not fired
    /// and records the time it had left, so it cannot fire while the process is suspended; a
    /// timer that already fired stays fired. The count nests like erts' `pptmr->count` and
    /// `paused_bif_timers->count`.
    // Port of erts/emulator/beam/erl_hl_timer.c:2849 (erts_pause_proc_timer), :1029
    // (create_paused_proc_timer) and :2864 (erts_pause_bif_timers), OTP-29.1.1.
    pub(crate) fn erts_pause_proc_timer(&self, process: &mut Process) {
        if let Some(pause) = process.timer_pause.as_mut() {
            pause.count += 1;
            return;
        }
        let probe = process.signal_probe().expect("a live suspended process");
        if let Some(time_left_ms) =
            crate::erl_process::timer::time_left_for_proc_timer(probe.receive_timer())
        {
            process.cancel_receive_timer();
            process.timer_pause = Some(TimerPause {
                count: 1,
                time_left_ms,
            });
        }
    }

    /// `erts_resume_paused_proc_timer`: the last resume sets the receive timer again with the
    /// time it had left (`erts_set_proc_timer_uword(c_p, time_left)`).
    // Port of erts/emulator/beam/erl_hl_timer.c:2919 (erts_resume_paused_proc_timer), OTP-29.1.1.
    pub(crate) fn erts_resume_proc_timer(&self, process: &mut Process) {
        let Some(pause) = process.timer_pause.as_mut() else {
            return;
        };
        pause.count -= 1;
        if pause.count != 0 {
            return;
        }
        let left = pause.time_left_ms;
        process.timer_pause = None;
        use arinsal_term::pflags::{F_INSLPQUEUE, F_TIMO};
        // Port of erts/emulator/beam/erl_hl_timer.c:2809 (erts_set_proc_timer_uword),
        // OTP-29.1.1.
        if left == 0 {
            process.heap.abi.flags |= F_TIMO;
        } else {
            let pos = crate::receive_timeout_pos(left);
            process.heap.abi.flags |= F_INSLPQUEUE;
            let c_p =
                crate::proc_create::raw::bif_process_fields(std::ptr::from_mut(process).cast());
            crate::erts_proc_sched_data_ref(process, |esdp| {
                c_p.erts_set_proc_timer_term(esdp, pos)
            })
            .expect("a suspended process resumes on a scheduler thread");
        }
    }

    /// Live pids in this runtime's process table.
    ///
    /// Port of erts/emulator/beam/erl_ptab.c:1515 (`erts_ptab_processes_next`), OTP-29.1.1.
    /// The process table is the set; spawn and exit do not maintain a second one.
    pub(crate) fn process_pids(&self) -> Vec<Pid> {
        let Ok(scheduler) = self.scheduler() else {
            return Vec::new();
        };
        let max = arinsal_term::ptab::process_table_layout().max();
        let mut pids = Vec::new();
        let mut index = 0u32;
        loop {
            let (batch, next) = scheduler.pids_in_table_range(index, max, 4096);
            pids.extend(batch);
            if next <= index || next >= max {
                break;
            }
            index = next;
        }
        pids
    }

    /// Whether `pid` is in the process table (`erts_proc_lookup`).
    pub(crate) fn process_alive(&self, pid: Pid) -> bool {
        self.scheduler()
            .is_ok_and(|scheduler| scheduler.lookup(pid))
    }

    /// Status of another process, derived from its scheduling state when asked.
    // Port of erts/emulator/beam/erl_process.c:9304 (erts_process_state2status), OTP-29.1.1:
    // erts reads the state word instead of having each process publish its status.
    pub(crate) fn remote_status(&self, pid: Pid) -> &'static str {
        let state = self
            .scheduler()
            .ok()
            .and_then(|scheduler| {
                scheduler.with_proc_state(pid, |state| state.load(Ordering::Acquire))
            })
            .unwrap_or(0);
        if state & crate::psflg::EXITING != 0 {
            return "exiting";
        }
        if self.suspend_active(pid) {
            return "suspended";
        }
        if state
            & (crate::psflg::ACTIVE | crate::psflg::ACTIVE_SYS | crate::psflg::DIRTY_ACTIVE_SYS)
            != 0
        {
            "runnable"
        } else {
            "waiting"
        }
    }
}
