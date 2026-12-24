//! Timeout arithmetic of the timer service: the wheel position of a timeout, the time left until
//! a position and the parsing of a timeout term, relative or absolute.
//!
//! Port of erts/emulator/beam/erl_hl_timer.c (get_timeout_pos, get_time_left, parse_timeout_pos),
//! OTP-29.1.1.

use crate::erl_time_sup;
use crate::erl_time_sup::erts_get_monotonic_time;
use arinsal_term::Term;

/// BIF timers shorter than this many milliseconds come from `bif_timer_pre`.
// Port of erts/emulator/beam/erl_hl_timer.c (ERTS_BIF_TIMER_SHORT_TIME), OTP-29.1.1.
pub(super) const BIF_TIMER_SHORT_TIME: i64 = 5000;

/// The wheel position `msec` milliseconds after the monotonic time `now`.
// Port of erts/emulator/beam/erl_hl_timer.c (get_timeout_pos), OTP-29.1.1.
pub(super) fn get_timeout_pos(now: u64, msec: i64) -> u64 {
    if msec <= 0 {
        return now / 1_000_000;
    }
    ((now - 1) / 1_000_000).saturating_add(msec as u64 + 1)
}

/// The milliseconds left until the wheel position `timeout_pos`.
// Port of erts/emulator/beam/erl_hl_timer.c (get_time_left), OTP-29.1.1.
pub(super) fn get_time_left(esdp: Option<&crate::ErtsSchedulerData>, timeout_pos: u64) -> i64 {
    let now = erl_time_sup::erts_get_monotonic_time_opt(esdp) as u64;
    let now = (now - 1) / 1_000_000 + 1;
    timeout_pos.saturating_sub(now) as i64
}

/// The out parameters of `parse_timeout_pos`.
pub(crate) struct ParsedTimeout {
    /// `*conv_arg`: the milliseconds the term holds.
    pub(crate) conv_arg: i64,
    /// `*tposp`.
    pub(crate) timeout_pos: u64,
    /// `*stimep`.
    pub(crate) short_time: bool,
    /// `*msp`: for an absolute time, negative once the time has passed.
    pub(crate) msec: i64,
}

/// Reads the timeout term `arg`, relative to now or absolute (`abs`). `None` is every nonzero
/// result of erts (no caller there tells 1 from -1).
// Port of erts/emulator/beam/erl_hl_timer.c (parse_timeout_pos), OTP-29.1.1.
#[inline]
pub(crate) fn parse_timeout_pos(
    esdp: &crate::ErtsSchedulerData,
    arg: Term,
    abs: bool,
) -> Option<ParsedTimeout> {
    const BEGIN: i64 = erl_time_sup::ERTS_MONOTONIC_BEGIN / 1_000_000;
    const END: i64 = erl_time_sup::ERTS_MONOTONIC_END / 1_000_000;
    let conv_arg = arinsal_arith::big::to_i64(arg)?;
    let now = erts_get_monotonic_time(esdp);
    let (pos, msec, short_time) = if abs {
        // external to internal
        let t = conv_arg.checked_sub(erl_time_sup::ERTS_MONOTONIC_OFFSET_MSEC)?;
        if !(BEGIN..=END).contains(&t) {
            return None;
        }
        let msec = t - (now / 1_000_000) as i64;
        (t, msec, msec < BIF_TIMER_SHORT_TIME)
    } else {
        if conv_arg < 0 {
            return None;
        }
        let ticks = conv_arg.checked_add(((now - 1) / 1_000_000) as i64 + 1)?;
        if !(BEGIN..=END).contains(&ticks) {
            return None;
        }
        (ticks, conv_arg, conv_arg < BIF_TIMER_SHORT_TIME)
    };
    Some(ParsedTimeout {
        conv_arg,
        timeout_pos: pos as u64,
        short_time,
        msec,
    })
}
