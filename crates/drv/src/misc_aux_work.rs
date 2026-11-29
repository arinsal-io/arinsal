// Port of erts/emulator/beam/erl_process.c (erts_schedule_misc_aux_work), OTP-29.1.1.

use std::any::Any;
use std::sync::{Arc, OnceLock};

use crate::thr_queue::ThrQueue;
use arinsal_erts_process::{SchedulerType, ssi::ErtsSchedulerSleepInfo, with_head};
use arinsal_thr_progress::{ErtsThrPrgrLaterOp, raw::LaterOpArgs};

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
pub struct ErtsMiscAuxWorkInfo {
    /// Work function run by the selected consumer.
    pub func: Function,
    /// Argument owned by this queue entry.
    pub arg: Argument,
}

/// The process-wide `misc_aux_work_queues` and their `qinit.arg` SSI pointers.
// Port of erts/emulator/beam/erl_process.c:1815-1842 (init_misc_aux_work), OTP-29.1.1.
pub struct ErtsMiscAuxWorkQueues {
    queues: Vec<ThrQueue<ErtsMiscAuxWorkInfo>>,
}

impl ErtsMiscAuxWorkQueues {
    /// Build tids in OTP order: standard aux thread 0, then normal schedulers 1..N.
    pub fn new(ssi: &'static [ErtsSchedulerSleepInfo]) -> Self {
        Self {
            queues: ssi.iter().map(ThrQueue::with_notify).collect(),
        }
    }

    /// Enqueue the item before notifying its selected thread, as `erts_thr_q_enqueue` does.
    // Port of erts/emulator/beam/erl_process.c:1922-1945 (schedule_misc_aux_work), OTP-29.1.1.
    pub(crate) fn push(&self, tid: usize, func: Function, arg: Argument) {
        let queue = self
            .queues
            .get(tid)
            .expect("misc aux work tid is in the initialized queue array");
        queue.push(ErtsMiscAuxWorkInfo { func, arg });
    }

    /// Dequeue one entry from the selected queue.
    pub fn pop(&self, tid: usize) -> Option<ErtsMiscAuxWorkInfo> {
        self.queues
            .get(tid)
            .expect("misc aux work tid is in the initialized queue array")
            .pop()
    }

    /// Run `misc_aux_work_clean` after a consumer drains its selected queue.
    // Port of erts/emulator/beam/erl_process.c:1845-1861 (misc_aux_work_clean), OTP-29.1.1.
    pub fn clean(&self, tid: usize) -> crate::thr_queue::CleanState {
        self.queues
            .get(tid)
            .expect("misc aux work tid is in the initialized queue array")
            .clean()
    }

    /// The cleanup epoch reported by the selected queue.
    pub fn need_thr_progress(&self, tid: usize) -> u64 {
        self.queues
            .get(tid)
            .expect("misc aux work tid is in the initialized queue array")
            .need_thr_progress()
    }
}

/// The permanent runtime queue owner, matching erts' one-runtime-per-process allocation.
static MISC_AUX_WORK_QUEUES: OnceLock<ErtsMiscAuxWorkQueues> = OnceLock::new();

/// Initialize the queue array alongside SSI, before any scheduler thread starts.
// Port of erts/emulator/beam/erl_process.c:1815-1842 (init_misc_aux_work), OTP-29.1.1.
pub fn init(queues: ErtsMiscAuxWorkQueues) {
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

/// Queue sized reclamation from a registered runtime thread. Unmanaged threads forward
/// the operation to a normal scheduler through misc auxiliary work.
// Port of erts/emulator/beam/erl_process.c (erts_schedule_thr_prgr_later_cleanup_op)
// and erl_node_tables.c (schedule_delayed_delete), OTP-29.1.1.
pub fn erts_schedule_thr_prgr_later_cleanup_op_from_thread(
    func: fn(*mut ()),
    data: *mut (),
    lop: *mut ErtsThrPrgrLaterOp,
    size: usize,
) {
    let mut args = Some(LaterOpArgs {
        func,
        data,
        lop,
        size: Some(size),
    });
    with_head(|esdp| {
        if esdp.sched_type == SchedulerType::Normal {
            esdp.aux_work_data
                .enqueue_later_op(args.take().expect("later op args"));
        }
    });
    if let Some(args) = args {
        let (func, arg) = callback(move || {
            with_head(|esdp| esdp.aux_work_data.enqueue_later_op(args))
                .expect("later op runs on a normal scheduler");
        });
        erts_schedule_misc_aux_work(1, func, arg);
    }
}

/// Run one selected queue operation while holding the process-wide owner reference.
pub fn with_queues<R>(f: impl FnOnce(&ErtsMiscAuxWorkQueues) -> R) -> R {
    f(queues())
}

/// Box an argument before publishing its matching aux-work function pointer.
pub fn boxed_arg<T: Any + Send + 'static>(value: T) -> Argument {
    Box::new(value)
}

