//! The process lock word: `p->lock`, one atomic flags word with a bit per process lock and a
//! waiter bit per lock, and the queues of threads waiting for each lock.
//!
//! Port of erts/emulator/beam/erl_process_lock.h (`erts_proc_lock_t`, erts_proc_raw_trylock__,
//! erts_proc_lock__, erts_proc_unlock__, erts_proc_trylock__ with ERTS_PROC_LOCK_OWN_IMPL and
//! ERTS_PROC_LOCK_ATOMIC_IMPL) and erl_process_lock.c (erts_pix_locks, erts_init_proc_lock,
//! enqueue_waiter, dequeue_waiter, try_aquire, transfer_locks, in_order_locks, wait_for_locks,
//! erts_proc_lock_failed, erts_proc_unlock_failed), OTP-29.1.1.

use crate::heap::NativeAbi;
use arinsal_thr_progress::ThreadEvent;
use arinsal_thr_progress::raw::{
    erts_tse_fetch, erts_tse_reset, erts_tse_return, erts_tse_set, erts_tse_wait,
    proc_lock_waiter_load,
};
use std::sync::atomic::{AtomicI32, AtomicPtr, AtomicU32, Ordering};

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
pub const ERTS_PROC_LOCK_MAX_BIT: u32 = 4;
/// `ERTS_PROC_LOCKS_ALL`.
pub const ERTS_PROC_LOCKS_ALL: ErtsProcLocks = (1 << (ERTS_PROC_LOCK_MAX_BIT + 1)) - 1;

/// `ERTS_PROC_LOCK_WAITER_SHIFT`: the waiter bit of lock `L` is `L << SHIFT`.
pub const ERTS_PROC_LOCK_WAITER_SHIFT: u32 = ERTS_PROC_LOCK_MAX_BIT + 1;
/// `ERTS_PIX_LOCKS_BITS`.
const ERTS_PIX_LOCKS_BITS: u32 = 10;
/// `ERTS_NO_OF_PIX_LOCKS`.
const ERTS_NO_OF_PIX_LOCKS: usize = 1 << ERTS_PIX_LOCKS_BITS;
/// erl_process_lock.c `ERTS_PROC_LOCK_SPIN_COUNT_MAX`.
const ERTS_PROC_LOCK_SPIN_COUNT_MAX: i32 = 2000;
/// erl_process_lock.c `ERTS_PROC_LOCK_SPIN_COUNT_SCHED_INC`.
const ERTS_PROC_LOCK_SPIN_COUNT_SCHED_INC: i32 = 32;
/// erl_process_lock.c `ERTS_PROC_LOCK_SPIN_COUNT_BASE`.
const ERTS_PROC_LOCK_SPIN_COUNT_BASE: i32 = 1000;
/// erl_process_lock.c `ERTS_PROC_LOCK_AUX_SPIN_COUNT`.
const ERTS_PROC_LOCK_AUX_SPIN_COUNT: i32 = 50;
/// erl_process_lock.c `ERTS_PROC_LOCK_SPIN_UNTIL_YIELD`.
const ERTS_PROC_LOCK_SPIN_UNTIL_YIELD: i32 = 25;

/// `erts_pix_lock_t`: a mutex on its own cache line.
#[repr(align(64))]
struct ErtsPixLock(parking_lot::Mutex<()>);

/// `erts_pix_locks[ERTS_NO_OF_PIX_LOCKS]`: the mutexes guarding the waiter queues and waiter
/// bits of the processes whose pid data hashes to each; a global array in erts as here.
// Port of erts/emulator/beam/erl_process_lock.c:113 (erts_pix_locks), OTP-29.1.1.
static ERTS_PIX_LOCKS: [ErtsPixLock; ERTS_NO_OF_PIX_LOCKS] =
    [const { ErtsPixLock(parking_lot::Mutex::new(())) }; ERTS_NO_OF_PIX_LOCKS];

