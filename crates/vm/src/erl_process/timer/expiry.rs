//! What runs when a timer fires: the wheel's timeout function of each kind of timer, the
//! service timer that fires the time tree and the timeout of each kind of high-level timer.
//!
//! Port of erts/emulator/beam/erl_hl_timer.c (bif_timer_timeout, hlt_proc_timeout,
//! proc_timeout_common, hlt_port_timeout, hlt_timeout, hlt_service_timeout, tw_bif_timer_timeout,
//! tw_proc_timeout, tw_port_timeout, tw_callback_timeout), OTP-29.1.1.

use super::raw::TimerPtr;
use super::service::TimerService;
use super::time_tree::{NOT_IN_TABLE, same_time_list_foreach_destroy_yielding};
use super::timeout_pos::get_timeout_pos;
use super::{PTMR_FIRING, PTMR_NONE, PTMR_PARKED, PTMR_TIMEDOUT, port_timeout_common};
use crate::erl_time_sup::erts_get_monotonic_time;
use arinsal_term::message::MessageData;
use arinsal_term::{Term, atoms};
use std::sync::atomic::Ordering;

const TIMEOUT_YIELD_LIMIT: usize = 100;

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
pub(super) fn hlt_service_timeout(esdp: &crate::ErtsSchedulerData) {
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
pub(super) fn tw_bif_timer_timeout(arg: *mut ()) {
    crate::erts_get_scheduler_data(|esdp| {
        let service = esdp.timer_service().expect("normal scheduler service");
        let index = TimerPtr::from_arg(arg);
        bif_timer_timeout(service, index);
        TimerService::release_entry(index);
    })
    .expect("wheel timer timeout runs on the owning scheduler");
}

// Port of erts/emulator/beam/erl_hl_timer.c (tw_proc_timeout), OTP-29.1.1.
pub(super) fn tw_proc_timeout(arg: *mut ()) {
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
pub(super) fn tw_port_timeout(arg: *mut ()) {
    let index = TimerPtr::from_arg(arg);
    if port_timeout_common(index.receiver_port(), index.to_word()) {
        TimerService::release_entry(index);
    }
    TimerService::release_entry(index);
}

// Port of erts/emulator/beam/erl_hl_timer.c (tw_callback_timeout), OTP-29.1.1.
pub(super) fn tw_callback_timeout(arg: *mut ()) {
    let index = TimerPtr::from_arg(arg);
    let (callback, arg) = index.callback();
    TimerService::release_entry(index);
    callback(arg);
}
