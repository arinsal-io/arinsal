//! Process locks of another process: `erts_pid2proc_opt` and `proc_safelock`.
//!
//! Port of erts/emulator/beam/erl_process_lock.c (proc_safelock, erts_pid2proc_opt) and
//! erl_process_lock.h (ERTS_PROC_LOCK_*), OTP-29.1.1.
//!
//! The lock bits and their order are erts', all in one word (`p->lock`, [`flags`]). MAIN guards
//! the process struct fields of the running process, MSGQ the outer signal queue, BTM the BIF timers, STATUS the STATUS slots of
//! the process-specific data (erl_process.h `ERTS_PSD_*_GET_LOCKS`) and TRACE the tracer
//! message queue. A reader of a tracer reference can hold any process lock, and a writer
//! must hold all of them.

pub(crate) use arinsal_term::erl_process_lock as flags;

use super::{ErtsSchedulerData, Pid, Process, Scheduler, SignalFreeError, erts_proc};
use crate::mailbox::psflg;
use crate::proc_ref::ProcRef;
use crate::sig_queue::ErtsSignalInQueue;
use std::sync::atomic::Ordering;

pub use arinsal_term::erl_process_lock::{
    ERTS_PROC_LOCK_BTM, ERTS_PROC_LOCK_MAIN, ERTS_PROC_LOCK_MAX_BIT, ERTS_PROC_LOCK_MSGQ,
    ERTS_PROC_LOCK_STATUS, ERTS_PROC_LOCK_TRACE, ERTS_PROC_LOCKS_ALL, ErtsProcLocks,
};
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
pub(crate) struct ProcLocksHeld<'p> {
    p: &'p Process,
    main: Option<super::MainLock<'p>>,
    msgq: Option<super::MsgqLock<'p>>,
    btm: Option<super::BtmLock<'p>>,
    status: Option<super::StatusLock<'p>>,
    trace: Option<super::TraceLock<'p>>,
}

impl<'p> ProcLocksHeld<'p> {
    fn new(p: &'p Process) -> Self {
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
        let lock = self.p.native_abi();
        if locks & ERTS_PROC_LOCK_MAIN != 0 {
            self.main = Some(super::MainLock::locked(lock));
        }
        if locks & ERTS_PROC_LOCK_MSGQ != 0 {
            self.msgq = Some(super::MsgqLock::locked(lock));
        }
        if locks & ERTS_PROC_LOCK_BTM != 0 {
            self.btm = Some(super::BtmLock::locked(lock));
        }
        if locks & ERTS_PROC_LOCK_STATUS != 0 {
            self.status = Some(super::StatusLock::locked(lock));
        }
        if locks & ERTS_PROC_LOCK_TRACE != 0 {
            self.trace = Some(super::TraceLock::locked(lock));
        }
    }

    /// `p` with its MAIN held here: its MAIN fields as `c_p`'s. `p` is the allocation
    /// pointer of the process whose locks this holds (erts `Process *`).
    fn c_p<'a>(&'a mut self, p: &'a ProcRef) -> crate::CP<'a> {
        crate::CP::new(p, self.main.as_mut().expect("MAIN held"))
    }

    /// `p->sig_inq` empty, with MSGQ held here.
    fn msgq_is_empty(&mut self) -> bool {
        let msgq = self.msgq.as_mut().expect("MSGQ held");
        self.p.sig_inq(msgq).is_empty()
    }

    /// `p->sig_qs.cont == NULL`, with MAIN held here.
    fn sig_qs_cont_is_empty(&self) -> bool {
        self.p
            .sig_qs_cont_is_empty(self.main.as_ref().expect("MAIN held"))
    }

    /// `erts_proc_lock(p, locks)`: every lock in one operation on the lock word.
    // Port of erts/emulator/beam/erl_process_lock.h:663-726 (erts_proc_lock__), OTP-29.1.1.
    fn lock(&mut self, locks: ErtsProcLocks) {
        if locks != 0 {
            flags::erts_proc_lock(self.p.native_abi(), locks);
            self.guards_locked(locks);
        }
    }

    /// `erts_proc_raw_trylock__(p, locks)`: all of them or none.
    // Port of erts/emulator/beam/erl_process_lock.h:595-620 (erts_proc_raw_trylock__),
    // OTP-29.1.1.
    fn try_lock(&mut self, locks: ErtsProcLocks) -> bool {
        if locks != 0 && !flags::erts_proc_trylock(self.p.native_abi(), locks) {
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
            flags::erts_proc_unlock(self.p.native_abi(), held);
        }
    }
}

