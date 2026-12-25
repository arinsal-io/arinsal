//! The receive timer of a process, `common.timer` of the process: set from the term of an `after`
//! clause, parked and re-armed by the next receive, canceled, and paused and resumed with the
//! process's suspends.
//!
//! Port of erts/emulator/beam/erl_hl_timer.c (erts_set_proc_timer_term,
//! erts_set_proc_timer_uword, set_proc_timer_common, erts_cancel_proc_timer,
//! erts_pause_proc_timer, erts_resume_paused_proc_timer, create_paused_proc_timer),
//! OTP-29.1.1.

use super::cancel::continue_cancel_ptimer;
use super::create::{ErtsCreateTimerFunc, ErtsTmrType, create_hl_timer, create_tw_timer};
use super::paused_bif_timer::time_left_for_timer_in_msec;
use super::raw::TimerPtr;
use super::timeout_pos::{BIF_TIMER_SHORT_TIME, get_timeout_pos, parse_timeout_pos};
use super::{PTMR_NONE, PTMR_PARKED, PTMR_TAGS, PTMR_TIMEDOUT};
use crate::erl_time_sup::erts_get_monotonic_time;
use crate::twheel::TIMER_WHEEL_MSEC;
use arinsal_term::Term;
use std::sync::atomic::Ordering;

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
    ///
    /// Unlike erts, a timer that was due when it was paused is set for the next tick. erts sets
    /// it for no time at all, which only raises `F_TIMO`: the mark of a wait without a timer, so
    /// that the receive never times out.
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
        self.erts_set_proc_timer_uword(tmo.max(1));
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
        debug_assert!(tmo != 0 && tmo >> 32 == 0);
        let tmo = tmo as i64;
        crate::erts_proc_sched_data(self, |c_p, esdp| {
            let timeout_pos = get_timeout_pos(erts_get_monotonic_time(esdp), tmo);
            c_p.set_proc_timer_common(esdp, tmo, timeout_pos, tmo < BIF_TIMER_SHORT_TIME);
        })
        .expect("a suspended process resumes on a scheduler thread");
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
