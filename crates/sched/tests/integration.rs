use arinsal_sched::unique::ordinary_ref_words;
use arinsal_sched::{
    Config, ErtsThrPrgrLaterOp, Pid, Scheduler, Signal, Task,
    erts_schedule_thr_prgr_later_cleanup_op_current,
};
use similar_asserts::assert_eq;
pub mod common;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type Recorded = (Pid, Pid, u32, bool);
struct Collector {
    abi: arinsal_term::NativeAbi,
    output: Arc<Mutex<Vec<Recorded>>>,
}
impl Task for Collector {
    const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, abi);
    fn native_abi_mut(&mut self) -> &mut arinsal_term::NativeAbi {
        &mut self.abi
    }
    type Message = u32;
    type SchedulerData = ();
    fn run(
        c_p: &mut arinsal_sched::CP<'_, Self>,
        esdp: &arinsal_sched::ErtsSchedulerData<Self>,
        _: u32,
        _calls: &mut u32,
    ) {
        esdp.with_ctx(c_p, |c_p, ctx| {
            let this = c_p.task();
            while let Some(node) = ctx.receive() {
                let from = node.from();
                if node.is_message() {
                    let message = node.message_words();
                    let n = message.term.as_small().expect("a small message") as u32;
                    let entry = (
                        ctx.pid(),
                        Pid::from_term(from).expect("a pid sender"),
                        n,
                        false,
                    );
                    this.output.lock().unwrap().push(entry);
                    continue;
                }
                let entry = match node.into_value().payload {
                    Signal::Unlink { from, id } => {
                        (ctx.pid(), Pid::from_term(from).unwrap(), id as u32, true)
                    }
                    _ => panic!("unexpected signal"),
                };
                this.output.lock().unwrap().push(entry);
            }
            {
                let _ = ctx.clear_active_unless_queued();
            }
        })
    }
}

// erts guarantees the order of messages and signals only per sender/receiver pair, so the test
// asserts exactly that on real schedulers.
#[test]
fn per_pair_ordering_across_messages_and_signals() {
    // One runtime per OS process, as erts: every seed spawns its own twelve processes.
    let sched = start_scheduler(Config {
        workers: 2,
        max_processes: 128,
        ..Config::default()
    });
    for seed in 0..8u64 {
        let output = Arc::new(Mutex::new(Vec::new()));
        let receivers: Vec<_> = (0..4)
            .map(|_| {
                sched
                    .spawn(Collector {
                        abi: Default::default(),
                        output: output.clone(),
                    })
                    .unwrap()
            })
            .collect();
        let senders: Vec<_> = (0..8)
            .map(|_| {
                sched
                    .spawn(Collector {
                        abi: Default::default(),
                        output: output.clone(),
                    })
                    .unwrap()
            })
            .collect();
        let mut expected = vec![vec![Vec::new(); 8]; 4];
        let mut x = seed.wrapping_add(1);
        for sequence in 0..200 {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
            let r = ((x >> 32) as usize) % 4;
            let s = ((x >> 40) as usize) % 8;
            let signal = x & 1 == 0;
            if signal {
                sched
                    .signal(
                        senders[s],
                        receivers[r],
                        Signal::Unlink {
                            from: senders[s].into(),
                            id: sequence,
                        },
                    )
                    .unwrap();
            } else {
                sched
                    .send(
                        senders[s],
                        receivers[r],
                        arinsal_sched::erts_alloc_message_term(arinsal_term::Term::make_small(
                            sequence as i64,
                        )),
                    )
                    .unwrap();
            }
            expected[r][s].push((sequence as u32, signal));
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while output.lock().unwrap().len() < 200 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        let actual = output.lock().unwrap();
        assert_eq!(actual.len(), 200, "seed={seed}");
        for (r, receiver) in receivers.iter().enumerate() {
            for (s, sender) in senders.iter().enumerate() {
                let found: Vec<_> = actual
                    .iter()
                    .filter(|entry| entry.0 == *receiver && entry.1 == *sender)
                    .map(|entry| (entry.2, entry.3))
                    .collect();
                assert_eq!(
                    found, expected[r][s],
                    "seed={seed}, receiver={r}, sender={s}"
                );
            }
        }
    }
}

struct CountTask(Arc<AtomicUsize>, arinsal_term::NativeAbi);
impl Task for CountTask {
    const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, 1);
    fn native_abi_mut(&mut self) -> &mut arinsal_term::NativeAbi {
        &mut self.1
    }
    type Message = ();
    type SchedulerData = ();
    fn run(
        c_p: &mut arinsal_sched::CP<'_, Self>,
        esdp: &arinsal_sched::ErtsSchedulerData<Self>,
        _: u32,
        _calls: &mut u32,
    ) {
        esdp.with_ctx(c_p, |c_p, ctx| {
            let this = c_p.task();
            while ctx.receive().is_some() {
                this.0.fetch_add(1, Ordering::Relaxed);
            }
            {
                let _ = ctx.clear_active_unless_queued();
            }
        })
    }
}

