//! Port of erts/emulator/beam/erl_db.c (scheduler ETS accounting), OTP-29.1.1.

use crate::erl_process::Scheduler;
use crate::erl_process::sched_data_key::erts_normal_schedulers;

impl Scheduler {
    /// Sum the atomic `ets_tables.count` fields of all normal schedulers.
    // Port of erts/emulator/beam/erl_db.c (erts_ets_table_count), OTP-29.1.1.
    pub fn erts_ets_table_count(&self) -> usize {
        erts_normal_schedulers()
            .iter()
            .map(|esdp| esdp.registers.ets_tables.table_count())
            .sum()
    }

    /// Visit normal schedulers to traverse their ETS lists with thread progress blocked.
    // Port of erts/emulator/beam/erl_db.c (erts_db_foreach_table), OTP-29.1.1.
    pub fn erts_db_foreach_scheduler(&self, mut f: impl FnMut(&crate::process::SchedulerData)) {
        self.with_thread_progress_blocked(|| {
            for esdp in erts_normal_schedulers() {
                f(&esdp.registers);
            }
        });
    }
}

/// `ERTS_SCHEDULER_IX(ix)->u.ets_tables` of every normal scheduler, in index order.
// Port of erts/emulator/beam/erl_db.c (erts_db_foreach_table: the esdp loop), OTP-29.1.1.
pub(crate) fn erts_sched_ets_tables() -> impl Iterator<Item = &'static crate::db::SchedulerTables> {
    erts_normal_schedulers()
        .iter()
        .map(|esdp| &esdp.registers.ets_tables)
}
