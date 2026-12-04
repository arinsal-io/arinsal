//! Process locks of another process: `erts_pid2proc_opt` and `proc_safelock`.
//!
//! Port of erts/emulator/beam/erl_process_lock.c (proc_safelock, erts_pid2proc_opt) and
//! erl_process_lock.h (ERTS_PROC_LOCK_*), OTP-29.1.1.
//!
//! The lock bits and their order are erts', all in one word (`p->lock`, [`flags`]). MAIN guards
//! the task cell, MSGQ the outer signal queue, BTM the BIF timers, STATUS the STATUS slots of
//! the process-specific data (erl_process.h `ERTS_PSD_*_GET_LOCKS`) and TRACE the tracer
//! message queue. A reader of a tracer reference can hold any process lock, and a writer
//! must hold all of them.

pub(crate) mod flags;

use super::{
    ErtsSchedulerData, Event, Pid, ProcBtm, Process, RunCtx, Scheduler, SignalFreeError, Task,
};
use crate::mailbox::psflg;
use crate::proc_ref::raw::ProcLockGuard;
use crate::proc_ref::{ProcRef, SignalProbe, TaskCell};
use crate::sig_queue::SignalQueue;
use std::sync::atomic::Ordering;

/// `ErtsProcLocks`.
pub type ErtsProcLocks = u32;

/// `ERTS_PROC_LOCK_MAIN`.
pub const ERTS_PROC_LOCK_MAIN: ErtsProcLocks = 1 << 0;
/// `ERTS_PROC_LOCK_MSGQ`.
pub const ERTS_PROC_LOCK_MSGQ: ErtsProcLocks = 1 << 1;
/// `ERTS_PROC_LOCK_BTM`.
pub const ERTS_PROC_LOCK_BTM: ErtsProcLocks = 1 << 2;
/// `ERTS_PROC_LOCK_STATUS`.
pub const ERTS_PROC_LOCK_STATUS: ErtsProcLocks = 1 << 3;
/// `ERTS_PROC_LOCK_TRACE`.
pub const ERTS_PROC_LOCK_TRACE: ErtsProcLocks = 1 << ERTS_PROC_LOCK_MAX_BIT;
/// `ERTS_PROC_LOCK_MAX_BIT`.
pub(crate) const ERTS_PROC_LOCK_MAX_BIT: u32 = 4;
/// `ERTS_PROC_LOCKS_ALL`.
pub const ERTS_PROC_LOCKS_ALL: ErtsProcLocks = (1 << (ERTS_PROC_LOCK_MAX_BIT + 1)) - 1;
pub(crate) const ERTS_PROC_LOCKS_ALL_MINOR: ErtsProcLocks =
    ERTS_PROC_LOCKS_ALL & !ERTS_PROC_LOCK_MAIN;
pub(crate) const ERTS_PROC_LOCKS_SCHEDULE_OUT: ErtsProcLocks =
    ERTS_PROC_LOCK_STATUS | ERTS_PROC_LOCK_TRACE;

/// `ERTS_P2P_FLG_TRY_LOCK`: a busy lock returns [`Pid2ProcError::Busy`] instead of waiting.
pub const ERTS_P2P_FLG_TRY_LOCK: u32 = 1 << 1;
/// `ERTS_P2P_FLG_ALLOW_OTHER_X`: an exiting process is returned while it is in the table.
pub const ERTS_P2P_FLG_ALLOW_OTHER_X: u32 = 1 << 0;

/// What `erts_pid2proc_opt` returns other than a locked process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Pid2ProcError {
    /// `NULL`: no such process, or it is exiting (without `ERTS_P2P_FLG_ALLOW_OTHER_X`).
    NoProcess,
    /// `ERTS_PROC_LOCK_BUSY`: a lock was busy and `ERTS_P2P_FLG_TRY_LOCK` was given.
    Busy,
}

/// The locks held on one process other than `c_p`.
pub(crate) struct ProcLocksHeld<'p, T: Task> {
    p: &'p Process<T>,
    main: Option<ProcLockGuard<'p, TaskCell<T>>>,
    msgq: Option<ProcLockGuard<'p, SignalQueue<Event<T::Message>>>>,
    btm: Option<ProcLockGuard<'p, ProcBtm<T>>>,
    status: Option<ProcLockGuard<'p, crate::ProcStatus>>,
    trace: Option<ProcLockGuard<'p, super::TraceMessageQueues<T::Message>>>,
}

impl<'p, T: Task> ProcLocksHeld<'p, T> {
    fn new(p: &'p Process<T>) -> Self {
        Self {
            p,
            main: None,
            msgq: None,
            btm: None,
            status: None,
            trace: None,
        }
    }

    /// The guards of `locks`, just taken in one operation on the lock word.
    fn guards_locked(&mut self, locks: ErtsProcLocks) {
        let (p, lock) = (self.p, self.p.input.proc_lock());
        if locks & ERTS_PROC_LOCK_MAIN != 0 {
            self.main = Some(p.cell.guard_locked(lock, ERTS_PROC_LOCK_MAIN));
        }
        if locks & ERTS_PROC_LOCK_MSGQ != 0 {
            self.msgq = Some(p.input.msgq_guard_locked());
        }
        if locks & ERTS_PROC_LOCK_BTM != 0 {
            self.btm = Some(p.btm.guard_locked(lock, ERTS_PROC_LOCK_BTM));
        }
        if locks & ERTS_PROC_LOCK_STATUS != 0 {
            self.status = Some(p.status.guard_locked(lock, ERTS_PROC_LOCK_STATUS));
        }
        if locks & ERTS_PROC_LOCK_TRACE != 0 {
            self.trace = Some(p.trace_msg_q.guard_locked(lock, ERTS_PROC_LOCK_TRACE));
        }
    }

    /// `erts_proc_lock(p, locks)`: every lock in one operation on the lock word.
    // Port of erts/emulator/beam/erl_process_lock.h:663-726 (erts_proc_lock__), OTP-29.1.1.
    fn lock(&mut self, locks: ErtsProcLocks) {
        if locks != 0 {
            flags::erts_proc_lock(self.p.input.proc_lock(), locks);
            self.guards_locked(locks);
        }
    }

