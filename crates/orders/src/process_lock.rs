//! The locks of a process: the hand-over from the thread that unlocks to the ones that sleep.

use crate::model::atomic::AtomicU64;
use crate::model::{
    DEADLOCK, LOAD_BARRIER, Limit, Memory, as_thread, finds, holds, meanwhile, spawn, start,
};
use crate::term::erl_process_lock::{
    ERTS_PROC_LOCK_MAIN, ERTS_PROC_LOCK_MSGQ, ERTS_PROC_LOCK_STATUS, ERTS_PROC_LOCKS_ALL,
    ErtsProcLock, ErtsProcLocks, erts_proc_lock, erts_proc_lock_wait_until_released,
    erts_proc_trylock, erts_proc_unlock,
};
use crate::threads::Permanent;

/// What the locks see of a process.
pub struct NativeAbi {
    pub lock: ErtsProcLock,
    pub common: Common,
}
pub struct Common {
    pub id: AtomicU64,
}

/// What they use of `alloc/src/ethread.rs`, most of which is `thr_progress/src/ethread.rs`.
pub mod arinsal_alloc {
    pub mod ethread {
        pub use crate::thr_progress::ethread::{ErtsMtx, EthrMutexGuard};
        /// The spin counts of both kinds of threads are 0 here.
        pub fn erts_thr_get_main_status() -> bool {
            true
        }
    }
}

struct Locked {
    process: NativeAbi,
    /// What MAIN, MSGQ and STATUS protect.
    main: Memory,
    msgq: Memory,
    status: Memory,
}

impl Locked {
    /// Takes `locks`, changes what they protect and releases them.
    fn change(&self, locks: ErtsProcLocks) {
        erts_proc_lock(&self.process, locks);
        self.write(locks);
        erts_proc_unlock(&self.process, locks);
    }
    fn write(&self, locks: ErtsProcLocks) {
        for (lock, memory) in [
            (ERTS_PROC_LOCK_MAIN, &self.main),
            (ERTS_PROC_LOCK_MSGQ, &self.msgq),
            (ERTS_PROC_LOCK_STATUS, &self.status),
        ] {
            if locks & lock != 0 {
                memory.write();
            }
        }
    }
}

/// An unlocked process and `threads` threads that have each waited for it before.
fn process(threads: usize) -> Permanent<Locked> {
    let locked = Permanent::new(Locked {
        process: NativeAbi {
            lock: ErtsProcLock::new(),
            common: Common {
                id: AtomicU64::new(0x23),
            },
        },
        main: Memory::new(),
        msgq: Memory::new(),
        status: Memory::new(),
    });
    // "We always start with all locks locked."
    for id in 0..threads {
        let process = locked.clone();
        meanwhile(move || {
            as_thread(threads, || {
                erts_proc_unlock(&process.process, ERTS_PROC_LOCKS_ALL);
            });
        });
        as_thread(id, || erts_proc_lock(&locked.process, ERTS_PROC_LOCKS_ALL));
    }
    locked.write(ERTS_PROC_LOCKS_ALL);
    erts_proc_unlock(&locked.process, ERTS_PROC_LOCKS_ALL);
    locked
}

/// Thread `n` takes the `n`th locks.
fn contend(locks: &'static [ErtsProcLocks]) {
    let process = process(locks.len());
    start();
    let threads: Vec<_> = (1..locks.len())
        .map(|id| {
            let process = process.clone();
            spawn(id, move || process.change(locks[id]))
        })
        .collect();
    process.change(locks[0]);
    for thread in threads {
        thread.join().unwrap();
    }
    assert_eq!(
        process.process.lock.flags_read(),
        0,
        "a lock or a wait flag is left"
    );
}

fn two_for_one_lock() {
    contend(&[ERTS_PROC_LOCK_MAIN, ERTS_PROC_LOCK_MAIN]);
}

fn two_that_overlap() {
    contend(&[
        ERTS_PROC_LOCK_MAIN | ERTS_PROC_LOCK_STATUS,
        ERTS_PROC_LOCK_MSGQ | ERTS_PROC_LOCK_STATUS,
    ]);
}

/// A waiter is handed MAIN and has to go on waiting for STATUS.
fn three_that_overlap() {
    contend(&[
        ERTS_PROC_LOCK_MAIN,
        ERTS_PROC_LOCK_MAIN | ERTS_PROC_LOCK_STATUS,
        ERTS_PROC_LOCK_STATUS,
    ]);
}

fn three_for_one_lock() {
    contend(&[
        ERTS_PROC_LOCK_MSGQ,
        ERTS_PROC_LOCK_MSGQ,
        ERTS_PROC_LOCK_MSGQ,
    ]);
}

const TWO: Limit = Some(4);
const THREE: Limit = Some(2);

#[test]
fn one_lock_goes_from_thread_to_thread() {
    holds(TWO, two_for_one_lock);
}

#[test]
fn overlapping_locks_go_from_thread_to_thread() {
    holds(TWO, two_that_overlap);
}

#[test]
fn a_waiter_goes_on_waiting_for_its_next_lock() {
    holds(THREE, three_that_overlap);
}

#[test]
fn waiters_queue_up() {
    holds(THREE, three_for_one_lock);
}

/// `erts_proc_trylock` and `erts_proc_lock_wait_until_released` beside a holder.
#[test]
fn a_try_and_a_wait_for_the_release() {
    holds(TWO, || {
        let process = process(2);
        start();
        let other = spawn(1, {
            let process = process.clone();
            move || process.change(ERTS_PROC_LOCK_STATUS)
        });
        if erts_proc_trylock(&process.process, ERTS_PROC_LOCK_STATUS) {
            process.write(ERTS_PROC_LOCK_STATUS);
            erts_proc_unlock(&process.process, ERTS_PROC_LOCK_STATUS);
        }
        erts_proc_lock_wait_until_released(&process.process, ERTS_PROC_LOCK_STATUS);
        other.join().unwrap();
        assert_eq!(process.process.lock.flags_read(), 0);
    });
}

#[test]
fn finds_an_unlock_without_release() {
    let found = "Concurrent write accesses";
    finds(TWO, "unlock without release", found, two_for_one_lock);
}

/// The shipped code asserts that the lock word shows the locks that were handed over.
#[test]
fn finds_a_hand_over_without_release() {
    let found = "`left == right`";
    finds(TWO, "hand-over without release", found, two_for_one_lock);
}

#[test]
fn finds_a_wait_flag_cleared_late() {
    let fault = "wait flag cleared after the queue was released";
    finds(THREE, fault, DEADLOCK, three_for_one_lock);
}

#[test]
fn finds_a_waiter_that_resets_its_event_late() {
    let fault = "waiter that resets its event after the look";
    finds(TWO, fault, DEADLOCK, two_for_one_lock);
}

#[test]
fn finds_an_event_reset_with_a_load_barrier() {
    let fault = "event reset with a load barrier only";
    finds(TWO, fault, LOAD_BARRIER, two_for_one_lock);
}