impl Scheduler {
    /// Try MAIN and MSGQ together on a process with no incoming or middle signals.
    /// Retain MAIN for the caller after releasing MSGQ.
    // Port of erts/emulator/beam/erl_process.c:14836 (erts_try_lock_sig_free_proc),
    // OTP-29.1.1.
    pub(crate) fn erts_try_lock_sig_free_proc<R>(
        &self,
        pid: Pid,
        fail_state: u32,
        body: impl FnOnce(&mut crate::CP<'_>, u32) -> R,
    ) -> Result<R, SignalFreeError> {
        let fail_state = fail_state | psflg::SIG_Q | psflg::SIG_IN_Q;
        erts_proc()
            .erts_proc_lookup_raw(pid, |p| {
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
                    || !held.msgq_is_empty()
                    || !held.sig_qs_cont_is_empty()
                {
                    held.unlock(locks);
                    return Err(if current & psflg::FREE != 0 {
                        SignalFreeError::NoProcess
                    } else {
                        SignalFreeError::Busy
                    });
                }
                held.unlock(ERTS_PROC_LOCK_MSGQ);
                Ok(body(&mut held.c_p(p), current))
            })
            .unwrap_or(Err(SignalFreeError::NoProcess))
    }

    /// Suspend a non-running process whose outer and middle signal queues are empty.
    // Port of erts/emulator/beam/erl_process.c (erts_internal_suspend_process_2,
    // erts_try_lock_sig_free_proc, suspend_process), OTP-29.1.1.
    pub(crate) fn suspend_signal_free(
        &self,
        pid: Pid,
        pause_receive_timer: impl FnOnce(&mut crate::CP<'_>),
        activate_monitor: impl FnOnce(&mut crate::CP<'_>),
    ) -> Result<(), SignalFreeError> {
        let p = erts_proc().lookup(pid).ok_or(SignalFreeError::NoProcess)?;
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
            || !held.msgq_is_empty()
            || !held.sig_qs_cont_is_empty()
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
                    if crate::natives::misc::profile_runnable_procs()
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
                        p.profile_runnable_proc(false);
                    }
                    break;
                }
                Err(updated) => current = updated,
            }
        }
        *p.rcount_mut(held.status.as_mut().expect("STATUS held")) += 1;
        pause_receive_timer(&mut held.c_p(&p));
        let btm = held.btm.as_mut().expect("BTM held");
        crate::erts_get_scheduler_data(|esdp| {
            crate::erl_process::timer::erts_pause_bif_timers(esdp, &p, Some(btm))
        })
        .expect("suspend runs on a scheduler thread");
        activate_monitor(&mut held.c_p(&p));
        held.unlock(keep);
        Ok(())
    }
}

/// One side of proc_safelock: `c_p` with the locks its thread holds without guards, or the
/// other process with the guards taken here.
enum Side<'s, 'p> {
    CurrentProcess(&'p Process),
    Other(&'s mut ProcLocksHeld<'p>),
}

impl Side<'_, '_> {
    fn lock(&mut self, locks: ErtsProcLocks) {
        match self {
            Side::CurrentProcess(p) => {
                assert_eq!(locks & (ERTS_PROC_LOCK_MSGQ | ERTS_PROC_LOCK_BTM), 0);
                if locks & ERTS_PROC_LOCK_MAIN != 0 {
                    super::MainLock::safelock_relock(p.native_abi());
                }
                if locks & ERTS_PROC_LOCK_STATUS != 0 {
                    super::StatusLock::safelock_relock(p.native_abi());
                }
                if locks & ERTS_PROC_LOCK_TRACE != 0 {
                    super::TraceLock::safelock_relock(p.native_abi());
                }
            }
            Side::Other(held) => held.lock(locks),
        }
    }