/// erl_process_lock.c `proc_lock_spin_count` / `aux_thr_proc_lock_spin_count`.
static PROC_LOCK_SPIN_COUNT: AtomicI32 = AtomicI32::new(0);
static AUX_THR_PROC_LOCK_SPIN_COUNT: AtomicI32 = AtomicI32::new(0);

/// `erts_init_proc_lock(cpus)`: the spin counts of a contended process lock.
// Port of erts/emulator/beam/erl_process_lock.c:115-157 (erts_init_proc_lock), OTP-29.1.1.
pub fn erts_init_proc_lock(cpus: Option<usize>, no_schedulers: usize) {
    let (spin, aux) = match cpus {
        Some(cpus) if cpus > 1 => (
            ERTS_PROC_LOCK_SPIN_COUNT_BASE
                + ERTS_PROC_LOCK_SPIN_COUNT_SCHED_INC * no_schedulers as i32,
            ERTS_PROC_LOCK_AUX_SPIN_COUNT,
        ),
        Some(_) => (0, 0),
        // No of cpus unknown: assume multi proc, but be conservative.
        None => (
            ERTS_PROC_LOCK_SPIN_COUNT_BASE / 2,
            ERTS_PROC_LOCK_AUX_SPIN_COUNT / 2,
        ),
    };
    PROC_LOCK_SPIN_COUNT.store(spin.min(ERTS_PROC_LOCK_SPIN_COUNT_MAX), Ordering::Relaxed);
    AUX_THR_PROC_LOCK_SPIN_COUNT.store(aux, Ordering::Relaxed);
}

/// `erts_proc_lock_t`: the lock bits and waiter bits of every process lock in one word, and
/// the circular waiter queue of each lock (`queue[lock_ix]` is the first waiter,
/// `queue[lock_ix]->prev` the last). The pix lock guarding the queues is
/// `ERTS_PID2PIXLOCK(p->common.id)`, so the lock functions take the process.
#[derive(Debug)]
#[repr(C)]
pub struct ErtsProcLock {
    flags: AtomicU32,
    queue: [AtomicPtr<ThreadEvent>; ERTS_PROC_LOCK_MAX_BIT as usize + 1],
}

/// `ERTS_PID2PIXLOCK(PID)`: `&erts_pix_locks[internal_pid_data(PID) & (ERTS_NO_OF_PIX_LOCKS - 1)]`.
// Port of erts/emulator/beam/erl_process_lock.h (ERTS_PID2PIXLOCK) and erl_term.h
// (internal_pid_data: `pid >> _TAG_IMMED1_SIZE`), OTP-29.1.1.
#[inline]
fn erts_pid2pixlock(pid: u64) -> &'static parking_lot::Mutex<()> {
    const TAG_IMMED1_SIZE: u32 = 4;
    &ERTS_PIX_LOCKS[(pid >> TAG_IMMED1_SIZE) as usize & (ERTS_NO_OF_PIX_LOCKS - 1)].0
}

/// `ERTS_PROC_LOCK_FLGS_*_` with ERTS_PROC_LOCK_ATOMIC_IMPL.
impl ErtsProcLock {
    /// The lock word with every queue empty and every lock held by the creating thread ("We
    /// always start with all locks locked").
    // Port of erts/emulator/beam/erl_process_lock.c:1031-1092 (erts_proc_lock_init),
    // OTP-29.1.1.
    pub const fn new() -> Self {
        Self {
            flags: AtomicU32::new(ERTS_PROC_LOCKS_ALL),
            queue: [const { AtomicPtr::new(std::ptr::null_mut()) };
                ERTS_PROC_LOCK_MAX_BIT as usize + 1],
        }
    }

    /// `ERTS_PROC_LOCK_FLGS_READ_`.
    #[inline(always)]
    pub fn flags_read(&self) -> ErtsProcLocks {
        self.flags.load(Ordering::Relaxed)
    }

    /// `ERTS_PROC_LOCK_FLGS_BOR_ACQB_`.
    fn flags_bor_acqb(&self, mask: ErtsProcLocks) -> ErtsProcLocks {
        self.flags.fetch_or(mask, Ordering::Acquire)
    }

