// Port of erts/emulator/beam/erl_thr_queue.c, OTP-29.1.1.

use std::marker::PhantomData;
use std::pin::Pin;
use std::ptr;
use std::sync::Arc;

use crate::ErtsSchedulerSleepInfo;

mod raw;

/// The result of cleaning or inspecting an `ErtsThrQ_t` queue.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CleanState {
    /// No queued data or pending cleanup remains.
    Clean,
    /// Cleanup waits for the saved thread-progress value.
    NeedThrProgress,
    /// The queue has data or cleanup work ready now.
    Dirty,
}

/// Creates the queue element pool; `erl_start` runs it once, right after `erts_thr_progress_init`.
// Port of erts/emulator/beam/erl_thr_queue.c:erts_thr_q_init, OTP-29.1.1.
pub(crate) fn erts_thr_q_init(schedulers: usize) {
    raw::init_sl_element_alloc(schedulers);
}

/// A many-producer queue drained by its designated consumer.
pub struct ThrQueue<T> {
    raw: Pin<Box<raw::ErtsThrQ>>,
    notify_arg: Option<Arc<ErtsSchedulerSleepInfo>>,
    item: PhantomData<T>,
}

impl<T> Default for ThrQueue<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> ThrQueue<T> {
    /// Initializes an empty queue without an enqueue notification.
    // Port of erts/emulator/beam/erl_thr_queue.c:erts_thr_q_initialize, OTP-29.1.1.
    pub fn new() -> Self {
        Self {
            raw: raw::ErtsThrQ::new(raw::noop_callback(), ptr::null_mut()),
            notify_arg: None,
            item: PhantomData,
        }
    }

    /// Initializes a misc aux queue with `notify_aux_work` and its scheduler sleep info.
    pub(crate) fn with_notify(ssi: Arc<ErtsSchedulerSleepInfo>) -> Self {
        let arg = Arc::as_ptr(&ssi).cast_mut().cast::<()>();
        Self {
            raw: raw::ErtsThrQ::new(raw::notify_misc_aux_work, arg),
            notify_arg: Some(ssi),
            item: PhantomData,
        }
    }

    /// Enqueues `item` at the tail.
    // Port of erts/emulator/beam/erl_thr_queue.c:erts_thr_q_enqueue, OTP-29.1.1.
    pub fn push(&self, item: T) {
        self.raw.as_ref().get_ref().enqueue(Box::new(item));
    }

    /// Dequeues the head item, if present.
    // Port of erts/emulator/beam/erl_thr_queue.c:erts_thr_q_dequeue, OTP-29.1.1.
    pub fn pop(&self) -> Option<T> {
        self.raw.as_ref().get_ref().dequeue()
    }

    /// Whether the queue contains an item, also advancing over an empty trailing marker.
    pub fn is_empty(&self) -> bool {
        self.inspect(true) != CleanState::Dirty
    }

    /// Performs a bounded consumer cleanup pass.
    pub fn clean(&self) -> CleanState {
        self.raw.as_ref().get_ref().clean()
    }

    /// Inspects the queue using `erts_thr_q_inspect` semantics.
    pub(crate) fn inspect(&self, ensure_empty: bool) -> CleanState {
        self.raw.as_ref().get_ref().inspect(ensure_empty)
    }

    /// The progress value required by the next cleanup pass.
    pub fn need_thr_progress(&self) -> u64 {
        self.raw.as_ref().get_ref().need_thr_progress()
    }
}

impl<T> Drop for ThrQueue<T> {
    fn drop(&mut self) {
        let queue = self.raw.as_ref().get_ref();
        let _ = queue.finalize::<T>();
        queue.reclaim_finalized_tail();
        // `qinit.arg` stays alive until finalization can no longer notify.
        let _ = self.notify_arg.take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier, OnceLock};

    fn init_progress() {
        static INIT: OnceLock<()> = OnceLock::new();
        INIT.get_or_init(|| {
            let _ = crate::thr_progress::init(0, 1, 4);
            erts_thr_q_init(1);
        });
    }

    #[test]
    fn many_producers_preserve_each_producers_fifo_order() {
        init_progress();
        const PRODUCERS: usize = 4;
        const ITEMS: usize = 500;
        let queue = Arc::new(ThrQueue::new());
        let start = Arc::new(Barrier::new(PRODUCERS + 1));

        std::thread::scope(|scope| {
            for producer in 0..PRODUCERS {
                let queue = Arc::clone(&queue);
                let start = Arc::clone(&start);
                scope.spawn(move || {
                    start.wait();
                    for sequence in 0..ITEMS {
                        queue.push((producer, sequence));
                    }
                });
            }
            start.wait();

            let mut next = [0; PRODUCERS];
            let mut received = 0;
            while received < PRODUCERS * ITEMS {
                if let Some((producer, sequence)) = queue.pop() {
                    similar_asserts::assert_eq!(sequence, next[producer]);
                    next[producer] += 1;
                    received += 1;
                } else {
                    std::thread::yield_now();
                }
            }
        });

        assert!(queue.is_empty());
        let _ = queue.clean();
    }

    #[test]
    fn clean_and_inspect_report_thread_progress_waits() {
        init_progress();
        let queue = ThrQueue::new();
        queue.push(1usize);
        similar_asserts::assert_eq!(queue.pop(), Some(1));
        assert!(queue.clean() != CleanState::Dirty);
        assert!(matches!(
            queue.inspect(true),
            CleanState::Clean | CleanState::NeedThrProgress
        ));
    }
}
