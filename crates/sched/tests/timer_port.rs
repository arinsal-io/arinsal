pub mod common;

use common::on_scheduler;

use arinsal_sched::unique::ordinary_ref_words;
use arinsal_sched::{Config, Priority, Scheduler, Task};
use arinsal_term::Term;
use similar_asserts::assert_eq;
use std::sync::{Arc, Mutex, OnceLock, Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant};

struct Sink(Arc<Mutex<Vec<u64>>>, arinsal_term::NativeAbi);

impl Task for Sink {
    const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, 1);
    fn native_abi_mut(&mut self) -> &mut arinsal_term::NativeAbi {
        &mut self.1
    }
    type Message = u64;
    type SchedulerData = ();

    fn run(
        c_p: &mut arinsal_sched::CP<'_, Self>,
        esdp: &arinsal_sched::ErtsSchedulerData<Self>,
        _: u32,
        _calls: &mut u32,
    ) {
        esdp.with_ctx(c_p, |c_p, ctx| {
            let this = c_p.task();
            while let Some(event) = ctx.receive() {
                // A message node holds its term in `m[0]` (`ERL_MESSAGE_TERM`).
                assert!(event.is_message());
                let message = event.message_words();
                let value = message.term.as_small().expect("a small message") as u64;
                this.0.lock().unwrap().push(value);
            }
            {
                let _ = ctx.clear_active_unless_queued();
            }
        })
    }
}

type SinkRuntime = (
    Arc<Scheduler<Sink>>,
    arinsal_sched::Pid,
    Arc<Mutex<Vec<u64>>>,
);

fn sink() -> SinkRuntime {
    let scheduler = Arc::new(start_scheduler(Config {
        workers: 1,
        max_processes: 1,
        ..Config::default()
    }));
    let output = Arc::new(Mutex::new(Vec::new()));
    let pid = scheduler
        .spawn(Sink(output.clone(), Default::default()))
        .unwrap();
    (scheduler, pid, output)
}

fn wait_for_len(output: &Mutex<Vec<u64>>, len: usize) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while output.lock().unwrap().len() < len && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn soon_wheel_expiry_order() {
    let (scheduler, pid, output) = sink();
    on_scheduler(&scheduler, 1, move |scheduler| {
        scheduler.start_timer(pid, 90, Term::make_small(3)).unwrap();
        scheduler.start_timer(pid, 30, Term::make_small(1)).unwrap();
        scheduler.start_timer(pid, 60, Term::make_small(2)).unwrap();
    });
    wait_for_len(&output, 3);
    assert_eq!(*output.lock().unwrap(), [1, 2, 3]);
}

#[test]
fn cancel_returns_remaining_ms_like_erts() {
    let (scheduler, pid, _) = sink();
    let timer = on_scheduler(&scheduler, 1, move |scheduler| {
        scheduler
            .start_timer(pid, 60_000, Term::make_small(1))
            .unwrap()
    });
    assert!(matches!(read_timer(&scheduler, timer), Some(ms) if (59_000..=60_000).contains(&ms)));
    assert!(matches!(cancel_timer(&scheduler, timer), Some(ms) if (59_000..=60_000).contains(&ms)));
    assert_eq!(read_timer(&scheduler, timer), None);
}

#[test]
fn bump_yields_after_limit() {
    let (scheduler, pid, output) = sink();
    on_scheduler(&scheduler, 1, move |scheduler| {
        for value in 0..20_050 {
            scheduler
                .start_timer(pid, 1, Term::make_small(value))
                .unwrap();
        }
    });
    wait_for_len(&output, 20_050);
    assert_eq!(output.lock().unwrap().len(), 20_050);
}

#[test]
fn one_million_timers_insert_cancel() {
    let (scheduler, pid, _) = sink();
    // The owner sets and cancels on its own wheel (access_sched_local_btm).
    let ns_per_op = on_scheduler(&scheduler, 1, move |scheduler| {
        let start = Instant::now();
        for _ in 0..1_000_000 {
            let timer = scheduler
                .start_timer(pid, 60_000, Term::make_small(1))
                .unwrap();
            let left = arinsal_sched::erts_get_scheduler_data::<Sink, _>(|esdp| {
                arinsal_sched::erts_access_sched_local_btm(esdp, ordinary_ref_words(timer), true)
            })
            .unwrap();
            assert!(matches!(left, Some(ms) if ms <= 60_000));
        }
        start.elapsed().as_nanos() / 1_000_000
    });
    println!("timer set+cancel: {ns_per_op} ns/op");
    if !cfg!(debug_assertions) {
        assert!(ns_per_op <= 200, "timer set+cancel took {ns_per_op} ns/op");
    }
}

