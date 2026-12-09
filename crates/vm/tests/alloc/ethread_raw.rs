//! Tests of `arinsal_alloc::ethread::raw` (libethread: ethr_mutex.c, ethr_aux.c), on the
//! runtime of the one VM image, whose erl_start ran `erts_thr_init` and `erts_thr_late_init`.

use arinsal_alloc::ethread::raw::*;
use arinsal_alloc::ethread::{ErtsMtx, ErtsRwMtx};
use similar_asserts::assert_eq;
use std::pin::Pin;
use std::ptr;
use std::sync::atomic::AtomicI32;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Barrier, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const TYPES: [EthrRwMutexType; 3] = [
    EthrRwMutexType::Normal,
    EthrRwMutexType::FrequentRead,
    EthrRwMutexType::ExtremelyFrequentRead,
];

/// Boot the runtime with `+S main_threads` and `+rg groups`: erl_start's `erts_thr_late_init`
/// then sets up ethread with `groups` reader groups and `main_threads` main threads.
fn boot(groups: u16, main_threads: u16) {
    let groups = groups.max(1).to_string();
    arinsal_vm::nif_test_support::start_test_schedulers_with(
        usize::from(main_threads),
        &["-rg", &groups],
    );
}

/// The reader groups and main threads erl_start gives ethread for `+rg groups` and
/// `+S main_threads`: the main threads are capped at the configured CPUs, and a single main
/// thread gets no reader groups.
// Port of erts/emulator/beam/erl_cpu_topology.c (erts_early_init_cpu_topology), OTP-29.1.1.
fn late_init_topology(groups: u16, main_threads: u16) -> (u16, u16) {
    let configured =
        arinsal_alloc::cpuinfo::ErtsCpuInfo::erts_cpu_info_create().erts_get_cpu_configured();
    let main_threads = match u16::try_from(configured) {
        Ok(cpus) if cpus <= main_threads => cpus,
        _ => main_threads,
    };
    let groups = if main_threads <= 1 || groups <= 1 {
        0
    } else {
        groups.min(main_threads)
    };
    (groups, main_threads)
}

/// Three reader groups and four main threads, the topology `ethr_late_init(3, 4)` sets up on
/// any machine with four CPUs or more (a GitHub ARM runner has four).
fn init() {
    assert_eq!(
        late_init_topology(3, 4),
        (3, 4),
        "the ethread tests need four configured CPUs"
    );
    boot(3, 4);
}

fn register(group: u16, main: u16) {
    ethr_register_thread();
    // SAFETY: the test threads take their main IDs before acquiring any lock, and use them only
    // on the test's own locks, which no scheduler thread holding the same ID touches.
    unsafe {
        ethr_rwmutex_set_reader_group(group).unwrap();
        ethr_set_main_thread_status(main != 0, main).unwrap();
    }
}

#[test]
fn main_status_is_per_thread() {
    init();
    thread::spawn(|| {
        assert!(!erts_thr_get_main_status());
        register(0, 3);
        assert!(erts_thr_get_main_status());
        thread::spawn(|| assert!(!erts_thr_get_main_status()))
            .join()
            .unwrap();
        register(0, 0);
        assert!(!erts_thr_get_main_status());
    })
    .join()
    .unwrap();
}

fn new_lock(kind: EthrRwMutexType) -> EthrRwMutex {
    EthrRwMutex::with_options(EthrRwMutexOptions {
        kind,
        main_spincount: 0,
        aux_spincount: 0,
        ..Default::default()
    })
}

/// `tdata.ra[ix]` of a lock the test built with at least `ix + 1` reader slots.
fn slot(lock: &EthrRwMutex, ix: usize) -> &ReaderSlot {
    // SAFETY: every index the tests pass is below the topology's reader array length.
    unsafe { lock.readers(ix) }
}

fn wait_until(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "waiter did not enter the queue");
        thread::yield_now();
    }
}

#[test]
fn pthread_mutex_trylock_and_contention() {
    let mutex = std::pin::pin!(ErtsMtx::new());
    let mutex = mutex.as_ref();
    let counter = AtomicI32::new(0);
    let (tx, rx) = mpsc::channel();
    thread::scope(|scope| {
        let guard = mutex.lock();
        let count = &counter;
        scope.spawn(move || {
            assert!(mutex.try_lock().is_none());
            tx.send(()).unwrap();
            for _ in 0..1_000 {
                let _guard = mutex.lock();
                count.store(count.load(Relaxed) + 1, Relaxed);
            }
        });
        rx.recv().unwrap();
        counter.store(1, Relaxed);
        drop(guard);
        for _ in 0..1_000 {
            let _guard = mutex.lock();
            counter.store(counter.load(Relaxed) + 1, Relaxed);
        }
    });
    assert_eq!(counter.load(Relaxed), 2_001);
    assert!(mutex.try_lock().is_some());
}

