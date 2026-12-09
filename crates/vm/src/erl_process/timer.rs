//! The scheduler's timer service on top of its timer wheel.
//!
//! Port of erts/emulator/beam/erl_hl_timer.c (the timer service: `ErtsHLTimerService` with its
//! wheel timers, the time tree of timers too far ahead for the wheel and the service timer that
//! fires the earliest of them), OTP-29.1.1. The wheel itself is [`crate::twheel`] (time.c).

mod cq;
mod raw;

use std::{cell::Cell, pin::Pin, sync::atomic::Ordering};

#[cfg(test)]
use crate::twheel::TimerWheel;
use crate::twheel::{TIMER_WHEEL_MSEC, TWheelTimer};

pub(crate) use cq::CanceledTimerQueue;

use crate::drv::{Port, PortRef};
use crate::erl_time_sup;
use arinsal_term::message::{MessageData, MessageWords, NodeFragment, OwnedSignal};
use arinsal_term::{Term, atoms};
pub(crate) use raw::BifTimerYieldCursor;
pub use raw::BifTimerYieldState;
use raw::BtmTreeRoot;
pub(crate) use raw::{
    BifTimerTree, PausedBifTimers, PausedBifTimersPtr, TimerPtr, handle_canceled_queue,
    queue_canceled_timer,
};

const TREE_FLAGS: usize = raw::TIME_RBT_FLAGS;
const RED: usize = raw::TIME_RBT_RED;
const SAME_TIME: usize = raw::TIME_RBT_SAME_TIME;
const NOT_IN_TABLE: usize = raw::TIME_RBT_NOT_IN_TABLE;
const TIMEOUT_YIELD_LIMIT: usize = 100;
/// BIF timers shorter than this many milliseconds come from `bif_timer_pre`.
// Port of erts/emulator/beam/erl_hl_timer.c (ERTS_BIF_TIMER_SHORT_TIME), OTP-29.1.1.
pub(crate) const BIF_TIMER_SHORT_TIME: i64 = 5000;

/// `head.receiver` of a BIF timer as the debug walk names it.
pub(crate) enum TimerReceiverId {
    Process(Term),
    Name(arinsal_term::Atom),
}

/// The arguments `create_timer` takes for a timeout: the position, whether the timer goes to
/// the high-level tree (`!(tmo < ERTS_TIMER_WHEEL_MSEC)`) and whether it is a short timer.
// Port of erts/emulator/beam/erl_hl_timer.c (setup_bif_timer, set_proc_timer_common:
// the `create_timer` arguments), OTP-29.1.1.
#[derive(Clone, Copy, Debug)]
pub struct TimeoutPos {
    /// The absolute position in the timer wheel's millisecond ticks.
    pub pos: u64,
    pub(crate) hlt: bool,
    pub(crate) short_time: bool,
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
    hlt: bool,
    timeout_pos: u64,
    callback: crate::TimerCallback,
    arg: usize,
) {
    esdp.timer_service()
        .expect("normal scheduler timer service")
        .insert_callback(esdp, hlt, timeout_pos, callback, arg);
}

/// `callback(arg)` runs on a scheduler thread once `tmo` milliseconds have passed. A normal
/// scheduler creates the timer on its own wheel, every other thread asks scheduler 1 to. No
/// handle is returned, and a zero timeout is a timer too: it runs from the next bump.
// Port of erts/emulator/beam/erl_hl_timer.c (erts_start_timer_callback,
// ErtsStartCallbackTimerRequest, scheduled_start_callback_timer), OTP-29.1.1.
pub(crate) fn erts_start_timer_callback(tmo: u64, callback: crate::TimerCallback, arg: usize) {
    let now = erl_time_sup::erts_get_monotonic_time_opt(None) as u64;
    let timeout_pos = get_timeout_pos(now, tmo as i64);
    let hlt = tmo >= TIMER_WHEEL_MSEC as u64;
    let started = crate::erts_get_scheduler_data(|esdp| {
        let normal = esdp.worker.is_some();
        if normal {
            start_callback_timer(esdp, hlt, timeout_pos, callback, arg);
        }
        normal
    });
    if started != Some(true) {
        crate::erl_process::misc_aux_work::schedule_owned(1, move || {
            crate::erts_get_scheduler_data(|esdp| {
                start_callback_timer(esdp, hlt, timeout_pos, callback, arg);
            })
            .expect("a callback timer request runs on scheduler 1");
        });
    }
}