#[test]
fn cross_scheduler_cancel_via_owner_queue() {
    let scheduler = Arc::new(start_scheduler(Config {
        workers: 2,
        max_processes: 4,
        ..Config::default()
    }));
    let output = Arc::new(Mutex::new(Vec::new()));
    scheduler
        .spawn(Sink(Arc::new(Mutex::new(Vec::new())), Default::default()))
        .unwrap();
    let owner_one_pid = scheduler.spawn(Sink(output, Default::default())).unwrap();
    assert_eq!(owner_one_pid.number(), 1);
    let timer = on_scheduler(&scheduler, 2, move |scheduler| {
        scheduler
            .start_timer(owner_one_pid, 30_000, Term::make_small(17))
            .unwrap()
    });

    thread::scope(|scope| {
        let canceler = scope.spawn(|| cancel_timer(&scheduler, timer));
        assert!(matches!(canceler.join().unwrap(), Some(remaining) if remaining <= 30_000));
    });
    assert_eq!(read_timer(&scheduler, timer), None);
}

struct ReentrantTimerTask {
    abi: arinsal_term::NativeAbi,
    scheduler: Arc<OnceLock<Weak<Scheduler<ReentrantTimerTask>>>>,
    result: mpsc::SyncSender<(Option<u64>, Option<u64>, Option<u64>)>,
}

impl Task for ReentrantTimerTask {
    const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, abi);
    fn native_abi_mut(&mut self) -> &mut arinsal_term::NativeAbi {
        &mut self.abi
    }
    type Message = u64;
    type SchedulerData = ();

    fn run(
        c_p: &mut arinsal_sched::CP<'_, Self>,
        esdp: &arinsal_sched::ErtsSchedulerData<Self>,
        _: u32,
        _calls: &mut u32,
    ) {
        esdp.with_ctx(c_p, |c_p, ctx| {
            let this = c_p.task();
            let Some(scheduler) = this.scheduler.get().and_then(Weak::upgrade) else {
                return {
                    ctx.erts_proc_exit_free(&mut 0);
                };
            };
            let Ok(timer) = scheduler.start_timer(ctx.pid(), 60_000, Term::make_small(1)) else {
                return {
                    ctx.erts_proc_exit_free(&mut 0);
                };
            };
            // The owner accesses its own wheel at once (access_sched_local_btm).
            let _ = &scheduler;
            let refn = ordinary_ref_words(timer);
            let remaining = arinsal_sched::erts_access_sched_local_btm(esdp, refn, false);
            let canceled = arinsal_sched::erts_access_sched_local_btm(esdp, refn, true);
            let after_cancel = arinsal_sched::erts_access_sched_local_btm(esdp, refn, false);
            let _ = this.result.send((remaining, canceled, after_cancel));
            {
                ctx.erts_proc_exit_free(&mut 0);
            }
        })
    }
}

#[test]
fn owner_worker_timer_facade_is_reentrant() {
    let scheduler_ref = Arc::new(OnceLock::new());
    let scheduler = Arc::new(start_scheduler(Config {
        workers: 1,
        max_processes: 4,
        ..Config::default()
    }));
    assert!(scheduler_ref.set(Arc::downgrade(&scheduler)).is_ok());
    let (sender, receiver) = mpsc::sync_channel(1);
    scheduler
        .spawn(ReentrantTimerTask {
            abi: Default::default(),
            scheduler: scheduler_ref,
            result: sender,
        })
        .unwrap();
    // erl_hl_timer.c (get_time_left) reads the clock at every access: read_timer and
    // cancel_timer give 59999 once a millisecond tick passed since start_timer, as erl does.
    let (remaining, canceled, after_cancel) =
        receiver.recv_timeout(Duration::from_secs(2)).unwrap();
    let remaining = remaining.expect("read_timer of a live timer");
    let canceled = canceled.expect("cancel_timer of a live timer");
    assert!(
        (59_000..=60_000).contains(&remaining),
        "read_timer {remaining}"
    );
    assert!(
        canceled <= remaining,
        "cancel_timer {canceled} after read {remaining}"
    );
    assert_eq!(after_cancel, None);
}

type TimerSlots = Arc<Mutex<[Option<u64>; 2]>>;

