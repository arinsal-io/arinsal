//! Canceled timers: a timer swapped out of its owner's `common.timer` or won by a cancel is
//! cleaned up by the scheduler whose wheel holds it, directly or through the canceled-timer queue
//! of that scheduler.
//!
//! Port of erts/emulator/beam/erl_hl_timer.c (continue_cancel_ptimer, queue_canceled_timer,
//! erts_handle_canceled_timers, ERTS_TMR_CANCELED_TIMER_LIMIT), OTP-29.1.1.

use super::raw::{self, TimerPtr, cq_enqueue, handle_canceled_queue};
use crate::erl_process::erts_notify_canceled_timer;

// Port of erts/emulator/beam/erl_hl_timer.c (ERTS_TMR_CANCELED_TIMER_LIMIT), OTP-29.1.1.
const ERTS_TMR_CANCELED_TIMER_LIMIT: usize = 100;

/// The owner swapped its timer `tmr` out of `common.timer`; its reference goes with the timer
/// to the scheduler in `roflgs & ERTS_TMR_ROFLG_SID_MASK`: that scheduler cleans it up at
/// once, any other thread queues it on the owner's canceled-timer queue.
// Port of erts/emulator/beam/erl_hl_timer.c (continue_cancel_ptimer), OTP-29.1.1.
pub(super) fn continue_cancel_ptimer(esdp: &crate::ErtsSchedulerData, tmr: u64) {
    let timer = TimerPtr::from_word(tmr);
    if timer.is_paused() {
        timer.paused_proc_timer_dec_refc();
        return;
    }
    let sid = timer.sid();
    if esdp.no == sid {
        let service = esdp
            .timer_service()
            .expect("the current scheduler owns a timer service");
        service.cleanup_canceled(esdp, timer);
    } else {
        queue_canceled_timer(esdp, sid, timer);
    }
}

/// Links the owning scheduler's canceled-timer queue to `tmr`.
// Port of erts/emulator/beam/erl_hl_timer.c (queue_canceled_timer), OTP-29.1.1.
pub(super) fn queue_canceled_timer(
    esdp: &crate::ErtsSchedulerData,
    rsched_id: usize,
    tmr: TimerPtr,
) {
    let cq = &crate::sched_data_key::erts_scheduler_ix(rsched_id - 1)
        .timer_service()
        .expect("canceled timers are owned by a normal scheduler")
        .canceled_queue;
    // A dirty scheduler has `esdp->no == 0`.
    if cq_enqueue(cq, tmr, rsched_id as isize - esdp.no() as isize) {
        erts_notify_canceled_timer(esdp, rsched_id);
    }
}

// Port of erts/emulator/beam/erl_hl_timer.c (erts_handle_canceled_timers), OTP-29.1.1.
pub(crate) fn erts_handle_canceled_timers(
    esdp: &crate::ErtsSchedulerData,
    tpd: &crate::thr_progress::ErtsThrPrgrData,
) -> raw::CanceledQueueWork {
    let srv = esdp
        .timer_service()
        .expect("normal scheduler canceled-timer work has a timer service");
    handle_canceled_queue(
        &srv.canceled_queue,
        srv,
        tpd,
        true,
        ERTS_TMR_CANCELED_TIMER_LIMIT,
        |tmr| srv.cleanup_canceled(esdp, tmr),
    )
}
