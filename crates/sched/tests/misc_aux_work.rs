use arinsal_term_test_symbols as _;
pub mod common;

use arinsal_sched::{Config, Scheduler, Task};
use similar_asserts::assert_eq;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

struct Probe {
    id: u64,
}

impl Task for Probe {
    const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, id);

    fn common_id_mut(&mut self) -> &mut u64 {
        &mut self.id
    }

    type Message = ();
    type SchedulerData = ();

    fn run(
        _c_p: &mut arinsal_sched::CP<'_, Self>,
        _esdp: &arinsal_sched::ErtsSchedulerData<Self>,
        _budget: u32,
        _calls: &mut u32,
    ) {
        unreachable!("this test does not schedule a process");
    }
}

#[test]
fn unmanaged_producer_enqueues_once_on_selected_scheduler() {
    let scheduler = Arc::new(start_scheduler::<Probe>(Config {
        workers: 2,
        max_processes: 8,
        ..Config::default()
    }));
    let calls = Arc::new(AtomicUsize::new(0));
    let (first_call, first_call_seen) = mpsc::channel();
    let (barrier, barrier_seen) = mpsc::channel();
    let producer_scheduler = Arc::clone(&scheduler);
    let producer_calls = Arc::clone(&calls);

    let producer = thread::spawn(move || {
        producer_scheduler.erts_schedule_misc_aux_work(2, move || {
            let scheduler_id = arinsal_sched::erts_get_scheduler_data::<Probe, _>(|esdp| esdp.no());
            producer_calls.fetch_add(1, Ordering::SeqCst);
            first_call.send(scheduler_id).unwrap();
        });

        let scheduler_id = first_call_seen
            .recv_timeout(Duration::from_secs(5))
            .expect("selected scheduler did not consume the work item");
        let calls = Arc::clone(&calls);
        producer_scheduler.erts_schedule_misc_aux_work(2, move || {
            let barrier_scheduler_id =
                arinsal_sched::erts_get_scheduler_data::<Probe, _>(|esdp| esdp.no());
            barrier
                .send((barrier_scheduler_id, calls.load(Ordering::SeqCst)))
                .unwrap();
        });
        scheduler_id
    });

    assert_eq!(
        barrier_seen
            .recv_timeout(Duration::from_secs(5))
            .expect("selected scheduler did not consume the barrier"),
        (Some(2), 1)
    );
    assert_eq!(producer.join().unwrap(), Some(2));
}

fn start_scheduler<T: Task>(config: Config) -> Scheduler<T> {
    let dirty_cpu_online = config.dirty_cpu_schedulers.max(1);
    let scheduler = Scheduler::erts_init_scheduling(config, dirty_cpu_online);
    scheduler.erts_start_schedulers();
    scheduler
}
