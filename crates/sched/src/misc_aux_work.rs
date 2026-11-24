// Port of erts/emulator/beam/erl_process.c (erts_schedule_misc_aux_work), OTP-29.1.1.

use std::any::Any;
use std::sync::{Arc, OnceLock};

use crate::{ErtsSchedulerSleepInfo, ssi, thr_queue::ThrQueue};

/// An owned, type-erased aux-work argument. The queue entry consumes it exactly once.
pub type Argument = Box<dyn Any + Send + 'static>;

/// The scheduler-independent work function stored in one misc aux queue entry.
pub type Function = fn(Argument);

/// One `erts_misc_aux_work_t` queue entry's owned opaque argument.
pub type ErtsMiscAuxWorkArgument = Argument;

/// One `erts_misc_aux_work_t` queue entry's function pointer.
pub type ErtsMiscAuxWorkFunction = Function;

/// The work item shared by the queue's producers and its selected consumer.
// Port of erts/emulator/beam/erl_process.c:1799-1803, OTP-29.1.1.
pub(crate) struct ErtsMiscAuxWorkInfo {
    pub(crate) func: Function,
    pub(crate) arg: Argument,
}

/// The process-wide `misc_aux_work_queues` and their `qinit.arg` SSI pointers.
// Port of erts/emulator/beam/erl_process.c:1815-1842 (init_misc_aux_work), OTP-29.1.1.
pub(crate) struct ErtsMiscAuxWorkQueues {
    queues: Vec<ThrQueue<ErtsMiscAuxWorkInfo>>,
    ssi: Vec<Arc<ErtsSchedulerSleepInfo>>,
}

impl ErtsMiscAuxWorkQueues {
    /// Build tids in OTP order: standard aux thread 0, then normal schedulers 1..N.
    pub(crate) fn new(ssi: Vec<Arc<ErtsSchedulerSleepInfo>>) -> Self {
        Self {
            queues: (0..ssi.len()).map(|_| ThrQueue::new()).collect(),
            ssi,
        }
    }

    /// Enqueue the item before notifying its selected thread, as `erts_thr_q_enqueue` does.
    // Port of erts/emulator/beam/erl_process.c:1922-1945 (schedule_misc_aux_work), OTP-29.1.1.
    pub(crate) fn push(&self, tid: usize, func: Function, arg: Argument) {
        let queue = self
            .queues
            .get(tid)
            .expect("misc aux work tid is in the initialized queue array");
        let ssi = &self.ssi[tid];
        queue.push(ErtsMiscAuxWorkInfo { func, arg });

        let flags = super::ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC;
        if ssi.aux_work.load(std::sync::atomic::Ordering::Relaxed) & flags != flags {
            let previous = ssi
                .aux_work
                .fetch_or(flags, std::sync::atomic::Ordering::Release);
            if previous & flags != flags {
                ssi::erts_sched_poke(ssi, || ssi.erts_check_io_interrupt());
            }
        }
    }

    /// Whether the selected queue has any published work.
    pub(crate) fn is_empty(&self, tid: usize) -> bool {
        self.queues
            .get(tid)
            .expect("misc aux work tid is in the initialized queue array")
            .is_empty()
    }

    /// Dequeue one entry from the selected queue.
    pub(crate) fn pop(&self, tid: usize) -> Option<ErtsMiscAuxWorkInfo> {
        self.queues
            .get(tid)
            .expect("misc aux work tid is in the initialized queue array")
            .pop()
    }
}

/// The permanent runtime queue owner, matching erts' one-runtime-per-process allocation.
static MISC_AUX_WORK_QUEUES: OnceLock<ErtsMiscAuxWorkQueues> = OnceLock::new();

/// Initialize the queue array alongside SSI, before any scheduler thread starts.
// Port of erts/emulator/beam/erl_process.c:1815-1842 (init_misc_aux_work), OTP-29.1.1.
pub(crate) fn init(queues: ErtsMiscAuxWorkQueues) {
    assert!(
        MISC_AUX_WORK_QUEUES.set(queues).is_ok(),
        "misc aux work queues are initialized once per OS process, as in erts"
    );
}

/// Read the initialized process-wide owner for a producer or the selected consumer.
fn queues() -> &'static ErtsMiscAuxWorkQueues {
    MISC_AUX_WORK_QUEUES
        .get()
        .expect("misc aux work queues are initialized with scheduler data")
}

/// Queue one `(func,arg)` work item by its auxiliary thread ID.
// Port of erts/emulator/beam/erl_process.c:1940-1945 (erts_schedule_misc_aux_work), OTP-29.1.1.
pub fn erts_schedule_misc_aux_work(tid: usize, func: Function, arg: Argument) {
    queues().push(tid, func, arg);
}

/// Run one selected queue operation while holding the process-wide owner reference.
pub(crate) fn with_queues<R>(f: impl FnOnce(&ErtsMiscAuxWorkQueues) -> R) -> R {
    f(queues())
}

/// Box an argument before publishing its matching aux-work function pointer.
pub(crate) fn boxed_arg<T: Any + Send + 'static>(value: T) -> Argument {
    Box::new(value)
}

/// Recover the concrete argument paired with this queue entry's function pointer.
pub(crate) fn take_boxed_arg<T: Any + Send + 'static>(arg: Argument) -> Box<T> {
    match arg.downcast::<T>() {
        Ok(value) => value,
        Err(_) => unreachable!("misc aux work function and owned argument must match"),
    }
}

/// Type-erase an owned Rust callback into the same function/argument pair used by misc aux work.
pub(crate) fn callback<F>(callback: F) -> (Function, Argument)
where
    F: FnOnce() + Send + 'static,
{
    (invoke_callback::<F>, boxed_arg(callback))
}

fn invoke_callback<F>(arg: Argument)
where
    F: FnOnce() + Send + 'static,
{
    take_boxed_arg::<F>(arg)();
}