/// Cancels the timer of the task bound to the other worker while that task does the same.
struct CrossCancelTask {
    abi: arinsal_term::NativeAbi,
    scheduler: Arc<OnceLock<Weak<Scheduler<CrossCancelTask>>>>,
    slots: TimerSlots,
    me: usize,
    result: mpsc::Sender<(usize, bool, mpsc::Receiver<Option<u64>>)>,
}

impl Task for CrossCancelTask {
    const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, abi);
    fn native_abi_mut(&mut self) -> &mut arinsal_term::NativeAbi {
        &mut self.abi
    }
    type Message = u64;
    type SchedulerData = ();

    fn run(
        c_p: &mut arinsal_sched::CP<'_, Self>,
        esdp: &arinsal_sched::ErtsSchedulerData<Self>,
        _: u32,
        _calls: &mut u32,
    ) {
        esdp.with_ctx(c_p, |c_p, ctx| {
            let this = c_p.task();
            let Some(scheduler) = this.scheduler.get().and_then(Weak::upgrade) else {
                return {
                    ctx.erts_proc_exit_free(&mut 0);
                };
            };
            let Ok(timer) = scheduler.start_timer(ctx.pid(), 60_000, Term::make_small(1)) else {
                return {
                    ctx.erts_proc_exit_free(&mut 0);
                };
            };
            this.slots.lock().unwrap()[this.me] = Some(timer);
            let deadline = Instant::now() + Duration::from_secs(10);
            let other = loop {
                if let Some(other) = this.slots.lock().unwrap()[1 - this.me] {
                    break other;
                }
                if Instant::now() > deadline {
                    return {
                        ctx.erts_proc_exit_free(&mut 0);
                    };
                }
                thread::yield_now();
            };
            // Both workers now ask each other at the same time; erts serves such requests as
            // misc aux work (bif_timer_access_request) and the requester never waits on them.
            let me = this.me;
            let read = this.result.clone();
            let (read_reply, read_answer) = mpsc::channel();
            request_timer_access::<CrossCancelTask>(other, false, read_reply);
            let _ = read.send((me, false, read_answer));
            let canceled = this.result.clone();
            let (cancel_reply, cancel_answer) = mpsc::channel();
            request_timer_access::<CrossCancelTask>(other, true, cancel_reply);
            let _ = canceled.send((me, true, cancel_answer));
            {
                ctx.erts_proc_exit_free(&mut 0);
            }
        })
    }
}

#[test]
fn cross_scheduler_requests_do_not_deadlock() {
    let scheduler_ref = Arc::new(OnceLock::new());
    let scheduler = Arc::new(start_scheduler(Config {
        workers: 2,
        max_processes: 8,
        ..Config::default()
    }));
    assert!(scheduler_ref.set(Arc::downgrade(&scheduler)).is_ok());
    let slots: TimerSlots = Arc::new(Mutex::new([None, None]));
    let (sender, receiver) = mpsc::channel();
    for me in 0..2 {
        let spawned = scheduler
            .spawn_unscheduled_on_handle(
                CrossCancelTask {
                    abi: Default::default(),
                    scheduler: scheduler_ref.clone(),
                    slots: slots.clone(),
                    me,
                    result: sender.clone(),
                },
                me + 1,
                Priority::Normal,
            )
            .unwrap();
        scheduler.schedule_spawned(spawned).unwrap();
    }
    for _ in 0..4 {
        let (_, _, answer) = receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("cross-scheduler timer request deadlocked");
        let remaining = answer
            .recv_timeout(Duration::from_secs(5))
            .expect("owner scheduler did not answer timer request");
        assert!(matches!(remaining, Some(ms) if ms <= 60_000));
    }
}

/// Starts a timer to itself, then on a message cancels the timers aimed at it and exits,
/// like the VM's exit path.
struct Victim {
    abi: arinsal_term::NativeAbi,
    own: mpsc::Sender<u64>,
    done: mpsc::Sender<()>,
    started: bool,
}

