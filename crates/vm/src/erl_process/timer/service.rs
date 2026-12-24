//! The timer service of a normal scheduler: its time tree, the tree of its BIF timers, the
//! service timer that fires the earliest time-tree timer and the queue of timers canceled from
//! other threads; the cleanup of a canceled timer and the debug and crash-dump walks.
//!
//! Port of erts/emulator/beam/erl_hl_timer.c (`ErtsHLTimerService`, erts_create_timer_service,
//! hlt_delete_timer, cleanup_sched_local_canceled_timer, btm_tree_print,
//! erts_debug_callback_timer_foreach), OTP-29.1.1.

use super::cq::CanceledTimerQueue;
use super::expiry::tw_callback_timeout;
#[cfg(test)]
use super::expiry::{tw_bif_timer_timeout, tw_port_timeout, tw_proc_timeout};
use super::raw::{self, BtmTreeRoot, TimerPtr};
use super::time_tree::{
    NOT_IN_TABLE, SAME_TIME, SameTimeListYieldState, TimerTree, same_time_list_delete,
    same_time_list_new_root,
};
use crate::twheel::TWheelTimer;
#[cfg(test)]
use crate::twheel::TimerWheel;
use arinsal_term::Term;
use std::cell::Cell;
use std::ffi::c_void;
use std::pin::Pin;

#[repr(C)]
pub(super) struct ErtsYieldingTimeoutState {
    pub(super) root: Cell<Option<TimerPtr>>,
    pub(super) state: SameTimeListYieldState,
}

/// The high-level timer service of one normal scheduler.
// Port of erts/emulator/beam/erl_hl_timer.c (ErtsHLTimerService), OTP-29.1.1.
#[repr(C)]
pub(crate) struct TimerService {
    /// The cross-scheduler cancellation queue, with a scheduler-owned head.
    pub(crate) canceled_queue: CanceledTimerQueue,
    /// `srv->time_tree`: representative timer nodes too far ahead for the wheel.
    pub(super) time_tree: TimerTree,
    /// `srv->btm_tree`: the BIF timers started with a reference, by `refn`.
    pub(super) btm_tree: BtmTreeRoot,
    pub(super) next_timeout: Cell<Option<TimerPtr>>,
    pub(super) yielding: ErtsYieldingTimeoutState,
    /// Wheel node set at the earliest time-tree timeout.
    pub(super) service_timer: TWheelTimer,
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
    pub(super) fn service_timer(&'static self) -> Pin<&'static TWheelTimer> {
        Pin::static_ref(&self.service_timer)
    }

    // Port of erl_hl_timer.c (create_hl_timer and hlt_service_timeout), OTP-29.1.1.
    pub(super) fn set_service_timer(&'static self, esdp: &crate::ErtsSchedulerData, deadline: u64) {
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
    pub(super) fn hlt_delete_timer(
        &'static self,
        esdp: &crate::ErtsSchedulerData,
        index: TimerPtr,
    ) {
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
    pub(super) fn release_entry(index: TimerPtr) {
        if index.get().release_reference() {
            index.schedule_destroy();
        }
    }
}

impl TimerService {
    /// The BIF timer of `refn` while still set: in `btm_tree` (`btm_rbt_lookup`) until it
    /// times out or its cancel is cleaned up.
    pub(crate) fn lookup_bif_timer(&self, refn: [u32; 3]) -> Option<TimerPtr> {
        self.btm_tree.tree().lookup_timer(refn)
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (cancel_tw_timer), OTP-29.1.1.
    pub(super) fn cancel_tw_timer(esdp: &crate::ErtsSchedulerData, index: TimerPtr) {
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

/// `head.receiver` of a BIF timer as the debug walk names it.
pub(crate) enum TimerReceiverId {
    Process(Term),
    Name(arinsal_term::Atom),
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
