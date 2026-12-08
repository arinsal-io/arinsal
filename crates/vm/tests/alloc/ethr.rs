//! Tests of `arinsal_alloc::ethr`.

use arinsal_alloc::ethr::*;
use arinsal_alloc::ethread::{ErtsTid, EthrThrOpts, erts_thr_create};
use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

/// Bytes in a kilo word: `ethr_thr_create` stack sizes are given in kilo words.
const KW_BYTES: usize = std::mem::size_of::<usize>() * 1024;

/// The child's stack limit and the address of a local in its frame.
static REPORT: (Mutex<Option<(usize, usize)>>, Condvar) = (Mutex::new(None), Condvar::new());

extern "C" fn report_stack_limit(_arg: *mut c_void) -> *mut c_void {
    let limit = erts_get_stacklimit();
    let here = stack_marker();
    *REPORT.0.lock().unwrap() = Some((limit, here));
    REPORT.1.notify_all();
    std::ptr::null_mut()
}

#[test]
fn created_thread_has_a_limit_inside_its_stack() {
    arinsal_alloc::ethread::erts_thr_init(&arinsal_alloc::ethread::ErtsThrInitData::default());
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_alloc::ethread::erts_thr_late_init(&arinsal_alloc::ethread::ErtsThrLateInitData {
        mem: None,
        reader_groups: 0,
        main_threads: 1,
    });
    let opts = EthrThrOpts {
        detached: true,
        suggested_stack_size: 128,
        name: Some(c"ethr_test"),
    };
    let mut tid: ErtsTid = 0;
    erts_thr_create(
        &mut tid,
        report_stack_limit,
        std::ptr::null_mut(),
        Some(&opts),
    );
    let report = REPORT
        .1
        .wait_while(REPORT.0.lock().unwrap(), |report| report.is_none())
        .unwrap();
    let (limit, here) = report.unwrap();
    assert_ne!(limit, 0);
    assert!(here > limit);
    // 128 kilo words is 1 MiB on 64-bit.
    assert!(here - limit <= 128 * KW_BYTES);
    assert!(here - limit > 128 * KW_BYTES - 64 * 1024);
}

#[test]
fn foreign_thread_has_no_limit() {
    assert_eq!(thread::spawn(erts_get_stacklimit).join().unwrap(), 0);
}

#[test]
fn ethr_spinlock_excludes_contending_threads() {
    const THREADS: usize = 8;
    const ITERATIONS: usize = 20_000;

    let mut lock = EthrSpinlock::new();
    ethr_spinlock_init(&mut lock);
    let lock = Arc::new(lock);
    let inside = Arc::new(AtomicUsize::new(0));
    let entries = Arc::new(AtomicUsize::new(0));
    let workers: Vec<_> = (0..THREADS)
        .map(|_| {
            let lock = Arc::clone(&lock);
            let inside = Arc::clone(&inside);
            let entries = Arc::clone(&entries);
            thread::spawn(move || {
                for _ in 0..ITERATIONS {
                    ethr_spin_lock(&lock);
                    let previous = inside.fetch_add(1, Ordering::Relaxed);
                    entries.fetch_add(1, Ordering::Relaxed);
                    let remaining = inside.fetch_sub(1, Ordering::Relaxed);
                    ethr_spin_unlock(&lock);
                    assert_eq!(previous, 0);
                    assert_eq!(remaining, 1);
                }
            })
        })
        .collect();

    for worker in workers {
        worker.join().unwrap();
    }
    assert_eq!(entries.load(Ordering::Relaxed), THREADS * ITERATIONS);
    assert_eq!(ethr_spinlock_destroy(&lock), Ok(()));
}

#[test]
fn erts_spinlock_excludes_contending_threads() {
    const THREADS: usize = 8;
    const ITERATIONS: usize = 20_000;

    let mut lock = ErtsSpinlock::new();
    erts_spinlock_init(&mut lock);
    let lock = Arc::new(lock);
    let inside = Arc::new(AtomicUsize::new(0));
    let entries = Arc::new(AtomicUsize::new(0));
    let workers: Vec<_> = (0..THREADS)
        .map(|_| {
            let lock = Arc::clone(&lock);
            let inside = Arc::clone(&inside);
            let entries = Arc::clone(&entries);
            thread::spawn(move || {
                for _ in 0..ITERATIONS {
                    erts_spin_lock(&lock);
                    let previous = inside.fetch_add(1, Ordering::Relaxed);
                    entries.fetch_add(1, Ordering::Relaxed);
                    let remaining = inside.fetch_sub(1, Ordering::Relaxed);
                    erts_spin_unlock(&lock);
                    assert_eq!(previous, 0);
                    assert_eq!(remaining, 1);
                }
            })
        })
        .collect();

    for worker in workers {
        worker.join().unwrap();
    }
    assert_eq!(entries.load(Ordering::Relaxed), THREADS * ITERATIONS);
    assert_eq!(lock.destroy(), Ok(()));
}

#[test]
fn ethr_spinlock_destroy_reports_busy_lock() {
    let lock = EthrSpinlock::new();
    ethr_spin_lock(&lock);
    assert_eq!(ethr_spinlock_destroy(&lock), Err(SpinlockBusy));
    ethr_spin_unlock(&lock);
    assert_eq!(ethr_spinlock_destroy(&lock), Ok(()));
}
