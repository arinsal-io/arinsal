//! BIF timers, the timers of `erlang:send_after/3,4`, `erlang:start_timer/3,4`,
//! `erlang:cancel_timer/1,2` and `erlang:read_timer/1,2`: setup with a fresh reference, cancel and
//! read through the tree of the receiving process, cancel when the receiver exits, and the
//! crash-dump section of every active timer.
//!
//! Port of erts/emulator/beam/erl_hl_timer.c (setup_bif_timer, cancel_bif_timer, access_btm,
//! exit_cancel_bif_timer, erts_cancel_bif_timers, init_btm_message, erts_print_bif_timer_info),
//! OTP-29.1.1.

use super::cancel::queue_canceled_timer;
use super::create::{ErtsCreateTimerFunc, ErtsTmrType, create_hl_timer, create_tw_timer};
use super::paused_bif_timer::create_paused_bif_timer;
use super::raw::{BifTimerTree, BifTimerYieldCursor, BifTimerYieldState, TimerPtr};
use super::service::TimerService;
use super::timeout_pos::get_time_left;
use crate::erl_process::{BtmLock, process_lock};
use arinsal_term::Term;
use arinsal_term::message::NodeFragment;

const BTM_CANCEL_REDS: isize = 80;

// Port of erts/emulator/beam/erl_hl_timer.c (init_btm_message), OTP-29.1.1.
pub(super) fn init_btm_message(message: Term) -> (Term, Option<NodeFragment>) {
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
            let receiver = process_lock::erts_pid2proc_opt(
                Some(c_p.proc_ptr()),
                crate::ERTS_PROC_LOCK_MAIN,
                pid,
                crate::ERTS_PROC_LOCK_BTM,
                process_lock::ERTS_P2P_FLG_INC_REFC,
            );
            let linked = receiver.is_some_and(|proc| {
                let receiver = proc.adopt_pid2proc_refc();
                let mut btm = BtmLock::from_held(proc.native_abi());
                let (mut tree, mut paused) = proc.btm_fields(&mut btm);
                if let Some(paused) = paused.get() {
                    paused.push(create_paused_bif_timer(tmr, esdp));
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
pub(super) fn cancel_bif_timer(tmr: TimerPtr, held: Option<&mut crate::BtmLock<'_>>) -> i32 {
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
pub(super) fn erts_cancel_bif_timers(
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