/// Sets `prt->common.timer` on the calling scheduler, replacing a set timer. A zero timeout
/// creates no timer: the timeout task is scheduled at once.
// Port of erts/emulator/beam/erl_hl_timer.c (erts_set_port_timer), OTP-29.1.1.
// `check_canceled_queue` is empty there (`ERTS_TMR_CHECK_CANCEL_ON_CREATE` is 0).
pub(crate) fn erts_set_port_timer(c_prt: &Port, tmo: i64) {
    if c_prt.timer.load(Ordering::Relaxed) != crate::erl_process::PTMR_NONE {
        erts_cancel_port_timer(c_prt);
    }
    if tmo == 0 {
        c_prt
            .timer
            .store(crate::erl_process::PTMR_TIMEDOUT, Ordering::Release);
        c_prt.schedule_timeout();
        return;
    }
    let tmr = crate::erts_get_scheduler_data(|esdp| {
        let timeout_pos = get_timeout_pos(erl_time_sup::erts_get_monotonic_time(esdp), tmo);
        esdp.timer_service()
            .expect("a port timer is created on a normal scheduler")
            .insert_port(esdp, tmo >= TIMER_WHEEL_MSEC, timeout_pos, c_prt.arc())
    })
    .expect("a port timer is set by the scheduler executing the port");
    c_prt.timer.store(tmr, Ordering::Release);
}

/// Cancels the port's timer; an expired one whose timeout task is still queued has the task
/// aborted.
// Port of erts/emulator/beam/erl_hl_timer.c (erts_cancel_port_timer), OTP-29.1.1.
pub(crate) fn erts_cancel_port_timer(c_prt: &Port) {
    let tval = c_prt
        .timer
        .swap(crate::erl_process::PTMR_NONE, Ordering::Acquire);
    if tval == crate::erl_process::PTMR_NONE {
        return;
    }
    if tval == crate::erl_process::PTMR_TIMEDOUT {
        // The expiry won the timer word and is publishing the timeout task.
        while !c_prt.timeout_task.is_scheduled() {
            std::thread::yield_now();
        }
        c_prt.abort_task(&c_prt.timeout_task);
        c_prt
            .timer
            .store(crate::erl_process::PTMR_NONE, Ordering::Relaxed);
        return;
    }
    crate::erts_get_scheduler_data(|esdp| continue_cancel_ptimer(esdp, tval))
        .expect("a port timer is canceled on a scheduler thread");
}

/// The milliseconds left on the port's timer, 0 once it expired, -1 without one. The caller
/// holds the port lock on a scheduler thread, whose thread progress keeps the timer alive.
// Port of erts/emulator/beam/erl_hl_timer.c (erts_read_port_timer), OTP-29.1.1.
pub(crate) fn erts_read_port_timer(c_prt: &Port) -> i64 {
    debug_assert_eq!(
        crate::erts_get_scheduler_data(|esdp| esdp.worker.is_some()),
        Some(true)
    );
    let itmr = c_prt.timer.load(Ordering::Acquire);
    if itmr == crate::erl_process::PTMR_NONE {
        return -1;
    }
    if itmr == crate::erl_process::PTMR_TIMEDOUT {
        return 0;
    }
    get_time_left(None, TimerPtr::from_word(itmr).read_timeout())
}

/// The expiry of `tmr` takes `port->common.timer` if it still names `tmr`.
// Port of erts/emulator/beam/erl_hl_timer.c (port_timeout_common), OTP-29.1.1.
fn port_timeout_common(port: &Port, tmr: u64) -> bool {
    if port
        .timer
        .compare_exchange(
            tmr,
            crate::erl_process::PTMR_TIMEDOUT,
            Ordering::SeqCst,
            Ordering::SeqCst,
        )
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
    if esdp.worker == Some(sid - 1) {
        let service = esdp
            .timer_service()
            .expect("the current scheduler owns a timer service");
        service.cleanup_canceled(esdp, timer);
    } else {
        super::queue_canceled_timer(esdp, sid, timer);
    }
}