    /// `erts_proc_raw_trylock__(p, locks)`: all of them or none.
    // Port of erts/emulator/beam/erl_process_lock.h:595-620 (erts_proc_raw_trylock__),
    // OTP-29.1.1.
    fn try_lock(&mut self, locks: ErtsProcLocks) -> bool {
        if locks != 0 && !flags::erts_proc_trylock(self.p.input.proc_lock(), locks) {
            return false;
        }
        self.guards_locked(locks);
        true
    }

    /// `erts_proc_unlock(p, locks)`: every held lock in one operation on the lock word.
    // Port of erts/emulator/beam/erl_process_lock.h:735-822 (erts_proc_unlock__), OTP-29.1.1.
    #[inline]
    fn unlock(&mut self, locks: ErtsProcLocks) {
        let mut held = 0;
        if locks & ERTS_PROC_LOCK_TRACE != 0 {
            held |= self.trace.take().map_or(0, |g| g.into_unlocked_by_caller());
        }
        if locks & ERTS_PROC_LOCK_STATUS != 0 {
            held |= self
                .status
                .take()
                .map_or(0, |g| g.into_unlocked_by_caller());
        }
        if locks & ERTS_PROC_LOCK_BTM != 0 {
            held |= self.btm.take().map_or(0, |g| g.into_unlocked_by_caller());
        }
        if locks & ERTS_PROC_LOCK_MSGQ != 0 {
            held |= self.msgq.take().map_or(0, |g| g.into_unlocked_by_caller());
        }
        if locks & ERTS_PROC_LOCK_MAIN != 0 {
            held |= self.main.take().map_or(0, |g| g.into_unlocked_by_caller());
        }
        if held != 0 {
            flags::erts_proc_unlock(self.p.input.proc_lock(), held);
        }
    }
}

impl Scheduler<crate::Process> {
    /// Try MAIN and MSGQ together on a process with no incoming or middle signals.
    /// Retain MAIN for the caller after releasing MSGQ.
    // Port of erts/emulator/beam/erl_process.c:14836 (erts_try_lock_sig_free_proc),
    // OTP-29.1.1.
    pub(crate) fn erts_try_lock_sig_free_proc<R>(
        &self,
        pid: Pid,
        fail_state: u32,
        body: impl FnOnce(&mut crate::Process, u32) -> R,
    ) -> Result<R, SignalFreeError> {
        let fail_state = fail_state | psflg::SIG_Q | psflg::SIG_IN_Q;
        self.inner
            .table
            .with_live(pid, |p| {
                let state = p.proc_state();
                let current = state.load(Ordering::Relaxed);
                if current & psflg::FREE != 0 {
                    return Err(SignalFreeError::NoProcess);
                }
                let locks = ERTS_PROC_LOCK_MAIN | ERTS_PROC_LOCK_MSGQ;
                let mut held = ProcLocksHeld::new(p);
                if current & fail_state != 0 || !held.try_lock(locks) {
                    return Err(SignalFreeError::Busy);
                }
                let current = state.load(Ordering::Relaxed);
                if current & fail_state != 0
                    || !held.msgq.as_ref().expect("MSGQ held").is_empty()
                    || !held
                        .main
                        .as_ref()
                        .expect("MAIN held")
                        .sig_qs_cont_is_empty()
                {
                    held.unlock(locks);
                    return Err(if current & psflg::FREE != 0 {
                        SignalFreeError::NoProcess
                    } else {
                        SignalFreeError::Busy
                    });
                }
                held.unlock(ERTS_PROC_LOCK_MSGQ);
                Ok(body(
                    held.main.as_mut().expect("MAIN held").task_mut(),
                    current,
                ))
            })
            .unwrap_or(Err(SignalFreeError::NoProcess))
    }

    /// Suspend a non-running process whose outer and middle signal queues are empty.
    // Port of erts/emulator/beam/erl_process.c (erts_internal_suspend_process_2,
    // erts_try_lock_sig_free_proc, suspend_process), OTP-29.1.1.
    pub(crate) fn suspend_signal_free(
        &self,
        pid: Pid,
        pause_receive_timer: impl FnOnce(&mut crate::Process),
        activate_monitor: impl FnOnce(&mut crate::Process),
    ) -> Result<(), SignalFreeError> {
        let p = self
            .inner
            .table
            .lookup(pid)
            .ok_or(SignalFreeError::NoProcess)?;
        let state = p.proc_state();
        let fail = psflg::SIG_Q
            | psflg::SIG_IN_Q
            | psflg::EXITING
            | psflg::RUNNING
            | psflg::RUNNING_SYS
            | psflg::DIRTY_RUNNING
            | psflg::DIRTY_RUNNING_SYS;
        let current = state.load(Ordering::Relaxed);
        if current & psflg::FREE != 0 {
            return Err(SignalFreeError::NoProcess);
        }
        if current & fail != 0 {
            return Err(SignalFreeError::Busy);
        }
        let keep = ERTS_PROC_LOCK_MAIN | ERTS_PROC_LOCK_STATUS | ERTS_PROC_LOCK_BTM;
        let all = keep | ERTS_PROC_LOCK_MSGQ;
        let mut held = ProcLocksHeld::new(&p);
        if !held.try_lock(all) {
            return Err(SignalFreeError::Busy);
        }
        let mut current = state.load(Ordering::Acquire);
        if current & (fail | psflg::FREE) != 0
            || !held.msgq.as_ref().expect("MSGQ held").is_empty()
            || !held
                .main
                .as_ref()
                .expect("MAIN held")
                .sig_qs_cont_is_empty()
        {
            held.unlock(all);
            return Err(if current & psflg::FREE != 0 {
                SignalFreeError::NoProcess
            } else {
                SignalFreeError::Busy
            });
        }
        held.unlock(ERTS_PROC_LOCK_MSGQ);
        while current & psflg::SUSPENDED == 0 {
            if current & (psflg::RUNNING | psflg::DIRTY_RUNNING | psflg::EXITING) != 0 {
                held.unlock(keep);
                return Err(SignalFreeError::Busy);
            }
            match state.compare_exchange(
                current,
                current | psflg::SUSPENDED,
                Ordering::Release,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    if crate::Process::runnable_procs_profiled()
                        && current
                            & (psflg::ACTIVE
                                | psflg::ACTIVE_SYS
                                | psflg::DIRTY_ACTIVE_SYS
                                | psflg::RUNNING
                                | psflg::RUNNING_SYS
                                | psflg::DIRTY_RUNNING
                                | psflg::DIRTY_RUNNING_SYS)
                            == psflg::ACTIVE
                    {
                        self.inner.profile_runnable_proc(&p, false);
                    }
                    break;
                }
                Err(updated) => current = updated,
            }
        }
        held.status.as_mut().expect("STATUS held").rcount += 1;
        let task = held.main.as_mut().expect("MAIN held").task_mut();
        pause_receive_timer(task);
        let btm = held.btm.as_mut().expect("BTM held");
        crate::erts_get_scheduler_data(|esdp| self.inner.pause_bif_timers(esdp, btm))
            .expect("suspend runs on a scheduler thread");
        activate_monitor(task);
        held.unlock(keep);
        Ok(())
    }
}