    /// `ERTS_PROC_LOCK_FLGS_BAND_`.
    fn flags_band(&self, mask: ErtsProcLocks) -> ErtsProcLocks {
        self.flags.fetch_and(mask, Ordering::Relaxed)
    }

    /// `ERTS_PROC_LOCK_FLGS_CMPXCHG_ACQB_`: the value read.
    #[inline(always)]
    fn flags_cmpxchg_acqb(&self, new: ErtsProcLocks, expected: ErtsProcLocks) -> ErtsProcLocks {
        match self
            .flags
            .compare_exchange(expected, new, Ordering::Acquire, Ordering::Relaxed)
        {
            Ok(old) | Err(old) => old,
        }
    }

    /// `ERTS_PROC_LOCK_FLGS_CMPXCHG_RELB_`: the value read.
    #[inline(always)]
    fn flags_cmpxchg_relb(&self, new: ErtsProcLocks, expected: ErtsProcLocks) -> ErtsProcLocks {
        match self
            .flags
            .compare_exchange(expected, new, Ordering::Release, Ordering::Relaxed)
        {
            Ok(old) | Err(old) => old,
        }
    }
}

impl Default for ErtsProcLock {
    fn default() -> Self {
        Self::new()
    }
}

/// `erts_proc_raw_trylock__(p, locks)`: 0 when every lock in `locks` was taken, else the
/// flags read, at least one of which is in `locks`; takes none then.
// Port of erts/emulator/beam/erl_process_lock.h:595-620 (erts_proc_raw_trylock__),
// OTP-29.1.1.
#[inline(always)]
pub fn erts_proc_raw_trylock(p: &NativeAbi, locks: ErtsProcLocks) -> ErtsProcLocks {
    let lck = &p.lock;
    let mut expct_lflgs = 0;
    loop {
        let lflgs = lck.flags_cmpxchg_acqb(expct_lflgs | locks, expct_lflgs);
        if lflgs == expct_lflgs {
            return 0;
        }
        if lflgs & locks != 0 {
            return lflgs;
        }
        // cmpxchg failed, try again (should be rare).
        expct_lflgs = lflgs;
    }
}

/// `erts_proc_lock(p, locks)`: `erts_proc_lock__(p, ERTS_PID2PIXLOCK(p->common.id), locks)`.
// Port of erts/emulator/beam/erl_process_lock.h:663-726 (erts_proc_lock__), OTP-29.1.1.
#[inline(always)]
pub fn erts_proc_lock(p: &NativeAbi, locks: ErtsProcLocks) {
    debug_assert_eq!(locks & !ERTS_PROC_LOCKS_ALL, 0);
    let old_lflgs = erts_proc_raw_trylock(p, locks);
    if old_lflgs != 0 {
        erts_proc_lock_failed(p, erts_pid2pixlock(p.self_pid), locks, old_lflgs);
    }
}

/// `erts_proc_trylock(p, locks)` (`erts_proc_trylock__`): whether every lock in `locks` was taken.
// Port of erts/emulator/beam/erl_process_lock.h:824-893 (erts_proc_trylock__), OTP-29.1.1.
#[inline(always)]
pub fn erts_proc_trylock(p: &NativeAbi, locks: ErtsProcLocks) -> bool {
    debug_assert_eq!(locks & !ERTS_PROC_LOCKS_ALL, 0);
    erts_proc_raw_trylock(p, locks) == 0
}

/// `erts_proc_lock_wait_until_released(p, locks)`: return once none of `locks` is held at the
/// time of the call; a held one is taken and released again, which waits for its holder.
// Port of erts/emulator/beam/erl_process_lock.h:988-1004 (erts_proc_lock_wait_until_released,
// ERTS_PROC_LOCK_ATOMIC_IMPL), OTP-29.1.1.
pub fn erts_proc_lock_wait_until_released(p: &NativeAbi, locks: ErtsProcLocks) {
    // ETHR_MEMBAR(ETHR_StoreLoad | ETHR_LoadLoad): the caller's stores (the signal in its buffer,
    // the state bits) are ordered before the read of the lock flags.
    std::sync::atomic::fence(Ordering::SeqCst);
    // ERTS_PROC_LOCK_FLGS_READ_ACQB_.
    if p.lock.flags.load(Ordering::Acquire) & locks != 0 {
        erts_proc_lock(p, locks);
        erts_proc_unlock(p, locks);
    }
}