/// Reads the timeout term `arg`, relative to now or absolute (`abs`): what to create the
/// timer with, and `*conv_arg`, the milliseconds the term holds. `None` is every nonzero
/// result of erts (no caller there tells 1 from -1).
// Port of erts/emulator/beam/erl_hl_timer.c (parse_timeout_pos), OTP-29.1.1.
#[inline]
pub(crate) fn parse_timeout_pos(
    esdp: &crate::ErtsSchedulerData,
    arg: Term,
    abs: bool,
) -> Option<(TimeoutPos, i64)> {
    const BEGIN: i64 = erl_time_sup::ERTS_MONOTONIC_BEGIN / 1_000_000;
    const END: i64 = erl_time_sup::ERTS_MONOTONIC_END / 1_000_000;
    let conv_arg = arinsal_arith::big::to_i64(arg)?;
    let now = erl_time_sup::erts_get_monotonic_time(esdp);
    // `msec` is `*msp`; for an absolute time it is negative once the time has passed.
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
    let position = TimeoutPos {
        pos: pos as u64,
        hlt: msec >= TIMER_WHEEL_MSEC,
        short_time,
    };
    Some((position, conv_arg))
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
        if itmr == 0 || itmr == super::PTMR_TIMEDOUT {
            return None;
        }
        let tmr = TimerPtr::from_word(itmr);
        if tmr.is_paused() {
            // The process timer was already paused, reuse the paused timer.
            tmr.paused_proc_inc();
            return None;
        }
        let time_left = crate::erts_get_scheduler_data(|esdp| {
            // time_left_for_timer_in_msec: thread progress keeps the allocation live even if
            // the timer fires on its owner's scheduler before CANCEL_TIMER takes the word.
            tmr.read_timeout()
                .saturating_sub(crate::time_left_now_ms(esdp))
        })
        .expect("the receiver pauses its timer on a scheduler thread");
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
        if timer == 0 || timer == super::PTMR_TIMEDOUT {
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
        position: TimeoutPos,
    ) {
        use arinsal_term::pflags::{F_INSLPQUEUE, F_TIMO};
        if tmo == 0 {
            self.heap_mut().abi.flags |= F_TIMO;
        } else {
            self.heap_mut().abi.flags |= F_INSLPQUEUE;
            self.heap_mut().abi.flags &= !F_TIMO;
            let service = esdp
                .timer_service()
                .expect("a receive timer has a normal scheduler");
            let tmr = service.insert_proc(esdp, position, self.proc_ptr().ptr());
            self.process().receive_timer().store(tmr, Ordering::Release);
        }
    }

    /// Sets the receive timer from the term of an `after` clause; `false` for a bad time.
    // Port of erts/emulator/beam/erl_hl_timer.c (erts_set_proc_timer_term), OTP-29.1.1.
    pub(crate) fn erts_set_proc_timer_term(&mut self, etmo: Term) -> bool {
        // ERTS_HLT_ASSERT(erts_atomic_read_nob(&c_p->common.timer) == ERTS_PTMR_NONE).
        debug_assert_eq!(self.process().receive_timer().load(Ordering::Relaxed), 0);
        crate::erts_proc_sched_data(self, |c_p, esdp| {
            let Some((position, tmo)) = parse_timeout_pos(esdp, etmo, false) else {
                return false;
            };
            if (tmo >> 32) != 0 {
                return false;
            }
            c_p.set_proc_timer_common(esdp, tmo, position);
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
                let position = TimeoutPos {
                    pos: get_timeout_pos(erl_time_sup::erts_get_monotonic_time(esdp), tmo),
                    hlt: tmo >= TIMER_WHEEL_MSEC,
                    short_time: tmo < BIF_TIMER_SHORT_TIME,
                };
                c_p.set_proc_timer_common(esdp, tmo, position);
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

    /// `create_tw_timer` / `create_hl_timer` with `ERTS_TMR_BIF`: a timer of reference
    /// `refn` to the registered name `name`, or to a process the caller sets as
    /// `receiver.proc`.
    // Port of erts/emulator/beam/erl_hl_timer.c (create_tw_timer, create_hl_timer,
    // init_btm_specifics), OTP-29.1.1.
    pub(crate) fn insert_bif_timer(
        &'static self,
        esdp: &crate::ErtsSchedulerData,
        position: TimeoutPos,
        name: Option<arinsal_term::Atom>,
        refn: [u32; 3],
        message: Term,
    ) -> TimerPtr {
        let index = TimerPtr::create_bif(
            position.hlt,
            position.short_time,
            esdp.worker.expect("BIF timer scheduler") + 1,
            position.pos,
            name,
            refn,
            message,
        );
        // init_btm_specifics: `btm_rbt_insert(&esdp->timer_service->btm_tree, tmr)`.
        debug_assert!(
            self.btm_tree.tree().lookup_timer(refn).is_none(),
            "duplicate timer ref"
        );
        self.btm_tree.tree().insert_timer(index);
        self.set_timer(esdp, index, tw_bif_timer_timeout, position.pos);
        index
    }

    /// A port timer (`ERTS_TMR_PORT`): the returned `ErtsTimer *` word goes into
    /// `prt->common.timer`, which holds the second reference.
    // Port of erts/emulator/beam/erl_hl_timer.c (create_tw_timer, create_hl_timer), OTP-29.1.1.
    fn insert_port(
        &'static self,
        esdp: &crate::ErtsSchedulerData,
        hlt: bool,
        deadline: u64,
        port: PortRef,
    ) -> u64 {
        let index = TimerPtr::create(
            hlt,
            esdp.worker.expect("port timer scheduler") + 1,
            deadline,
        );
        index.set_port_receiver(port);
        self.set_timer(esdp, index, tw_port_timeout, deadline);
        index.to_word()
    }

    /// A receive timer (`ERTS_TMR_PROC`) of the process whose reference `proc_` holds: the
    /// returned `ErtsTimer *` word goes into `c_p->common.timer`, which holds the second of
    /// the timer's two references.
    pub(crate) fn insert_proc(
        &'static self,
        esdp: &crate::ErtsSchedulerData,
        position: TimeoutPos,
        process: crate::ProcPtr,
    ) -> u64 {
        let index = TimerPtr::create(
            position.hlt,
            esdp.worker.expect("receive timer scheduler") + 1,
            position.pos,
        );
        index.set_proc_receiver(process);
        self.set_timer(esdp, index, tw_proc_timeout, position.pos);
        index.to_word()
    }

    /// A callback timer (`ERTS_TMR_CALLBACK`).
    pub(crate) fn insert_callback(
        &'static self,
        esdp: &crate::ErtsSchedulerData,
        hlt: bool,
        deadline: u64,
        callback: crate::TimerCallback,
        arg: usize,
    ) {
        let index = TimerPtr::create(
            hlt,
            esdp.worker.expect("callback timer scheduler") + 1,
            deadline,
        );
        index.set_callback(callback, arg);
        self.set_timer(esdp, index, tw_callback_timeout, deadline);
    }

    fn set_timer(
        &'static self,
        esdp: &crate::ErtsSchedulerData,
        index: TimerPtr,
        timeout: crate::twheel::TimeoutProc,
        deadline: u64,
    ) {
        if index.hlt() {
            self.insert_hl_timer(esdp, index);
        } else {
            let pos = deadline.min(i64::MAX as u64) as i64;
            esdp.timer_wheel()
                .expect("normal scheduler wheel")
                .set_timer(index.tw(), timeout, index.as_arg(), pos);
        }
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (create_hl_timer), OTP-29.1.1.
    fn insert_hl_timer(&'static self, esdp: &crate::ErtsSchedulerData, index: TimerPtr) {
        let deadline = index.hl_timeout();
        let next_timeout = self.next_timeout.get();
        if next_timeout.is_none_or(|current| deadline < current.hl_timeout()) {
            if next_timeout.is_some() {
                esdp.timer_wheel()
                    .expect("normal scheduler wheel")
                    .cancel_timer(self.service_timer());
            }
            self.set_service_timer(esdp, deadline);
            self.next_timeout.set(Some(index));
        }

        if let Some(representative) = self.time_tree.lookup_insert(index) {
            index.set_time_same_time(Some(representative));
            same_time_list_insert(representative, index);
        }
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
    fn delete_hl_timer(&'static self, esdp: &crate::ErtsSchedulerData, index: TimerPtr) {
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

impl PausedBifTimer {
    fn new(timer: TimerPtr, now: impl FnOnce() -> u64) -> Self {
        let (message, bp) = init_btm_message(timer.btm().message());
        Self {
            remaining: timer.read_timeout().saturating_sub(now()),
            message,
            bp,
        }
    }
}

// Port of erts/emulator/beam/erl_hl_timer.c (bif_timer_timeout), OTP-29.1.1.
fn bif_timer_timeout(esdp: &crate::ErtsSchedulerData, service: &TimerService, index: TimerPtr) {
    if index.btm().time_out() {
        let send = |process: &crate::ProcRef| {
            let btm = index.btm();
            let mut node = OwnedSignal::<crate::Event>::new_message(
                MessageWords {
                    data: btm.take_buffer().map(MessageData::heap_frag),
                    term: btm.message(),
                    token: Term::atom(atoms::UNDEFINED),
                },
                0,
            );
            node.set_from(Term::atom(atoms::CLOCK_SERVICE));
            let _ = crate::erts_queue_message(esdp, process, 0, node);
            if index.unlink_bif_timer(process) {
                index.get().pre_dec_refc();
            }
        };
        if let Some(name) = index.receiver_name() {
            if let Some(pid) = crate::register::whereis_proc(None, name) {
                crate::erts_proc_lookup(esdp, pid, |receiver| send(receiver.proc_ref()));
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
    if proc_timeout_common(index) {
        TimerService::release_entry(index);
    }
}

// Port of erts/emulator/beam/erl_hl_timer.c (proc_timeout_common), OTP-29.1.1.
// MSG_RECEIVE serializes the timeout's state read with the receiver clearing ACTIVE.
fn proc_timeout_common(index: TimerPtr) -> bool {
    index
        .with_receiver_proc(|process| {
            if process
                .receive_timer()
                .compare_exchange(
                    index.to_word(),
                    super::PTMR_TIMEDOUT,
                    Ordering::SeqCst,
                    Ordering::Relaxed,
                )
                .is_err()
            {
                return false;
            }
            process.take_receive_lock();
            let state = process.proc_state().load(Ordering::Acquire);
            process.release_receive_lock();
            if state & (crate::psflg::ACTIVE | crate::psflg::EXITING) == 0 {
                process.schedule_process(Some(state), 0);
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
fn hlt_timeout(esdp: &crate::ErtsSchedulerData, service: &TimerService, index: TimerPtr) {
    if index.is_bif_timer() {
        bif_timer_timeout(esdp, service, index);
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
            |index| hlt_timeout(esdp, service, index),
        );
    let next = if yielding {
        service.yielding.root.set(Some(timer));
        Some(timer)
    } else {
        service.yielding.root.set(None);
        hlt_timeout(esdp, service, timer);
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
        bif_timer_timeout(esdp, service, index);
        TimerService::release_entry(index);
    })
    .expect("wheel timer timeout runs on the owning scheduler");
}

// Port of erts/emulator/beam/erl_hl_timer.c (tw_proc_timeout), OTP-29.1.1.
fn tw_proc_timeout(arg: *mut ()) {
    let index = TimerPtr::from_arg(arg);
    if proc_timeout_common(index) {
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
    fn lookup_bif_timer(&self, refn: [u32; 3]) -> Option<TimerPtr> {
        self.btm_tree.tree().lookup_timer(refn)
    }

    /// Inserts the timer's process-tree node under the receiver's BTM lock.
    // Port of erts/emulator/beam/erl_hl_timer.c:1804-1841 (`setup_bif_timer`:
    // `tmr->type.head.receiver.proc = proc; proc_btm_rbt_insert`), OTP-29.1.1.
    pub(crate) fn link_bif_target(
        index: TimerPtr,
        process: crate::ProcRef,
        tree: &mut BifTimerTree,
    ) {
        index.set_bif_receiver(process);
        tree.insert(index.btm_mut());
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (create_paused_bif_timer), OTP-29.1.1.
    pub(crate) fn create_paused_bif_timer(
        index: TimerPtr,
        paused: &mut PausedBifTimers,
        now: impl FnOnce() -> u64,
    ) {
        paused.push(PausedBifTimer::new(index, now));
    }

    /// setup_bif_timer discarded a timer before it published a receiver-tree reference.
    // Port of erts/emulator/beam/erl_hl_timer.c (setup_bif_timer: btm_rbt_delete,
    // free_message_buffer, cancel_tw_timer/hlt_delete_timer, timer_destroy), OTP-29.1.1.
    pub(crate) fn discard_unlinked_bif_timer(
        &'static self,
        esdp: &crate::ErtsSchedulerData,
        index: TimerPtr,
    ) {
        self.btm_tree.tree().delete_timer(index);
        drop(index.btm().take_buffer());
        self.cancel_timer(esdp, index);
        index.destroy();
    }

    fn cancel_timer(&'static self, esdp: &crate::ErtsSchedulerData, index: TimerPtr) {
        if index.hlt() {
            self.delete_hl_timer(esdp, index);
        } else {
            esdp.timer_wheel()
                .expect("normal scheduler wheel")
                .cancel_timer(index.tw());
        }
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (access_btm, cancel_bif_timer), OTP-29.1.1.
    pub(crate) fn access_btm(
        &'static self,
        esdp: &crate::ErtsSchedulerData,
        refn: [u32; 3],
        cancel: bool,
        now: impl FnOnce() -> u64,
    ) -> Option<u64> {
        let index = self.lookup_bif_timer(refn)?;
        let (remaining, unlinked) = index.access_btm(cancel, now)?;
        if !cancel {
            return Some(remaining);
        }
        self.btm_tree.tree().delete_timer(index);
        if unlinked {
            let last = index.get().release_reference();
            debug_assert!(!last, "the wheel still retains the timer");
        }
        self.cancel_timer(esdp, index);
        Self::release_entry(index);
        Some(remaining)
    }

    /// Clean up a timer canceled on its owner's behalf (the receiver's cancel of its receive
    /// timer, a won BIF-timer cancel), queued or local: out of `btm_tree`, off the wheel or
    /// the time tree with the wheel's reference, then the canceller's reference dropped. A
    /// timer whose timeout ran meanwhile has already left the wheel and dropped that one.
    // Port of erts/emulator/beam/erl_hl_timer.c (cleanup_sched_local_canceled_timer, called by
    // continue_cancel_ptimer, exit_cancel_bif_timer, access_btm and handle_canceled_queue),
    // OTP-29.1.1.
    pub(crate) fn cleanup_canceled(
        &'static self,
        esdp: &crate::ErtsSchedulerData,
        index: TimerPtr,
    ) {
        debug_assert_eq!(Some(index.sid() - 1), esdp.worker);
        if index.is_bif_timer() {
            self.btm_tree.tree().delete_timer(index);
        }
        if index.wheel_active() {
            self.cancel_timer(esdp, index);
            Self::release_entry(index);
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
            let mut text = b"=timer:".to_vec();
            arinsal_arith::printf_term::erts_printf_t(&mut text, receiver, -1);
            text.extend_from_slice(b"\nMessage: ");
            arinsal_arith::printf_term::erts_printf_t(&mut text, tmr.btm().get_ref().message(), -1);
            let _ = to.write_all(&text);
            let _ = writeln!(to, "\nTime left: {left}");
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
        let tval = self.process().receive_timer().swap(0, Ordering::AcqRel);
        self.heap_mut().abi.flags &= !(F_INSLPQUEUE | F_TIMO);
        if tval == 0 || tval == super::PTMR_TIMEDOUT {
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
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Barrier, mpsc};

    struct DropMessage(Arc<AtomicBool>);

    impl Drop for DropMessage {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    struct ObservedMessage(u64);
    arinsal_term::magic_payload!(
        DropMessage => drop_canceled_timer_message,
        ObservedMessage => drop_expired_timer_message,
    );

    thread_local! {
        static DELIVERED: RefCell<Vec<(u64, Option<u64>)>> = const { RefCell::new(Vec::new()) };
    }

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
            DELIVERED.with_borrow_mut(|delivered| delivered.push((self.0, root)));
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
        let position = TimeoutPos {
            pos: deadline,
            hlt: false,
            short_time: false,
        };
        esdp.timer_service().unwrap().insert_bif_timer(
            esdp,
            position,
            None,
            ordinary_ref_words(refn),
            message,
        )
    }

    /// A BIF timer to a registered name: no receiver process is needed.
    fn insert(wheel: &TimerTest, refn: u64, deadline: u64) -> TimerPtr {
        let tmo = deadline.saturating_sub(wheel.now());
        let position = TimeoutPos {
            pos: deadline,
            hlt: tmo >= TIMER_WHEEL_MSEC as u64,
            short_time: tmo < BIF_TIMER_SHORT_TIME as u64,
        };
        let mut heap = arinsal_term::VecHeap::new();
        let message = arinsal_term::TermBuilder::new(&mut heap)
            .magic_ref(arinsal_term::MagicBin::new(ObservedMessage(refn)));
        wheel.service().insert_bif_timer(
            wheel.esdp,
            position,
            Some(arinsal_term::Atom(1)),
            ordinary_ref_words(refn),
            message,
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
        _key: crate::sched_data_key::SchedDataKey,
        scheduler: &'static crate::Scheduler,
        esdp: &'static crate::ErtsSchedulerData,
    }

    impl std::ops::Deref for TimerTest {
        type Target = TimerService;

        fn deref(&self) -> &Self::Target {
            self.service()
        }
    }

    impl TimerTest {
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

        fn cancel(&self, id: u64) -> Option<u64> {
            self.service()
                .access_btm(self.esdp, ordinary_ref_words(id), true, || self.now())
        }

        fn remaining(&self, id: u64) -> Option<u64> {
            self.service()
                .access_btm(self.esdp, ordinary_ref_words(id), false, || self.now())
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
        TimerTest {
            _key: crate::sched_data_key::SchedDataKey::set(esdp),
            scheduler,
            esdp,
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
        let _key = crate::sched_data_key::SchedDataKey::set(esdp);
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
        let reference = arinsal_difftest::child::timeout()
            .args([
                "60",
                "erl",
                "+S",
                "2:2",
                "-noshell",
                "-eval",
                "Parent=self(), A=spawn_opt(fun() -> receive {peer,B} -> R=erlang:send_after(60000,self(),tick), B!{timer,self(),R}, receive {timer,_,Other} -> C=erlang:cancel_timer(Other), Parent!{done,is_reference(R),is_integer(C)}, receive stop -> ok end end end end,[{scheduler,1}]), B=spawn_opt(fun() -> receive {peer,A} -> R=erlang:send_after(60000,self(),tick), A!{timer,self(),R}, receive {timer,_,Other} -> C=erlang:cancel_timer(Other), Parent!{done,is_reference(R),is_integer(C)}, receive stop -> ok end end end end,[{scheduler,2}]), A!{peer,B}, B!{peer,A}, D1=receive {done,X1,Y1}->{X1,Y1} end, D2=receive {done,X2,Y2}->{X2,Y2} end, A!stop, B!stop, io:format(\"~tp\",[lists:sort([D1,D2])]), halt().",
            ])
            .output();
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
                similar_asserts::assert_eq!(timer.access_btm(true, || 0), Some((100, false)));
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
        DELIVERED.take();
        wheel.bump_timers(now);
        DELIVERED.take().into_iter().map(|(id, _)| id).collect()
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
        let process = wheel.scheduler.erts_proc_lookup_ref(pid).unwrap();
        let mut heap = arinsal_term::VecHeap::new();
        let message = Term::local_ref(&mut heap, ordinary_ref_words(refn(2)));
        let timer = wheel.service().insert_bif_timer(
            wheel.esdp,
            TimeoutPos {
                pos: 10,
                hlt: false,
                short_time: true,
            },
            None,
            ordinary_ref_words(refn(1)),
            message,
        );
        {
            let process = process.ptr();
            let mut btm = process.lock_btm();
            TimerService::link_bif_target(
                timer,
                process.inc_refc(),
                &mut process.bif_timers(&mut btm),
            );
        }
        let copied = timer.btm().message();
        assert_ne!(copied, message);
        drop(heap);

        wheel.bump_timers(10);
        let node = process
            .fetch_first(process.proc_state())
            .0
            .expect("timer message");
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
        insert_to_process(wheel.esdp, refn(1), 10, ObservedMessage(1));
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
        insert_to_process(wheel.esdp, id, 10, ObservedMessage(1));
        let index = wheel.lookup_bif_timer(ordinary_ref_words(id)).unwrap();

        similar_asserts::assert_eq!(wheel.cancel(id), Some(10));
        similar_asserts::assert_eq!(wheel.lookup_bif_timer(ordinary_ref_words(id)), None);
        similar_asserts::assert_eq!(thread_progress(), 0);
        // exit_cancel_bif_timer: the process tree drops the last reference and schedules the
        // destroy itself.
        similar_asserts::assert_eq!(index.get().references(), 1);
        index.release_exiting_bif_timer();
        similar_asserts::assert_eq!(thread_progress(), 1);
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
        let deliveries = DELIVERED.take();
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
