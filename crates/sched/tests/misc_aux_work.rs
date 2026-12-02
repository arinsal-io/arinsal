use arinsal_term_test_symbols as _;
pub mod common;

use arinsal_sched::{
    Config, DirtyJob, DirtyKind, ErtsMiscAuxWorkArgument, Priority, Scheduler, SchedulerType, Task,
    erts_get_scheduler_data, erts_get_scheduler_id, erts_proc_sched_data_ref,
    erts_schedule_misc_aux_work,
};
use similar_asserts::assert_eq;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

type WorkReport = (char, usize, usize);

struct Report {
    origin: char,
    count: Arc<AtomicUsize>,
    reports: mpsc::Sender<WorkReport>,
}

fn report_work(arg: ErtsMiscAuxWorkArgument) {
    let report = arg.downcast::<Report>().expect("report work argument");
    let count = report.count.fetch_add(1, Ordering::SeqCst) + 1;
    report
        .reports
        .send((report.origin, erts_get_scheduler_id(), count))
        .unwrap();
}

struct Probe {
    id: u64,
    normal_started: bool,
    dirty_job_taken: bool,
    dirty_done: bool,
    normal_id: mpsc::Sender<usize>,
    dirty_id: mpsc::Sender<usize>,
    count: Arc<AtomicUsize>,
    reports: mpsc::Sender<WorkReport>,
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
        _budget: u32,
        _calls: &mut u32,
    ) {
        let (schedule_dirty, exit) = {
            let task = c_p.task();
            assert_eq!(
                erts_get_scheduler_data::<Probe, _>(|current| std::ptr::eq(esdp, current)),
                Some(true)
            );
            if !task.normal_started {
                task.normal_started = true;
                task.normal_id.send(erts_get_scheduler_id()).unwrap();
                erts_schedule_misc_aux_work(
                    2,
                    report_work,
                    Box::new(Report {
                        origin: 'N',
                        count: Arc::clone(&task.count),
                        reports: task.reports.clone(),
                    }),
                );
                (true, false)
            } else {
                (false, task.dirty_done)
            }
        };
        if schedule_dirty {
            c_p.state()
                .fetch_or(arinsal_sched::psflg::DIRTY_CPU_PROC, Ordering::Release);
        } else if exit {
            c_p.state()
                .fetch_or(arinsal_sched::psflg::FREE, Ordering::Release);
        }
    }

    fn take_dirty_job(
        c_p: &mut arinsal_sched::CP<'_, Self>,
        kind: DirtyKind,
        _esdp: &Self::SchedulerData,
    ) -> DirtyJob {
        assert_eq!(kind, DirtyKind::Cpu);
        c_p.state()
            .fetch_and(!arinsal_sched::psflg::DIRTY_CPU_PROC, Ordering::SeqCst);
        let task = c_p.task();
        assert_eq!(
            erts_proc_sched_data_ref(task, |esdp| esdp.scheduler_type()),
            Some(SchedulerType::DirtyCpu)
        );
        assert!(!task.dirty_job_taken);
        task.dirty_job_taken = true;
        let dirty_id = task.dirty_id.clone();
        let count = Arc::clone(&task.count);
        let reports = task.reports.clone();
        Box::new(move || {
            assert_eq!(
                erts_get_scheduler_data::<Probe, _>(|esdp| esdp.scheduler_type()),
                Some(SchedulerType::DirtyCpu)
            );
            dirty_id.send(erts_get_scheduler_id()).unwrap();
            erts_schedule_misc_aux_work(
                2,
                report_work,
                Box::new(Report {
                    origin: 'D',
                    count,
                    reports,
                }),
            );
            Box::new(())
        })
    }

    fn finish_dirty_job(
        c_p: &mut arinsal_sched::CP<'_, Self>,
        _result: Box<dyn std::any::Any>,
        _esdp: &Self::SchedulerData,
    ) {
        c_p.task().dirty_done = true;
    }
}

