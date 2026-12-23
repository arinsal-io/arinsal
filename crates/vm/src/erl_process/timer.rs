//! The scheduler's timer service on top of its timer wheel.
//!
//! Port of erts/emulator/beam/erl_hl_timer.c (the timer service: `ErtsHLTimerService` with its
//! wheel timers, the time tree of timers too far ahead for the wheel and the service timer that
//! fires the earliest of them; process, port, callback and BIF timers: creation, cancel, expiry,
//! pause and resume), OTP-29.1.1. The wheel itself is [`crate::twheel`] (time.c), the BIFs and
//! their answers are in [`crate::natives::erl_hl_timer`].

mod cq;
mod raw;

use std::ffi::c_void;
use std::{cell::Cell, pin::Pin, sync::atomic::Ordering};

#[cfg(test)]
use crate::twheel::TimerWheel;
use crate::twheel::{TIMER_WHEEL_MSEC, TWheelTimer};

pub(crate) use cq::CanceledTimerQueue;

use crate::drv::Port;
use crate::erl_time_sup;
use crate::erl_time_sup::erts_get_monotonic_time;
use arinsal_term::message::{MessageData, NodeFragment};
use arinsal_term::{Term, atoms};
pub(crate) use raw::BifTimerYieldCursor;
pub use raw::BifTimerYieldState;
pub(crate) use raw::UnreadDeadlines;
pub(crate) use raw::{BifTimerTree, PausedBifTimers, PausedBifTimersPtr, TimerPtr};
use raw::{
    BtmTreeRoot, ERTS_TMR_ROFLG_BIF_TMR, ERTS_TMR_ROFLG_CALLBACK, ERTS_TMR_ROFLG_HLT,
    ERTS_TMR_ROFLG_PORT, ERTS_TMR_ROFLG_PROC, ERTS_TMR_ROFLG_REG_NAME,
};
use raw::{cq_enqueue, handle_canceled_queue};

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

/// `void (*callback)(void *)` of `erts_start_timer_callback`: called with its `void *arg` on
/// the scheduler thread whose wheel the timer expires on.
// Port of erts/emulator/beam/erl_hl_timer.h (erts_start_timer_callback), OTP-29.1.1.
pub type TimerCallback = fn(*mut c_void);

const TREE_FLAGS: usize = raw::TIME_RBT_FLAGS;
const RED: usize = raw::TIME_RBT_RED;
const SAME_TIME: usize = raw::TIME_RBT_SAME_TIME;
const NOT_IN_TABLE: usize = raw::TIME_RBT_NOT_IN_TABLE;
const TIMEOUT_YIELD_LIMIT: usize = 100;
const BTM_CANCEL_REDS: isize = 80;
// Port of erts/emulator/beam/erl_hl_timer.c (ERTS_TMR_CANCELED_TIMER_LIMIT), OTP-29.1.1.
const ERTS_TMR_CANCELED_TIMER_LIMIT: usize = 100;
/// BIF timers shorter than this many milliseconds come from `bif_timer_pre`.
// Port of erts/emulator/beam/erl_hl_timer.c (ERTS_BIF_TIMER_SHORT_TIME), OTP-29.1.1.
pub(crate) const BIF_TIMER_SHORT_TIME: i64 = 5000;

/// `head.receiver` of a BIF timer as the debug walk names it.
pub(crate) enum TimerReceiverId {
    Process(Term),
    Name(arinsal_term::Atom),
}

/// The wheel position `msec` milliseconds after the monotonic time `now`.
// Port of erts/emulator/beam/erl_hl_timer.c (get_timeout_pos), OTP-29.1.1.
pub(crate) fn get_timeout_pos(now: u64, msec: i64) -> u64 {
    if msec <= 0 {
        return now / 1_000_000;
    }
    ((now - 1) / 1_000_000).saturating_add(msec as u64 + 1)
}