#[test]
fn erts_mtx_raw_lock_and_unlock() {
    let mutex = std::pin::pin!(ErtsMtx::new());
    let mutex = mutex.as_ref();
    erts_mtx_lock(mutex);
    assert!(mutex.try_lock().is_none());
    // SAFETY: this thread holds `mutex` from `erts_mtx_lock` above.
    unsafe { erts_mtx_unlock(mutex) };
    assert!(mutex.try_lock().is_some());
}

#[test]
fn ts_event_busy_duplication_and_thread_reuse() {
    init();
    // `ethr_thr_create` returns only after the child has taken its event, so every runtime
    // thread has one once the runtime is up.
    let used = ethr_no_used_tse();
    for _ in 0..2 {
        thread::spawn(|| {
            register(2, 4);
            let tsa = get_ts_event();
            let tsb = get_ts_event();
            assert_ne!(ptr::from_ref(tsa.0), ptr::from_ref(tsb.0));
            assert_eq!(
                tsb.0.iflgs.load(Relaxed),
                INITED | ETHREAD | MAIN_THR | TMP | BUSY
            );
            assert_eq!(tsb.0.rgix.load(Relaxed), 2);
            assert_eq!(tsb.0.mtix.load(Relaxed), 4);
            assert_eq!(ptr::from_ref(peek_ts_event().0), ptr::from_ref(tsa.0));
            drop(tsb);
            let tsb = get_ts_event();
            assert_ne!(ptr::from_ref(tsa.0), ptr::from_ref(tsb.0));
        })
        .join()
        .unwrap();
    }
    // The events of the two exited threads are back in the pool.
    assert_eq!(ethr_no_used_tse(), used);
}

#[test]
fn reader_groups_and_private_main_slots() {
    init();
    for kind in TYPES {
        let lock = std::pin::pin!(new_lock(kind));
        let lock = lock.as_ref();
        assert_eq!(lock.kind(), kind);
        let expected = match kind {
            EthrRwMutexType::Normal => 0,
            EthrRwMutexType::FrequentRead => 5 * CACHE_LINE,
            EthrRwMutexType::ExtremelyFrequentRead => 6 * CACHE_LINE,
        };
        assert_eq!(lock.reader_array_size(), expected);
        let entered = Barrier::new(4);
        let leave = Barrier::new(4);
        thread::scope(|scope| {
            for (group, main) in [(2, 2), (2, 0), (3, 4)] {
                let entered = &entered;
                let leave = &leave;
                scope.spawn(move || {
                    register(group, main);
                    let _reader = lock.read();
                    entered.wait();
                    leave.wait();
                });
            }
            entered.wait();
            assert!(lock.try_write().is_none());
            match kind {
                EthrRwMutexType::Normal => assert_eq!(lock.flags(), 3),
                EthrRwMutexType::FrequentRead => {
                    assert_eq!(slot(&lock, 2).readers.load(Relaxed), 2);
                    assert_eq!(slot(&lock, 3).readers.load(Relaxed), 1);
                }
                EthrRwMutexType::ExtremelyFrequentRead => {
                    for ix in [0, 2, 4] {
                        assert_eq!(slot(&lock, ix).readers.load(Relaxed), 1);
                    }
                }
            }
            leave.wait();
        });
        assert!(lock.try_write().is_some());
    }
}

