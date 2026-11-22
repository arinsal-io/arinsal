//! `driver_async`: jobs on the async thread pool and their `ready_async` completion.
//!
//! Port of erts/emulator/beam/erl_async.c (erts_init_async, driver_async :541,
//! driver_async_port_key :518, async_main, async_reply, erts_check_async_ready,
//! erts_async_ready_clean, call_async_ready :318) and io.c:5368 (async_ready), OTP-29.1.1.
//! A job runs `async_invoke` on the worker picked by its key, then `async_reply` puts it on
//! the ready queue of the scheduler that issued the job and sets that scheduler's
//! `ERTS_SSI_AUX_WORK_ASYNC_READY`; the scheduler's aux work drains the queue and runs
//! `ready_async` with the port locked. If the port is gone by then, or the driver has no
//! `ready_async`, `async_free` releases the job data.

use std::ffi::{c_long, c_uint, c_void};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::thread::JoinHandle;

use arinsal_sched::{AsyncReadyClean, ThrQueue};

use crate::task::{call1, call2};
use crate::threads;
use crate::{DrvFn1, PortRef, REDS_INPUT};

/// Default `+A` of OTP 29: one async thread.
const DEFAULT_ASYNC_THREADS: usize = 1;
/// erl_async.c:35 (`ERTS_MAX_ASYNC_READY_CALLS_IN_SEQ`).
const ERTS_MAX_ASYNC_READY_CALLS_IN_SEQ: usize = 20;

static CONFIGURED: AtomicUsize = AtomicUsize::new(DEFAULT_ASYNC_THREADS);
static NEXT_ID: AtomicI64 = AtomicI64::new(0);
static POOL: OnceLock<Pool> = OnceLock::new();

/// Set the number of async threads (`erts_async_max_threads`, `+A`); zero runs jobs on
/// the calling thread. It only takes effect before [`erts_init_async`].
pub fn set_async_threads(threads: usize) {
    CONFIGURED.store(threads, Ordering::Relaxed);
}

/// What a job runs on the async thread: `async_invoke(async_data)` of a C driver, or the
/// invoke function a native driver passed with its data captured.
enum Invoke {
    C {
        invoke: DrvFn1,
        data: usize,
        free: Option<DrvFn1>,
    },
    Native(Option<Box<dyn FnOnce() + Send>>),
}

impl Invoke {
    fn run(&mut self) {
        match self {
            Invoke::C { invoke, data, .. } => call1(*invoke, *data as *mut c_void),
            Invoke::Native(invoke) => {
                if let Some(invoke) = invoke.take() {
                    invoke();
                }
            }
        }
    }
}

/// A queued `driver_async` request (`ErtsAsync`).
pub(crate) struct Job {
    port: PortRef,
    invoke: Invoke,
    /// The port data lock the job holds a reference on (`ErtsAsync.pdl`), zero when none.
    pdl: usize,
    /// Zero-based scheduler that issued the job (`a->sched_id - 1`).
    sched_id: usize,
}

/// `ErtsAsyncData`: the async threads' job queues and one ready queue per normal scheduler.
struct Pool {
    queues: Vec<Mutex<Sender<AsyncMessage>>>,
    /// `async->ready_queue[sched_id - 1]` (`ErtsAsyncReadyQ`), indexed by zero-based scheduler.
    ready_queues: Vec<ThrQueue<Job>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    stopped: Mutex<bool>,
}

enum AsyncMessage {
    Job(Job),
    Exit,
}