#[test]
fn million_tasks_ten_workers_no_lost_wakeup() {
    let counter = Arc::new(AtomicUsize::new(0));
    let sched = start_scheduler(Config {
        workers: 10,
        max_processes: 1_000_000,
        ..Config::default()
    });
    let mut pids = Vec::with_capacity(1_000_000);
    for _ in 0..1_000_000 {
        pids.push(
            sched
                .spawn(CountTask(counter.clone(), Default::default()))
                .unwrap(),
        );
    }
    let sends = 40_000;
    std::thread::scope(|scope| {
        for worker in 0..10 {
            let sched = &sched;
            let pids = &pids;
            scope.spawn(move || {
                let mut x = worker as u64 + 1;
                for _ in 0..sends / 10 {
                    x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                    let to = pids[(x as usize) % pids.len()];
                    sched
                        .send(
                            pids[worker],
                            to,
                            arinsal_sched::erts_alloc_message_term(arinsal_term::Term::NIL),
                        )
                        .unwrap();
                }
            });
        }
    });
    let deadline = Instant::now() + Duration::from_secs(90);
    while counter.load(Ordering::Relaxed) < sends && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(counter.load(Ordering::Relaxed), sends);
}

struct SchedulingProbe {
    abi: arinsal_term::NativeAbi,
    active: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
    release: Arc<AtomicBool>,
    complete: Arc<AtomicUsize>,
}
impl Task for SchedulingProbe {
    const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, abi);
    fn native_abi_mut(&mut self) -> &mut arinsal_term::NativeAbi {
        &mut self.abi
    }
    type Message = ();
    type SchedulerData = ();
    fn run(
        c_p: &mut arinsal_sched::CP<'_, Self>,
        esdp: &arinsal_sched::ErtsSchedulerData<Self>,
        _budget: u32,
        _calls: &mut u32,
    ) {
        esdp.with_ctx(c_p, |c_p, ctx| {
            let this = c_p.task();
            let active = this.active.fetch_add(1, Ordering::AcqRel) + 1;
            this.peak.fetch_max(active, Ordering::AcqRel);
            while !this.release.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            this.active.fetch_sub(1, Ordering::AcqRel);
            this.complete.fetch_add(1, Ordering::Release);
            {
                ctx.erts_proc_exit_free(&mut 0);
            }
        })
    }
}

struct PriorityCounter {
    abi: arinsal_term::NativeAbi,
    count: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
}
impl Task for PriorityCounter {
    const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, abi);
    fn native_abi_mut(&mut self) -> &mut arinsal_term::NativeAbi {
        &mut self.abi
    }
    type Message = ();
    type SchedulerData = ();
    fn run(
        c_p: &mut arinsal_sched::CP<'_, Self>,
        esdp: &arinsal_sched::ErtsSchedulerData<Self>,
        _budget: u32,
        _calls: &mut u32,
    ) {
        esdp.with_ctx(c_p, |c_p, ctx| {
            let this = c_p.task();
            if this.stop.load(Ordering::Acquire) {
                return {
                    ctx.erts_proc_exit_free(&mut 0);
                };
            }
            this.count.fetch_add(1, Ordering::Relaxed);
        })
    }
}

#[test]
fn block_normal_limits_execution_to_one_normal_scheduler() {
    let scheduler = start_scheduler(Config {
        workers: 2,
        max_processes: 16,
        ..Config::default()
    });
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(AtomicBool::new(false));
    let complete = Arc::new(AtomicUsize::new(0));
    scheduler.set_normal_scheduling_blocked(true);
    scheduler
        .spawn_priority(
            SchedulingProbe {
                abi: Default::default(),
                active: active.clone(),
                peak: peak.clone(),
                release: release.clone(),
                complete: complete.clone(),
            },
            arinsal_sched::Priority::Normal,
        )
        .unwrap();
    scheduler
        .spawn_priority(
            SchedulingProbe {
                abi: Default::default(),
                active: active.clone(),
                peak: peak.clone(),
                release: release.clone(),
                complete: complete.clone(),
            },
            arinsal_sched::Priority::High,
        )
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(2);
    while active.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert_eq!(active.load(Ordering::Acquire), 1);
    std::thread::sleep(Duration::from_millis(25));
    assert_eq!(peak.load(Ordering::Acquire), 1);

    release.store(true, Ordering::Release);
    scheduler.set_normal_scheduling_blocked(false);
    let deadline = Instant::now() + Duration::from_secs(2);
    while complete.load(Ordering::Acquire) < 2 && Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert_eq!(complete.load(Ordering::Acquire), 2);
}