/// One side of proc_safelock: `c_p` with the locks its thread holds without guards, or the
/// other process with the guards taken here.
enum Side<'s, 'p, T: Task> {
    CurrentProcess(&'p Process<T>),
    Other(&'s mut ProcLocksHeld<'p, T>),
}

impl<T: Task> Side<'_, '_, T> {
    fn lock(&mut self, locks: ErtsProcLocks) {
        match self {
            Side::CurrentProcess(p) => {
                assert_eq!(locks & (ERTS_PROC_LOCK_MSGQ | ERTS_PROC_LOCK_BTM), 0);
                if locks & ERTS_PROC_LOCK_MAIN != 0 {
                    p.cell
                        .safelock_relock(p.input.proc_lock(), ERTS_PROC_LOCK_MAIN);
                }
                if locks & ERTS_PROC_LOCK_STATUS != 0 {
                    p.status
                        .safelock_relock(p.input.proc_lock(), ERTS_PROC_LOCK_STATUS);
                }
                if locks & ERTS_PROC_LOCK_TRACE != 0 {
                    p.trace_msg_q
                        .safelock_relock(p.input.proc_lock(), ERTS_PROC_LOCK_TRACE);
                }
            }
            Side::Other(held) => held.lock(locks),
        }
    }

    fn unlock(&mut self, locks: ErtsProcLocks) {
        match self {
            Side::CurrentProcess(p) => {
                if locks & ERTS_PROC_LOCK_TRACE != 0 {
                    p.trace_msg_q
                        .safelock_unlock(p.input.proc_lock(), ERTS_PROC_LOCK_TRACE);
                }
                if locks & ERTS_PROC_LOCK_STATUS != 0 {
                    p.status
                        .safelock_unlock(p.input.proc_lock(), ERTS_PROC_LOCK_STATUS);
                }
                if locks & ERTS_PROC_LOCK_MAIN != 0 {
                    p.cell
                        .safelock_unlock(p.input.proc_lock(), ERTS_PROC_LOCK_MAIN);
                }
            }
            Side::Other(held) => held.unlock(locks),
        }
    }
}

/// Lock `b_need_locks` on `b` while `a` (`c_p`) keeps `a_have_locks`: unlock those of `a`'s
/// locks that would violate the lock order, then take everything in lock order. Locks of the
/// same order are taken on the process with the lower `common.id` first.
// Port of erts/emulator/beam/erl_process_lock.c:581-804 (proc_safelock), OTP-29.1.1, with
// `a_need_locks == a_have_locks` as erts_pid2proc_opt calls it.
fn proc_safelock<'p, T: Task>(
    a: Option<&'p Process<T>>,
    a_have_locks: ErtsProcLocks,
    b: &mut ProcLocksHeld<'p, T>,
    b_need_locks: ErtsProcLocks,
) {
    let b_proc = b.p;
    let mut a_side;
    let mut b_side = Side::Other(b);
    let (p1, mut have_locks1, mut need_locks1, mut p2, mut have_locks2, mut need_locks2) = match a {
        Some(a_proc) if a_proc.id() < b_proc.id() => {
            a_side = Side::CurrentProcess(a_proc);
            (
                &mut a_side,
                a_have_locks,
                a_have_locks,
                Some(&mut b_side),
                0,
                b_need_locks,
            )
        }
        Some(a_proc) => {
            assert!(
                a_proc.id() != b_proc.id(),
                "erts_pid2proc_opt handles c_p itself"
            );
            a_side = Side::CurrentProcess(a_proc);
            (
                &mut b_side,
                0,
                b_need_locks,
                Some(&mut a_side),
                a_have_locks,
                a_have_locks,
            )
        }
        None => (&mut b_side, 0, b_need_locks, None, 0, 0),
    };

    need_locks1 &= !have_locks1;
    need_locks2 &= !have_locks2;

    // Figure out the range of locks that needs to be unlocked...
    let mut unlock_mask = ERTS_PROC_LOCKS_ALL;
    let mut lock_no = 0;
    while lock_no <= ERTS_PROC_LOCK_MAX_BIT {
        let lock = 1 << lock_no;
        if lock & need_locks1 != 0 {
            break;
        }
        unlock_mask &= !lock;
        if lock & need_locks2 != 0 {
            break;
        }
        lock_no += 1;
    }

    // ... and unlock locks in that range...
    let unlock_locks = unlock_mask & have_locks1;
    if unlock_locks != 0 {
        have_locks1 &= !unlock_locks;
        need_locks1 |= unlock_locks;
        p1.unlock(unlock_locks);
    }
    let unlock_locks = unlock_mask & have_locks2;
    if unlock_locks != 0 {
        have_locks2 &= !unlock_locks;
        need_locks2 |= unlock_locks;
        if let Some(p2) = p2.as_deref_mut() {
            p2.unlock(unlock_locks);
        }
    }

    // Lock locks in lock order...
    while lock_no <= ERTS_PROC_LOCK_MAX_BIT {
        let mut lock: ErtsProcLocks = 1 << lock_no;
        let mut lock_mask = 0;
        if need_locks1 & lock != 0 {
            loop {
                lock = 1 << lock_no;
                lock_no += 1;
                lock_mask |= lock;
                if lock_no > ERTS_PROC_LOCK_MAX_BIT || need_locks2 & lock != 0 {
                    break;
                }
            }
            if need_locks2 & lock != 0 {
                lock_no -= 1;
            }
            let locks = need_locks1 & lock_mask;
            p1.lock(locks);
            have_locks1 |= locks;
            need_locks1 &= !locks;
        } else if need_locks2 & lock != 0 {
            while lock_no <= ERTS_PROC_LOCK_MAX_BIT && need_locks1 & lock == 0 {
                lock_mask |= lock;
                lock_no += 1;
                lock = 1 << lock_no;
            }
            let locks = need_locks2 & lock_mask;
            p2.as_deref_mut()
                .expect("need_locks2 is empty without p2")
                .lock(locks);
            have_locks2 |= locks;
            need_locks2 &= !locks;
        } else {
            lock_no += 1;
        }
    }
    debug_assert_eq!(need_locks1 | need_locks2, 0);
    let _ = (have_locks1, have_locks2);
}

