//! The busy wait of the scheduler that polls for I/O (docs/runtime/polling-scheduler.md).
//!
//! Beyond erts. One waiting scheduler at a time takes the scheduler pollset (erl_process.c
//! prepare_for_sys_schedule) and blocks in it at once (scheduler_wait: sched_spin_wait(ssi, 0)),
//! so that it sees I/O without delay, while the others spin before they sleep. When it is one of
//! two schedulers whose processes exchange messages, each of its waits is six system calls, some
//! with a sleep, for an answer that is less than a microsecond away. Such a scheduler first looks
//! at the pollset without blocking, as erts looks at it at each wait of its holder, and then
//! spins for a few microseconds, with another look wherever the spin yields.

use super::{
    ERTS_POLL_NO_TIMEOUT, ErtsSchedulerData, balance, erts_check_io, scheduler_time, ssi,
    thr_progress,
};
use std::cell::Cell;
use std::sync::atomic::Ordering;

/// Blocking polls in a row that another scheduler ended soon, after which the next one is spun
/// for. A scheduler that waits for I/O and for messages by turns does not get there.
const QUICK_WAKES: u8 = 4;

/// "Soon", in nanoseconds, the sleep and the wake-up included. The wake-up alone takes 0.8 to
/// 1.9 us on x86-64 (medians), so the limit is above that, and below a wait for loopback TCP
/// (5.2 us), for which a sleep costs less CPU time than a spin.
const QUICK_WAKE_NS: u64 = 4_000;

/// How a spin ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Spun {
    /// The scheduler was woken for a process.
    Answered,
    /// It was woken for something else: a port, auxiliary work, thread progress.
    Woken,
    /// A look at the pollset found I/O.
    Io,
    /// The answer took too long.
    Expired,
}

/// The scheduler's own account of how its waits in the pollset ended.
#[derive(Default)]
pub(crate) struct PollWakes {
    quick: Cell<u8>,
}

impl PollWakes {
    /// Whether the next wait will probably end within a spin.
    #[inline]
    pub(super) fn spin_first(&self) -> bool {
        self.quick.get() >= QUICK_WAKES
    }

    /// A blocking poll has ended after `waited` nanoseconds; `exchange`: because another thread
    /// made a process runnable here, not because of I/O.
    #[inline]
    fn poll_ended(&self, exchange: bool, waited: u64) {
        self.quick.set(if exchange && waited < QUICK_WAKE_NS {
            self.quick.get().saturating_add(1)
        } else {
            0
        });
    }

    /// A wait that was spun for. If the spin was of no use, or what it waited for was I/O: block
    /// at once until the pattern shows again.
    #[inline]
    fn spun(&self, how: Spun) {
        if how != Spun::Answered {
            self.quick.set(0);
        }
    }
}

/// Whether the scheduler, which was waiting, has been woken, and not for a port: that is I/O as
/// well, seen by a poll thread or by the scheduler that polled before.
fn woken_for_a_process(esdp: &ErtsSchedulerData) -> bool {
    // Whoever wakes a scheduler has marked its queue before.
    let flgs = esdp.ssi.flags.load(Ordering::Acquire);
    for_a_process(flgs, esdp.runq().flags.load(Ordering::Relaxed))
}

fn for_a_process(ssi_flags: u32, runq_flags: u32) -> bool {
    ssi_flags & ssi::ERTS_SSI_FLG_WAITING == 0 && runq_flags & balance::PORT_BIT == 0
}

/// The blocking poll of the scheduler that began at `from` has ended at `now`; `had_io`: with
/// events from the pollset.
#[inline]
pub(super) fn poll_ended(esdp: &ErtsSchedulerData, had_io: bool, from: u64, now: u64) {
    let (exchange, waited) = how_ended(had_io, woken_for_a_process(esdp), from, now);
    esdp.poll_wakes.poll_ended(exchange, waited);
}

