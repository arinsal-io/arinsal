//! BIF timers of a suspended process: while the process is suspended its timers are canceled and
//! kept with the time they had left, and the last resume sets them again.
//!
//! Port of erts/emulator/beam/erl_hl_timer.c (ErtsPausedBifTimer, create_paused_bif_timer,
//! time_left_for_timer_in_msec, erts_pause_bif_timers, add_bif_timer_to_worklist,
//! erts_resume_paused_bif_timers, destroy_paused_bif_timer, erts_destroy_paused_bif_timers),
//! OTP-29.1.1.

use super::bif_timer::{access_btm, init_btm_message};
use super::create::{ErtsCreateTimerFunc, ErtsTmrType, create_hl_timer, create_tw_timer};
use super::raw::TimerPtr;
use super::timeout_pos::{BIF_TIMER_SHORT_TIME, get_time_left, get_timeout_pos};
use crate::erl_time_sup::erts_get_monotonic_time;
use crate::twheel::TIMER_WHEEL_MSEC;
use arinsal_term::Term;
use arinsal_term::message::NodeFragment;

/// A paused timer's remaining time, term and independently owned message buffer.
// Port of erts/emulator/beam/erl_hl_timer.c (ErtsPausedBifTimer, create_paused_bif_timer),
// OTP-29.1.1.
pub(crate) struct PausedBifTimer {
    pub(crate) remaining: u64,
    pub(crate) message: Term,
    pub(crate) bp: Option<NodeFragment>,
}

// Port of erts/emulator/beam/erl_hl_timer.c (time_left_for_timer_in_msec), OTP-29.1.1.
pub(super) fn time_left_for_timer_in_msec(tmr: TimerPtr, esdp: &crate::ErtsSchedulerData) -> u64 {
    get_time_left(Some(esdp), tmr.read_timeout()) as u64
}

/// A copy of `tmr` with its own message buffer and the time it has left.
// Port of erts/emulator/beam/erl_hl_timer.c (create_paused_bif_timer), OTP-29.1.1; the caller
// prepends it to the paused list.
pub(super) fn create_paused_bif_timer(
    tmr: TimerPtr,
    esdp: &crate::ErtsSchedulerData,
) -> PausedBifTimer {
    let (message, bp) = init_btm_message(tmr.btm().message());
    PausedBifTimer {
        remaining: time_left_for_timer_in_msec(tmr, esdp),
        message,
        bp,
    }
}

/// Holds the BIF timers aimed at `c_p`: each is canceled through the process's own tree,
/// whichever scheduler's wheel holds it, and its message and time left are kept in the
/// paused list; nested pauses only count. `held` is `c_p`'s BTM lock when the caller has it.
///
/// Unlike erts, only a timer that this cancels is kept. One that fires meanwhile has sent its
/// message and stays in the tree until its timeout gets the BTM lock; erts keeps it as well, so
/// that the message comes twice, the second time copied from a buffer that `c_p` may have freed.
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
            // The message of a timer active here can be copied even if it fires now: then it is in
            // the queue of `c_p`, which frees it only under the main lock.
            let held = tmr
                .btm()
                .is_active()
                .then(|| create_paused_bif_timer(tmr, esdp));
            if access_btm(Some(tmr), sid, esdp, true, Some(&mut *btm)).is_some() {
                let (_, mut paused) = c_p.btm_fields(btm);
                paused
                    .get()
                    .expect("created above")
                    .push(held.expect("a canceled timer was active"));
            }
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
pub(super) fn erts_destroy_paused_bif_timers(c_p: &crate::Process) {
    let mut btm = c_p.lock_btm();
    c_p.btm_fields(&mut btm).1.destroy();
}