#[test]
fn queue_is_process_wide_and_reports_erts_scheduler_ids() {
    let scheduler = Arc::new(start_scheduler::<Probe>(Config {
        workers: 2,
        max_processes: 8,
        dirty_cpu_schedulers: 1,
        dirty_io_schedulers: 1,
        ..Config::default()
    }));
    let count = Arc::new(AtomicUsize::new(0));
    let callback_count = Arc::clone(&count);
    let (reports, report_rx) = mpsc::channel();
    let (normal_id, normal_id_rx) = mpsc::channel();
    let (dirty_id, dirty_id_rx) = mpsc::channel();

    assert_eq!(erts_get_scheduler_id(), 0);
    let unmanaged_count = Arc::clone(&count);
    let unmanaged_reports = reports.clone();
    let producer = thread::spawn(move || {
        let id = erts_get_scheduler_id();
        erts_schedule_misc_aux_work(
            2,
            report_work,
            Box::new(Report {
                origin: 'U',
                count: Arc::clone(&unmanaged_count),
                reports: unmanaged_reports.clone(),
            }),
        );
        erts_schedule_misc_aux_work(
            0,
            report_work,
            Box::new(Report {
                origin: 'A',
                count: Arc::clone(&unmanaged_count),
                reports: unmanaged_reports.clone(),
            }),
        );
        erts_schedule_misc_aux_work(
            1,
            report_work,
            Box::new(Report {
                origin: '1',
                count: unmanaged_count,
                reports: unmanaged_reports,
            }),
        );
        id
    });

    let task = Probe {
        id: 0,
        normal_started: false,
        dirty_job_taken: false,
        dirty_done: false,
        normal_id,
        dirty_id,
        count,
        reports,
    };
    let spawned = scheduler
        .spawn_unscheduled_on_handle(task, 1, Priority::Normal)
        .unwrap();
    scheduler.schedule_spawned(spawned).unwrap();

    assert_eq!(producer.join().unwrap(), 0);
    assert_eq!(
        normal_id_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        1
    );
    assert_eq!(dirty_id_rx.recv_timeout(Duration::from_secs(5)).unwrap(), 0);

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut received = Vec::new();
    while received.len() < 5 && Instant::now() < deadline {
        match report_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(report) => received.push(report),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(error) => panic!("report channel closed: {error}"),
        }
    }
    received.sort_unstable_by_key(|(origin, _, _)| *origin);
    assert_eq!(
        received
            .iter()
            .map(|(origin, _, _)| *origin)
            .collect::<Vec<_>>(),
        vec!['1', 'A', 'D', 'N', 'U']
    );
    assert_eq!(
        received
            .iter()
            .find(|(origin, _, _)| *origin == '1')
            .unwrap()
            .1,
        1
    );
    assert_eq!(
        received
            .iter()
            .find(|(origin, _, _)| *origin == 'A')
            .unwrap()
            .1,
        0
    );
    for origin in ['D', 'N', 'U'] {
        assert_eq!(
            received
                .iter()
                .find(|(seen, _, _)| *seen == origin)
                .unwrap()
                .1,
            2
        );
    }
    let mut call_counts = received
        .iter()
        .map(|(_, _, count)| *count)
        .collect::<Vec<_>>();
    call_counts.sort_unstable();
    assert_eq!(call_counts, vec![1, 2, 3, 4, 5]);

    thread::sleep(Duration::from_millis(50));
    assert_eq!(report_rx.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert_eq!(callback_count.load(Ordering::SeqCst), 5);
}

fn start_scheduler<T: Task>(config: Config) -> Scheduler<T> {
    let dirty_cpu_online = config.dirty_cpu_schedulers.max(1);
    arinsal_alloc::typed::configure(config.workers, 0).expect("start emulator allocators");
    let scheduler = Scheduler::erts_init_scheduling(config, dirty_cpu_online);
    scheduler.erts_start_schedulers();
    scheduler
}
