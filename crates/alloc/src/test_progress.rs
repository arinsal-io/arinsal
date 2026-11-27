//! Runs allocator tests with the managed-thread registration and progress protocol from
//! erts/emulator/beam/erl_thr_progress.c, OTP-29.1.1.

use arinsal_thr_progress::{
    ManagedThreadCallbacks, ThrProgress, ThreadEvent, current_value, erts_thr_progress_pre_init,
    erts_thr_progress_update, has_reached_value, register_managed_thread, thread_progress_wait,
};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};

#[derive(Default)]
struct Callbacks(ThreadEvent);

impl ManagedThreadCallbacks for Callbacks {
    fn wakeup(&self) {
        self.0.signal();
    }

    fn prepare_wait(&self) {}

    fn wait(&self) {
        self.0.wait();
    }

    fn finalize_wait(&self) {}
}

/// Register the test thread as the only managed thread in its OS process.
pub(crate) fn register_current() {
    erts_thr_progress_pre_init();
    let progress = arinsal_thr_progress::init(0, 1, 0);
    register(&progress, 0);
}

pub(crate) fn register(progress: &Arc<ThrProgress>, id: usize) {
    register_managed_thread(progress, id, Arc::new(Callbacks::default()));
}

pub(crate) fn advance_to(target: u64) {
    while !has_reached_value(target) {
        erts_thr_progress_update();
    }
}

pub(crate) fn advance() {
    advance_to(current_value() + 3);
}

type Job = Box<dyn FnOnce() + Send>;

/// Managed test schedulers wait in the real thread-progress protocol between jobs.
pub(crate) struct Schedulers {
    queues: Vec<mpsc::Sender<Job>>,
    threads: Vec<JoinHandle<()>>,
}

impl Schedulers {
    pub(crate) fn new(schedulers: usize) -> Self {
        erts_thr_progress_pre_init();
        let progress = arinsal_thr_progress::init(schedulers, schedulers, 0);
        let mut queues = Vec::with_capacity(schedulers);
        let mut threads = Vec::with_capacity(schedulers);
        for id in 0..schedulers {
            let (send, receive) = mpsc::channel::<Job>();
            let progress = Arc::clone(&progress);
            threads.push(thread::spawn(move || {
                crate::register_thread(crate::ThreadKind::Scheduler(id + 1)).unwrap();
                register(&progress, id);
                while let Ok(job) = thread_progress_wait(|| receive.recv()) {
                    job();
                }
            }));
            queues.push(send);
        }
        Self { queues, threads }
    }

    pub(crate) fn run<R: Send + 'static>(
        &self,
        id: usize,
        job: impl FnOnce() -> R + Send + 'static,
    ) -> R {
        self.dispatch(id, job)
            .recv()
            .expect("managed test thread completed its job")
    }

    pub(crate) fn dispatch<R: Send + 'static>(
        &self,
        id: usize,
        job: impl FnOnce() -> R + Send + 'static,
    ) -> mpsc::Receiver<R> {
        let (send, receive) = mpsc::channel();
        self.queues[id]
            .send(Box::new(move || send.send(job()).unwrap()))
            .expect("managed test thread is running");
        receive
    }
}

impl Drop for Schedulers {
    fn drop(&mut self) {
        self.queues.clear();
        for thread in self.threads.drain(..) {
            thread.join().unwrap();
        }
    }
}