    fn unlock(&mut self, locks: ErtsProcLocks) {
        match self {
            Side::CurrentProcess(p) => {
                if locks & ERTS_PROC_LOCK_TRACE != 0 {
                    super::TraceLock::safelock_unlock(p.native_abi());
                }
                if locks & ERTS_PROC_LOCK_STATUS != 0 {
                    super::StatusLock::safelock_unlock(p.native_abi());
                }
                if locks & ERTS_PROC_LOCK_MAIN != 0 {
                    super::MainLock::safelock_unlock(p.native_abi());
                }
            }
            Side::Other(held) => held.unlock(locks),
        }
    }
}

/// Lock `b_need_locks` on `b` and `a_need_locks` on `a` (`c_p`): unlock those of `a`'s
/// held locks that would violate the lock order, then take everything in lock order. Locks of the
/// same order are taken on the process with the lower `common.id` first.
// Port of erts/emulator/beam/erl_process_lock.c:581-804 (proc_safelock), OTP-29.1.1.
fn proc_safelock<'p>(
    a: Option<&'p Process>,
    a_have_locks: ErtsProcLocks,
    a_need_locks: ErtsProcLocks,
    b: &mut ProcLocksHeld<'p>,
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
                a_need_locks,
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
                a_need_locks,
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
fn erts_proc_is_exiting(p: &Process) -> bool {
    p.proc_state().load(Ordering::Acquire) & psflg::EXITING != 0
}

/// Look up `pid`, take its requested locks in erts lock order, and lend the process and
/// its held lock mask to `body`. The task is available when this call acquired MAIN.
/// Pass `0` when a dirty call runs with MAIN released. Dirty signal handling with MAIN
/// acquired passes `ERTS_PROC_LOCK_MAIN` for the target it acts as. `c_p` is the caller's
/// bare `Process *`: the caller keeps using its own process in `body`.
// Port of erts/emulator/beam/erl_process_lock.c:824-971 (erts_pid2proc_opt), OTP-29.1.1.
pub(crate) fn erts_pid2proc_opt<R>(
    esdp: &ErtsSchedulerData,
    c_p: crate::ProcPtr,
    c_p_have_locks: ErtsProcLocks,
    pid: Pid,
    pid_need_locks: ErtsProcLocks,
    flags: u32,
    body: impl FnOnce(Option<&mut crate::CP<'_>>, &ProcRef, ErtsProcLocks) -> R,
) -> Result<R, Pid2ProcError> {
    pid2proc_opt(
        Some(esdp),
        Some(&c_p),
        c_p_have_locks,
        pid,
        pid_need_locks,
        flags,
        |proc, held, locks| {
            if held.main.is_some() {
                body(Some(&mut held.c_p(proc)), proc, locks)
            } else {
                body(None, proc, locks)
            }
        },
    )
}

/// Look up a process with the requested locks and lend its `Process *`. `c_p` is the caller's
/// bare `Process *`, as in erts: the caller keeps using its own process in `body`.
// Port of erts/emulator/beam/erl_process_lock.h (erts_pid2proc) and erl_process_lock.c
// (erts_pid2proc_opt), OTP-29.1.1.
pub(crate) fn erts_pid2proc<R>(
    esdp: &ErtsSchedulerData,
    c_p: crate::ProcPtr,
    c_p_locks: ErtsProcLocks,
    pid: Pid,
    target_locks: ErtsProcLocks,
    flags: u32,
    body: impl FnOnce(&Process) -> R,
) -> Result<R, Pid2ProcError> {
    pid2proc_opt(
        Some(esdp),
        Some(&c_p),
        c_p_locks,
        pid,
        target_locks,
        flags,
        |proc, _, _| body(proc),
    )
}

/// `erts_pid2proc(NULL, 0, pid, ERTS_PROC_LOCK_STATUS)`: `body` on `pid`'s process with its
/// STATUS lock held, from any thread. `None` when no process has the pid or it is exiting,
/// which is looked at with the lock held.
// Port of erts/emulator/beam/erl_process_lock.h (erts_pid2proc) and erl_process_lock.c:824
// (erts_pid2proc_opt), OTP-29.1.1.
pub(crate) fn erts_pid2proc_status<R>(
    pid: Pid,
    body: impl FnOnce(&ProcRef, &mut super::StatusLock<'_>) -> R,
) -> Option<R> {
    super::sched_data_key::with_scheduler_data(|esdp| {
        pid2proc_opt(
            esdp,
            None,
            0,
            pid,
            ERTS_PROC_LOCK_STATUS,
            0,
            |proc, held, _| body(proc, held.status.as_mut().expect("STATUS held")),
        )
    })
    .ok()
}

/// Look up a BIF timer receiver with BTM locked and retain its process reference.
// Port of erts/emulator/beam/erl_process_lock.c (erts_pid2proc_opt:
// ERTS_PROC_LOCK_BTM, ERTS_P2P_FLG_INC_REFC), OTP-29.1.1.
pub(crate) fn pid2proc_btm<R>(
    esdp: &ErtsSchedulerData,
    c_p: Option<&ProcRef>,
    pid: Pid,
    body: impl FnOnce(ProcRef, &mut super::BtmLock<'_>) -> R,
) -> Result<R, Pid2ProcError> {
    let c_p_locks = if c_p.is_some() {
        ERTS_PROC_LOCK_MAIN
    } else {
        0
    };
    pid2proc_opt(
        Some(esdp),
        c_p,
        c_p_locks,
        pid,
        ERTS_PROC_LOCK_BTM,
        0,
        |proc, held, _| body(proc.clone(), held.btm.as_mut().expect("BTM held")),
    )
}

/// `esdp` is the calling thread's scheduler data, `None` on a thread without one: a
/// scheduler looks the process up as a managed thread, any other thread takes a reference
/// under `erts_thr_progress_unmanaged_delay()`.
// Port of erts/emulator/beam/erl_process_lock.c (erts_pid2proc_opt), OTP-29.1.1.
fn pid2proc_opt<R>(
    esdp: Option<&ErtsSchedulerData>,
    c_p: Option<&ProcRef>,
    c_p_have_locks: ErtsProcLocks,
    pid: Pid,
    pid_need_locks: ErtsProcLocks,
    flags: u32,
    body: impl FnOnce(&ProcRef, &mut ProcLocksHeld<'_>, ErtsProcLocks) -> R,
) -> Result<R, Pid2ProcError> {
    // `erts_proc_lc_might_unlock`: the caller must hold the locks safelock can release.
    #[cfg(debug_assertions)]
    if c_p_have_locks & ERTS_PROC_LOCK_MAIN != 0 {
        assert!(
            c_p.is_some_and(|p| p.lc_owns(crate::process_lock::ERTS_PROC_LOCK_MAIN)),
            "c_p MAIN must be held by this thread"
        );
    }
    #[cfg(debug_assertions)]
    if c_p_have_locks & ERTS_PROC_LOCK_STATUS != 0 {
        assert!(
            c_p.is_some_and(|p| p.lc_owns(ERTS_PROC_LOCK_STATUS)),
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
    let table = erts_proc();
    let lock_and_use = |proc: &ProcRef| {
        let mut held = ProcLocksHeld::new(proc);
        // Try a quick trylock to grab all the locks we need.
        if !held.try_lock(need_locks) {
            if flags & ERTS_P2P_FLG_TRY_LOCK != 0 {
                return Err(Pid2ProcError::Busy);
            }
            let have = c_p.filter(|_| c_p_have_locks != 0).map(|p| &**p);
            proc_safelock(have, c_p_have_locks, c_p_have_locks, &mut held, need_locks);
        }
        let gone = if flags & ERTS_P2P_FLG_ALLOW_OTHER_X == 0 {
            erts_proc_is_exiting(proc)
        } else {
            // `proc != erts_ptab_pix2intptr_nob(&erts_proc, pix)`.
            table
                .erts_proc_lookup_raw(pid, |live| !std::ptr::eq(&**live, &**proc))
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
    if esdp.is_some_and(|esdp| esdp.worker.is_some()) {
        table
            .erts_proc_lookup_raw(pid, lock_and_use)
            .ok_or(Pid2ProcError::NoProcess)?
    } else {
        // erts_pid2proc_opt: the unmanaged delay covers the lookup and `erts_proc_inc_refc`;
        // the counted reference then replaces it while waiting for the locks.
        let proc = table
            .lookup_raw_inc_refc(pid)
            .ok_or(Pid2ProcError::NoProcess)?;
        lock_and_use(&proc)
    }
}

/// Acquire the target's MAIN and restore the caller's MAIN in process lock order.
// Port of erts/emulator/beam/erl_process_lock.c (erts_proc_safelock), OTP-29.1.1.
pub(crate) fn erts_proc_safelock_main<R>(
    caller: Option<&Process>,
    caller_locked: &mut bool,
    target: &Process,
    body: impl FnOnce() -> R,
) -> R {
    if let Some(caller) = caller.filter(|caller| std::ptr::eq(*caller, target)) {
        if !*caller_locked {
            caller.erts_proc_lock_main();
            *caller_locked = true;
        }
        return body();
    }
    let have = if *caller_locked {
        ERTS_PROC_LOCK_MAIN
    } else {
        0
    };
    let need = if caller.is_some() {
        ERTS_PROC_LOCK_MAIN
    } else {
        0
    };
    let mut held = ProcLocksHeld::new(target);
    proc_safelock(caller, have, need, &mut held, ERTS_PROC_LOCK_MAIN);
    *caller_locked = caller.is_some();
    let result = body();
    held.unlock(ERTS_PROC_LOCK_MAIN);
    result
}

impl ProcRef {
    /// Change a tracee's refs with MAIN on the caller and ALL on the tracee.
    // Port of erts/emulator/beam/erl_bif_trace.c:853 (start_trace), OTP-29.1.1.
    pub fn erts_change_proc_tracee<R>(
        &self,
        esdp: &ErtsSchedulerData,
        pid: Pid,
        sensitive: u32,
        change: impl FnOnce(&ProcRef, ErtsProcLocks, &mut crate::ErtsTracerRefs) -> R,
    ) -> Result<R, Pid2ProcError> {
        let current = self.ptr();
        pid2proc_opt(
            Some(esdp),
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
    pub fn erts_pid2proc<R>(
        &self,
        esdp: &ErtsSchedulerData,
        pid: Pid,
        body: impl FnOnce(&Process) -> R,
    ) -> Result<R, Pid2ProcError> {
        let current = self.ptr();
        pid2proc_opt(
            Some(esdp),
            Some(&current),
            ERTS_PROC_LOCK_MAIN,
            pid,
            ERTS_PROC_LOCK_MAIN,
            0,
            |process, _, _| body(process),
        )
    }
}

impl Process {
    /// Fetch messages while holding MSGQ and STATUS together under the caller's MAIN.
    // Port of erts/emulator/beam/beam_common.c:1588 (erts_hibernate) and
    // erl_process.c:11182 (erts_execute_dirty_system_task), OTP-29.1.1.
    pub fn with_msgq_status<R>(&self, body: impl FnOnce(&mut ErtsSignalInQueue) -> R) -> R {
        let locks = ERTS_PROC_LOCK_MSGQ | ERTS_PROC_LOCK_STATUS;
        let mut held = ProcLocksHeld::new(self);
        held.lock(locks);
        let result = body(self.sig_inq(held.msgq.as_mut().expect("MSGQ held")));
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
        esdp: &ErtsSchedulerData,
        detach: impl FnOnce(),
        detach_dist_entry: impl FnOnce(),
    ) {
        let mut held = ProcLocksHeld::new(self);
        held.lock(ERTS_PROC_LOCKS_ALL_MINOR);
        detach();
        {
            let _rq = esdp.runq().lock();
            debug_assert!(
                esdp.current_process()
                    .is_some_and(|p| std::ptr::eq(&**p, self))
            );
            debug_assert!(esdp.free_process().is_none());
            crate::erts_ptab_delete_element(self.pid());
        }
        self.proc_state().fetch_or(psflg::FREE, Ordering::Release);
        detach_dist_entry();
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
            if self.lc_owns(crate::process_lock::ERTS_PROC_LOCK_MAIN) {
                held |= ERTS_PROC_LOCK_MAIN;
            }
            if self.lc_owns(ERTS_PROC_LOCK_STATUS) {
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
        self.trace_flags_word().load(Ordering::Acquire)
    }

    /// `process_flag(sensitive, On)` on the process this context acts as: `F_SENSITIVE` alone
    /// while on, else `erts_sum_all_trace_flags` of its tracer references.
    // Port of erts/emulator/beam/bif.c:2173-2197 (process_flag_2, am_sensitive) and
    // erl_trace.c:3792 (erts_sum_all_trace_flags), OTP-29.1.1.
    pub fn erts_set_sensitive(&self, on: bool, sensitive: u32) -> bool {
        #[cfg(debug_assertions)]
        assert!(
            self.lc_owns(crate::process_lock::ERTS_PROC_LOCK_MAIN),
            "written under the main lock"
        );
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
        change: impl FnOnce(&mut crate::ErtsTracerRefs) -> R,
    ) -> R {
        #[cfg(debug_assertions)]
        assert!(
            self.lc_owns(crate::process_lock::ERTS_PROC_LOCK_MAIN),
            "written under the main lock"
        );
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
        reference: &crate::ErtsTracerRef<crate::trace::ErtsTracer, crate::TraceSessionPointer>,
        flag: u32,
        silent: bool,
    ) {
        #[cfg(debug_assertions)]
        assert!(
            self.lc_owns(crate::process_lock::ERTS_PROC_LOCK_MAIN),
            "written under the main lock"
        );
        let mut held = ProcLocksHeld::new(self);
        held.lock(ERTS_PROC_LOCKS_ALL_MINOR);
        reference.set_mark(flag, silent);
        self.publish_trace_flags();
        held.unlock(ERTS_PROC_LOCKS_ALL_MINOR);
    }
}
