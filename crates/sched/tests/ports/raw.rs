//! Test port lifecycle from erl_port_task.c (erts_port_task_schedule, begin_port_cleanup).

use arinsal_drv::port_task::{INVALID_CALLER, ProcSig, SigOp};
use arinsal_drv::ports::raw::PortPtr;
use arinsal_drv::{
    Driver, DriverPort, ExitReason, InitAck, NativeDriver, PortHost, PortOwner, PortRef, VecPart,
    WeakPortRef,
};
use arinsal_erts_process::current_normal_scheduler;
use arinsal_sched::{ErtsThrPrgrLaterOp, Scheduler, Task};
use arinsal_term::Term;
use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak};

pub(super) struct TestPort {
    pub(super) driver: DriverPort,
    pub(super) executions: AtomicU32,
    pub(super) schedulers: Mutex<Vec<usize>>,
    pub(super) hold: AtomicBool,
    release: UnsafeCell<ErtsThrPrgrLaterOp>,
}

// SAFETY: Only begin_port_cleanup hands the release node to its scheduler, once.
unsafe impl Sync for TestPort {}

impl TestPort {
    pub(super) fn new<T: Task>(scheduler: &Arc<Scheduler<T>>, runq: usize) -> Arc<Self> {
        static NEXT_ID: AtomicU32 = AtomicU32::new(1);
        let id = Term::port(u64::from(NEXT_ID.fetch_add(1, Ordering::Relaxed))).unwrap();
        let port = Arc::new_cyclic(|this: &Weak<Self>| Self {
            driver: DriverPort::new(
                Driver::native("scheduler_port_test", 0, Arc::new(TestDriver)),
                id,
                Box::new(TestHost(Arc::clone(scheduler))),
                WeakPortRef::new(this.clone()),
            ),
            executions: AtomicU32::new(0),
            schedulers: Mutex::new(Vec::new()),
            hold: AtomicBool::new(false),
            release: UnsafeCell::new(ErtsThrPrgrLaterOp::new()),
        });
        port.driver.start_native(Arc::new(()));
        port.driver.init_run_queue(runq);
        // The table reference outlives queue linkage and is released by the later op.
        let _ = Arc::into_raw(Arc::clone(&port));
        port
    }

    pub(super) fn signal(
        &self,
        callback: impl FnOnce(Option<&DriverPort>, SigOp) -> i32 + Send + 'static,
    ) {
        assert!(
            self.driver
                .schedule_signal(ProcSig {
                    caller: INVALID_CALLER,
                    flags: 0,
                    size: 0,
                    deadline: None,
                    callback: Box::new(callback),
                })
                .is_some()
        );
    }

    pub(super) fn schedule(&self, rounds: u32) {
        for _ in 0..rounds {
            self.signal(|port, _| {
                let Some(port) = port else { return 0 };
                // SAFETY: TestHost is constructed only inside TestPort::new. Executing
                // the embedded driver retains its owning test port until task cleanup.
                let port = unsafe { &*port.owner_ptr().cast::<TestPort>() };
                port.schedulers
                    .lock()
                    .unwrap()
                    .push(current_normal_scheduler().unwrap());
                port.executions.fetch_add(1, Ordering::SeqCst);
                while port.hold.load(Ordering::SeqCst) {
                    std::thread::yield_now();
                }
                // Force the scheduler to re-enqueue the port between these tasks.
                4000
            });
        }
    }

    pub(super) fn close<T: Task>(&self, scheduler: &Scheduler<T>) {
        self.driver.serialized(|| scheduler.free_port(&self.driver));
    }
}

impl PortOwner for TestPort {
    fn driver_port(&self) -> &DriverPort {
        &self.driver
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

struct TestDriver;
impl NativeDriver for TestDriver {}

// The port can schedule its release after the test owner drops its scheduler handle.
struct TestHost<T: Task>(Arc<Scheduler<T>>);

impl<T: Task> PortHost for TestHost<T> {
    fn enqueue_port(&self, port: &DriverPort) {
        // SAFETY: schedule owns IN_RUNQ and TestPort::new retained the table reference.
        self.0.enqueue_port(unsafe { PortPtr::scheduled(port) });
    }

    fn release_port(&self, port: &DriverPort) {
        let ptr = port.owner_ptr().cast::<TestPort>();
        // SAFETY: TestHost belongs to this TestPort and its table reference is live.
        let release = unsafe { (*ptr).release.get() };
        self.0
            .erts_schedule_thr_prgr_later_op(release_port, ptr.cast_mut().cast(), release);
    }

    fn dist_command(&self, _: &DriverPort, _: i32) -> i32 {
        unreachable!()
    }
    fn deliver_data(&self, _: &DriverPort, _: &[u8], _: Option<&[u8]>, _: bool, _: Option<bool>) {
        unreachable!()
    }
    fn deliver_vec(&self, _: &DriverPort, _: &[u8], _: &[VecPart<'_>], _: bool) {
        unreachable!()
    }
    fn deliver_term(&self, _: &DriverPort, _: Option<usize>, _: &[usize], _: bool) -> i32 {
        unreachable!()
    }
    fn deliver_eof(&self, _: &DriverPort) {
        unreachable!()
    }
    fn exit(&self, _: &DriverPort, _: ExitReason) {
        unreachable!()
    }
    fn terminate_port(&self, _: &DriverPort) {
        unreachable!()
    }
    fn unlink_connected(&self, _: &DriverPort) {
        unreachable!()
    }
    fn log_error(&self, _: &str) {
        unreachable!()
    }
    fn ddll_reference(&self, _: &DriverPort) {
        unreachable!()
    }
    fn ddll_dereference(&self, _: &DriverPort) {
        unreachable!()
    }
    fn start_port_timer(&self, _: i64, _: PortRef) -> u64 {
        unreachable!()
    }
    fn cancel_port_timer(&self, _: u64) {
        unreachable!()
    }
    fn read_port_timer(&self, _: u64) -> i64 {
        unreachable!()
    }
    fn connected(&self, _: &DriverPort) -> u64 {
        unreachable!()
    }
    fn set_busy(&self, _: &DriverPort, _: bool) {
        unreachable!()
    }
    fn resume_processes(&self, _: &DriverPort, _: Vec<u64>) {
        unreachable!()
    }
    fn monitor_process(&self, _: &DriverPort, _: u64, _: u64) -> bool {
        unreachable!()
    }
    fn demonitor_process(&self, _: &DriverPort, _: u64) {
        unreachable!()
    }
    fn lock_driver(&self, _: &DriverPort) -> bool {
        unreachable!()
    }
    fn init_ack(&self, _: &DriverPort, _: InitAck) {
        unreachable!()
    }
    fn create_port(&self, _: &DriverPort, _: u64, _: &str, _: usize) -> Option<PortRef> {
        unreachable!()
    }
}

fn release_port(ptr: *mut ()) {
    // SAFETY: This op consumes the table reference retained once in TestPort::new.
    unsafe { Arc::decrement_strong_count(ptr.cast::<TestPort>()) };
}