impl Task for Victim {
    const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, abi);
    fn native_abi_mut(&mut self) -> &mut arinsal_term::NativeAbi {
        &mut self.abi
    }
    type Message = u64;
    type SchedulerData = ();

    fn run(
        c_p: &mut arinsal_sched::CP<'_, Self>,
        esdp: &arinsal_sched::ErtsSchedulerData<Self>,
        _: u32,
        _calls: &mut u32,
    ) {
        esdp.with_ctx(c_p, |c_p, ctx| {
            let this = c_p.task();
            if !this.started {
                this.started = true;
                let timer =
                    arinsal_sched::erts_start_timer(esdp, ctx.pid(), 60_000, Term::make_small(1))
                        .unwrap();
                this.own.send(timer).unwrap();
            }
            if ctx.receive().is_some() {
                ctx.erts_set_self_exiting(|| {});
                let mut reds = isize::MAX;
                let mut yield_state = None;
                assert!(c_p.continue_exit_timers(esdp, &mut reds, &mut yield_state));
                c_p.task().done.send(()).unwrap();
                return {
                    ctx.erts_proc_exit_free(&mut 0);
                };
            }
            {
                let _ = ctx.clear_active_unless_queued();
            }
        })
    }
}

// Port of erts/emulator/beam/erl_hl_timer.c:2455 (erts_cancel_bif_timers), OTP-29.1.1: exit
// cancels the receiver's timers on its own wheel and on other schedulers' wheels.
#[test]
fn exit_cancels_target_timers_on_every_wheel() {
    let scheduler = Arc::new(start_scheduler::<Victim>(Config {
        workers: 4,
        max_processes: 16,
        ..Config::default()
    }));
    let (own_tx, own_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let pid = scheduler
        .spawn(Victim {
            abi: Default::default(),
            own: own_tx,
            done: done_tx,
            started: false,
        })
        .unwrap();
    let own = own_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    let other = if (own >> 48) == 1 { 2 } else { 1 };
    let remote = on_scheduler(&scheduler, other, move |scheduler| {
        scheduler
            .start_timer(pid, 60_000, Term::make_small(2))
            .unwrap()
    });
    assert_eq!(
        (own >> 48) != (remote >> 48),
        true,
        "timer IDs {own:#x} and {remote:#x} must name different schedulers"
    );
    assert!(read_timer(&scheduler, own).is_some());
    assert!(read_timer(&scheduler, remote).is_some());
    scheduler
        .send(
            pid,
            pid,
            arinsal_sched::erts_alloc_message_term(arinsal_term::Term::make_small(0)),
        )
        .unwrap();
    done_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while read_timer(&scheduler, own).is_some() || read_timer(&scheduler, remote).is_some() {
        assert!(Instant::now() < deadline, "timers survived their receiver");
        thread::sleep(Duration::from_millis(1));
    }
}

/// The answer of an asynchronous read: a thread outside the owner gets it from the owner's
/// misc aux work (bif_timer_access_request).
fn read_timer<T: Task>(_: &Scheduler<T>, timer: u64) -> Option<u64> {
    access_timer::<T>(timer, false)
}

fn cancel_timer<T: Task>(_: &Scheduler<T>, timer: u64) -> Option<u64> {
    access_timer::<T>(timer, true)
}

fn access_timer<T: Task>(timer: u64, cancel: bool) -> Option<u64> {
    let (reply, answer) = mpsc::channel();
    request_timer_access::<T>(timer, cancel, reply);
    answer.recv_timeout(Duration::from_secs(10)).unwrap()
}

/// `ErtsBifTimerRequest` of a test: the owning scheduler (the reference's thread id)
/// accesses its timer from misc aux work.
fn request_timer_access<T: Task>(timer: u64, cancel: bool, reply: mpsc::Sender<Option<u64>>) {
    fn access<T: Task>(arg: arinsal_sched::ErtsMiscAuxWorkArgument) {
        let (timer, cancel, reply) = *arg
            .downcast::<(u64, bool, mpsc::Sender<Option<u64>>)>()
            .unwrap();
        arinsal_sched::erts_get_scheduler_data::<T, _>(|esdp| {
            let _ = reply.send(arinsal_sched::erts_access_sched_local_btm(
                esdp,
                ordinary_ref_words(timer),
                cancel,
            ));
        })
        .unwrap();
    }
    arinsal_sched::erts_schedule_misc_aux_work(
        (timer >> 48) as usize,
        access::<T>,
        Box::new((timer, cancel, reply)),
    );
}

/// A scheduler started the way `erl_start` starts one: erl_process.c:6090
/// (erts_init_scheduling), then erl_process.c:8909 (erts_start_schedulers).
fn start_scheduler<T: arinsal_sched::Task>(
    config: arinsal_sched::Config,
) -> arinsal_sched::Scheduler<T> {
    let dirty_cpu_online = config.dirty_cpu_schedulers.max(1);
    let scheduler = arinsal_sched::Scheduler::erts_init_scheduling(config, dirty_cpu_online);
    scheduler.erts_start_schedulers();
    scheduler
}
