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

use super::{ErtsSchedulerData, Pid, Process, erts_proc};
use crate::mailbox::psflg;
use crate::proc_ref::{ProcPtr, ProcRef};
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

/// `ERTS_P2P_FLG_TRY_LOCK`: return `ERTS_PROC_LOCK_BUSY` on lock contention.
pub const ERTS_P2P_FLG_TRY_LOCK: u32 = 1 << 1;
/// `ERTS_P2P_FLG_ALLOW_OTHER_X`: an exiting process is returned while it is in the table.
pub const ERTS_P2P_FLG_ALLOW_OTHER_X: u32 = 1 << 0;
/// `ERTS_P2P_FLG_INC_REFC`: the caller takes a reference to the returned process.
pub(crate) const ERTS_P2P_FLG_INC_REFC: u32 = 1 << 2;
/// The address of `erts_invalid_process`, returned for a contended trylock.
pub(crate) const ERTS_PROC_LOCK_BUSY: ProcPtr = ProcPtr::LOCK_BUSY;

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
            self.main = Some(super::MainLock::from_held(lock));
        }
        if locks & ERTS_PROC_LOCK_MSGQ != 0 {
            self.msgq = Some(super::MsgqLock::from_held(lock));
        }
        if locks & ERTS_PROC_LOCK_BTM != 0 {
            self.btm = Some(super::BtmLock::from_held(lock));
        }
        if locks & ERTS_PROC_LOCK_STATUS != 0 {
            self.status = Some(super::StatusLock::from_held(lock));
        }
        if locks & ERTS_PROC_LOCK_TRACE != 0 {
            self.trace = Some(super::TraceLock::from_held(lock));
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

    fn lock(&mut self, locks: ErtsProcLocks) {
        if locks != 0 {
            self.p.erts_proc_lock(locks);
            self.guards_locked(locks);
        }
    }

    /// `erts_proc_raw_trylock__(p, locks)`: all of them or none.
    // Port of erts/emulator/beam/erl_process_lock.h:595-620 (erts_proc_raw_trylock__),
    // OTP-29.1.1.
    fn try_lock(&mut self, locks: ErtsProcLocks) -> bool {
        if locks != 0 && !self.p.erts_proc_trylock(locks) {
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

/// Return NULL, `ERTS_PROC_LOCK_BUSY`, or a process with `locks` held.
/// The caller delays thread progress and releases the returned process's locks.
// Port of erts/emulator/beam/erl_process.c:14836 (erts_try_lock_sig_free_proc), OTP-29.1.1.
pub(crate) fn erts_try_lock_sig_free_proc(
    pid: Pid,
    locks: ErtsProcLocks,
    mut statep: Option<&mut arinsal_term::PsFlg>,
) -> Option<ProcPtr> {
    let fail_state = psflg::SIG_Q
        | psflg::SIG_IN_Q
        | statep
            .as_deref()
            .copied()
            .unwrap_or(arinsal_term::PsFlg::EMPTY);
    let tmp_locks = ERTS_PROC_LOCK_MAIN | ERTS_PROC_LOCK_MSGQ | locks;
    crate::erl_process::proc_tab_lookup_raw(pid, |p| {
        let state = p.proc_state();
        let current = state.read_nob();
        if let Some(statep) = statep.as_deref_mut() {
            *statep = current;
        }
        if current.intersects(psflg::FREE) {
            return None;
        }
        let mut held = ProcLocksHeld::new(p);
        if current.intersects(fail_state) || !held.try_lock(tmp_locks) {
            return Some(ERTS_PROC_LOCK_BUSY);
        }
        let current = state.read_nob();
        if let Some(statep) = statep.as_deref_mut() {
            *statep = current;
        }
        if current.intersects(fail_state) || !held.msgq_is_empty() || !held.sig_qs_cont_is_empty() {
            held.unlock(tmp_locks);
            return (!current.intersects(psflg::FREE)).then_some(ERTS_PROC_LOCK_BUSY);
        }
        p.private_messages_fetched();
        held.unlock(tmp_locks & !locks);
        std::mem::forget(held);
        Some(p.ptr())
    })
    .unwrap_or_else(|| {
        if let Some(statep) = statep {
            *statep = psflg::EXITING | psflg::FREE;
        }
        None
    })
}

/// Suspend a process with MAIN, STATUS and BTM already held, then install its monitor.
// Port of erts/emulator/beam/erl_process.c (suspend_process, erts_internal_suspend_process_2),
// OTP-29.1.1.
pub(crate) fn suspend_process(
    p: ProcPtr,
    activate_monitor: impl FnOnce(&mut crate::CP<'_>),
) -> bool {
    let locks = ERTS_PROC_LOCK_MAIN | ERTS_PROC_LOCK_STATUS | ERTS_PROC_LOCK_BTM;
    let mut held = ProcLocksHeld::new(&p);
    held.guards_locked(locks);
    let state = p.proc_state();
    let mut current = state.read_acqb();
    while !current.intersects(psflg::SUSPENDED) {
        if current.intersects(psflg::RUNNING | psflg::DIRTY_RUNNING | psflg::EXITING) {
            held.unlock(locks);
            return false;
        }
        let exp = current;
        current = state.cmpxchg_relb(exp | psflg::SUSPENDED, exp);
        if current == exp {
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
    }
    *p.rcount_mut(held.status.as_mut().expect("STATUS held")) += 1;
    held.c_p(&p).erts_pause_proc_timer();
    let btm = held.btm.as_mut().expect("BTM held");
    crate::erts_get_scheduler_data(|esdp| {
        crate::erl_process::timer::erts_pause_bif_timers(esdp, &p, Some(btm))
    })
    .expect("suspend runs on a scheduler thread");
    activate_monitor(&mut held.c_p(&p));
    held.unlock(locks);
    true
}

/// `erts_proc_safelock(a, a_have_locks, a_need_locks, b, b_have_locks, b_need_locks)`:
/// [`proc_safelock`] on this thread's managed state.
// Port of erts/emulator/beam/erl_process_lock.c (erts_proc_safelock), OTP-29.1.1.
pub(crate) fn erts_proc_safelock(
    a: Option<ProcPtr>,
    a_have_locks: ErtsProcLocks,
    a_need_locks: ErtsProcLocks,
    b: ProcPtr,
    b_have_locks: ErtsProcLocks,
    b_need_locks: ErtsProcLocks,
) {
    proc_safelock(
        super::thr_progress::is_managed_thread(),
        a,
        a_have_locks,
        a_need_locks,
        b,
        b_have_locks,
        b_need_locks,
    );
}

/// Lock `b_need_locks` on `b` and `a_need_locks` on `a` (`c_p`): unlock those of `a`'s
/// held locks that would violate the lock order, then take everything in lock order. Locks of the
/// same order are taken on the process with the lower `common.id` first.
// Port of erts/emulator/beam/erl_process_lock.c:581-804 (proc_safelock), OTP-29.1.1.
fn proc_safelock(
    managed: bool,
    a: Option<ProcPtr>,
    a_have_locks: ErtsProcLocks,
    a_need_locks: ErtsProcLocks,
    b: ProcPtr,
    b_have_locks: ErtsProcLocks,
    b_need_locks: ErtsProcLocks,
) {
    let (p1, mut have_locks1, mut need_locks1, p2, mut have_locks2, mut need_locks2) = match a {
        Some(a) if a.id().word() < b.id().word() => (
            a,
            a_have_locks,
            a_need_locks,
            Some(b),
            b_have_locks,
            b_need_locks,
        ),
        Some(a) if a.id().word() > b.id().word() => (
            b,
            b_have_locks,
            b_need_locks,
            Some(a),
            a_have_locks,
            a_need_locks,
        ),
        Some(a) => {
            debug_assert!(a == b);
            (
                a,
                a_have_locks | b_have_locks,
                a_need_locks | b_need_locks,
                None,
                0,
                0,
            )
        }
        None => (b, b_have_locks, b_need_locks, None, 0, 0),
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
    let mut refc1 = None;
    let mut refc2 = None;
    let unlock_locks = unlock_mask & have_locks1;
    if unlock_locks != 0 {
        have_locks1 &= !unlock_locks;
        need_locks1 |= unlock_locks;
        if !managed && have_locks1 == 0 {
            refc1 = Some(p1.inc_refc());
        }
        p1.erts_proc_unlock(unlock_locks);
    }
    let unlock_locks = unlock_mask & have_locks2;
    if unlock_locks != 0 {
        have_locks2 &= !unlock_locks;
        need_locks2 |= unlock_locks;
        let p2 = p2.expect("held locks belong to a process");
        if !managed && have_locks2 == 0 {
            refc2 = Some(p2.inc_refc());
        }
        p2.erts_proc_unlock(unlock_locks);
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
            p1.erts_proc_lock(locks);
            have_locks1 |= locks;
            need_locks1 &= !locks;
        } else if need_locks2 & lock != 0 {
            while lock_no <= ERTS_PROC_LOCK_MAX_BIT && need_locks1 & lock == 0 {
                lock_mask |= lock;
                lock_no += 1;
                lock = 1 << lock_no;
            }
            let locks = need_locks2 & lock_mask;
            p2.expect("requested locks belong to a process")
                .erts_proc_lock(locks);
            have_locks2 |= locks;
            need_locks2 &= !locks;
        } else {
            lock_no += 1;
        }
    }
    debug_assert_eq!(need_locks1 | need_locks2, 0);
    let _ = (have_locks1, have_locks2);
    drop(refc1);
    drop(refc2);
}

/// `ERTS_PROC_IS_EXITING(p)`.
fn erts_proc_is_exiting(p: &Process) -> bool {
    p.proc_state().read_acqb().intersects(psflg::EXITING)
}

/// Look up a process and return it with the requested locks held.
// Port of erts/emulator/beam/erl_process_lock.h (erts_pid2proc), OTP-29.1.1.
pub(crate) fn erts_pid2proc(
    c_p: Option<ProcPtr>,
    c_p_locks: ErtsProcLocks,
    pid: Pid,
    target_locks: ErtsProcLocks,
) -> Option<ProcPtr> {
    erts_pid2proc_opt(c_p, c_p_locks, pid, target_locks, 0)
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
    let unmanaged = !super::thr_progress::is_managed_thread();
    let flags = if unmanaged { ERTS_P2P_FLG_INC_REFC } else { 0 };
    let proc = erts_pid2proc_opt(None, 0, pid, ERTS_PROC_LOCK_STATUS, flags)?;
    let _reference = unmanaged.then(|| proc.adopt_pid2proc_refc());
    let mut status = super::StatusLock::from_held(proc.native_abi());
    Some(body(&proc, &mut status))
}

/// Return a locked process, NULL, or `&erts_invalid_process` on trylock contention.
/// A caller passing `ERTS_P2P_FLG_INC_REFC` owns one reference to a returned live process.
// Port of erts/emulator/beam/erl_process_lock.c (erts_pid2proc_opt), OTP-29.1.1.
pub(crate) fn erts_pid2proc_opt(
    c_p: Option<ProcPtr>,
    c_p_have_locks: ErtsProcLocks,
    pid: Pid,
    pid_need_locks: ErtsProcLocks,
    flags: u32,
) -> Option<ProcPtr> {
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
    let inc_refc = flags & ERTS_P2P_FLG_INC_REFC != 0;
    let allow_exiting = flags & ERTS_P2P_FLG_ALLOW_OTHER_X != 0;
    let need_locks = if let Some(c_p) = c_p.filter(|p| p.pid() == pid) {
        if !allow_exiting && erts_proc_is_exiting(&c_p) {
            return None;
        }
        let need_locks = pid_need_locks & !c_p_have_locks;
        if need_locks == 0 {
            if inc_refc {
                c_p.inc_refc().into_raw();
            }
            return Some(c_p);
        }
        need_locks
    } else {
        pid_need_locks
    };
    let delay = crate::erts_thr_progress_unmanaged_delay();
    let table = erts_proc();
    let proc = crate::erl_process::proc_tab_lookup_raw(pid, ProcRef::ptr)?;
    let busy = need_locks != 0 && !proc.erts_proc_trylock(need_locks);
    if busy && flags & ERTS_P2P_FLG_TRY_LOCK != 0 {
        return Some(ERTS_PROC_LOCK_BUSY);
    }

    let reference = inc_refc.then(|| proc.inc_refc());
    let mut dec_refc_proc = None;
    if busy {
        let managed = delay.is_managed();
        if !managed {
            dec_refc_proc = Some(proc.inc_refc());
        }
        delay.continue_();
        proc_safelock(
            managed,
            c_p,
            c_p_have_locks,
            c_p_have_locks,
            proc,
            0,
            need_locks,
        );
    } else {
        delay.continue_();
    }

    if need_locks != 0
        && if allow_exiting {
            table
                .erts_ptab_pix2intptr(crate::erl_process::proc_tab_index(pid))
                .load(Ordering::Relaxed)
                .cast::<Process>()
                != proc.task_ptr()
        } else {
            erts_proc_is_exiting(&proc)
        }
    {
        proc.erts_proc_unlock(need_locks);
        return None;
    }

    if let Some(reference) = reference {
        reference.into_raw();
    }
    drop(dec_refc_proc);
    Some(proc)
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
    let caller_ptr = caller.and_then(|p| ProcPtr::from_ptr(std::ptr::from_ref(p).cast_mut()));
    let target_ptr = ProcPtr::from_ptr(std::ptr::from_ref(target).cast_mut()).unwrap();
    proc_safelock(
        super::thr_progress::is_managed_thread(),
        caller_ptr,
        have,
        need,
        target_ptr,
        0,
        ERTS_PROC_LOCK_MAIN,
    );
    *caller_locked = caller.is_some();
    let main = super::MainLock::from_held(target.native_abi());
    let result = body();
    drop(main);
    result
}

impl ProcRef {
    /// `body` on this process as `c_p` between `erts_proc_lock(p, ERTS_PROC_LOCKS_ALL)` and
    /// `erts_proc_unlock(p, ERTS_PROC_LOCKS_ALL)`, blocking in lock order.
    // Port of erts/emulator/beam/dist.c:5050-5066 (setnode_2: erts_proc_lock(net_kernel,
    // ERTS_PROC_LOCKS_ALL)), OTP-29.1.1.
    pub(crate) fn with_all_locks<R>(&self, body: impl FnOnce(&mut crate::CP<'_>) -> R) -> R {
        let mut held = ProcLocksHeld::new(self);
        held.lock(ERTS_PROC_LOCKS_ALL);
        let result = body(&mut held.c_p(self));
        held.unlock(ERTS_PROC_LOCKS_ALL);
        result
    }
}

impl ProcRef {
    /// Change a tracee's refs with MAIN on the caller and ALL on the tracee.
    // Port of erts/emulator/beam/erl_bif_trace.c:853 (start_trace), OTP-29.1.1.
    pub fn erts_change_proc_tracee<R>(
        &self,
        pid: Pid,
        sensitive: u32,
        change: impl FnOnce(&ProcRef, ErtsProcLocks, &mut crate::ErtsTracerRefs) -> R,
    ) -> Option<R> {
        let current = self.ptr();
        let target = erts_pid2proc(Some(current), ERTS_PROC_LOCK_MAIN, pid, ERTS_PROC_LOCKS_ALL)?;
        let result = target
            .change_tracee_locked(sensitive, |refs| change(&target, ERTS_PROC_LOCKS_ALL, refs));
        target.erts_proc_unlock(if target == current {
            ERTS_PROC_LOCKS_ALL_MINOR
        } else {
            ERTS_PROC_LOCKS_ALL
        });
        Some(result)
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
        self.proc_state().read_bor_relb(psflg::FREE);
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
#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;
    use std::sync::mpsc;

    // erl_process_lock.c:640-651 (proc_safelock, `a_proc == b_proc`) reached from
    // erts_pid2proc_opt when `c_p` looks itself up (erlang:trace(self(), ..)) and the quick
    // trylock fails because another thread holds one of `c_p`'s minor locks (a sender's MSGQ).
    // The caller keeps MAIN and takes the union of both lock sets on the one process.
    #[test]
    fn safelock_c_p_is_proc_with_a_minor_lock_held_elsewhere() {
        let _scheduler = crate::boot::test_scheduler_unstarted(1);
        let process = crate::EmptyProcess::new();
        let p: &Process = &process;
        let c_p = ProcPtr::from_ptr(std::ptr::from_ref(p).cast_mut()).expect("non-null");
        p.erts_proc_lock(ERTS_PROC_LOCK_MAIN);
        let (locked_tx, locked_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                p.erts_proc_lock(ERTS_PROC_LOCK_MSGQ);
                locked_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                p.erts_proc_unlock(ERTS_PROC_LOCK_MSGQ);
            });
            locked_rx.recv().unwrap();
            // erts_pid2proc_opt's `erts_proc_raw_trylock__` fails on the held MSGQ.
            assert!(!p.erts_proc_trylock(ERTS_PROC_LOCKS_ALL_MINOR));
            assert_eq!(
                p.native_abi().lock.flags_read() & ERTS_PROC_LOCKS_ALL,
                ERTS_PROC_LOCK_MAIN | ERTS_PROC_LOCK_MSGQ
            );
            release_tx.send(()).unwrap();
            proc_safelock(
                true,
                Some(c_p),
                ERTS_PROC_LOCK_MAIN,
                ERTS_PROC_LOCK_MAIN,
                c_p,
                0,
                ERTS_PROC_LOCKS_ALL_MINOR,
            );
            assert!(p.lc_owns(ERTS_PROC_LOCKS_ALL));
            assert_eq!(
                p.native_abi().lock.flags_read() & ERTS_PROC_LOCKS_ALL,
                ERTS_PROC_LOCKS_ALL
            );
            p.erts_proc_unlock(ERTS_PROC_LOCKS_ALL_MINOR);
        });
        p.erts_proc_unlock(ERTS_PROC_LOCK_MAIN);
        assert_eq!(p.native_abi().lock.flags_read(), 0);
    }
}
