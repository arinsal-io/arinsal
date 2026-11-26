//! Port of erts/emulator/beam/erl_db.c (scheduler ETS accounting), OTP-29.1.1.

use crate::{Inner, Scheduler, Task};
use std::sync::atomic::Ordering;

impl<T: Task> Scheduler<T> {
    /// Sum the atomic `ets_tables.count` fields of all normal schedulers.
    // Port of erts/emulator/beam/erl_db.c (erts_ets_table_count), OTP-29.1.1.
    pub fn erts_ets_table_count(&self) -> usize {
        self.inner
            .scheduler_data
            .iter()
            .map(|slot| {
                let esdp = slot.load(Ordering::Acquire);
                // SAFETY: a published esdp remains allocated even when suspended, and
                // the task accesses only the atomic table count from a foreign scheduler.
                unsafe { esdp.as_ref() }.map_or(0, |esdp| T::erts_ets_table_count(&esdp.registers))
            })
            .sum()
    }

    /// Visit normal schedulers to traverse their ETS lists with thread progress blocked.
    // Port of erts/emulator/beam/erl_db.c (erts_db_foreach_table), OTP-29.1.1.
    pub fn erts_db_foreach_scheduler(&self, mut f: impl FnMut(&T::SchedulerData)) {
        self.with_thread_progress_blocked(|| {
            for slot in &self.inner.scheduler_data {
                let esdp = slot.load(Ordering::Acquire);
                // SAFETY: the scheduler data stays allocated and its owner is stopped
                // for the duration of the thread-progress block.
                if let Some(esdp) = unsafe { esdp.as_ref() } {
                    f(&esdp.registers);
                }
            }
        });
    }
}

impl<T: Task> Inner<T> {
    pub(crate) fn erts_db_shutdown(&self) {
        for slot in &self.scheduler_data {
            let esdp = slot.load(Ordering::Acquire);
            // SAFETY: the shutdown path has waited for all started schedulers to suspend.
            if let Some(esdp) = unsafe { esdp.as_ref() } {
                T::erts_db_shutdown(esdp);
            }
        }
    }
}