/// `ERTS_PROC_IS_EXITING(p)`.
fn erts_proc_is_exiting<T: Task>(p: &Process<T>) -> bool {
    p.proc_state().load(Ordering::Acquire) & psflg::EXITING != 0
}

/// Look up `pid`, take its requested locks in erts lock order, and lend the process and
/// its held lock mask to `body`. The task is available when this call acquired MAIN.
/// Pass `0` when a dirty call runs with MAIN released. Dirty signal handling with MAIN
/// acquired passes `ERTS_PROC_LOCK_MAIN` for the target it acts as.
// Port of erts/emulator/beam/erl_process_lock.c:824-971 (erts_pid2proc_opt), OTP-29.1.1.
pub fn erts_pid2proc_opt<T: Task, R>(
    esdp: &ErtsSchedulerData<T>,
    c_p: &ProcRef<T>,
    c_p_have_locks: ErtsProcLocks,
    pid: Pid,
    pid_need_locks: ErtsProcLocks,
    flags: u32,
    body: impl FnOnce(Option<&mut T>, &ProcRef<T>, ErtsProcLocks) -> R,
) -> Result<R, Pid2ProcError> {
    pid2proc_opt(
        esdp,
        Some(c_p),
        c_p_have_locks,
        pid,
        pid_need_locks,
        flags,
        |proc, held, locks| body(held.main.as_mut().map(|cell| cell.task_mut()), proc, locks),
    )
}

/// Look up a process with the requested locks and lend its `Process *`.
// Port of erts/emulator/beam/erl_process_lock.c (erts_pid2proc_opt), OTP-29.1.1.
pub fn erts_pid2proc<T: Task, R>(
    esdp: &ErtsSchedulerData<T>,
    c_p: &Process<T>,
    c_p_locks: ErtsProcLocks,
    pid: Pid,
    target_locks: ErtsProcLocks,
    flags: u32,
    body: impl FnOnce(&Process<T>) -> R,
) -> Result<R, Pid2ProcError> {
    let c_p = crate::ProcPtr::of(c_p);
    pid2proc_opt(
        esdp,
        Some(&c_p),
        c_p_locks,
        pid,
        target_locks,
        flags,
        |proc, _, _| body(proc),
    )
}

/// Look up a BIF timer receiver with BTM locked and retain its process reference.
// Port of erts/emulator/beam/erl_process_lock.c (erts_pid2proc_opt:
// ERTS_PROC_LOCK_BTM, ERTS_P2P_FLG_INC_REFC), OTP-29.1.1.
pub(crate) fn pid2proc_btm<T: Task, R>(
    esdp: &ErtsSchedulerData<T>,
    c_p: Option<&ProcRef<T>>,
    pid: Pid,
    body: impl FnOnce(ProcRef<T>, &mut ProcBtm<T>) -> R,
) -> Result<R, Pid2ProcError> {
    let c_p_locks = if c_p.is_some() {
        ERTS_PROC_LOCK_MAIN
    } else {
        0
    };
    pid2proc_opt(
        esdp,
        c_p,
        c_p_locks,
        pid,
        ERTS_PROC_LOCK_BTM,
        0,
        |proc, held, _| body(proc.clone(), held.btm.as_mut().expect("BTM held")),
    )
}