/// `erts_proc_unlock(p, locks)` (`erts_proc_unlock__(p, ERTS_PID2PIXLOCK(p->common.id), ..)`): release every lock in `locks` nobody waits for;
/// the others are transferred to their first waiter.
// Port of erts/emulator/beam/erl_process_lock.h:735-822 (erts_proc_unlock__), OTP-29.1.1.
#[inline(always)]
pub fn erts_proc_unlock(p: &NativeAbi, locks: ErtsProcLocks) {
    let lck = &p.lock;
    let mut old_lflgs = lck.flags_read();
    debug_assert_eq!(locks & !ERTS_PROC_LOCKS_ALL, 0);
    debug_assert_eq!(locks, old_lflgs & locks);
    loop {
        // Atomically unlock every lock that has no waiter.
        let wait_locks = (old_lflgs >> ERTS_PROC_LOCK_WAITER_SHIFT) & locks;
        let want_lflgs = old_lflgs & (wait_locks | !locks);
        let new_lflgs = lck.flags_cmpxchg_relb(want_lflgs, old_lflgs);
        if new_lflgs != old_lflgs {
            old_lflgs = new_lflgs;
            continue;
        }
        if want_lflgs & locks != 0 {
            erts_proc_unlock_failed(p, erts_pid2pixlock(p.self_pid), want_lflgs & locks);
        }
        return;
    }
}

/// Append `wtr` to the waiter queue of lock `ix`.
// Port of erts/emulator/beam/erl_process_lock.c:189-204 (enqueue_waiter), OTP-29.1.1.
fn enqueue_waiter(lck: &ErtsProcLock, ix: usize, wtr: &'static ThreadEvent) {
    let wtr_ptr = std::ptr::from_ref(wtr).cast_mut();
    match proc_lock_waiter_load(&lck.queue[ix]) {
        None => {
            lck.queue[ix].store(wtr_ptr, Ordering::Relaxed);
            wtr.waiter.next.store(wtr_ptr, Ordering::Relaxed);
            wtr.waiter.prev.store(wtr_ptr, Ordering::Relaxed);
        }
        Some(first) => {
            let last = proc_lock_waiter_load(&first.waiter.prev).expect("queued waiter links");
            wtr.waiter
                .next
                .store(std::ptr::from_ref(first).cast_mut(), Ordering::Relaxed);
            wtr.waiter
                .prev
                .store(std::ptr::from_ref(last).cast_mut(), Ordering::Relaxed);
            last.waiter.next.store(wtr_ptr, Ordering::Relaxed);
            first.waiter.prev.store(wtr_ptr, Ordering::Relaxed);
        }
    }
}

/// Unlink the first waiter of lock `ix`.
// Port of erts/emulator/beam/erl_process_lock.c:206-232 (dequeue_waiter), OTP-29.1.1.
fn dequeue_waiter(lck: &ErtsProcLock, ix: usize) -> &'static ThreadEvent {
    let wtr = proc_lock_waiter_load(&lck.queue[ix]).expect("a waiter is queued");
    let next = proc_lock_waiter_load(&wtr.waiter.next).expect("queued waiter links");
    if std::ptr::eq(next, wtr) {
        lck.queue[ix].store(std::ptr::null_mut(), Ordering::Relaxed);
    } else {
        let prev = proc_lock_waiter_load(&wtr.waiter.prev).expect("queued waiter links");
        next.waiter
            .prev
            .store(std::ptr::from_ref(prev).cast_mut(), Ordering::Relaxed);
        prev.waiter
            .next
            .store(std::ptr::from_ref(next).cast_mut(), Ordering::Relaxed);
        lck.queue[ix].store(std::ptr::from_ref(next).cast_mut(), Ordering::Relaxed);
    }
    wtr
}

