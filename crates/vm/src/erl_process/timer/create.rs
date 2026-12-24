//! Creating a timer: on the wheel of the scheduler when it is near, in the time tree of its timer
//! service when it is too far ahead for the wheel, for a process, a port, a callback or a BIF
//! timer.
//!
//! Port of erts/emulator/beam/erl_hl_timer.c (ErtsTmrType, ErtsCreateTimerFunc, create_tw_timer,
//! create_hl_timer, init_btm_specifics), OTP-29.1.1.

use super::callback_timer::TimerCallback;
use super::expiry::{tw_bif_timer_timeout, tw_callback_timeout, tw_port_timeout, tw_proc_timeout};
use super::raw::{
    ERTS_TMR_ROFLG_BIF_TMR, ERTS_TMR_ROFLG_CALLBACK, ERTS_TMR_ROFLG_HLT, ERTS_TMR_ROFLG_PORT,
    ERTS_TMR_ROFLG_PROC, ERTS_TMR_ROFLG_REG_NAME, TimerPtr,
};
use super::time_tree::same_time_list_insert;
use crate::drv::Port;
use arinsal_term::Term;
use std::ffi::c_void;

/// `ErtsTmrType`, each case with what it reads of `rcvrp`, `msg`, `refn`, `callback` and
/// `arg` (a BIF timer is always created with `rcvrp == NULL`).
// Port of erts/emulator/beam/erl_hl_timer.c (ErtsTmrType), OTP-29.1.1.
#[derive(Clone, Copy)]
pub(super) enum ErtsTmrType<'a> {
    Bif { msg: Term, refn: [u32; 3] },
    Proc(crate::ProcPtr),
    Port(&'a Port),
    Callback(TimerCallback, *mut c_void),
}

// Port of erts/emulator/beam/erl_hl_timer.c (ErtsCreateTimerFunc), OTP-29.1.1.
pub(super) type ErtsCreateTimerFunc =
    fn(&crate::ErtsSchedulerData, u64, bool, ErtsTmrType<'_>, Term) -> TimerPtr;

/// A timer on `esdp->timer_wheel`. `rcvr` is the receiving pid, port or registered name.
// Port of erts/emulator/beam/erl_hl_timer.c (create_tw_timer), OTP-29.1.1.
pub(super) fn create_tw_timer(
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
pub(super) fn create_hl_timer(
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