#[test]
fn rwmutex_hands_off_writers_and_batches_readers_in_queue_order() {
    init();
    for kind in TYPES {
        let lock = std::pin::pin!(new_lock(kind));
        let lock = lock.as_ref();
        let (tx, rx) = mpsc::channel();
        let readers_acquired = Barrier::new(3);
        thread::scope(|scope| {
            let initial = lock.write();
            let reader = |main, tx: mpsc::Sender<_>| {
                let readers_acquired = &readers_acquired;
                move || {
                    register(main % 3 + 1, main);
                    let _r = lock.read();
                    tx.send(main).unwrap();
                    readers_acquired.wait();
                }
            };
            scope.spawn(reader(2, tx.clone()));
            wait_until(|| lock.flags() & R_WAIT != 0);
            scope.spawn(|| {
                register(1, 1);
                let _w = lock.write();
                tx.send(1).unwrap();
            });
            wait_until(|| lock.flags() & W_WAIT != 0);
            scope.spawn(reader(3, tx.clone()));
            wait_until(|| {
                let _queue = lock.qlock();
                // The initial writer is still held; both readers must now be queued.
                let head = lock.queue_head().unwrap();
                !ptr::eq(head, lock.rq_end().unwrap())
            });
            assert!(lock.try_read().is_none());
            drop(initial);
            let a = rx.recv().unwrap();
            let b = rx.recv().unwrap();
            assert_eq!((a.min(b), a.max(b)), (2, 3));
            assert!(lock.try_read().is_none());
            readers_acquired.wait();
            assert_eq!(rx.recv().unwrap(), 1);
        });
        assert!(lock.try_read().is_some());
        assert!(lock.try_write().is_some());
    }
}

#[test]
fn mixed_contenders_for_all_rwmutex_types() {
    init();
    for kind in TYPES {
        let lock = std::pin::pin!(ErtsRwMtx::with_options(EthrRwMutexOptions {
            kind,
            ..Default::default()
        }));
        let lock = lock.as_ref();
        let value = AtomicI32::new(0);
        let active = AtomicI32::new(0);
        let start = Barrier::new(8);
        thread::scope(|scope| {
            for main in 1..=8 {
                let (value, active, start) = (&value, &active, &start);
                scope.spawn(move || {
                    // Four main threads; the other four contenders are not main threads.
                    register(main % 3 + 1, if main <= 4 { main } else { 0 });
                    start.wait();
                    for i in 0..3_000 {
                        if (i + main) % 4 == 0 {
                            let _write = lock.try_write().unwrap_or_else(|| lock.write());
                            assert_eq!(active.swap(-1, Relaxed), 0);
                            value.store(value.load(Relaxed) + 1, Relaxed);
                            assert_eq!(active.swap(0, Relaxed), -1);
                        } else {
                            let _read = lock.try_read().unwrap_or_else(|| lock.read());
                            assert!(active.fetch_add(1, Relaxed) >= 0);
                            let previous = value.load(Relaxed);
                            std::hint::spin_loop();
                            assert_eq!(value.load(Relaxed), previous);
                            assert!(active.fetch_sub(1, Relaxed) > 0);
                        }
                    }
                });
            }
        });
        assert_eq!(value.load(Relaxed), 6_000);
    }
}