/// Recover the concrete argument paired with this queue entry's function pointer.
pub fn take_boxed_arg<T: Any + Send + 'static>(arg: Argument) -> Box<T> {
    match arg.downcast::<T>() {
        Ok(value) => value,
        Err(_) => unreachable!("misc aux work function and owned argument must match"),
    }
}

/// Type-erase an owned Rust callback into the same function/argument pair used by misc aux work.
pub fn callback<F>(callback: F) -> (Function, Argument)
where
    F: FnOnce() + Send + 'static,
{
    (invoke_callback::<F>, boxed_arg(callback))
}

/// The `func` of a shared callback: every queue entry holds one `Arc` clone of the callback.
pub fn run_shared_callback(arg: Argument) {
    (*take_boxed_arg::<Arc<dyn Fn() + Send + Sync + 'static>>(arg))();
}

fn invoke_callback<F>(arg: Argument)
where
    F: FnOnce() + Send + 'static,
{
    take_boxed_arg::<F>(arg)();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ssi, thr_progress};
    use arinsal_erts_process::erl_poll::{
        ErtsPollThread, PollThreadBuffers, erts_poll_init, erts_poll_wait,
    };
    use std::io::ErrorKind;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    fn discard(_: Argument) {}

    fn init_progress() {
        static INIT: OnceLock<()> = OnceLock::new();
        INIT.get_or_init(|| {
            let _ = thr_progress::init(0, 1, 4);
            crate::thr_queue::erts_thr_q_init(1);
        });
    }

    #[test]
    fn notification_pokes_once_for_each_misc_flag_transition() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        init_progress();
        let (pollset, wait) = erts_poll_init(-1).unwrap();
        let psi = Box::leak(Box::new(ErtsPollThread::new(Arc::new(pollset), wait)));
        let ssi = Box::leak(Box::new(ErtsSchedulerSleepInfo::new(0)));
        ssi.set_poll_thread(psi);
        let queues = ErtsMiscAuxWorkQueues::new(std::slice::from_ref(ssi));
        let sleep = || {
            ssi::sched_prep_spin_wait(ssi);
            ssi::sched_set_sleeptype(ssi, ssi::ERTS_SSI_FLG_POLL_SLEEPING);
        };
        let mut buffers = psi.buffers.lock().unwrap();
        let PollThreadBuffers { wait, events } = buffers.as_mut().unwrap();
        let mut poll = || {
            erts_poll_wait(psi.kernel_pollset(), wait, Some(Duration::ZERO), events)
                .unwrap_err()
                .kind()
        };

        sleep();
        queues.push(0, discard, Box::new(()));
        similar_asserts::assert_eq!(poll(), ErrorKind::Interrupted);
        sleep();
        queues.push(0, discard, Box::new(()));
        similar_asserts::assert_eq!(poll(), ErrorKind::TimedOut);

        drop(queues.pop(0).unwrap());
        drop(queues.pop(0).unwrap());
        let misc = ssi::ERTS_SSI_AUX_WORK_MISC;
        ssi.aux_work.fetch_and(!misc, Ordering::AcqRel);

        sleep();
        queues.push(0, discard, Box::new(()));
        similar_asserts::assert_eq!(poll(), ErrorKind::Interrupted);
        drop(queues.pop(0).unwrap());
    }
}