/// Whether a blocking poll was ended by a process and not by I/O, which the scheduler's own poll
/// finds as well as a poll thread, and how long it lasted.
fn how_ended(had_io: bool, for_a_process: bool, from: u64, now: u64) -> (bool, u64) {
    (!had_io && for_a_process, now.saturating_sub(from))
}

/// What a spin does to the world, so that the tests can stand in for it.
trait Waiting {
    /// A look at the pollset without blocking: whether there was I/O.
    fn look(&mut self) -> bool;
    /// `sched_spin_wait` for so many rounds, the last of a hundred a yield: how the wait ended,
    /// if it did.
    fn rounds(&mut self, rounds: u32) -> Option<Spun>;
    /// Nanoseconds since the wait began.
    fn waited(&mut self) -> u64;
}

/// Spin for `spincount` rounds at most and no longer than [`QUICK_WAKE_NS`]. The pollset is
/// looked at before the first round, so no wait of its holder passes without a look at the
/// sockets, and after each yield. The clock is read at the yields only: a yield that lost the
/// core ends the spin, unless the answer came meanwhile.
fn spin(on: &mut impl Waiting, mut spincount: u32) -> Spun {
    loop {
        if on.look() {
            return Spun::Io;
        }
        let rounds = spincount.min(ssi::ERTS_SCHED_SPIN_UNTIL_YIELD as u32);
        if let Some(how) = on.rounds(rounds) {
            return how;
        }
        spincount -= rounds;
        if spincount == 0 || on.waited() >= QUICK_WAKE_NS {
            return Spun::Expired;
        }
    }
}

/// The scheduler that holds the pollset and began to wait at `from`.
struct Holder<'a> {
    esdp: &'a ErtsSchedulerData,
    from: u64,
    /// The flags as the last rounds left them.
    flgs: u32,
}

impl Waiting for Holder<'_> {
    #[inline]
    fn look(&mut self) -> bool {
        let psi = self.esdp.ssi.poll_thread().expect("scheduler poll thread");
        erts_check_io(psi, ERTS_POLL_NO_TIMEOUT, false)
    }

    #[inline]
    fn rounds(&mut self, rounds: u32) -> Option<Spun> {
        let tpd = &self.esdp.thr_progress_data;
        // Thread progress does not wait for a scheduler that spins, but it does for one that
        // polls.
        thr_progress::erts_thr_progress_prepare_wait(tpd);
        self.flgs = ssi::sched_spin_wait(self.esdp.ssi, rounds);
        // Before the flags of the queue are read: whoever woke this scheduler still writes them.
        thr_progress::erts_thr_progress_finalize_wait(tpd);
        if self.flgs & ssi::ERTS_SSI_FLG_SLEEPING != 0 {
            None
        } else if woken_for_a_process(self.esdp) {
            Some(Spun::Answered)
        } else {
            Some(Spun::Woken)
        }
    }

    #[inline]
    fn waited(&mut self) -> u64 {
        scheduler_time(self.esdp, true).saturating_sub(self.from)
    }
}

/// `sched_spin_wait` for the scheduler that holds the pollset and began to wait at `from`.
///
/// Returns the flags and whether a look found I/O. Then the wait in the pollset is over, as when
/// the blocking erts_check_io of scheduler_wait returns: the descriptors of this pollset stay
/// ready until their port tasks have run, and it is not looked at before that
/// (erts_port_task_have_outstanding_io_tasks in prepare_for_sys_schedule).
pub(super) fn sched_spin_wait_polling(
    esdp: &ErtsSchedulerData,
    spincount: u32,
    from: u64,
) -> (u32, bool) {
    let mut holder = Holder {
        esdp,
        from,
        flgs: ssi::ERTS_SSI_FLG_SLEEPING | ssi::ERTS_SSI_FLG_WAITING,
    };
    let how = spin(&mut holder, spincount);
    esdp.poll_wakes.spun(how);
    (holder.flgs, how == Spun::Io)
}

#[cfg(test)]
mod tests;
