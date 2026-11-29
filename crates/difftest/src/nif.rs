//! Scheduler initialization for standalone NIF tests.
//! Port of erts/emulator/beam/erl_process.c (erts_init_scheduling, erts_start_schedulers).

use arinsal_sched::{CP, Config, ErtsSchedulerData, Scheduler, Task, UnmanagedRegistration};
use std::sync::{Once, OnceLock, mpsc};
use std::time::Duration;

#[allow(unsafe_code)]
mod raw;

struct TestProcess(u64);

impl Task for TestProcess {
    type Message = ();
    type SchedulerData = ();
    const COMMON_ID_OFFSET: usize = std::mem::offset_of!(TestProcess, 0);

    fn common_id_mut(&mut self) -> &mut u64 {
        &mut self.0
    }

    fn run(_: &mut CP<'_, Self>, _: &ErtsSchedulerData<Self>, _: u32, _: &mut u32) {
        unreachable!("standalone NIF tests start a scheduler without spawning processes");
    }
}

/// Run the allocator portion of `erl_init.c::early_init` for a standalone test process.
pub fn start_test_allocators() {
    static START: Once = Once::new();
    START.call_once(|| {
        arinsal_alloc::typed::configure(1, 0).expect("start emulator allocators");
    });
}

/// Start the real scheduler aux queues before a standalone test loads a NIF library.
pub fn start_nif_test_scheduler() {
    static SCHEDULER: OnceLock<Scheduler<TestProcess>> = OnceLock::new();
    SCHEDULER.get_or_init(|| {
        start_test_allocators();
        let scheduler = Scheduler::erts_init_scheduling(
            Config {
                workers: 1,
                max_processes: 16,
                dirty_cpu_schedulers: 1,
                dirty_io_schedulers: 1,
                additional_unmanaged_threads: 16,
                ..Config::default()
            },
            1,
        );
        scheduler.erts_start_schedulers();
        scheduler
    });
}

/// Register an external ETS caller with the real test scheduler's thread progress.
pub fn register_ets_test_thread() -> UnmanagedRegistration {
    start_nif_test_scheduler();
    raw::register_ets_test_thread()
}

/// Wait until scheduler 1 processes the aux work already queued by the test thread.
pub fn wait_for_nif_test_aux_work() {
    let (reached, processed) = mpsc::channel::<()>();
    arinsal_sched::erts_schedule_misc_aux_work(
        1,
        |arg| {
            arg.downcast::<mpsc::Sender<()>>()
                .unwrap()
                .send(())
                .unwrap()
        },
        Box::new(reached),
    );
    processed.recv_timeout(Duration::from_secs(5)).unwrap();
}