#[test]
fn low_priority_gets_one_quantum_per_eight_normal_quanta() {
    let scheduler = start_scheduler(Config {
        workers: 2,
        max_processes: 16,
        ..Config::default()
    });
    let normal = Arc::new(AtomicUsize::new(0));
    let low = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    scheduler.set_normal_scheduling_blocked(true);
    scheduler
        .spawn_priority(
            PriorityCounter {
                abi: Default::default(),
                count: normal.clone(),
                stop: stop.clone(),
            },
            arinsal_sched::Priority::Normal,
        )
        .unwrap();
    scheduler
        .spawn_priority(
            PriorityCounter {
                abi: Default::default(),
                count: low.clone(),
                stop: stop.clone(),
            },
            arinsal_sched::Priority::Low,
        )
        .unwrap();
    std::thread::sleep(Duration::from_millis(250));
    stop.store(true, Ordering::Release);
    scheduler.set_normal_scheduling_blocked(false);

    let normal = normal.load(Ordering::Relaxed) as f64;
    let low = low.load(Ordering::Relaxed) as f64;
    let low_share = low / (normal + low);
    assert!(
        low_share > 1.0 / 16.0 && low_share < 1.0 / 4.0,
        "low_share={low_share}; normal={normal}; low={low}"
    );
}

#[test]
fn hot_mailbox_repeated_waits_do_not_lose_wakes() {
    struct One(Arc<AtomicUsize>, arinsal_term::NativeAbi);
    impl Task for One {
        const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, 1);
        fn native_abi_mut(&mut self) -> &mut arinsal_term::NativeAbi {
            &mut self.1
        }
        type Message = ();
        type SchedulerData = ();
        fn run(
            c_p: &mut arinsal_sched::CP<'_, Self>,
            esdp: &arinsal_sched::ErtsSchedulerData<Self>,
            _: u32,
            _calls: &mut u32,
        ) {
            esdp.with_ctx(c_p, |c_p, ctx| {
                let this = c_p.task();
                if ctx.receive().is_some() {
                    this.0.fetch_add(1, Ordering::Relaxed);
                }
                {
                    let _ = ctx.clear_active_unless_queued();
                }
            })
        }
    }
    let count = Arc::new(AtomicUsize::new(0));
    let sched = start_scheduler(Config {
        workers: 4,
        max_processes: 1,
        ..Config::default()
    });
    let pid = sched.spawn(One(count.clone(), Default::default())).unwrap();
    std::thread::scope(|scope| {
        for _ in 0..4 {
            let sched = &sched;
            scope.spawn(move || {
                for _ in 0..25_000 {
                    sched
                        .send(
                            pid,
                            pid,
                            arinsal_sched::erts_alloc_message_term(arinsal_term::Term::NIL),
                        )
                        .unwrap();
                }
            });
        }
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    while count.load(Ordering::Relaxed) < 100_000 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(count.load(Ordering::Relaxed), 100_000);
}

#[test]
fn worker_blocks_preserve_sender_message_signal_order() {
    struct Work {
        abi: arinsal_term::NativeAbi,
        kind: WorkKind,
    }
    enum WorkKind {
        Producer(Pid),
        Sink(Arc<Mutex<Vec<(Pid, u32)>>>),
    }
    impl Task for Work {
        const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, abi);
        fn native_abi_mut(&mut self) -> &mut arinsal_term::NativeAbi {
            &mut self.abi
        }
        type Message = u32;
        type SchedulerData = ();
        fn run(
            c_p: &mut arinsal_sched::CP<'_, Self>,
            esdp: &arinsal_sched::ErtsSchedulerData<Self>,
            _: u32,
            _calls: &mut u32,
        ) {
            esdp.with_ctx(c_p, |c_p, ctx| match &mut c_p.task().kind {
                WorkKind::Producer(to) => {
                    for sequence in 0..1_000 {
                        if sequence % 2 == 0 {
                            ctx.send(
                                *to,
                                arinsal_sched::erts_alloc_message_term(
                                    arinsal_term::Term::make_small(sequence as i64),
                                ),
                            )
                            .unwrap();
                        } else {
                            ctx.signal(
                                *to,
                                Signal::Unlink {
                                    from: ctx.pid().into(),
                                    id: sequence as u64,
                                },
                            )
                            .unwrap();
                        }
                    }
                    {
                        ctx.erts_proc_exit_free(&mut 0);
                    }
                }
                WorkKind::Sink(output) => {
                    while let Some(node) = ctx.receive() {
                        let sender = node.from();
                        if node.is_message() {
                            let message = node.message_words();
                            let value = message.term.as_small().expect("a small message") as u32;
                            let from = Pid::from_term(sender).expect("a pid sender");
                            output.lock().unwrap().push((from, value));
                            continue;
                        }
                        let (from, sequence) = match node.into_value().payload {
                            Signal::Unlink { from, id } => {
                                (Pid::from_term(from).unwrap(), id as u32)
                            }
                            _ => panic!("unexpected event"),
                        };
                        output.lock().unwrap().push((from, sequence));
                    }
                    {
                        let _ = ctx.clear_active_unless_queued();
                    }
                }
            })
        }
    }
    let output = Arc::new(Mutex::new(Vec::new()));
    let sched = start_scheduler(Config {
        workers: 4,
        max_processes: 5,
        ..Config::default()
    });
    let sink = sched
        .spawn(Work {
            abi: Default::default(),
            kind: WorkKind::Sink(output.clone()),
        })
        .unwrap();
    let producers: Vec<_> = (0..4)
        .map(|_| {
            sched
                .spawn(Work {
                    abi: Default::default(),
                    kind: WorkKind::Producer(sink),
                })
                .unwrap()
        })
        .collect();
    let deadline = Instant::now() + Duration::from_secs(10);
    while output.lock().unwrap().len() < 4_000 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    let output = output.lock().unwrap();
    assert_eq!(output.len(), 4_000);
    for producer in producers {
        let found: Vec<_> = output
            .iter()
            .filter(|entry| entry.0 == producer)
            .map(|entry| entry.1)
            .collect();
        assert_eq!(found, (0..1_000).collect::<Vec<_>>());
    }
}