/// Take as many of `wtr`'s locks as possible in lock order, and queue it with the wait flag
/// set on the first one it cannot take. Called with the pix lock held.
// Port of erts/emulator/beam/erl_process_lock.c:234-280 (try_aquire), OTP-29.1.1.
fn try_aquire(lck: &ErtsProcLock, wtr: &'static ThreadEvent) {
    let mut got_locks: ErtsProcLocks = 0;
    let locks = wtr.waiter.uflgs.load(Ordering::Relaxed);
    debug_assert_ne!(got_locks, locks);
    for lock_no in 0..=ERTS_PROC_LOCK_MAX_BIT {
        let lock: ErtsProcLocks = 1 << lock_no;
        if locks & lock == 0 {
            continue;
        }
        let wflg = lock << ERTS_PROC_LOCK_WAITER_SHIFT;
        if !lck.queue[lock_no as usize]
            .load(Ordering::Relaxed)
            .is_null()
        {
            // Others already waiting.
            debug_assert_ne!(lck.flags_read() & wflg, 0);
            enqueue_waiter(lck, lock_no as usize, wtr);
            break;
        }
        let old_lflgs = lck.flags_bor_acqb(wflg | lock);
        if old_lflgs & lock != 0 {
            // Didn't get the lock.
            enqueue_waiter(lck, lock_no as usize, wtr);
            break;
        }
        // Got the lock; no one else can be waiting for it: remove the wait flag.
        got_locks |= lock;
        debug_assert_eq!(old_lflgs & wflg, 0);
        lck.flags_band(!wflg);
        if got_locks == locks {
            break;
        }
    }
    wtr.waiter.uflgs.fetch_and(!got_locks, Ordering::Relaxed);
}

/// Hand the locks in `trnsfr_lcks`, held by this thread, to their first waiters, letting each
/// take what more it can, and wake those that now hold all they wait for. Called with the
/// pix lock held, which it releases (erts' only caller passes `unlock` 1).
// Port of erts/emulator/beam/erl_process_lock.c:282-369 (transfer_locks), OTP-29.1.1.
fn transfer_locks(
    p: &NativeAbi,
    trnsfr_lcks: ErtsProcLocks,
    pix_guard: parking_lot::MutexGuard<'_, ()>,
) {
    let lck = &p.lock;
    let mut wake: Option<&'static ThreadEvent> = None;
    let mut unset_waiter: ErtsProcLocks = 0;
    for lock_no in 0..=ERTS_PROC_LOCK_MAX_BIT {
        let lock: ErtsProcLocks = 1 << lock_no;
        if trnsfr_lcks & lock == 0 {
            continue;
        }
        debug_assert_ne!(lck.flags_read() & (lock << ERTS_PROC_LOCK_WAITER_SHIFT), 0);
        let wtr = dequeue_waiter(lck, lock_no as usize);
        if lck.queue[lock_no as usize]
            .load(Ordering::Relaxed)
            .is_null()
        {
            unset_waiter |= lock;
        }
        debug_assert_ne!(wtr.waiter.uflgs.load(Ordering::Relaxed) & lock, 0);
        if wtr.waiter.uflgs.fetch_and(!lock, Ordering::Relaxed) & !lock != 0 {
            try_aquire(lck, wtr);
        }
        if wtr.waiter.uflgs.load(Ordering::Relaxed) == 0 {
            // The other thread got all locks it needs; it must be woken.
            let next = wake.map_or(std::ptr::null_mut(), |w| std::ptr::from_ref(w).cast_mut());
            wtr.waiter.next.store(next, Ordering::Relaxed);
            wake = Some(wtr);
        }
    }
    if unset_waiter != 0 {
        lck.flags_band(!(unset_waiter << ERTS_PROC_LOCK_WAITER_SHIFT));
    }
    drop(pix_guard);
    let Some(mut wake) = wake else {
        return;
    };
    loop {
        // Read the link before the waiter may run on: once `uaflgs` is clear it owns its tse.
        let next = proc_lock_waiter_load(&wake.waiter.next);
        // Release: the waiter reads the data of the transferred locks after it sees 0.
        wake.waiter.uaflgs.store(0, Ordering::Release);
        erts_tse_set(wake);
        match next {
            Some(next) => wake = next,
            None => break,
        }
    }
}

