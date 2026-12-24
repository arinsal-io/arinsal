//! When a scheduler sees to its periodic duties (docs/runtime/scheduler-duties.md).
//!
//! Beyond erts. `erts_schedule` (erts/emulator/beam/erl_process.c) looks at the timers, the
//! balance and migration of run queues, thread progress, auxiliary work, the need of another
//! scheduler and the time of the next I/O poll each time it picks a process. Each of these is
//! due by the reductions executed or by what other threads ask for, not by the number of
//! switches, so here they are seen to once per [`ERTS_SCHED_DUTY_REDUCTIONS`]. A pass that
//! follows a sleep, or one that left work to continue, sees to them at once, and so does each
//! pass while an operation of this scheduler waits for thread progress.

use super::CONTEXT_REDS_SYS;
use std::cell::Cell;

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
    /// The thread progress an operation scheduled here waits for, if one does.
    awaited: Cell<Option<u64>>,
}

impl SchedDuties {
    /// Whether the pass of `erts_schedule` that begins sees to the duties; `reductions` is
    /// `esdp->reductions`.
    #[inline(always)]
    pub(super) fn are_due(&self, reductions: u64) -> bool {
        reductions >= self.next.get()
    }

    /// The next pass sees to them.
    #[inline(always)]
    pub(super) fn set_due(&self) {
        self.next.set(0);
    }

    /// An operation waits for thread progress `later`. Its effect can be observed, unlike that
    /// of a cleanup, so the duties stay due and the progress is reported at every pass until then,
    /// as in erts.
    #[inline]
    pub(super) fn await_progress(&self, later: u64) {
        self.awaited.set(Some(later));
        self.set_due();
    }

    /// The operations that waited can run now if `reached` tells so of their thread progress.
    #[inline(always)]
    pub(super) fn see_progress(&self, reached: impl FnOnce(u64) -> bool) {
        if self.awaited.get().is_some_and(reached) {
            self.awaited.set(None);
        }
    }

    /// They have been seen to at `reductions`. An operation that waits, which may have been
    /// scheduled by the last thing done, keeps them due.
    #[inline(always)]
    pub(super) fn done(&self, reductions: u64) {
        if self.awaited.get().is_none() {
            self.next.set(reductions + ERTS_SCHED_DUTY_REDUCTIONS);
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duties_are_due_by_reductions_and_at_once_when_asked_for() {
        let duties = SchedDuties::default();
        assert!(duties.are_due(0));
        duties.done(100);
        assert!(!duties.are_due(100));
        assert!(!duties.are_due(99 + ERTS_SCHED_DUTY_REDUCTIONS));
        assert!(duties.are_due(100 + ERTS_SCHED_DUTY_REDUCTIONS));
        duties.set_due();
        assert!(duties.are_due(100));
    }

    #[test]
    fn an_operation_waits_until_its_progress_is_reached() {
        let duties = SchedDuties::default();
        duties.done(0);
        duties.see_progress(|_| unreachable!("nothing waits"));
        assert!(!duties.are_due(1));
        duties.await_progress(7);
        duties.see_progress(|later| 6 >= later);
        duties.done(1);
        assert!(duties.are_due(1));
        duties.see_progress(|later| 7 >= later);
        duties.done(1);
        assert!(!duties.are_due(1));
    }

    #[test]
    fn an_operation_scheduled_by_another_one_keeps_the_duties_due() {
        let duties = SchedDuties::default();
        duties.await_progress(7);
        duties.see_progress(|later| 7 >= later);
        // The operation that waited for 7 runs as auxiliary work of this round.
        duties.await_progress(9);
        duties.done(1);
        assert!(duties.are_due(1));
    }

    #[test]
    fn a_round_takes_what_the_switches_before_it_left() {
        let duties = SchedDuties::default();
        for reds in [400, 400, 4000] {
            duties.add_function_calls(reds);
        }
        assert_eq!(duties.take_function_calls(), 4800);
        assert_eq!(duties.take_function_calls(), 0);
        assert_eq!(duties.take_switches(3), 3);
        assert_eq!(duties.take_switches(3), 0);
        assert_eq!(duties.take_switches(10), 7);
    }
}
