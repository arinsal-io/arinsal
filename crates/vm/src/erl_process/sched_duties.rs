//! When a scheduler sees to its periodic duties (docs/runtime/scheduler-duties.md).
//!
//! Beyond erts. `erts_schedule` (erts/emulator/beam/erl_process.c) looks at the timers, the
//! balance and migration of run queues, thread progress, auxiliary work, the need of another
//! scheduler and the time of the next I/O poll each time it picks a process. Each of these is
//! due by the reductions executed or by what other threads ask for, not by the number of
//! switches, so here they are seen to once per [`ERTS_SCHED_DUTY_REDUCTIONS`]. A pass that
//! follows a sleep, or one that left work to continue, sees to them at once.

use super::{CONTEXT_REDS_SYS, ErtsSchedulerData};
use std::cell::Cell;
use std::sync::atomic::Ordering;

/// System reductions (at least `CONTEXT_REDS_SYS / 10` per switch) between two rounds of
/// duties: five of the shortest runs, or any longer run.
const ERTS_SCHED_DUTY_REDUCTIONS: u64 = CONTEXT_REDS_SYS as u64 / 2;

/// The scheduler's own account of its duties.
#[derive(Default)]
pub(crate) struct SchedDuties {
    /// `esdp->reductions` from which the next round is due.
    next: Cell<u64>,
    /// Reductions not yet added to `function_calls`.
    function_calls: Cell<u32>,
    /// `rq->procs.context_switches` at the last round.
    switches: Cell<u64>,
}

impl SchedDuties {
    /// Whether the pass of `erts_schedule` that begins sees to the duties.
    #[inline(always)]
    pub(super) fn are_due(&self, esdp: &ErtsSchedulerData) -> bool {
        esdp.reductions.load(Ordering::Relaxed) >= self.next.get()
    }

    /// The next pass sees to them.
    #[inline(always)]
    pub(super) fn set_due(&self) {
        self.next.set(0);
    }

    /// They have been seen to, up to now.
    #[inline(always)]
    pub(super) fn done(&self, esdp: &ErtsSchedulerData) {
        let now = esdp.reductions.load(Ordering::Relaxed);
        self.next.set(now + ERTS_SCHED_DUTY_REDUCTIONS);
    }

    /// `function_calls += reds`, kept here until the next round.
    #[inline(always)]
    pub(super) fn add_function_calls(&self, reds: u32) {
        self.function_calls
            .set(self.function_calls.get().wrapping_add(reds));
    }

    /// What [`Self::add_function_calls`] collected.
    #[inline(always)]
    pub(super) fn take_function_calls(&self) -> u32 {
        self.function_calls.take()
    }

    /// Switches since the last round, for the own run queue's count of them.
    #[inline(always)]
    pub(super) fn take_switches(&self, context_switches: u64) -> u32 {
        context_switches.wrapping_sub(self.switches.replace(context_switches)) as u32
    }
}
