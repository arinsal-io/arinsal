//! The timer of a port, `common.timer` of the port: set, cancel, read and the expiry that takes
//! the timer word and schedules the timeout task.
//!
//! Port of erts/emulator/beam/erl_hl_timer.c (erts_set_port_timer, erts_cancel_port_timer,
//! erts_read_port_timer, port_timeout_common), OTP-29.1.1.

use super::cancel::continue_cancel_ptimer;
use super::create::{ErtsCreateTimerFunc, ErtsTmrType, create_hl_timer, create_tw_timer};
use super::raw::TimerPtr;
use super::timeout_pos::{get_time_left, get_timeout_pos};
use super::{PTMR_NONE, PTMR_TIMEDOUT};
use crate::drv::Port;
use crate::erl_time_sup::erts_get_monotonic_time;
use crate::twheel::TIMER_WHEEL_MSEC;
use std::sync::atomic::Ordering;

/// Sets `prt->common.timer` on the calling scheduler, replacing a set timer. A zero timeout
/// creates no timer: the timeout task is scheduled at once.
// Port of erts/emulator/beam/erl_hl_timer.c (erts_set_port_timer), OTP-29.1.1.
// `check_canceled_queue` is empty there (`ERTS_TMR_CHECK_CANCEL_ON_CREATE` is 0).
pub(crate) fn erts_set_port_timer(c_prt: Port, tmo: i64) {
    if c_prt.f_common().timer.load(Ordering::Relaxed) != PTMR_NONE {
        erts_cancel_port_timer(c_prt);
    }
    if tmo == 0 {
        c_prt
            .f_common()
            .timer
            .store(PTMR_TIMEDOUT, Ordering::Release);
        c_prt.schedule_timeout();
        return;
    }
    let tmr = crate::erts_get_scheduler_data(|esdp| {
        let timeout_pos = get_timeout_pos(erts_get_monotonic_time(esdp), tmo);
        let create_timer: ErtsCreateTimerFunc = if tmo < TIMER_WHEEL_MSEC {
            create_tw_timer
        } else {
            create_hl_timer
        };
        create_timer(
            esdp,
            timeout_pos,
            false,
            ErtsTmrType::Port(&c_prt),
            c_prt.id(),
        )
    })
    .expect("a port timer is set by the scheduler executing the port");
    c_prt
        .f_common()
        .timer
        .store(tmr.to_word(), Ordering::Release);
}

/// Cancels the port's timer; an expired one whose timeout task is still queued has the task
/// aborted.
// Port of erts/emulator/beam/erl_hl_timer.c (erts_cancel_port_timer), OTP-29.1.1.
pub(crate) fn erts_cancel_port_timer(c_prt: Port) {
    let tval = c_prt.f_common().timer.swap(PTMR_NONE, Ordering::Acquire);
    if tval == PTMR_NONE {
        return;
    }
    if tval == PTMR_TIMEDOUT {
        // The expiry won the timer word and is publishing the timeout task.
        while !c_prt.f_timeout_task().is_scheduled() {
            std::thread::yield_now();
        }
        c_prt.abort_task(c_prt.f_timeout_task());
        c_prt.f_common().timer.store(PTMR_NONE, Ordering::Relaxed);
        return;
    }
    crate::erts_get_scheduler_data(|esdp| continue_cancel_ptimer(esdp, tval))
        .expect("a port timer is canceled on a scheduler thread");
}

/// The milliseconds left on the port's timer, 0 once it expired, -1 without one. The caller
/// holds the port lock on a scheduler thread, whose thread progress keeps the timer alive.
// Port of erts/emulator/beam/erl_hl_timer.c (erts_read_port_timer), OTP-29.1.1.
pub(crate) fn erts_read_port_timer(c_prt: Port) -> i64 {
    debug_assert_eq!(
        crate::erts_get_scheduler_data(|esdp| !esdp.sched_type.is_dirty()),
        Some(true)
    );
    let itmr = c_prt.f_common().timer.load(Ordering::Acquire);
    if itmr == PTMR_NONE {
        return -1;
    }
    if itmr == PTMR_TIMEDOUT {
        return 0;
    }
    get_time_left(None, TimerPtr::from_word(itmr).read_timeout())
}

/// The expiry of `tmr` takes `port->common.timer` if it still names `tmr`.
// Port of erts/emulator/beam/erl_hl_timer.c (port_timeout_common), OTP-29.1.1.
pub(super) fn port_timeout_common(port: Port, tmr: u64) -> bool {
    if port
        .f_common()
        .timer
        .compare_exchange(tmr, PTMR_TIMEDOUT, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return false;
    }
    port.schedule_timeout();
    true
}