/// The locks in `need_locks` not locked in `in_use`, but none above the lowest one in use, so
/// locks are never taken out of order.
// Port of erts/emulator/beam/erl_process_lock.c:371-391 (in_order_locks), OTP-29.1.1.
#[inline]
fn in_order_locks(in_use: ErtsProcLocks, need_locks: ErtsProcLocks) -> ErtsProcLocks {
    let busy = in_use & need_locks;
    let lowest_busy = busy.isolate_lowest_one();
    need_locks & lowest_busy.wrapping_sub(1)
}

/// Take the locks one at a time in lock order and sleep on the lowest one that is busy until
/// every needed lock was transferred to this thread.
// Port of erts/emulator/beam/erl_process_lock.c:393-472 (wait_for_locks), OTP-29.1.1.
fn wait_for_locks(
    p: &NativeAbi,
    pixlck: &'static parking_lot::Mutex<()>,
    locks: ErtsProcLocks,
    need_locks: ErtsProcLocks,
) {
    let lck = &p.lock;
    let wtr = erts_tse_fetch();
    wtr.waiter.uflgs.store(need_locks, Ordering::Relaxed);
    debug_assert_eq!(need_locks & !ERTS_PROC_LOCKS_ALL, 0);
    let pix_guard = pixlck.lock();
    try_aquire(lck, wtr);
    if wtr.waiter.uflgs.load(Ordering::Relaxed) == 0 {
        drop(pix_guard);
    } else {
        // We didn't get them all; need to wait.
        wtr.waiter.uaflgs.store(1, Ordering::Relaxed);
        drop(pix_guard);
        loop {
            erts_tse_reset(wtr);
            if wtr.waiter.uaflgs.load(Ordering::Acquire) == 0 {
                break;
            }
            // When woken, every needed lock was acquired by other threads and transferred to
            // this one; a wakeup may also be spurious.
            erts_tse_wait(wtr);
        }
        debug_assert_eq!(wtr.waiter.uflgs.load(Ordering::Relaxed), 0);
    }
    debug_assert_eq!(locks, lck.flags_read() & locks);
    erts_tse_return(wtr);
}

/// `erts_proc_lock()` could not take every lock in `locks`: spin, taking what can be taken in
/// lock order, then wait for the rest.
// Port of erts/emulator/beam/erl_process_lock.c:474-547 (erts_proc_lock_failed), OTP-29.1.1.
#[cold]
#[inline(never)]
fn erts_proc_lock_failed(
    p: &NativeAbi,
    pixlck: &'static parking_lot::Mutex<()>,
    locks: ErtsProcLocks,
    old_lflgs: ErtsProcLocks,
) {
    let lck = &p.lock;
    let mut until_yield = ERTS_PROC_LOCK_SPIN_UNTIL_YIELD;
    let thr_spin_count = if arinsal_alloc::ethread::erts_thr_get_main_status() {
        PROC_LOCK_SPIN_COUNT.load(Ordering::Relaxed)
    } else {
        AUX_THR_PROC_LOCK_SPIN_COUNT.load(Ordering::Relaxed)
    };
    let mut spin_count = thr_spin_count;
    let mut need_locks = locks;
    let mut olflgs = old_lflgs;
    while need_locks != 0 {
        let can_grab = in_order_locks(olflgs, need_locks);
        if can_grab == 0 {
            // Someone already has the lowest-numbered lock we want.
            let spun_out = spin_count <= 0;
            spin_count -= 1;
            if spun_out {
                wait_for_locks(p, pixlck, locks, need_locks);
                return;
            }
            std::hint::spin_loop();
            until_yield -= 1;
            if until_yield == 0 {
                until_yield = ERTS_PROC_LOCK_SPIN_UNTIL_YIELD;
                std::thread::yield_now();
            }
            olflgs = lck.flags_read();
        } else {
            // Try to grab all of the grabbable locks at once.
            let grabbed = olflgs | can_grab;
            let nflgs = lck.flags_cmpxchg_acqb(grabbed, olflgs);
            if nflgs == olflgs {
                olflgs = grabbed;
                need_locks &= !can_grab;
                // Progress was made: reset the spin count.
                spin_count = thr_spin_count;
            } else {
                olflgs = nflgs;
            }
        }
    }
}