#[test]
fn ping_pong_gives_external_work_a_turn() {
    struct Work {
        abi: arinsal_term::NativeAbi,
        kind: WorkKind,
    }
    enum WorkKind {
        Ping(Pid, Arc<AtomicUsize>),
        Observe(Arc<AtomicUsize>, Arc<AtomicUsize>),
    }
    const LIMIT: usize = 1_000_000;
    impl Task for Work {
        const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, abi);
        fn native_abi_mut(&mut self) -> &mut arinsal_term::NativeAbi {
            &mut self.abi
        }
        type Message = ();
        type SchedulerData = ();
        fn run(
            c_p: &mut arinsal_sched::CP<'_, Self>,
            esdp: &arinsal_sched::ErtsSchedulerData<Self>,
            _: u32,
            _calls: &mut u32,
        ) {
            esdp.with_ctx(c_p, |c_p, ctx| match &mut c_p.task().kind {
                WorkKind::Ping(to, count) => {
                    if ctx.receive().is_some() {
                        let value = count.fetch_add(1, Ordering::Relaxed) + 1;
                        if value < LIMIT {
                            ctx.send(
                                *to,
                                arinsal_sched::erts_alloc_message_term(arinsal_term::Term::NIL),
                            )
                            .unwrap();
                        }
                    }
                    {
                        let _ = ctx.clear_active_unless_queued();
                    }
                }
                WorkKind::Observe(count, observed) => {
                    observed.store(count.load(Ordering::Relaxed), Ordering::Release);
                    {
                        ctx.erts_proc_exit_free(&mut 0);
                    }
                }
            })
        }
    }
    let count = Arc::new(AtomicUsize::new(0));
    let observed = Arc::new(AtomicUsize::new(usize::MAX));
    let sched = start_scheduler(Config {
        workers: 1,
        max_processes: 3,
        ..Config::default()
    });
    let first = Pid::new(0, 0);
    let second = Pid::new(1, 0);
    assert_eq!(
        sched
            .spawn(Work {
                abi: Default::default(),
                kind: WorkKind::Ping(second, count.clone())
            })
            .unwrap(),
        first
    );
    assert_eq!(
        sched
            .spawn(Work {
                abi: Default::default(),
                kind: WorkKind::Ping(first, count.clone())
            })
            .unwrap(),
        second
    );
    sched
        .send(
            first,
            first,
            arinsal_sched::erts_alloc_message_term(arinsal_term::Term::NIL),
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while count.load(Ordering::Relaxed) < 100 && Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert!(count.load(Ordering::Relaxed) >= 100);
    sched
        .spawn(Work {
            abi: Default::default(),
            kind: WorkKind::Observe(count.clone(), observed.clone()),
        })
        .unwrap();
    while observed.load(Ordering::Acquire) == usize::MAX && Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert!(observed.load(Ordering::Acquire) < LIMIT);
}