/// Create the async threads and the ready queues of `no_schedulers` normal schedulers; with
/// `+A 0` there is no pool and every job runs on the calling thread.
// Port of erts/emulator/beam/erl_async.c:143 (erts_init_async), OTP-29.1.1.
pub fn erts_init_async(no_schedulers: usize) {
    if CONFIGURED.load(Ordering::Relaxed) == 0 {
        return;
    }
    POOL.get_or_init(|| {
        let ready_queues = (0..no_schedulers).map(|_| ThrQueue::new()).collect();
        let mut queues = Vec::new();
        let mut threads = Vec::new();
        let (started, ready) = channel();
        for index in 0..CONFIGURED.load(Ordering::Relaxed) {
            let (tx, rx) = channel::<AsyncMessage>();
            let started = started.clone();
            let handle = thread::Builder::new()
                .name(format!("erts_async_{}", index + 1))
                .spawn(move || {
                    arinsal_sched::erts_msacc_init_thread("async", index + 1, false);
                    let _ = started.send(());
                    while let Ok(message) = rx.recv() {
                        let AsyncMessage::Job(mut job) = message else {
                            break;
                        };
                        arinsal_sched::erts_msacc_set_state(arinsal_sched::MsaccState::Port);
                        job.invoke.run();
                        arinsal_sched::erts_msacc_set_state(arinsal_sched::MsaccState::Other);
                        async_reply(job);
                    }
                })
                .expect("start driver async thread");
            queues.push(Mutex::new(tx));
            threads.push(handle);
        }
        for _ in 0..threads.len() {
            ready
                .recv()
                .expect("async thread initializes its msacc entry");
        }
        Pool {
            queues,
            ready_queues,
            threads: Mutex::new(threads),
            stopped: Mutex::new(false),
        }
    });
}

/// Put a finished job on the ready queue of its scheduler, whose `notify` sets that
/// scheduler's `ERTS_SSI_AUX_WORK_ASYNC_READY`.
// Port of erts/emulator/beam/erl_async.c:227 (async_reply) and the ready queue's `notify`
// (erts_notify_check_async_ready_queue, set in erts_init_async), OTP-29.1.1.
fn async_reply(job: Job) {
    let pool = POOL
        .get()
        .expect("a job is queued only on an initialized pool");
    let sched_id = job.sched_id;
    pool.ready_queues[sched_id].push(job);
    arinsal_sched::erts_notify_check_async_ready_queue(sched_id + 1);
}

/// Run up to `ERTS_MAX_ASYNC_READY_CALLS_IN_SEQ` finished jobs of normal scheduler
/// `sched_id` (one-based); `true` when the queue may hold more.
// Port of erts/emulator/beam/erl_async.c:463 (erts_check_async_ready), OTP-29.1.1.
pub fn erts_check_async_ready(sched_id: usize) -> bool {
    let Some(arq) = POOL
        .get()
        .and_then(|pool| pool.ready_queues.get(sched_id - 1))
    else {
        return false;
    };
    for _ in 0..ERTS_MAX_ASYNC_READY_CALLS_IN_SEQ {
        let Some(job) = arq.pop() else {
            return false;
        };
        job.ready();
    }
    true
}

/// Whether the ready queue of normal scheduler `sched_id` (one-based) is clean.
// Port of erts/emulator/beam/erl_async.c:488 (erts_async_ready_clean), OTP-29.1.1: a job
// still queued keeps the queue dirty; this queue has no dequeued elements waiting for thread
// progress (see `AsyncReadyClean`).
pub fn erts_async_ready_clean(sched_id: usize) -> AsyncReadyClean {
    match POOL
        .get()
        .and_then(|pool| pool.ready_queues.get(sched_id - 1))
    {
        Some(arq) if !arq.is_empty() => AsyncReadyClean::Dirty,
        _ => AsyncReadyClean::Clean,
    }
}

impl Pool {
    fn enqueue(&self, queue: usize, job: Job) -> Result<(), Job> {
        let stopped = self.stopped.lock().unwrap();
        if *stopped {
            return Err(job);
        }
        match self.queues[queue]
            .lock()
            .unwrap()
            .send(AsyncMessage::Job(job))
        {
            Ok(()) => Ok(()),
            Err(error) => match error.0 {
                AsyncMessage::Job(job) => Err(job),
                AsyncMessage::Exit => unreachable!("an exit message is never enqueued here"),
            },
        }
    }

    /// Drain queued async invocations, send one exit marker per worker, and join every worker.
    /// Port of erts/emulator/beam/erl_async.c:446-460 (`erts_exit_flush_async`), OTP-29.1.1.
    fn flush_exit(&self) {
        let mut stopped = self.stopped.lock().unwrap();
        if *stopped {
            return;
        }
        *stopped = true;
        for queue in &self.queues {
            let _ = queue.lock().unwrap().send(AsyncMessage::Exit);
        }
        drop(stopped);
        for thread in self.threads.lock().unwrap().drain(..) {
            let _ = thread.join();
        }
    }
}

/// Flush queued async work during a runtime exit without starting an unused pool.
pub(crate) fn flush_exit() {
    if let Some(pool) = POOL.get() {
        pool.flush_exit();
    }
}

