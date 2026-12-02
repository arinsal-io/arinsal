//! Normal scheduler `n` allocates from allocator instance `n`; every other thread uses
//! instance 0 (erts_alloc_register_scheduler). One test per process: registration is global.
use arinsal_term_test_symbols as _;
pub mod common;

use arinsal_alloc::typed::{AllocBlock, ErtsAlcType, instance_count};
use arinsal_sched::{Config, Scheduler, Task};
use similar_asserts::assert_eq;
use std::sync::mpsc;
use std::time::Duration;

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
        esdp.with_ctx(c_p, |c_p, ctx| {
            let this = c_p.task();
            ctx.erts_proc_exit_free(this);
        })
    }
}

fn block_instance() -> usize {
    AllocBlock::new(ErtsAlcType::HEAP, 4).unwrap().instance()
}

#[test]
fn scheduler_threads_own_their_instance() {
    let scheduler = start_scheduler::<Idle>(Config {
        workers: 3,
        dirty_cpu_schedulers: 2,
        dirty_io_schedulers: 1,
        ..Config::default()
    });
    assert_eq!(instance_count("eheap_alloc"), Some(1 + 3));
    assert_eq!(block_instance(), 0);

    let (sender, receiver) = mpsc::channel();
    let sender = std::sync::Mutex::new(sender);
    scheduler.erts_schedule_multi_misc_aux_work(move |worker| {
        let instance = block_instance();
        sender.lock().unwrap().send((worker, instance)).unwrap();
    });
    let mut seen = Vec::new();
    for _ in 0..3 {
        seen.push(receiver.recv_timeout(Duration::from_secs(30)).unwrap());
    }
    seen.sort_unstable();
    assert_eq!(seen, vec![(0, 1), (1, 2), (2, 3)]);
    assert_eq!(
        std::thread::spawn(block_instance).join().unwrap(),
        0,
        "an unregistered thread uses instance 0"
    );

    let block = arinsal_alloc::typed::AllocBlock::new(ErtsAlcType::HEAP, 4).unwrap();
    let (sender, receiver) = mpsc::channel();
    scheduler.erts_schedule_misc_aux_work(2, move || {
        let owned = AllocBlock::new(ErtsAlcType::HEAP, 4).unwrap();
        sender.send(owned).unwrap();
    });
    let owned = receiver.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(owned.instance(), 2);
    drop(owned);
    drop(block);
    let (done, finished) = mpsc::channel();
    scheduler.erts_schedule_misc_aux_work(2, move || {
        let instance = arinsal_alloc::thread_alloc_ix();
        arinsal_alloc::typed::drain_owned_deallocations(instance);
        done.send(instance).unwrap();
    });
    assert_eq!(
        finished.recv_timeout(Duration::from_secs(30)).unwrap(),
        2,
        "scheduler 2 runs the delayed-deallocation pass on its own instance"
    );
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