/// `erts_proc_unlock()` left the locks in `wait_locks` locked because threads wait for them:
/// transfer them.
// Port of erts/emulator/beam/erl_process_lock.c:549-563 (erts_proc_unlock_failed),
// OTP-29.1.1.
#[cold]
#[inline(never)]
fn erts_proc_unlock_failed(
    p: &NativeAbi,
    pixlck: &'static parking_lot::Mutex<()>,
    wait_locks: ErtsProcLocks,
) {
    let pix_guard = pixlck.lock();
    transfer_locks(p, wait_locks, pix_guard);
}

#[cfg(test)]
mod tests {
    use super::*;

    use similar_asserts::assert_eq;

    #[test]
    fn in_order_locks_stops_below_the_lowest_busy_lock() {
        // erl_process_lock.c:375 example: want 10111 with 00100 locked -> 00011.
        assert_eq!(in_order_locks(0b00100, 0b10111), 0b00011);
        assert_eq!(in_order_locks(0, 0b10111), 0b10111);
        assert_eq!(in_order_locks(0b00001, 0b00011), 0);
    }

    #[test]
    fn uncontended_lock_sets_and_unlock_clears_the_bits() {
        let heap = crate::ProcessHeap::empty_process();
        let p = &heap.abi;
        let lck = &p.lock;
        assert_eq!(lck.flags_read(), ERTS_PROC_LOCKS_ALL, "erts_proc_lock_init");
        erts_proc_unlock(p, ERTS_PROC_LOCKS_ALL);
        erts_proc_lock(p, ERTS_PROC_LOCK_MAIN | ERTS_PROC_LOCK_MSGQ);
        assert_eq!(lck.flags_read(), ERTS_PROC_LOCK_MAIN | ERTS_PROC_LOCK_MSGQ);
        assert!(!erts_proc_trylock(
            p,
            ERTS_PROC_LOCK_MSGQ | ERTS_PROC_LOCK_STATUS
        ));
        assert_eq!(
            lck.flags_read(),
            ERTS_PROC_LOCK_MAIN | ERTS_PROC_LOCK_MSGQ,
            "a failed trylock takes none"
        );
        erts_proc_unlock(p, ERTS_PROC_LOCK_MSGQ);
        assert_eq!(lck.flags_read(), ERTS_PROC_LOCK_MAIN);
        erts_proc_unlock(p, ERTS_PROC_LOCK_MAIN);
        assert_eq!(lck.flags_read(), 0);
    }

    #[test]
    fn contended_locks_are_transferred_to_sleeping_waiters() {
        // Spin count 0: every contended lock goes straight to wait_for_locks.
        let heap = crate::ProcessHeap::empty_process();
        let p = &heap.abi;
        let lck = &p.lock;
        erts_proc_unlock(p, ERTS_PROC_LOCKS_ALL);
        let counter = std::sync::atomic::AtomicUsize::new(0);
        let both = ERTS_PROC_LOCK_MAIN | ERTS_PROC_LOCK_STATUS;
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..2000 {
                        erts_proc_lock(p, both);
                        let seen = counter.load(Ordering::Relaxed);
                        counter.store(seen + 1, Ordering::Relaxed);
                        erts_proc_unlock(p, ERTS_PROC_LOCK_STATUS);
                        erts_proc_unlock(p, ERTS_PROC_LOCK_MAIN);
                    }
                });
            }
        });
        assert_eq!(counter.load(Ordering::Relaxed), 8000);
        assert_eq!(lck.flags_read(), 0, "no lock or waiter bit is left");
    }
}