fn reference_trace(groups: u16, main_threads: u16) {
    use std::fmt::Write;
    use std::path::Path;

    // The probe gets the topology the runtime gets on this machine.
    let (groups, main_threads) = late_init_topology(groups, main_threads);

    let output = arinsal_test_child::timeout()
        .args([
            "60",
            "erl",
            "+S",
            "1:1",
            "-noshell",
            "-eval",
            "io:format(\"~s/erts-~s\", [code:root_dir(), erlang:system_info(version)]), halt().",
        ])
        .output()
        .unwrap();
    if output.status.code() == Some(127) {
        eprintln!("skipping libethread differential: erl is unavailable");
        return;
    }
    assert!(
        output.status.success(),
        "erl: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let fixture = crate_dir.join("tests/alloc/fixtures/ethread_probe.c");
    let expected_otp_version =
        std::fs::read_to_string(crate_dir.join("../../third_party/otp/OTP_VERSION"))
            .unwrap()
            .trim()
            .to_owned();
    let expected_otp_major = expected_otp_version.split('.').next().unwrap();
    let expected_erts_vsn =
        std::fs::read_to_string(crate_dir.join("../../third_party/otp/erts/vsn.mk"))
            .unwrap()
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once('=')?;
                (k.trim() == "VSN").then(|| v.trim().to_owned())
            })
            .unwrap();
    let otp_dir = String::from_utf8(output.stdout).unwrap();
    let host_otp = Path::new(otp_dir.trim());
    let version = host_otp.file_name().unwrap();
    assert_eq!(version, format!("erts-{expected_erts_vsn}").as_str());
    let otp_dir = std::env::var_os("ARINSAL_OTP_ROOT").map_or_else(
        || host_otp.to_path_buf(),
        |root| Path::new(&root).join(version),
    );
    let otp_version = std::fs::read_to_string(
        otp_dir
            .parent()
            .unwrap()
            .join(format!("releases/{expected_otp_major}/OTP_VERSION")),
    )
    .unwrap();
    assert_eq!(otp_version.trim(), expected_otp_version);
    let scratch = crate_dir.join("../../tmp");
    std::fs::create_dir_all(&scratch).unwrap();
    let probe = scratch.join(format!("ethread-probe-{}", std::process::id()));
    let cc = std::env::var_os("CC").unwrap_or_else(|| "cc".into());
    let lib_flags = std::fs::read_to_string(otp_dir.join("include/internal/ethread.mk")).unwrap();
    let flags = |key| {
        lib_flags
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .unwrap()
            .split_whitespace()
    };
    let build = arinsal_test_child::timeout()
        .arg("60")
        .arg(cc)
        .args(flags("ETHR_DEFS="))
        .arg("-I")
        .arg(otp_dir.join("include"))
        .arg("-I")
        .arg(otp_dir.join("include/internal"))
        .arg(&fixture)
        .arg("-L")
        .arg(otp_dir.join("lib/internal"))
        .args(flags("ETHR_LIBS="))
        .arg("-o")
        .arg(&probe)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "cc: {}",
        String::from_utf8_lossy(&build.stderr)
    );
    let mut run = arinsal_test_child::timeout();
    run.arg("60");
    if let Some(runner) = std::env::var_os("ARINSAL_ETHREAD_PROBE_RUNNER") {
        run.arg(runner);
    }
    let output = run
        .arg(&probe)
        .args([groups.to_string(), main_threads.to_string()])
        .output()
        .unwrap();
    std::fs::remove_file(probe).unwrap();
    assert!(
        output.status.success(),
        "probe: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    boot(groups, main_threads);
    let plain = std::pin::pin!(ErtsMtx::new());
    let plain = plain.as_ref();
    let mut rust = format!(
        "layout {} {} {}\n",
        size_of::<ErtsMtx>(),
        size_of::<ErtsRwMtx>(),
        size_of::<TsEvent>()
    );
    for kind in TYPES {
        let lock = std::pin::pin!(new_lock(kind));
        let lock = lock.as_ref();
        let reader = lock.try_read();
        let blocked = lock.try_write().is_none();
        let read = reader.is_some();
        drop(reader);
        let write = lock.try_write();
        writeln!(
            rust,
            "rw {} {} {} {} {}",
            lock.kind() as u32,
            lock.reader_array_size(),
            i32::from(read),
            i32::from(blocked),
            i32::from(write.is_some())
        )
        .unwrap();
        if kind == EthrRwMutexType::ExtremelyFrequentRead && groups >= 2 && main_threads >= 5 {
            let _guard = plain.lock();
            thread::scope(|scope| {
                scope.spawn(|| {
                    register(2, 5);
                    let first = get_ts_event();
                    let second = get_ts_event();
                    let peek = peek_ts_event();
                    writeln!(
                        rust,
                        "event {} {} {} {} {}",
                        i32::from(!ptr::eq(first.0, second.0)),
                        i32::from(ptr::eq(first.0, peek.0)),
                        second.0.rgix.load(Relaxed),
                        second.0.mtix.load(Relaxed),
                        i32::from(second.0.iflgs.load(Relaxed) & TMP != 0)
                    )
                    .unwrap();
                    drop(peek);
                    drop(second);
                    drop(first);
                    writeln!(
                        rust,
                        "busy {} {} {}",
                        i32::from(plain.try_lock().is_none()),
                        i32::from(lock.try_read().is_none()),
                        i32::from(lock.try_write().is_none())
                    )
                    .unwrap();
                });
            });
        }
        drop(write);
        if groups >= 2 && main_threads >= 7 {
            reference_queue_trace(lock, &mut rust);
        }
    }
    assert_eq!(rust, String::from_utf8(output.stdout).unwrap());
}

