//! The scheduler's timer service on top of its timer wheel.
//!
//! Port of erts/emulator/beam/erl_hl_timer.c (the timer service: `ErtsHLTimerService` with its
//! wheel timers, the time tree of timers too far ahead for the wheel and the service timer that
//! fires the earliest of them; process, port, callback and BIF timers: creation, cancel, expiry,
//! pause and resume), OTP-29.1.1. The wheel itself is [`crate::twheel`] (time.c), the BIFs and
//! their answers are in [`crate::natives::erl_hl_timer`].

mod cancel;
mod cq;
mod create;
mod expiry;
mod raw;
mod service;
#[cfg(test)]
mod tests;
mod time_tree;
mod timeout_pos;

use std::ffi::c_void;
use std::sync::atomic::Ordering;

use crate::twheel::TIMER_WHEEL_MSEC;

pub(crate) use service::{
    TimerReceiverId, TimerService, erts_create_timer_service, erts_debug_callback_timer_foreach,
};

use super::erts_notify_canceled_timer;
use crate::drv::Port;
use crate::erl_time_sup;
use crate::erl_time_sup::erts_get_monotonic_time;
use arinsal_term::Term;
use arinsal_term::message::NodeFragment;
pub(crate) use cancel::erts_handle_canceled_timers;
use cancel::{continue_cancel_ptimer, queue_canceled_timer};
use create::{ErtsCreateTimerFunc, ErtsTmrType, create_hl_timer, create_tw_timer};
use expiry::hlt_service_timeout;
pub(crate) use raw::BifTimerYieldCursor;
pub use raw::BifTimerYieldState;
pub(crate) use raw::UnreadDeadlines;
pub(crate) use raw::{BifTimerTree, PausedBifTimers, PausedBifTimersPtr, TimerPtr};
pub(crate) use timeout_pos::parse_timeout_pos;
use timeout_pos::{BIF_TIMER_SHORT_TIME, get_time_left, get_timeout_pos};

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

const BTM_CANCEL_REDS: isize = 80;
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
