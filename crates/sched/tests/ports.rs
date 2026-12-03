//! Ports on the normal run queues: execution between processes, re-enqueue while active,
//! reduction accounting, stealing by idle schedulers and evacuation of offline run queues
//! (erl_port_task.c erts_port_task_execute, erl_process.c schedule/try_steal_task).
use arinsal_term_test_symbols as _;
pub mod common;
use similar_asserts::assert_eq;

use arinsal_drv::port_task::SigOp;
use arinsal_sched::{Config, Scheduler, Task};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

#[path = "ports/raw.rs"]
mod raw;
use raw::TestPort;

struct Idle {
    id: u64,
}

impl Task for Idle {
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
        esdp.with_ctx(c_p, |_c_p, ctx| {
            ctx.erts_proc_exit_free(&mut 0);
        })
    }
}

/// Burns its budget until stopped.
struct Busy(Arc<AtomicBool>, Arc<AtomicUsize>, u64);

impl Task for Busy {
    const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, 2);
    fn common_id_mut(&mut self) -> &mut u64 {
        &mut self.2
    }
    type Message = ();
    type SchedulerData = ();
    fn run(
        c_p: &mut arinsal_sched::CP<'_, Self>,
        esdp: &arinsal_sched::ErtsSchedulerData<Self>,
        budget: u32,
        calls: &mut u32,
    ) {
        esdp.with_ctx(c_p, |c_p, ctx| {
            let this = c_p.task();
            if this.0.load(Ordering::Relaxed) {
                return {
                    ctx.erts_proc_exit_free(&mut 0);
                };
            }
            this.1
                .store(esdp.scheduler_id().unwrap_or(usize::MAX), Ordering::Relaxed);
            *calls = budget;
        })
    }
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "timeout: {what}"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn active_port_runs_until_out_of_tasks_and_counts_reductions() {
    let scheduler = start_scheduler::<Idle>(Config {
        workers: 2,
        ..Config::default()
    });
    let before = scheduler.stats().reductions;
    let port = TestPort::new(&scheduler, 1);
    port.hold.store(true, Ordering::SeqCst);
    port.schedule(5);
    port.hold.store(false, Ordering::SeqCst);
    wait_for("five executions", || {
        port.executions.load(Ordering::SeqCst) == 5
    });
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(port.executions.load(Ordering::SeqCst), 5);
    assert!(scheduler.stats().reductions >= before + 5000);
    port.close(&scheduler);
}

#[test]
fn idle_scheduler_steals_a_port() {
    let scheduler = start_scheduler::<Idle>(Config {
        workers: 2,
        ..Config::default()
    });
    // Occupy one scheduler with a port so its other port can only run elsewhere.
    let blocker = TestPort::new(&scheduler, 0);
    blocker.hold.store(true, Ordering::SeqCst);
    blocker.schedule(1);
    wait_for("blocker running", || {
        blocker.executions.load(Ordering::SeqCst) == 1
    });
    // An idle scheduler may already have stolen the blocker itself.
    let busy = blocker.schedulers.lock().unwrap()[0];
    let idle = 1 - busy;
    let stolen = TestPort::new(&scheduler, busy);
    stolen.schedule(1);
    // The idle scheduler runs out of work after this port and steals before it sleeps.
    let trigger = TestPort::new(&scheduler, idle);
    trigger.schedule(1);
    wait_for("stolen port executed", || {
        stolen.executions.load(Ordering::SeqCst) == 1
    });
    blocker.hold.store(false, Ordering::SeqCst);
    assert_eq!(*stolen.schedulers.lock().unwrap(), vec![idle]);
    assert_eq!(stolen.driver.run_queue().get(), idle);
    blocker.close(&scheduler);
    stolen.close(&scheduler);
    trigger.close(&scheduler);
}

#[test]
fn offline_run_queue_evacuates_its_ports() {
    let scheduler = start_scheduler::<Busy>(Config {
        workers: 2,
        ..Config::default()
    });
    assert!(scheduler.set_online_schedulers(1));
    let stop = Arc::new(AtomicBool::new(false));
    let seen = Arc::new(AtomicUsize::new(usize::MAX));
    scheduler
        .spawn(Busy(stop.clone(), seen.clone(), 0))
        .expect("spawn");
    let port = TestPort::new(&scheduler, 1);
    port.schedule(3);
    wait_for("port executed", || {
        port.executions.load(Ordering::SeqCst) == 3
    });
    stop.store(true, Ordering::Relaxed);
    assert!(port.schedulers.lock().unwrap().iter().all(|&ix| ix == 0));
    port.close(&scheduler);
}

#[test]
fn closing_queued_port_releases_table_reference_after_abort() {
    let scheduler = start_scheduler::<Idle>(Config {
        workers: 1,
        ..Config::default()
    });
    let blocker = TestPort::new(&scheduler, 0);
    blocker.hold.store(true, Ordering::SeqCst);
    blocker.schedule(1);
    wait_for("blocker running", || {
        blocker.executions.load(Ordering::SeqCst) == 1
    });

    let port = TestPort::new(&scheduler, 0);
    let weak = Arc::downgrade(&port);
    let (send, receive) = std::sync::mpsc::channel();
    port.signal(move |target, op| {
        send.send((target.is_some(), op)).unwrap();
        0
    });
    // The test owner and table each have one reference, including while queued.
    assert_eq!(Arc::strong_count(&port), 2);
    port.close(&scheduler);
    drop(port);
    assert_eq!(weak.strong_count(), 1);
    blocker.hold.store(false, Ordering::SeqCst);
    assert_eq!(
        receive.recv_timeout(Duration::from_secs(20)).unwrap(),
        (false, SigOp::AbortClosed)
    );
    wait_for("table reference released", || weak.strong_count() == 0);
    blocker.close(&scheduler);
}

/// A scheduler started the way `erl_start` starts one: erl_process.c:6090
/// (erts_init_scheduling), then erl_process.c:8909 (erts_start_schedulers).
fn start_scheduler<T: arinsal_sched::Task>(
    config: arinsal_sched::Config,
) -> Arc<arinsal_sched::Scheduler<T>> {
    let dirty_cpu_online = config.dirty_cpu_schedulers.max(1);
    arinsal_alloc::typed::configure(config.workers, 0).expect("start emulator allocators");
    let scheduler = Scheduler::erts_init_scheduling(config, dirty_cpu_online);
    scheduler.erts_start_schedulers();
    Arc::new(scheduler)
}