impl Job {
    /// Port of io.c:5368 (async_ready): `true` when the job data still needs `async_free`.
    fn deliver(&self) -> bool {
        let port = &self.port;
        let _guard = port.guard();
        if !port.live() {
            return true;
        }
        port.start_task();
        match &self.invoke {
            Invoke::C { data, .. } => match port.driver.callbacks.ready_async {
                Some(callback) => {
                    {
                        let _msacc = arinsal_sched::erts_msacc_push_and_set_state(
                            arinsal_sched::MsaccState::Port,
                        );
                        call2(callback, port.data(), *data as *mut c_void);
                    }
                    port.add_reds(REDS_INPUT);
                    false
                }
                None => true,
            },
            Invoke::Native(_) => {
                if let Some(native) = &port.driver.native {
                    {
                        let _msacc = arinsal_sched::erts_msacc_push_and_set_state(
                            arinsal_sched::MsaccState::Port,
                        );
                        native.ready_async(port);
                    }
                    port.add_reds(REDS_INPUT);
                }
                false
            }
        }
    }

    fn free(&self) {
        if let Invoke::C {
            data,
            free: Some(free),
            ..
        } = &self.invoke
        {
            let _msacc =
                arinsal_sched::erts_msacc_push_and_set_state(arinsal_sched::MsaccState::Port);
            call1(*free, *data as *mut c_void);
        }
    }

    /// Port of erl_async.c:318 (call_async_ready).
    pub(crate) fn ready(self) {
        if self.deliver() {
            self.free();
        }
        if self.pdl != 0 {
            threads::pdl_dec(self.pdl as *mut threads::PortDataLock);
        }
        self.port.host.ddll_dereference(&self.port);
    }
}

/// Port of erl_async.c:541 (driver_async). Returns the job id, or 0 when the job ran
/// synchronously because there are no async threads.
pub(crate) fn driver_async(
    port: PortRef,
    key: Option<&mut c_uint>,
    invoke: DrvFn1,
    data: *mut c_void,
    free: Option<DrvFn1>,
) -> c_long {
    let invoke = Invoke::C {
        invoke,
        data: data as usize,
        free,
    };
    submit(port, key, invoke)
}

/// `driver_async` of a native driver: `invoke` runs on the async thread, then the driver's
/// `ready_async` runs under the port lock on the issuing scheduler.
pub(crate) fn driver_async_native(
    port: PortRef,
    key: Option<&mut c_uint>,
    invoke: Box<dyn FnOnce() + Send>,
) -> c_long {
    submit(port, key, Invoke::Native(Some(invoke)))
}

fn submit(port: PortRef, key: Option<&mut c_uint>, invoke: Invoke) -> c_long {
    let mut job = Job {
        port: port.clone(),
        invoke,
        pdl: 0,
        // Port of erl_async.c:552-554, OTP-29.1.1: scheduler 1 when not on a scheduler.
        sched_id: arinsal_sched::current_normal_scheduler().unwrap_or(0),
    };
    // Port of erl_async.c:571 (`if (!async)`): without async threads the job runs here.
    let Some(pool) = POOL.get() else {
        let _msacc = arinsal_sched::erts_msacc_push_and_set_state(arinsal_sched::MsaccState::Port);
        job.invoke.run();
        drop(_msacc);
        if job.deliver() {
            job.free();
        }
        return 0;
    };
    let id = loop {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        if id != 0 {
            break id.wrapping_abs();
        }
    };
    let threads = pool.queues.len();
    // The key picks the queue; `*key` is replaced by the queue index.
    let queue = match key {
        None => id as usize % threads,
        Some(key) => {
            let queue = *key as usize % threads;
            *key = queue as c_uint;
            queue
        }
    };
    // Port of erl_async.c:596: the job keeps the port data lock alive until it is ready.
    let pdl = port.pdl.load(Ordering::Acquire);
    if pdl != 0 {
        threads::pdl_inc(pdl as *mut threads::PortDataLock);
        job.pdl = pdl;
    }
    port.host.ddll_reference(&port);
    if let Err(mut job) = pool.enqueue(queue, job) {
        let _msacc = arinsal_sched::erts_msacc_push_and_set_state(arinsal_sched::MsaccState::Port);
        job.invoke.run();
        drop(_msacc);
        job.ready();
        return 0;
    }
    id as c_long
}
