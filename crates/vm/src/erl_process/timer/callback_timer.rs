//! Callback timers: a function run with its argument on a scheduler thread once a timeout has
//! passed, started from any thread.
//!
//! Port of erts/emulator/beam/erl_hl_timer.c (erts_start_timer_callback, start_callback_timer,
//! ErtsStartCallbackTimerRequest, scheduled_start_callback_timer), OTP-29.1.1.

use super::create::{ErtsCreateTimerFunc, ErtsTmrType, create_hl_timer, create_tw_timer};
use super::raw;
use super::timeout_pos::get_timeout_pos;
use crate::erl_time_sup;
use crate::twheel::TIMER_WHEEL_MSEC;
use arinsal_term::Term;
use std::ffi::c_void;

/// `void (*callback)(void *)` of `erts_start_timer_callback`: called with its `void *arg` on
/// the scheduler thread whose wheel the timer expires on.
// Port of erts/emulator/beam/erl_hl_timer.h (erts_start_timer_callback), OTP-29.1.1.
pub type TimerCallback = fn(*mut c_void);

/// A callback timer on `esdp->timer_wheel` of the calling scheduler.
// Port of erts/emulator/beam/erl_hl_timer.c (start_callback_timer), OTP-29.1.1.
fn start_callback_timer(
    esdp: &crate::ErtsSchedulerData,
    twt: bool,
    timeout_pos: u64,
    callback: TimerCallback,
    arg: *mut c_void,
) {
    let create_timer: ErtsCreateTimerFunc = if twt {
        create_tw_timer
    } else {
        create_hl_timer
    };
    create_timer(
        esdp,
        timeout_pos,
        false,
        ErtsTmrType::Callback(callback, arg),
        Term::NIL,
    );
}

/// `callback(arg)` runs on a scheduler thread once `tmo` milliseconds have passed. A normal
/// scheduler creates the timer on its own wheel, every other thread asks scheduler 1 to. No
/// handle is returned, and a zero timeout is a timer too: it runs from the next bump.
// Port of erts/emulator/beam/erl_hl_timer.c (erts_start_timer_callback,
// ErtsStartCallbackTimerRequest, scheduled_start_callback_timer), OTP-29.1.1.
pub(crate) fn erts_start_timer_callback(tmo: u64, callback: TimerCallback, arg: *mut c_void) {
    let now = erl_time_sup::erts_get_monotonic_time_opt(None) as u64;
    let timeout_pos = get_timeout_pos(now, tmo as i64);
    let twt = tmo < TIMER_WHEEL_MSEC as u64;
    let started = crate::erts_get_scheduler_data(|esdp| {
        let normal = !esdp.sched_type.is_dirty();
        if normal {
            start_callback_timer(esdp, twt, timeout_pos, callback, arg);
        }
        normal
    });
    if started != Some(true) {
        raw::schedule_start_callback_timer(raw::ErtsStartCallbackTimerRequest {
            twt,
            timeout_pos,
            callback,
            arg,
        });
    }
}

/// The misc aux work of an `ErtsStartCallbackTimerRequest` on scheduler 1.
// Port of erts/emulator/beam/erl_hl_timer.c (scheduled_start_callback_timer), OTP-29.1.1.
pub(super) fn scheduled_start_callback_timer(sctr: raw::ErtsStartCallbackTimerRequest) {
    crate::erts_get_scheduler_data(|esdp| {
        start_callback_timer(esdp, sctr.twt, sctr.timeout_pos, sctr.callback, sctr.arg);
    })
    .expect("a callback timer request runs on scheduler 1");
}
