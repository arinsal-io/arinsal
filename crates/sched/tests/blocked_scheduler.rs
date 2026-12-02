//! A scheduler stuck in a call that never yields (a long NIF, a blocking driver call). erts
//! wakes no other scheduler for work queued behind it, except through the run queue supervisor
//! (`+sfwi`, erl_process.c `runq_supervisor`), which is off by default: then the work waits
//! until the call returns. With the supervisor on, an idle scheduler takes the work over
//! (`wake_scheduler_on_empty_runq`, `try_steal_task`).
use arinsal_term_test_symbols as _;
pub mod common;
use arinsal_sched::{Config, Priority, Scheduler, Task};
use similar_asserts::assert_eq;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

struct Probe {
    id: u64,
    kind: ProbeKind,
}
enum ProbeKind {
    Block {
        running: Arc<AtomicBool>,
        release: Arc<AtomicBool>,
    },
    Quick(Arc<AtomicUsize>),
}
impl Task for Probe {
    const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, id);
    fn common_id_mut(&mut self) -> &mut u64 {
        &mut self.id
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
            match &mut this.kind {
                ProbeKind::Block { running, release } => {
                    running.store(true, Ordering::Release);
                    while !release.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
                ProbeKind::Quick(done) => {
                    done.fetch_add(1, Ordering::AcqRel);
                }
            }
            {
                ctx.erts_proc_exit_free(&mut 0);
            }
        })
    }
}

/// Queue `queued` tasks on the run queue of a scheduler whose thread is blocked.
fn run_case(workers: usize, queued: usize, supervision_ms: Option<u64>) -> usize {
    let sched = start_scheduler(Config {
        workers,
        forced_wakeup_interval: supervision_ms,
        max_processes: 1024,
        ..Config::default()
    });
    let running = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicUsize::new(0));
    // Let every scheduler reach scheduler_wait first. A scheduler that has not yet gone to
    // sleep finds its own run queue empty and steals from run queue 0 (try_steal_task), so
    // the blocker could otherwise start on another scheduler and leave run queue 0 free.
    std::thread::sleep(Duration::from_millis(200));
    sched
        .spawn_priority_on(
            Probe {
                id: 0,
                kind: ProbeKind::Block {
                    running: running.clone(),
                    release: release.clone(),
                },
            },
            Priority::Normal,
            0,
            0,
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !running.load(Ordering::Acquire) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(running.load(Ordering::Acquire), "the blocker never ran");
    // Let every other scheduler go to sleep, then queue work behind the blocked one.
    std::thread::sleep(Duration::from_millis(200));
    for _ in 0..queued {
        sched
            .spawn_priority_on(
                Probe {
                    id: 0,
                    kind: ProbeKind::Quick(done.clone()),
                },
                Priority::Normal,
                0,
                0,
            )
            .unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while done.load(Ordering::Acquire) < queued && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    let finished = done.load(Ordering::Acquire);
    release.store(true, Ordering::Release);
    finished
}

#[test]
fn work_behind_a_blocked_scheduler_waits_without_the_supervisor() {
    // erts default: `erts_runq_supervision_interval` is 0.
    assert_eq!(run_case(4, 4, None), 0);
}

#[test]
fn supervisor_makes_idle_schedulers_take_over_blocked_run_queue() {
    assert_eq!(run_case(4, 1, Some(20)), 1);
}

// A second case of its own: erts has one runtime per OS process.
#[test]
fn supervisor_makes_idle_schedulers_take_over_a_longer_blocked_run_queue() {
    assert_eq!(run_case(4, 8, Some(20)), 8);
}

/// A scheduler started the way `erl_start` starts one: erl_process.c:6090
/// (erts_init_scheduling), then erl_process.c:8909 (erts_start_schedulers).
fn start_scheduler<T: arinsal_sched::Task>(
    config: arinsal_sched::Config,
) -> arinsal_sched::Scheduler<T> {
    let dirty_cpu_online = config.dirty_cpu_schedulers.max(1);
    arinsal_alloc::typed::configure(config.workers, 0).expect("start emulator allocators");
    let scheduler = Scheduler::erts_init_scheduling(config, dirty_cpu_online);
    scheduler.erts_start_schedulers();
    scheduler
}