fn reference_queue_trace(lock: Pin<&EthrRwMutex>, trace: &mut String) {
    use std::fmt::Write;

    let reader_entered = Barrier::new(3);
    let release_readers = Barrier::new(3);
    let writer_entered = AtomicI32::new(0);
    thread::scope(|scope| {
        let initial = lock.write();
        for main in [5, 7] {
            let reader_entered = &reader_entered;
            let release_readers = &release_readers;
            scope.spawn(move || {
                register(2, main);
                let _read = lock.read();
                reader_entered.wait();
                release_readers.wait();
            });
        }
        wait_until(|| {
            let queue = lock.qlock();
            let waiting = |ix| slot(&lock, ix).waiting_readers.load(Relaxed);
            let readers = match lock.kind() {
                EthrRwMutexType::Normal => lock.normal_waiting_readers(&queue),
                EthrRwMutexType::FrequentRead => waiting(2),
                EthrRwMutexType::ExtremelyFrequentRead => waiting(5) + waiting(7),
            };
            readers == 2
        });
        scope.spawn(|| {
            let _write = lock.write();
            writer_entered.store(1, Relaxed);
        });
        wait_until(|| lock.flags() & W_WAIT != 0);
        drop(initial);
        reader_entered.wait();

        let readers = |ix| slot(&lock, ix).readers.load(Relaxed);
        let (group, last) = match lock.kind() {
            EthrRwMutexType::Normal => ((lock.flags() & (R_WAIT - 1)) as i32, 0),
            EthrRwMutexType::FrequentRead => (readers(2), readers(0)),
            EthrRwMutexType::ExtremelyFrequentRead => (readers(5), readers(7)),
        };
        write!(
            trace,
            "queued {group} {last} {} {} ",
            i32::from(lock.try_read().is_none()),
            writer_entered.load(Relaxed)
        )
        .unwrap();
        release_readers.wait();
    });
    writeln!(trace, "{}", writer_entered.load(Relaxed)).unwrap();
}

#[test]
fn ethread_matches_installed_otp_with_reader_groups() {
    reference_trace(3, 8);
}

#[test]
fn ethread_matches_installed_otp_when_groups_cover_main_threads() {
    reference_trace(4, 4);
}

#[test]
fn ethread_matches_installed_otp_on_single_main_thread() {
    reference_trace(0, 1);
}

/// CPU count of the last thread `report_affinity` ran on.
#[cfg(target_os = "linux")]
static CHILD_AFFINITY: (std::sync::Mutex<Option<usize>>, std::sync::Condvar) =
    (std::sync::Mutex::new(None), std::sync::Condvar::new());

#[cfg(target_os = "linux")]
extern "C" fn report_affinity(_arg: *mut std::ffi::c_void) -> *mut std::ffi::c_void {
    let count = rustix::thread::sched_getaffinity(None).unwrap().count() as usize;
    *CHILD_AFFINITY.0.lock().unwrap() = Some(count);
    CHILD_AFFINITY.1.notify_all();
    ptr::null_mut()
}

/// sys.c `thr_create_prepare_child` → erl_cpu_topology.c `erts_sched_bind_atthrcreate_child`:
/// a thread created on a bound scheduler starts with the CPU set the runtime started with.
#[cfg(target_os = "linux")]
#[test]
fn thread_created_on_a_bound_scheduler_is_unbound() {
    let inherited = rustix::thread::sched_getaffinity(None).unwrap().count() as usize;
    if inherited < 2 {
        eprintln!("skipped: one CPU, binding cannot be observed");
        return;
    }
    arinsal_vm::nif_test_support::start_test_schedulers_with(2, &["-sbt", "db"]);
    let deadline = Instant::now() + Duration::from_secs(30);
    let (own, child) = loop {
        let (own, child) = arinsal_vm::nif_test_support::run_on_scheduler(1, || {
            let own = rustix::thread::sched_getaffinity(None).unwrap().count() as usize;
            *CHILD_AFFINITY.0.lock().unwrap() = None;
            let opts = arinsal_alloc::ethread::EthrThrOpts {
                detached: true,
                ..Default::default()
            };
            let mut tid: arinsal_alloc::ethread::ErtsTid = 0;
            arinsal_alloc::ethread::erts_thr_create(
                &mut tid,
                report_affinity,
                ptr::null_mut(),
                Some(&opts),
            );
            let child = CHILD_AFFINITY
                .1
                .wait_while(CHILD_AFFINITY.0.lock().unwrap(), |count| count.is_none())
                .unwrap()
                .unwrap();
            (own, child)
        });
        if own == 1 || Instant::now() > deadline {
            break (own, child);
        }
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(own, 1, "scheduler 1 is bound under +sbt db");
    assert_eq!(child, inherited);
}