#[test]
fn pid_generation() {
    #[derive(Default)]
    struct Exit {
        abi: arinsal_term::NativeAbi,
    }
    impl Task for Exit {
        const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, abi);
        fn native_abi_mut(&mut self) -> &mut arinsal_term::NativeAbi {
            &mut self.abi
        }
        type Message = ();
        type SchedulerData = ();
        fn run(
            c_p: &mut arinsal_sched::CP<'_, Self>,
            esdp: &arinsal_sched::ErtsSchedulerData<Self>,
            _: u32,
            _calls: &mut u32,
        ) {
            esdp.with_ctx(c_p, |_c_p, ctx| {
                ctx.erts_proc_exit_free(&mut 0);
            })
        }
    }
    let sched = start_scheduler(Config {
        workers: 1,
        max_processes: 1,
        ..Config::default()
    });
    let first = sched.spawn(Exit::default()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while sched.lookup(first) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(!sched.lookup(first));
    let second = sched.spawn(Exit::default()).unwrap();
    // erts hands out the next free-ring data, not the slot just released.
    assert_eq!(first == second, false);
    assert_eq!(Pid::from_term(second.to_term().unwrap()), Some(second));
}

#[test]
fn timer_firing() {
    let counter = Arc::new(AtomicUsize::new(0));
    let sched = Arc::new(start_scheduler(Config {
        workers: 1,
        max_processes: 2,
        ..Config::default()
    }));
    let pid = sched
        .spawn(CountTask(counter.clone(), Default::default()))
        .unwrap();
    let cancelled = common::on_scheduler(&sched, 1, move |sched| {
        sched
            .start_timer(pid, 60_000, arinsal_term::Term::NIL)
            .unwrap()
    });
    // The owning scheduler accesses its timer (`access_sched_local_btm`).
    let remaining = common::on_scheduler(&sched, 1, move |_| {
        arinsal_sched::erts_get_scheduler_data::<CountTask, _>(|esdp| {
            arinsal_sched::erts_access_sched_local_btm(esdp, ordinary_ref_words(cancelled), true)
        })
        .unwrap()
    });
    assert!(matches!(remaining, Some(ms) if ms <= 60_000));
    common::on_scheduler(&sched, 1, move |sched| {
        sched.start_timer(pid, 10, arinsal_term::Term::NIL).unwrap();
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while counter.load(Ordering::Relaxed) == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(counter.load(Ordering::Relaxed), 1);
}

#[test]
fn threaded_timer_wakes_its_assigned_worker() {
    let count = Arc::new(AtomicUsize::new(0));
    let sched = Arc::new(start_scheduler(Config {
        workers: 4,
        max_processes: 4,
        ..Config::default()
    }));
    let pids: Vec<_> = (0..4)
        .map(|_| {
            sched
                .spawn(CountTask(count.clone(), Default::default()))
                .unwrap()
        })
        .collect();
    let target = pids[3];
    common::on_scheduler(&sched, 4, move |sched| {
        sched
            .start_timer(target, 20, arinsal_term::Term::NIL)
            .unwrap();
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while count.load(Ordering::Relaxed) == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(count.load(Ordering::Relaxed), 1);
}

/// One scheduler blocks thread progress while another collects scheduler statistics,
/// which waits for every other scheduler. The collector must not hold thread progress
/// while it waits, or both schedulers wait for each other forever.
struct ProgressRacer {
    abi: arinsal_term::NativeAbi,
    blocker: bool,
    rounds: Arc<AtomicUsize>,
    bound: bool,
}

impl Task for ProgressRacer {
    const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, abi);
    fn native_abi_mut(&mut self) -> &mut arinsal_term::NativeAbi {
        &mut self.abi
    }
    type Message = u32;
    type SchedulerData = ();
    fn run(
        c_p: &mut arinsal_sched::CP<'_, Self>,
        esdp: &arinsal_sched::ErtsSchedulerData<Self>,
        _: u32,
        _calls: &mut u32,
    ) {
        esdp.with_ctx(c_p, |c_p, ctx| {
            let this = c_p.task();
            if !this.bound {
                this.bound = true;
                ctx.bind_scheduler(if this.blocker { 1 } else { 2 });
                return;
            }
            for _ in 0..50 {
                if this.blocker {
                    ctx.block_thread_progress(Duration::ZERO);
                } else {
                    let _ = ctx.esdp().scheduler_stats(0);
                }
            }
            if this.rounds.fetch_add(1, Ordering::AcqRel) + 1 >= 400 {
                ctx.erts_proc_exit_free(&mut 0);
            }
        })
    }
}

#[test]
fn thread_progress_block_and_statistics_do_not_deadlock() {
    let sched = start_scheduler(Config {
        workers: 2,
        max_processes: 16,
        ..Config::default()
    });
    let blocker_rounds = Arc::new(AtomicUsize::new(0));
    let stats_rounds = Arc::new(AtomicUsize::new(0));
    for (blocker, rounds) in [(true, &blocker_rounds), (false, &stats_rounds)] {
        sched
            .spawn(ProgressRacer {
                abi: Default::default(),
                blocker,
                rounds: Arc::clone(rounds),
                bound: false,
            })
            .unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    while blocker_rounds.load(Ordering::Acquire) < 400 || stats_rounds.load(Ordering::Acquire) < 400
    {
        if Instant::now() >= deadline {
            let rounds = (
                blocker_rounds.load(Ordering::Acquire),
                stats_rounds.load(Ordering::Acquire),
            );
            // Deadlocked workers never finish, so dropping the scheduler would hang too.
            std::mem::forget(sched);
            panic!("thread progress deadlock after (blocker, stats) rounds {rounds:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A later operation waits for every slice that was running when it was scheduled, and does
/// not block the scheduler that scheduled it.
struct LaterWaiter {
    abi: arinsal_term::NativeAbi,
    spinner: bool,
    bound: bool,
    spinning: Arc<AtomicBool>,
    release: Arc<AtomicBool>,
    scheduled: Arc<AtomicBool>,
    fired: Arc<AtomicBool>,
    later_op: ErtsThrPrgrLaterOp,
}

fn later_waiter_fired(data: *mut ()) {
    // SAFETY: `data` is `Arc::into_raw` of the waiter's `fired` flag.
    let fired = unsafe { Arc::from_raw(data as *const AtomicBool) };
    fired.store(true, Ordering::Release);
}

impl Task for LaterWaiter {
    const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, abi);
    fn native_abi_mut(&mut self) -> &mut arinsal_term::NativeAbi {
        &mut self.abi
    }
    type Message = u32;
    type SchedulerData = ();
    fn run(
        c_p: &mut arinsal_sched::CP<'_, Self>,
        esdp: &arinsal_sched::ErtsSchedulerData<Self>,
        _: u32,
        _calls: &mut u32,
    ) {
        esdp.with_ctx(c_p, |c_p, ctx| {
            let this = c_p.task();
            if !this.bound {
                this.bound = true;
                ctx.bind_scheduler(if this.spinner { 1 } else { 2 });
                return;
            }
            if this.spinner {
                this.spinning.store(true, Ordering::Release);
                while !this.release.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
                return {
                    ctx.erts_proc_exit_free(&mut 0);
                };
            }
            if !this.spinning.load(Ordering::Acquire) {
                return;
            }
            let fired = Arc::into_raw(Arc::clone(&this.fired)) as *mut ();
            ctx.erts_schedule_thr_prgr_later_op(
                later_waiter_fired,
                fired,
                this.later_op.as_list_node(),
            );
            this.scheduled.store(true, Ordering::Release);
            {
                ctx.erts_proc_exit_free(&mut 0);
            }
        })
    }
}

#[test]
fn thread_progress_later_waits_for_running_slices_without_blocking() {
    let sched = start_scheduler(Config {
        workers: 2,
        max_processes: 16,
        ..Config::default()
    });
    let spinning = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let scheduled = Arc::new(AtomicBool::new(false));
    let fired = Arc::new(AtomicBool::new(false));
    for spinner in [true, false] {
        sched
            .spawn(LaterWaiter {
                abi: Default::default(),
                spinner,
                bound: false,
                spinning: Arc::clone(&spinning),
                release: Arc::clone(&release),
                scheduled: Arc::clone(&scheduled),
                fired: Arc::clone(&fired),
                later_op: ErtsThrPrgrLaterOp::new(),
            })
            .unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    while !scheduled.load(Ordering::Acquire) {
        assert!(Instant::now() < deadline, "later operation never scheduled");
        std::thread::sleep(Duration::from_millis(1));
    }
    std::thread::sleep(Duration::from_millis(50));
    assert!(
        !fired.load(Ordering::Acquire),
        "later operation ran while an older slice was still running"
    );
    release.store(true, Ordering::Release);
    while !fired.load(Ordering::Acquire) {
        assert!(Instant::now() < deadline, "later operation never ran");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// A later cleanup op scheduled from inside a later-op callback (erl_process.c:2295-2368:
/// `table_updater` schedules `scheduled_deleter`).
///
/// `haw_thr_prgr_later_cleanup_op_wakeup` subtracts cleanup bytes from the budget and requests
/// a wakeup when the budget is exhausted (erl_process.c:1688-1700). On an idle scheduler a
/// child below that budget waits for the next thread-progress wakeup.
struct NestedCleanup {
    abi: arinsal_term::NativeAbi,
    parent: ErtsThrPrgrLaterOp,
    child: ErtsThrPrgrLaterOp,
    parent_ran: Arc<AtomicBool>,
    child_ran: Arc<AtomicBool>,
    child_size: usize,
    /// A plain later op whose only purpose is its thread-progress wakeup.
    trigger: bool,
    scheduled: bool,
}

fn nested_cleanup_parent(data: *mut ()) {
    // SAFETY: `data` is the live `NestedCleanup` task until `child_ran`.
    let this = unsafe { &mut *data.cast::<NestedCleanup>() };
    this.parent_ran.store(true, Ordering::Release);
    let scheduled = erts_schedule_thr_prgr_later_cleanup_op_current::<NestedCleanup>(
        nested_cleanup_child,
        data,
        this.child.as_list_node(),
        this.child_size,
    );
    similar_asserts::assert_eq!(scheduled, true);
}

fn nested_cleanup_trigger(data: *mut ()) {
    // SAFETY: `data` is the live `NestedCleanup` task until `parent_ran`.
    let this = unsafe { &*data.cast::<NestedCleanup>() };
    this.parent_ran.store(true, Ordering::Release);
}

fn nested_cleanup_child(data: *mut ()) {
    // SAFETY: `data` is the live `NestedCleanup` task until this op runs.
    let this = unsafe { &*data.cast::<NestedCleanup>() };
    this.child_ran.store(true, Ordering::Release);
}

impl Task for NestedCleanup {
    const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, abi);
    fn native_abi_mut(&mut self) -> &mut arinsal_term::NativeAbi {
        &mut self.abi
    }
    type Message = u32;
    type SchedulerData = ();
    fn run(
        c_p: &mut arinsal_sched::CP<'_, Self>,
        esdp: &arinsal_sched::ErtsSchedulerData<Self>,
        _: u32,
        _calls: &mut u32,
    ) {
        esdp.with_ctx(c_p, |c_p, ctx| {
            let this = c_p.task();
            if !this.scheduled {
                this.scheduled = true;
                ctx.erts_schedule_thr_prgr_later_op(
                    if this.trigger {
                        nested_cleanup_trigger
                    } else {
                        nested_cleanup_parent
                    },
                    std::ptr::from_mut(this).cast(),
                    this.parent.as_list_node(),
                );
            }
            let _ = ctx.clear_active_unless_queued();
        })
    }
}

/// `ERTS_THR_PRGR_LATER_CLEANUP_OP_THRESHOLD_MEDIUM` (erl_process.c:146).
const LATER_CLEANUP_OP_THRESHOLD: usize = 64 * 1024;

type NestedCleanupRun = (Scheduler<NestedCleanup>, Arc<AtomicBool>, Arc<AtomicBool>);

fn start_nested_cleanup(child_size: usize) -> NestedCleanupRun {
    let sched = start_scheduler(Config {
        workers: 1,
        max_processes: 16,
        dirty_cpu_schedulers: 1,
        dirty_io_schedulers: 1,
        ..Config::default()
    });
    let parent_ran = Arc::new(AtomicBool::new(false));
    let child_ran = Arc::new(AtomicBool::new(false));
    sched
        .spawn(NestedCleanup {
            abi: Default::default(),
            parent: ErtsThrPrgrLaterOp::new(),
            child: ErtsThrPrgrLaterOp::new(),
            parent_ran: Arc::clone(&parent_ran),
            child_ran: Arc::clone(&child_ran),
            child_size,
            trigger: false,
            scheduled: false,
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !parent_ran.load(Ordering::Acquire) {
        assert!(Instant::now() < deadline, "parent later op never ran");
        std::thread::sleep(Duration::from_millis(1));
    }
    (sched, parent_ran, child_ran)
}

/// Cleanup bytes at the threshold make `haw_thr_prgr_later_cleanup_op_wakeup` call
/// `erts_thr_progress_wakeup` (erl_process.c:1693-1698): the nested op runs on one scheduler.
#[test]
fn nested_later_cleanup_op_at_threshold_runs_on_one_scheduler() {
    let (_sched, _parent_ran, child_ran) = start_nested_cleanup(LATER_CLEANUP_OP_THRESHOLD);
    let deadline = Instant::now() + Duration::from_secs(20);
    while !child_ran.load(Ordering::Acquire) {
        assert!(
            Instant::now() < deadline,
            "nested later cleanup op at the threshold never ran"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// A small nested cleanup op requests no thread-progress wakeup (erl_process.c:1688-1700), so
/// an idle scheduler keeps it queued; the next `erts_schedule_thr_prgr_later_op` wakeup
/// (`haw_thr_prgr_wakeup`, erl_process.c:1664) advances progress past the child's value and
/// `handle_thr_prgr_later_op` runs the child before the newer op.
#[test]
fn nested_later_cleanup_op_below_threshold_waits_for_next_wakeup() {
    let (sched, _parent_ran, child_ran) = start_nested_cleanup(8);
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        !child_ran.load(Ordering::Acquire),
        "a below-threshold nested cleanup op ran without a thread-progress wakeup"
    );
    let trigger_ran = Arc::new(AtomicBool::new(false));
    sched
        .spawn(NestedCleanup {
            abi: Default::default(),
            parent: ErtsThrPrgrLaterOp::new(),
            child: ErtsThrPrgrLaterOp::new(),
            parent_ran: Arc::clone(&trigger_ran),
            child_ran: Arc::new(AtomicBool::new(false)),
            child_size: 0,
            trigger: true,
            scheduled: false,
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !child_ran.load(Ordering::Acquire) {
        assert!(
            Instant::now() < deadline,
            "nested later cleanup op never ran after a later op requested a wakeup"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    while !trigger_ran.load(Ordering::Acquire) {
        assert!(Instant::now() < deadline, "trigger later op never ran");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn wait_timer_keeps_its_position_across_reentry() {
    // A receive timer set once (erts' F_INSLPQUEUE) keeps its wheel position when a
    // non-matching message makes the process scan and wait again.
    struct Timed {
        abi: arinsal_term::NativeAbi,
        pos: Option<arinsal_sched::TimeoutPos>,
        fired: Arc<Mutex<Option<Instant>>>,
    }
    impl Task for Timed {
        const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, abi);
        fn native_abi_mut(&mut self) -> &mut arinsal_term::NativeAbi {
            &mut self.abi
        }
        type Message = ();
        type SchedulerData = ();
        fn run(
            c_p: &mut arinsal_sched::CP<'_, Self>,
            esdp: &arinsal_sched::ErtsSchedulerData<Self>,
            _: u32,
            _calls: &mut u32,
        ) {
            esdp.with_ctx(c_p, |c_p, ctx| {
                let this = c_p.task();
                while ctx.receive().is_some() {}
                let pos = *this
                    .pos
                    .get_or_insert_with(|| arinsal_sched::receive_timeout_pos(200));
                if arinsal_sched::monotonic_now_ms() >= pos.pos {
                    *this.fired.lock().unwrap() = Some(Instant::now());
                    return {
                        ctx.erts_proc_exit_free(&mut 0);
                    };
                }
                {
                    ctx.erts_set_proc_timer_term(pos);
                    let _ = ctx.clear_active_unless_queued();
                }
            })
        }
    }
    let sched = start_scheduler(Config {
        workers: 1,
        max_processes: 1,
        ..Config::default()
    });
    let fired = Arc::new(Mutex::new(None));
    let start = Instant::now();
    let pid = sched
        .spawn(Timed {
            abi: Default::default(),
            pos: None,
            fired: fired.clone(),
        })
        .unwrap();
    std::thread::sleep(Duration::from_millis(100));
    sched
        .send(
            pid,
            pid,
            arinsal_sched::erts_alloc_message_term(arinsal_term::Term::NIL),
        )
        .unwrap();
    let deadline = start + Duration::from_secs(5);
    while fired.lock().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    let elapsed = fired
        .lock()
        .unwrap()
        .expect("receive timer fired")
        .duration_since(start);
    // The "kept its position" half is the deterministic lib.rs test
    // `later_wait_of_one_receive_keeps_the_first_timer`; a wall-clock upper bound only
    // measures machine load (real erl 29.1.1 fires `receive after 200` 230-400 ms late at
    // load 250). A wheel timer is never early.
    assert!(
        elapsed >= Duration::from_millis(199),
        "timer fired after {elapsed:?}, before its first position"
    );
}

/// A scheduler started the way `erl_start` starts one: erl_process.c:6090
/// (erts_init_scheduling), then erl_process.c:8909 (erts_start_schedulers).
fn start_scheduler<T: arinsal_sched::Task>(
    config: arinsal_sched::Config,
) -> arinsal_sched::Scheduler<T> {
    let dirty_cpu_online = config.dirty_cpu_schedulers.max(1);
    let scheduler = Scheduler::erts_init_scheduling(config, dirty_cpu_online);
    scheduler.erts_start_schedulers();
    scheduler
}