// Port of erts/emulator/beam/erl_process_lock.c (erts_pid2proc_opt), OTP-29.1.1.
fn pid2proc_opt<T: Task, R>(
    esdp: &ErtsSchedulerData<T>,
    c_p: Option<&ProcRef<T>>,
    c_p_have_locks: ErtsProcLocks,
    pid: Pid,
    pid_need_locks: ErtsProcLocks,
    flags: u32,
    body: impl FnOnce(&ProcRef<T>, &mut ProcLocksHeld<'_, T>, ErtsProcLocks) -> R,
) -> Result<R, Pid2ProcError> {
    // `erts_proc_lc_might_unlock`: the caller must hold the locks safelock can release.
    #[cfg(debug_assertions)]
    if c_p_have_locks & ERTS_PROC_LOCK_MAIN != 0 {
        assert!(
            c_p.is_some_and(|p| p.cell.is_owned()),
            "c_p MAIN must be held by this thread"
        );
    }
    #[cfg(debug_assertions)]
    if c_p_have_locks & ERTS_PROC_LOCK_STATUS != 0 {
        assert!(
            c_p.is_some_and(|p| p.status.is_owned()),
            "c_p STATUS must be held by this thread"
        );
    }
    assert_eq!(pid_need_locks & ERTS_PROC_LOCKS_ALL, pid_need_locks);
    let self_proc = c_p.filter(|p| p.pid() == pid);
    let need_locks = if let Some(c_p) = self_proc {
        if flags & ERTS_P2P_FLG_ALLOW_OTHER_X == 0 && erts_proc_is_exiting(c_p) {
            return Err(Pid2ProcError::NoProcess);
        }
        let need_locks = pid_need_locks & !c_p_have_locks;
        if need_locks == 0 {
            return Ok(body(c_p, &mut ProcLocksHeld::new(c_p), c_p_have_locks));
        }
        need_locks
    } else {
        pid_need_locks
    };
    let table = &esdp.run_queue.table;
    let lock_and_use = |proc: &ProcRef<T>| {
        let mut held = ProcLocksHeld::new(proc);
        // Try a quick trylock to grab all the locks we need.
        if !held.try_lock(need_locks) {
            if flags & ERTS_P2P_FLG_TRY_LOCK != 0 {
                return Err(Pid2ProcError::Busy);
            }
            let have = c_p.filter(|_| c_p_have_locks != 0).map(|p| &**p);
            proc_safelock(have, c_p_have_locks, &mut held, need_locks);
        }
        let gone = if flags & ERTS_P2P_FLG_ALLOW_OTHER_X == 0 {
            erts_proc_is_exiting(proc)
        } else {
            // `proc != erts_ptab_pix2intptr_nob(&erts_proc, pix)`.
            table
                .with_live(pid, |live| !std::ptr::eq::<Process<T>>(&**live, &**proc))
                .unwrap_or(true)
        };
        let result = if gone {
            Err(Pid2ProcError::NoProcess)
        } else {
            let locks = need_locks
                | if self_proc.is_some() {
                    c_p_have_locks
                } else {
                    0
                };
            Ok(body(proc, &mut held, locks))
        };
        held.unlock(need_locks);
        result
    };
    if esdp.worker.is_some() {
        table
            .with_live_managed(pid, lock_and_use)
            .ok_or(Pid2ProcError::NoProcess)?
    } else {
        // A counted reference replaces the unmanaged thread-progress delay while waiting.
        let proc = table.lookup(pid).ok_or(Pid2ProcError::NoProcess)?;
        lock_and_use(&proc)
    }
}

impl<M: crate::SignalMessage> SignalProbe<M> {
    /// Change the running process's tracer references while holding its MAIN lock.
    // Port of erts/emulator/beam/erl_trace.c (delete_tracer_ref), OTP-29.1.1.
    pub fn erts_change_own_tracee<T: Task<Message = M>, R>(
        &self,
        sensitive: u32,
        change: impl FnOnce(&mut crate::ErtsTracerRefs<M>) -> R,
    ) -> R {
        self.process::<T>().change_own_tracee(sensitive, change)
    }

    /// Change a tracee's refs with MAIN on the caller and ALL on the tracee.
    // Port of erts/emulator/beam/erl_bif_trace.c:853 (start_trace), OTP-29.1.1.
    pub fn erts_change_proc_tracee<T: Task<Message = M>, R>(
        &self,
        esdp: &ErtsSchedulerData<T>,
        pid: Pid,
        sensitive: u32,
        change: impl FnOnce(&ProcRef<T>, ErtsProcLocks, &mut crate::ErtsTracerRefs<M>) -> R,
    ) -> Result<R, Pid2ProcError> {
        let current = self.process_ptr::<T>();
        pid2proc_opt(
            esdp,
            Some(&current),
            ERTS_PROC_LOCK_MAIN,
            pid,
            ERTS_PROC_LOCKS_ALL,
            0,
            |target, _, locks| {
                target.change_tracee_locked(sensitive, |refs| change(target, locks, refs))
            },
        )
    }

    /// `erts_pid2proc(c_p, MAIN, pid, MAIN)` when the caller uses only the target's shared fields.
    // Port of erts/emulator/beam/erl_process_lock.c:824 (erts_pid2proc_opt), OTP-29.1.1.
    pub fn erts_pid2proc<T: Task<Message = M>, R>(
        &self,
        esdp: &ErtsSchedulerData<T>,
        pid: Pid,
        body: impl FnOnce(&Process<T>) -> R,
    ) -> Result<R, Pid2ProcError> {
        let current = self.process_ptr::<T>();
        pid2proc_opt(
            esdp,
            Some(&current),
            ERTS_PROC_LOCK_MAIN,
            pid,
            ERTS_PROC_LOCK_MAIN,
            0,
            |process, _, _| body(process),
        )
    }
}

impl<T: Task> RunCtx<'_, T> {
    /// Look up a process with the caller's `c_p` lock mask and lend its context.
    pub fn erts_pid2proc_opt<R>(
        &mut self,
        c_p_have_locks: ErtsProcLocks,
        pid: Pid,
        pid_need_locks: ErtsProcLocks,
        flags: u32,
        body: impl FnOnce(Option<&mut T>, &mut RunCtx<'_, T>) -> R,
    ) -> Result<R, Pid2ProcError> {
        erts_pid2proc_opt(
            self.esdp,
            &self.proc,
            c_p_have_locks,
            pid,
            pid_need_locks,
            flags,
            |task, proc, _| {
                body(
                    task,
                    &mut RunCtx {
                        proc: crate::ProcPtr::of(proc),
                        esdp: self.esdp,
                    },
                )
            },
        )
    }

    /// See [`Process::erts_psd`].
    pub fn erts_psd(
        &self,
        ix: usize,
    ) -> Option<&std::sync::atomic::AtomicPtr<crate::erl_process_psd::ErtsPSD>> {
        self.proc.erts_psd(ix)
    }

    /// See [`Process::erts_trace_flags`].
    pub fn erts_trace_flags(&self) -> u32 {
        self.proc.erts_trace_flags()
    }

    /// Publish FREE after deleting the running process's table element, with MAIN held.
    // Port of erts/emulator/beam/erl_process.c:14430 (ERTS_CONTINUE_EXIT_FREE), OTP-29.1.1.
    pub fn begin_exit(
        &self,
        sensitive: u32,
        delete_unalive_refs: impl FnOnce(&mut crate::ErtsTracerRefs<T::Message>),
    ) {
        self.proc.begin_exit(self.esdp, || {
            if self.erts_trace_flags() != 0 {
                self.proc
                    .change_tracee_locked(sensitive, delete_unalive_refs);
            }
        });
    }

    /// See [`Process::erts_set_sensitive`].
    pub fn erts_set_sensitive(&self, on: bool, sensitive: u32) -> bool {
        self.proc.erts_set_sensitive(on, sensitive)
    }

    /// Adjust this process's tracee refs with MAIN already held by the running process.
    pub fn erts_change_tracee<R>(
        &self,
        sensitive: u32,
        change: impl FnOnce(&mut crate::ErtsTracerRefs<T::Message>) -> R,
    ) -> R {
        self.proc.change_own_tracee(sensitive, change)
    }

    /// Adjust the tracee refs under ALL, using `erts_pid2proc_opt` to order the locks.
    // Port of erts/emulator/beam/erl_bif_trace.c:1004 (erts_internal_trace_3), OTP-29.1.1.
    pub fn erts_change_proc_tracee<R>(
        &mut self,
        pid: Pid,
        sensitive: u32,
        change: impl FnOnce(&mut crate::ErtsTracerRefs<T::Message>) -> R,
    ) -> Result<R, Pid2ProcError> {
        erts_pid2proc_opt(
            self.esdp,
            &self.proc,
            ERTS_PROC_LOCK_MAIN,
            pid,
            ERTS_PROC_LOCKS_ALL,
            0,
            |_, target, _| target.change_tracee_locked(sensitive, change),
        )
    }
}

impl<T: Task> Process<T> {
    /// Fetch messages while holding MSGQ and STATUS together under the caller's MAIN.
    // Port of erts/emulator/beam/beam_common.c:1588 (erts_hibernate) and
    // erl_process.c:11182 (erts_execute_dirty_system_task), OTP-29.1.1.
    pub fn with_msgq_status<R>(
        &self,
        body: impl FnOnce(&mut ProcLockGuard<'_, SignalQueue<Event<T::Message>>>) -> R,
    ) -> R {
        let locks = ERTS_PROC_LOCK_MSGQ | ERTS_PROC_LOCK_STATUS;
        let mut held = ProcLocksHeld::new(self);
        held.lock(locks);
        let result = body(held.msgq.as_mut().expect("MSGQ held"));
        held.unlock(locks);
        result
    }

    /// Take all minor process locks while MAIN is held, as for a stack dump.
    // Port of erts/emulator/beam/erl_bif_info.c:4116 (process_display), OTP-29.1.1.
    pub fn with_minor_locks<R>(&self, body: impl FnOnce() -> R) -> R {
        let mut held = ProcLocksHeld::new(self);
        held.lock(ERTS_PROC_LOCKS_ALL_MINOR);
        let result = body();
        held.unlock(ERTS_PROC_LOCKS_ALL_MINOR);
        result
    }

    // Port of erts/emulator/beam/erl_process.c:14430 (ERTS_CONTINUE_EXIT_FREE), OTP-29.1.1.
    pub(crate) fn begin_exit(
        &self,
        esdp: &ErtsSchedulerData<T>,
        delete_unalive_refs: impl FnOnce(),
    ) {
        let mut held = ProcLocksHeld::new(self);
        held.lock(ERTS_PROC_LOCKS_ALL_MINOR);
        delete_unalive_refs();
        if !self.ptab_deleted.load(Ordering::Relaxed) {
            self.ptab_deleted.store(true, Ordering::Relaxed);
            let _rq = esdp.runq().lock();
            crate::erts_ptab_delete_element(esdp, self.pid());
        }
        self.proc_state().fetch_or(psflg::FREE, Ordering::Release);
        held.unlock(ERTS_PROC_LOCKS_ALL_MINOR);
    }

    /// `p->psd` of the process this context acts as, for slot `ix`: the slot's readers hold
    /// the locks `erts_psd_required_locks[ix].get_locks` names (checked here as erts' lock
    /// checker does; for the STATUS slots the set locks are the same). Main-lock slots are reached by the process's own code through its task;
    /// STATUS slots through this, inside `erts_pid2proc_opt(pid, ERTS_PROC_LOCK_STATUS, ..)`,
    /// also on another process. `None` for a task without process-specific data.
    // Port of erts/emulator/beam/erl_process.h:2307-2363 (erts_psd_get, erts_psd_set: `p->psd`
    // and the ERTS_ENABLE_LOCK_CHECK assertions), OTP-29.1.1.
    pub fn erts_psd(
        &self,
        ix: usize,
    ) -> Option<&std::sync::atomic::AtomicPtr<crate::erl_process_psd::ErtsPSD>> {
        #[cfg(debug_assertions)]
        {
            let required = crate::erl_process_psd::erts_psd_required_locks(ix);
            let mut held = 0;
            if self.cell.is_owned() {
                held |= ERTS_PROC_LOCK_MAIN;
            }
            if self.status.is_owned() {
                held |= ERTS_PROC_LOCK_STATUS;
            }
            debug_assert!(
                crate::erl_process_psd::erts_psd_lc_check(required.get_locks, held),
                "PSD slot {ix} needs locks {required:?}, held {held:#x}"
            );
        }
        #[cfg(not(debug_assertions))]
        let _ = ix;
        crate::proc_ref::raw::psd(self)
    }

    /// `ERTS_TRACE_FLAGS(p)` of the process this context acts as: the summary of its trace
    /// flags over every session, read without a lock.
    // Port of erts/emulator/beam/erl_process.h (ERTS_TRACE_FLAGS, `p->common.trace_flags`),
    // OTP-29.1.1.
    pub fn erts_trace_flags(&self) -> u32 {
        self.trace_flags.load(Ordering::Acquire)
    }

    /// `process_flag(sensitive, On)` on the process this context acts as: `F_SENSITIVE` alone
    /// while on, else `erts_sum_all_trace_flags` of its tracer references.
    // Port of erts/emulator/beam/bif.c:2173-2197 (process_flag_2, am_sensitive) and
    // erl_trace.c:3792 (erts_sum_all_trace_flags), OTP-29.1.1.
    pub fn erts_set_sensitive(&self, on: bool, sensitive: u32) -> bool {
        #[cfg(debug_assertions)]
        assert!(self.cell.is_owned(), "written under the main lock");
        let mut held = ProcLocksHeld::new(self);
        held.lock(ERTS_PROC_LOCKS_ALL_MINOR);
        let old = self.erts_trace_flags() & sensitive != 0;
        self.set_tracee_sensitive_locked(on, sensitive);
        held.unlock(ERTS_PROC_LOCKS_ALL_MINOR);
        old
    }

    /// Change the tracer references of the process this context acts as and publish
    /// `ERTS_P_ALL_TRACE_FLAGS(p) = erts_sum_all_trace_flags(&p->common)`. erts does both with
    /// ERTS_PROC_LOCKS_ALL held: MAIN from the caller and the remaining process locks here.
    /// A sensitive process (`sensitive` set in the summary) keeps the summary `sensitive`.
    // Port of erts/emulator/beam/erl_trace.c:3680-3830 (new_tracer_ref, delete_tracer_ref,
    // erts_change_proc_trace_session_flags, erts_sum_all_trace_flags), OTP-29.1.1.
    pub fn change_own_tracee<R>(
        &self,
        sensitive: u32,
        change: impl FnOnce(&mut crate::ErtsTracerRefs<T::Message>) -> R,
    ) -> R {
        #[cfg(debug_assertions)]
        assert!(self.cell.is_owned(), "written under the main lock");
        let mut held = ProcLocksHeld::new(self);
        held.lock(ERTS_PROC_LOCKS_ALL_MINOR);
        let result = self.change_tracee_locked(sensitive, change);
        held.unlock(ERTS_PROC_LOCKS_ALL_MINOR);
        result
    }

    /// Change a live reference's silent mark and publish the summary under the minor locks.
    // Port of erts/emulator/beam/erl_db_util.c:3004 (matchSilent), OTP-29.1.1.
    pub fn erts_set_trace_silent(
        &self,
        reference: &crate::ErtsTracerRef<
            <T::Message as crate::SignalMessage>::Tracer,
            <T::Message as crate::SignalMessage>::TraceSession,
        >,
        flag: u32,
        silent: bool,
    ) {
        #[cfg(debug_assertions)]
        assert!(self.cell.is_owned(), "written under the main lock");
        let mut held = ProcLocksHeld::new(self);
        held.lock(ERTS_PROC_LOCKS_ALL_MINOR);
        reference.set_mark(flag, silent);
        self.publish_trace_flags();
        held.unlock(ERTS_PROC_LOCKS_ALL_MINOR);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CP, Config, ErtsSchedulerData};
    use similar_asserts::assert_eq;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc::{Sender, channel};
    use std::time::Duration;

    struct Shared {
        holder_done: AtomicBool,
        /// The locker's try-lock returned: the holder may end its slice.
        tried: AtomicBool,
    }

    /// The locker's try-lock and blocking lock results, whether the holder's slice had ended
    /// when the lock was taken, and the trace flags it then read back.
    type LockerResult = (
        Result<(), Pid2ProcError>,
        Result<(), Pid2ProcError>,
        bool,
        u32,
    );

    enum Role {
        Idle,
        /// Runs one slice holding its main lock until the locker's try-lock has come back.
        Holder(Sender<()>),
        /// Locks the holder while it runs.
        Locker(Pid, Sender<LockerResult>),
    }

    struct Probe {
        abi: arinsal_term::NativeAbi,
        role: Role,
        shared: Arc<Shared>,
    }

    impl Task for Probe {
        const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, abi);
        fn native_abi_mut(&mut self) -> &mut arinsal_term::NativeAbi {
            &mut self.abi
        }
        type Message = ();
        type SchedulerData = ();

        fn run(c_p: &mut CP<'_, Self>, esdp: &ErtsSchedulerData<Self>, _: u32, _: &mut u32) {
            let process = c_p.process_ref();
            {
                let this = c_p.task();
                match &this.role {
                    Role::Idle => {}
                    Role::Holder(started) => {
                        let _ = started.send(());
                        // The slice lasts until the locker has tried the lock (bounded, so a
                        // locker that never runs fails the test instead of hanging it), then
                        // a little longer so the locker's blocking pid2proc waits for it.
                        let deadline = std::time::Instant::now() + Duration::from_secs(20);
                        while !this.shared.tried.load(Ordering::SeqCst)
                            && std::time::Instant::now() < deadline
                        {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        std::thread::sleep(Duration::from_millis(50));
                        this.shared.holder_done.store(true, Ordering::SeqCst);
                    }
                    Role::Locker(holder, result) => {
                        let busy = erts_pid2proc_opt(
                            esdp,
                            process,
                            ERTS_PROC_LOCK_MAIN,
                            *holder,
                            ERTS_PROC_LOCKS_ALL,
                            ERTS_P2P_FLG_TRY_LOCK,
                            |_, _, _| (),
                        );
                        let shared = &this.shared;
                        shared.tried.store(true, Ordering::SeqCst);
                        let mut seen_done = false;
                        let mut flags = 0;
                        let locked = erts_pid2proc_opt(
                            esdp,
                            process,
                            ERTS_PROC_LOCK_MAIN,
                            *holder,
                            ERTS_PROC_LOCKS_ALL,
                            0,
                            |task, target, locks| {
                                assert_eq!(locks, ERTS_PROC_LOCKS_ALL);
                                assert_eq!(
                                    target.input.proc_lock().flags_read() & ERTS_PROC_LOCK_TRACE,
                                    ERTS_PROC_LOCK_TRACE
                                );
                                assert_eq!(target.pid(), *holder);
                                assert!(task.is_some());
                                seen_done = shared.holder_done.load(Ordering::SeqCst);
                                target.change_tracee_locked(1 << 3, |refs| {
                                    refs.insert(std::sync::Arc::new(0u64), 0x105, ())
                                });
                                flags = target.erts_trace_flags();
                            },
                        );
                        // c_p itself: no lock is missing on a normal scheduler's slice.
                        let own = erts_pid2proc_opt(
                            esdp,
                            process,
                            ERTS_PROC_LOCK_MAIN,
                            process.pid(),
                            ERTS_PROC_LOCK_MAIN,
                            0,
                            |task, me, locks| {
                                assert!(task.is_none());
                                assert!(std::ptr::eq(me, process));
                                assert_eq!(locks, ERTS_PROC_LOCK_MAIN);
                                me.erts_trace_flags()
                            },
                        );
                        assert_eq!(own, Ok(0));
                        let _ = result.send((busy, locked, seen_done, flags));
                    }
                }
                let _ = process.clear_active_unless_queued();
            }
        }
    }

    // erl_process_lock.c erts_pid2proc_opt: a running target holds its main lock for the
    // slice; without ERTS_P2P_FLG_TRY_LOCK the caller waits for it (proc_safelock releases the
    // caller's own main lock first, as the caller's pid is the higher one) instead of failing.
    #[test]
    fn pid2proc_waits_for_a_running_target_and_publishes_trace_flags() {
        let scheduler = crate::start_scheduler(Config {
            workers: 2,
            max_processes: 8,
            ..Config::default()
        });
        let shared = Arc::new(Shared {
            holder_done: AtomicBool::new(false),
            tried: AtomicBool::new(false),
        });
        // Each process is bound to its own scheduler (erts `spawn_opt(..., [{scheduler, N}])`):
        // an unbound locker may land on the holder's run queue, where it waits for the
        // holder's slice, since an enqueue wakes only that queue's scheduler
        // (erl_process.c add2runq / smp_notify_inc_runq).
        let spawn_on = |task, scheduler_id| {
            let spawned = scheduler
                .spawn_unscheduled_on_handle(task, scheduler_id, crate::Priority::Normal)
                .unwrap();
            let pid = spawned.pid;
            scheduler.schedule_spawned(spawned).unwrap();
            pid
        };
        let (started_tx, started_rx) = channel();
        let holder = spawn_on(
            Probe {
                abi: Default::default(),
                role: Role::Holder(started_tx),
                shared: shared.clone(),
            },
            1,
        );
        started_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let (result_tx, result_rx) = channel();
        spawn_on(
            Probe {
                abi: Default::default(),
                role: Role::Locker(holder, result_tx),
                shared,
            },
            2,
        );
        let (busy, locked, seen_done, flags) =
            result_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        assert_eq!(busy, Err(Pid2ProcError::Busy));
        assert_eq!(locked, Ok(()));
        assert!(
            seen_done,
            "the main lock was taken only after the holder's slice ended"
        );
        assert_eq!(flags, 0x105);
    }

    #[test]
    fn trace_nif_messages_wait_behind_an_existing_receiver_queue() {
        let scheduler = Arc::new(crate::start_scheduler(Config {
            workers: 1,
            max_processes: 8,
            ..Config::default()
        }));
        let shared = Arc::new(Shared {
            holder_done: AtomicBool::new(false),
            tried: AtomicBool::new(false),
        });
        let spawn = || {
            // End the creation lock scope before messages can make the child runnable.
            // Port of erts/emulator/beam/erl_process.c (erl_create_process), OTP-29.1.1.
            scheduler
                .spawn_unscheduled_handle(
                    Probe {
                        abi: Default::default(),
                        role: Role::Idle,
                        shared: shared.clone(),
                    },
                    crate::Priority::Normal,
                )
                .unwrap()
                .pid()
        };
        let tracee_pid = spawn();
        let receiver_pid = spawn();
        let tracee_proc = scheduler.inner.table.lookup(tracee_pid).unwrap();
        let receiver_proc = scheduler.inner.table.lookup(receiver_pid).unwrap();

        let msgq = receiver_proc.input.erts_proc_lock_msgq();
        assert!(
            scheduler.enif_send_trace(&tracee_proc, Some(tracee_pid), receiver_pid, || Some(
                crate::erts_alloc_message_term(arinsal_term::Term::NIL)
            ))
        );
        assert!(msgq.is_empty());
        drop(msgq);
        assert!(
            scheduler.enif_send_trace(&tracee_proc, None, receiver_pid, || Some(
                crate::erts_alloc_message_term(arinsal_term::Term::NIL)
            ))
        );
        assert!(receiver_proc.input.erts_proc_lock_msgq().is_empty());

        let flushed = {
            // Take the tracee's MAIN for the flush, as flush_dirty_trace_messages does.
            let _main = tracee_proc.lock_main();
            scheduler.inner.flush_trace_messages(&tracee_proc, None)
        };
        assert_eq!(flushed, 3);
        let mut msgq = receiver_proc.input.erts_proc_lock_msgq();
        assert_eq!(msgq.pop_front_signal().unwrap().from(), tracee_pid.into());
        assert_eq!(
            msgq.pop_front_signal().unwrap().from(),
            arinsal_term::Term::atom(arinsal_term::atoms::UNDEFINED)
        );
        assert!(msgq.is_empty());
        assert!(tracee_proc.lock_trace().is_empty());
        drop(msgq);

        let sending_scheduler = Arc::clone(&scheduler);
        let (result, received) = channel();
        scheduler.erts_schedule_misc_aux_work(1, move || {
            let inner = &sending_scheduler.inner;
            let tracee = inner.table.lookup(tracee_pid).unwrap();
            let receiver = inner.table.lookup(receiver_pid).unwrap();
            let monitor = crate::plain_event_node(crate::Signal::Monitor { half: () });
            let monitor_node = monitor.raw_header();
            crate::hold_pending_signal(inner, None, Some(&tracee), receiver_pid, monitor);
            assert!(sending_scheduler.enif_send_trace(
                &tracee,
                Some(tracee_pid),
                receiver_pid,
                || {
                    // The receiver exits between the initial lookup and enqueue.
                    receiver
                        .proc_state()
                        .fetch_or(psflg::EXITING, Ordering::Relaxed);
                    Some(crate::erts_alloc_message_term(arinsal_term::Term::NIL))
                },
            ));
            let pending = crate::erl_process::with_pending_slot::<Probe, _>(None, |slot| {
                slot.take_for(receiver_pid.word())
            })
            .flatten();
            assert_eq!(pending.unwrap().raw_header(), monitor_node);
            result.send(()).unwrap();
        });
        received.recv_timeout(Duration::from_secs(30)).unwrap();
    }
}
