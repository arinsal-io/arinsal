//! Unit tests of `arinsal_term::erl_process_lock` (erl_process_lock.h/.c), on the runtime of the
//! one VM image.

use arinsal_term::erl_process_lock::*;
use similar_asserts::assert_eq;
use std::sync::atomic::{AtomicUsize, Ordering};

/// `in_order_locks` (static in erl_process_lock.c) seen through `erts_proc_lock`: a thread that
/// needs `need` while another holds `busy` takes only the locks below the lowest busy one
/// (`held`) and queues on that one.
fn waiter_takes_only_in_order_locks(busy: ErtsProcLocks, need: ErtsProcLocks, held: ErtsProcLocks) {
    let heap = arinsal_term::ProcessHeap::empty_process();
    let p = &heap.abi;
    let lck = &p.lock;
    erts_proc_unlock(p, ERTS_PROC_LOCKS_ALL);
    erts_proc_lock(p, busy);
    let lowest_busy = (busy & need).isolate_lowest_one();
    std::thread::scope(|scope| {
        let waiter = scope.spawn(|| {
            erts_proc_lock(p, need);
            erts_proc_unlock(p, need);
        });
        while lck.flags_read() & (lowest_busy << ERTS_PROC_LOCK_WAITER_SHIFT) == 0 {
            std::thread::yield_now();
        }
        assert_eq!(lck.flags_read() & ERTS_PROC_LOCKS_ALL, busy | held);
        erts_proc_unlock(p, busy);
        waiter.join().expect("waiter");
    });
    assert_eq!(lck.flags_read(), 0);
}

#[test]
fn in_order_locks_stops_below_the_lowest_busy_lock() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    // erl_process_lock.c:375 example: want 10111 with 00100 locked -> 00011.
    waiter_takes_only_in_order_locks(0b00100, 0b10111, 0b00011);
    waiter_takes_only_in_order_locks(0b00001, 0b00011, 0);
}

#[test]
fn uncontended_lock_sets_and_unlock_clears_the_bits() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let heap = arinsal_term::ProcessHeap::empty_process();
    let p = &heap.abi;
    let lck = &p.lock;
    assert_eq!(lck.flags_read(), ERTS_PROC_LOCKS_ALL, "erts_proc_lock_init");
    erts_proc_unlock(p, ERTS_PROC_LOCKS_ALL);
    // in_order_locks(0, 10111) = 10111: with nothing busy every lock is taken.
    erts_proc_lock(p, 0b10111);
    assert_eq!(lck.flags_read(), 0b10111);
    erts_proc_unlock(p, 0b10111);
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
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let heap = arinsal_term::ProcessHeap::empty_process();
    let p = &heap.abi;
    let lck = &p.lock;
    erts_proc_unlock(p, ERTS_PROC_LOCKS_ALL);
    let counter = AtomicUsize::new(0);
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
