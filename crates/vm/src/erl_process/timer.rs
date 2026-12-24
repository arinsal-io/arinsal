//! The scheduler's timer service on top of its timer wheel.
//!
//! Port of erts/emulator/beam/erl_hl_timer.c (the timer service: `ErtsHLTimerService` with its
//! wheel timers, the time tree of timers too far ahead for the wheel and the service timer that
//! fires the earliest of them; process, port, callback and BIF timers: creation, cancel, expiry,
//! pause and resume), OTP-29.1.1. The wheel itself is [`crate::twheel`] (time.c), the BIFs and
//! their answers are in [`crate::natives::erl_hl_timer`].
//!
//! The modules: `time_tree` (the tree of far timers), `service` (the per-scheduler service),
//! `create`, `expiry` and `cancel` (the life of a timer), `proc_timer`, `port_timer`,
//! `callback_timer`, `bif_timer` and `paused_bif_timer` (the kinds of timer), `timeout_pos` (the
//! arithmetic of timeouts).

mod bif_timer;
mod callback_timer;
mod cancel;
mod cq;
mod create;
mod expiry;
mod paused_bif_timer;
mod port_timer;
mod proc_timer;
mod raw;
mod service;
#[cfg(test)]
mod tests;
mod time_tree;
mod timeout_pos;

use crate::erl_time_sup::erts_get_monotonic_time;
pub(crate) use bif_timer::{access_btm, erts_print_bif_timer_info, setup_bif_timer};
use bif_timer::{erts_cancel_bif_timers, init_btm_message};
pub use callback_timer::TimerCallback;
pub(crate) use callback_timer::erts_start_timer_callback;
use callback_timer::scheduled_start_callback_timer;
pub(crate) use cancel::erts_handle_canceled_timers;
use expiry::hlt_service_timeout;
use paused_bif_timer::{PausedBifTimer, erts_destroy_paused_bif_timers};
pub(crate) use paused_bif_timer::{erts_pause_bif_timers, erts_resume_paused_bif_timers};
pub(crate) use port_timer::{erts_cancel_port_timer, erts_read_port_timer, erts_set_port_timer};
pub use raw::BifTimerYieldState;
pub(crate) use raw::UnreadDeadlines;
pub(crate) use raw::{BifTimerTree, PausedBifTimersPtr};
pub(crate) use service::{
    TimerReceiverId, TimerService, erts_create_timer_service, erts_debug_callback_timer_foreach,
};
use timeout_pos::get_timeout_pos;
pub(crate) use timeout_pos::parse_timeout_pos;

/// `ERTS_PTMR_NONE`: `common.timer` of a process or port without a timer.
// Port of erts/emulator/beam/erl_hl_timer.h (ERTS_PTMR_NONE, ERTS_PTMR_TIMEDOUT), OTP-29.1.1.
pub(crate) const PTMR_NONE: u64 = 0;
/// `ERTS_PTMR_TIMEDOUT`: the timer fired; its owner has not taken the timeout yet.
pub(crate) const PTMR_TIMEDOUT: u64 = 1;
/// Beyond erts: tag of a receive timer left linked in its wheel after its receive ended
/// (`erts_park_proc_timer`).
pub(crate) const PTMR_PARKED: u64 = 2;
/// Beyond erts: tag of a receive timer whose wheel position has come up, while the scheduler of
/// the wheel decides between the timeout and a later deadline (`tw_proc_timeout`).
const PTMR_FIRING: u64 = 4;
/// The bits of `common.timer` that are not of the timer's address.
const PTMR_TAGS: u64 = PTMR_PARKED | PTMR_FIRING;

/// Creates the timer pools; run once, after `erts_thr_progress_init`.
// Port of erts/emulator/beam/erl_hl_timer.c (erts_hl_timer_init), OTP-29.1.1.
pub(crate) fn erts_hl_timer_init(schedulers: usize) {
    raw::init_tw_timer_alloc(schedulers);
    raw::init_bif_timer_pre_alloc(schedulers);
}