/// The milliseconds left until the wheel position `timeout_pos`.
// Port of erts/emulator/beam/erl_hl_timer.c (get_time_left), OTP-29.1.1.
fn get_time_left(esdp: Option<&crate::ErtsSchedulerData>, timeout_pos: u64) -> i64 {
    let now = erl_time_sup::erts_get_monotonic_time_opt(esdp) as u64;
    let now = (now - 1) / 1_000_000 + 1;
    timeout_pos.saturating_sub(now) as i64
}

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
fn scheduled_start_callback_timer(sctr: raw::ErtsStartCallbackTimerRequest) {
    crate::erts_get_scheduler_data(|esdp| {
        start_callback_timer(esdp, sctr.twt, sctr.timeout_pos, sctr.callback, sctr.arg);
    })
    .expect("a callback timer request runs on scheduler 1");
}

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
fn port_timeout_common(port: Port, tmr: u64) -> bool {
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

/// The owner swapped its timer `tmr` out of `common.timer`; its reference goes with the timer
/// to the scheduler in `roflgs & ERTS_TMR_ROFLG_SID_MASK`: that scheduler cleans it up at
/// once, any other thread queues it on the owner's canceled-timer queue.
// Port of erts/emulator/beam/erl_hl_timer.c (continue_cancel_ptimer), OTP-29.1.1.
fn continue_cancel_ptimer(esdp: &crate::ErtsSchedulerData, tmr: u64) {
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

/// Creates the timer pools; run once, after `erts_thr_progress_init`.
// Port of erts/emulator/beam/erl_hl_timer.c (erts_hl_timer_init), OTP-29.1.1.
pub(crate) fn erts_hl_timer_init(schedulers: usize) {
    raw::init_tw_timer_alloc(schedulers);
    raw::init_bif_timer_pre_alloc(schedulers);
}

impl crate::Process {
    // Port of erts/emulator/beam/erl_hl_timer.c:1029 (create_paused_proc_timer), OTP-29.1.1.
    fn create_paused_proc_timer(&self) -> Option<TimerPtr> {
        let itmr = self.receive_timer().load(Ordering::Relaxed);
        if itmr == 0 || itmr == PTMR_TIMEDOUT {
            return None;
        }
        let tmr = TimerPtr::from_word(itmr & !PTMR_TAGS);
        if tmr.is_paused() {
            // The process timer was already paused, reuse the paused timer.
            tmr.paused_proc_inc();
            return None;
        }
        // Thread progress keeps the allocation live even if the timer fires on its owner's
        // scheduler before CANCEL_TIMER takes the word.
        let time_left = match tmr.unread_tmo() {
            Some(tmo) => u64::from(tmo),
            None => crate::erts_get_scheduler_data(|esdp| time_left_for_timer_in_msec(tmr, esdp))
                .expect("the receiver pauses its timer on a scheduler thread"),
        };
        Some(tmr.create_paused_proc(time_left))
    }
}

impl crate::CP<'_> {
    /// One more active suspend holds the receive timer: the first one replaces a set timer in
    /// `c_p->common.timer` with a paused copy that keeps the time it had left, and cancels it;
    /// a nested one counts on the paused copy. A timer that already fired stays fired.
    // Port of erts/emulator/beam/erl_hl_timer.c:2849 (erts_pause_proc_timer), OTP-29.1.1.
    pub(crate) fn erts_pause_proc_timer(&mut self) {
        #[cfg(debug_assertions)]
        assert!(
            self.process()
                .lc_owns(crate::process_lock::ERTS_PROC_LOCK_MAIN)
        );
        if self.process().receive_timer().load(Ordering::Relaxed) & PTMR_PARKED != 0 {
            self.erts_cancel_proc_timer();
            return;
        }
        let Some(pptmr) = self.process().create_paused_proc_timer() else {
            return;
        };
        self.cancel_receive_timer();
        self.process()
            .receive_timer()
            .store(pptmr.to_word(), Ordering::Relaxed);
    }

    /// The last resume of the suspends that paused the receive timer sets it again with the
    /// time it had left.
    // Port of erts/emulator/beam/erl_hl_timer.c:2919 (erts_resume_paused_proc_timer), OTP-29.1.1.
    pub(crate) fn erts_resume_paused_proc_timer(&mut self) {
        #[cfg(debug_assertions)]
        assert!(
            self.process()
                .lc_owns(crate::process_lock::ERTS_PROC_LOCK_MAIN)
        );
        let timer = self.process().receive_timer().load(Ordering::Relaxed);
        if timer == 0 || timer == PTMR_TIMEDOUT {
            return;
        }
        let pptmr = TimerPtr::from_word(timer);
        debug_assert!(pptmr.is_paused());
        let Some(tmo) = pptmr.paused_proc_dec() else {
            return;
        };
        self.process().receive_timer().store(0, Ordering::Relaxed);
        self.erts_set_proc_timer_uword(tmo);
        pptmr.paused_proc_timer_dec_refc();
    }

    /// Sets the running process's receive timer, or `F_TIMO` for a zero timeout. Its callers
    /// call it only outside the sleep queue (`F_INSLPQUEUE` clear), where the timer word is
    /// `ERTS_PTMR_NONE`.
    // Port of erts/emulator/beam/erl_hl_timer.c (set_proc_timer_common), OTP-29.1.1.
    // `check_canceled_queue` is empty there (`ERTS_TMR_CHECK_CANCEL_ON_CREATE` is 0).
    fn set_proc_timer_common(
        &mut self,
        esdp: &crate::ErtsSchedulerData,
        tmo: i64,
        timeout_pos: u64,
        short_time: bool,
    ) {
        use arinsal_term::pflags::{F_INSLPQUEUE, F_TIMO};
        if tmo == 0 {
            self.heap_mut().abi.flags |= F_TIMO;
        } else {
            // Beyond erts: a parked timer that `rearm_parked_proc_timer` could not use.
            let word = self.process().receive_timer().load(Ordering::Relaxed);
            if word & PTMR_PARKED != 0 {
                self.unpark_proc_timer(esdp, word);
            }
            self.heap_mut().abi.flags |= F_INSLPQUEUE;
            self.heap_mut().abi.flags &= !F_TIMO;
            let create_timer: ErtsCreateTimerFunc = if tmo < TIMER_WHEEL_MSEC {
                create_tw_timer
            } else {
                create_hl_timer
            };
            let c_p = self.proc_ptr();
            let tmr = create_timer(
                esdp,
                timeout_pos,
                short_time,
                ErtsTmrType::Proc(c_p.ptr()),
                Term::from(c_p.pid()),
            );
            if !tmr.hlt() {
                tmr.set_tw_deadline(timeout_pos, tmo as u32);
            }
            self.process()
                .receive_timer()
                .store(tmr.to_word(), Ordering::Release);
        }
    }

    /// Beyond erts: re-arms the wheel timer that the last receive left parked for the timeout
    /// `etmo` of this one, when its deadline cannot be before the timer's wheel position: it is
    /// not shorter than the timeout that led there. The timer fires early then and is re-inserted
    /// (`tw_proc_timeout`). The clock is not read here (`UnreadDeadlines`). The scheduler of the
    /// wheel leaves a parked timer as it is or frees it; it stays allocated until this thread
    /// makes progress.
    #[inline(always)]
    fn rearm_parked_proc_timer(&mut self, esdp: &crate::ErtsSchedulerData, etmo: Term) -> bool {
        use arinsal_term::pflags::{F_INSLPQUEUE, F_TIMO};
        let word = self.process().receive_timer().load(Ordering::Relaxed);
        if word & PTMR_PARKED == 0 {
            return false;
        }
        let tmr = TimerPtr::from_word(word & !PTMR_TAGS);
        let Some(tmo) = etmo
            .as_small()
            .filter(|tmo| (1..TIMER_WHEEL_MSEC).contains(tmo))
            .map(|tmo| tmo as u32)
            .filter(|&tmo| tmr.reaches_tw_pos(tmo))
        else {
            return false;
        };
        tmr.arm_tw_unread(esdp, tmo);
        if !self.retag_proc_timer(esdp, tmr, word, tmr.to_word()) {
            return false;
        }
        esdp.unread_deadlines.push(esdp, tmr);
        let flags = &mut self.heap_mut().abi.flags;
        *flags |= F_INSLPQUEUE;
        *flags &= !F_TIMO;
        true
    }

    /// Changes `common.timer` from `word` to `new`, both `tmr` with other tags; whether it still
    /// was `word`. The wheel of a timer of this scheduler `esdp` runs on this thread, so nothing
    /// can have changed it.
    #[inline(always)]
    fn retag_proc_timer(
        &self,
        esdp: &crate::ErtsSchedulerData,
        tmr: TimerPtr,
        word: u64,
        new: u64,
    ) -> bool {
        let timer = self.process().receive_timer();
        if tmr.sid() == esdp.no {
            timer.store(new, Ordering::Release);
            return true;
        }
        timer
            .compare_exchange(word, new, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    }

    /// Takes a parked receive timer out of `common.timer` and cancels it as
    /// `continue_cancel_ptimer` does; nothing when its wheel freed it meanwhile.
    fn unpark_proc_timer(&mut self, esdp: &crate::ErtsSchedulerData, word: u64) {
        if self
            .process()
            .receive_timer()
            .compare_exchange(word, PTMR_NONE, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            continue_cancel_ptimer(esdp, word & !PTMR_TAGS);
        }
    }

    /// `CANCEL_TIMER` on leaving a receive. Beyond erts: a wheel timer stays linked, parked in
    /// `common.timer` for the next receive of this process to re-arm; its wheel, which may be
    /// another scheduler's, frees it when it fires parked. Any other timer, and one that is
    /// about to fire on another scheduler, is canceled by `erts_cancel_proc_timer`.
    pub(crate) fn erts_park_proc_timer(&mut self) {
        use arinsal_term::pflags::{F_INSLPQUEUE, F_TIMO};
        let word = self.process().receive_timer().load(Ordering::Relaxed);
        if word != PTMR_NONE && word != PTMR_TIMEDOUT && word & PTMR_TAGS == 0 {
            let tmr = TimerPtr::from_word(word);
            let parked = !tmr.hlt()
                && !tmr.is_paused()
                && crate::erts_get_scheduler_data(|esdp| {
                    self.retag_proc_timer(esdp, tmr, word, word | PTMR_PARKED)
                })
                .unwrap_or(false);
            if parked {
                tmr.clear_tw_deadline();
                self.heap_mut().abi.flags &= !(F_INSLPQUEUE | F_TIMO);
                return;
            }
        }
        self.erts_cancel_proc_timer();
    }

    /// Sets the receive timer from the term of an `after` clause; `false` for a bad time.
    // Port of erts/emulator/beam/erl_hl_timer.c (erts_set_proc_timer_term), OTP-29.1.1.
    pub(crate) fn erts_set_proc_timer_term(&mut self, etmo: Term) -> bool {
        // ERTS_HLT_ASSERT(erts_atomic_read_nob(&c_p->common.timer) == ERTS_PTMR_NONE), or a
        // parked timer.
        debug_assert!({
            let word = self.process().receive_timer().load(Ordering::Relaxed);
            word == PTMR_NONE || word & PTMR_PARKED != 0
        });
        crate::erts_proc_sched_data(self, |c_p, esdp| {
            if c_p.rearm_parked_proc_timer(esdp, etmo) {
                return true;
            }
            let Some(parsed) = parse_timeout_pos(esdp, etmo, false) else {
                return false;
            };
            let tmo = parsed.conv_arg;
            if (tmo >> 32) != 0 {
                return false;
            }
            c_p.set_proc_timer_common(esdp, tmo, parsed.timeout_pos, parsed.short_time);
            true
        })
        .expect("a receive timer is set on a scheduler thread")
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (erts_set_proc_timer_uword), OTP-29.1.1.
    fn erts_set_proc_timer_uword(&mut self, tmo: u64) {
        debug_assert_eq!(self.process().receive_timer().load(Ordering::Relaxed), 0);
        debug_assert_eq!(tmo >> 32, 0);
        if tmo == 0 {
            self.heap_mut().abi.flags |= arinsal_term::pflags::F_TIMO;
        } else {
            let tmo = tmo as i64;
            crate::erts_proc_sched_data(self, |c_p, esdp| {
                let timeout_pos = get_timeout_pos(erts_get_monotonic_time(esdp), tmo);
                c_p.set_proc_timer_common(esdp, tmo, timeout_pos, tmo < BIF_TIMER_SHORT_TIME);
            })
            .expect("a suspended process resumes on a scheduler thread");
        }
    }
}

/// The `time_rbt_*` instance of `erl_rbtree.h`, with every node embedded in its timer.
struct TimerTree {
    root: Cell<Option<TimerPtr>>,
}

impl TimerTree {
    fn new() -> Self {
        Self {
            root: Cell::new(None),
        }
    }

    #[cfg(test)]
    fn root(&self) -> Option<TimerPtr> {
        self.root.get()
    }

    fn parent(node: TimerPtr) -> Option<TimerPtr> {
        let parent = node.time_parent_word() & !TREE_FLAGS;
        (parent != 0 && parent != NOT_IN_TABLE)
            .then(|| TimerPtr::from_arg(std::ptr::with_exposed_provenance_mut(parent)))
    }

    fn left(node: TimerPtr) -> Option<TimerPtr> {
        node.time_children().0
    }

    fn right(node: TimerPtr) -> Option<TimerPtr> {
        node.time_children().1
    }

    fn red(node: Option<TimerPtr>) -> bool {
        node.is_some_and(|node| node.time_parent_word() & RED != 0)
    }

    fn set_red(node: TimerPtr) {
        node.set_time_parent_word(node.time_parent_word() | RED);
    }

    fn set_black(node: TimerPtr) {
        node.set_time_parent_word(node.time_parent_word() & !RED);
    }

    fn set_parent(node: TimerPtr, parent: Option<TimerPtr>) {
        let flags = node.time_parent_word() & TREE_FLAGS;
        node.set_time_parent_word(Self::address(parent) | flags);
    }

    fn set_left(node: TimerPtr, left: Option<TimerPtr>) {
        node.set_time_children(left, Self::right(node));
    }

    fn set_right(node: TimerPtr, right: Option<TimerPtr>) {
        node.set_time_children(Self::left(node), right);
    }

    fn address(node: Option<TimerPtr>) -> usize {
        node.map_or(0, |node| node.as_arg().expose_provenance())
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_lookup_insert), OTP-29.1.1.
    fn lookup_insert(&self, node: TimerPtr) -> Option<TimerPtr> {
        node.set_time_parent_word(0);
        node.set_time_children(None, None);
        node.set_time_same_time(None);
        let key = node.hl_timeout();
        let mut parent = None;
        let mut cursor = self.root.get();
        while let Some(current) = cursor {
            parent = Some(current);
            match key.cmp(&current.hl_timeout()) {
                std::cmp::Ordering::Less => cursor = Self::left(current),
                std::cmp::Ordering::Greater => cursor = Self::right(current),
                std::cmp::Ordering::Equal => return Some(current),
            }
        }

        if let Some(parent) = parent {
            Self::set_parent(node, Some(parent));
            Self::set_red(node);
            if key < parent.hl_timeout() {
                Self::set_left(parent, Some(node));
            } else {
                Self::set_right(parent, Some(node));
            }
            self.insert_fixup(node);
        } else {
            Self::set_black(node);
            self.root.set(Some(node));
        }
        None
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_left_rotate__), OTP-29.1.1.
    fn rotate_left(&self, x: TimerPtr) {
        let y = Self::right(x).expect("left rotation has a right child");
        let beta = Self::left(y);
        Self::set_right(x, beta);
        if let Some(beta) = beta {
            Self::set_parent(beta, Some(x));
        }
        let parent = Self::parent(x);
        Self::set_parent(y, parent);
        if let Some(parent) = parent {
            if Self::left(parent) == Some(x) {
                Self::set_left(parent, Some(y));
            } else {
                Self::set_right(parent, Some(y));
            }
        } else {
            self.root.set(Some(y));
        }
        Self::set_left(y, Some(x));
        Self::set_parent(x, Some(y));
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_right_rotate__), OTP-29.1.1.
    fn rotate_right(&self, x: TimerPtr) {
        let y = Self::left(x).expect("right rotation has a left child");
        let beta = Self::right(y);
        Self::set_left(x, beta);
        if let Some(beta) = beta {
            Self::set_parent(beta, Some(x));
        }
        let parent = Self::parent(x);
        Self::set_parent(y, parent);
        if let Some(parent) = parent {
            if Self::right(parent) == Some(x) {
                Self::set_right(parent, Some(y));
            } else {
                Self::set_left(parent, Some(y));
            }
        } else {
            self.root.set(Some(y));
        }
        Self::set_right(y, Some(x));
        Self::set_parent(x, Some(y));
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_insert_fixup__), OTP-29.1.1.
    fn insert_fixup(&self, mut node: TimerPtr) {
        while Self::red(Self::parent(node)) {
            let parent = Self::parent(node).expect("red parent exists");
            let grand = Self::parent(parent).expect("red parent has a parent");
            if Some(parent) == Self::left(grand) {
                let uncle = Self::right(grand);
                if Self::red(uncle) {
                    Self::set_black(parent);
                    Self::set_black(uncle.expect("red uncle exists"));
                    Self::set_red(grand);
                    node = grand;
                } else {
                    if Some(node) == Self::right(parent) {
                        node = parent;
                        self.rotate_left(node);
                    }
                    let parent = Self::parent(node).expect("rotated parent exists");
                    let grand = Self::parent(parent).expect("rotated grandparent exists");
                    Self::set_black(parent);
                    Self::set_red(grand);
                    self.rotate_right(grand);
                }
            } else {
                let uncle = Self::left(grand);
                if Self::red(uncle) {
                    Self::set_black(parent);
                    Self::set_black(uncle.expect("red uncle exists"));
                    Self::set_red(grand);
                    node = grand;
                } else {
                    if Some(node) == Self::left(parent) {
                        node = parent;
                        self.rotate_right(node);
                    }
                    let parent = Self::parent(node).expect("rotated parent exists");
                    let grand = Self::parent(parent).expect("rotated grandparent exists");
                    Self::set_black(parent);
                    Self::set_red(grand);
                    self.rotate_left(grand);
                }
            }
        }
        if let Some(root) = self.root.get() {
            Self::set_black(root);
        }
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_foreach), OTP-29.1.1.
    fn foreach(&self, mut op: impl FnMut(TimerPtr)) {
        fn walk(node: Option<TimerPtr>, op: &mut impl FnMut(TimerPtr)) {
            if let Some(node) = node {
                walk(TimerTree::left(node), op);
                op(node);
                walk(TimerTree::right(node), op);
            }
        }
        walk(self.root.get(), &mut op);
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_smallest), OTP-29.1.1.
    fn smallest(&self) -> Option<TimerPtr> {
        let mut node = self.root.get()?;
        while let Some(left) = Self::left(node) {
            node = left;
        }
        Some(node)
    }

    fn minimum(mut node: TimerPtr) -> TimerPtr {
        while let Some(left) = Self::left(node) {
            node = left;
        }
        node
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_replace__), OTP-29.1.1.
    fn replace(&self, old: TimerPtr, new: TimerPtr) {
        debug_assert_eq!(old.hl_timeout(), new.hl_timeout());
        let parent = Self::parent(old);
        let left = Self::left(old);
        let right = Self::right(old);
        if let Some(parent) = parent {
            if Self::left(parent) == Some(old) {
                Self::set_left(parent, Some(new));
            } else {
                Self::set_right(parent, Some(new));
            }
        } else {
            debug_assert_eq!(self.root.get(), Some(old));
            self.root.set(Some(new));
        }
        if let Some(left) = left {
            Self::set_parent(left, Some(new));
        }
        if let Some(right) = right {
            Self::set_parent(right, Some(new));
        }
        let flags = old.time_parent_word() & TREE_FLAGS;
        new.set_time_parent_word(flags);
        Self::set_parent(new, parent);
        new.set_time_children(left, right);
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_delete), OTP-29.1.1.
    fn delete(&self, node: TimerPtr) {
        let mut moved = node;
        let mut moved_was_red = Self::red(Some(moved));
        let replacement;
        let replacement_parent;
        let replacement_is_left;

        if Self::left(node).is_none() {
            replacement = Self::right(node);
            replacement_parent = Self::parent(node);
            replacement_is_left = replacement_parent.is_some_and(|p| Self::left(p) == Some(node));
            self.transplant(node, replacement);
        } else if Self::right(node).is_none() {
            replacement = Self::left(node);
            replacement_parent = Self::parent(node);
            replacement_is_left = replacement_parent.is_some_and(|p| Self::left(p) == Some(node));
            self.transplant(node, replacement);
        } else {
            moved = Self::minimum(Self::right(node).expect("two-child node has a right child"));
            moved_was_red = Self::red(Some(moved));
            replacement = Self::right(moved);
            if Self::parent(moved) == Some(node) {
                replacement_parent = Some(moved);
                replacement_is_left = false;
                if let Some(replacement) = replacement {
                    Self::set_parent(replacement, Some(moved));
                }
            } else {
                replacement_parent = Self::parent(moved);
                replacement_is_left = true;
                self.transplant(moved, replacement);
                let node_right = Self::right(node);
                Self::set_right(moved, node_right);
                Self::set_parent(
                    node_right.expect("two-child node has a right child"),
                    Some(moved),
                );
            }
            self.transplant(node, Some(moved));
            let node_left = Self::left(node).expect("two-child node has a left child");
            Self::set_left(moved, Some(node_left));
            Self::set_parent(node_left, Some(moved));
            if Self::red(Some(node)) {
                Self::set_red(moved);
            } else {
                Self::set_black(moved);
            }
        }

        if !moved_was_red {
            self.delete_fixup(replacement, replacement_parent, replacement_is_left);
        }
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_delete), OTP-29.1.1.
    fn transplant(&self, old: TimerPtr, new: Option<TimerPtr>) {
        let parent = Self::parent(old);
        if let Some(parent) = parent {
            if Self::left(parent) == Some(old) {
                Self::set_left(parent, new);
            } else {
                Self::set_right(parent, new);
            }
        } else {
            self.root.set(new);
        }
        if let Some(new) = new {
            Self::set_parent(new, parent);
        }
    }

    // Port of erts/emulator/beam/erl_rbtree.h (time_rbt_delete), OTP-29.1.1.
    fn delete_fixup(
        &self,
        mut node: Option<TimerPtr>,
        mut parent: Option<TimerPtr>,
        mut node_is_left: bool,
    ) {
        while node != self.root.get() && !Self::red(node) {
            let Some(parent_node) = parent else {
                break;
            };
            let is_left = node.map_or(node_is_left, |node| Self::left(parent_node) == Some(node));
            if is_left {
                let mut sibling = Self::right(parent_node);
                if Self::red(sibling) {
                    Self::set_black(sibling.expect("red sibling exists"));
                    Self::set_red(parent_node);
                    self.rotate_left(parent_node);
                    sibling = Self::right(parent_node);
                }
                if !Self::red(sibling.and_then(Self::left))
                    && !Self::red(sibling.and_then(Self::right))
                {
                    if let Some(sibling) = sibling {
                        Self::set_red(sibling);
                    }
                    node = Some(parent_node);
                    parent = Self::parent(parent_node);
                    node_is_left = parent.is_some_and(|p| Self::left(p) == node);
                } else {
                    if !Self::red(sibling.and_then(Self::right)) {
                        if let Some(left) = sibling.and_then(Self::left) {
                            Self::set_black(left);
                        }
                        if let Some(sibling_node) = sibling {
                            Self::set_red(sibling_node);
                            self.rotate_right(sibling_node);
                        }
                        sibling = Self::right(parent_node);
                    }
                    if let Some(sibling) = sibling {
                        if Self::red(Some(parent_node)) {
                            Self::set_red(sibling);
                        } else {
                            Self::set_black(sibling);
                        }
                    }
                    Self::set_black(parent_node);
                    if let Some(right) = sibling.and_then(Self::right) {
                        Self::set_black(right);
                    }
                    self.rotate_left(parent_node);
                    node = self.root.get();
                    parent = None;
                    node_is_left = false;
                }
            } else {
                let mut sibling = Self::left(parent_node);
                if Self::red(sibling) {
                    Self::set_black(sibling.expect("red sibling exists"));
                    Self::set_red(parent_node);
                    self.rotate_right(parent_node);
                    sibling = Self::left(parent_node);
                }
                if !Self::red(sibling.and_then(Self::right))
                    && !Self::red(sibling.and_then(Self::left))
                {
                    if let Some(sibling) = sibling {
                        Self::set_red(sibling);
                    }
                    node = Some(parent_node);
                    parent = Self::parent(parent_node);
                    node_is_left = parent.is_some_and(|p| Self::left(p) == node);
                } else {
                    if !Self::red(sibling.and_then(Self::left)) {
                        if let Some(right) = sibling.and_then(Self::right) {
                            Self::set_black(right);
                        }
                        if let Some(sibling_node) = sibling {
                            Self::set_red(sibling_node);
                            self.rotate_left(sibling_node);
                        }
                        sibling = Self::left(parent_node);
                    }
                    if let Some(sibling) = sibling {
                        if Self::red(Some(parent_node)) {
                            Self::set_red(sibling);
                        } else {
                            Self::set_black(sibling);
                        }
                    }
                    Self::set_black(parent_node);
                    if let Some(left) = sibling.and_then(Self::left) {
                        Self::set_black(left);
                    }
                    self.rotate_right(parent_node);
                    node = self.root.get();
                    parent = None;
                    node_is_left = false;
                }
            }
        }
        if let Some(node) = node {
            Self::set_black(node);
        }
    }

    #[cfg(test)]
    fn validate(&self) {
        fn walk(node: Option<TimerPtr>, low: Option<u64>, high: Option<u64>) -> usize {
            let Some(node) = node else {
                return 1;
            };
            let key = node.hl_timeout();
            assert!(low.is_none_or(|value| value < key));
            assert!(high.is_none_or(|value| key < value));
            if let Some(left) = TimerTree::left(node) {
                similar_asserts::assert_eq!(TimerTree::parent(left), Some(node));
            }
            if let Some(right) = TimerTree::right(node) {
                similar_asserts::assert_eq!(TimerTree::parent(right), Some(node));
            }
            if TimerTree::red(Some(node)) {
                assert!(!TimerTree::red(TimerTree::left(node)));
                assert!(!TimerTree::red(TimerTree::right(node)));
            }
            let left = walk(TimerTree::left(node), low, Some(key));
            let right = walk(TimerTree::right(node), Some(key), high);
            similar_asserts::assert_eq!(left, right, "black height differs at key {key}");
            left + usize::from(!TimerTree::red(Some(node)))
        }
        if let Some(root) = self.root.get() {
            assert!(!Self::red(Some(root)));
            assert_eq!(Self::parent(root), None);
        }
        walk(self.root.get(), None, None);
    }
}

#[derive(Clone, Copy, Default)]
struct SameTimeListYieldState {
    dummy: i32,
}

#[repr(C)]
struct ErtsYieldingTimeoutState {
    root: Cell<Option<TimerPtr>>,
    state: SameTimeListYieldState,
}

// Port of erts/emulator/beam/erl_hl_timer.c (same_time_list_insert), OTP-29.1.1.
fn same_time_list_insert(root: TimerPtr, timer: TimerPtr) {
    let Some(first) = root.time_same_time() else {
        let root_slot = root.time_same_time_slot();
        debug_assert_eq!(root_slot & TREE_FLAGS, 0);
        timer.set_time_parent_word(root_slot | SAME_TIME);
        timer.set_time_list_links(Some(timer), Some(timer));
        root.set_time_same_time(Some(timer));
        return;
    };
    let last = first
        .time_list_links()
        .0
        .expect("same-time ring has a tail");
    timer.set_time_parent_word(SAME_TIME);
    timer.set_time_list_links(Some(last), Some(first));
    first.set_time_list_links(Some(timer), first.time_list_links().1);
    last.set_time_list_links(last.time_list_links().0, Some(timer));
}

// Port of erts/emulator/beam/erl_hl_timer.c (same_time_list_delete), OTP-29.1.1.
fn same_time_list_delete(timer: TimerPtr) {
    let parent = timer.time_parent_word();
    debug_assert_ne!(parent & SAME_TIME, 0);
    let root_slot = parent & !SAME_TIME;
    let (prev, next) = timer.time_list_links();
    let next = next.expect("linked same-time timer has a next timer");
    if next == timer {
        debug_assert_ne!(root_slot, 0);
        debug_assert_eq!(TimerPtr::time_root_slot_get(root_slot), Some(timer));
        TimerPtr::time_root_slot_set(root_slot, None);
    } else {
        if root_slot != 0 {
            TimerPtr::time_root_slot_set(root_slot, Some(next));
            next.set_time_parent_word(root_slot | SAME_TIME);
        }
        let prev = prev.expect("same-time ring has a previous timer");
        next.set_time_list_links(Some(prev), next.time_list_links().1);
        prev.set_time_list_links(prev.time_list_links().0, Some(next));
    }
}

// Port of erts/emulator/beam/erl_hl_timer.c (same_time_list_new_root), OTP-29.1.1.
fn same_time_list_new_root(root: TimerPtr) {
    if let Some(timer) = root.time_same_time() {
        timer.set_time_parent_word(root.time_same_time_slot() | SAME_TIME);
    }
}

// Port of erts/emulator/beam/erl_hl_timer.c (same_time_list_foreach_destroy_yielding),
// OTP-29.1.1.
fn same_time_list_foreach_destroy_yielding(
    root: TimerPtr,
    state: &SameTimeListYieldState,
    limit: usize,
    mut op: impl FnMut(TimerPtr),
) -> bool {
    debug_assert_eq!(state.dummy, 0);
    let Some(mut timer) = root.time_same_time() else {
        return false;
    };
    let root_slot = root.time_same_time_slot();
    debug_assert_eq!(timer.time_parent_word(), root_slot | SAME_TIME);
    let end = timer
        .time_list_links()
        .0
        .expect("same-time ring has an end");
    end.set_time_list_links(end.time_list_links().0, None);

    let mut remaining = limit;
    loop {
        let current = timer;
        let next = current.time_list_links().1;
        op(current);
        let Some(next) = next else {
            root.set_time_same_time(None);
            return false;
        };
        timer = next;
        remaining -= 1;
        if remaining == 0 {
            root.set_time_same_time(Some(timer));
            end.set_time_list_links(end.time_list_links().0, Some(timer));
            timer.set_time_list_links(Some(end), timer.time_list_links().1);
            timer.set_time_parent_word(root_slot | SAME_TIME);
            return true;
        }
    }
}

/// The high-level timer service of one normal scheduler.
// Port of erts/emulator/beam/erl_hl_timer.c (ErtsHLTimerService), OTP-29.1.1.
#[repr(C)]
pub(crate) struct TimerService {
    /// The cross-scheduler cancellation queue, with a scheduler-owned head.
    pub(crate) canceled_queue: CanceledTimerQueue,
    /// `srv->time_tree`: representative timer nodes too far ahead for the wheel.
    time_tree: TimerTree,
    /// `srv->btm_tree`: the BIF timers started with a reference, by `refn`.
    btm_tree: BtmTreeRoot,
    next_timeout: Cell<Option<TimerPtr>>,
    yielding: ErtsYieldingTimeoutState,
    /// Wheel node set at the earliest time-tree timeout.
    service_timer: TWheelTimer,
}

/// Create the permanent service of a normal scheduler.
// Port of erts/emulator/beam/erl_hl_timer.c (erts_create_timer_service), OTP-29.1.1.
pub(crate) fn erts_create_timer_service(current: u64) -> &'static TimerService {
    let service = Box::leak(Box::new(TimerService {
        canceled_queue: CanceledTimerQueue::new(),
        time_tree: TimerTree::new(),
        btm_tree: BtmTreeRoot::default(),
        next_timeout: Cell::new(None),
        yielding: ErtsYieldingTimeoutState {
            root: Cell::new(None),
            state: SameTimeListYieldState::default(),
        },
        service_timer: TWheelTimer::new(),
    }));
    service.canceled_queue.init(current);
    service
}

impl TimerService {
    fn service_timer(&'static self) -> Pin<&'static TWheelTimer> {
        Pin::static_ref(&self.service_timer)
    }

    // Port of erl_hl_timer.c (create_hl_timer and hlt_service_timeout), OTP-29.1.1.
    fn set_service_timer(&'static self, esdp: &crate::ErtsSchedulerData, deadline: u64) {
        esdp.timer_wheel()
            .expect("normal scheduler wheel")
            .set_timer(
                self.service_timer(),
                raw::hlt_service_timeout,
                std::ptr::from_ref(esdp).cast_mut().cast(),
                deadline.min(i64::MAX as u64) as i64,
            );
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (hlt_delete_timer), OTP-29.1.1.
    fn hlt_delete_timer(&'static self, esdp: &crate::ErtsSchedulerData, index: TimerPtr) {
        let parent = index.time_parent_word();
        if parent == NOT_IN_TABLE {
            return;
        }
        if parent & SAME_TIME != 0 {
            same_time_list_delete(index);
        } else if let Some(first) = index.time_same_time() {
            let container = first
                .time_list_links()
                .0
                .expect("same-time representative has a tail");
            same_time_list_delete(container);
            container.set_time_same_time(index.time_same_time());
            same_time_list_new_root(container);
            self.time_tree.replace(index, container);
            if self.next_timeout.get() == Some(index) {
                self.next_timeout.set(Some(container));
            }
        } else {
            self.time_tree.delete(index);
            if self.next_timeout.get() == Some(index) {
                esdp.timer_wheel()
                    .expect("normal scheduler wheel")
                    .cancel_timer(self.service_timer());
                let next = self.time_tree.smallest();
                self.next_timeout.set(next);
                if let Some(next) = next {
                    self.set_service_timer(esdp, next.hl_timeout());
                }
            }
        }
        index.set_time_parent_word(NOT_IN_TABLE);
        Self::release_entry(index);
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (tw_timer_dec_refc, hl_timer_dec_refc),
    // OTP-29.1.1.
    #[inline]
    fn release_entry(index: TimerPtr) {
        if index.get().release_reference() {
            index.schedule_destroy();
        }
    }
}

/// `ErtsTmrType`, each case with what it reads of `rcvrp`, `msg`, `refn`, `callback` and
/// `arg` (a BIF timer is always created with `rcvrp == NULL`).
// Port of erts/emulator/beam/erl_hl_timer.c (ErtsTmrType), OTP-29.1.1.
#[derive(Clone, Copy)]
enum ErtsTmrType<'a> {
    Bif { msg: Term, refn: [u32; 3] },
    Proc(crate::ProcPtr),
    Port(&'a Port),
    Callback(TimerCallback, *mut c_void),
}

// Port of erts/emulator/beam/erl_hl_timer.c (ErtsCreateTimerFunc), OTP-29.1.1.
type ErtsCreateTimerFunc =
    fn(&crate::ErtsSchedulerData, u64, bool, ErtsTmrType<'_>, Term) -> TimerPtr;

/// A timer on `esdp->timer_wheel`. `rcvr` is the receiving pid, port or registered name.
// Port of erts/emulator/beam/erl_hl_timer.c (create_tw_timer), OTP-29.1.1.
fn create_tw_timer(
    esdp: &crate::ErtsSchedulerData,
    timeout_pos: u64,
    short_time: bool,
    tmr_type: ErtsTmrType<'_>,
    rcvr: Term,
) -> TimerPtr {
    let tmr = match tmr_type {
        ErtsTmrType::Bif { .. } => TimerPtr::bif_tw_timer_alloc(short_time),
        _ => TimerPtr::tw_timer_alloc(),
    };
    let head = tmr.get();
    head.set_flag(esdp.no() as u32);

    let (timeout_func, refc): (crate::twheel::TimeoutProc, u32) = match tmr_type {
        ErtsTmrType::Proc(rcvrp) => {
            head.set_flag(ERTS_TMR_ROFLG_PROC);
            head.set_receiver_process(Some(rcvrp.inc_refc()));
            (tw_proc_timeout, 2)
        }
        ErtsTmrType::Port(rcvrp) => {
            head.set_flag(ERTS_TMR_ROFLG_PORT);
            head.set_receiver_port(rcvrp.arc());
            (tw_port_timeout, 2)
        }
        ErtsTmrType::Callback(callback, arg) => {
            head.set_arg(arg);
            head.set_receiver_callback(callback);
            head.set_flag(ERTS_TMR_ROFLG_CALLBACK);
            (tw_callback_timeout, 1)
        }
        ErtsTmrType::Bif { msg, refn } => {
            let refc = if crate::Pid::from_term(rcvr).is_some() {
                head.set_flag(ERTS_TMR_ROFLG_PROC);
                head.set_receiver_process(None);
                2
            } else {
                head.set_flag(ERTS_TMR_ROFLG_REG_NAME);
                head.set_receiver_name(rcvr.as_atom().expect("ERTS_HLT_ASSERT(is_atom(rcvr))"));
                1
            };
            (
                tw_bif_timer_timeout,
                refc + init_btm_specifics(esdp, tmr, msg, refn),
            )
        }
    };

    head.set_reference_count(refc);

    esdp.timer_wheel()
        .expect("normal scheduler wheel")
        .set_timer(
            tmr.tw(),
            timeout_func,
            tmr.as_arg(),
            timeout_pos.min(i64::MAX as u64) as i64,
        );

    tmr
}

/// A timer too far ahead for the wheel, in the time tree of `esdp->timer_service`.
// Port of erts/emulator/beam/erl_hl_timer.c (create_hl_timer), OTP-29.1.1.
// `check_canceled_queue` is empty there.
fn create_hl_timer(
    esdp: &crate::ErtsSchedulerData,
    timeout_pos: u64,
    short_time: bool,
    tmr_type: ErtsTmrType<'_>,
    rcvr: Term,
) -> TimerPtr {
    let srv = esdp
        .timer_service()
        .expect("normal scheduler timer service");
    let sid = esdp.no() as u32;

    let (tmr, refc) = if let ErtsTmrType::Bif { msg, refn } = tmr_type {
        let tmr = TimerPtr::bif_hl_timer_alloc(short_time, timeout_pos);
        let head = tmr.get();
        head.set_flag(sid | ERTS_TMR_ROFLG_HLT | ERTS_TMR_ROFLG_BIF_TMR);
        let refc = if crate::Pid::from_term(rcvr).is_some() {
            head.set_flag(ERTS_TMR_ROFLG_PROC);
            head.set_receiver_process(None);
            2
        } else {
            head.set_flag(ERTS_TMR_ROFLG_REG_NAME);
            head.set_receiver_name(rcvr.as_atom().expect("ERTS_HLT_ASSERT(is_atom(rcvr))"));
            1
        };
        (tmr, refc + init_btm_specifics(esdp, tmr, msg, refn))
    } else {
        let tmr = TimerPtr::hl_ptimer_alloc(timeout_pos);
        let head = tmr.get();
        head.set_flag(sid | ERTS_TMR_ROFLG_HLT);
        let refc = match tmr_type {
            ErtsTmrType::Proc(rcvrp) => {
                debug_assert!(crate::Pid::from_term(rcvr).is_some());
                head.set_receiver_process(Some(rcvrp.inc_refc()));
                head.set_flag(ERTS_TMR_ROFLG_PROC);
                2
            }
            ErtsTmrType::Port(rcvrp) => {
                head.set_receiver_port(rcvrp.arc());
                head.set_flag(ERTS_TMR_ROFLG_PORT);
                2
            }
            ErtsTmrType::Callback(callback, arg) => {
                head.set_flag(ERTS_TMR_ROFLG_CALLBACK);
                head.set_receiver_callback(callback);
                head.set_arg(arg);
                1
            }
            ErtsTmrType::Bif { .. } => unreachable!("Unsupported timer type"),
        };
        (tmr, refc)
    };

    tmr.get().set_reference_count(refc);

    let next_timeout = srv.next_timeout.get();
    if next_timeout.is_none_or(|next| timeout_pos < next.hl_timeout()) {
        if next_timeout.is_some() {
            esdp.timer_wheel()
                .expect("normal scheduler wheel")
                .cancel_timer(srv.service_timer());
        }
        srv.set_service_timer(esdp, timeout_pos);
        srv.next_timeout.set(Some(tmr));
    }

    if let Some(st_tmr) = srv.time_tree.lookup_insert(tmr) {
        tmr.set_time_same_time(Some(st_tmr));
        same_time_list_insert(st_tmr, tmr);
    }

    tmr
}

/// `btm.refn`, `btm.message` and the active state, and the timer's place in
/// `esdp->timer_service->btm_tree`. Returns the references this adds to the count.
// Port of erts/emulator/beam/erl_hl_timer.c (init_btm_specifics), OTP-29.1.1.
fn init_btm_specifics(
    esdp: &crate::ErtsSchedulerData,
    tmr: TimerPtr,
    msg: Term,
    refn: [u32; 3],
) -> u32 {
    tmr.init_btm(refn, msg);
    let srv = esdp
        .timer_service()
        .expect("normal scheduler timer service");
    debug_assert!(srv.lookup_bif_timer(refn).is_none(), "duplicate timer ref");
    srv.btm_tree.tree().insert_timer(tmr);
    0 // refc from magic binary...
}

// Port of erts/emulator/beam/erl_hl_timer.c (init_btm_message), OTP-29.1.1.
fn init_btm_message(message: Term) -> (Term, Option<NodeFragment>) {
    let words = if message.is_immed() {
        0
    } else {
        arinsal_term::size_object(message)
    };
    if words == 0 {
        return (message, None);
    }
    let mut bp = NodeFragment::new_message_buffer(words);
    let message = arinsal_term::copy_struct(message, &mut bp.fragment_mut(), words);
    (message, Some(bp))
}

/// A paused timer's remaining time, term and independently owned message buffer.
// Port of erts/emulator/beam/erl_hl_timer.c (ErtsPausedBifTimer, create_paused_bif_timer),
// OTP-29.1.1.
pub(crate) struct PausedBifTimer {
    pub(crate) remaining: u64,
    pub(crate) message: Term,
    pub(crate) bp: Option<NodeFragment>,
}

// Port of erts/emulator/beam/erl_hl_timer.c (time_left_for_timer_in_msec), OTP-29.1.1.
fn time_left_for_timer_in_msec(tmr: TimerPtr, esdp: &crate::ErtsSchedulerData) -> u64 {
    get_time_left(Some(esdp), tmr.read_timeout()) as u64
}

/// Prepends a copy of `tmr` with its own message buffer and the time it has left.
// Port of erts/emulator/beam/erl_hl_timer.c (create_paused_bif_timer), OTP-29.1.1.
fn create_paused_bif_timer(
    tmr: TimerPtr,
    paused: &mut PausedBifTimers,
    esdp: &crate::ErtsSchedulerData,
) {
    let (message, bp) = init_btm_message(tmr.btm().message());
    paused.push(PausedBifTimer {
        remaining: time_left_for_timer_in_msec(tmr, esdp),
        message,
        bp,
    });
}

// Port of erts/emulator/beam/erl_hl_timer.c (bif_timer_timeout), OTP-29.1.1.
fn bif_timer_timeout(service: &TimerService, index: TimerPtr) {
    if index.btm().time_out() {
        let send = |process: &crate::ProcRef| {
            let btm = index.btm();
            let mut mp = crate::erts_alloc_message(0);
            mp.message_words_mut().data = btm.take_buffer().map(MessageData::heap_frag);
            let from = Term::atom(atoms::CLOCK_SERVICE);
            crate::erts_queue_message(process, 0, mp, btm.message(), from, None);
            if index.unlink_bif_timer(process) {
                index.get().pre_dec_refc();
            }
        };
        if let Some(name) = index.receiver_name() {
            if let Some(pid) = crate::register::whereis_proc(None, name) {
                crate::erts_proc_lookup(pid, |receiver| send(receiver.proc_ref()));
            }
        } else {
            index.with_receiver_proc(send);
        }
        drop(index.btm().take_buffer());
    }
    service.btm_tree.tree().delete_timer(index);
}

// Port of erts/emulator/beam/erl_hl_timer.c (hlt_proc_timeout), OTP-29.1.1.
fn hlt_proc_timeout(index: TimerPtr) {
    if proc_timeout_common(index, index.to_word()) {
        TimerService::release_entry(index);
    }
}

// Port of erts/emulator/beam/erl_hl_timer.c (proc_timeout_common), OTP-29.1.1. `word` is what
// `common.timer` holds while the timer is set.
// Beyond erts (docs/runtime/process-locks.md), where MSG_RECEIVE serializes the state read with
// the receiver clearing ACTIVE: the receiver clears it and then reads the timer word, this side
// marks the timer word and then reads the state, so at least one of the two sees the other.
fn proc_timeout_common(index: TimerPtr, word: u64) -> bool {
    index
        .with_receiver_proc(|process| {
            if process
                .receive_timer()
                .compare_exchange(word, PTMR_TIMEDOUT, Ordering::SeqCst, Ordering::Relaxed)
                .is_err()
            {
                return false;
            }
            std::sync::atomic::fence(Ordering::SeqCst);
            let state = process.proc_state().read_acqb();
            if !state.intersects(crate::psflg::ACTIVE | crate::psflg::EXITING) {
                process.schedule_process(state, 0);
            }
            true
        })
        .unwrap_or(false)
}

// Port of erts/emulator/beam/erl_hl_timer.c (hlt_port_timeout), OTP-29.1.1.
fn hlt_port_timeout(index: TimerPtr) {
    if port_timeout_common(index.receiver_port(), index.to_word()) {
        TimerService::release_entry(index);
    }
}

// Port of erts/emulator/beam/erl_hl_timer.c (hlt_timeout), OTP-29.1.1.
fn hlt_timeout(service: &TimerService, index: TimerPtr) {
    if index.is_bif_timer() {
        bif_timer_timeout(service, index);
    } else if index.is_proc_timer() {
        hlt_proc_timeout(index);
    } else if index.is_port_timer() {
        hlt_port_timeout(index);
    } else {
        debug_assert!(index.is_callback_timer());
        index.run_callback();
    }
    index.set_time_parent_word(NOT_IN_TABLE);
    TimerService::release_entry(index);
}

// Port of erts/emulator/beam/erl_hl_timer.c (hlt_service_timeout), OTP-29.1.1.
fn hlt_service_timeout(esdp: &crate::ErtsSchedulerData) {
    let service = esdp.timer_service().expect("normal scheduler service");
    let timer = service
        .next_timeout
        .get()
        .expect("service timer's next timeout");
    let yield_root = service.yielding.root.get();
    debug_assert!(yield_root.is_none_or(|root| root == timer));
    debug_assert!(timer.hl_timeout() <= esdp.last_monotonic_time.get() / 1_000_000);
    if yield_root.is_none() {
        service.time_tree.delete(timer);
        timer.set_time_parent_word(NOT_IN_TABLE);
    }

    let yielding = (timer.time_same_time().is_some() || yield_root.is_some())
        && same_time_list_foreach_destroy_yielding(
            timer,
            &service.yielding.state,
            TIMEOUT_YIELD_LIMIT,
            |index| hlt_timeout(service, index),
        );
    let next = if yielding {
        service.yielding.root.set(Some(timer));
        Some(timer)
    } else {
        service.yielding.root.set(None);
        hlt_timeout(service, timer);
        let next = service.time_tree.smallest();
        service.next_timeout.set(next);
        next
    };
    if let Some(next) = next {
        service.set_service_timer(esdp, next.hl_timeout());
    }
}

// Port of erts/emulator/beam/erl_hl_timer.c (tw_bif_timer_timeout), OTP-29.1.1.
fn tw_bif_timer_timeout(arg: *mut ()) {
    crate::erts_get_scheduler_data(|esdp| {
        let service = esdp.timer_service().expect("normal scheduler service");
        let index = TimerPtr::from_arg(arg);
        bif_timer_timeout(service, index);
        TimerService::release_entry(index);
    })
    .expect("wheel timer timeout runs on the owning scheduler");
}

// Port of erts/emulator/beam/erl_hl_timer.c (tw_proc_timeout), OTP-29.1.1.
fn tw_proc_timeout(arg: *mut ()) {
    let index = TimerPtr::from_arg(arg);
    let armed = index.to_word();
    // Beyond erts: a parked timer is freed here (both references); one re-armed in place goes
    // back into the wheel at its deadline. The receiver may run on another scheduler and park or
    // re-arm the timer meanwhile, but not while it is tagged as firing: the deadline read then
    // is the one it waits for. A cancel takes the word whatever its tag.
    let retag = |word: u64, new: u64| {
        index.with_receiver_proc(|process| {
            process
                .receive_timer()
                .compare_exchange(word, new, Ordering::AcqRel, Ordering::Acquire)
        })
    };
    let mut word = armed;
    loop {
        let new = if word == armed {
            armed | PTMR_FIRING
        } else if word == armed | PTMR_PARKED {
            PTMR_NONE
        } else {
            // Canceled: its canceler releases the other reference.
            TimerService::release_entry(index);
            return;
        };
        match retag(word, new) {
            Some(Ok(_)) => break,
            Some(Err(found)) => word = found,
            None => word = PTMR_NONE,
        }
    }
    if word == armed | PTMR_PARKED {
        TimerService::release_entry(index);
        TimerService::release_entry(index);
        return;
    }
    let (deadline, tmo) = index.fix_tw_deadline(|tmo| {
        crate::erts_get_scheduler_data(|esdp| get_timeout_pos(erts_get_monotonic_time(esdp), tmo))
            .expect("wheel timer timeout runs on the owning scheduler")
    });
    if deadline > index.tw_pos() {
        index.set_tw_deadline(deadline, tmo);
        crate::erts_get_scheduler_data(|esdp| {
            esdp.timer_wheel()
                .expect("normal scheduler wheel")
                .set_timer(
                    index.tw(),
                    tw_proc_timeout,
                    index.as_arg(),
                    deadline.min(i64::MAX as u64) as i64,
                );
        })
        .expect("wheel timer timeout runs on the owning scheduler");
        // Canceled meanwhile, the timer is taken out of the wheel by the canceled-timer queue.
        let _ = retag(armed | PTMR_FIRING, armed);
        return;
    }
    if proc_timeout_common(index, armed | PTMR_FIRING) {
        TimerService::release_entry(index);
    }
    TimerService::release_entry(index);
}

// Port of erts/emulator/beam/erl_hl_timer.c (tw_port_timeout), OTP-29.1.1.
fn tw_port_timeout(arg: *mut ()) {
    let index = TimerPtr::from_arg(arg);
    if port_timeout_common(index.receiver_port(), index.to_word()) {
        TimerService::release_entry(index);
    }
    TimerService::release_entry(index);
}

// Port of erts/emulator/beam/erl_hl_timer.c (tw_callback_timeout), OTP-29.1.1.
fn tw_callback_timeout(arg: *mut ()) {
    let index = TimerPtr::from_arg(arg);
    let (callback, arg) = index.callback();
    TimerService::release_entry(index);
    callback(arg);
}

impl TimerService {
    /// The BIF timer of `refn` while still set: in `btm_tree` (`btm_rbt_lookup`) until it
    /// times out or its cancel is cleaned up.
    pub(crate) fn lookup_bif_timer(&self, refn: [u32; 3]) -> Option<TimerPtr> {
        self.btm_tree.tree().lookup_timer(refn)
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (cancel_tw_timer), OTP-29.1.1.
    fn cancel_tw_timer(esdp: &crate::ErtsSchedulerData, index: TimerPtr) {
        esdp.timer_wheel()
            .expect("normal scheduler wheel")
            .cancel_timer(index.tw());
        Self::release_entry(index);
    }

    /// Clean up a timer canceled on its owner's behalf (the receiver's cancel of its receive
    /// timer, a won BIF-timer cancel), queued or local: out of `btm_tree`, off the wheel or
    /// the time tree (each dropping the wheel's reference), then the canceller's reference
    /// dropped. As in erts the count can reach -1 when the timeout ran meanwhile.
    // Port of erts/emulator/beam/erl_hl_timer.c (cleanup_sched_local_canceled_timer, called by
    // continue_cancel_ptimer, exit_cancel_bif_timer, access_btm and handle_canceled_queue),
    // OTP-29.1.1.
    pub(crate) fn cleanup_canceled(
        &'static self,
        esdp: &crate::ErtsSchedulerData,
        index: TimerPtr,
    ) {
        debug_assert_eq!(index.sid(), esdp.no);
        if index.is_bif_timer() {
            self.btm_tree.tree().delete_timer(index);
        }
        if index.hlt() {
            self.hlt_delete_timer(esdp, index);
        } else {
            Self::cancel_tw_timer(esdp, index);
        }
        Self::release_entry(index);
    }

    /// `btm_rbt_foreach(srv->btm_tree, btm_tree_print, &btmp)`: the `=timer` section of every
    /// active BIF timer of this service; `now` is in clock ticks (milliseconds).
    // Port of erts/emulator/beam/erl_hl_timer.c (btm_tree_print, btm_print), OTP-29.1.1.
    pub(crate) fn btm_tree_print(&self, now: u64, to: &mut impl std::io::Write) {
        self.btm_tree.tree().for_each_timer(|tmr| {
            if !tmr.btm().get_ref().is_active() {
                return;
            }
            // btm_tree_print: `tpos = 0` for a high-level timer; btm_print then reads its
            // `hlt.timeout`, else the wheel position.
            let timeout = tmr.read_timeout();
            let left = timeout.saturating_sub(now);
            let receiver = match tmr.receiver_name() {
                Some(name) => Term::atom(name),
                None => tmr
                    .with_receiver_proc(|p| Term::from(p.pid()))
                    .expect("an active BIF timer has a receiver"),
            };
            use crate::erl_printf::{erts_print_term, erts_printf_buf, erts_println};
            erts_printf_buf(to, b"=timer:");
            erts_print_term(to, receiver, -1);
            erts_printf_buf(to, b"\nMessage: ");
            erts_print_term(to, tmr.btm().get_ref().message(), -1);
            erts_println!(to, "\nTime left: {left}");
        });
    }

    /// Receiver and message of each active BIF timer (`send_after`, `start_timer`) of this
    /// service, for the debug node-reference accounting.
    // Port of erts/emulator/beam/erl_hl_timer.c (debug_btm_foreach: only an active timer's
    // message is reported), OTP-29.1.1.
    pub(crate) fn bif_timer_messages(&self) -> Vec<(TimerReceiverId, Term)> {
        let mut messages = Vec::new();
        self.btm_tree.tree().for_each_timer(|index| {
            let node = index.btm().get_ref();
            if node.is_active() {
                let receiver = match index.receiver_name() {
                    Some(name) => TimerReceiverId::Name(name),
                    None => index
                        .with_receiver_proc(|p| TimerReceiverId::Process(p.pid().into()))
                        .expect("an active BIF timer has a receiver"),
                };
                messages.push((receiver, node.message()));
            }
        });
        messages
    }

    /// The callback timers of this service set with `tclbk`: in the wheel, in the yielding
    /// representative and in the time tree, each as `func(timeout_pos, arg)`.
    // Port of erts/emulator/beam/erl_hl_timer.c (erts_debug_callback_timer_foreach: the body of
    // its per-scheduler loop; debug_tw_callback_timer, debug_callback_timer_foreach,
    // debug_callback_timer_foreach_list), OTP-29.1.1.
    fn debug_callback_timer_foreach(
        &self,
        wheel: &crate::twheel::TimerWheel,
        tclbk: crate::TimerCallback,
        func: &mut impl FnMut(u64, *mut c_void),
    ) {
        let visit_hl = |timer: TimerPtr, func: &mut dyn FnMut(u64, *mut c_void)| {
            if timer.is_callback_timer() {
                let (callback, arg) = timer.callback();
                if std::ptr::fn_addr_eq(callback, tclbk) {
                    func(timer.hl_timeout(), arg);
                }
            }
        };
        let hl_timer = |timer: TimerPtr, func: &mut dyn FnMut(u64, *mut c_void)| {
            if let Some(root) = timer.time_same_time() {
                // `same_time_list_foreach`: a ring that ends back at the root.
                let mut member = root;
                loop {
                    visit_hl(member, func);
                    match member.time_list_links().1 {
                        Some(next) if next != root => member = next,
                        _ => break,
                    }
                }
            }
            visit_hl(timer, func);
        };

        wheel.debug_foreach(tw_callback_timeout, |timeout_pos, arg| {
            let (callback, arg) = TimerPtr::from_arg(arg.cast()).callback();
            if std::ptr::fn_addr_eq(callback, tclbk) {
                func(timeout_pos as u64, arg);
            }
        });
        if let Some(root) = self.yielding.root.get() {
            hl_timer(root, func);
        }
        self.time_tree.foreach(|timer| hl_timer(timer, func));
    }

    #[cfg(test)]
    pub(crate) fn has_timers(&self, wheel: &TimerWheel) -> bool {
        let mut wheel_timer = false;
        for callback in [
            tw_bif_timer_timeout,
            tw_proc_timeout,
            tw_port_timeout,
            tw_callback_timeout,
        ] {
            wheel.debug_foreach(callback, |_, _| wheel_timer = true);
        }
        wheel_timer || self.time_tree.root.get().is_some() || self.yielding.root.get().is_some()
    }
}

/// Links the owning scheduler's canceled-timer queue to `tmr`.
// Port of erts/emulator/beam/erl_hl_timer.c (queue_canceled_timer), OTP-29.1.1.
fn queue_canceled_timer(esdp: &crate::ErtsSchedulerData, rsched_id: usize, tmr: TimerPtr) {
    let cq = &crate::sched_data_key::erts_scheduler_ix(rsched_id - 1)
        .timer_service()
        .expect("canceled timers are owned by a normal scheduler")
        .canceled_queue;
    // A dirty scheduler has `esdp->no == 0`.
    if cq_enqueue(cq, tmr, rsched_id as isize - esdp.no() as isize) {
        super::erts_notify_canceled_timer(esdp, rsched_id);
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

/// Creates the timer of a fresh reference on the calling scheduler and links it to its
/// receiving process; a timer to a pid with no process, or one whose BIF timers are paused,
/// is destroyed again. Returns the reference.
// Port of erts/emulator/beam/erl_hl_timer.c (setup_bif_timer), OTP-29.1.1.
pub(crate) fn setup_bif_timer(
    c_p: &mut crate::CP<'_>,
    twheel: bool,
    timeout_pos: u64,
    short_time: bool,
    rcvr: Term,
    msg: Term,
    wrap: bool,
) -> Term {
    let pid = crate::Pid::from_term(rcvr);
    if pid.is_none() && rcvr.as_atom().is_none() {
        return crate::natives::bif::erts_bif_prep_error(c_p, arinsal_term::exc::EXC_BADARG);
    }
    crate::erts_proc_sched_data(c_p, |c_p, esdp| {
        let reference = crate::natives::erl_bif_unique::erts_sched_make_ref_in_buffer(esdp, c_p);
        let refn = reference
            .local_ref_numbers()
            .expect("erts_sched_make_ref_in_buffer returns an ordinary local reference");
        let create_timer: ErtsCreateTimerFunc = if twheel {
            create_tw_timer
        } else {
            create_hl_timer
        };
        let create = |msg| {
            create_timer(
                esdp,
                timeout_pos,
                short_time,
                ErtsTmrType::Bif { msg, refn },
                rcvr,
            )
        };
        let tmr = if wrap {
            crate::natives::erl_hl_timer::raw::with_timeout_tuple(reference, msg, create)
        } else {
            create(msg)
        };

        if let Some(pid) = pid {
            let receiver = super::process_lock::erts_pid2proc_opt(
                Some(c_p.proc_ptr()),
                crate::ERTS_PROC_LOCK_MAIN,
                pid,
                crate::ERTS_PROC_LOCK_BTM,
                super::process_lock::ERTS_P2P_FLG_INC_REFC,
            );
            let linked = receiver.is_some_and(|proc| {
                let receiver = proc.adopt_pid2proc_refc();
                let mut btm = super::BtmLock::from_held(proc.native_abi());
                let (mut tree, mut paused) = proc.btm_fields(&mut btm);
                if let Some(paused) = paused.get() {
                    create_paused_bif_timer(tmr, paused, esdp);
                    false
                } else {
                    tree.insert(tmr.btm_mut());
                    tmr.set_bif_receiver(receiver);
                    true
                }
            });
            if !linked {
                let srv = esdp
                    .timer_service()
                    .expect("normal scheduler timer service");
                srv.btm_tree.tree().delete_timer(tmr);
                drop(tmr.btm().take_buffer());
                if tmr.hlt() {
                    srv.hlt_delete_timer(esdp, tmr);
                } else {
                    TimerService::cancel_tw_timer(esdp, tmr);
                }
                tmr.destroy();
            }
        }
        reference
    })
    .expect("a BIF timer is set up on a scheduler thread")
}

/// Cancels an active BIF timer: 0 when it no longer is, 1 when it also left its receiver's
/// tree (whose reference the caller now has), -1 otherwise. `held` is the receiver's BTM
/// lock when the caller has it (`c_p_locks & ERTS_PROC_LOCK_BTM`).
// Port of erts/emulator/beam/erl_hl_timer.c (cancel_bif_timer), OTP-29.1.1.
fn cancel_bif_timer(tmr: TimerPtr, held: Option<&mut crate::BtmLock<'_>>) -> i32 {
    if !tmr.btm().cancel() {
        return 0;
    }
    drop(tmr.btm().take_buffer());
    let mut res = -1;
    tmr.with_receiver_proc(|proc| {
        // An exiting process destroys the tree itself, maybe right now.
        let mut delete = |btm: &mut crate::BtmLock<'_>| {
            if !proc
                .proc_state()
                .read_acqb()
                .intersects(crate::psflg::EXITING)
                && proc.bif_timers(btm).delete_timer(tmr)
            {
                res = 1;
            }
        };
        match held {
            Some(btm) => delete(btm),
            None => delete(&mut proc.lock_btm()),
        }
    });
    res
}

/// The milliseconds left on `tmr` (`None` is -1: no active timer), canceling it if `cancel`.
/// `sid` is the scheduler owning it.
// Port of erts/emulator/beam/erl_hl_timer.c (access_btm), OTP-29.1.1.
pub(crate) fn access_btm(
    tmr: Option<TimerPtr>,
    sid: usize,
    esdp: &crate::ErtsSchedulerData,
    cancel: bool,
    held: Option<&mut crate::BtmLock<'_>>,
) -> Option<u64> {
    let tmr = tmr?;
    let timeout = tmr.read_timeout();

    if !cancel {
        return tmr
            .btm()
            .is_active()
            .then(|| get_time_left(Some(esdp), timeout) as u64);
    }

    let cncl_res = cancel_bif_timer(tmr, held);
    if cncl_res == 0 {
        return None;
    }

    let time_left = get_time_left(Some(esdp), timeout) as u64;

    if sid != esdp.no() {
        if cncl_res > 0 {
            queue_canceled_timer(esdp, sid, tmr);
        }
    } else {
        let srv = esdp
            .timer_service()
            .expect("the current scheduler owns a timer service");
        srv.btm_tree.tree().delete_timer(tmr);
        if cncl_res > 0 {
            TimerService::release_entry(tmr);
        }
        if tmr.hlt() {
            srv.hlt_delete_timer(esdp, tmr);
        } else {
            TimerService::cancel_tw_timer(esdp, tmr);
        }
    }

    Some(time_left)
}

/// Drops one timer of the exiting process's tree.
// Port of erts/emulator/beam/erl_hl_timer.c (exit_cancel_bif_timer), OTP-29.1.1.
fn exit_cancel_bif_timer(tmr: TimerPtr, esdp: &crate::ErtsSchedulerData) {
    let active = tmr.btm().cancel();
    let sid = tmr.sid();
    tmr.set_proc_tree_not_in_table();

    if active {
        drop(tmr.btm().take_buffer());

        if sid != esdp.no() {
            queue_canceled_timer(esdp, sid, tmr);
            return;
        }

        let srv = esdp
            .timer_service()
            .expect("the current scheduler owns a timer service");
        srv.btm_tree.tree().delete_timer(tmr);
        if tmr.hlt() {
            srv.hlt_delete_timer(esdp, tmr);
        } else {
            TimerService::cancel_tw_timer(esdp, tmr);
        }
    }
    TimerService::release_entry(tmr);
}

/// Cancel the exiting process's BIF timers by destroying its intrusive tree `btm`, whose
/// root a yielded walk keeps in `yield_state` with its position.
// Port of erts/emulator/beam/erl_hl_timer.c (erts_cancel_bif_timers), OTP-29.1.1.
pub(crate) fn erts_cancel_bif_timers(
    esdp: &crate::ErtsSchedulerData,
    btm: *mut arinsal_term::erl_hl_timer::ErtsBifTimers,
    reds: &mut isize,
    yield_state: &mut Option<BifTimerYieldState>,
) -> bool {
    let (mut bif_timers, mut cursor) = yield_state
        .as_ref()
        .map_or((btm, BifTimerYieldCursor::default()), |ys| {
            (ys.bif_timers(), ys.cursor())
        });
    *reds = BifTimerTree::new(&mut bif_timers).foreach_destroy_yielding(
        &mut cursor,
        *reds,
        |tmr, _reds| {
            exit_cancel_bif_timer(tmr, esdp);
            BTM_CANCEL_REDS
        },
    );
    if *reds > 0 {
        yield_state.take();
        true
    } else {
        if let Some(state) = yield_state {
            state.set(bif_timers, cursor);
        } else {
            *yield_state = Some(BifTimerYieldState::new(bif_timers, cursor));
        }
        false
    }
}

/// Holds the BIF timers aimed at `c_p`: each is canceled through the process's own tree,
/// whichever scheduler's wheel holds it, and its message and time left are kept in the
/// paused list; nested pauses only count. `held` is `c_p`'s BTM lock when the caller has it.
// Port of erts/emulator/beam/erl_hl_timer.c (erts_pause_bif_timers,
// add_bif_timer_to_worklist), OTP-29.1.1.
pub(crate) fn erts_pause_bif_timers(
    esdp: &crate::ErtsSchedulerData,
    c_p: &crate::Process,
    held: Option<&mut crate::BtmLock<'_>>,
) {
    #[cfg(debug_assertions)]
    assert!(c_p.lc_owns(crate::process_lock::ERTS_PROC_LOCK_MAIN));
    let pause = |btm: &mut crate::BtmLock<'_>| {
        let mut worklist = Vec::new();
        {
            let (tree, mut paused) = c_p.btm_fields(btm);
            if let Some(paused) = paused.get() {
                paused.inc();
                return;
            }
            paused.create();
            tree.for_each_timer(|tmr| worklist.push(tmr));
        }
        while let Some(tmr) = worklist.pop() {
            let sid = tmr.sid();
            let (_, mut paused) = c_p.btm_fields(btm);
            create_paused_bif_timer(tmr, paused.get().expect("created above"), esdp);
            access_btm(Some(tmr), sid, esdp, true, Some(&mut *btm));
        }
    };
    match held {
        Some(btm) => pause(btm),
        None => pause(&mut c_p.lock_btm()),
    }
}

/// The last resume re-arms the held timers with the time they had left, each with a fresh
/// reference, on the resuming scheduler.
// Port of erts/emulator/beam/erl_hl_timer.c (erts_resume_paused_bif_timers,
// destroy_paused_bif_timer), OTP-29.1.1.
pub(crate) fn erts_resume_paused_bif_timers(
    c_p: &mut crate::CP<'_>,
    esdp: &crate::ErtsSchedulerData,
) {
    let process = c_p.proc_ptr();
    #[cfg(debug_assertions)]
    assert!(process.lc_owns(crate::process_lock::ERTS_PROC_LOCK_MAIN));
    let mut btm = process.lock_btm();
    let (mut tree, mut paused) = process.btm_fields(&mut btm);
    let held = paused.get().expect("BIF timers were paused");
    if held.dec() > 0 {
        // Other suspends still active; leave them paused.
        return;
    }

    while let Some(PausedBifTimer {
        remaining,
        message,
        bp,
    }) = held.pop()
    {
        let tmo = remaining as i64;
        let timeout_pos = get_timeout_pos(erts_get_monotonic_time(esdp), tmo);

        // Lifted from setup_bif_timer.
        let reference = crate::natives::erl_bif_unique::erts_sched_make_ref_in_buffer(esdp, c_p);
        let refn = reference
            .local_ref_numbers()
            .expect("erts_sched_make_ref_in_buffer returns an ordinary local reference");
        let create_timer: ErtsCreateTimerFunc = if tmo < TIMER_WHEEL_MSEC {
            create_tw_timer
        } else {
            create_hl_timer
        };
        let tmr = create_timer(
            esdp,
            timeout_pos,
            tmo < BIF_TIMER_SHORT_TIME,
            ErtsTmrType::Bif { msg: message, refn },
            Term::from(process.pid()),
        );
        tree.insert(tmr.btm_mut());
        tmr.set_bif_receiver(process.inc_refc());
        drop(bp);
    }

    paused.destroy();
}

// Port of erts/emulator/beam/erl_hl_timer.c (erts_destroy_paused_bif_timers), OTP-29.1.1.
pub(crate) fn erts_destroy_paused_bif_timers(c_p: &crate::Process) {
    let mut btm = c_p.lock_btm();
    c_p.btm_fields(&mut btm).1.destroy();
}

/// `func(timeout_pos, arg)` for every callback timer of every normal scheduler whose callback
/// is `tclbk`. The caller blocks thread progress.
// Port of erts/emulator/beam/erl_hl_timer.c (erts_debug_callback_timer_foreach), OTP-29.1.1.
pub(crate) fn erts_debug_callback_timer_foreach(
    tclbk: crate::TimerCallback,
    mut func: impl FnMut(u64, *mut c_void),
) {
    assert!(
        arinsal_thr_progress::erts_thr_progress_is_blocking(),
        "Not blocking thread progress"
    );
    for esdp in crate::sched_data_key::erts_normal_schedulers() {
        if let (Some(service), Some(wheel)) = (esdp.timer_service(), esdp.timer_wheel()) {
            service.debug_callback_timer_foreach(wheel, tclbk, &mut func);
        }
    }
}

/// `erts_print_bif_timer_info(to, to_arg)`: the `=timer` sections of every normal
/// scheduler's BIF timer tree, written only into a crash dump.
// Port of erts/emulator/beam/erl_hl_timer.c (erts_print_bif_timer_info), OTP-29.1.1.
pub(crate) fn erts_print_bif_timer_info(to: &mut impl std::io::Write) {
    assert!(
        crate::erl_crash_dump::erts_is_crash_dumping(),
        "Not crash dumping"
    );
    // `ERTS_MONOTONIC_TO_CLKTCKS(erts_get_monotonic_time(NULL))`.
    let now = (crate::erl_time_sup::erts_get_monotonic_time_opt(None) as u64) / 1_000_000;
    for esdp in crate::sched_data_key::erts_normal_schedulers() {
        if let Some(service) = esdp.timer_service() {
            service.btm_tree_print(now, to);
        }
    }
}

impl crate::CP<'_> {
    /// `erts_cancel_proc_timer(c_p)`: swap the word to `ERTS_PTMR_NONE`, leave the receive,
    /// then release the timer on `c_p`'s own scheduler (`continue_cancel_ptimer`: a live one
    /// through its owner, a paused one by its reference). A fired timer has nothing left.
    // Port of erts/emulator/beam/erl_hl_timer.c:2832 (erts_cancel_proc_timer), OTP-29.1.1.
    pub(crate) fn erts_cancel_proc_timer(&mut self) {
        use arinsal_term::pflags::{F_INSLPQUEUE, F_TIMO};
        let tval = self.process().receive_timer().swap(0, Ordering::AcqRel) & !PTMR_TAGS;
        self.heap_mut().abi.flags &= !(F_INSLPQUEUE | F_TIMO);
        if tval == 0 || tval == PTMR_TIMEDOUT {
            return;
        }
        crate::erts_proc_sched_data(self, |_, esdp| continue_cancel_ptimer(esdp, tval))
            .expect("the receiver cancels its timer on a scheduler thread");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::unique::ordinary_ref_words;
    use arinsal_term::message::OwnedSignal;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Barrier, Mutex, mpsc};

    struct DropMessage(Arc<AtomicBool>);

    impl Drop for DropMessage {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    type Deliveries = Mutex<Vec<(u64, Option<u64>)>>;

    struct ObservedMessage {
        id: u64,
        deliveries: Arc<Deliveries>,
    }
    arinsal_term::magic_payload!(
        DropMessage => drop_canceled_timer_message,
        ObservedMessage => drop_expired_timer_message,
    );

    impl Drop for ObservedMessage {
        fn drop(&mut self) {
            let root = crate::erts_get_scheduler_data(|esdp| {
                esdp.timer_service()
                    .unwrap()
                    .yielding
                    .root
                    .get()
                    .map(|t| t.refn_value())
            })
            .flatten();
            self.deliveries.lock().unwrap().push((self.id, root));
        }
    }

    /// A BIF timer to a pid, with the receiver tree's reference but no `receiver.proc`.
    fn insert_to_process(
        esdp: &crate::ErtsSchedulerData,
        refn: u64,
        deadline: u64,
        payload: impl arinsal_term::MagicPayload,
    ) -> TimerPtr {
        let mut heap = arinsal_term::VecHeap::new();
        let message = arinsal_term::TermBuilder::new(&mut heap)
            .magic_ref(arinsal_term::MagicBin::new(payload));
        // A pid receiver whose `receiver.proc` is not set.
        create_tw_timer(
            esdp,
            deadline,
            false,
            ErtsTmrType::Bif {
                msg: message,
                refn: ordinary_ref_words(refn),
            },
            Term::from(crate::Pid::new(0, 0)),
        )
    }

    /// A BIF timer to a registered name: no receiver process is needed.
    fn insert(wheel: &TimerTest, refn: u64, deadline: u64) -> TimerPtr {
        let tmo = deadline.saturating_sub(wheel.now()) as i64;
        let create_timer: ErtsCreateTimerFunc = if tmo < TIMER_WHEEL_MSEC {
            create_tw_timer
        } else {
            create_hl_timer
        };
        let mut heap = arinsal_term::VecHeap::new();
        let message = arinsal_term::TermBuilder::new(&mut heap)
            .magic_ref(arinsal_term::MagicBin::new(wheel.observed_message(refn)));
        create_timer(
            wheel.esdp,
            deadline,
            tmo < BIF_TIMER_SHORT_TIME,
            ErtsTmrType::Bif {
                msg: message,
                refn: ordinary_ref_words(refn),
            },
            Term::atom(arinsal_term::Atom(1)),
        )
    }

    #[test]
    fn rb_tree_insert_delete_fixups_preserve_invariants() {
        let wheel = test_wheel(0);
        let mut keys: Vec<u64> = (1..=2_000).collect();
        let mut seed = 0x1234_5678_u64;
        for i in (1..keys.len()).rev() {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            keys.swap(i, seed as usize % (i + 1));
        }
        for key in &keys {
            insert(&wheel, refn(*key), TIMER_WHEEL_MSEC as u64 + *key);
            wheel.service().time_tree.validate();
        }
        for key in keys {
            wheel.cancel(refn(key)).expect("timer remains in the tree");
            wheel.service().time_tree.validate();
        }
        similar_asserts::assert_eq!(wheel.service().time_tree.root(), None);
        similar_asserts::assert_eq!(thread_progress(), 2_000);
    }

    // Let the owner's real later-op list reach a reclamation point, then process it.
    fn thread_progress() -> usize {
        crate::erts_get_scheduler_data(|esdp| {
            let managed = &esdp.thr_progress_data;
            let target = crate::thr_progress::erts_thr_progress_later(managed);
            while !crate::thr_progress::has_reached_value(target) {
                crate::thr_progress::scheduler_progress(managed);
            }
            drain_cleanup_ops(esdp)
        })
        .unwrap()
    }

    fn pending_cleanup_ops(esdp: &crate::ErtsSchedulerData) -> usize {
        crate::thr_progress::raw::aux_work_later_ref(esdp.aux_work_data.later_cell()).list_len()
    }

    fn drain_cleanup_ops(esdp: &crate::ErtsSchedulerData) -> usize {
        use crate::thr_progress::{LaterOpHandle, handle_thr_prgr_later_op};
        let count = pending_cleanup_ops(esdp);
        let current = crate::thr_progress::current_value();
        loop {
            match handle_thr_prgr_later_op(
                esdp.aux_work_data.later_cell(),
                current,
                &esdp.ssi.aux_work,
            ) {
                LaterOpHandle::Empty => return count,
                LaterOpHandle::More => {}
                LaterOpHandle::Waiting => panic!("cleanup is still waiting for thread progress"),
            }
        }
    }

    /// `btm.refn` of the BIF timer made with reference number `n`.
    const fn refn(n: u64) -> u64 {
        n
    }

    struct TimerTest {
        scheduler: &'static crate::Scheduler,
        esdp: &'static crate::ErtsSchedulerData,
        deliveries: Arc<Deliveries>,
    }

    impl std::ops::Deref for TimerTest {
        type Target = TimerService;

        fn deref(&self) -> &Self::Target {
            self.service()
        }
    }

    impl TimerTest {
        fn observed_message(&self, id: u64) -> ObservedMessage {
            ObservedMessage {
                id,
                deliveries: self.deliveries.clone(),
            }
        }

        fn take_deliveries(&self) -> Vec<(u64, Option<u64>)> {
            std::mem::take(&mut *self.deliveries.lock().unwrap())
        }

        fn service(&self) -> &'static TimerService {
            self.esdp.timer_service().unwrap()
        }

        fn wheel(&self) -> &TimerWheel {
            self.esdp.timer_wheel().unwrap()
        }

        fn now(&self) -> u64 {
            self.esdp.last_monotonic_time.get() / 1_000_000
        }

        fn bump_timers(&self, now: u64) {
            self.esdp.last_monotonic_time.set(now * 1_000_000);
            self.wheel().bump_timers(now as i64);
        }

        /// The ticks from the manual clock to the position of an active timer that
        /// `access_btm` finds (and cancels). `access_btm` reads the real clock for its own
        /// time left and aborts if that is behind `last_monotonic_time`, so the manual
        /// clock is set aside around the call.
        fn access(&self, id: u64, cancel: bool) -> Option<u64> {
            let tmr = self.service().lookup_bif_timer(ordinary_ref_words(id))?;
            let left = tmr.read_timeout() - self.now();
            let manual = self.esdp.last_monotonic_time.replace(0);
            let found = access_btm(Some(tmr), self.esdp.no(), self.esdp, cancel, None);
            self.esdp.last_monotonic_time.set(manual);
            found.map(|_| left)
        }

        fn cancel(&self, id: u64) -> Option<u64> {
            self.access(id, true)
        }

        fn remaining(&self, id: u64) -> Option<u64> {
            self.access(id, false)
        }

        fn cleanup_canceled(&self, timer: TimerPtr) {
            self.service().cleanup_canceled(self.esdp, timer);
        }

        fn has_timers(&self) -> bool {
            self.service().has_timers(self.wheel())
        }
    }

    /// The scheduler of the runtime after `erl_init`; the test thread plays its scheduler
    /// threads. The other managed threads `erts_start_schedulers` starts are the poll threads
    /// (erl_process.c erts_start_schedulers -> poll_thread), started here as erts does, so
    /// thread-progress registration completes.
    fn test_scheduler(workers: usize) -> &'static crate::Scheduler {
        static POLL_THREADS: std::sync::Once = std::sync::Once::new();
        let scheduler = crate::boot::test_scheduler_unstarted(workers);
        POLL_THREADS.call_once(|| {
            crate::check_io::erts_start_poll_threads(&arinsal_alloc::ethread::EthrThrOpts {
                detached: true,
                ..Default::default()
            })
        });
        scheduler
    }

    fn test_wheel(worker: usize) -> TimerTest {
        let scheduler = test_scheduler(worker + 1);
        let esdp = crate::sched_data_key::erts_scheduler_ix(worker);
        init_test_time_sup(esdp);
        std::thread::scope(|scope| {
            park_other_managed_threads(scope, &[worker + 1]);
            register_stand_in(worker + 1);
        });
        crate::sched_data_key::set_sched_data(esdp);
        TimerTest {
            scheduler,
            esdp,
            deliveries: Arc::default(),
        }
    }

    /// The clock is read for the timers armed since the last time when the scheduler settles them
    /// or the list is full, for each that is still armed, and never for an earlier moment.
    #[test]
    fn unread_deadlines_are_settled_together() {
        let wheel = test_wheel(0);
        let esdp = wheel.esdp;
        let list = UnreadDeadlines::new();
        let arm = |tmo: u32| {
            let timer = TimerPtr::tw_timer_alloc();
            timer.arm_tw_unread(esdp, tmo);
            list.push(esdp, timer);
            timer
        };
        let from = |moment| move |tmo: u32| get_timeout_pos(moment, i64::from(tmo));
        let start = from(erts_get_monotonic_time(esdp));

        let timers = [100, 50, 5000].map(|tmo| (arm(tmo), tmo));
        for (timer, tmo) in timers {
            similar_asserts::assert_eq!(timer.unread_tmo(), Some(tmo));
        }
        timers[1].0.clear_tw_deadline();
        list.settle(esdp);
        for (timer, tmo) in [timers[0], timers[2]] {
            similar_asserts::assert_eq!(timer.unread_tmo(), None);
            assert!(timer.tw_deadline() >= start(tmo));
        }
        similar_asserts::assert_eq!(timers[1].0.tw_deadline(), 0);

        let full: Vec<_> = (1..=UnreadDeadlines::LEN as u32)
            .map(|tmo| (arm(tmo), tmo))
            .collect();
        for &(timer, tmo) in &full {
            similar_asserts::assert_eq!(timer.unread_tmo(), None);
            assert!(timer.tw_deadline() >= start(tmo));
        }
        let next = arm(7);
        similar_asserts::assert_eq!(next.unread_tmo(), Some(7));
        for (timer, _) in timers.into_iter().chain(full).chain([(next, 7)]) {
            timer.destroy();
        }
    }

    /// `ssi->event = erts_tse_fetch(); erts_tse_return(ssi->event)`, as the scheduler thread
    /// funcs do before they register with thread progress.
    fn fetch_ssi_event(ssi: &crate::ssi::ErtsSchedulerSleepInfo) {
        ssi.set_event(arinsal_thr_progress::ethread::erts_tse_fetch());
        arinsal_thr_progress::ethread::erts_tse_return(ssi.event());
    }

    fn init_test_time_sup(esdp: &crate::ErtsSchedulerData) {
        // These wheel walks use exact ticks on a manually advanced clock.
        let wheel = Box::leak(Box::new(TimerWheel::new(0)));
        esdp.timer_wheel.set(Some(wheel));
        esdp.next_tmo_ref
            .set(Some(crate::twheel::erts_get_next_timeout_reference(wheel)));
        let service = erts_create_timer_service(crate::thr_progress::current_value());
        esdp.timer_service.set(Some(service));
    }

    /// Register this thread as the managed thread with aux-work TID `tid`, passing what
    /// `sched_thread_func` (`esdp->thr_progress_data`) or `aux_thread` (no esdp, preferred
    /// wakeup) pass: later cleanup ops ask `erts_thr_prgr_data(awdp->esdp)` for the wakeup.
    // Port of erts/emulator/beam/erl_process.c (sched_thread_func, aux_thread), OTP-29.1.1.
    fn register_stand_in(tid: usize) -> &'static crate::thr_progress::ErtsThrPrgrData {
        let ssi = &crate::ssi::aligned_sched_sleep_info()[tid];
        fetch_ssi_event(ssi);
        let esdp = (1..=crate::erl_process::erts_no_schedulers())
            .contains(&tid)
            .then(|| crate::sched_data_key::erts_scheduler_ix(tid - 1));
        crate::ssi::raw::register_managed(
            ssi,
            esdp.map(|esdp| (&esdp.thr_progress_data, tid)),
            esdp.is_none(),
        )
    }

    fn park_other_managed_threads<'scope, 'env>(
        scope: &'scope std::thread::Scope<'scope, 'env>,
        active: &[usize],
    ) {
        for tid in 0..crate::ssi::aligned_sched_sleep_info().len() {
            if !active.contains(&tid) {
                scope.spawn(move || {
                    let managed = register_stand_in(tid);
                    // erl_process.c:3576-3579 (scheduler_wait).
                    crate::thr_progress::erts_thr_progress_active(managed, false);
                    crate::thr_progress::erts_thr_progress_prepare_wait(managed);
                });
            }
        }
    }

    #[test]
    fn remote_cancellation_waits_for_queue_progress_and_timer_reclamation_progress() {
        let _scheduler = test_scheduler(2);
        let esdp = crate::sched_data_key::erts_scheduler_ix(0);
        init_test_time_sup(esdp);
        crate::sched_data_key::set_sched_data(esdp);
        let freed = Arc::new(AtomicBool::new(false));
        let timer_id = refn(77);
        let service = esdp.timer_service().unwrap();
        insert_to_process(esdp, timer_id, 100, DropMessage(Arc::clone(&freed)));
        let timer = service
            .lookup_bif_timer(ordinary_ref_words(timer_id))
            .expect("inserted timer");
        let timer_word = timer.to_word();
        // Each process stays alive until both have cancelled: a process that exits first
        // cancels its own timer (erl_hl_timer.c erts_cancel_proc_timers via erts_do_exit_process),
        // and the peer's cancel_timer then returns false in erts too.
        use arinsal_test_child::CommandExt as _;
        let reference = arinsal_test_child::timeout()
            .args([
                "60",
                "erl",
                "+S",
                "2:2",
                "-noshell",
                "-eval",
                "Parent=self(), A=spawn_opt(fun() -> receive {peer,B} -> R=erlang:send_after(60000,self(),tick), B!{timer,self(),R}, receive {timer,_,Other} -> C=erlang:cancel_timer(Other), Parent!{done,is_reference(R),is_integer(C)}, receive stop -> ok end end end end,[{scheduler,1}]), B=spawn_opt(fun() -> receive {peer,A} -> R=erlang:send_after(60000,self(),tick), A!{timer,self(),R}, receive {timer,_,Other} -> C=erlang:cancel_timer(Other), Parent!{done,is_reference(R),is_integer(C)}, receive stop -> ok end end end end,[{scheduler,2}]), A!{peer,B}, B!{peer,A}, D1=receive {done,X1,Y1}->{X1,Y1} end, D2=receive {done,X2,Y2}->{X2,Y2} end, A!stop, B!stop, io:format(\"~tp\",[lists:sort([D1,D2])]), halt().",
            ])
            .output_polled();
        match reference {
            Ok(output) if output.status.success() => {
                similar_asserts::assert_eq!(
                    String::from_utf8_lossy(&output.stdout).trim(),
                    "[{true,true},{true,true}]"
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("OTP differential unavailable: erl is not on PATH");
            }
            other => panic!("OTP cross-scheduler cancel_timer probe failed: {other:?}"),
        }

        let barrier = Arc::new(Barrier::new(2));
        let target = std::sync::atomic::AtomicU64::new(0);
        let (ready_tx, ready_rx) = mpsc::channel();
        std::thread::scope(|scope| {
            park_other_managed_threads(scope, &[1, 2]);
            let queue_ref = &service.canceled_queue;
            let barrier_ref = Arc::clone(&barrier);
            let freed_ref = &freed;
            let target_ref = &target;
            scope.spawn(move || {
                let managed = register_stand_in(2);
                let timer = TimerPtr::from_word(timer_word);
                // No `receiver.proc`: canceled, with no tree reference to hand over.
                similar_asserts::assert_eq!(timer.read_timeout(), 100);
                similar_asserts::assert_eq!(cancel_bif_timer(timer, None), -1);
                assert!(freed_ref.load(Ordering::SeqCst));
                raw::cq_enqueue(queue_ref, timer, -1);
                ready_tx.send(()).unwrap();
                for _ in 0..8 {
                    barrier_ref.wait();
                    let target = target_ref.load(Ordering::SeqCst);
                    while crate::thr_progress::current_value() < target {
                        crate::thr_progress::scheduler_progress(managed);
                        std::thread::yield_now();
                    }
                    barrier_ref.wait();
                }
            });

            let managed = register_stand_in(1);
            ready_rx.recv().unwrap();
            let handle = || {
                handle_canceled_queue(
                    &service.canceled_queue,
                    service,
                    managed,
                    true,
                    100,
                    |timer| service.cleanup_canceled(esdp, timer),
                )
            };
            let first = handle();

            let mut last_need_thr_progress = first.need_thr_progress;
            // erl_thr_progress.c: only the leader advances the value, once every other managed
            // thread confirmed it, and erts schedulers keep updating until it does. A round
            // with a fixed number of updates can end with the leader done before the other
            // thread confirmed, so each round runs until the value moved two steps.
            for _ in 0..8 {
                target.store(crate::thr_progress::later_value(), Ordering::SeqCst);
                barrier.wait();
                while crate::thr_progress::current_value() < target.load(Ordering::SeqCst) {
                    crate::thr_progress::scheduler_progress(managed);
                    std::thread::yield_now();
                }
                barrier.wait();
                last_need_thr_progress = handle().need_thr_progress;
            }
            assert!(first.need_thr_progress);
            assert!(!last_need_thr_progress);
        });
        assert!(freed.load(Ordering::SeqCst));
        // The timer remains addressable with refc zero until the scheduled later-op runs.
        similar_asserts::assert_eq!(pending_cleanup_ops(esdp), 1);
        similar_asserts::assert_eq!(TimerPtr::from_word(timer_word).get().references(), 0);
        similar_asserts::assert_eq!(drain_cleanup_ops(esdp), 1);
        similar_asserts::assert_eq!(pending_cleanup_ops(esdp), 0);
    }

    fn drain(wheel: &TimerTest, now: u64) -> Vec<u64> {
        wheel.take_deliveries();
        wheel.bump_timers(now);
        wheel
            .take_deliveries()
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    }

    fn bump(wheel: &TimerTest, now: u64) -> Vec<u64> {
        let mut ids = Vec::new();
        loop {
            ids.extend(drain(wheel, now));
            if wheel.wheel().next_timeout_time() as u64 > now || !wheel.has_timers() {
                return ids;
            }
        }
    }

    #[test]
    fn deadlines_and_cancel() {
        let wheel = test_wheel(0);
        insert(&wheel, refn(1), 1);
        insert(&wheel, refn(2), 257);
        insert(&wheel, refn(3), 65_537);
        similar_asserts::assert_eq!(wheel.cancel(refn(3)), Some(65_537));
        similar_asserts::assert_eq!(bump(&wheel, 1), [refn(1)]);
        similar_asserts::assert_eq!(wheel.remaining(refn(2)), Some(256));
        similar_asserts::assert_eq!(bump(&wheel, 256), Vec::<u64>::new());
        similar_asserts::assert_eq!(bump(&wheel, 257), [refn(2)]);
    }

    #[test]
    fn bif_timer_queues_its_existing_buffer_on_a_message_reference() {
        let wheel = test_wheel(0);
        let pid = wheel.scheduler.spawn().unwrap();
        let process = crate::erl_process::erts_proc_lookup_raw_inc_refc(pid).unwrap();
        let mut heap = arinsal_term::VecHeap::new();
        let message = Term::local_ref(&mut heap, ordinary_ref_words(refn(2)));
        let timer = create_tw_timer(
            wheel.esdp,
            10,
            true,
            ErtsTmrType::Bif {
                msg: message,
                refn: ordinary_ref_words(refn(1)),
            },
            Term::from(pid),
        );
        {
            let process = process.ptr();
            let mut btm = process.lock_btm();
            process.bif_timers(&mut btm).insert(timer.btm_mut());
            timer.set_bif_receiver(process.inc_refc());
        }
        let copied = timer.btm().message();
        assert_ne!(copied, message);
        drop(heap);

        wheel.bump_timers(10);
        let mut node: OwnedSignal<crate::Event> = {
            let mut main = process.lock_main();
            crate::CP::new(&process, &mut main)
                .msgq()
                .unlink_at_save()
                .expect("timer message")
        };
        similar_asserts::assert_eq!(node.from(), Term::atom(atoms::CLOCK_SERVICE));
        assert!(node.fragment_words().is_none());
        let words = node.message_words();
        similar_asserts::assert_eq!(words.token, Term::atom(atoms::UNDEFINED));
        similar_asserts::assert_eq!(words.term, copied);
        assert!(words.has_heap_frag());
        similar_asserts::assert_eq!(
            words.term.local_ref_numbers(),
            Some(ordinary_ref_words(refn(2)))
        );
    }

    #[test]
    fn read_timer_ignores_a_canceled_timer_awaiting_owner_cleanup() {
        let wheel = test_wheel(0);
        insert_to_process(wheel.esdp, refn(1), 10, wheel.observed_message(1));
        let index = wheel.lookup_bif_timer(ordinary_ref_words(refn(1))).unwrap();
        assert!(index.btm().cancel());

        similar_asserts::assert_eq!(wheel.remaining(refn(1)), None);
        wheel.cleanup_canceled(index);
        similar_asserts::assert_eq!(thread_progress(), 1);
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (timer_pre_dec_refc, hl_timer_dec_refc), OTP-29.1.1:
    // the process-tree reference keeps a timer the wheel no longer holds.
    #[test]
    fn process_tree_reference_keeps_the_timer_after_wheel_removal() {
        // A BIF timer: in `btm_tree` by its reference until the cancel takes it out.
        let id = refn(1);
        let wheel = test_wheel(0);
        insert_to_process(wheel.esdp, id, 10, wheel.observed_message(1));
        let index = wheel.lookup_bif_timer(ordinary_ref_words(id)).unwrap();

        similar_asserts::assert_eq!(wheel.cancel(id), Some(10));
        similar_asserts::assert_eq!(wheel.lookup_bif_timer(ordinary_ref_words(id)), None);
        similar_asserts::assert_eq!(thread_progress(), 0);
        // exit_cancel_bif_timer: the process tree drops the last reference and schedules the
        // destroy itself.
        similar_asserts::assert_eq!(index.get().references(), 1);
        TimerService::release_entry(index);
        similar_asserts::assert_eq!(thread_progress(), 1);
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (erts_pause_bif_timers, create_paused_bif_timer,
    // access_btm), OTP-29.1.1: every timer of the tree gets a paused copy, then each active one
    // is canceled and leaves the tree; one whose timeout won the state CAS stays.
    #[test]
    fn pause_copies_every_timer_and_cancels_the_active_ones() {
        let wheel = test_wheel(0);
        let pid = wheel.scheduler.spawn().unwrap();
        let process = crate::erl_process::erts_proc_lookup_raw_inc_refc(pid).unwrap();
        let process = process.ptr();
        let now = crate::erl_time_sup::erts_get_monotonic_time(wheel.esdp) / 1_000_000;
        let timers = (1..=5u64)
            .map(|key| {
                let mut heap = arinsal_term::VecHeap::new();
                let msg = Term::local_ref(&mut heap, ordinary_ref_words(refn(100 + key)));
                let tmr = create_tw_timer(
                    wheel.esdp,
                    now + 10_000 * key,
                    false,
                    ErtsTmrType::Bif {
                        msg,
                        refn: ordinary_ref_words(refn(key)),
                    },
                    Term::from(pid),
                );
                let mut btm = process.lock_btm();
                process.bif_timers(&mut btm).insert(tmr.btm_mut());
                tmr.set_bif_receiver(process.inc_refc());
                tmr
            })
            .collect::<Vec<_>>();
        assert!(timers[2].btm().time_out());

        let main = process.lock_main();
        erts_pause_bif_timers(wheel.esdp, &process, None);
        erts_pause_bif_timers(wheel.esdp, &process, None);
        drop(main);

        for key in 1..=5u64 {
            // The canceled timers left this scheduler's `btm_tree` too.
            similar_asserts::assert_eq!(
                wheel
                    .lookup_bif_timer(ordinary_ref_words(refn(key)))
                    .is_some(),
                key == 3
            );
        }
        let mut btm = process.lock_btm();
        let (tree, mut paused) = process.btm_fields(&mut btm);
        similar_asserts::assert_eq!(tree.len(), 1);
        let paused = paused.get().expect("paused list");
        similar_asserts::assert_eq!(paused.dec(), 1);
        let mut copies = Vec::new();
        while let Some(held) = paused.pop() {
            let words = held.message.local_ref_numbers().expect("copied message");
            let key = (1..=5u64)
                .find(|key| ordinary_ref_words(refn(100 + key)) == words)
                .expect("a message of one of the timers");
            assert!(held.remaining > 10_000 * key - 5_000 && held.remaining <= 10_000 * key + 1);
            copies.push(key);
        }
        copies.sort_unstable();
        similar_asserts::assert_eq!(copies, [1, 2, 3, 4, 5]);
    }

    #[test]
    fn bif_timers_are_found_by_reference_until_they_time_out() {
        let wheel = test_wheel(0);
        let ids = [5u64, 1, 9, 3, 7].map(refn);
        for (n, id) in ids.iter().enumerate() {
            insert(&wheel, *id, 10 + n as u64);
        }
        for id in ids {
            similar_asserts::assert_eq!(
                wheel
                    .lookup_bif_timer(ordinary_ref_words(id))
                    .map(|t| t.refn_value()),
                Some(id)
            );
        }
        similar_asserts::assert_eq!(wheel.bif_timer_messages().len(), 5);
        similar_asserts::assert_eq!(drain(&wheel, 11), [ids[0], ids[1]]);
        similar_asserts::assert_eq!(wheel.lookup_bif_timer(ordinary_ref_words(ids[0])), None);
        similar_asserts::assert_eq!(wheel.remaining(ids[2]), Some(1));
        similar_asserts::assert_eq!(wheel.bif_timer_messages().len(), 3);
        similar_asserts::assert_eq!(thread_progress(), 2);
    }

    #[test]
    fn timeout_callback_retires_the_bif_timer_before_cancel() {
        let wheel = test_wheel(0);
        insert(&wheel, refn(1), 1);
        similar_asserts::assert_eq!(drain(&wheel, 1), [refn(1)]);
        assert!(wheel.cancel(refn(1)).is_none());
        assert!(!wheel.has_timers());
    }

    #[test]
    fn time_tree_timers_fire_through_the_service_timer_in_order() {
        let wheel = test_wheel(0);
        let deadline = TIMER_WHEEL_MSEC as u64 + 100;
        for id in (1..=3).map(refn) {
            insert(&wheel, id, deadline);
        }
        insert(&wheel, refn(4), deadline + 5);
        insert(&wheel, refn(5), 50);
        similar_asserts::assert_eq!(
            (1..=5)
                .map(refn)
                .filter(|&id| wheel
                    .lookup_bif_timer(ordinary_ref_words(id))
                    .unwrap()
                    .hlt())
                .count(),
            4
        );
        similar_asserts::assert_eq!(wheel.cancel(refn(2)), Some(deadline));
        similar_asserts::assert_eq!(bump(&wheel, 50), [refn(5)]);
        assert!(wheel.wheel().check_next_timeout_time(|| 50) as u64 <= deadline * 1_000_000);
        similar_asserts::assert_eq!(bump(&wheel, deadline - 1), Vec::<u64>::new());
        similar_asserts::assert_eq!(bump(&wheel, deadline), [refn(3), refn(1)]);
        similar_asserts::assert_eq!(wheel.remaining(refn(4)), Some(5));
        similar_asserts::assert_eq!(bump(&wheel, deadline + 5), [refn(4)]);
        assert!(!wheel.has_timers());
        assert!(!wheel.service_timer.is_active());
    }

    #[test]
    fn deleting_a_same_time_representative_promotes_the_last_list_timer() {
        let wheel = test_wheel(0);
        let deadline = TIMER_WHEEL_MSEC as u64 + 100;
        for id in 1..=3 {
            insert(&wheel, refn(id), deadline);
        }

        wheel.cancel(refn(1)).expect("representative is active");
        wheel.time_tree.validate();
        similar_asserts::assert_eq!(
            wheel.next_timeout.get().map(|timer| timer.refn_value()),
            Some(refn(3))
        );
        similar_asserts::assert_eq!(
            wheel.time_tree.smallest().map(|timer| timer.refn_value()),
            Some(refn(3))
        );

        similar_asserts::assert_eq!(drain(&wheel, deadline), [refn(2), refn(3)]);
        assert!(wheel.time_tree.root().is_none());
        similar_asserts::assert_eq!(thread_progress(), 3);
    }

    #[test]
    fn same_time_time_tree_yields_after_one_hundred_before_the_representative() {
        let wheel = test_wheel(0);
        let deadline = TIMER_WHEEL_MSEC as u64 + 100;
        for id in 1..=205 {
            insert(&wheel, refn(id), deadline);
        }

        wheel.bump_timers(deadline);
        let deliveries = wheel.take_deliveries();
        let fired: Vec<_> = deliveries.iter().map(|&(id, _)| id).collect();
        similar_asserts::assert_eq!(fired, (2..=205).chain([1]).map(refn).collect::<Vec<_>>(),);
        assert!(
            deliveries.contains(&(refn(102), Some(refn(1)))),
            "next service callback sees the yielded representative"
        );
        assert!(wheel.yielding.root.get().is_none());
        assert!(wheel.next_timeout.get().is_none());
        assert!(!wheel.service_timer.is_active());
        similar_asserts::assert_eq!(thread_progress(), 205);
    }

    #[test]
    fn a_large_bump_yields_and_continues_in_order() {
        let wheel = test_wheel(0);
        let deadline = 16_384 + 123;
        for id in (1..=20_050).map(refn) {
            insert(&wheel, id, deadline);
        }
        let mut ids = drain(&wheel, deadline);
        assert!(ids.len() < 20_050);
        assert!(wheel.wheel().next_timeout_time() as u64 <= deadline);
        ids.extend(bump(&wheel, deadline));
        similar_asserts::assert_eq!(ids, (1..=20_050).map(refn).collect::<Vec<_>>());
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (access_btm), OTP-29.1.1: a timer whose
    // timeout started cannot be canceled or read, even before its timeout has run.
    #[test]
    fn a_triggered_timer_is_no_longer_cancelable() {
        let wheel = test_wheel(0);
        insert(&wheel, refn(1), 5);
        insert(&wheel, refn(2), 5);
        similar_asserts::assert_eq!(drain(&wheel, 5), [refn(1), refn(2)]);
        assert!(wheel.cancel(refn(2)).is_none());
        similar_asserts::assert_eq!(wheel.remaining(refn(2)), None);
        assert!(!wheel.has_timers());
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (schedule_tw_timer_destroy,
    // scheduled_tw_timer_destroy), OTP-29.1.1: each timer is its own allocation, freed by a
    // later-op only after thread progress, never reused while a reader may still hold it.
    #[test]
    fn timers_are_freed_by_a_later_op_after_timeout_and_cancel() {
        let wheel = test_wheel(0);
        for round in 0..10u64 {
            for id in 0..100 {
                let id = refn(round * 1000 + id);
                insert(&wheel, id, round * 10 + 5);
            }
            for id in 0..50 {
                wheel.cancel(refn(round * 1000 + id));
            }
            similar_asserts::assert_eq!(bump(&wheel, round * 10 + 5).len(), 50);
            similar_asserts::assert_eq!(thread_progress(), 100);
        }
        assert!(!wheel.has_timers());
    }
}
