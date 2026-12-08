//! Unit tests of `arinsal_term::FrequentReadRwLock` (ethr_mutex.c, `ETHR_RWMUTEX_TYPE_FREQUENT_READ`),
//! on the runtime of the one VM image.

use arinsal_term::FrequentReadRwLock;

struct Pair {
    a: u64,
    b: u64,
}

#[test]
fn readers_observe_only_complete_writes() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let lock = FrequentReadRwLock::new(Pair { a: 0, b: 0 });
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for _ in 0..2_000 {
                    let guard = lock.read();
                    assert_eq!(guard.a, guard.b);
                }
            });
        }
        scope.spawn(|| {
            for i in 0..2_000 {
                let mut guard = lock.write();
                guard.a = i;
                guard.b = i;
            }
        });
    });
}

#[test]
fn blocked_writer_and_reader_are_woken() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let lock = FrequentReadRwLock::new(Pair { a: 0, b: 0 });
    let reader = lock.read();
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            let mut guard = lock.write();
            guard.a = 1;
            guard.b = 1;
        });
        while lock.wait_flags() == 0 {
            std::thread::yield_now();
        }
        // The last reader leaving with a writer counted in the wait flags wakes it.
        drop(reader);
        writer.join().expect("writer");
    });
    let guard = lock.write();
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| lock.read().a);
        while lock.wait_flags() == 0 {
            std::thread::yield_now();
        }
        drop(guard);
        assert_eq!(reader.join().expect("reader"), 1);
    });
    assert_eq!(lock.wait_flags(), 0);
}
